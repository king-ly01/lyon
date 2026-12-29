#!/usr/bin/env python3
"""Code generator for lyon-contracts.

Generates, from schemas/spec_manifest.json (single source of truth):
  - rust/src/generated.rs      serde Deserialize/Serialize structs + enums (edition 2021)
  - go/generated.go            encoding/json structs + enum types
  - schemas/proto/*.proto      proto3 messages, package lyon.contracts.v2

Usage:
  python3 scripts/codegen.py            # (re)write all generated files
  python3 scripts/codegen.py --check    # exit 0 iff disk == regenerated (zero drift)
"""
from __future__ import annotations

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MANIFEST = ROOT / "schemas" / "spec_manifest.json"

SCALARS = ("string", "bool", "uint32", "uint64", "int32", "double", "object", "bytes")

PROTO_SCALAR = {
    "string": "string", "bool": "bool", "uint32": "uint32", "uint64": "uint64",
    "int32": "int32", "double": "double", "object": "google.protobuf.Struct", "bytes": "bytes",
}
RUST_SCALAR = {"string": "String", "bool": "bool", "uint32": "u32", "uint64": "u64",
               "int32": "i32", "double": "f64", "object": "serde_json::Value", "bytes": "Vec<u8>"}
GO_SCALAR = {"string": "string", "bool": "bool", "uint32": "uint32", "uint64": "uint64",
             "int32": "int32", "double": "float64", "object": "any", "bytes": "[]byte"}

RUST_KEYWORDS = {"type", "ref", "match", "move", "box", "impl", "fn", "use", "in", "as", "mod"}

# Filled by load_manifest(): type name -> (owning domain, "type" | "enum")
GLOBAL: dict[str, tuple[str, str]] = {}


def snake(name: str) -> str:
    return re.sub(r"(?<!^)(?=[A-Z])", "_", name).lower()


def pascal(name: str) -> str:
    return "".join(p.capitalize() for p in re.split(r"[_\-\s]+", name) if p)


def enum_variant(raw: str) -> str:
    return pascal(raw.replace("-", "_").replace(".", "_"))


# --------------------------------------------------------------------------- load


def load_manifest() -> dict:
    m = json.loads(MANIFEST.read_text())
    shared = m["shared_scalars"]
    seen: dict[str, tuple[str, str]] = {}
    for dom in m["domains"]:
        for ename in dom.get("enums", {}):
            if ename in seen:
                raise SystemExit(f"manifest: duplicate enum {ename} in {dom['name']} and {seen[ename][0]}")
            seen[ename] = (dom["name"], "enum")
        for tname in dom["types"]:
            if tname in seen:
                raise SystemExit(f"manifest: duplicate type {tname} in {dom['name']} and {seen[tname][0]}")
            seen[tname] = (dom["name"], "type")
    GLOBAL.clear()
    GLOBAL.update(seen)
    for dom in m["domains"]:
        known = set(dom["types"]) | set(dom.get("enums", {})) | set(shared) | set(SCALARS)
        for tname, tdef in dom["types"].items():
            names = set()
            for f in tdef["fields"]:
                if f["name"] in names:
                    raise SystemExit(f"manifest: duplicate field {dom['name']}.{tname}.{f['name']}")
                names.add(f["name"])
                if f["type"] not in known and f["type"] not in GLOBAL:
                    raise SystemExit(
                        f"manifest xref error: {dom['name']}.{tname}.{f['name']} -> unknown type {f['type']}")
    return m


def owner_of(ftype: str, domain: dict) -> tuple[str | None, str]:
    """Classify a field type: ("scalar"|"shared"|"enum"|"type", owning domain or None)."""
    if ftype in SCALARS:
        return "scalar", None
    if ftype in domain.get("enums", {}) or ftype in domain["types"]:
        return ("enum" if ftype in domain.get("enums", {}) else "type"), domain["name"]
    if ftype in GLOBAL:
        dom, kind = GLOBAL[ftype]
        return kind, dom
    if ftype in META["shared_scalars"]:
        return "shared", None
    raise SystemExit(f"cannot classify type {ftype}")


META: dict = {}


# --------------------------------------------------------------------------- rust


