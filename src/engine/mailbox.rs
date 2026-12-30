//! File-backed peer mailbox and wakeup schedule for a session's agents (AGY-GAP-07).
//!
//! Every agent of a session (the parent and each persistent async subagent) has a peer
//! name, and may leave a message for any other peer and ask to be woken at a time. The
//! whole state lives in one private JSON file per session,
//! `<store>/peer-mail/<session>/mailbox.json`, rewritten atomically under an exclusive
//! lock on the session directory, so two agents writing at once serialise and a restart
//! reads back exactly what was last committed. Message IDs deduplicate delivery: the
//! same `message_id` sent twice (a retried send after a crash) is accepted once.
use crate::{Result, platform};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::Read,
    path::Path,
};

#[cfg(test)]
use std::path::PathBuf;

const VERSION: u64 = 1;
const MAX_NAME: usize = 64;
const MAX_BODY: usize = 64 * 1024;
const MAX_MESSAGES: usize = 256;
const MAX_WAKEUPS: usize = 64;
/// Per recipient: unread messages held for one peer before a further send is refused.
const MAX_UNREAD_PER_PEER: usize = 64;
/// Per peer: enabled wakeups one peer may hold before a further schedule is refused.
const MAX_WAKEUPS_PER_PEER: usize = 16;
const MAX_FILE: u64 = 8 << 20;
const NOT_A_PEER: &str = "peer name must be 1..=64 of [A-Za-z0-9_-]";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Message {
    pub id: String,
    pub from: String,
    pub to: String,
    pub body: String,
    pub at_ms: u64,
    /// Set once the recipient has read it; unread messages are what a reader returns.
    pub delivered: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Wakeup {
    pub id: String,
    pub peer: String,
    pub at_ms: u64,
    /// A periodic wakeup re-arms itself by this many milliseconds after firing.
    pub every_ms: Option<u64>,
    pub enabled: bool,
    #[serde(default)]
    pub cancelled: bool,
    pub reason: String,
}

/// The committed state of one session's mailbox.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Mailbox {
    pub session: String,
    pub workspace: String,
    pub next: u64,
    pub messages: Vec<Message>,
    pub wakeups: Vec<Wakeup>,
    pub closed: Vec<String>,
}

impl Mailbox {
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.messages.is_empty() && self.wakeups.is_empty()
    }
}

/// What a send did: a fresh message is `Sent` with its ID; a `message_id` already in
/// the mailbox is `Duplicate` and nothing changes (the sender may retry freely).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum Sent {
    Fresh { id: String },
    Duplicate,
}

pub(crate) fn valid_peer(peer: &str) -> bool {
    !peer.is_empty()
        && peer.len() <= MAX_NAME
        && peer.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_body(body: &str) -> bool {
    !body.trim().is_empty() && body.len() <= MAX_BODY && !body.contains('\0')
}

fn valid_message_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_graphic())
}

impl Mailbox {
    /// Leaves `body` for `to` from `from`. A caller-supplied `message_id` deduplicates;
    /// otherwise the next sequence number names the message. A peer may not message
    /// itself: the result would never be read as a peer message.
    pub(crate) fn send(&mut self, from: &str, to: &str, body: &str, message_id: Option<&str>) -> Result<Sent> {
        if !valid_peer(from) || !valid_peer(to) {
            return Err(NOT_A_PEER.into());
        }
        if from != PARENT && self.closed.iter().any(|p| p == from) {
            return Err("peer session has ended; mailbox is read-only after exit".into());
        }
        if to != PARENT && self.closed.iter().any(|p| p == to) {
            return Err("recipient peer has exited; delivery rejected".into());
        }
        if from == to {
            return Err("a peer cannot send a message to itself".into());
        }
        if !valid_body(body) {
            return Err(format!("message body must be 1..={MAX_BODY} bytes without NUL").into());
        }
        if let Some(id) = message_id {
            if !valid_message_id(id) {
                return Err("message_id must be 1..=128 printable ASCII characters".into());
            }
            if self.messages.iter().any(|m| m.id == id) {
                return Ok(Sent::Duplicate);
            }
        }
        // Capacity is refused, never taken from an unread message: a reader must be able
        // to trust that whatever was accepted will be delivered.
        let unread = self.messages.iter().filter(|m| m.to == to && !m.delivered).count();
        if unread >= MAX_UNREAD_PER_PEER {
            return Err(format!("{to} has {unread} unread messages, the per-peer limit; it must read before more is sent").into());
        }
        if self.messages.iter().filter(|m| !m.delivered).count() >= MAX_MESSAGES {
            return Err(format!("mailbox holds {MAX_MESSAGES} unread messages; the peers must read before more is sent").into());
        }
        self.prune(u64::MAX);
        self.next = self.next.checked_add(1).ok_or("mailbox sequence exhausted")?;
        let id = message_id.map(str::to_owned).unwrap_or_else(|| format!("m-{}", self.next));
        self.messages.push(Message {
            id: id.clone(),
            from: from.to_owned(),
            to: to.to_owned(),
            body: body.to_owned(),
            at_ms: crate::log::now_ms(),
            delivered: false,
        });
        // Delivered messages beyond the cap go first; the unread count was checked above,
        // so this can never drop one.
        while self.messages.len() > MAX_MESSAGES {
            let index = self.messages.iter().position(|m| m.delivered).ok_or("mailbox full of unread messages")?;
            self.messages.remove(index);
        }
        Ok(Sent::Fresh { id })
    }

    /// Removes delivered messages and disabled wakeups, oldest first, until the
    /// serialized state fits `limit` bytes and the counts are within their caps.
    /// Returns how many of each went. Retention touches nothing a reader has not seen or
    /// an alarm still armed; whether that is enough is the caller's to check.
    pub(crate) fn prune(&mut self, limit: u64) -> (usize, usize) {
        fn item<T: Serialize>(value: &T) -> u64 {
            serde_json::to_vec(value).map(|bytes| bytes.len() as u64 + 1).unwrap_or(u64::MAX)
        }
        let mut total = serde_json::to_vec(&self.to_json()).map(|bytes| bytes.len() as u64).unwrap_or(u64::MAX);
        let mut delivered = 0;
        while self.messages.len() > MAX_MESSAGES || total > limit {
            let Some(index) = self.messages.iter().position(|m| m.delivered) else { break };
            total = total.saturating_sub(item(&self.messages[index]));
            self.messages.remove(index);
            delivered += 1;
        }
        let mut disabled = 0;
        while self.wakeups.len() > MAX_WAKEUPS || total > limit {
            let Some(index) = self.wakeups.iter().position(|w| !w.enabled) else { break };
            total = total.saturating_sub(item(&self.wakeups[index]));
            self.wakeups.remove(index);
            disabled += 1;
        }
        (delivered, disabled)
    }

