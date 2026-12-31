mod assertions;
mod background;
mod delegation;
pub mod steering;
pub use steering::{DeliveryMode, LoopSteerTracker, SteeringChannel, SteeringItem, SteeringPriority, SteeringSource};
mod mailbox;
mod swarm;
pub(crate) use swarm::Snapshot;
mod subagent_record;
mod verification;
mod turn_feedback;
use turn_feedback::{FALLBACK_HEADERS, command_handoff, fallback_sections, read_output_definition, summarize_result};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use futures_util::{StreamExt, stream::FuturesUnordered};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify, Semaphore, mpsc, oneshot};

use crate::progress::{Event, ToolStatus, safe_display_line, safe_line, safe_text};
use crate::{
    Result,
    agents::Agent,
    hooks::{HookEvent, Hooks},
    model::{Model, Usage},
    permissions::{Level, Mode, Permissions, rules},
    store::Store,
    tools::{FileChange, Tools},
};

mod turn_state;
pub(crate) use turn_state::*;
mod tool_state;
pub(crate) use tool_state::*;
mod engine_loop;
mod engine_turn;
#[allow(unused_imports)]
pub(crate) use engine_turn::TurnSummary;
mod provider_failover;
mod engine_tools;
mod engine_flow;
mod context_window;
#[cfg(test)]
mod schema_contract;
pub(crate) use context_window::*;
mod prune;
pub(crate) use prune::*;
#[cfg(feature = "codeintel")]
mod repomap_inject;




































































































































// --- Wrap-up reserve, scratch cleanup, edit guards and think watchdog ---------------



































#[cfg(test)]
mod tests;








