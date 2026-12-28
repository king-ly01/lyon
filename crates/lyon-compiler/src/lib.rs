//! 0-Token Deterministic Trajectory Compiler & Micro-Verify Replay Engine
//! for Lyon Personal (Phase 4).

pub mod compiler;
pub mod runner;

pub use compiler::{
    compile_skill, trajectory_fingerprint, LocalSkillStore, RecordedToolCall, TrajectoryTrace,
};
pub use runner::{
    evaluate_micro_verify, run_compiled_skill, NoopSelfHeal, SelfHealHandler, SkillRunReport,
    StepExecutor,
};