    /// The unread messages addressed to `peer`, oldest first, marked delivered.
    pub(crate) fn take_for(&mut self, peer: &str) -> Vec<Message> {
        let mut taken = Vec::new();
        for message in &mut self.messages {
            if !message.delivered && message.to == peer {
                message.delivered = true;
                taken.push(message.clone());
            }
        }
        taken
    }

    /// Schedules a wakeup for `peer` at `at_ms` (epoch ms), repeating every `every_ms`
    /// when given. Returns the new wakeup's ID.
    pub(crate) fn schedule(&mut self, peer: &str, at_ms: u64, every_ms: Option<u64>, reason: &str) -> Result<String> {
        if !valid_peer(peer) {
            return Err(NOT_A_PEER.into());
        }
        if peer != PARENT && self.closed.iter().any(|p| p == peer) {
            return Err("peer session has ended; mailbox is read-only after exit".into());
        }
        if every_ms.is_some_and(|e| e < 1_000) {
            return Err("every_ms must be at least 1000".into());
        }
        if reason.len() > 512 || reason.contains('\0') {
            return Err("wakeup reason must be at most 512 bytes without NUL".into());
        }
        let enabled = self.wakeups.iter().filter(|w| w.peer == peer && w.enabled).count();
        if enabled >= MAX_WAKEUPS_PER_PEER {
            return Err(format!("{peer} already holds {enabled} enabled wakeups, the per-peer limit; cancel one first").into());
        }
        if self.wakeups.iter().filter(|w| w.enabled).count() >= MAX_WAKEUPS {
            return Err(format!("the mailbox holds {MAX_WAKEUPS} enabled wakeups; cancel some before scheduling more").into());
        }
        self.prune(u64::MAX);
        while self.wakeups.len() >= MAX_WAKEUPS {
            let Some(index) = self.wakeups.iter().position(|w| !w.enabled) else {
                return Err(format!("the mailbox holds {MAX_WAKEUPS} wakeups; cancel some before scheduling more").into());
            };
            self.wakeups.remove(index);
        }
        self.next = self.next.checked_add(1).ok_or("mailbox sequence exhausted")?;
        let id = format!("w-{}", self.next);
        self.wakeups.push(Wakeup {
            id: id.clone(),
            peer: peer.to_owned(),
            at_ms,
            every_ms,
            enabled: true,
            cancelled: false,
            reason: reason.to_owned(),
        });
        Ok(id)
    }

    /// Cancels one wakeup by ID; `false` when no enabled wakeup of `peer` has that ID.
    pub(crate) fn cancel(&mut self, peer: &str, id: &str) -> bool {
        match self.wakeups.iter_mut().find(|w| w.id == id && w.peer == peer && !w.cancelled) {
            Some(wakeup) => {
                let was_enabled = wakeup.enabled;
                wakeup.enabled = false;
                wakeup.cancelled = true;
                was_enabled
            }
            None => false,
        }
    }

    /// Stops every future wakeup of `peer` (a cancelled or finished agent); returns how
    /// many were still enabled.
    pub(crate) fn cancel_all(&mut self, peer: &str) -> usize {
        let mut stopped = 0;
        for wakeup in &mut self.wakeups {
            if wakeup.peer == peer && !wakeup.cancelled {
                if wakeup.enabled {
                    stopped += 1;
                }
                wakeup.enabled = false;
                wakeup.cancelled = true;
            }
        }
        stopped
    }

    /// The wakeups of `peer` due at `now_ms`: a one-shot is disabled once fired, a
    /// periodic one is re-armed on its original `every_ms` grid strictly past `now`, so
    /// an exact-period catch-up never sits at `now` and fires twice. Another peer's
    /// alarm stays armed for its own reader;
    /// one peer reading never consumes another's wakeup.
    pub(crate) fn due(&mut self, peer: &str, now_ms: u64) -> Vec<Wakeup> {
        let mut fired = Vec::new();
        if peer != PARENT && self.closed.iter().any(|p| p == peer) {
            return fired;
        }
        for wakeup in &mut self.wakeups {
            if !wakeup.enabled || wakeup.cancelled || wakeup.peer != peer || wakeup.at_ms > now_ms {
                continue;
            }
            fired.push(wakeup.clone());
            match wakeup.every_ms {
                Some(every) if every > 0 => {
                    // Catch up in whole periods so a late wake re-arms past `now` on the
                    // original grid instead of drifting into the past.
                    let elapsed = now_ms - wakeup.at_ms;
                    let periods = (elapsed / every) + 1;
                    wakeup.at_ms = wakeup.at_ms.saturating_add(periods.saturating_mul(every));
                }
                _ => wakeup.enabled = false,
            }
        }
        fired
    }

    /// The peers a reader may address: everyone who has sent or received so far.
    pub(crate) fn peers(&self) -> Vec<String> {
        // The parent included: a delegated child's reader must see who it may address.
        let mut peers: Vec<String> = self
            .messages
            .iter()
            .flat_map(|m| [m.from.as_str(), m.to.as_str()])
            .chain(self.wakeups.iter().map(|w| w.peer.as_str()))
            .chain([PARENT])
            .map(str::to_owned)
            .collect();
        peers.sort();
        peers.dedup();
        peers
    }

    fn to_json(&self) -> Value {
        json!({
            "version": VERSION,
            "session": self.session,
            "workspace": self.workspace,
            "next": self.next,
            "messages": self.messages.iter().map(|m| json!({
                "id": m.id, "from": m.from, "to": m.to, "body": m.body, "at_ms": m.at_ms, "delivered": m.delivered,
            })).collect::<Vec<_>>(),
            "wakeups": self.wakeups.iter().map(|w| json!({
                "id": w.id, "peer": w.peer, "at_ms": w.at_ms, "every_ms": w.every_ms, "enabled": w.enabled,
                "cancelled": w.cancelled, "reason": w.reason,
            })).collect::<Vec<_>>(),
            "closed": self.closed,
        })
    }