def rust_type(ftype: str, domain: dict, repeated: bool, optional: bool) -> str:
    kind, owner = owner_of(ftype, domain)
    if kind == "scalar":
        base = RUST_SCALAR[ftype]
    elif kind == "shared":
        base = "String"
    elif owner != domain["name"]:
        base = f"super::{owner}::{ftype}"
    else:
        base = ftype
    if repeated:
        base = f"Vec<{base}>"
    if optional:
        base = f"Option<{base}>"
    return base


def rust_default(ftype: str, domain: dict) -> str:
    kind, owner = owner_of(ftype, domain)
    if kind == "scalar":
        return {"String": "String::new()", "bool": "false", "u32": "0", "u64": "0", "i32": "0",
                "f64": "0.0", "serde_json::Value": "serde_json::Value::Null",
                "Vec<u8>": "Vec::new()"}[RUST_SCALAR[ftype]]
    if kind == "shared":
        return "String::new()"
    prefix = "" if owner == domain["name"] else f"super::{owner}::"
    if kind == "enum":
        return f"{prefix}{ftype}::default()"
    return f"{prefix}{ftype}::empty()"


def gen_rust(m: dict) -> str:
    out = [
        "// THIS FILE IS GENERATED BY scripts/codegen.py FROM schemas/spec_manifest.json -- DO NOT EDIT.",
        "#![allow(clippy::all)]",
        "#![allow(rustdoc::all)]",
        "//! Generated serde types for lyon-contracts. Field names are snake_case on the wire.",
        "",
        "use serde::{Deserialize, Serialize};",
        "",
        "pub const STEERING_QUEUE_CAPACITY: usize = 16;",
        "pub const ACTIVE_TOOLS_MIN: usize = 1;",
        "pub const ACTIVE_TOOLS_MAX: usize = 15;",
        "pub const ACTIVE_TOOLS_TARGET_MIN: usize = 8;",
        "pub const DIAGNOSTICS_BUDGET_MAX_MS: u32 = 300;",
        "",
        "/// Wire representation of a golden fixture / envelope.",
        "#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]",
        "pub struct ContractEnvelope {",
        "    pub contract: String,",
        '    #[serde(rename = "type")]',
        "    pub type_name: String,",
        "    pub payload: serde_json::Value,",
        "}",
        "",
    ]
    for dom in m["domains"]:
        mod = dom["name"]
        out += [f"pub mod {mod} {{", "    use serde::{Deserialize, Serialize};", ""]
        out.append(f"    pub const DOMAIN: &str = \"{mod}\";")
        tlist = ", ".join(f'"{t}"' for t in dom["types"])
        out.append(f"    pub const TYPES: &[&str] = &[{tlist}];")
        out.append("")
        for ename, edef in dom.get("enums", {}).items():
            kind = edef["kind"]
            default_raw = edef["default"]
            default_variant = default_raw if isinstance(default_raw, int) else enum_variant(str(default_raw))
            if isinstance(default_raw, int):
                # int enum default is a number: resolve to the matching variant name
                for raw, num in edef["values"]:
                    if num == default_raw:
                        default_variant = enum_variant(raw)
            out.append(f"    /// `{ename}` ({kind} enum). Default: `{default_raw}`.")
            out.append("    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]")
            out.append(f"    pub enum {ename} {{")
            for raw, num in edef["values"]:
                out.append(f"        /// Wire: `{raw}`" + (f" = {num}" if kind == "int" else "") + ".")
                out.append(f"        {enum_variant(raw)},")
            out.append("    }")
            out.append(f"    impl {ename} {{")
            out.append("        /// Canonical wire token.")
            out.append("        pub fn as_str(&self) -> &'static str {")
            out.append("            match self {")
            for raw, _num in edef["values"]:
                out.append(f"                {ename}::{enum_variant(raw)} => \"{raw}\",")
            out.append("            }")
            out.append("        }")
            if kind == "int":
                out.append("        /// Numeric wire value.")
                out.append("        pub fn code(&self) -> u32 {")
                out.append("            match self {")
                for raw, num in edef["values"]:
                    out.append(f"                {ename}::{enum_variant(raw)} => {num},")
                out.append("            }")
                out.append("        }")
                out.append("        /// Parse from numeric wire value.")
                out.append("        pub fn from_code(v: u32) -> Option<Self> {")
                out.append("            match v {")
                for raw, num in edef["values"]:
                    out.append(f"                {num} => Some({ename}::{enum_variant(raw)}),")
                out.append("                _ => None,")
                out.append("            }")
                out.append("        }")
            out.append("        /// JSON wire value (integer for int enums, string for string enums).")
            out.append("        pub fn wire(&self) -> serde_json::Value {")
            if kind == "int":
                out.append("            serde_json::json!(self.code())")
            else:
                out.append("            serde_json::Value::String(self.as_str().to_string())")
            out.append("        }")
            out.append("    }")
            out.append(f"    impl Default for {ename} {{")
            out.append(f"        fn default() -> Self {{ {ename}::{default_variant} }}")
            out.append("    }")
            if kind == "int":
                out.append(f"    impl Serialize for {ename} {{")
                out.append("        fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {")
                out.append("            s.serialize_u32(self.code())")
                out.append("        }")
                out.append("    }")
                out.append(f"    impl<'de> Deserialize<'de> for {ename} {{")
                out.append("        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {")
                out.append("            let v = u32::deserialize(d)?;")
                out.append(f"            {ename}::from_code(v).ok_or_else(|| serde::de::Error::custom(")
                out.append(f"                format!(\"invalid {ename} code: {{v}}\")))")
                out.append("        }")
                out.append("    }")
            else:
                out.append(f"    impl Serialize for {ename} {{")
                out.append("        fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {")
                out.append("            s.serialize_str(self.as_str())")
                out.append("        }")
                out.append("    }")
                out.append(f"    impl<'de> Deserialize<'de> for {ename} {{")
                out.append("        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {")
                out.append("            let s = String::deserialize(d)?;")
                out.append("            match s.as_str() {")
                for raw, _num in edef["values"]:
                    out.append(f"                \"{raw}\" => Ok({ename}::{enum_variant(raw)}),")
                out.append(f"                other => Err(serde::de::Error::custom(format!(\"invalid {ename}: {{other}}\"))),")
                out.append("            }")
                out.append("        }")
                out.append("    }")
            out.append("")
        for tname, tdef in dom["types"].items():
            doc = tdef.get("doc", tname)
            out.append(f"    /// {doc}")
            out.append("    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]")
            out.append(f"    pub struct {tname} {{")
            for f in tdef["fields"]:
                repeated = bool(f.get("repeated"))
                optional = not f.get("required")
                rt = rust_type(f["type"], dom, repeated, optional)
                fname = f["name"]
                rs_name = f"r#{fname}" if fname in RUST_KEYWORDS else fname
                attrs = []
                if rs_name != fname:
                    attrs.append(f'rename = "{fname}"')
                if repeated:
                    attrs.append("default")
                elif optional:
                    attrs.append('default, skip_serializing_if = "Option::is_none"')
                attr = f"    #[serde({', '.join(attrs)})]" if attrs else ""
                if attr:
                    out.append(attr)
                out.append(f"    pub {rs_name}: {rt},")
            out.append("    }")
            out.append(f"    impl {tname} {{")
            out.append("        /// Every field at its default value; required fields must be overwritten.")
            out.append("        #[allow(clippy::derivable_impls)]")
            out.append("        pub fn empty() -> Self {")
            out.append("            Self {")
            for f in tdef["fields"]:
                rs_name = f"r#{f['name']}" if f["name"] in RUST_KEYWORDS else f["name"]
                optional = not f.get("required")
                repeated = bool(f.get("repeated"))
                if optional:
                    out.append(f"                {rs_name}: None,")
                elif repeated:
                    out.append(f"                {rs_name}: Vec::new(),")
                elif f.get("required"):
                    out.append(f"                {rs_name}: {rust_default(f['type'], dom)},")
            out.append("            }")
            out.append("        }")
            out.append("    }")
            out.append("")
        out.append("}")
        out.append("")
    return "\n".join(out) + "\n"


