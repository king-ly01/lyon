#[allow(unused_imports)]
use super::*;

/// Layer 1 of the two-layer corrector: instant, offline and deterministic. It strips
/// filler repetitions (嗯/呃/那个那个), restores workspace and developer vocabulary,
/// turns a spoken file extension (`terminal 点 RS`) into the file name (`terminal.rs`),
/// and normalises CJK/Latin spacing and punctuation. Never changes paths, numbers
/// or identifiers, and never needs the network.
pub fn local_polish(raw: &str, workspace: Option<&Path>) -> String {
    let mut text = crate::voice_daemon::restore_workspace_terms(raw, workspace);
    text = strip_filler_repetitions(&text);
    text = normalize_spoken_extensions(&text);
    normalize_cjk_latin(&text)
}

/// Spoken extensions the ASR writes as `点 rs`, `点RS`, `點 go` after a Latin file stem.
pub(crate) const SPOKEN_EXTENSIONS: &[&str] = &[
    "rs", "go", "py", "ts", "js", "jsx", "tsx", "json", "md", "toml", "yaml", "yml", "txt",
    "sh", "bash", "ps1", "lock", "c", "h", "cpp", "hpp", "java", "kt", "rb", "lua", "php",
    "html", "css", "xml", "sql", "svg", "png", "jpg", "jpeg", "gif", "pdf", "zip", "wav", "mp3",
];