    fn from_json(value: &Value, session: &str, workspace: &str) -> Result<Mailbox> {
        if value["version"].as_u64() != Some(VERSION) {
            return Err("unsupported mailbox version; refusing to reset".into());
        }
        if value["session"].as_str() != Some(session) || value["workspace"].as_str() != Some(workspace) {
            return Err("mailbox identity does not match this session/workspace".into());
        }
        let mut next = value["next"].as_u64().ok_or("malformed mailbox sequence")?;
        let mut messages = Vec::new();
        let mut ids = std::collections::BTreeSet::new();
        for item in value["messages"].as_array().ok_or("malformed mailbox messages")? {
            let (Some(id), Some(from), Some(to), Some(body)) = (
                item["id"].as_str(),
                item["from"].as_str(),
                item["to"].as_str(),
                item["body"].as_str(),
            ) else {
                return Err("malformed stored message".into());
            };
            if !valid_message_id(id) || !ids.insert(id.to_owned()) || !valid_peer(from) || !valid_peer(to)
                || from == to || !valid_body(body)
            {
                return Err("invalid stored message".into());
            }
            next = next.max(id.strip_prefix("m-").and_then(|n| n.parse().ok()).unwrap_or(0));
            messages.push(Message {
                id: id.to_owned(),
                from: from.to_owned(),
                to: to.to_owned(),
                body: body.to_owned(),
                at_ms: item["at_ms"].as_u64().ok_or("malformed message timestamp")?,
                delivered: item["delivered"].as_bool().ok_or("malformed message delivery state")?,
            });
        }
        if messages.len() > MAX_MESSAGES {
            return Err("mailbox holds too many messages".into());
        }
        let mut wakeups = Vec::new();
        let mut wake_ids = std::collections::BTreeSet::new();
        for item in value["wakeups"].as_array().ok_or("malformed mailbox wakeups")? {
            let (Some(id), Some(peer)) = (item["id"].as_str(), item["peer"].as_str()) else {
                return Err("malformed stored wakeup".into());
            };
            let every = match &item["every_ms"] {
                Value::Null => None,
                Value::Number(n) => Some(n.as_u64().filter(|e| *e >= 1_000).ok_or("invalid stored wakeup every_ms")?),
                _ => return Err("invalid stored wakeup every_ms".into()),
            };
            let enabled = item["enabled"].as_bool().ok_or("malformed wakeup enabled state")?;
            let cancelled = item["cancelled"].as_bool().ok_or("malformed wakeup cancellation state")?;
            if !valid_message_id(id) || !wake_ids.insert(id.to_owned()) || !valid_peer(peer)
                || enabled && cancelled
                || item["reason"].as_str().is_none_or(|r| r.len() > 512 || r.contains('\0'))
            {
                return Err("invalid stored wakeup".into());
            }
            next = next.max(id.strip_prefix("w-").and_then(|n| n.parse().ok()).unwrap_or(0));
            wakeups.push(Wakeup {
                id: id.to_owned(),
                peer: peer.to_owned(),
                at_ms: item["at_ms"].as_u64().ok_or("malformed wakeup timestamp")?,
                every_ms: every,
                enabled,
                cancelled,
                reason: item["reason"].as_str().ok_or("malformed wakeup reason")?.to_owned(),
            });
        }
        if wakeups.len() > MAX_WAKEUPS {
            return Err("mailbox holds too many wakeups".into());
        }
        let mut closed = Vec::new();
        for peer in value["closed"].as_array().ok_or("malformed closed-peer list")? {
            let peer = peer.as_str().ok_or("malformed closed-peer list")?;
            if !valid_peer(peer) || closed.iter().any(|p| p == peer) {
                return Err("malformed closed-peer list".into());
            }
            closed.push(peer.to_owned());
        }
        if closed.len() > MAX_MESSAGES {
            return Err("malformed closed-peer list".into());
        }
        Ok(Mailbox { session: session.to_owned(), workspace: workspace.to_owned(), next, messages, wakeups, closed })
    }
}

/// The parent agent's peer name; a subagent is addressed by its run ID (`sub-3`).
pub(crate) const PARENT: &str = "parent";

/// The per-session store: `<store>/peer-mail/<session>/mailbox.json`, private to the
/// user, written atomically under an exclusive lock on the session directory.
pub(crate) struct Store {
    dir: platform::Dir,
    session: String,
    workspace: String,
}

impl Store {
    fn session_dir(store: &Path, session: &str, create: bool) -> Result<Option<platform::Dir>> {
        if !valid_peer(session) {
            return Err(NOT_A_PEER.into());
        }
        let open = |root: &Path| -> Result<Option<platform::Dir>> {
            match platform::open_absolute_dir(root) {
                Ok(dir) => Ok(Some(dir)),
                Err(error) if platform::refusal(error.as_ref()) == Some(platform::Refusal::Missing) => Ok(None),
                Err(error) => Err(error),
            }
        };
        let path = store.join("peer-mail").join(session);
        if !create {
            return open(&path);
        }
        let parent = platform::create_absolute_dir(store)?;
        let mail = parent.create_private("peer-mail")?;
        let created = mail.create_private(session)?;
        let _ = open(&path)?;
        Ok(Some(created))
    }

