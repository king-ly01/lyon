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
