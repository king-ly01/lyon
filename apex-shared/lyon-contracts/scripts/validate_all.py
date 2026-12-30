#!/usr/bin/env python3
"""Single-command validation gate for lyon-contracts (100% offline, stdlib only).

Checks:
  1. JSON Schema (Draft 2020-12) syntax, $ref resolution and manifest parity.
  2. Proto3 syntax, package and 1:1 domain/type parity with the manifest.
  3. Generator drift: scripts/codegen.py --check.
  4. Manifest and golden fixture integrity (Python side, no Rust/Go needed).
  5. Rust crate tests: offline cargo test in rust/.
  6. Go module tests: go test -race -v ./... in go/.

Exits 0 only when every check passes.
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCHEMAS = ROOT / "schemas"
GOLDEN = ROOT / "golden"
SCALARS = {"string", "bool", "uint32", "uint64", "int32", "double", "object", "bytes"}
# Gate G-01: 9 contract domains, live_session included.
EXPECTED_DOMAINS = 9
W01_REQUIRED_FIXTURES = [
    ("desktop", "WatchAndActSpec"),
    ("desktop", "ActionSpec"),
    ("desktop", "ActionReceipt"),
    ("live_session", "LiveDescriptor"),
    ("live_session", "BridgeHandshakeResponse"),
    ("live_session", "SessionContextResponse"),
    ("live_session", "LiveRecordRequest"),
    ("live_session", "LiveApprovalRequest"),
    ("live_session", "LiveEventEnvelope"),
    ("live_session", "WindowRestoreRequest"),
    ("live_session", "DesktopLeaseClaim"),
]
CARGO_TARGET = "/home/linyang/lyon-local/run/target_apex_shared"

results: list[tuple[str, bool, str]] = []


def record(name: str, ok: bool, detail: str = "") -> None:
    results.append((name, ok, detail))


def load_manifest() -> dict:
    return json.loads((SCHEMAS / "spec_manifest.json").read_text())




def _resolve_ref(ref: str, root_doc: dict) -> dict:
    if not ref.startswith("#/"):
        raise ValueError(f"unsupported $ref: {ref}")
    cur: object = root_doc
    for part in ref[2:].split("/"):
        part = part.replace("~1", "/").replace("~0", "~")
        if not isinstance(cur, dict) or part not in cur:
            raise ValueError(f"unresolved $ref: {ref}")
        cur = cur[part]
    if not isinstance(cur, dict):
        raise ValueError(f"non-object $ref target: {ref}")
    return cur


def _type_matches(val: object, expected: str) -> bool:
    if expected == "null":
        return val is None
    if expected == "boolean":
        return isinstance(val, bool)
    if expected == "integer":
        return isinstance(val, int) and not isinstance(val, bool)
    if expected == "number":
        return isinstance(val, (int, float)) and not isinstance(val, bool)
    if expected == "string":
        return isinstance(val, str)
    if expected == "array":
        return isinstance(val, list)
    if expected == "object":
        return isinstance(val, dict)
    return True


def validate_against_draft2020_12(instance: object, schema: dict, root_doc: dict, path: str = "$") -> list[str]:
    """Minimal strict Draft 2020-12 validator (stdlib only) for contract envelopes."""
    errs: list[str] = []
    if "$ref" in schema:
        target = _resolve_ref(schema["$ref"], root_doc)
        errs.extend(validate_against_draft2020_12(instance, target, root_doc, path))
    if "const" in schema:
        c = schema["const"]
        if type(instance) is bool and type(c) is not bool or type(c) is bool and type(instance) is not bool or instance != c:
            errs.append(f"{path}: expected const {c!r}, got {instance!r}")
    if "enum" in schema:
        ok = any(
            (type(instance) is bool) == (type(opt) is bool) and instance == opt
            for opt in schema["enum"]
        )
        if not ok:
            errs.append(f"{path}: {instance!r} not in enum {schema['enum']!r}")
    if "type" in schema:
        t = schema["type"]
        types = t if isinstance(t, list) else [t]
        if not any(_type_matches(instance, tp) for tp in types):
            errs.append(f"{path}: expected type {t}, got {type(instance).__name__}")
            return errs
    if isinstance(instance, str):
        if "minLength" in schema and len(instance) < schema["minLength"]:
            errs.append(f"{path}: len {len(instance)} < minLength {schema['minLength']}")
        if "maxLength" in schema and len(instance) > schema["maxLength"]:
            errs.append(f"{path}: len {len(instance)} > maxLength {schema['maxLength']}")
        if "pattern" in schema and re.search(schema["pattern"], instance) is None:
            errs.append(f"{path}: {instance!r} failed pattern {schema['pattern']!r}")
    if isinstance(instance, (int, float)) and not isinstance(instance, bool):
        if "minimum" in schema and instance < schema["minimum"]:
            errs.append(f"{path}: {instance} < minimum {schema['minimum']}")
        if "maximum" in schema and instance > schema["maximum"]:
            errs.append(f"{path}: {instance} > maximum {schema['maximum']}")
        if "exclusiveMinimum" in schema and instance <= schema["exclusiveMinimum"]:
            errs.append(f"{path}: {instance} <= exclusiveMinimum {schema['exclusiveMinimum']}")
        if "exclusiveMaximum" in schema and instance >= schema["exclusiveMaximum"]:
            errs.append(f"{path}: {instance} >= exclusiveMaximum {schema['exclusiveMaximum']}")
    if isinstance(instance, list):
        if "minItems" in schema and len(instance) < schema["minItems"]:
            errs.append(f"{path}: len {len(instance)} < minItems {schema['minItems']}")
        if "maxItems" in schema and len(instance) > schema["maxItems"]:
            errs.append(f"{path}: len {len(instance)} > maxItems {schema['maxItems']}")
        if "items" in schema and isinstance(schema["items"], dict):
            for idx, item in enumerate(instance):
                errs.extend(validate_against_draft2020_12(item, schema["items"], root_doc, f"{path}[{idx}]"))
    if isinstance(instance, dict):
        for req in schema.get("required", []):
            if req not in instance:
                errs.append(f"{path}: missing required property {req!r}")
        props = schema.get("properties", {})
        for k, v in instance.items():
            if k in props:
                errs.extend(validate_against_draft2020_12(v, props[k], root_doc, f"{path}.{k}"))
            elif schema.get("additionalProperties") is False:
                errs.append(f"{path}: unexpected additional property {k!r}")
            elif isinstance(schema.get("additionalProperties"), dict):
                errs.extend(validate_against_draft2020_12(v, schema["additionalProperties"], root_doc, f"{path}.{k}"))
    if "allOf" in schema:
        for sub in schema["allOf"]:
            errs.extend(validate_against_draft2020_12(instance, sub, root_doc, path))
    if "anyOf" in schema:
        if not any(not validate_against_draft2020_12(instance, sub, root_doc, path) for sub in schema["anyOf"]):
            errs.append(f"{path}: matched none of anyOf branches")
    if "oneOf" in schema:
        matches = [
            idx for idx, sub in enumerate(schema["oneOf"])
            if not validate_against_draft2020_12(instance, sub, root_doc, path)
        ]
        if len(matches) != 1:
            errs.append(f"{path}: expected exactly 1 oneOf match, got {len(matches)}")
    if "if" in schema:
        if not validate_against_draft2020_12(instance, schema["if"], root_doc, path):
            if "then" in schema:
                errs.extend(validate_against_draft2020_12(instance, schema["then"], root_doc, path))
        elif "else" in schema:
            errs.extend(validate_against_draft2020_12(instance, schema["else"], root_doc, path))
    return errs


# ------------------------------------------------------------------ 1. JSON Schema


def check_json_schemas(manifest: dict) -> None:
    errors: list[str] = []
    domains = [d["name"] for d in manifest["domains"]]
    schema_files = sorted(p.name for p in (SCHEMAS / "json").glob("*.schema.json"))
    expected_files = sorted(f"{d}.schema.json" for d in domains)
    if schema_files != expected_files:
        errors.append(f"schema file set mismatch: {schema_files} != {expected_files}")
    for d in manifest["domains"]:
        path = SCHEMAS / "json" / f"{d['name']}.schema.json"
        if not path.exists():
            errors.append(f"missing schema {path.name}")
            continue
        try:
            doc = json.loads(path.read_text())
        except json.JSONDecodeError as exc:
            errors.append(f"{path.name}: invalid JSON: {exc}")
            continue
        if doc.get("$schema") != "https://json-schema.org/draft/2020-12/schema":
            errors.append(f"{path.name}: not Draft 2020-12")
        if not str(doc.get("$id", "")).startswith("https://"):
            errors.append(f"{path.name}: missing https $id")
        defs = doc.get("$defs", {})
        if not isinstance(defs, dict) or not defs:
            errors.append(f"{path.name}: missing $defs")
            continue
        wanted = list(d.get("enums", {})) + list(d.get("types", {}))
        missing_defs = [n for n in wanted if n not in defs]
        if missing_defs:
            errors.append(f"{path.name}: $defs missing {missing_defs}")
        # Helper reusable $defs (e.g. RefId, Sha256Hex, RequestId) are permitted as long as all manifest types exist.
        # every local $ref must resolve
        text = path.read_text()

        def walk(node: object) -> None:
            if isinstance(node, dict):
                ref = node.get("$ref")
                if isinstance(ref, str):
                    if ref.startswith("#/$defs/"):
                        name = ref.split("/")[-1]
                        if name not in defs:
                            errors.append(f"{path.name}: unresolved $ref {ref}")
                    elif not ref.startswith("#"):
                        errors.append(f"{path.name}: unexpected external $ref {ref}")
                for v in node.values():
                    walk(v)
            elif isinstance(node, list):
                for v in node:
                    walk(v)

        walk(doc)
        if doc.get("required") != ["contract", "type", "payload"]:
            errors.append(f"{path.name}: root required must be ['contract', 'type', 'payload'], got {doc.get('required')}")
        if "oneOf" in (doc.get("properties", {}).get("payload") or {}):
            errors.append(f"{path.name}: payload must not nest oneOf envelope")
        root_one_of = doc.get("oneOf")
        if not isinstance(root_one_of, list) or len(root_one_of) != len(wanted):
            errors.append(f"{path.name}: root oneOf must have {len(wanted)} branches")
        enum_names = (doc.get("properties", {}).get("type", {}) or {}).get("enum", [])
        if sorted(enum_names) != sorted(wanted):
            errors.append(f"{path.name}: top-level type enum mismatch vs manifest")
        if d["name"] not in text:
            errors.append(f"{path.name}: missing domain name literal")
    # Directly validate all valid golden envelopes + deserialize-error invalid envelopes against Draft 2020-12 schemas
    schemas_by_domain = {
        d["name"]: json.loads((SCHEMAS / "json" / f"{d['name']}.schema.json").read_text())
        for d in manifest["domains"]
        if (SCHEMAS / "json" / f"{d['name']}.schema.json").exists()
    }
    valid_checked = 0
    for path in sorted((GOLDEN / "valid").glob("*.json")):
        fix = json.loads(path.read_text())
        sdoc = schemas_by_domain.get(fix.get("contract", ""))
        if sdoc is None:
            continue
        serrs = validate_against_draft2020_12(fix, sdoc, sdoc)
        if serrs:
            errors.append(f"valid/{path.name} failed Draft 2020-12: {serrs[0]}")
        valid_checked += 1
    struct_invalid_checked = 0
    for path in sorted((GOLDEN / "invalid").glob("*.json")):
        fix = json.loads(path.read_text())
        if fix.get("expected_error") != "deserialize":
            continue
        sdoc = schemas_by_domain.get(fix.get("contract", ""))
        if sdoc is None:
            continue
        serrs = validate_against_draft2020_12(fix, sdoc, sdoc)
        if not serrs:
            errors.append(f"invalid/{path.name} unexpectedly passed Draft 2020-12 schema")
        struct_invalid_checked += 1
    record(
        "json_schemas",
        not errors,
        "; ".join(errors[:6])
        or f"{len(schema_files)} schemas, Draft 2020-12 root oneOf, validated {valid_checked} valid + {struct_invalid_checked} structural-invalid envelopes",
    )


# ------------------------------------------------------------------ 2. manifest + proto


def check_manifest_and_proto(manifest: dict) -> None:
    errors: list[str] = []
    shared = manifest.get("shared_scalars", {})
    seen: dict[str, str] = {}
    proto_dir = SCHEMAS / "proto"
    proto_files = sorted(p.name for p in proto_dir.glob("*.proto"))
    domains = [d["name"] for d in manifest["domains"]]
    if sorted(f"{d}.proto" for d in domains) != proto_files:
        errors.append(f"proto file set mismatch: {proto_files}")
    if manifest.get("package", {}).get("proto_package") != "lyon.contracts.v2":
        errors.append("proto_package must be lyon.contracts.v2")
    # Pass 1: collect all types and enums across all domains (supports cross-domain refs)
    for d in manifest["domains"]:
        local = set(d.get("enums", {})) | set(d.get("types", {}))
        for name in local:
            if name in seen:
                errors.append(f"duplicate type {name} in {seen[name]} and {d['name']}")
            seen[name] = d["name"]
    # Pass 2: validate enum values and field type references
    for d in manifest["domains"]:
        local = set(d.get("enums", {})) | set(d.get("types", {}))
        for ename, item in d.get("enums", {}).items():
            vals = [v[1] for v in item.get("values", [])]
            if len(vals) != len(set(vals)):
                errors.append(f"{d['name']}.{ename}: duplicate enum values")
            if not all(isinstance(v, int) for v in vals):
                errors.append(f"{d['name']}.{ename}: non-int enum value")
        for tname, t in d.get("types", {}).items():
            names = [f["name"] for f in t.get("fields", [])]
            if len(names) != len(set(names)):
                errors.append(f"{d['name']}.{tname}: duplicate field names")
            for f in t.get("fields", []):
                ft = f["type"]
                if ft not in SCALARS and ft not in shared and ft not in seen and ft not in local:
                    errors.append(f"{d['name']}.{tname}.{f['name']}: unknown type {ft}")
    # proto parity
    for d in manifest["domains"]:
        ppath = proto_dir / f"{d['name']}.proto"
        if not ppath.exists():
            errors.append(f"missing proto {ppath.name}")
            continue
        text = ppath.read_text()
        if 'syntax = "proto3";' not in text:
            errors.append(f"{ppath.name}: missing proto3 syntax")
        if "package lyon.contracts.v2;" not in text:
            errors.append(f"{ppath.name}: missing package lyon.contracts.v2")
        for ename in d.get("enums", {}):
            if not re.search(rf"^enum {re.escape(ename)} \{{", text, re.M):
                errors.append(f"{ppath.name}: missing enum {ename}")
        for tname in d.get("types", {}):
            if not re.search(rf"^message {re.escape(tname)} \{{", text, re.M):
                errors.append(f"{ppath.name}: missing message {tname}")
        # balanced braces
        if text.count("{") != text.count("}"):
            errors.append(f"{ppath.name}: unbalanced braces")
    record(
        "manifest_proto",
        not errors,
        "; ".join(errors[:6]) or f"{len(domains)} domains, {len(seen)} types/enums, {len(proto_files)} proto3 files",
    )


# ------------------------------------------------------------------ 3. codegen drift


def check_codegen() -> None:
    proc = subprocess.run(
        [sys.executable, str(ROOT / "scripts" / "codegen.py"), "--check"],
        capture_output=True,
        text=True,
        cwd=ROOT,
    )
    out = (proc.stdout + proc.stderr).strip().splitlines()
    record("codegen_drift", proc.returncode == 0, out[-1] if out else f"exit {proc.returncode}")


# ------------------------------------------------------------------ 4. golden fixtures


def check_golden_python(manifest: dict) -> None:
    errors: list[str] = []
    rust_src = (ROOT / "rust" / "src" / "validate.rs").read_text()
    go_src = (ROOT / "go" / "validate.go").read_text()
    shared = manifest.get("shared_scalars", {})
    domains = [d["name"] for d in manifest["domains"]]
    if len(domains) != EXPECTED_DOMAINS:
        errors.append(f"expected {EXPECTED_DOMAINS} domains, manifest has {len(domains)}: {domains}")
    types_by_domain = {
        d["name"]: set(d.get("types", {})) | set(d.get("enums", {}))
        for d in manifest["domains"]
    }
    counts: dict[str, int] = {}
    for sub, want_min in (("valid", 130), ("invalid", 120)):
        folder = GOLDEN / sub
        files = sorted(folder.glob("*.json"))
        counts[sub] = len(files)
        if len(files) < want_min:
            errors.append(f"{sub}: {len(files)} fixtures < {want_min}")
        seen_domains: dict[str, int] = {}
        for path in files:
            try:
                fix = json.loads(path.read_text())
            except json.JSONDecodeError as exc:
                errors.append(f"{path.name}: invalid JSON: {exc}")
                continue
            if not isinstance(fix, dict):
                errors.append(f"{path.name}: fixture must be an object")
                continue
            for key in ("contract", "type", "payload"):
                if key not in fix:
                    errors.append(f"{path.name}: missing {key}")
            contract, tname, payload = fix.get("contract", ""), fix.get("type", ""), fix.get("payload")
            if contract not in domains:
                errors.append(f"{path.name}: unknown contract {contract!r}")
                continue
            seen_domains[contract] = seen_domains.get(contract, 0) + 1
            if tname not in types_by_domain[contract]:
                errors.append(f"{path.name}: type {tname} not in manifest domain {contract}")
            if not path.name.startswith(f"{contract}_{tname}"):
                errors.append(f"{path.name}: filename must start with {contract}_{tname}")
            if not isinstance(payload, dict):
                errors.append(f"{path.name}: payload must be an object")
            if sub == "valid":
                if "expected_error" in fix:
                    errors.append(f"{path.name}: valid fixture must not carry expected_error")
            else:
                code = fix.get("expected_error")
                if not isinstance(code, str) or not code:
                    errors.append(f"{path.name}: invalid fixture missing expected_error")
                else:
                    if f'"{code}"' not in rust_src:
                        errors.append(f"{path.name}: expected_error {code} not produced in rust/src/validate.rs")
                    if f'"{code}"' not in go_src:
                        errors.append(f"{path.name}: expected_error {code} not produced in go/validate.go")
        missing = [d for d in domains if d not in seen_domains]
        if missing:
            errors.append(f"{sub}: domains without fixtures: {missing}")
        # W0-1 coverage floor: every live_session type plus the desktop W0-1
        # types must appear in both directions.
        for contract, tname in W01_REQUIRED_FIXTURES:
            if not any(
                p.name.startswith(f"{contract}_{tname}")
                for p in files
            ):
                errors.append(f"{sub}: missing fixture for {contract}_{tname}")
    # plugin permission vocabulary must match the shared scalar enum
    allowed = set(shared.get("PluginPermission", {}).get("enum", []))
    for path in sorted((GOLDEN / "valid").glob("plugins_*.json")):
        fix = json.loads(path.read_text())
        payload = json.dumps(fix.get("payload", {}))
        for m in re.finditer(r'"permissions"\s*:\s*\[([^\]]*)\]', payload):
            for perm in re.findall(r'"([^"]+)"', m.group(1)):
                if perm not in allowed:
                    errors.append(f"{path.name}: permission {perm!r} not in PluginPermission enum")
    record(
        "golden_python",
        not errors,
        "; ".join(errors[:6]) or f"valid={counts['valid']} invalid={counts['invalid']} across {len(domains)} domains, expected_error codes verified in Rust and Go",
    )


# ------------------------------------------------------------------ 5. Rust tests


def check_rust() -> None:
    env = os.environ.copy()
    env["CARGO_NET_OFFLINE"] = "true"
    env["CARGO_TARGET_DIR"] = CARGO_TARGET
    proc = subprocess.run(
        ["cargo", "test", "--offline"],
        cwd=ROOT / "rust",
        env=env,
        capture_output=True,
        text=True,
    )
    out = proc.stdout + proc.stderr
    passed = failed = 0
    for m in re.finditer(r"test result: (\w+)\. (\d+) passed; (\d+) failed;", out):
        passed += int(m.group(2))
        failed += int(m.group(3))
    ok = proc.returncode == 0 and failed == 0 and passed >= 7
    ok = ok and "golden_valid_fixtures_deserialize_and_validate ... ok" in out
    ok = ok and "golden_invalid_fixtures_reject_with_expected_code ... ok" in out
    detail = f"{passed} passed, {failed} failed" if proc.returncode == 0 else out.strip().splitlines()[-1]
    record("rust_cargo_test", ok, detail)


# ------------------------------------------------------------------ 6. Go tests


def check_go() -> None:
    proc = subprocess.run(
        ["go", "test", "-race", "-v", "./..."],
        cwd=ROOT / "go",
        capture_output=True,
        text=True,
    )
    out = proc.stdout + proc.stderr
    passes = re.findall(r"^--- PASS: (\w+)", out, re.M)
    failures = re.findall(r"^--- FAIL: (\w+)", out, re.M)
    ok = proc.returncode == 0 and not failures and len(passes) >= 7
    ok = ok and "TestGoldenValidFixturesDeserializeAndValidate" in passes
    ok = ok and "TestGoldenInvalidFixturesRejectWithExpectedCode" in passes
    detail = f"{len(passes)} passed, {len(failures)} failed" if proc.returncode == 0 else out.strip().splitlines()[-1]
    record("go_test_race", ok, detail)


def main() -> int:
    manifest = load_manifest()
    check_json_schemas(manifest)
    check_manifest_and_proto(manifest)
    check_codegen()
    check_golden_python(manifest)
    check_rust()
    check_go()
    width = max(len(name) for name, _, _ in results)
    green = 0
    for name, ok, detail in results:
        tag = "PASS" if ok else "FAIL"
        if ok:
            green += 1
        print(f"[{tag}] {name.ljust(width)}  {detail}")
    print(f"\n{green}/{len(results)} checks passed")
    return 0 if green == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