    /// Opens (creating if needed) the session's mailbox directory.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn open(store: &Path, session: &str) -> Result<Store> {
        let workspace = store
            .canonicalize()
            .map_err(|error| format!("cannot resolve mailbox workspace: {error}"))?
            .to_string_lossy()
            .into_owned();
        Self::open_in(store, session, &workspace)
    }

    pub(crate) fn open_in(store: &Path, session: &str, workspace: &str) -> Result<Store> {
        if workspace.is_empty() {
            return Err("mailbox workspace binding is empty".into());
        }
        let dir = Self::session_dir(store, session, true)?.ok_or("missing mailbox directory")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = dir.file().metadata()?;
            if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o7777 != 0o700 {
                return Err("mailbox directory must be private to the current user".into());
            }
        }
        Ok(Store { dir, session: session.to_owned(), workspace: workspace.to_owned() })
    }

    /// Runs `edit` under the exclusive session lock and commits the result atomically;
    /// the closure's value is returned, and a closure error leaves the file untouched.
    /// The committed size is checked against `MAX_FILE` *before* anything is written: a
    /// mailbox that would not fit is never produced, because `load` refuses to read one.
    /// Delivered messages and disabled wakeups are dropped to fit; unread messages and
    /// armed wakeups are kept, and when they alone exceed the limit the edit is refused.
    pub(crate) fn update<T>(&self, edit: impl FnOnce(&mut Mailbox) -> Result<T>) -> Result<T> {
        let _guard = self.dir.lock()?;
        let mut mailbox = self.load()?;
        let value = edit(&mut mailbox)?;
        self.write_mailbox(&mut mailbox)?;
        Ok(value)
    }

    fn write_mailbox(&self, mailbox: &mut Mailbox) -> Result<()> {
        let mut bytes = serde_json::to_vec(&mailbox.to_json())?;
        if bytes.len() as u64 > MAX_FILE {
            let (delivered, disabled) = mailbox.prune(MAX_FILE);
            bytes = serde_json::to_vec(&mailbox.to_json())?;
            if bytes.len() as u64 > MAX_FILE {
                return Err(format!(
                    "mailbox would exceed {} MiB even after dropping {delivered} delivered messages and {disabled} spent wakeups; unread messages and armed wakeups are kept, peers must read and cancel first",
                    MAX_FILE >> 20
                )
                .into());
            }
        }
        self.dir.write("mailbox.json", &bytes, private_mode())?;
        self.dir.sync_all()?;
        Ok(())
    }

    /// Polls, revalidates, and dispatches due wakeups while the mailbox
    /// transaction lock is still held, so cancellation, close, or identity changes
    /// cannot slip between the final check and `on_fire`.
    fn dispatch(&self, now_ms: u64, mut on_fire: impl FnMut(Vec<(String, Vec<Wakeup>)>)) -> Result<()> {
        let _guard = self.dir.lock()?;
        let mut mailbox = self.load()?;
        let fired = poll_mailbox(&mut mailbox, now_ms);
        let verified = revalidate_mailbox(&mailbox, fired, now_ms);
        self.write_mailbox(&mut mailbox)?;
        if !verified.is_empty() {
            on_fire(verified);
        }
        Ok(())
    }

    /// Rechecks the acting peer's terminal state under the same transaction lock as the
    /// mutation, so a concurrent `close_peer` cannot race a send or wakeup change.
    pub(crate) fn update_open<T>(
        &self,
        peer: &str,
        edit: impl FnOnce(&mut Mailbox) -> Result<T>,
    ) -> Result<T> {
        self.update(|mailbox| {
            if peer != PARENT && mailbox.closed.iter().any(|p| p == peer) {
                return Err("peer session has ended; mailbox is read-only after exit".into());
            }
            edit(mailbox)
        })
    }

    fn load(&self) -> Result<Mailbox> {
        let Some((file, _)) = self.dir.open_file("mailbox.json")? else {
            return Ok(Mailbox {
                session: self.session.clone(),
                workspace: self.workspace.clone(),
                ..Mailbox::default()
            });
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = file.metadata()?;
            if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o7777 != 0o600 {
                return Err("mailbox file must be private to the current user".into());
            }
        }
        let mut bytes = Vec::new();
        file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE {
            return Err("mailbox file too large".into());
        }
        Mailbox::from_json(&serde_json::from_slice(&bytes)?, &self.session, &self.workspace)
    }

    /// A consistent read (the lock is taken so a writer is never read half-way).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn read(&self) -> Result<Mailbox> {
        let _guard = self.dir.lock()?;
        self.load()
    }

    /// Marks a peer terminal: cancels its wakeups, drops undelivered messages
    /// addressed to it, and records the exit so later sends/reads are refused.
    /// Messages the peer already sent to others stay deliverable.
    pub(crate) fn close_peer(&self, peer: &str) -> Result<usize> {
        if !valid_peer(peer) {
            return Err("invalid peer".into());
        }
        self.update(|mailbox| {
            let before = mailbox.messages.len();
            mailbox.messages.retain(|m| m.to != peer);
            let after_messages = mailbox.messages.len();
            mailbox.messages.truncate(MAX_MESSAGES);
            let removed = before.saturating_sub(after_messages)
                + after_messages.saturating_sub(mailbox.messages.len());
            let wakes = mailbox.wakeups.len();
            mailbox.wakeups.retain(|w| w.peer != peer);
            if !mailbox.closed.iter().any(|p| p == peer) {
                if mailbox.closed.len() >= MAX_MESSAGES {
                    mailbox.closed.remove(0);
                }
                mailbox.closed.push(peer.to_owned());
            }
            Ok(removed + wakes.saturating_sub(mailbox.wakeups.len()))
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_closed(&self, peer: &str) -> Result<bool> {
        let _guard = self.dir.lock()?;
        Ok(self.load()?.closed.iter().any(|p| p == peer))
    }
}

/// Fires due wakeups on its own so an alarm does not wait for an explicit mailbox
/// read. `poll` is the deterministic, synchronous step (lock-serialised with every
/// other mailbox writer) and `run` is the cancellable ticker an interactive session
/// spawns; a test can drive either with a fake clock.
pub(crate) struct WakeupDispatcher {
    store: Store,
    every: std::time::Duration,
}

impl WakeupDispatcher {
    pub(crate) fn new(store: Store, tick_ms: u64) -> Self {
        Self {
            store,
            every: std::time::Duration::from_millis(tick_ms.max(1)),
        }
    }

    /// Fires every wakeup due at `now_ms`, for all peers, one batch per peer.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn poll(&self, now_ms: u64) -> Result<Vec<(String, Vec<Wakeup>)>> {
        if self.store.read()?.wakeups.iter().all(|wakeup| {
            !wakeup.enabled || wakeup.cancelled || wakeup.at_ms > now_ms
        }) {
            return Ok(Vec::new());
        }
        self.store.update(|mailbox| Ok(poll_mailbox(mailbox, now_ms)))
    }

    /// Revalidates a polled batch against the committed session/workspace, peer
    /// liveness, cancellation markers, and deadlines immediately before dispatch.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn revalidate(&self, fired: Vec<(String, Vec<Wakeup>)>, now_ms: u64) -> Result<Vec<(String, Vec<Wakeup>)>> {
        if fired.is_empty() {
            return Ok(fired);
        }
        let mailbox = self.store.read()?;
        if mailbox.session != self.store.session || mailbox.workspace != self.store.workspace {
            return Ok(Vec::new());
        }
        Ok(revalidate_mailbox(&mailbox, fired, now_ms))
    }

    /// Runs [`WakeupDispatcher::poll`] every tick until `stop` turns true, passing
    /// each fired batch to `on_fire`; cancellation wakes the loop immediately.
    pub(crate) async fn run(
        &self,
        mut stop: tokio::sync::watch::Receiver<bool>,
        now_ms: impl Fn() -> u64,
        mut on_fire: impl FnMut(Vec<(String, Vec<Wakeup>)>),
    ) -> Result<()> {
        let mut ticker = tokio::time::interval(self.every);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let now = now_ms();
                    self.store.dispatch(now, &mut on_fire)?;
                }
                _ = stop.wait_for(|value| *value) => return Ok(()),
            }
        }
    }
}

fn poll_mailbox(mailbox: &mut Mailbox, now_ms: u64) -> Vec<(String, Vec<Wakeup>)> {
    let mut fired = Vec::new();
    for peer in mailbox.peers() {
        let due = mailbox.due(&peer, now_ms);
        if !due.is_empty() {
            fired.push((peer, due));
        }
    }
    fired
}

