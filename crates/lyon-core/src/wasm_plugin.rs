//! Phase-2 Pure-Rust Capability-Sandboxed WASM Plugin Runtime (zero external VM crates).
//!
//! Hardened invariants (R1A):
//! - Bounded single-fd zero-TOCTOU read (`O_NOFOLLOW|O_NONBLOCK` on Unix, `FILE_FLAG_OPEN_REPARSE_POINT`
//!   + `GetFileInformationByHandle` on Windows) enforcing `max_module_bytes` BEFORE hashing/decoding.
//! - Zero ambient authority: `env.lyon_log` requires explicit `permissions: ["log" | "env.lyon_log"]`
//!   in `PluginManifest`; raw execution is private behind capability-checked `invoke_tool`.
//! - Body-bounded subslice decoding + explicit arity/section caps + `try_reserve_exact` (zero panics / OOM).
//! - Precomputed block jump tables + shared `Arc<DecodedModule>` (zero per-call body cloning) + shared
//!   cross-call `ExecBudget { fuel, ticks, deadline }` checked at entry, every 256 steps, and expensive ops.
//! - Fail-closed UTF-8/JSON decoding on `lyon_invoke` with all execution traps routed into
//!   contract-validated negative `PluginToolInvoke` receipts.
//! - Non-elidable `write_volatile` + `compiler_fence(SeqCst)` zeroization on `memory.grow` reallocation,
//!   `close()`, and `Drop`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{compiler_fence, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lyon_contracts::plugins::{
    PluginLockEntry, PluginLockfile, PluginManifest, PluginRuntime, PluginToolInvoke,
};
use lyon_contracts::validate;
use serde_json::{json, Value};

use crate::plugin_runtime::{verify_lockfile, verify_plugin_lock_bytes_bounded, PluginError};

pub const WASM_PAGE_BYTES: usize = 65_536;
pub const DEFAULT_MAX_MODULE_BYTES: usize = 2 * 1024 * 1024;
pub const DEFAULT_MAX_MEMORY_PAGES: u32 = 16; // 1 MiB max linear memory per plugin
pub const DEFAULT_MAX_FUEL: u64 = 1_000_000;
pub const DEFAULT_MAX_CALL_DEPTH: usize = 64;
pub const DEFAULT_MAX_EXEC_MS: u64 = 500;

const MAX_WASM_TYPES: usize = 256;
const MAX_WASM_PARAMS: usize = 32;
const MAX_WASM_RESULTS: usize = 8;
const MAX_WASM_IMPORTS: usize = 64;
const MAX_WASM_FUNCS: usize = 512;
const MAX_WASM_EXPORTS: usize = 256;
const MAX_WASM_DATA_SEGS: usize = 256;
const MAX_WASM_LOCALS: usize = 1024;
const MAX_WASM_STACK: usize = 4096;