# --------------------------------------------------------------------------- go


def go_type(ftype: str, domain: dict, repeated: bool, optional: bool) -> str:
    kind, _owner = owner_of(ftype, domain)
    if kind == "scalar":
        base = GO_SCALAR[ftype]
    elif kind == "shared":
        base = "string"
    else:
        base = ftype
    if repeated:
        return f"[]{base}"
    if optional and base not in ("any", "map[string]any", "[]byte"):
        return f"*{base}"
    return base


def go_zero(ftype: str, domain: dict) -> str:
    kind, _owner = owner_of(ftype, domain)
    if ftype in GO_SCALAR:
        return GO_SCALAR[ftype]
    if kind == "shared":
        return "string"
    return ftype


def gen_go(m: dict) -> str:
    out = [
        "// Code generated by scripts/codegen.py from schemas/spec_manifest.json. DO NOT EDIT.",
        "",
        "package contracts",
        "",
        "import (",
        '\t"bytes"',
        '\t"encoding/json"',
        '\t"fmt"',
        ")",
        "",
        "func isJSONNull(raw json.RawMessage) bool {",
        '\treturn string(bytes.TrimSpace(raw)) == "null"',
        "}",
        "",
        "// Contract constants shared by lyon (Rust) and lyon-business (Go).",
        "const (",
        "\tSteeringQueueCapacity  = 16",
        "\tActiveToolsMin         = 1",
        "\tActiveToolsMax         = 15",
        "\tActiveToolsTargetMin   = 8",
        "\tDiagnosticsBudgetMaxMs = 300",
        ")",
        "",
        "// Envelope is the wire form of a golden fixture: contract + type + payload.",
        "type Envelope struct {",
        '\tContract string         `json:"contract"`',
        '\tType     string         `json:"type"`',
        '\tPayload  map[string]any `json:"payload"`',
        '\tExpectedError string   `json:"expected_error,omitempty"`',
        "}",
        "",
        "// Types is the per-domain registry of payload validators (generated table + hand-written rules).",
        "type Types struct {",
        "\tNames    []string",
        "\tValidate func(t string, payload map[string]any) *Violation",
        "}",
        "",
        "var registry = map[string]Types{}",
        "",
        "// Domain returns the domain registry keyed by contract name.",
        "func Domain(name string) (Types, bool) {",
        "\tt, ok := registry[name]",
        "\treturn t, ok",
        "}",
        "",
        "func init() {",
    ]
    for dom in m["domains"]:
        names = ", ".join(f'"{t}"' for t in dom["types"])
        out.append(
            f'\tregistry["{dom["name"]}"] = Types{{Names: []string{{{names}}}, '
            f'Validate: validate{pascal(dom["name"])}}}')
    out += ["}", ""]
    for dom in m["domains"]:
        for ename, edef in dom.get("enums", {}).items():
            kind = edef["kind"]
            if kind == "int":
                out.append(f"// {ename} is an int enum. Default: {edef['default']}.")
                out.append(f"type {ename} int32")
                out.append("")
                out.append("const (")
                for raw, num in edef["values"]:
                    out.append(f"\t{ename}{enum_variant(raw)} {ename} = {num}")
                out.append(")")
            else:
                out.append(f"// {ename} is a string enum. Default: {edef['default']}.")
                out.append(f"type {ename} string")
                out.append("")
                out.append("const (")
                for raw, _num in edef["values"]:
                    out.append(f'\t{ename}{enum_variant(raw)} {ename} = "{raw}"')
                out.append(")")
            out.append("")
            out.append(f"// Valid{ename} reports whether v is a defined {ename} wire value.")
            out.append(f"func Valid{ename}(v {ename}) bool {{")
            out.append("\tswitch v {")
            out.append("\tcase " + ", ".join(f"{ename}{enum_variant(raw)}" for raw, _ in edef["values"]) + ":")
            out.append("\t\treturn true")
            out.append("\t}")
            out.append("\treturn false")
            out.append("}")
            out.append("")
            raw_go_type = "int32" if kind == "int" else "string"
            out.append(f"// UnmarshalJSON enforces strict wire membership for {ename} (matching Rust serde).")
            out.append(f"func (e *{ename}) UnmarshalJSON(data []byte) error {{")
            out.append(f'\tif isJSONNull(data) {{ return fmt.Errorf("null is not a valid {ename}") }}')
            out.append(f"\tvar raw {raw_go_type}")
            out.append(f'\tif err := json.Unmarshal(data, &raw); err != nil {{ return fmt.Errorf("invalid {ename}: %w", err) }}')
            out.append(f"\tv := {ename}(raw)")
            out.append(f'\tif !Valid{ename}(v) {{ return fmt.Errorf("invalid {ename}: %v", raw) }}')
            out.append("\t*e = v")
            out.append("\treturn nil")
            out.append("}")
            out.append("")
        for tname, tdef in dom["types"].items():
            out.append(f"// {tname} -- {tdef.get('doc', tname)}")
            out.append(f"type {tname} struct {{")
            for f in tdef["fields"]:
                is_rep = bool(f.get("repeated"))
                is_req = bool(f.get("required"))
                gt = go_type(f["type"], dom, is_rep, not is_req)
                omitempty = "" if is_req else ",omitempty"
                out.append(f'\t{pascal(f["name"])} {gt} `json:"{f["name"]}{omitempty}"`')
            out.append("}")
            out.append("")
            out.append(f"// UnmarshalJSON decodes {tname} using exact case-sensitive wire keys, required-field checks, and non-null invariants (matching Rust serde).")
            out.append(f"func (x *{tname}) UnmarshalJSON(data []byte) error {{")
            out.append(f'\tif isJSONNull(data) {{ return fmt.Errorf("{tname}: null object") }}')
            out.append("\tvar raw map[string]json.RawMessage")
            out.append("\tif err := json.Unmarshal(data, &raw); err != nil { return err }")
            out.append(f"\tvar out {tname}")
            for f in tdef["fields"]:
                fname = f["name"]
                gname = pascal(fname)
                is_rep = bool(f.get("repeated"))
                is_req = bool(f.get("required"))
                if is_req and not is_rep:
                    out.append(f'\tif v, ok := raw["{fname}"]; !ok {{')
                    out.append(f'\t\treturn fmt.Errorf("{tname}: missing required field %q", "{fname}")')
                    out.append(f'\t}} else if isJSONNull(v) {{')
                    out.append(f'\t\treturn fmt.Errorf("{tname}: required field %q cannot be null", "{fname}")')
                    out.append(f'\t}} else if err := json.Unmarshal(v, &out.{gname}); err != nil {{')
                    out.append(f'\t\treturn fmt.Errorf("{tname}.{fname}: %w", err)')
                    out.append("\t}")
                elif is_rep:
                    out.append(f'\tif v, ok := raw["{fname}"]; ok {{')
                    out.append(f'\t\tif isJSONNull(v) {{ return fmt.Errorf("{tname}: field %q cannot be null", "{fname}") }}')
                    out.append(f'\t\tif err := json.Unmarshal(v, &out.{gname}); err != nil {{ return fmt.Errorf("{tname}.{fname}: %w", err) }}')
                    out.append("\t}")
                else:
                    out.append(f'\tif v, ok := raw["{fname}"]; ok && !isJSONNull(v) {{')
                    out.append(f'\t\tif err := json.Unmarshal(v, &out.{gname}); err != nil {{ return fmt.Errorf("{tname}.{fname}: %w", err) }}')
                    out.append("\t}")
            out.append("\t*x = out")
            out.append("\treturn nil")
            out.append("}")
            out.append("")
    return "\n".join(out) + "\n"