/// Final check against committed state: each polled wakeup must still belong to
/// the same live peer, be due, uncancelled, and in the exact post-poll state
/// (periodic re-armed strictly past `now`; one-shot spent at its polled deadline).
fn revalidate_mailbox(mailbox: &Mailbox, fired: Vec<(String, Vec<Wakeup>)>, now_ms: u64) -> Vec<(String, Vec<Wakeup>)> {
    let mut verified = Vec::new();
    for (peer, wakeups) in fired {
        if mailbox.closed.iter().any(|p| p == &peer) {
            continue;
        }
        let keep: Vec<Wakeup> = wakeups
            .into_iter()
            .filter(|batch| {
                if batch.at_ms > now_ms || batch.peer != peer {
                    return false;
                }
                let Some(current) = mailbox.wakeups.iter().find(|w| w.id == batch.id && w.peer == peer) else {
                    return false;
                };
                if current.cancelled || current.every_ms != batch.every_ms {
                    return false;
                }
                match current.every_ms {
                    Some(_) => current.enabled && current.at_ms > now_ms && current.at_ms > batch.at_ms,
                    None => !current.enabled && current.at_ms == batch.at_ms,
                }
            })
            .collect();
        if !keep.is_empty() {
            verified.push((peer, keep));
        }
    }
    verified
}