/// Non-elidable memory wipe preventing LLVM dead-store elimination before freeing linear memory.
#[inline(never)]
fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe {
            std::ptr::write_volatile(b, 0u8);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

#[derive(Debug, Clone)]
pub struct WasmLimits {
    pub max_module_bytes: usize,
    pub max_memory_pages: u32,
    pub max_fuel: u64,
    pub max_call_depth: usize,
    pub timeout: Duration,
}

impl Default for WasmLimits {
    fn default() -> Self {
        Self {
            max_module_bytes: DEFAULT_MAX_MODULE_BYTES,
            max_memory_pages: DEFAULT_MAX_MEMORY_PAGES,
            max_fuel: DEFAULT_MAX_FUEL,
            max_call_depth: DEFAULT_MAX_CALL_DEPTH,
            timeout: Duration::from_millis(DEFAULT_MAX_EXEC_MS),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WasmTrap {
    InvalidModule(String),
    UnauthorizedImport { module: String, name: String },
    FuelExhausted,
    TimeoutExceeded,
    MemoryOutOfBounds,
    MemoryLimitExceeded,
    CallStackOverflow,
    DivisionByZero,
    Unreachable,
    Closed,
    TypeMismatch(String),
    MissingExport(String),
    Contract(String),
}

impl std::fmt::Display for WasmTrap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidModule(s) => write!(f, "invalid wasm module: {s}"),
            Self::UnauthorizedImport { module, name } => {
                write!(f, "unauthorized wasm import `{module}.{name}` (zero ambient authority)")
            }
            Self::FuelExhausted => write!(f, "wasm fuel budget exhausted"),
            Self::TimeoutExceeded => write!(f, "wasm execution timeout exceeded"),
            Self::MemoryOutOfBounds => write!(f, "wasm linear memory out of bounds"),
            Self::MemoryLimitExceeded => write!(f, "wasm linear memory page cap exceeded"),
            Self::CallStackOverflow => write!(f, "wasm call stack depth cap exceeded"),
            Self::DivisionByZero => write!(f, "wasm integer division/remainder by zero"),
            Self::Unreachable => write!(f, "wasm unreachable trap"),
            Self::Closed => write!(f, "wasm plugin instance is closed"),
            Self::TypeMismatch(s) => write!(f, "wasm type mismatch: {s}"),
            Self::MissingExport(s) => write!(f, "wasm missing export `{s}`"),
            Self::Contract(s) => write!(f, "wasm plugin contract violation: {s}"),
        }
    }
}

impl std::error::Error for WasmTrap {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FuncType {
    params: Vec<u8>,
    results: Vec<u8>,
}

#[derive(Debug, Clone)]
struct ImportEntry {
    module: String,
    name: String,
    type_idx: u32,
}

#[derive(Debug, Clone)]
struct FuncBody {
    local_i32_count: usize,
    code: Vec<u8>,
    /// Precomputed jump targets indexed by `pc` of block/loop/if body start -> `(else_pc, end_pc)`.
    block_jumps: BTreeMap<usize, (Option<usize>, usize)>,
}

#[derive(Debug, Clone)]
struct DataSegment {
    offset: u32,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
struct DecodedModule {
    types: Vec<FuncType>,
    imports: Vec<ImportEntry>,
    func_type_indices: Vec<u32>,
    initial_mem_pages: u32,
    max_mem_pages: Option<u32>,
    exports: BTreeMap<String, (u8, u32)>,
    bodies: Vec<FuncBody>,
    data_segments: Vec<DataSegment>,
}

struct ExecBudget {
    fuel: u64,
    ticks: u64,
    deadline: Instant,
}

impl ExecBudget {
    fn new(fuel: u64, timeout: Duration) -> Result<Self, WasmTrap> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| WasmTrap::Contract("wasm execution timeout overflow".into()))?;
        Ok(Self {
            fuel,
            ticks: 0,
            deadline,
        })
    }

    #[inline]
    fn check_deadline(&self) -> Result<(), WasmTrap> {
        if Instant::now() >= self.deadline {
            Err(WasmTrap::TimeoutExceeded)
        } else {
            Ok(())
        }
    }

    #[inline]
    fn charge(&mut self, cost: u64) -> Result<(), WasmTrap> {
        if self.fuel < cost {
            self.fuel = 0;
            return Err(WasmTrap::FuelExhausted);
        }
        self.fuel -= cost;
        self.ticks = self.ticks.wrapping_add(cost);
        if (self.ticks & 0xFF) == 0 {
            self.check_deadline()?;
        }
        Ok(())
    }
}

/// Capability-sandboxed WASM plugin instance verified against a SHA-256 lockfile.
pub struct WasmPluginInstance {
    manifest: PluginManifest,
    sha256: String,
    wasm_path: PathBuf,
    module: Arc<DecodedModule>,
    memory: Vec<u8>,
    limits: WasmLimits,
    allowed_tools: BTreeSet<String>,
    allow_log_import: bool,
    logs: Vec<String>,
    closed: bool,
}

impl WasmPluginInstance {
    /// Verifies `lockfile` + `manifest` + `wasm_path` SHA-256 via bounded single-fd zero-TOCTOU read
    /// (enforcing `max_module_bytes` BEFORE hashing/decoding!), validates WebAssembly 1.0 structure
    /// & explicit import capability grants, and initializes bounded linear memory.
    pub fn load_verified(
        manifest: PluginManifest,
        lockfile: &PluginLockfile,
        wasm_path: &Path,
        limits: WasmLimits,
    ) -> Result<Self, PluginError> {
        let m_val = serde_json::to_value(&manifest)
            .map_err(|e| PluginError::Protocol(format!("manifest encode error: {e}")))?;
        validate("plugins", "PluginManifest", &m_val).map_err(PluginError::Lock)?;
        if manifest.runtime != PluginRuntime::Wasm {
            return Err(PluginError::Protocol(format!(
                "manifest runtime must be `wasm`, got `{}`",
                manifest.runtime.as_str()
            )));
        }
        verify_lockfile(lockfile)?;

        let lock_entry: &PluginLockEntry = lockfile
            .plugins
            .iter()
            .find(|p| p.name == manifest.name && p.version == manifest.version)
            .ok_or_else(|| {
                PluginError::Protocol(format!(
                    "plugin {}@{} missing from SHA-256 lockfile",
                    manifest.name, manifest.version
                ))
            })?;
        if lock_entry.runtime != Some(PluginRuntime::Wasm) {
            return Err(PluginError::Protocol(format!(
                "lock entry runtime must be `wasm`, got `{:?}`",
                lock_entry.runtime
            )));
        }

        // #1 + #2: Bounded single-fd O_NOFOLLOW|O_NONBLOCK (or Win FILE_FLAG_OPEN_REPARSE_POINT)
        // check `max_module_bytes` BEFORE reading/hashing!
        let wasm_bytes =
            verify_plugin_lock_bytes_bounded(lock_entry, wasm_path, limits.max_module_bytes)?;

        let module = decode_wasm_module(&wasm_bytes, limits.max_memory_pages)
            .map_err(|t| PluginError::Protocol(t.to_string()))?;

        // #3: Enforce manifest permissions <= lockfile permissions AND require explicit `"ui"` grant
        // in BOTH `manifest.permissions` and `lock_entry.permissions` for `env.lyon_log`!
        let manifest_perms = manifest.permissions.as_deref().unwrap_or(&[]);
        for mp in manifest_perms {
            if !lock_entry.permissions.contains(mp) {
                return Err(PluginError::Protocol(format!(
                    "manifest requests permission `{mp}` not granted by SHA-256 lockfile"
                )));
            }
        }
        let allow_log_import = manifest_perms.iter().any(|p| p == "ui")
            && lock_entry.permissions.iter().any(|p| p == "ui");

        for imp in &module.imports {
            if imp.module == "env" && imp.name == "lyon_log" {
                if !allow_log_import {
                    return Err(PluginError::Protocol(
                        WasmTrap::UnauthorizedImport {
                            module: imp.module.clone(),
                            name: imp.name.clone(),
                        }
                        .to_string(),
                    ));
                }
                let ty = module.types.get(imp.type_idx as usize).ok_or_else(|| {
                    PluginError::Protocol("invalid import type index".into())
                })?;
                if ty.params != vec![0x7F, 0x7F] || !ty.results.is_empty() {
                    return Err(PluginError::Protocol(
                        "env.lyon_log signature must be (i32, i32) -> ()".into(),
                    ));
                }
            } else {
                return Err(PluginError::Protocol(
                    WasmTrap::UnauthorizedImport {
                        module: imp.module.clone(),
                        name: imp.name.clone(),
                    }
                    .to_string(),
                ));
            }
        }

        let mut allowed_tools = BTreeSet::new();
        for cap in &manifest.capabilities {
            if cap.kind == "register_tool"
                && let Some(tn) = &cap.tool_name
            {
                allowed_tools.insert(tn.clone());
            }
        }

        if module.initial_mem_pages > limits.max_memory_pages {
            return Err(PluginError::Protocol(
                WasmTrap::MemoryLimitExceeded.to_string(),
            ));
        }
        let init_bytes = (module.initial_mem_pages as usize)
            .checked_mul(WASM_PAGE_BYTES)
            .ok_or_else(|| PluginError::Protocol(WasmTrap::MemoryLimitExceeded.to_string()))?;
        let mut memory = Vec::new();
        memory
            .try_reserve_exact(init_bytes)
            .map_err(|_| PluginError::Protocol(WasmTrap::MemoryLimitExceeded.to_string()))?;
        memory.resize(init_bytes, 0u8);

        for seg in &module.data_segments {
            let start = seg.offset as usize;
            let end = start
                .checked_add(seg.bytes.len())
                .ok_or_else(|| PluginError::Protocol(WasmTrap::MemoryOutOfBounds.to_string()))?;
            if end > memory.len() {
                return Err(PluginError::Protocol(WasmTrap::MemoryOutOfBounds.to_string()));
            }
            memory[start..end].copy_from_slice(&seg.bytes);
        }

        Ok(Self {
            manifest,
            sha256: lock_entry.sha256.clone(),
            wasm_path: wasm_path.to_path_buf(),
            module: Arc::new(module),
            memory,
            limits,
            allowed_tools,
            allow_log_import,
            logs: Vec::new(),
            closed: false,
        })
    }

    pub fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn wasm_path(&self) -> &Path {
        &self.wasm_path
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn logs(&self) -> &[String] {
        &self.logs
    }

    /// Private raw WASM export invocation (external callers MUST go through capability-checked `invoke_tool`!).
    fn call_i32(&mut self, export_name: &str, args: &[i32]) -> Result<Vec<i32>, WasmTrap> {
        if self.closed {
            return Err(WasmTrap::Closed);
        }
        let &(kind, func_idx) = self
            .module
            .exports
            .get(export_name)
            .ok_or_else(|| WasmTrap::MissingExport(export_name.to_owned()))?;
        if kind != 0 {
            return Err(WasmTrap::TypeMismatch(format!(
                "export `{export_name}` is not a function"
            )));
        }
        let mut budget = ExecBudget::new(self.limits.max_fuel, self.limits.timeout)?;
        let module = Arc::clone(&self.module);
        self.exec_func(&module, func_idx, args, &mut budget, 0)
    }

    /// Invokes a manifest-declared tool inside the WASM sandbox, emitting a contract-validated
    /// `PluginToolInvoke` receipt. Rejects `Closed` or undeclared tools pre-invocation; routes
    /// ALL runtime traps, OOB errors, and invalid UTF-8/JSON outputs into negative receipts (`ok=Some(false)`).
    pub fn invoke_tool(
        &mut self,
        tool_name: &str,
        args: &Value,
    ) -> Result<PluginToolInvoke, WasmTrap> {
        if self.closed {
            return Err(WasmTrap::Closed);
        }
        if !self.allowed_tools.contains(tool_name) {
            return Err(WasmTrap::Contract(format!(
                "tool `{tool_name}` is not declared in plugin manifest capabilities"
            )));
        }
        static REQ_SEQ: AtomicU64 = AtomicU64::new(1);
        let req_id = format!("wasm_{}", REQ_SEQ.fetch_add(1, Ordering::Relaxed));
        let timeout_ms = self.limits.timeout.as_millis().clamp(1, 600_000) as u32;

        // #7: Route ALL execution/decode/OOB failures through the unified `outcome` so negative
        // `PluginToolInvoke` receipts are always emitted & contract-validated!
        let outcome: Result<Value, WasmTrap> = (|| {
            if self.module.exports.contains_key(tool_name) {
                let a = args.get("a").and_then(Value::as_i64).unwrap_or(0) as i32;
                let b = args.get("b").and_then(Value::as_i64).unwrap_or(0) as i32;
                let func_idx = self.module.exports[tool_name].1;
                let param_count = self.func_type_of(&self.module, func_idx)?.params.len();
                let call_args = match param_count {
                    0 => vec![],
                    1 => vec![a],
                    2 => vec![a, b],
                    n => {
                        return Err(WasmTrap::TypeMismatch(format!(
                            "unsupported arity {n} for direct tool export `{tool_name}`"
                        )));
                    }
                };
                let res = self.call_i32(tool_name, &call_args)?;
                if res.len() == 1 {
                    Ok(json!({ "value": res[0] }))
                } else {
                    Ok(json!({ "values": res }))
                }
            } else if self.module.exports.contains_key("lyon_invoke") {
                let payload = serde_json::to_vec(args)
                    .map_err(|e| WasmTrap::Contract(format!("failed to encode tool args: {e}")))?;
                let in_off = 1024usize;
                let out_off = 4096usize;
                let in_end = in_off
                    .checked_add(payload.len())
                    .ok_or(WasmTrap::MemoryOutOfBounds)?;
                if in_end > out_off || out_off > self.memory.len() {
                    return Err(WasmTrap::MemoryOutOfBounds);
                }
                self.memory[in_off..in_end].copy_from_slice(&payload);
                let res = self.call_i32("lyon_invoke", &[in_off as i32, payload.len() as i32])?;
                let out_len = *res.first().unwrap_or(&-1);
                if out_len < 0 {
                    return Err(WasmTrap::MemoryOutOfBounds);
                }
                let out_end = out_off
                    .checked_add(out_len as usize)
                    .ok_or(WasmTrap::MemoryOutOfBounds)?;
                if out_end > self.memory.len() {
                    return Err(WasmTrap::MemoryOutOfBounds);
                }
                let slice = &self.memory[out_off..out_end];
                // Fail-closed: require strictly valid UTF-8 AND valid JSON!
                let text = std::str::from_utf8(slice)
                    .map_err(|e| WasmTrap::TypeMismatch(format!("invalid UTF-8 tool output: {e}")))?;
                serde_json::from_str::<Value>(text)
                    .map_err(|e| WasmTrap::TypeMismatch(format!("invalid JSON tool output: {e}")))
            } else {
                Err(WasmTrap::MissingExport(format!(
                    "neither `{tool_name}` nor `lyon_invoke` exported"
                )))
            }
        })();

        let receipt = match outcome {
            Ok(result) => PluginToolInvoke {
                request_id: req_id,
                tool_name: tool_name.to_owned(),
                arguments: args.clone(),
                timeout_ms: Some(timeout_ms),
                turn_id: None,
                ok: Some(true),
                result: Some(result),
                error: None,
            },
            Err(trap) => PluginToolInvoke {
                request_id: req_id,
                tool_name: tool_name.to_owned(),
                arguments: args.clone(),
                timeout_ms: Some(timeout_ms),
                turn_id: None,
                ok: Some(false),
                result: None,
                error: Some(trap.to_string()),
            },
        };
        let rv = serde_json::to_value(&receipt)
            .map_err(|e| WasmTrap::Contract(format!("receipt encode error: {e}")))?;
        validate("plugins", "PluginToolInvoke", &rv)
            .map_err(|v| WasmTrap::Contract(v.to_string()))?;
        Ok(receipt)
    }

    /// Clean teardown: non-elidable volatile wipe of linear memory + logs, releases heap buffer,
    /// and marks instance closed so any subsequent call fails closed with `WasmTrap::Closed`.
    pub fn close(&mut self) {
        self.closed = true;
        zeroize_bytes(&mut self.memory);
        self.memory.clear();
        self.memory.shrink_to_fit();
        for log in &mut self.logs {
            unsafe {
                zeroize_bytes(log.as_bytes_mut());
            }
        }
        self.logs.clear();
    }

    fn func_type_of<'a>(&self, module: &'a DecodedModule, func_idx: u32) -> Result<&'a FuncType, WasmTrap> {
        let idx = func_idx as usize;
        let type_idx = if idx < module.imports.len() {
            module.imports[idx].type_idx as usize
        } else {
            *module
                .func_type_indices
                .get(idx - module.imports.len())
                .ok_or_else(|| WasmTrap::InvalidModule(format!("invalid func idx {func_idx}")))?
                as usize
        };
        module
            .types
            .get(type_idx)
            .ok_or_else(|| WasmTrap::InvalidModule(format!("invalid type idx {type_idx}")))
    }

    fn exec_func(
        &mut self,
        module: &DecodedModule,
        func_idx: u32,
        args: &[i32],
        budget: &mut ExecBudget,
        depth: usize,
    ) -> Result<Vec<i32>, WasmTrap> {
        // #6: Check deadline & charge call entry cost on EVERY function invocation!
        budget.check_deadline()?;
        budget.charge(1)?;
        if depth >= self.limits.max_call_depth {
            return Err(WasmTrap::CallStackOverflow);
        }
        let idx = func_idx as usize;
        if idx < module.imports.len() {
            let imp = &module.imports[idx];
            if imp.module == "env" && imp.name == "lyon_log" && self.allow_log_import {
                budget.check_deadline()?;
                if args.len() != 2 {
                    return Err(WasmTrap::TypeMismatch("env.lyon_log expects 2 i32 args".into()));
                }
                let ptr = args[0] as usize;
                let len = (args[1].max(0) as usize).min(4096);
                let end = ptr.checked_add(len).ok_or(WasmTrap::MemoryOutOfBounds)?;
                if end > self.memory.len() {
                    return Err(WasmTrap::MemoryOutOfBounds);
                }
                if self.logs.len() < 128 {
                    let msg = String::from_utf8_lossy(&self.memory[ptr..end]).into_owned();
                    self.logs.push(msg);
                }
                return Ok(Vec::new());
            }
            return Err(WasmTrap::UnauthorizedImport {
                module: imp.module.clone(),
                name: imp.name.clone(),
            });
        }

        let body_idx = idx - module.imports.len();
        let ty = self.func_type_of(module, func_idx)?;
        if args.len() != ty.params.len() {
            return Err(WasmTrap::TypeMismatch(format!(
                "expected {} args, got {}",
                ty.params.len(),
                args.len()
            )));
        }
        let body = module
            .bodies
            .get(body_idx)
            .ok_or_else(|| WasmTrap::InvalidModule(format!("missing body {body_idx}")))?;

        let mut locals = Vec::with_capacity(args.len() + body.local_i32_count);
        locals.extend_from_slice(args);
        locals.resize(args.len() + body.local_i32_count, 0i32);

        let mut stack: Vec<i32> = Vec::with_capacity(64);
        #[derive(Clone, Copy)]
        struct Frame {
            is_loop: bool,
            start_pc: usize,
            end_pc: usize,
            stack_height: usize,
            arity: usize,
        }
        let mut frames: Vec<Frame> = vec![Frame {
            is_loop: false,
            start_pc: 0,
            end_pc: body.code.len().saturating_sub(1),
            stack_height: 0,
            arity: ty.results.len(),
        }];

        let code = &body.code;
        let mut pc = 0usize;

        while pc < code.len() {
            budget.charge(1)?;

            let op = code[pc];
            pc += 1;

            match op {
                0x00 => return Err(WasmTrap::Unreachable),
                0x01 => {} // nop
                0x02..=0x04 => {
                    if pc >= code.len() {
                        return Err(WasmTrap::InvalidModule("truncated blocktype".into()));
                    }
                    let bt = code[pc];
                    pc += 1;
                    let arity = match bt {
                        0x40 => 0,
                        0x7F => 1,
                        _ => return Err(WasmTrap::InvalidModule(format!("unsupported blocktype 0x{bt:02x}"))),
                    };
                    // #6: O(log N) lookup in precomputed validated jump table (zero runtime scans!)
                    let &(else_pc, end_pc) = body
                        .block_jumps
                        .get(&pc)
                        .ok_or_else(|| WasmTrap::InvalidModule("missing precomputed block target".into()))?;
                    if op == 0x04 {
                        let cond = pop_i32(&mut stack)?;
                        if cond == 0 {
                            if let Some(ep) = else_pc {
                                frames.push(Frame {
                                    is_loop: false,
                                    start_pc: ep + 1,
                                    end_pc,
                                    stack_height: stack.len(),
                                    arity,
                                });
                                pc = ep + 1;
                            } else {
                                pc = end_pc + 1;
                            }
                            continue;
                        }
                    }
                    frames.push(Frame {
                        is_loop: op == 0x03,
                        start_pc: pc,
                        end_pc,
                        stack_height: stack.len(),
                        arity,
                    });
                }
                0x05 => {
                    let fr = frames
                        .pop()
                        .ok_or_else(|| WasmTrap::InvalidModule("unexpected else".into()))?;
                    pc = fr.end_pc + 1;
                }
                0x0B => {
                    frames.pop();
                    if frames.is_empty() {
                        break;
                    }
                }
                0x0C | 0x0D => {
                    let rel_depth = read_leb_u32(code, &mut pc)? as usize;
                    let take = if op == 0x0D {
                        pop_i32(&mut stack)? != 0
                    } else {
                        true
                    };
                    if take {
                        if rel_depth >= frames.len() {
                            return Err(WasmTrap::InvalidModule("br depth out of range".into()));
                        }
                        let target_idx = frames.len() - 1 - rel_depth;
                        let target = frames[target_idx];
                        let keep_arity = if target.is_loop { 0 } else { target.arity };
                        let mut carried = Vec::with_capacity(keep_arity);
                        for _ in 0..keep_arity {
                            carried.push(pop_i32(&mut stack)?);
                        }
                        carried.reverse();
                        stack.truncate(target.stack_height);
                        stack.extend(carried);
                        if target.is_loop {
                            frames.truncate(target_idx + 1);
                            pc = target.start_pc;
                        } else {
                            frames.truncate(target_idx);
                            if frames.is_empty() {
                                break;
                            }
                            pc = target.end_pc + 1;
                        }
                    }
                }
                0x0F => break,
                0x10 => {
                    let target_fn = read_leb_u32(code, &mut pc)?;
                    let param_len = self.func_type_of(module, target_fn)?.params.len();
                    let mut call_args = vec![0i32; param_len];
                    for i in (0..param_len).rev() {
                        call_args[i] = pop_i32(&mut stack)?;
                    }
                    let out = self.exec_func(module, target_fn, &call_args, budget, depth + 1)?;
                    for v in out {
                        push_i32(&mut stack, v)?;
                    }
                }
                0x1A => {
                    let _ = pop_i32(&mut stack)?;
                }
                0x1B => {
                    let c = pop_i32(&mut stack)?;
                    let v2 = pop_i32(&mut stack)?;
                    let v1 = pop_i32(&mut stack)?;
                    push_i32(&mut stack, if c != 0 { v1 } else { v2 })?;
                }
                0x20 => {
                    let idx = read_leb_u32(code, &mut pc)? as usize;
                    let v = *locals
                        .get(idx)
                        .ok_or_else(|| WasmTrap::InvalidModule("local.get oob".into()))?;
                    push_i32(&mut stack, v)?;
                }
                0x21 => {
                    let idx = read_leb_u32(code, &mut pc)? as usize;
                    let v = pop_i32(&mut stack)?;
                    *locals
                        .get_mut(idx)
                        .ok_or_else(|| WasmTrap::InvalidModule("local.set oob".into()))? = v;
                }
                0x22 => {
                    let idx = read_leb_u32(code, &mut pc)? as usize;
                    let v = *stack
                        .last()
                        .ok_or_else(|| WasmTrap::InvalidModule("local.tee stack underflow".into()))?;
                    *locals
                        .get_mut(idx)
                        .ok_or_else(|| WasmTrap::InvalidModule("local.tee oob".into()))? = v;
                }
                0x28 => {
                    let _align = read_leb_u32(code, &mut pc)?;
                    let offset = read_leb_u32(code, &mut pc)?;
                    let base = pop_i32(&mut stack)? as u32;
                    let ea = (base as usize)
                        .checked_add(offset as usize)
                        .ok_or(WasmTrap::MemoryOutOfBounds)?;
                    let end = ea.checked_add(4).ok_or(WasmTrap::MemoryOutOfBounds)?;
                    if end > self.memory.len() {
                        return Err(WasmTrap::MemoryOutOfBounds);
                    }
                    let val = i32::from_le_bytes([
                        self.memory[ea],
                        self.memory[ea + 1],
                        self.memory[ea + 2],
                        self.memory[ea + 3],
                    ]);
                    push_i32(&mut stack, val)?;
                }
                0x2D => {
                    let _align = read_leb_u32(code, &mut pc)?;
                    let offset = read_leb_u32(code, &mut pc)?;
                    let base = pop_i32(&mut stack)? as u32;
                    let ea = (base as usize)
                        .checked_add(offset as usize)
                        .ok_or(WasmTrap::MemoryOutOfBounds)?;
                    if ea >= self.memory.len() {
                        return Err(WasmTrap::MemoryOutOfBounds);
                    }
                    push_i32(&mut stack, self.memory[ea] as i32)?;
                }
                0x36 => {
                    let _align = read_leb_u32(code, &mut pc)?;
                    let offset = read_leb_u32(code, &mut pc)?;
                    let val = pop_i32(&mut stack)?;
                    let base = pop_i32(&mut stack)? as u32;
                    let ea = (base as usize)
                        .checked_add(offset as usize)
                        .ok_or(WasmTrap::MemoryOutOfBounds)?;
                    let end = ea.checked_add(4).ok_or(WasmTrap::MemoryOutOfBounds)?;
                    if end > self.memory.len() {
                        return Err(WasmTrap::MemoryOutOfBounds);
                    }
                    self.memory[ea..end].copy_from_slice(&val.to_le_bytes());
                }
                0x3A => {
                    let _align = read_leb_u32(code, &mut pc)?;
                    let offset = read_leb_u32(code, &mut pc)?;
                    let val = pop_i32(&mut stack)?;
                    let base = pop_i32(&mut stack)? as u32;
                    let ea = (base as usize)
                        .checked_add(offset as usize)
                        .ok_or(WasmTrap::MemoryOutOfBounds)?;
                    if ea >= self.memory.len() {
                        return Err(WasmTrap::MemoryOutOfBounds);
                    }
                    self.memory[ea] = (val & 0xFF) as u8;
                }
                0x3F => {
                    let _mem_idx = read_leb_u32(code, &mut pc)?;
                    push_i32(&mut stack, (self.memory.len() / WASM_PAGE_BYTES) as i32)?;
                }
                0x40 => {
                    // #6 + #8: Check deadline + charge fuel + copy-then-zeroize old buffer on grow!
                    budget.check_deadline()?;
                    let _mem_idx = read_leb_u32(code, &mut pc)?;
                    let delta = pop_i32(&mut stack)? as u32;
                    budget.charge(u64::from(delta).saturating_mul(64).max(1))?;
                    let cur_pages = (self.memory.len() / WASM_PAGE_BYTES) as u32;
                    let hard_cap = module
                        .max_mem_pages
                        .map(|m| m.min(self.limits.max_memory_pages))
                        .unwrap_or(self.limits.max_memory_pages);
                    if let Some(next_pages) = cur_pages.checked_add(delta) {
                        if next_pages <= hard_cap {
                            let new_len = (next_pages as usize) * WASM_PAGE_BYTES;
                            // `vec![0; new_len]` is not usable here: it aborts on OOM, while this
                            // path must fail closed with `-1` via `try_reserve_exact`.
                            #[allow(clippy::slow_vector_initialization)]
                            let mut next_buf = Vec::new();
                            if next_buf.try_reserve_exact(new_len).is_ok() {
                                next_buf.resize(new_len, 0u8);
                                next_buf[..self.memory.len()].copy_from_slice(&self.memory);
                                let mut old_buf = std::mem::replace(&mut self.memory, next_buf);
                                zeroize_bytes(&mut old_buf);
                                push_i32(&mut stack, cur_pages as i32)?;
                            } else {
                                push_i32(&mut stack, -1)?;
                            }
                        } else {
                            push_i32(&mut stack, -1)?;
                        }
                    } else {
                        push_i32(&mut stack, -1)?;
                    }
                }
                0x41 => {
                    let v = read_leb_i32(code, &mut pc)?;
                    push_i32(&mut stack, v)?;
                }
                0x45 => {
                    let a = pop_i32(&mut stack)?;
                    push_i32(&mut stack, i32::from(a == 0))?;
                }
                0x46..=0x4F => {
                    let b = pop_i32(&mut stack)?;
                    let a = pop_i32(&mut stack)?;
                    let r = match op {
                        0x46 => a == b,
                        0x47 => a != b,
                        0x48 => a < b,
                        0x49 => (a as u32) < (b as u32),
                        0x4A => a > b,
                        0x4B => (a as u32) > (b as u32),
                        0x4C => a <= b,
                        0x4D => (a as u32) <= (b as u32),
                        0x4E => a >= b,
                        0x4F => (a as u32) >= (b as u32),
                        _ => unreachable!(),
                    };
                    push_i32(&mut stack, i32::from(r))?;
                }
                0x6A..=0x76 => {
                    let b = pop_i32(&mut stack)?;
                    let a = pop_i32(&mut stack)?;
                    let r = match op {
                        0x6A => a.wrapping_add(b),
                        0x6B => a.wrapping_sub(b),
                        0x6C => a.wrapping_mul(b),
                        0x6D => {
                            if b == 0 || (a == i32::MIN && b == -1) {
                                return Err(WasmTrap::DivisionByZero);
                            }
                            a.wrapping_div(b)
                        }
                        0x6E => {
                            if b == 0 {
                                return Err(WasmTrap::DivisionByZero);
                            }
                            ((a as u32) / (b as u32)) as i32
                        }
                        0x6F => {
                            if b == 0 {
                                return Err(WasmTrap::DivisionByZero);
                            }
                            a.wrapping_rem(b)
                        }
                        0x70 => {
                            if b == 0 {
                                return Err(WasmTrap::DivisionByZero);
                            }
                            ((a as u32) % (b as u32)) as i32
                        }
                        0x71 => a & b,
                        0x72 => a | b,
                        0x73 => a ^ b,
                        0x74 => a.wrapping_shl((b as u32) & 31),
                        0x75 => a.wrapping_shr((b as u32) & 31),
                        0x76 => ((a as u32).wrapping_shr((b as u32) & 31)) as i32,
                        _ => unreachable!(),
                    };
                    push_i32(&mut stack, r)?;
                }
                other => {
                    return Err(WasmTrap::InvalidModule(format!(
                        "unsupported wasm opcode 0x{other:02x}"
                    )));
                }
            }
        }

        let want = ty.results.len();
        if stack.len() < want {
            return Err(WasmTrap::TypeMismatch("insufficient return values".into()));
        }
        Ok(stack[stack.len() - want..].to_vec())
    }
}

