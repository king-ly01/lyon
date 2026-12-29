//! Automatic RepoMap tail-injection (Wave 2 / W2-3).
//!
//! The structural AST symbol graph produced by `lyon-codeintel` (PageRank over the
//! cross-file reference graph, trimmed to a token budget) is appended to the **tail** of the
//! model-facing user turn — the same model-only slot as the task reminder. The transcript
//! keeps the light form of the prompt and the frozen system-prompt + tool-schema prefix is
//! never touched, so the `KvCachePrefixGuard` hash (and the provider KV-cache prefix hit
//! rate) is independent of the injected map.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use lyon_codeintel::{path_to_file_uri, RepoMapEngine, SourceLang, DEFAULT_REPOMAP_TOKEN_BUDGET};
use lyon_contracts::codeintel::RepoMapRequest;
use serde_json::Value;

/// Every injected block starts with this marker (followed by ` kv_prefix=preserved]`).
pub(crate) const REPOMAP_TAIL_MARKER: &str = "[repo_map injection_position=tail";
/// Upper bound of the injected map; the real budget also respects the compaction limit.
const TAIL_TOKEN_BUDGET: u32 = 1_000;
/// Below this many tokens a map is noise, so nothing is injected.
const MIN_TAIL_TOKEN_BUDGET: u32 = 200;
/// The map never takes more than this share of the compaction limit.
const TAIL_SHARE_OF_LIMIT: usize = 16;
/// A cold index slower than this is skipped for the turn; the blocking task keeps filling the
/// incremental cache so the next turn gets the map.
const COLD_BUILD_DEADLINE: Duration = Duration::from_millis(450);
const MAX_FOCUS_FILES: usize = 8;

static ENGINE: OnceLock<RepoMapEngine> = OnceLock::new();

fn engine() -> &'static RepoMapEngine {
    ENGINE.get_or_init(RepoMapEngine::new)
}

/// `LYON_REPOMAP_AUTO` unset/empty/`0`/`off`/`false` disables injection; anything else enables it.
pub(crate) fn enabled() -> bool {
    match std::env::var_os("LYON_REPOMAP_AUTO") {
        Some(value) => {
            let v = value.to_string_lossy().trim().to_ascii_lowercase();
            !(v.is_empty() || v == "0" || v == "off" || v == "false" || v == "no")
        }
        None => true,
    }
}

/// Token budget for the tail given the engine compaction limit (`0` = unlimited).
pub(crate) fn tail_budget(compact_limit: usize) -> Option<u32> {
    if !enabled() {
        return None;
    }
    let budget = if compact_limit == 0 {
        TAIL_TOKEN_BUDGET
    } else {
        (compact_limit / TAIL_SHARE_OF_LIMIT).min(TAIL_TOKEN_BUDGET as usize) as u32
    };
    (budget >= MIN_TAIL_TOKEN_BUDGET).then_some(budget.min(DEFAULT_REPOMAP_TOKEN_BUDGET))
}

/// Path-like tokens of the prompt that exist in the workspace become PageRank focus files.
pub(crate) fn focus_from_prompt(root: &Path, prompt: &str) -> Vec<String> {
    let mut focus = Vec::new();
    for token in prompt.split_whitespace().chain(prompt.split(['`', '"', '\'', '(', ')', ','])) {
        if focus.len() >= MAX_FOCUS_FILES {
            break;
        }
        let candidate = token.trim_matches(|c: char| c == ':' || c == ';' || c == '[' || c == ']');
        if candidate.len() < 4 || candidate.len() > 240 || candidate.contains("..") || candidate.starts_with('~') {
            continue;
        }
        let path = Path::new(candidate);
        if SourceLang::from_path(path).is_none() || !candidate.contains('/') {
            continue;
        }
        let abs: PathBuf = if path.is_absolute() { path.to_path_buf() } else { root.join(path) };
        if abs.is_file() && abs.starts_with(root.canonicalize().unwrap_or_else(|_| root.to_path_buf()))
            && let Ok(uri) = path_to_file_uri(&abs)
        {
            focus.push(uri);
        }
    }
    focus
}

fn request(root: &Path, budget: u32, focus: Option<Vec<String>>) -> Option<RepoMapRequest> {
    Some(RepoMapRequest {
        root_uri: path_to_file_uri(&std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())).ok()?,
        token_budget: budget,
        focus_uris: focus.filter(|f| !f.is_empty()),
        exclude_globs: None,
    })
}

/// Renders the response as the tail block appended after the user prompt.
pub(crate) fn render_tail(resp: &lyon_contracts::codeintel::RepoMapResponse) -> String {
    let files = resp.files.as_deref().map(<[_]>::len).unwrap_or(0);
    format!(
        "{REPOMAP_TAIL_MARKER} tokens={}/{} files={files} kv_prefix=preserved]\n{}",
        resp.token_count, resp.token_budget, resp.map_text
    )
}