/// Rewrites `点 RS` (any spacing, either case, `點` too) as `.rs` when it follows a Latin
/// file stem: `terminal  点 RS 的 bug` → `terminal.rs 的 bug`. A `点` that is plain Chinese
/// (点击, 一点, 重点) or one without a known extension after it is left alone.
pub fn normalize_spoken_extensions(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '点' || c == '點' {
            // The file stem: the Latin token that ends just before the dot, across the
            // spacing the ASR puts around it.
            let stem_end = out.trim_end().len();
            let stem = &out[..stem_end];
            let latin_stem = stem.chars().last().is_some_and(|p| p.is_ascii_alphanumeric() || p == '_' || p == '-')
                && stem.chars().any(|p| p.is_ascii_alphabetic());
            if let Some(ext) = latin_stem.then(|| spoken_extension(&chars[i + 1..])).flatten() {
                out.truncate(stem_end);
                out.push('.');
                out.push_str(ext.0);
                i += 1 + ext.1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// The known extension the ASR speaks after the dot, with the char count it spans
/// from just after the dot (up to a short run of whitespace, the extension, and
/// nothing alphanumeric or `_` right after it): `RS 的 bug` → `("rs", 2)`.
pub(crate) fn spoken_extension(rest: &[char]) -> Option<(&'static str, usize)> {
    let mut j = 0;
    while j < rest.len() && rest[j].is_whitespace() {
        j += 1;
    }
    if j > 3 {
        return None;
    }
    let ext_start = j;
    while j < rest.len() && rest[j].is_ascii_alphanumeric() {
        j += 1;
    }
    let ext: String = rest[ext_start..j].iter().collect::<String>().to_ascii_lowercase();
    let boundary = j >= rest.len() || !(rest[j].is_ascii_alphanumeric() || rest[j] == '_');
    let known = SPOKEN_EXTENSIONS.iter().copied().find(|known| *known == ext);
    (boundary && known.is_some()).then(|| (known.unwrap_or_default(), j))
}

/// Removes ASR filler runs: `嗯`, `呃`, `那个那个`, `就是就是`, repeated `那个`,
/// and the English `um`/`uh`/`you know` doubled up. Standalone fillers that are
/// part of a word (嗯 in 嗯嗯) or a single `那个` used as a demonstrative are kept.
pub fn strip_filler_repetitions(raw: &str) -> String {
    // Chinese doubled fillers: collapse each run to nothing when repeated, keep a single one.
    let doubled: &[(&str, &str)] = &[
        ("嗯嗯", "嗯"),
        ("呃呃", "呃"),
        ("那个那个", "那个"),
        ("就是就是", "就是"),
        ("然后然后", "然后"),
        ("这个这个", "这个"),
        ("um um", "um"),
        ("uh uh", "uh"),
    ];
    let mut text = raw.to_owned();
    let is_word = |c: char| c.is_alphanumeric();
    loop {
        let before = text.clone();
        for (run, keep) in doubled {
            // A doubled filler is only one when it stands as whole words: `drum
            // umbrella` contains `m um`, never `um um`, and no letter may touch
            // the run on either side (`alum um` keeps its first `um`).
            if run.is_ascii() {
                text = replace_whole_run(&text, run, keep, is_word);
            } else if text.contains(run) {
                text = text.replace(run, keep);
            }
        }
        if text == before {
            break;
        }
    }
    // Filler-only interjections set off by a pause (`嗯，` / `呃，`) go away.
    for word in ["嗯，", "呃，", "嗯、", "呃、", "嗯 ", "呃 "] {
        text = text.replace(word, "");
    }
    // English fillers as standalone words only (`um,`, `uh`, `you know`),
    // never as a substring of a word (`maximum`, `drum`, `uhuru`).
    text = strip_english_fillers(&text);
    text.trim().to_owned()
}

/// Replaces every `run` that stands as whole words (nothing alphanumeric right
/// before or after it) with `keep`; CJK runs go through the plain replace.
pub(crate) fn replace_whole_run(text: &str, run: &str, keep: &str, is_word: impl Fn(char) -> bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(run) {
        let (head, tail) = rest.split_at(at);
        let after = &tail[run.len()..];
        let whole = (head.chars().next_back().is_none_or(|c| !is_word(c))) && after.chars().next().is_none_or(|c| !is_word(c));
        out.push_str(head);
        if whole {
            out.push_str(keep);
            rest = after;
        } else {
            let kept = run.chars().next().map(char::len_utf8).unwrap_or(0);
            out.push_str(&tail[..kept]);
            rest = &tail[kept..];
        }
    }
    out.push_str(rest);
    out
}

/// Removes standalone English filler words: `um`, `uh` and `you know`, each
/// optionally followed by a comma, when set off by word boundaries (start/end of
/// text, whitespace, or punctuation). Letters around the filler keep it: `maximum`
/// and `drum` stay intact. Matching is case-sensitive, as the ASR fillers it
/// targets are lowercase in practice.
pub(crate) fn strip_english_fillers(text: &str) -> String {
    const FILLERS: &[&str] = &["you know", "um", "uh"];
    let is_word = |c: char| c.is_alphanumeric();
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    'outer: while !rest.is_empty() {
        if rest.starts_with(char::is_whitespace) {
            let ws_len = rest.chars().take_while(|c| c.is_whitespace()).map(char::len_utf8).sum::<usize>();
            out.push_str(&rest[..ws_len]);
            rest = &rest[ws_len..];
            continue;
        }
        for filler in FILLERS {
            let Some(tail) = rest.strip_prefix(filler) else { continue };
            let preceded_by_boundary = out.ends_with(|c: char| !is_word(c)) || out.is_empty();
            if !preceded_by_boundary {
                continue;
            }
            let tail = tail.strip_prefix(',').unwrap_or(tail);
            let boundary_after = tail.is_empty() || tail.starts_with(|c: char| !is_word(c));
            if boundary_after {
                // Drop the filler and the whitespace run right after it, keeping
                // one space so the neighbouring words stay separated.
                let ws: usize = tail.chars().take_while(|c| c.is_whitespace()).map(char::len_utf8).sum();
                if ws > 0 && !out.ends_with(char::is_whitespace) {
                    out.push(' ');
                }
                rest = &tail[ws..];
                continue 'outer;
            }
        }
        let c = rest.chars().next().unwrap();
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// One space between a CJK character and a Latin letter/digit, none between two
/// CJK characters or two Latin tokens; Chinese full-width punctuation in CJK
/// runs, ASCII punctuation after Latin text.
pub fn normalize_cjk_latin(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len() + 8);
    let is_cjk = |c: char| {
        matches!(
            c,
            '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' | '\u{3040}'..='\u{30FF}' | '\u{AC00}'..='\u{D7AF}'
        )
    };
    let is_latin = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_');
    let mut prev: Option<char> = None;
    for (i, &c) in chars.iter().enumerate() {
        if let Some(p) = prev {
            let p_cjk = is_cjk(p);
            let c_cjk = is_cjk(c);
            let p_lat = is_latin(p);
            let c_lat = is_latin(c);
            if ((p_cjk && c_lat) || (p_lat && c_cjk)) && !out.ends_with(' ') {
                out.push(' ');
            } else if p_cjk && c_cjk && out.ends_with(' ') {
                out.pop();
            }
        }
        out.push(c);
        prev = Some(c);
        let _ = i;
    }
    // Full-width punctuation inside CJK sentences: ，。！？：； only when the mark sits
    // between CJK text or ends a CJK run; `.` before a Latin token (`文件.rs`),
    // `,` between digits (`1,000`) and any path/identifier punctuation stay ASCII.
    let mut text = out;
    for (ascii, full) in [(',', "，"), ('.', "。"), ('!', "！"), ('?', "？"), (':', "："), (';', "；")] {
        let mut replaced = String::with_capacity(text.len());
        let chars: Vec<char> = text.chars().collect();
        for (i, &c) in chars.iter().enumerate() {
            if c == ascii {
                let prev_cjk = i > 0 && is_cjk(chars[i - 1]);
                let next = chars.get(i + 1).copied();
                let next_cjk = next.is_some_and(is_cjk);
                // Next char is a Latin token char (file extension, decimal, identifier).
                let next_latin = next.is_some_and(|n| n.is_ascii_alphanumeric() || matches!(n, '_' | '/' | '-' | '.' | ':'));
                let prev_digit = i > 0 && chars[i - 1].is_ascii_digit();
                let next_digit = next.is_some_and(|n| n.is_ascii_digit());
                let identifier_like = next_latin || (prev_digit && next_digit);
                if (prev_cjk || next_cjk) && !identifier_like {
                    replaced.push_str(full);
                    continue;
                }
            }
            replaced.push(c);
        }
        text = replaced;
    }
    // Collapse doubled spaces and trim.
    let mut collapsed = String::with_capacity(text.len());
    let mut last_space = false;
    for c in text.chars() {
        if c == ' ' {
            if !last_space {
                collapsed.push(c);
            }
            last_space = true;
        } else {
            collapsed.push(c);
            last_space = false;
        }
    }
    collapsed.trim().to_owned()
}

/// Layer 2 of the two-layer corrector: polish one committed clause with the
/// active chat model under the strict anti-fabrication guard, with a short
/// timeout. Returns `None` (so the caller keeps the Layer 1 text) when offline,
/// unconfigured, slow, or when the model would alter paths/numbers/identifiers.
pub fn polish_enabled(cfg: &VoiceConfig) -> bool {
    cfg.polish || !cfg.translate_to.trim().is_empty()
}

pub(crate) type PolicyWatch = tokio::sync::watch::Sender<u64>;

pub(crate) static POLICY_TX: LazyLock<PolicyWatch> =
    LazyLock::new(|| tokio::sync::watch::channel(0).0);

pub(crate) fn bump_policy_epoch(tx: &PolicyWatch) -> u64 {
    tx.send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    *tx.borrow()
}

pub(crate) fn epoch_of(tx: &PolicyWatch) -> u64 {
    *tx.borrow()
}

pub(crate) async fn revoked_at(tx: &PolicyWatch, epoch: u64) {
    let mut rx = tx.subscribe();
    loop {
        if *rx.borrow_and_update() != epoch {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// Invalidates every in-flight polish/translation request immediately.
pub fn revoke_polish_policy() {
    bump_policy_epoch(&POLICY_TX);
}

pub(crate) fn policy_epoch() -> u64 {
    epoch_of(&POLICY_TX)
}

pub(crate) async fn policy_revoked(epoch: u64) {
    revoked_at(&POLICY_TX, epoch).await
}

/// Sanitized endpoint identity: scheme://host[:port], never credentials or path.
pub fn endpoint_identity(model: &Model) -> String {
    model
        .base
        .host_str()
        .map(|host| match model.base.port() {
            Some(port) => format!("{}://{host}:{port}", model.base.scheme()),
            None => format!("{}://{host}", model.base.scheme()),
        })
        .unwrap_or_else(|| "无法解析的地址".to_owned())
}

/// True only when the user confirmed this exact endpoint and model.
pub fn consent_matches(cfg: &VoiceConfig, model: &Model) -> bool {
    !cfg.consent_endpoint.is_empty()
        && cfg.consent_endpoint == endpoint_identity(model)
        && cfg.consent_model == model.name
}

/// Transcript polish/translation may contact a model only with explicit consent
/// bound to the endpoint and model, and only while polish/translation is enabled.
pub fn polish_allowed(cfg: &VoiceConfig, model: &Model) -> bool {
    polish_enabled(cfg) && consent_matches(cfg, model)
}

/// Sanitized disclosure shown before voice transcription/polish: destination,
/// model, and exactly what text (never raw audio) leaves the process.
pub fn privacy_disclosure(cfg: &VoiceConfig, active_model: Option<&Model>) -> String {
    let wants_remote = polish_enabled(cfg);
    let transcript = if wants_remote {
        match active_model {
            Some(model) => {
                let state = if consent_matches(cfg, model) {
                    "已确认"
                } else {
                    "未确认：不会发送，运行 /voice consent on 确认"
                };
                format!(
                    "转写文本+工作区词表 -> {} ({}) [{state}]",
                    endpoint_identity(model),
                    model.name
                )
            }
            None => "仅本地处理（未配置打磨模型）".to_owned(),
        }
    } else {
        "仅本地处理（未开启精校/翻译，不发送转写文本）".to_owned()
    };
    format!("隐私披露：音频仅在本机识别，不上传原始音频；文本用途：{transcript}")
}

#[cfg_attr(not(test), allow(dead_code))]
pub async fn polish_clause_async(
    client: &reqwest::Client,
    active_model: &Model,
    clause: &str,
    cfg: &VoiceConfig,
    workspace: Option<&Path>,
) -> Option<String> {
    polish_clause_async_at(client, active_model, clause, cfg, workspace, policy_epoch()).await
}

/// Epoch captured when a polish task is queued: if the policy is revoked before
/// the task starts, it sends nothing even though it has not started yet.
pub fn current_policy_epoch() -> u64 {
    policy_epoch()
}

pub async fn polish_clause_async_at(
    client: &reqwest::Client,
    active_model: &Model,
    clause: &str,
    cfg: &VoiceConfig,
    workspace: Option<&Path>,
    epoch: u64,
) -> Option<String> {
    if !polish_allowed(cfg, active_model) || clause.trim().chars().count() < 2 {
        return None;
    }
    let vocab = build_stt_prompt(workspace, cfg);
    let timeout = Duration::from_millis(2_500);
    tokio::select! {
        biased;
        _ = policy_revoked(epoch) => None,
        result = tokio::time::timeout(
            timeout,
            polish_transcript(client, active_model, clause, cfg, &vocab),
        ) => match result {
            Ok(Some(polished)) => Some(polished),
            _ => None,
        },
    }
}

/// One live `/voice` session: drives the 350ms rolling preview and the VAD
/// clause commits over the capture buffer, so only the uncommitted tail past the
/// committed cursor is ever decoded. Committed clauses are frozen immediately;
/// Layer 2 polish for each clause runs in the background and may replace its
/// text when it passes the guard.
#[derive(Default)]
pub struct StreamSession {
    /// First capture sample that is not yet frozen into `committed`.
    pub(crate) cursor: usize,
    pub(crate) committer: segments::ClauseCommitter,
    pub(crate) committed: Vec<String>,
    /// Layer 2 results by clause index.
    pub(crate) polish: Vec<Option<tokio::task::JoinHandle<Option<String>>>>,
    /// Clauses frozen as empty placeholders (`StreamStep::fallback`) whose full-engine
    /// decode is essential, not polish, and the audio to retry them with.
    pub(crate) fallback_indexes: Vec<usize>,
    pub(crate) fallback_pcm: std::collections::HashMap<usize, Vec<i16>>,
    /// The clause (relative to `cursor`) the warm path last failed on and how
    /// many attempts it has had; reset by any other outcome.
    pub(crate) failed: Option<((usize, usize), u8)>,
}

pub(crate) fn replace_task(
    slot: &mut Option<tokio::task::JoinHandle<Option<String>>>,
    handle: Option<tokio::task::JoinHandle<Option<String>>>,
) {
    if let Some(previous) = slot.take() {
        previous.abort();
    }
    *slot = handle;
}

impl Drop for StreamSession {
    fn drop(&mut self) {
        for handle in self.polish.iter_mut().flatten() {
            handle.abort();
        }
    }
}

/// Result of [`StreamSession::finish`].
#[derive(Debug, PartialEq, Eq)]
pub enum FinishOutcome {
    /// The tail held no speech: nothing to add.
    Nothing,
    /// The final clause, already committed into the transcript.
    Clause(String),
    /// Several clauses were buffered after the last tick; all are committed.
    Clauses(Vec<String>),
    /// The tail held speech but the warm preview decode produced nothing; the
    /// range is relative to the slice passed to `finish` and runs from the failed
    /// clause to the end of that slice, so nothing decoded after it is lost.
    /// `committed` holds the clauses this call drained and committed before the
    /// failure (already in the transcript); the caller keeps them attached even
    /// when its own fallback for the failed range fails too.
    DecodeFailed { start: usize, samples: usize, committed: Vec<String> },
}

/// Attempts (one per tick) a clause gets on the warm preview path before it is
/// handed to the full engine. The first failure may be a cold daemon; a clause
/// under the warm daemon's 333 ms minimum fails on every attempt, so re-proposing
/// it forever would stall the preview past it.
pub const MAX_COMMIT_RETRIES: u8 = 2;

/// What the capture loop learned on one `StreamSession::tick`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct StreamStep {
    /// Live preview of the uncommitted tail, if it changed.
    pub preview: Option<String>,
    /// A clause was just frozen (Layer 1 text); the committed transcript grew.
    pub committed_now: Option<String>,
    /// The committer proposed a clause but the warm decode produced nothing: the
    /// VAD state was rolled back so the same audio is proposed again.
    pub commit_failed: bool,
    /// A clause the warm path could not decode after `MAX_COMMIT_RETRIES`: it is
    /// frozen as an empty placeholder at clause index `index` so later speech is
    /// previewed and committed normally, and the caller decodes `pcm` with the
    /// full engine, handing the text back through `attach_fallback` (the same slot
    /// a Layer 2 polish uses). Keeps its place in the transcript; nothing is lost
    /// while the fallback is pending or if it fails.
    pub fallback: Option<FailedClause>,
}

/// A clause handed to the caller's full-engine fallback; see `StreamStep::fallback`.
#[derive(Debug, PartialEq, Eq)]
pub struct FailedClause {
    /// Index of the placeholder in the committed transcript.
    pub index: usize,
    /// The clause's audio.
    pub pcm: Vec<i16>,
}

/// Concatenates decoded clauses the way the script needs: two CJK clauses
/// (Han, kana, Hangul or their full-width punctuation on both sides) touch,
/// while anything else keeps exactly one space between the last word of a clause
/// and the first word of the next, so `maximum` + `value` never becomes
/// `maximumvalue`. Empty clauses contribute nothing (not even a separator).
pub fn join_clauses(clauses: &[String]) -> String {
    let mut out = String::new();
    for clause in clauses.iter().map(|c| c.trim()).filter(|c| !c.is_empty()) {
        if out.is_empty() {
            out.push_str(clause);
            continue;
        }
        let last = out.chars().next_back().unwrap_or(' ');
        let first = clause.chars().next().unwrap_or(' ');
        // Scripts written without spaces between words: Han, Hangul, kana and
        // their (full-width) punctuation. Two such clauses touch; anything
        // else gets exactly one space between them.
        let unspaced = |c: char| {
            matches!(
                c as u32,
                0x2E80..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF
            )
        };
        if !(unspaced(last) && unspaced(first)) {
            out.push(' ');
        }
        out.push_str(clause);
    }
    out
}

impl StreamSession {
    /// Absolute capture offset of the first uncommitted sample.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn committed_text(&self) -> String {
        join_clauses(&self.committed)
    }

    pub fn committed_count(&self) -> usize {
        self.committed.len()
    }

    /// The absolute capture offset of the sample right after a slice-relative
    /// range: the slice fed to `tick`/`finish` always starts at `cursor()`.
    pub(crate) fn absolute(&self, start: usize, samples: usize) -> usize {
        self.cursor + start + samples
    }

    /// Feeds the capture window that must start exactly at `cursor()`. `decode`
    /// transcribes raw PCM with the warm daemon and returns `None` for silence
    /// (the step is then skipped and the cursor stays put). Returns the step or
    /// `None` when there was nothing to decode. A commit whose decode yields
    /// nothing is reported with `commit_failed` after rolling the VAD state back,
    /// so that audio is proposed again on the next tick; once the same clause has
    /// failed `MAX_COMMIT_RETRIES` times it is frozen as an empty placeholder and
    /// reported in `fallback` for the caller's full-engine decode, so a clause the
    /// warm path cannot decode never stalls the preview.
    pub async fn tick<F, Fut>(&mut self, pcm: &[i16], decode: F) -> Option<StreamStep>
    where
        F: FnOnce(Vec<i16>) -> Fut,
        Fut: Future<Output = Option<String>>,
    {
        let before = self.committer.clone();
        match self.committer.tick(pcm) {
            segments::Tick::Idle => None,
            segments::Tick::Preview { start, samples } => {
                let text = decode(pcm[start..start + samples].to_vec()).await?;
                Some(StreamStep { preview: Some(text), committed_now: None, commit_failed: false, fallback: None })
            }
            segments::Tick::Commit { start, samples, .. } => {
                let Some(text) = decode(pcm[start..start + samples].to_vec()).await else {
                    self.committer = before;
                    let attempts = match self.failed {
                        Some((range, n)) if range == (start, samples) => n + 1,
                        _ => 1,
                    };
                    if attempts <= MAX_COMMIT_RETRIES {
                        // Never lose the clause: the cursor stays and the committer is
                        // restored, so the next tick proposes the same audio again.
                        self.failed = Some(((start, samples), attempts));
                        return Some(StreamStep { preview: None, committed_now: None, commit_failed: true, fallback: None });
                    }
                    // Out of attempts: freeze an empty placeholder so the preview
                    // moves on, and hand the audio to the full-engine fallback. The
                    // committer is reset exactly as on a successful commit: its frame
                    // history still ends at the frozen clause, and a later proposal
                    // built on it would cover audio the cursor already passed.
                    self.failed = None;
                    self.cursor = self.absolute(start, samples);
                    self.committer = segments::ClauseCommitter::default();
                    self.committed.push(String::new());
                    self.polish.push(None);
                    return Some(StreamStep {
                        preview: None,
                        committed_now: None,
                        commit_failed: true,
                        fallback: Some(FailedClause { index: self.committed.len() - 1, pcm: pcm[start..start + samples].to_vec() }),
                    });
                };
                self.failed = None;
                let clause = local_polish(&text, None);
                self.cursor = self.absolute(start, samples);
                self.committer = segments::ClauseCommitter::default();
                self.committed.push(clause.clone());
                self.polish.push(None);
                Some(StreamStep { preview: None, committed_now: Some(clause), commit_failed: false, fallback: None })
            }
        }
    }

    /// The task decoding a `StreamStep::fallback` clause with the full engine; it
    /// fills the placeholder at `index` when it resolves in time. `None` leaves
    /// the clause empty. `pcm` is the clause's audio, kept so a placeholder the
    /// task never fills can be handed back for another decode instead of lost.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn attach_fallback(&mut self, index: usize, handle: Option<tokio::task::JoinHandle<Option<String>>>) {
        self.attach_fallback_with_audio(index, handle, Vec::new());
    }

    /// [`Self::attach_fallback`] remembering `pcm` as the audio to retry when the
    /// placeholder stays empty.
    pub fn attach_fallback_with_audio(&mut self, index: usize, handle: Option<tokio::task::JoinHandle<Option<String>>>, pcm: Vec<i16>) {
        if self.polish.get(index).is_some() {
            self.fallback_indexes.push(index);
            self.fallback_pcm.insert(index, pcm);
            if let Some(slot) = self.polish.get_mut(index) {
                replace_task(slot, handle);
            }
        }
    }

    /// Puts a fallback task taken with [`Self::take_fallback_task`] back for its
    /// clause, keeping the clause's audio and its place in the fallback list.
    /// Unlike [`Self::attach_fallback`] this never registers the clause again.
    pub fn park_fallback_task(&mut self, index: usize, handle: Option<tokio::task::JoinHandle<Option<String>>>) {
        if !self.fallback_indexes.contains(&index) {
            return;
        }
        if let Some(slot) = self.polish.get_mut(index) {
            replace_task(slot, handle);
        }
    }

    /// Remembers the Layer 2 task for the clause `tick` or `finish` committed last.
    /// `None` (polish off or no model) keeps the raw clause text.
    pub fn attach_polish(&mut self, handle: Option<tokio::task::JoinHandle<Option<String>>>) {
        if let Some(slot) = self.polish.last_mut() {
            replace_task(slot, handle);
        }
    }

    /// Layer 2 task for the clause at `index`; out of range is ignored.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn attach_polish_at(&mut self, index: usize, handle: Option<tokio::task::JoinHandle<Option<String>>>) {
        if let Some(slot) = self.polish.get_mut(index) {
            replace_task(slot, handle);
        }
    }

    /// Immediately revokes queued/in-flight optional Layer 2 polish requests
    /// (essential fallback decodes for previously committed audio are kept).
    #[allow(dead_code)]
    pub fn cancel_polish(&mut self) {
        for (index, slot) in self.polish.iter_mut().enumerate() {
            if !self.fallback_indexes.contains(&index)
                && let Some(handle) = slot.take()
            {
                handle.abort();
            }
        }
    }

    /// Aborts every pending task, including essential streaming fallbacks, when
    /// the recording or voice privacy policy is cancelled.
    pub fn abort_all_tasks(&mut self) {
        for slot in &mut self.polish {
            if let Some(handle) = slot.take() {
                handle.abort();
            }
        }
        self.fallback_indexes.clear();
        self.fallback_pcm.clear();
    }

    /// Layer 2 tasks for the last `handles.len()` clauses, oldest first.
    pub fn attach_polishes(&mut self, handles: Vec<Option<tokio::task::JoinHandle<Option<String>>>>) {
        let n = handles.len();
        let first = self.polish.len().saturating_sub(n);
        if let Some(slots) = self.polish.get_mut(first..) {
            for (slot, handle) in slots.iter_mut().zip(handles) {
                replace_task(slot, handle);
            }
        }
    }

    /// Appends a clause that was decoded outside the warm preview path (the
    /// tail fallback in `voice_stream_finish`) as the last committed clause.
    pub fn push_final_clause(&mut self, raw: &str, samples: usize) {
        self.committed.push(local_polish(raw, None));
        self.polish.push(None);
        self.cursor += samples;
    }

    /// The final tail on stop, decoded once and committed. `pcm` must start at
    /// `cursor()` and be the freshest capture, so audio that arrived after the
    /// last VAD tick is included: the committer is advanced over it first. On
    /// success the cursor moves to the end of `pcm`. `DecodeFailed` reports that the tail held speech but the warm preview
    /// produced nothing (daemon not warm or an error); the caller must then
    /// decode that tail some other way rather than drop it.
    pub async fn finish<F, Fut>(&mut self, pcm: &[i16], mut decode: F) -> FinishOutcome
    where
        F: FnMut(Vec<i16>) -> Fut,
        Fut: Future<Output = Option<String>>,
    {
        let mut clauses = Vec::new();
        self.failed = None;
        // The committer always works on `pcm[offset..]`, so after a commit the
        // same audio is never proposed twice. `consumed` is the end (relative to
        // `pcm`) of the last committed clause; on a failed decode the cursor moves
        // there and the reported range is rebased accordingly.
        let mut offset = 0usize;
        // Every clause the VAD closes over the freshest buffer is decoded before
        // the open tail, so speech buffered after the last tick is never dropped.
        while let segments::Tick::Commit { start, samples, .. } = self.committer.tick(&pcm[offset..]) {
            let Some(text) = decode(pcm[offset + start..offset + start + samples].to_vec()).await else {
                // The cursor stays at the last committed clause: the range handed
                // back spans from this failed clause to the end of `pcm`, so the
                // caller's full-engine fallback also covers the later pending
                // clauses and the final tail that were never decoded.
                self.cursor += offset;
                return FinishOutcome::DecodeFailed { start: offset + start, samples: pcm.len() - offset - start, committed: clauses };
            };
            let clause = local_polish(&text, None);
            self.committer = segments::ClauseCommitter::default();
            self.committed.push(clause.clone());
            self.polish.push(None);
            clauses.push(clause);
            offset += start + samples;
        }
        match self.committer.final_tail() {
            Some((start, samples)) => {
                if let Some(text) = decode(pcm[offset + start..offset + start + samples].to_vec()).await {
                    let clause = local_polish(&text, None);
                    self.committed.push(clause.clone());
                    self.polish.push(None);
                    clauses.push(clause);
                } else {
                    self.cursor += offset;
                    return FinishOutcome::DecodeFailed { start: offset + start, samples: pcm.len() - offset - start, committed: clauses };
                }
            }
            None if clauses.is_empty() => return FinishOutcome::Nothing,
            None => {}
        }
        // This is the last decode of the capture: the clauses, the pauses that may
        // have ended them and everything after them in `pcm` are now behind the cursor.
        self.cursor += pcm.len();
        self.committer = segments::ClauseCommitter::default();
        match clauses.len() {
            1 => FinishOutcome::Clause(clauses.pop().unwrap()),
            _ => FinishOutcome::Clauses(clauses),
        }
    }

    /// Waits for the Layer 2 polish tasks (at most `budget` in total) and for the
    /// fallback tasks (each at most `budget` as well: they are essential, so they
    /// never get only what the optional polish left of the deadline). Returns the
    /// final text. A task that has not finished in time keeps its clause as is.
    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn resolve(&mut self, budget: Duration) -> String {
        self.resolve_with(budget, budget).await.0
    }

    /// [`Self::resolve`] with a separate per-task budget for fallback clauses, plus
    /// the clause index and PCM of every fallback clause still empty after the wait
    /// (the audio was handed to a full-engine decode that did not land in time, or
    /// produced nothing): the caller must decode it again rather than drop it, and
    /// put the text back at that index with [`Self::restore_clause`] so the retry
    /// lands where the clause was spoken, not after everything decoded later.
    pub async fn resolve_with(&mut self, budget: Duration, fallback_budget: Duration) -> (String, Vec<(usize, Vec<i16>)>) {
        let deadline = Instant::now() + budget;
        let mut out = Vec::with_capacity(self.committed.len());
        let mut undecoded = Vec::new();
        for idx in 0..self.committed.len() {
            let mut text = self.committed[idx].clone();
            let is_fallback = self.fallback_indexes.contains(&idx);
            let report = |undecoded: &mut Vec<_>| undecoded.push((idx, self.fallback_pcm.get(&idx).cloned().unwrap_or_default()));
            if let Some(Some(handle)) = self.polish.get_mut(idx) {
                // Awaiting the handle alone would wait for the model however long
                // it takes; the remaining budget bounds the wait, and a task still
                // running at the deadline is aborted with the original clause kept.
                // A fallback clause is essential, not optional polish: it gets its
                // own budget and is never aborted, so the audio can be retried.
                let left = if is_fallback {
                    fallback_budget
                } else {
                    deadline.saturating_duration_since(Instant::now())
                };
                let mut settled = if left.is_zero() {
                    None
                } else {
                    tokio::time::timeout(left, &mut *handle).await.ok().and_then(|joined| joined.ok())
                };
                // A task that has already finished is harvested whatever is left
                // of the budget: awaiting it cannot block, and discarding a
                // result because an earlier clause spent the deadline would throw
                // away text the model already produced (for a fallback clause,
                // recognized speech). Only a task still running is given up on.
                if settled.is_none() && handle.is_finished() {
                    settled = (&mut *handle).await.ok();
                }
                let mut keep_task = false;
                match settled {
                    Some(Some(text_out)) => text = text_out,
                    Some(None) => {
                        if is_fallback {
                            report(&mut undecoded);
                        }
                    }
                    None if is_fallback => {
                        // Keep the task: it may still land before the caller's own
                        // final attempt, and its audio is reported for a retry.
                        report(&mut undecoded);
                        keep_task = true;
                    }
                    None => handle.abort(),
                }
                // A settled result is final and is written back into the clause, so
                // a later `committed_text()` (the caller's retry loop, a second
                // resolve) keeps the polished or decoded text instead of the
                // Layer 1 placeholder; a fallback task still running is left in
                // place for that second resolve.
                if !keep_task {
                    // A retry (`restore_clause`) may have filled this placeholder
                    // after the task was spawned: the retry wins, the late task is
                    // dropped.
                    if is_fallback && !self.committed[idx].is_empty() {
                        handle.abort();
                        text = self.committed[idx].clone();
                    } else {
                        self.committed[idx] = text.clone();
                    }
                    self.polish[idx] = None;
                }
            } else if is_fallback && text.trim().is_empty() {
                report(&mut undecoded);
            }
            out.push(text);
        }
        (join_clauses(&out), undecoded)
    }

    /// Puts the text a caller's full-engine retry produced for fallback clause
    /// `index` back into that clause, in the place it was spoken. Only an empty
    /// placeholder is replaced: a clause the warm path or its own task already
    /// decoded is never overwritten by a later retry.
    ///
    /// The task still parked for the clause is handed back to the caller
    /// (`take_fallback_task`), so a retry that itself failed can still collect a
    /// result the task produced in the meantime.
    pub fn restore_clause(&mut self, index: usize, text: &str) -> bool {
        if !self.fallback_indexes.contains(&index) || text.trim().is_empty() {
            return false;
        }
        let Some(slot) = self.committed.get_mut(index).filter(|slot| slot.is_empty()) else {
            return false;
        };
        *slot = text.to_owned();
        self.fallback_pcm.remove(&index);
        // A still-pending task for this clause is superseded by the retry.
        if let Some(task) = self.take_fallback_task(index) {
            task.abort();
        }
        true
    }

    /// Takes the fallback task parked for clause `index` out of the session
    /// (`None` when it was never attached, already collected or already taken).
    /// The clause stays a fallback: [`Self::restore_clause`] still accepts text
    /// for it. The caller owns the task and decides whether to await or abort it.
    pub fn take_fallback_task(&mut self, index: usize) -> Option<tokio::task::JoinHandle<Option<String>>> {
        if !self.fallback_indexes.contains(&index) {
            return None;
        }
        self.polish.get_mut(index)?.take()
    }

    /// The audio kept for a retry of fallback clause `index`, when it is still
    /// waiting for text; `None` once the clause was decoded or restored.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn fallback_audio(&self, index: usize) -> Option<&[i16]> {
        self.fallback_pcm.get(&index).map(Vec::as_slice)
    }
}

/// Strict Diff Guard: prevents LLM polish from ever fabricating, answering, or truncating dictation.
/// Uses display-cell width (CJK = 2, ASCII = 1) so Chinese phonetic -> English identifier fixes
/// like "特米诺点RS" (10 cells) -> "terminal.rs" (11 cells) pass cleanly while essays are rejected.
pub fn passes_polish_guard(raw: &str, candidate: &str, translating: bool) -> bool {
    use unicode_width::UnicodeWidthStr;
    let raw_w = raw.width();
    let cand_w = candidate.width();
    if cand_w == 0 || raw_w == 0 {
        return false;
    }
    if candidate.contains('\n') && !raw.contains('\n') && cand_w > raw_w + 20 {
        return false;
    }
    for bad_prefix in ["修正后", "校正后", "转写结果", "Corrected:", "Here is"] {
        if candidate.starts_with(bad_prefix) {
            return false;
        }
    }
    if !translating {
        let ratio = cand_w as f32 / raw_w as f32;
        if !(0.50..=1.60).contains(&ratio) {
            return false;
        }
        // Reject whole-paragraph truncation: retaining only the exact leading
        // paragraph(s) of a multi-paragraph dictation silently drops the rest.
        let raw_paras: Vec<&str> = raw.split('\n').map(str::trim).filter(|p| !p.is_empty()).collect();
        let cand_paras: Vec<&str> = candidate.split('\n').map(str::trim).filter(|p| !p.is_empty()).collect();
        if raw_paras.len() > 1
            && cand_paras.len() < raw_paras.len()
            && cand_paras == raw_paras[..cand_paras.len()]
        {
            return false;
        }
    }
    true
}

/// Full 5-stage precision transcription pipeline from PCM16 microphone samples.
pub async fn transcribe_pcm(
    samples: Vec<i16>,
    cfg: &VoiceConfig,
    active_model: Option<&Model>,
    workspace: Option<&Path>,
) -> Result<TranscriptionResult> {
    let (conditioned, stats) = condition_audio(samples, SAMPLE_RATE)?;
    let wav = encode_wav(&conditioned, SAMPLE_RATE);
    transcribe_audio_bytes_inner(
        &wav,
        "speech.wav",
        "audio/wav",
        stats.speech_duration_ms,
        cfg,
        active_model,
        workspace,
    )
    .await
}

/// Full transcription pipeline from arbitrary audio bytes (`.wav/.mp3/.m4a/.ogg/.flac/.webm`).
/// Transcription never provisions a missing native model implicitly: both explicit
/// audio files and microphone capture require an explicit `/voice setup` install.
pub async fn transcribe_audio_bytes(
    audio_bytes: &[u8],
    filename: &str,
    mime: &str,
    audio_ms: u32,
    cfg: &VoiceConfig,
    active_model: Option<&Model>,
    workspace: Option<&Path>,
) -> Result<TranscriptionResult> {
    transcribe_audio_bytes_inner(
        audio_bytes,
        filename,
        mime,
        audio_ms,
        cfg,
        active_model,
        workspace,
    )
    .await
}

pub(crate) async fn transcribe_audio_bytes_inner(
    audio_bytes: &[u8],
    filename: &str,
    mime: &str,
    audio_ms: u32,
    cfg: &VoiceConfig,
    active_model: Option<&Model>,
    workspace: Option<&Path>,
) -> Result<TranscriptionResult> {
    let started = Instant::now();
    let epoch = policy_epoch();
    let _ = (filename, mime, audio_ms);
    let lang_param = iso639_param(&cfg.language);
    let client = transcription_client(active_model)?;

    // The built-in model is the only engine: a legacy `backend`/`source`/endpoint
    // is normalised away on load, so the native route always runs and nothing
    // dials an external STT.
    let (raw_text, detected_lang, backend_used) = try_local_stt(
        cfg,
        audio_bytes,
        lang_param.as_deref(),
    )
    .await
    .map_err(|e| {
        format!("语音识别失败（{e}）。请运行 /voice setup 显式安装内置模型，或用 /voice 查看状态。")
    })?;

    // Stage 5: hallucination & silence-artifact guard, then Layer 1 (instant, offline).
    let clean_raw = filter_hallucination(&raw_text)
        .ok_or("未检测到有效语音内容（已拦截静音幻觉），请靠近麦克风重试。")?;
    let clean = local_polish(&clean_raw, workspace);
    // Layer 1 may remove everything the raw text held (fillers only): there is no
    // transcript then, so the whole-buffer fallback reports a failure instead of an
    // empty `Ok` a live mode would auto-submit as if it were speech.
    nonempty_transcript(&clean)?;

    // Stage 4: Layer 2 semantic polish with the active chat model (short timeout,
    // anti-fabrication guard); the Layer 1 text stays when it is declined or slow.
    let translate = !cfg.translate_to.trim().is_empty()
        && !cfg.translate_to.trim().eq_ignore_ascii_case("en");
    let (final_text, polished) = if (cfg.polish || translate)
        && let Some(m) = active_model
        && let Some(improved) = polish_clause_async_at(&client, m, &clean, cfg, workspace, epoch).await
    {
        let changed = improved != clean;
        (improved, changed)
    } else {
        (clean.clone(), false)
    };

    let display_lang = if !detected_lang.is_empty() {
        detected_lang
    } else if normalize_language(&cfg.language) != "auto" {
        normalize_language(&cfg.language)
    } else {
        "auto".into()
    };

    Ok(TranscriptionResult {
        text: final_text,
        raw_text: clean,
        detected_language: display_lang,
        backend_used,
        audio_ms,
        stt_ms: started.elapsed().as_millis() as u32,
        polished,
        notice: None,
    })
}

/// A transcript must hold real text: when the local polish removes everything
/// the raw decode held (fillers only) there is no transcript, and the caller gets a
/// failure instead of an empty `Ok` that live mode would auto-submit as speech.
pub(crate) fn nonempty_transcript(text: &str) -> Result<()> {
    if text.trim().is_empty() {
        return Err("语音识别失败：没有识别到任何语音".into());
    }
    Ok(())
}

/// Concise voice diagnostics line for `/doctor` and `/voice config`.
pub fn diagnose() -> String {
    let cfg = VoiceConfig::load();
    let capture = platform_capture::probe_capture_backend()
        .unwrap_or_else(|| "不可用（无本地录音工具/设备，可用 /voice <音频文件>）".into());
    let native_id = preferred_native_model_id(&cfg);
    let native_state = if sherpa_bin_path().is_some() && native_model_dir(native_id).is_some() {
        format!("已就绪 ({native_id} · 离线可用)")
    } else {
        format!("未安装（运行 /voice setup 显式安装内置 {native_id}）")
    };
    let source_state = format!("内置 SenseVoice-Small ({native_id})");
    format!(
        "采集: {capture} · 语音引擎: {source_state} · 状态: {native_state} · 常驻热引擎: {} · 语种: {} · 实时字幕: {} · 本地反射: {} · 语音播报: {} · 自动精校: {} · 自动发送: {}",
        crate::voice_daemon::daemon_status(),
        cfg.lang_badge(),
        if cfg.streaming_subtitles {
            "开"
        } else {
            "关"
        },
        if cfg.reflex_enabled { "开" } else { "关" },
        if cfg.speak_replies { "开" } else { "关" },
        if cfg.polish { "开" } else { "关" },
        if cfg.autosend {
            "开"
        } else {
            "关（填框确认）"
        }
    )
}
