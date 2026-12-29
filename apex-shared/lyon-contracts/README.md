# `lyon-contracts` — Shared S0 Canonical Contracts (Rust + Go)

Single source of truth for Lyon Apex v2 wire contracts across **Lyon Personal (Rust)**, **Lyon Enterprise (Go)**, and **`lyon-desktopd` (M1–M6)**.

## Layout
- `schemas/spec_manifest.json` — Canonical type & enum manifest across all 8 domains
- `schemas/json/*.schema.json` — 8 Draft 2020-12 JSON Schemas (`steering`, `acp_jsonrpc`, `tool_router`, `plugins`, `desktop`, `codeintel`, `memory_dag`, `msghub_reme`)
- `schemas/proto/*.proto` — 8 generated Proto3 schemas (`package lyon.contracts.v2;`)
- `scripts/codegen.py` — Deterministic stdlib-only generator for `.proto`, `rust/src/generated.rs`, and `go/generated.go` (`--check` verifies zero drift)
- `rust/` — Offline-buildable Rust crate (`lyon-contracts`) with serde types, semantic validators, SHA-256 lockfile verifier, and Golden Conformance test suite
- `go/` — Zero-dependency Go module (`lyon.local/apex-shared/lyon-contracts/go`) with identical types, validators, SHA-256 verifier, and Golden Conformance test suite
- `golden/valid/` & `golden/invalid/` — 167 canonical conformance fixtures (86 valid, 81 invalid) covering all 8 domains

## Integration
- **Rust (`lyon`)**: add path dependency `lyon-contracts = { path = "../apex-shared/lyon-contracts/rust" }`
- **Go (`lyon-business`)**: add `replace lyon.local/apex-shared/lyon-contracts/go => ../apex-shared/lyon-contracts/go` in `go.mod`

## Run Full Verification (100% Offline)
```bash
cd /home/linyang/lyon-local/apex-shared/lyon-contracts
python3 scripts/validate_all.py
```