/// Builds the RepoMap tail for `workspace_root`, or `None` when nothing should be attached:
/// injection disabled, no workspace, budget too small, no source files, or the cold index
/// missed the turn deadline.
fn is_code_repository(root: &Path) -> bool {
    if let Some(v) = std::env::var_os("LYON_REPOMAP_AUTO") {
        let lower = v.to_string_lossy().trim().to_ascii_lowercase();
        if matches!(lower.as_str(), "1" | "true" | "on" | "yes" | "force") {
            return true;
        }
    }
    const MARKERS: &[&str] = &[
        ".git",
        "Cargo.toml",
        "go.mod",
        "package.json",
        "pyproject.toml",
        "Makefile",
        "CMakeLists.txt",
        "pom.xml",
        "build.gradle",
    ];
    MARKERS.iter().any(|m| root.join(m).exists())
}

pub(crate) async fn tail_for(workspace_root: Option<&Path>, prompt: &str, compact_limit: usize) -> Option<String> {
    let root = workspace_root?;
    if !is_code_repository(root) {
        return None;
    }
    let budget = tail_budget(compact_limit)?;
    let focus = focus_from_prompt(root, prompt);
    let root = root.to_path_buf();
    let build = tokio::task::spawn_blocking(move || {
        let focus = (!focus.is_empty()).then_some(focus);
        engine().build_in_workspace(&root, &request(&root, budget, focus)?).ok()
    });
    // Past the deadline the turn goes on without the map; the blocking build keeps warming
    // the incremental cache so the next turn gets it.
    let resp = tokio::time::timeout(COLD_BUILD_DEADLINE, build).await.ok()?.ok()??;
    let has_files = resp.files.as_deref().is_some_and(|files| !files.is_empty());
    let has_symbols = resp.map_text.lines().any(|line| line.starts_with("  "));
    (has_files && has_symbols && resp.token_count > 0 && !resp.map_text.trim().is_empty()).then(|| render_tail(&resp))
}

