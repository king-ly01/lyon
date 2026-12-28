//! Lightweight Local DAG Session Tree, Hidden CAS Atomic `/rewind`,
//! L0–L3 Personal Memory, and Local Actor Swarm for Lyon Personal (Phase 4).

pub mod actor;
pub mod cas;
pub mod dag;
pub mod tiers;

pub use actor::{ActorCheckpoint, ActorContext, LocalActorPool, SteeringChannel};
pub use cas::{now_ms, sha256_hex, CasStore};
pub use dag::DagSessionStore;
pub use tiers::{inject_memory_tail_preserving_prefix, LocalMemoryStore};