#[cfg(unix)]
fn private_mode() -> Option<std::fs::Permissions> {
    use std::os::unix::fs::PermissionsExt;
    Some(std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn private_mode() -> Option<std::fs::Permissions> {
    None
}

/// Where a session's mailbox lives, for `doctor` and tests.
#[cfg(test)]
pub(crate) fn path_for(store: &Path, session: &str) -> Result<PathBuf> {
    if !valid_peer(session) {
        return Err(NOT_A_PEER.into());
    }
    Ok(store.join("peer-mail").join(session).join("mailbox.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lyon-mailbox-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn agy_gap07_bidirectional_delivery_and_dedup() {
        let mut box_ = Mailbox::default();
        assert_eq!(box_.send(PARENT, "sub-1", "inspect src/engine.rs", Some("job-1")).unwrap(), Sent::Fresh { id: "job-1".into() });
        // A retried send with the same message_id is accepted once and changes nothing.
        assert_eq!(box_.send(PARENT, "sub-1", "inspect src/engine.rs", Some("job-1")).unwrap(), Sent::Duplicate);
        assert_eq!(box_.messages.len(), 1);
        assert_eq!(box_.send("sub-1", PARENT, "done: 2 findings", None).unwrap(), Sent::Fresh { id: "m-2".into() });
        assert_eq!(box_.send("sub-1", "sub-2", "hand over the parser", None).unwrap(), Sent::Fresh { id: "m-3".into() });
        // Delivery is addressed and one-shot: the second read finds nothing new.
        let parent_reads = box_.take_for(PARENT);
        assert_eq!(parent_reads.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(), ["done: 2 findings"]);
        assert!(box_.take_for(PARENT).is_empty());
        let sub1 = box_.take_for("sub-1");
        assert_eq!(sub1.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["job-1"]);
        assert_eq!(sub1[0].from, PARENT);
        assert_eq!(box_.take_for("sub-2")[0].from, "sub-1");
        // The parent's read did not touch the children's messages and the file shows
        // every message as delivered to exactly one reader.
        assert!(box_.messages.iter().all(|m| m.delivered));
        // Invalid peers, self-sends and empty bodies are refused without side effects.
        let before = box_.clone();
        assert!(box_.send("", "sub-1", "x", None).is_err());
        assert!(box_.send(PARENT, "bad peer", "x", None).is_err());
        assert!(box_.send("sub-1", "sub-1", "x", None).is_err());
        assert!(box_.send(PARENT, "sub-1", "   ", None).is_err());
        assert!(box_.send(PARENT, "sub-1", "x\0y", None).is_err());
        assert_eq!(box_, before);
    }

    #[test]
    fn agy_gap07_wakeup_schedule_cancel_and_reschedule() {
        let mut box_ = Mailbox::default();
        let once = box_.schedule("sub-1", 1_000, None, "report back").unwrap();
        let periodic = box_.schedule("sub-2", 1_000, Some(5_000), "poll status").unwrap();
        assert_eq!(once, "w-1");
        assert_eq!(periodic, "w-2");
        assert!(box_.schedule("sub-2", 0, Some(10), "too fast").is_err());
        assert!(box_.due("sub-1", 999).is_empty(), "nothing fires early");
        // Wakeups belong to their peer: sub-1's read fires only its own and leaves
        // sub-2's alarm armed for sub-2's own read.
        let fired = box_.due("sub-1", 1_000);
        assert_eq!(fired.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(), ["w-1"]);
        assert!(!box_.wakeups[0].enabled);
        assert!(box_.wakeups[1].enabled && box_.wakeups[1].at_ms == 1_000, "another peer's alarm is untouched");
        let fired = box_.due("sub-2", 1_000);
        assert_eq!(fired.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(), ["w-2"]);
        assert_eq!(fired[0].every_ms, Some(5_000));
        // Periodic re-armed; a late wake catches up without drift.
        assert_eq!(box_.wakeups[1].at_ms, 6_000);
        assert!(box_.due("sub-2", 6_000)[0].id == "w-2");
        assert!(box_.due("sub-2", 17_250)[0].id == "w-2");
        assert_eq!(box_.wakeups[1].at_ms, 21_000);
        // Cancel is scoped to the owning peer and only touches enabled wakeups.
        assert!(!box_.cancel("sub-1", "w-2"), "another peer cannot cancel it");
        assert!(box_.cancel("sub-2", "w-2"));
        assert!(!box_.cancel("sub-2", "w-2"), "already cancelled");
        assert!(box_.due("sub-2", 100_000).is_empty());
        // Cancelling everything for a peer stops its future wakeups only.
        box_.schedule("sub-1", 5, None, "a").unwrap();
        box_.schedule("sub-2", 5, None, "b").unwrap();
        assert_eq!(box_.cancel_all("sub-1"), 1);
        assert!(box_.due("sub-1", 100_000).is_empty());
        assert!(box_.due("sub-2", 100_000).iter().all(|w| w.peer == "sub-2"));
    }

    #[test]
    fn agy_gap07_capacity_is_refused_never_taken_from_unread_or_armed() {
        let mut box_ = Mailbox::default();
        // The per-peer unread limit: a further message for one recipient is refused by
        // name, and another recipient is unaffected.
        for n in 0..MAX_UNREAD_PER_PEER {
            box_.send(PARENT, "sub-1", &format!("job {n}"), None).unwrap();
        }
        let full = box_.send(PARENT, "sub-1", "one too many", None).unwrap_err().to_string();
        assert!(full.contains("sub-1") && full.contains("unread"), "{full}");
        assert_eq!(box_.send(PARENT, "sub-2", "still room", None).unwrap(), Sent::Fresh { id: format!("m-{}", MAX_UNREAD_PER_PEER + 1) });
        assert_eq!(box_.messages.len(), MAX_UNREAD_PER_PEER + 1, "nothing was evicted");
        // Reading frees the recipient's slot; the delivered messages stay in the file.
        assert_eq!(box_.take_for("sub-1").len(), MAX_UNREAD_PER_PEER);
        assert!(box_.send(PARENT, "sub-1", "after reading", None).is_ok());
        assert_eq!(box_.messages.iter().filter(|m| m.to == "sub-1" && !m.delivered).count(), 1);
        // Wakeups: the per-peer limit of enabled alarms is refused by name; cancelled or
        // spent alarms do not count and are pruned before anything armed.
        for _ in 0..MAX_WAKEUPS_PER_PEER {
            box_.schedule("sub-1", 1_000_000, None, "later").unwrap();
        }
        let full = box_.schedule("sub-1", 1_000_000, None, "one too many").unwrap_err().to_string();
        assert!(full.contains("sub-1") && full.contains("wakeups"), "{full}");
        assert!(box_.schedule("sub-2", 1_000_000, None, "other peer").is_ok());
        assert_eq!(box_.cancel_all("sub-1"), MAX_WAKEUPS_PER_PEER);
        assert!(box_.schedule("sub-1", 1_000_000, None, "after cancelling").is_ok());
        // With the global cap reached by armed wakeups alone, nothing is dropped.
        let mut armed = Mailbox::default();
        for n in 0..MAX_WAKEUPS {
            let peer = format!("sub-{}", n / MAX_WAKEUPS_PER_PEER + 1);
            armed.schedule(&peer, 1, None, "armed").unwrap();
        }
        let full = armed.schedule("sub-99", 1, None, "no room").unwrap_err().to_string();
        assert!(full.contains("enabled wakeups"), "{full}");
        assert_eq!(armed.wakeups.len(), MAX_WAKEUPS);
        assert!(armed.wakeups.iter().all(|w| w.enabled && w.peer != "sub-99"));
    }

    #[test]
    fn agy_gap07_oversized_edit_is_refused_before_commit_and_recovers_by_reading() {
        let store = temp_store("size");
        let a = Store::open(&store, "big").unwrap();
        let body = "x".repeat(MAX_BODY);
        // Bodies of 64 KiB spread over three recipients so the per-peer unread limit is
        // not what stops the test; the serialized size limit refuses an edit eventually.
        let mut accepted = 0;
        let mut refused = None;
        for n in 0..140usize {
            let to = format!("sub-{}", n % 3 + 1);
            match a.update(|b| b.send(PARENT, &to, &body, None).map(|_| ())) {
                Ok(()) => accepted += 1,
                Err(error) => {
                    refused = Some(error.to_string());
                    break;
                }
            }
        }
        let refused = refused.expect("the size limit refuses an edit eventually");
        assert!(refused.contains("MiB"), "{refused}");
        assert!(accepted < 140, "the limit was hit");
        // The file on disk is what the last accepted edit wrote: loadable, nothing lost.
        let on_disk = Store::open(&store, "big").unwrap().read().unwrap();
        assert_eq!(on_disk.messages.len(), accepted);
        assert!(on_disk.messages.iter().all(|m| !m.delivered));
        assert!(std::fs::metadata(path_for(&store, "big").unwrap()).unwrap().len() <= MAX_FILE);
        // A refused edit leaves no trace.
        let next = on_disk.next;
        assert!(a.update(|b| b.send(PARENT, "sub-1", &body, None).map(|_| ())).is_err());
        let after_refusal = Store::open(&store, "big").unwrap().read().unwrap();
        assert_eq!(after_refusal.next, next);
        assert_eq!(after_refusal.messages.len(), accepted);
        // Reading delivers the backlog; the next edit prunes delivered messages to fit
        // and commits, so the mailbox is usable again without losing anything unread.
        a.update(|b| {
            for peer in ["sub-1", "sub-2", "sub-3"] {
                b.take_for(peer);
            }
            Ok(())
        })
        .unwrap();
        a.update(|b| b.send(PARENT, "sub-1", "small again", None).map(|_| ())).unwrap();
        let after = Store::open(&store, "big").unwrap().read().unwrap();
        assert!(after.messages.iter().any(|m| m.body == "small again" && !m.delivered), "the mailbox accepts again");
        assert!(std::fs::metadata(path_for(&store, "big").unwrap()).unwrap().len() <= MAX_FILE, "the file stays loadable");
        assert_eq!(Store::open(&store, "big").unwrap().read().unwrap().messages.len(), after.messages.len(), "reload agrees");
        // Pruning to fit is deterministic: force the committed file over the limit with
        // delivered bodies, then one small edit must drop delivered messages to commit.
        let delivered_only = Store::open(&store, "fit").unwrap();
        for n in 0..130usize {
            let to = format!("sub-{}", n % 3 + 1);
            delivered_only.update(|b| {
                b.send(PARENT, &to, &body, None)?;
                let _ = b.take_for(&to);
                Ok(())
            })
            .unwrap();
        }
        let before = delivered_only.read().unwrap().messages.len();
        assert!(before < 130 && before > 100, "delivered backlog is pruned to fit the limit: {before}");
        assert!(std::fs::metadata(path_for(&store, "fit").unwrap()).unwrap().len() <= MAX_FILE);
        delivered_only.update(|b| b.send(PARENT, "sub-1", "fits now", None).map(|_| ())).unwrap();
        let fit = delivered_only.read().unwrap();
        assert!(fit.messages.iter().any(|m| m.body == "fits now" && !m.delivered), "the edit commits");
        assert!(fit.messages.len() <= before + 1, "nothing unread is lost and nothing beyond the cap is kept");
        assert!(std::fs::metadata(path_for(&store, "fit").unwrap()).unwrap().len() <= MAX_FILE, "the committed file fits");
        std::fs::remove_dir_all(&store).unwrap();
    }

    #[test]
    fn agy_gap07_persist_reload_and_atomic_update() {
        let store = temp_store("reload");
        let a = Store::open(&store, "s1").unwrap();
        assert!(a.read().unwrap().is_empty());
        a.update(|b| b.send(PARENT, "sub-1", "first", None).map(|_| ())).unwrap();
        a.update(|b| {
            b.schedule("sub-1", 42, Some(60_000), "tick").map(|_| ())
        })
        .unwrap();
        // A closure that fails commits nothing.
        let r = a.update(|b| b.send("sub-1", "sub-1", "self", None));
        assert!(r.is_err());
        // A fresh handle (what a restart gets) sees exactly the committed state.
        let b = Store::open(&store, "s1").unwrap();
        let reloaded = b.read().unwrap();
        assert_eq!(reloaded.messages.len(), 1);
        assert_eq!(reloaded.messages[0].body, "first");
        assert_eq!(reloaded.wakeups[0].id, "w-2");
        assert_eq!(reloaded.wakeups[0].every_ms, Some(60_000));
        assert_eq!(reloaded.next, 2);
        // Sequence numbers continue after the reload, never colliding.
        let sent = b.update(|x| x.send("sub-1", PARENT, "reply", None)).unwrap();
        assert_eq!(sent, Sent::Fresh { id: "m-3".into() });
        // The file is private and the directory 0700.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = path_for(&store, "s1").unwrap();
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o600);
            assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o7777, 0o700);
        }
        // Bad session names never become directory names.
        assert!(Store::open(&store, "../escape").is_err());
        assert!(path_for(&store, "a/b").is_err());
        std::fs::remove_dir_all(&store).unwrap();
    }

    #[test]
    fn agy_gap07_close_peer_cleans_terminal_state_and_refuses_invalid_peer() {
        let store = temp_store("close");
        let s = Store::open(&store, "s1").unwrap();
        s.update(|b| {
            b.send(PARENT, "sub-1", "inspect", Some("job-1")).map(|_| ())?;
            b.send("sub-1", PARENT, "finding", Some("reply-1")).map(|_| ())?;
            b.send(PARENT, "sub-2", "keep", Some("other-1")).map(|_| ())?;
            b.schedule("sub-1", 1_000, None, "child wake").map(|_| ())?;
            b.schedule(PARENT, 2_000, None, "parent wake").map(|_| ())
        }).unwrap();
        assert_eq!(s.close_peer("sub-1").unwrap(), 2);
        assert!(s.is_closed("sub-1").unwrap());
        assert!(!s.is_closed("sub-2").unwrap());
        assert!(s.close_peer("../escape").is_err());
        assert!(s.close_peer("bad peer").is_err());
        let reloaded = Store::open(&store, "s1").unwrap().read().unwrap();
        assert!(reloaded.messages.iter().all(|m| m.to != "sub-1"), "queued child mail dropped");
        assert_eq!(reloaded.messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["reply-1", "other-1"]);
        assert!(reloaded.wakeups.iter().all(|w| w.peer != "sub-1"), "child wakeups cancelled");
        let parent_wakes = reloaded.wakeups.iter().filter(|w| w.peer == PARENT && w.enabled).count();
        assert_eq!(parent_wakes, 1, "parent wake untouched");
        assert_eq!(reloaded.wakeups.iter().filter(|w| w.enabled).count(), 1);
        assert!(reloaded.wakeups.iter().filter(|w| w.peer == "sub-1").all(|w| !w.enabled), "no stale child wake");
        // Repeating close is harmless and keeps the terminal marker durable.
        assert_eq!(s.close_peer("sub-1").unwrap(), 0);
        assert!(Store::open(&store, "s1").unwrap().is_closed("sub-1").unwrap());
        std::fs::remove_dir_all(&store).unwrap();
    }

    #[test]
    fn mailbox_identity_rejects_cross_session_and_workspace_transplants() {
        let store = temp_store("identity");
        let a = Store::open_in(&store, "s1", "/workspace/a").unwrap();
        a.update(|b| b.schedule(PARENT, 1_000, None, "a").map(|_| ())).unwrap();
        let wrong_workspace = Store::open_in(&store, "s1", "/workspace/b").unwrap();
        assert!(wrong_workspace.read().unwrap_err().to_string().contains("identity"));
        let right = Store::open_in(&store, "s1", "/workspace/a").unwrap();
        assert!(right.read().is_ok());
        std::fs::copy(path_for(&store, "s1").unwrap(), {
            let path = path_for(&store, "s2").unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            path
        })
        .unwrap();
        let other_session = Store::open_in(&store, "s2", "/workspace/a").unwrap();
        assert!(other_session.read().unwrap_err().to_string().contains("identity"));
        std::fs::remove_dir_all(&store).unwrap();
    }

    #[test]
    fn mailbox_rejects_invalid_wakeup_periods_and_corrupt_stored_periods() {
        let store = temp_store("period");
        let s = Store::open(&store, "s1").unwrap();
        assert!(s.update(|b| b.schedule(PARENT, 1_000, Some(0), "zero").map(|_| ())).is_err());
        assert!(s.update(|b| b.schedule(PARENT, 1_000, Some(999), "fast").map(|_| ())).is_err());
        assert!(s.update(|b| b.schedule(PARENT, 1_000, Some(1_000), "ok").map(|_| ())).is_ok());
        for bad in ["0", "999", "\"1000\""] {
            let path = path_for(&store, "s1").unwrap();
            let mut value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            value["wakeups"][0]["every_ms"] = serde_json::from_str(bad).unwrap();
            let mut bytes = serde_json::to_vec(&value).unwrap();
            std::fs::write(&path, &bytes).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
            assert!(s.read().is_err(), "stored every_ms {bad} must be rejected");
            bytes.clear();
        }
        std::fs::remove_dir_all(&store).unwrap();
    }

    #[test]
    fn mailbox_rejects_malformed_stored_cancellation_flags() {
        let store = temp_store("cancelled");
        let s = Store::open(&store, "s1").unwrap();
        s.update(|b| b.schedule(PARENT, 1_000, None, "armed").map(|_| ())).unwrap();
        for bad in ["1", "\"false\"", "null"] {
            let path = path_for(&store, "s1").unwrap();
            let mut value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            value["wakeups"][0]["cancelled"] = serde_json::from_str(bad).unwrap();
            std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
            assert!(s.read().is_err(), "stored cancelled {bad} must be rejected");
        }
        std::fs::remove_dir_all(&store).unwrap();
    }

    #[test]
    fn mailbox_prunes_cancelled_wakeups_before_accepting_the_64th_replacement() {
        let store = temp_store("wakeup-boundary");
        let s = Store::open(&store, "s1").unwrap();
        s.update(|b| {
            for n in 0..MAX_WAKEUPS {
                let peer = format!("sub-{}", n / MAX_WAKEUPS_PER_PEER + 1);
                b.schedule(&peer, 1_000 + n as u64, None, "armed")?;
            }
            Ok(())
        })
        .unwrap();
        let first = s.read().unwrap().wakeups[0].id.clone();
        s.update(|b| {
            assert!(b.cancel("sub-1", &first));
            Ok(())
        })
        .unwrap();
        s.update(|b| b.schedule("sub-1", 2_000, None, "replacement").map(|_| ())).unwrap();
        assert!(s.update(|b| b.schedule("sub-99", 2_000, None, "overflow").map(|_| ())).is_err());
        let reloaded = s.read().unwrap();
        assert_eq!(reloaded.wakeups.len(), MAX_WAKEUPS);
        assert!(reloaded.wakeups.iter().all(|w| w.enabled && !w.cancelled));
        assert!(reloaded.wakeups.iter().all(|w| w.id != first));
        assert!(reloaded.wakeups.iter().any(|w| w.reason == "replacement"));
        std::fs::remove_dir_all(&store).unwrap();
    }

    #[test]
    fn mailbox_close_is_atomic_and_revalidates_cancelled_or_unarmed_wakeups() {
        let store = temp_store("revalidate");
        let s = Store::open(&store, "s1").unwrap();
        s.update(|b| {
            b.schedule("sub-1", 1_000, None, "due").map(|_| ())?;
            b.schedule("sub-2", 1_000, Some(1_000), "periodic").map(|_| ())
        })
        .unwrap();
        let dispatcher = WakeupDispatcher::new(Store::open(&store, "s1").unwrap(), 10);
        let polled = dispatcher.poll(1_000).unwrap();
        assert_eq!(polled.len(), 2);
        // Cancellation after poll but before the final check suppresses delivery.
        s.update(|b| {
            for (peer, wakeups) in &polled {
                for wakeup in wakeups {
                    let _ = b.cancel(peer, &wakeup.id);
                }
            }
            Ok(())
        })
        .unwrap();
        assert!(dispatcher.revalidate(polled, 1_000).unwrap().is_empty());
        s.update(|b| b.schedule("sub-1", 2_000, None, "closed").map(|_| ())).unwrap();
        s.close_peer("sub-1").unwrap();
        let before = s.read().unwrap();
        let err = s
            .update_open("sub-1", |b| b.send("sub-1", PARENT, "late", None).map(|_| ()))
            .unwrap_err();
        assert!(err.to_string().contains("read-only"));
        let after = s.read().unwrap();
        assert_eq!(after.messages.len(), before.messages.len());
        assert!(after.wakeups.iter().all(|w| w.peer != "sub-1"));
        let mut fired = Vec::new();
        s.dispatch(3_000, |batches| fired.extend(batches)).unwrap();
        assert!(fired.is_empty());
        let wrong = Store::open_in(&store, "s1", "/elsewhere").unwrap();
        let wrong = WakeupDispatcher::new(wrong, 10);
        assert!(wrong.revalidate(vec![("parent".into(), vec![])], 3_000).is_err());
        std::fs::remove_dir_all(&store).unwrap();
    }

    #[test]
    fn agy_gap07_concurrent_writers_serialize_without_loss() {
        let store = temp_store("concurrent");
        let a = Store::open(&store, "c").unwrap();
        let b = Store::open(&store, "c").unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = [a, b]
            .into_iter()
            .enumerate()
            .map(|(index, store)| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let peer = format!("sub-{}", index + 1);
                    for n in 0..40 {
                        barrier_wait(&barrier, n < 1);
                        // The parent reads as it goes, so its unread backlog stays under
                        // the per-peer limit while both writers race on the lock.
                        store.update(|b| {
                            b.send(&peer, PARENT, &format!("{peer}-{n}"), Some(&format!("{peer}-{n}")))?;
                            let _ = b.take_for(PARENT);
                            Ok(())
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let final_ = Store::open(&store, "c").unwrap().read().unwrap();
        assert_eq!(final_.messages.len(), 80, "every write survived the interleaving");
        assert!(final_.messages.iter().all(|m| m.delivered), "the parent's reads consumed them");
        assert_eq!(final_.next, 80);
        let mut ids: Vec<_> = final_.messages.iter().map(|m| m.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 80, "IDs are unique under contention");
        std::fs::remove_dir_all(&store).unwrap();
    }

    fn barrier_wait(barrier: &std::sync::Barrier, wait: bool) {
        if wait {
            barrier.wait();
        }
    }

    #[test]
    fn agy_gap07_json_roundtrip_and_version_guard() {
        let mut box_ = Mailbox::default();
        box_.send(PARENT, "sub-1", "hi", None).unwrap();
        box_.schedule("sub-1", 1, None, "r").unwrap();
        let json = box_.to_json();
        assert_eq!(Mailbox::from_json(&json, "", "").unwrap(), box_);
        assert!(Mailbox::from_json(&json!({"version": 99}), "", "").is_err(), "an unknown version is refused, never reset");
        assert_eq!(box_.peers(), ["parent", "sub-1"], "the parent is listed for a child reader");
    }

    #[test]
    fn agy_gap07_exact_period_catch_up_rearms_strictly_past_now() {
        let mut box_ = Mailbox::default();
        box_.schedule("sub-1", 1_000, Some(5_000), "poll").unwrap();
        assert_eq!(box_.due("sub-1", 6_000).len(), 1, "an overdue alarm fires once");
        assert_eq!(box_.wakeups[0].at_ms, 11_000, "an exact-period catch-up never re-arms at now");
        assert!(box_.due("sub-1", 6_000).is_empty(), "a repeated poll at the same time never double-fires");
        assert_eq!(box_.due("sub-1", 11_000).len(), 1);
        assert_eq!(box_.wakeups[0].at_ms, 16_000);
        assert!(box_.due("sub-1", 11_000).is_empty());
    }

    #[tokio::test]
    async fn agy_gap07_dispatcher_fires_autonomously_and_cancellation_stops_it() {
        let root = temp_store("dispatcher");
        let store = Store::open(&root, "s-dispatch").unwrap();
        store
            .update(|box_| {
                box_.schedule(PARENT, 1_000, Some(2_000), "alarm")?;
                Ok(())
            })
            .unwrap();
        let clock = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(999));
        let ticker_clock = clock.clone();
        let dispatcher = WakeupDispatcher::new(Store::open(&root, "s-dispatch").unwrap(), 5);
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let (fire_tx, mut fire_rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            dispatcher
                .run(
                    stop_rx,
                    move || ticker_clock.load(std::sync::atomic::Ordering::SeqCst),
                    move |fired| {
                        let _ = fire_tx.send(fired);
                    },
                )
                .await
        });
        // The ticker runs on its own without any mailbox read, and stays quiet early.
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert!(fire_rx.try_recv().is_err(), "an alarm before its time stays quiet");
        clock.store(1_000, std::sync::atomic::Ordering::SeqCst);
        let batch = tokio::time::timeout(std::time::Duration::from_secs(2), fire_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].0, PARENT);
        assert_eq!(batch[0].1[0].reason, "alarm");
        let armed = || Store::open(&root, "s-dispatch").unwrap().read().unwrap().wakeups[0].at_ms;
        assert_eq!(armed(), 3_000, "the periodic alarm re-armed on its grid after firing");
        // Cancellation wakes the loop immediately and stops all further firing.
        stop_tx.send(true).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        clock.store(3_000, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert!(fire_rx.try_recv().is_err(), "a stopped dispatcher fires nothing");
        assert_eq!(armed(), 3_000, "the due alarm stayed armed after cancellation");
        let _ = std::fs::remove_dir_all(&root);
    }
}