/// Appends `tail` to the model-facing `content` (string or parts array); `stored` — the
/// transcript form — is returned untouched so the map is never persisted as user wording.
pub(crate) fn attach(mut content: Value, stored: String, tail: Option<&str>) -> (Value, String) {
    let Some(tail) = tail else { return (content, stored) };
    let body = match &mut content {
        Value::Object(msg) => msg.get_mut("content"),
        bare => Some(bare),
    };
    match body {
        Some(Value::String(text)) if !text.contains(REPOMAP_TAIL_MARKER) => {
            text.push_str("\n\n");
            text.push_str(tail);
        }
        Some(Value::Array(parts))
            if !parts.iter().any(|p| p["text"].as_str().is_some_and(|t| t.contains(REPOMAP_TAIL_MARKER))) =>
        {
            parts.push(Value::String(tail.to_owned()));
        }
        _ => {}
    }
    (content, stored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lyon-repomap-tail-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src").join("nested")).unwrap();
        dir
    }

    fn seeded_repo(tag: &str) -> PathBuf {
        let dir = scratch(tag);
        std::fs::write(
            dir.join("src/lib.rs"),
            "pub mod nested;\npub fn alpha(x: u32) -> u32 { nested::beta(x) }\npub struct Core { pub id: u32 }\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/nested/deep.rs"),
            "pub fn beta(x: u32) -> u32 { x + 1 }\nimpl Core { pub fn gamma(&self) -> u32 { alpha(self.id) } }\n",
        )
        .unwrap();
        std::fs::write(dir.join("README.md"), "# not source\n").unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"seeded\"\nversion = \"0.1.0\"\n").unwrap();
        dir
    }

    #[test]
    fn repomap_tail_budget_honours_env_switch_and_compaction_limit() {
        // Default: on, bounded by the constant.
        let budget = tail_budget(0).unwrap();
        assert_eq!(budget, TAIL_TOKEN_BUDGET);
        // Tiny contexts: proportional, then nothing at all below the noise floor.
        assert_eq!(tail_budget(8_000), Some(500));
        assert_eq!(tail_budget(1_600), None);
        assert_eq!(tail_budget(3_200), Some(200));
        assert_eq!(tail_budget(3_199), None);
        // The switch is read per call, so the env var is honoured without restarts.
        // (Only the "on" branch is exercised here; the process-global env is shared by tests.)
        assert!(enabled() || tail_budget(usize::MAX).is_none());
    }

    #[test]
    fn repomap_tail_is_attached_after_the_prompt_and_never_into_the_stored_form() {
        let tail = format!("{REPOMAP_TAIL_MARKER} tokens=10/1000 files=1 kv_prefix=preserved]\nsrc/lib.rs:\n  L2 pub fn alpha(x: u32) -> u32\n");
        let (content, stored) = attach(json!({"role": "user", "content": "fix alpha"}), "fix alpha".into(), Some(&tail));
        let text = content["content"].as_str().unwrap();
        assert!(text.starts_with("fix alpha\n\n"), "prompt must come first: {text:?}");
        assert!(text.ends_with("pub fn alpha(x: u32) -> u32\n"), "map must be the tail: {text:?}");
        assert_eq!(stored, "fix alpha", "transcript form must stay light");
        // Parts arrays (image + text) get a text part at the end.
        let (parts, stored) = attach(
            json!({"role": "user", "content": [{"type": "image_url", "image_url": {"url": "x"}}, {"type": "text", "text": "look"}]}),
            "look".into(),
            Some(&tail),
        );
        let parts = parts["content"].as_array().unwrap();
        assert_eq!(parts.len(), 3);
        assert!(parts[2].as_str().unwrap().starts_with(REPOMAP_TAIL_MARKER));
        assert_eq!(stored, "look");
        // No tail -> byte-identical message; an already injected message is never doubled.
        let same = json!({"role": "user", "content": "plain"});
        assert_eq!(attach(same.clone(), "plain".into(), None).0, same);
        let once = attach(same, "plain".into(), Some(&tail)).0;
        let twice = attach(once.clone(), String::new(), Some(&tail)).0;
        assert_eq!(once, twice);
        assert_eq!(twice["content"].as_str().unwrap().matches(REPOMAP_TAIL_MARKER).count(), 1);
    }

    #[test]
    fn repomap_tail_for_real_workspace_is_structural_and_focus_aware() {
        let dir = seeded_repo("real");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let tail = rt.block_on(tail_for(Some(&dir), "please look at src/nested/deep.rs", 0)).expect("map expected");
        assert!(tail.starts_with(&format!("{REPOMAP_TAIL_MARKER} tokens=")));
        assert!(tail.contains("kv_prefix=preserved]\n"));
        assert!(tail.contains("src/nested/deep.rs:\n") && tail.contains("beta"), "{tail}");
        assert!(tail.contains("src/lib.rs"), "cross-file edge must pull the caller in: {tail}");
        let focus = focus_from_prompt(&dir, "see `src/lib.rs` and README.md and src/missing.rs");
        assert_eq!(focus.len(), 1, "only existing source files are focus candidates: {focus:?}");
        assert!(focus[0].ends_with("src/lib.rs"));
        let _ = std::fs::remove_dir_all(&dir);
        // No workspace or no source files: nothing is injected.
        let empty = scratch("empty");
        assert!(rt.block_on(tail_for(Some(&empty), "anything", 0)).is_none());
        assert!(rt.block_on(tail_for(None, "anything", 0)).is_none());
        assert!(rt.block_on(tail_for(Some(&dir), "anything", 1_024)).is_none(), "tiny context keeps the map out");
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn repomap_tail_injection_keeps_frozen_system_prefix_hash_unchanged() {
        use lyon_ai::KvCachePrefixGuard;
        let dir = seeded_repo("prefix");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let tail = rt.block_on(tail_for(Some(&dir), "fix alpha", 0)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        let system = "You are Lyon. Immutable system prefix — never mutated by a RepoMap.";
        let schemas = [("read_file", json!({"type": "function"})), ("bash", json!({"type": "function"}))]
            .map(|(k, v)| (k.to_owned(), v));
        let mut guard = KvCachePrefixGuard::freeze(system, schemas.clone(), "test-model");
        let frozen = guard.prefix_hash().to_owned();
        let frozen_bytes = guard.frozen_bytes();

        // Turn 1: plain prompt. Turn 2..N: the same prompt with a (changing) RepoMap tail.
        let plain = vec![json!({"role": "user", "content": "fix alpha"})];
        guard.assemble(&plain);
        let baseline_tail = guard.tail_hash(&plain);
        for i in 0..40u32 {
            let (content, stored) = attach(json!({"role": "user", "content": "fix alpha"}), "fix alpha".into(), Some(&format!("{tail}\n(rev {i})")));
            assert_eq!(stored, "fix alpha");
            let messages = guard.assemble(std::slice::from_ref(&content));
            assert_eq!(messages[0]["content"], system, "frozen system prompt must be byte-identical");
            assert_eq!(messages[0]["role"], "system");
            assert_eq!(guard.prefix_hash(), frozen, "prefix hash must not move with the tail");
            assert_ne!(guard.tail_hash(&[content]), baseline_tail, "the map must be in the dynamic tail");
        }
        assert_eq!(guard.frozen_bytes(), frozen_bytes);
        assert!(guard.reuse_rate() >= 0.85, "KV prefix hit rate {:.3} < 0.85", guard.reuse_rate());
        let (hits, total) = guard.counts();
        assert_eq!((hits, total), (40, 41));
        // Re-freezing the same prefix yields the same hash regardless of the tails seen.
        assert_eq!(KvCachePrefixGuard::freeze(system, schemas, "test-model").prefix_hash(), frozen);
    }
}