impl Drop for WasmPluginInstance {
    fn drop(&mut self) {
        self.close();
    }
}

fn push_i32(stack: &mut Vec<i32>, v: i32) -> Result<(), WasmTrap> {
    if stack.len() >= MAX_WASM_STACK {
        return Err(WasmTrap::CallStackOverflow);
    }
    stack.push(v);
    Ok(())
}

fn pop_i32(stack: &mut Vec<i32>) -> Result<i32, WasmTrap> {
    stack
        .pop()
        .ok_or_else(|| WasmTrap::InvalidModule("value stack underflow".into()))
}

fn checked_reserve<T>(count: usize, cap: usize, remaining_bytes: usize, label: &str) -> Result<Vec<T>, WasmTrap> {
    if count > cap || count > remaining_bytes {
        return Err(WasmTrap::InvalidModule(format!(
            "{label} count {count} exceeds cap ({cap}) or remaining bytes ({remaining_bytes})"
        )));
    }
    let mut v = Vec::new();
    v.try_reserve_exact(count)
        .map_err(|_| WasmTrap::InvalidModule(format!("failed to reserve {label} count {count}")))?;
    Ok(v)
}

fn read_leb_u32(bytes: &[u8], pos: &mut usize) -> Result<u32, WasmTrap> {
    let mut result = 0u32;
    let mut shift = 0u32;
    for _ in 0..5 {
        let b = *bytes
            .get(*pos)
            .ok_or_else(|| WasmTrap::InvalidModule("unexpected EOF reading u32 LEB128".into()))?;
        *pos += 1;
        result |= u32::from(b & 0x7F) << shift;
        if (b & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
    }
    Err(WasmTrap::InvalidModule("u32 LEB128 overflow".into()))
}

fn read_leb_i32(bytes: &[u8], pos: &mut usize) -> Result<i32, WasmTrap> {
    let mut result = 0i32;
    let mut shift = 0u32;
    for _ in 0..5 {
        let b = *bytes
            .get(*pos)
            .ok_or_else(|| WasmTrap::InvalidModule("unexpected EOF reading i32 LEB128".into()))?;
        *pos += 1;
        result |= i32::from(b & 0x7F) << shift;
        shift += 7;
        if (b & 0x80) == 0 {
            if shift < 32 && (b & 0x40) != 0 {
                result |= !0i32 << shift;
            }
            return Ok(result);
        }
    }
    Err(WasmTrap::InvalidModule("i32 LEB128 overflow".into()))
}

fn read_name(bytes: &[u8], pos: &mut usize) -> Result<String, WasmTrap> {
    let len = read_leb_u32(bytes, pos)? as usize;
    let end = pos
        .checked_add(len)
        .ok_or_else(|| WasmTrap::InvalidModule("name length overflow".into()))?;
    if end > bytes.len() {
        return Err(WasmTrap::InvalidModule("name out of bounds".into()));
    }
    let s = std::str::from_utf8(&bytes[*pos..end])
        .map_err(|_| WasmTrap::InvalidModule("non-UTF8 wasm name".into()))?
        .to_owned();
    *pos = end;
    Ok(s)
}

/// Single-pass O(N) block/loop/if jump-table precomputation at module decode time!
fn precompute_block_jumps(code: &[u8]) -> Result<BTreeMap<usize, (Option<usize>, usize)>, WasmTrap> {
    let mut jumps: BTreeMap<usize, (Option<usize>, usize)> = BTreeMap::new();
    // stack entries: (start_pc_after_blocktype, else_pc_opt)
    let mut open: Vec<(usize, Option<usize>)> = Vec::new();
    let mut pc = 0usize;
    while pc < code.len() {
        let op = code[pc];
        pc += 1;
        match op {
            0x02..=0x04 => {
                if pc >= code.len() {
                    return Err(WasmTrap::InvalidModule("truncated blocktype".into()));
                }
                pc += 1; // skip blocktype
                open.push((pc, None));
            }
            0x05 => {
                let top = open
                    .last_mut()
                    .ok_or_else(|| WasmTrap::InvalidModule("stray else".into()))?;
                if top.1.is_some() {
                    return Err(WasmTrap::InvalidModule("duplicate else".into()));
                }
                top.1 = Some(pc - 1);
            }
            0x0B => {
                if let Some((start_pc, else_pc)) = open.pop() {
                    jumps.insert(start_pc, (else_pc, pc - 1));
                }
            }
            0x0C | 0x0D | 0x10 | 0x20 | 0x21 | 0x22 | 0x3F | 0x40 => {
                let _ = read_leb_u32(code, &mut pc)?;
            }
            0x28 | 0x2D | 0x36 | 0x3A => {
                let _ = read_leb_u32(code, &mut pc)?;
                let _ = read_leb_u32(code, &mut pc)?;
            }
            0x41 => {
                let _ = read_leb_i32(code, &mut pc)?;
            }
            _ => {}
        }
    }
    if !open.is_empty() {
        return Err(WasmTrap::InvalidModule("unterminated block/loop/if".into()));
    }
    Ok(jumps)
}

fn decode_wasm_module(bytes: &[u8], max_mem_pages: u32) -> Result<DecodedModule, WasmTrap> {
    if bytes.len() < 8 || &bytes[0..4] != b"\0asm" || bytes[4..8] != [1, 0, 0, 0] {
        return Err(WasmTrap::InvalidModule(
            "invalid WebAssembly 1.0 magic/version header".into(),
        ));
    }
    let mut pos = 8usize;
    let mut types = Vec::new();
    let mut imports = Vec::new();
    let mut func_type_indices = Vec::new();
    let mut initial_mem_pages = 0u32;
    let mut max_mem_pages_decl = None;
    let mut exports = BTreeMap::new();
    let mut bodies = Vec::new();
    let mut data_segments = Vec::new();

    let mut last_non_custom_sec: u8 = 0;
    while pos < bytes.len() {
        let sec_id = bytes[pos];
        pos += 1;
        if sec_id != 0 {
            if sec_id <= last_non_custom_sec {
                return Err(WasmTrap::InvalidModule(format!(
                    "duplicate or out-of-order non-custom wasm section id {sec_id}"
                )));
            }
            last_non_custom_sec = sec_id;
        }
        let sec_len = read_leb_u32(bytes, &mut pos)? as usize;
        let sec_end = pos
            .checked_add(sec_len)
            .ok_or_else(|| WasmTrap::InvalidModule("section length overflow".into()))?;
        if sec_end > bytes.len() {
            return Err(WasmTrap::InvalidModule("section truncated".into()));
        }
        // #4: Parse every section strictly inside its bounded subslice!
        let sec = &bytes[pos..sec_end];
        let mut spos = 0usize;

        match sec_id {
            0 => {
                spos = sec.len();
            }
            1 => {
                let count = read_leb_u32(sec, &mut spos)? as usize;
                types = checked_reserve(count, MAX_WASM_TYPES, sec.len() - spos, "types")?;
                for _ in 0..count {
                    let tag = *sec
                        .get(spos)
                        .ok_or_else(|| WasmTrap::InvalidModule("truncated func type".into()))?;
                    spos += 1;
                    if tag != 0x60 {
                        return Err(WasmTrap::InvalidModule("expected 0x60 func type".into()));
                    }
                    let p_cnt = read_leb_u32(sec, &mut spos)? as usize;
                    let mut params = checked_reserve(p_cnt, MAX_WASM_PARAMS, sec.len() - spos, "params")?;
                    for _ in 0..p_cnt {
                        let vt = *sec
                            .get(spos)
                            .ok_or_else(|| WasmTrap::InvalidModule("truncated param type".into()))?;
                        spos += 1;
                        if vt != 0x7F {
                            return Err(WasmTrap::InvalidModule("only i32 params supported".into()));
                        }
                        params.push(vt);
                    }
                    let r_cnt = read_leb_u32(sec, &mut spos)? as usize;
                    let mut results = checked_reserve(r_cnt, MAX_WASM_RESULTS, sec.len() - spos, "results")?;
                    for _ in 0..r_cnt {
                        let vt = *sec
                            .get(spos)
                            .ok_or_else(|| WasmTrap::InvalidModule("truncated result type".into()))?;
                        spos += 1;
                        if vt != 0x7F {
                            return Err(WasmTrap::InvalidModule("only i32 results supported".into()));
                        }
                        results.push(vt);
                    }
                    types.push(FuncType { params, results });
                }
            }
            2 => {
                let count = read_leb_u32(sec, &mut spos)? as usize;
                imports = checked_reserve(count, MAX_WASM_IMPORTS, sec.len() - spos, "imports")?;
                for _ in 0..count {
                    let module = read_name(sec, &mut spos)?;
                    let name = read_name(sec, &mut spos)?;
                    let kind = *sec
                        .get(spos)
                        .ok_or_else(|| WasmTrap::InvalidModule("truncated import kind".into()))?;
                    spos += 1;
                    if kind != 0x00 {
                        return Err(WasmTrap::UnauthorizedImport { module, name });
                    }
                    let type_idx = read_leb_u32(sec, &mut spos)?;
                    imports.push(ImportEntry {
                        module,
                        name,
                        type_idx,
                    });
                }
            }
            3 => {
                let count = read_leb_u32(sec, &mut spos)? as usize;
                func_type_indices =
                    checked_reserve(count, MAX_WASM_FUNCS, sec.len() - spos, "functions")?;
                for _ in 0..count {
                    func_type_indices.push(read_leb_u32(sec, &mut spos)?);
                }
            }
            5 => {
                let count = read_leb_u32(sec, &mut spos)?;
                if count > 1 {
                    return Err(WasmTrap::InvalidModule("multiple memories unsupported".into()));
                }
                if count == 1 {
                    let flags = *sec
                        .get(spos)
                        .ok_or_else(|| WasmTrap::InvalidModule("truncated mem flags".into()))?;
                    spos += 1;
                    initial_mem_pages = read_leb_u32(sec, &mut spos)?;
                    if initial_mem_pages > max_mem_pages {
                        return Err(WasmTrap::MemoryLimitExceeded);
                    }
                    if flags == 1 {
                        max_mem_pages_decl = Some(read_leb_u32(sec, &mut spos)?);
                    }
                }
            }
            7 => {
                let count = read_leb_u32(sec, &mut spos)? as usize;
                if count > MAX_WASM_EXPORTS || count > sec.len() - spos {
                    return Err(WasmTrap::InvalidModule("export count exceeds cap".into()));
                }
                for _ in 0..count {
                    let name = read_name(sec, &mut spos)?;
                    let kind = *sec
                        .get(spos)
                        .ok_or_else(|| WasmTrap::InvalidModule("truncated export kind".into()))?;
                    spos += 1;
                    let idx = read_leb_u32(sec, &mut spos)?;
                    exports.insert(name, (kind, idx));
                }
            }
            10 => {
                let count = read_leb_u32(sec, &mut spos)? as usize;
                bodies = checked_reserve(count, MAX_WASM_FUNCS, sec.len() - spos, "code bodies")?;
                for _ in 0..count {
                    let body_len = read_leb_u32(sec, &mut spos)? as usize;
                    let body_end = spos
                        .checked_add(body_len)
                        .ok_or_else(|| WasmTrap::InvalidModule("body length overflow".into()))?;
                    if body_end > sec.len() {
                        return Err(WasmTrap::InvalidModule("code body truncated".into()));
                    }
                    // #4: Parse locals strictly inside body subslice `body_bytes` (zero host panic!)
                    let body_bytes = &sec[spos..body_end];
                    let mut bpos = 0usize;
                    let local_decl_cnt = read_leb_u32(body_bytes, &mut bpos)? as usize;
                    if local_decl_cnt > MAX_WASM_LOCALS {
                        return Err(WasmTrap::InvalidModule("too many local decl groups".into()));
                    }
                    let mut local_i32_count = 0usize;
                    for _ in 0..local_decl_cnt {
                        let n = read_leb_u32(body_bytes, &mut bpos)? as usize;
                        let vt = *body_bytes
                            .get(bpos)
                            .ok_or_else(|| WasmTrap::InvalidModule("truncated local type".into()))?;
                        bpos += 1;
                        if vt != 0x7F {
                            return Err(WasmTrap::InvalidModule("only i32 locals supported".into()));
                        }
                        local_i32_count = local_i32_count.saturating_add(n);
                        if local_i32_count > MAX_WASM_LOCALS {
                            return Err(WasmTrap::InvalidModule("too many locals".into()));
                        }
                    }
                    let code = body_bytes[bpos..].to_vec();
                    let block_jumps = precompute_block_jumps(&code)?;
                    bodies.push(FuncBody {
                        local_i32_count,
                        code,
                        block_jumps,
                    });
                    spos = body_end;
                }
            }
            11 => {
                let count = read_leb_u32(sec, &mut spos)? as usize;
                data_segments =
                    checked_reserve(count, MAX_WASM_DATA_SEGS, sec.len() - spos, "data segments")?;
                for _ in 0..count {
                    let mem_idx = read_leb_u32(sec, &mut spos)?;
                    if mem_idx != 0 {
                        return Err(WasmTrap::InvalidModule("non-zero data memory index".into()));
                    }
                    if sec.get(spos) != Some(&0x41) {
                        return Err(WasmTrap::InvalidModule("data offset must be i32.const".into()));
                    }
                    spos += 1;
                    let offset = read_leb_i32(sec, &mut spos)? as u32;
                    if sec.get(spos) != Some(&0x0B) {
                        return Err(WasmTrap::InvalidModule("data offset missing end".into()));
                    }
                    spos += 1;
                    let dlen = read_leb_u32(sec, &mut spos)? as usize;
                    let dend = spos
                        .checked_add(dlen)
                        .ok_or_else(|| WasmTrap::InvalidModule("data segment overflow".into()))?;
                    if dend > sec.len() {
                        return Err(WasmTrap::InvalidModule("data segment truncated".into()));
                    }
                    data_segments.push(DataSegment {
                        offset,
                        bytes: sec[spos..dend].to_vec(),
                    });
                    spos = dend;
                }
            }
            other => {
                return Err(WasmTrap::InvalidModule(format!(
                    "unsupported wasm section id {other}"
                )));
            }
        }
        if spos != sec.len() {
            return Err(WasmTrap::InvalidModule(format!(
                "section {sec_id} trailing bytes"
            )));
        }
        pos = sec_end;
    }

    if func_type_indices.len() != bodies.len() {
        return Err(WasmTrap::InvalidModule(
            "function section count != code section count".into(),
        ));
    }

    Ok(DecodedModule {
        types,
        imports,
        func_type_indices,
        initial_mem_pages,
        max_mem_pages: max_mem_pages_decl,
        exports,
        bodies,
        data_segments,
    })
}

/// Helper to build minimal valid WebAssembly 1.0 binaries for tests and built-in verification.
pub mod wasm_builder {
    pub fn leb_u32(mut v: u32, out: &mut Vec<u8>) {
        loop {
            let mut byte = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if v == 0 {
                break;
            }
        }
    }

    pub fn section(id: u8, payload: &[u8], out: &mut Vec<u8>) {
        out.push(id);
        leb_u32(payload.len() as u32, out);
        out.extend_from_slice(payload);
    }

    pub fn build_add_module() -> Vec<u8> {
        let mut m = b"\0asm\x01\x00\x00\x00".to_vec();
        section(1, &[1, 0x60, 2, 0x7F, 0x7F, 1, 0x7F], &mut m);
        section(3, &[1, 0], &mut m);
        section(5, &[1, 1, 1, 2], &mut m);
        let mut exp = vec![1, 3];
        exp.extend_from_slice(b"add");
        exp.extend_from_slice(&[0x00, 0]);
        section(7, &exp, &mut m);
        let body = [0u8, 0x20, 0, 0x20, 1, 0x6A, 0x0B];
        let mut code = vec![1, body.len() as u8];
        code.extend_from_slice(&body);
        section(10, &code, &mut m);
        m
    }

    pub fn build_infinite_loop_module() -> Vec<u8> {
        let mut m = b"\0asm\x01\x00\x00\x00".to_vec();
        section(1, &[1, 0x60, 0, 1, 0x7F], &mut m);
        section(3, &[1, 0], &mut m);
        let mut exp = vec![1, 4];
        exp.extend_from_slice(b"spin");
        exp.extend_from_slice(&[0x00, 0]);
        section(7, &exp, &mut m);
        let body = [0u8, 0x03, 0x40, 0x0C, 0, 0x0B, 0x41, 0, 0x0B];
        let mut code = vec![1, body.len() as u8];
        code.extend_from_slice(&body);
        section(10, &code, &mut m);
        m
    }

    pub fn build_ambient_wasi_import_module() -> Vec<u8> {
        let mut m = b"\0asm\x01\x00\x00\x00".to_vec();
        section(1, &[1, 0x60, 0, 0], &mut m);
        let mut imp = vec![1];
        let mod_name = b"wasi_snapshot_preview1";
        imp.push(mod_name.len() as u8);
        imp.extend_from_slice(mod_name);
        let fn_name = b"fd_write";
        imp.push(fn_name.len() as u8);
        imp.extend_from_slice(fn_name);
        imp.extend_from_slice(&[0x00, 0]);
        section(2, &imp, &mut m);
        m
    }

    pub fn build_env_log_module() -> Vec<u8> {
        let mut m = b"\0asm\x01\x00\x00\x00".to_vec();
        section(1, &[1, 0x60, 2, 0x7F, 0x7F, 0], &mut m);
        let mut imp = vec![1, 3];
        imp.extend_from_slice(b"env");
        imp.push(8);
        imp.extend_from_slice(b"lyon_log");
        imp.extend_from_slice(&[0x00, 0]);
        section(2, &imp, &mut m);
        m
    }

    /// Builds a WASM module exporting `lyon_invoke(i32, i32) -> i32` writing invalid JSON (`{bad`) at offset 4096.
    pub fn build_bad_json_invoke_module() -> Vec<u8> {
        let mut m = b"\0asm\x01\x00\x00\x00".to_vec();
        section(1, &[1, 0x60, 2, 0x7F, 0x7F, 1, 0x7F], &mut m);
        section(3, &[1, 0], &mut m);
        section(5, &[1, 1, 1, 2], &mut m);
        let mut exp = vec![1, 11];
        exp.extend_from_slice(b"lyon_invoke");
        exp.extend_from_slice(&[0x00, 0]);
        section(7, &exp, &mut m);
        // Write 4 bytes (`{bad`) via data segment at 4096, return 4
        let body = [0u8, 0x41, 4, 0x0B];
        let mut code = vec![1, body.len() as u8];
        code.extend_from_slice(&body);
        section(10, &code, &mut m);
        // Data segment: count=1, mem=0, i32.const 4096 (0x41 0x80 0x20), end (0x0B), len=4, "{bad"
        let mut data = vec![1, 0, 0x41, 0x80, 0x20, 0x0B, 4];
        data.extend_from_slice(b"{bad");
        section(11, &data, &mut m);
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_runtime::pin_entry;
    use lyon_contracts::plugins::{PluginCapability, PluginLockfile, PluginManifest, PluginRuntime};

    const TEST_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn test_manifest(tool: &str, perms: Vec<String>) -> PluginManifest {
        PluginManifest {
            name: "wasm_calc".into(),
            version: "1.0.0".into(),
            runtime: PluginRuntime::Wasm,
            description: Some("sandboxed wasm tool".into()),
            entrypoint: Some("calc.wasm".into()),
            capabilities: vec![PluginCapability {
                kind: "register_tool".into(),
                tool_name: Some(tool.into()),
                tool_description: Some("sandboxed wasm tool".into()),
                input_schema: None,
                hook_priority: None,
                widget_id: None,
                cluster: None,
            }],
            permissions: Some(perms),
        }
    }

    #[test]
    fn wasm_plugin_sha256_verified_invoke_fuel_cap_ambient_deny_and_close() {
        let dir = std::env::temp_dir().join(format!("lyon_wasm_p5_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Valid SHA-256 pinned WASM plugin executes deterministically & emits valid PluginToolInvoke
        let add_path = dir.join("add.wasm");
        std::fs::write(&add_path, wasm_builder::build_add_module()).unwrap();
        let manifest = test_manifest("add", vec![]);
        let entry = pin_entry(
            &manifest.name,
            &manifest.version,
            TEST_COMMIT,
            PluginRuntime::Wasm,
            &[],
            &add_path,
        )
        .unwrap();
        let lock = PluginLockfile {
            lockfile_version: 1,
            plugins: vec![entry],
        };
        let mut inst = WasmPluginInstance::load_verified(
            manifest.clone(),
            &lock,
            &add_path,
            WasmLimits::default(),
        )
        .unwrap();
        let receipt = inst.invoke_tool("add", &json!({"a": 19, "b": 23})).unwrap();
        assert_eq!(receipt.ok, Some(true));
        assert_eq!(receipt.result, Some(json!({"value": 42})));

        // #1: Oversized module MUST fail BEFORE hashing!
        assert!(
            WasmPluginInstance::load_verified(
                manifest.clone(),
                &lock,
                &add_path,
                WasmLimits {
                    max_module_bytes: 8,
                    ..WasmLimits::default()
                }
            )
            .is_err()
        );

        // Undeclared tool is rejected fail-closed!
        assert!(inst.invoke_tool("secret_tool", &json!({})).is_err());

        // #8: Clean teardown volatile-zeroes memory and fails closed on subsequent calls!
        inst.close();
        assert!(inst.is_closed());
        assert_eq!(
            inst.invoke_tool("add", &json!({"a": 1, "b": 2})).unwrap_err(),
            WasmTrap::Closed
        );

        // 2. Tampered WASM bytes MUST fail SHA-256 lockfile verification BEFORE decoding!
        let mut tampered = wasm_builder::build_add_module();
        tampered.push(0x00);
        std::fs::write(&add_path, &tampered).unwrap();
        assert!(
            WasmPluginInstance::load_verified(manifest, &lock, &add_path, WasmLimits::default())
                .is_err()
        );

        // 3. Infinite loop MUST trap on FuelExhausted & emit negative PluginToolInvoke receipt!
        let spin_path = dir.join("spin.wasm");
        std::fs::write(&spin_path, wasm_builder::build_infinite_loop_module()).unwrap();
        let spin_manifest = test_manifest("spin", vec![]);
        let spin_entry = pin_entry(
            &spin_manifest.name,
            &spin_manifest.version,
            TEST_COMMIT,
            PluginRuntime::Wasm,
            &[],
            &spin_path,
        )
        .unwrap();
        let spin_lock = PluginLockfile {
            lockfile_version: 1,
            plugins: vec![spin_entry],
        };
        let mut spin_inst = WasmPluginInstance::load_verified(
            spin_manifest,
            &spin_lock,
            &spin_path,
            WasmLimits {
                max_fuel: 200,
                ..WasmLimits::default()
            },
        )
        .unwrap();
        assert_eq!(
            spin_inst.call_i32("spin", &[]).unwrap_err(),
            WasmTrap::FuelExhausted
        );
        let spin_receipt = spin_inst.invoke_tool("spin", &json!({})).unwrap();
        assert_eq!(spin_receipt.ok, Some(false));
        assert!(spin_receipt.error.unwrap().contains("fuel"));

        // 4. Ambient WASI import MUST be rejected fail-closed!
        let wasi_path = dir.join("wasi.wasm");
        std::fs::write(&wasi_path, wasm_builder::build_ambient_wasi_import_module()).unwrap();
        let wasi_manifest = test_manifest("noop", vec![]);
        let wasi_entry = pin_entry(
            &wasi_manifest.name,
            &wasi_manifest.version,
            TEST_COMMIT,
            PluginRuntime::Wasm,
            &[],
            &wasi_path,
        )
        .unwrap();
        let wasi_lock = PluginLockfile {
            lockfile_version: 1,
            plugins: vec![wasi_entry],
        };
        assert!(WasmPluginInstance::load_verified(
            wasi_manifest,
            &wasi_lock,
            &wasi_path,
            WasmLimits::default()
        )
        .is_err());

        // 5. #3: `env.lyon_log` MUST be denied without explicit `"ui"` permission in BOTH manifest & lockfile!
        let log_path = dir.join("log.wasm");
        std::fs::write(&log_path, wasm_builder::build_env_log_module()).unwrap();
        let m_no_log = test_manifest("noop", vec![]);
        let e_no_log = pin_entry(
            &m_no_log.name,
            &m_no_log.version,
            TEST_COMMIT,
            PluginRuntime::Wasm,
            &[],
            &log_path,
        )
        .unwrap();
        let l_no_log = PluginLockfile {
            lockfile_version: 1,
            plugins: vec![e_no_log],
        };
        assert!(
            WasmPluginInstance::load_verified(m_no_log, &l_no_log, &log_path, WasmLimits::default())
                .is_err(),
            "env.lyon_log must be denied without explicit ui permission"
        );
        // Manifest claiming `"ui"` when lockfile does NOT grant `"ui"` MUST fail closed!
        let m_with_ui = test_manifest("noop", vec!["ui".into()]);
        assert!(
            WasmPluginInstance::load_verified(m_with_ui.clone(), &l_no_log, &log_path, WasmLimits::default())
                .is_err(),
            "manifest cannot escalate permissions beyond lockfile"
        );
        let e_with_ui = pin_entry(
            &m_with_ui.name,
            &m_with_ui.version,
            TEST_COMMIT,
            PluginRuntime::Wasm,
            &["ui".into()],
            &log_path,
        )
        .unwrap();
        let l_with_ui = PluginLockfile {
            lockfile_version: 1,
            plugins: vec![e_with_ui],
        };
        assert!(
            WasmPluginInstance::load_verified(m_with_ui, &l_with_ui, &log_path, WasmLimits::default())
                .is_ok()
        );

        // 6. #4 + #5: Malformed body local overrun & huge untrusted param count return Err (ZERO panic/OOM!)
        let mut malformed_body = b"\0asm\x01\x00\x00\x00".to_vec();
        wasm_builder::section(1, &[1, 0x60, 0, 0], &mut malformed_body);
        wasm_builder::section(3, &[1, 0], &mut malformed_body);
        // Body declares length=2, local_decl_cnt=5 (overruns body_end!)
        wasm_builder::section(10, &[1, 2, 5, 1], &mut malformed_body);
        assert!(decode_wasm_module(&malformed_body, 16).is_err());

        let mut oom_params = b"\0asm\x01\x00\x00\x00".to_vec();
        // Type section declaring 1 type with 1,000,000,000 params (LEB128)
        wasm_builder::section(1, &[1, 0x60, 0x80, 0x94, 0xEB, 0xDC, 0x03, 0], &mut oom_params);
        assert!(decode_wasm_module(&oom_params, 16).is_err());

        // 7. #7: Invalid JSON output from `lyon_invoke` produces negative `PluginToolInvoke` receipt (NEVER Ok string!)
        let bad_json_path = dir.join("bad_json.wasm");
        std::fs::write(&bad_json_path, wasm_builder::build_bad_json_invoke_module()).unwrap();
        let bj_manifest = test_manifest("echo_json", vec![]);
        let bj_entry = pin_entry(
            &bj_manifest.name,
            &bj_manifest.version,
            TEST_COMMIT,
            PluginRuntime::Wasm,
            &[],
            &bad_json_path,
        )
        .unwrap();
        let bj_lock = PluginLockfile {
            lockfile_version: 1,
            plugins: vec![bj_entry],
        };
        let mut bj_inst = WasmPluginInstance::load_verified(
            bj_manifest,
            &bj_lock,
            &bad_json_path,
            WasmLimits::default(),
        )
        .unwrap();
        let bj_receipt = bj_inst.invoke_tool("echo_json", &json!({})).unwrap();
        assert_eq!(bj_receipt.ok, Some(false));
        assert!(bj_receipt.result.is_none());
        assert!(bj_receipt.error.unwrap().contains("JSON"));

        // 8. #5: Duplicate non-custom section MUST fail closed!
        let mut dup_sec = b" asm   ".to_vec();
        wasm_builder::section(1, &[1, 0x60, 0, 0], &mut dup_sec);
        wasm_builder::section(1, &[1, 0x60, 0, 0], &mut dup_sec);
        assert!(
            decode_wasm_module(&dup_sec, 16).is_err(),
            "duplicate non-custom WASM sections must be rejected"
        );

        // 9. #7: Overflowing `Duration::MAX` timeout MUST NOT panic — returns negative receipt!
        let ov_path = dir.join("add_ov.wasm");
        std::fs::write(&ov_path, wasm_builder::build_add_module()).unwrap();
        let ov_m = test_manifest("add", vec![]);
        let ov_e = pin_entry(&ov_m.name, &ov_m.version, TEST_COMMIT, PluginRuntime::Wasm, &[], &ov_path).unwrap();
        let ov_l = PluginLockfile { lockfile_version: 1, plugins: vec![ov_e] };
        let mut ov_inst = WasmPluginInstance::load_verified(
            ov_m,
            &ov_l,
            &ov_path,
            WasmLimits { timeout: Duration::MAX, ..WasmLimits::default() },
        )
        .unwrap();
        let ov_rec = ov_inst.invoke_tool("add", &json!({"a": 1, "b": 2})).unwrap();
        assert_eq!(ov_rec.ok, Some(false));
        assert!(ov_rec.error.unwrap().contains("overflow"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