# --------------------------------------------------------------------------- proto


def proto_type(ftype: str, domain: dict, repeated: bool, optional: bool) -> str:
    kind, _owner = owner_of(ftype, domain)
    if kind == "scalar":
        base = PROTO_SCALAR[ftype]
    elif kind == "shared":
        base = "string"
    else:
        base = ftype
    if repeated:
        return f"repeated {base}"
    if optional:
        return f"optional {base}"
    return base


def gen_protos(m: dict) -> dict[str, str]:
    protos: dict[str, str] = {}
    for dom in m["domains"]:
        name = dom["name"]
        external: set[str] = set()
        for tdef in dom["types"].values():
            for f in tdef["fields"]:
                kind, owner = owner_of(f["type"], dom)
                if kind in ("type", "enum") and owner and owner != name:
                    external.add(owner)
        body: list[str] = [
            f"// {dom['doc']}",
            f"message {pascal(name)}Domain {{}}",
            "",
        ]
        for ename, edef in dom.get("enums", {}).items():
            kind = edef["kind"]
            body.append(f"// {ename}: {kind} enum. UNSPECIFIED = 0 (proto3 requirement; never valid on the wire).")
            body.append(f"enum {ename} {{")
            body.append(f"  {ename}_UNSPECIFIED = 0;")
            for raw, num in edef["values"]:
                body.append(f"  {ename}_{raw.upper().replace('-', '_')} = {num};")
            body.append("}")
            body.append("")
        for tname, tdef in dom["types"].items():
            body.append(f"// {tname}: {tdef.get('doc', tname)}")
            body.append(f"message {tname} {{")
            idx = 1
            for f in tdef["fields"]:
                pt = proto_type(f["type"], dom, bool(f.get("repeated")), not f.get("required"))
                label = "required" if f.get("required") else "optional"
                doc = f.get("doc")
                body.append(f"  // {doc} ({label})" if doc else f"  // {label}")
                body.append(f"  {pt} {f['name']} = {idx};")
                idx += 1
            body.append("}")
            body.append("")
        imports = ['import "google/protobuf/struct.proto";']
        for ext in sorted(external):
            imports.append(f'import "{ext}.proto";')
        head = [
            "// Code generated by scripts/codegen.py from schemas/spec_manifest.json. DO NOT EDIT.",
            'syntax = "proto3";',
            "",
            f"package {m['package']['proto_package']};",
            "",
            *imports,
            "",
        ]
        protos[name] = "\n".join(head + body) + "\n"
    return protos


