//! `lyon-core`: Personal-edition core services.
//!
//! * [`tool_router`] — deterministic Dynamic Tool Router over the 8 canonical clusters plus
//!   [`tool_router::EffectTracker`] for zero-residue effect accounting.
//! * [`plugin_runtime`] — out-of-process JSON-RPC 2.0 plugin host with SHA-256 lockfile
//!   enforcement that fails closed before any child process is spawned.

pub mod plugin_runtime;
pub mod tool_router;
pub mod wasm_plugin;

// The Personal core composes the provider-facing (`lyon-ai`) and process-isolation
// (`lyon-sandbox`) layers, so they are re-exported here for downstream crates.
pub use lyon_ai::{KvCachePrefixGuard, ModelRouteHint, ModelTier, RouteNeeds, WireSanitizer};
pub use lyon_sandbox::{
    Decision, ExecutionBackend, GatedBackend, LocalSandboxSpec, RiskPolicy, RiskPolicyEngine,
    RiskTier, SandboxProfile,
};

pub use plugin_runtime::{
    compute_file_sha256, verify_lockfile, verify_plugin_lock, OutOfProcPluginHost, PluginError,
    DEFAULT_CALL_TIMEOUT_MS, DEFAULT_SPAWN_TIMEOUT_MS, HOOKS, HOOK_AFTER_TOOL, HOOK_BEFORE_TOOL,
    HOOK_ON_STEER, PROTOCOL_VERSION,
};
pub use tool_router::{
    EffectError, EffectTracker, RouteError, ToolRouter, CORE_BASELINE_TOOLS,
    DEFAULT_ACTIVE_TOOLS_CAP,
};

pub use wasm_plugin::{WasmLimits, WasmPluginInstance, WasmTrap};
