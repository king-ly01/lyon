//! S0 shared base: `lyon-contracts`.
//!
//! One manifest (`schemas/spec_manifest.json`) drives the JSON Schemas, the proto3
//! files, the Rust types in [`generated`], the Go types in `lyon-contracts/go`,
//! and the golden fixtures in `golden/`. Rust (`lyon`) and Go (`lyon-business`)
//! both run the same golden fixtures for conformance parity.

pub mod generated;
pub mod validate;

pub use contract_envelope::ContractEnvelope;
pub use generated::*;
pub use validate::{
    validate, validate_bytes_sha256, validate_envelope, validate_stream_sequence, Violation,
};

mod contract_envelope {
    pub use crate::generated::ContractEnvelope;
}