# --------------------------------------------------------------------------- driver


def gen_json_schemas(m: dict) -> dict[str, str]:
    """Normalize root Draft 2020-12 envelope structure across all 8 JSON schemas while preserving $defs."""
    out: dict[str, str] = {}
    for dom in m["domains"]:
        name = dom["name"]
        spath = ROOT / "schemas" / "json" / f"{name}.schema.json"
        existing = json.loads(spath.read_text(encoding="utf-8"))
        wanted = list(dom.get("enums", {})) + list(dom.get("types", {}))
        defs = existing.get("$defs", {})
        doc = {
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": existing.get("$id", f"https://lyon.local/schemas/{name}.schema.json"),
            "title": existing.get("title", f"Lyon Contracts v2 - {name}"),
            "description": existing.get("description", dom.get("doc", "")),
            "type": "object",
            "additionalProperties": False,
            "required": ["contract", "type", "payload"],
            "properties": {
                "contract": {"const": name},
                "type": {"enum": wanted},
                "payload": {},
                "expected_error": {"type": "string", "minLength": 1},
            },
            "oneOf": [
                {
                    "properties": {
                        "type": {"const": item},
                        "payload": {"$ref": f"#/$defs/{item}"},
                    }
                }
                for item in wanted
            ],
            "$defs": defs,
        }
        out[name] = json.dumps(doc, indent=2, ensure_ascii=False) + "\n"
    return out


def render_all(m: dict) -> dict[Path, str]:
    files = {
        ROOT / "rust" / "src" / "generated.rs": gen_rust(m),
        ROOT / "go" / "generated.go": gen_go(m),
    }
    for name, text in gen_protos(m).items():
        files[ROOT / "schemas" / "proto" / f"{name}.proto"] = text
    for name, text in gen_json_schemas(m).items():
        files[ROOT / "schemas" / "json" / f"{name}.schema.json"] = text
    return files


def main(argv: list[str]) -> int:
    check = "--check" in argv
    m = load_manifest()
    META.update(m)
    files = render_all(m)
    if check:
        drifted = []
        for path, text in files.items():
            if not path.exists() or path.read_text() != text:
                drifted.append(str(path.relative_to(ROOT)))
        if drifted:
            print("DRIFT detected in generated files:")
            for d in drifted:
                print(f"  - {d}")
            return 1
        print(f"codegen --check: OK ({len(files)} generated files, zero drift)")
        return 0
    for path, text in files.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
    print(f"codegen: wrote {len(files)} files")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
