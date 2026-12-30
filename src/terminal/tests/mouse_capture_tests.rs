use super::*;
use std::{ffi::OsStr, io::{self, Write}, sync::atomic::{AtomicBool, Ordering}};

const ENABLE: &[u8] = b"<enable>";
const DISABLE: &[u8] = b"<disable>";

// State tests inject plain writes through the production transition helper:
// crossterm's mouse commands bypass the writer for console APIs on Windows, so
// ANSI writer coverage is gated to Unix instead of touching a real console here.
struct ScriptedWriter {
    bytes: Vec<u8>,
    fail_write: Option<io::ErrorKind>,
    fail_flush: Option<io::ErrorKind>,
    flushes: usize,
}

impl ScriptedWriter {
    fn new() -> Self {
        Self { bytes: Vec::new(), fail_write: None, fail_flush: None, flushes: 0 }
    }
}

impl Write for ScriptedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(kind) = self.fail_write.take() {
            return Err(io::Error::new(kind, "injected write failure"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushes += 1;
        if let Some(kind) = self.fail_flush.take() {
            return Err(io::Error::new(kind, "injected flush failure"));
        }
        Ok(())
    }
}

fn step(
    active: &AtomicBool,
    enable: bool,
    queued: bool,
    out: &mut ScriptedWriter,
    trace: &mut Vec<&'static str>,
) -> io::Result<()> {
    mouse_capture_transition(active, enable, || {
        trace.push(match (enable, queued) {
            (true, false) => "enable",
            (false, false) => "disable",
            (true, true) => "queue-enable",
            (false, true) => "queue-disable",
        });
        out.write_all(if enable { ENABLE } else { DISABLE })?;
        if !queued { out.flush()?; }
        Ok(())
    })
}

#[test]
fn b31_mouse_capture_normal_enable_disable_disable_is_idempotent() {
    let active = AtomicBool::new(false);
    let mut out = ScriptedWriter::new();
    let mut trace = Vec::new();

    step(&active, true, false, &mut out, &mut trace).unwrap();
    assert!(active.load(Ordering::Relaxed));
    assert_eq!(out.bytes, ENABLE);
    assert_eq!(out.flushes, 1);

    step(&active, false, false, &mut out, &mut trace).unwrap();
    assert!(!active.load(Ordering::Relaxed));
    assert_eq!(out.bytes, [ENABLE, DISABLE].concat());
    assert_eq!(out.flushes, 2);

    step(&active, false, false, &mut out, &mut trace).unwrap();
    assert!(!active.load(Ordering::Relaxed));
    assert_eq!(out.bytes, [ENABLE, DISABLE].concat());
    assert_eq!(out.flushes, 2);
    assert_eq!(trace, ["enable", "disable"], "an inactive disable issues nothing");
}

#[test]
fn b31_mouse_capture_boundaries_cold_inactive_repeated_cleanup_and_combinations() {
    let active = AtomicBool::new(false);
    let mut out = ScriptedWriter::new();
    let mut trace = Vec::new();

    // Cold inactive cleanup: immediate and queued disables succeed as no-ops.
    step(&active, false, false, &mut out, &mut trace).unwrap();
    step(&active, false, true, &mut out, &mut trace).unwrap();
    assert!(out.bytes.is_empty() && trace.is_empty() && out.flushes == 0 && !active.load(Ordering::Relaxed));

    // Repeated enable keeps issuing the command; repeated cleanup disables once.
    step(&active, true, false, &mut out, &mut trace).unwrap();
    let first_enable = std::mem::take(&mut out.bytes);
    step(&active, true, true, &mut out, &mut trace).unwrap();
    assert_eq!(first_enable, ENABLE);
    assert_eq!(out.bytes, first_enable, "repeated enable preserves the command");
    assert_eq!(out.flushes, 1, "queued enable must not flush");
    out.bytes.clear();
    for queued in [false, true, false] {
        step(&active, false, queued, &mut out, &mut trace).unwrap();
    }
    assert_eq!(trace, ["enable", "queue-enable", "disable"]);
    assert_eq!(out.bytes, DISABLE, "only the first cleanup emits a command");
    assert!(!active.load(Ordering::Relaxed));

    // Immediate/queued combinations share the same transition state.
    for (enable_queued, disable_queued) in [(false, true), (true, false), (true, true)] {
        active.store(false, Ordering::Relaxed);
        trace.clear();
        let mut combo = ScriptedWriter::new();
        step(&active, true, enable_queued, &mut combo, &mut trace).unwrap();
        assert!(active.load(Ordering::Relaxed));
        assert_eq!(combo.bytes, ENABLE);
        assert_eq!(combo.flushes, usize::from(!enable_queued));
        combo.bytes.clear();
        step(&active, false, disable_queued, &mut combo, &mut trace).unwrap();
        assert!(!active.load(Ordering::Relaxed));
        assert_eq!(combo.bytes, DISABLE);
        assert_eq!(combo.flushes, usize::from(!enable_queued) + usize::from(!disable_queued));
        assert_eq!(trace.len(), 2);
    }
}

#[test]
fn b31_mouse_capture_failed_enable_keeps_inactive_and_error_kind() {
    let active = AtomicBool::new(false);
    let mut out = ScriptedWriter::new();
    let mut trace = Vec::new();

    out.fail_write = Some(io::ErrorKind::PermissionDenied);
    let error = step(&active, true, false, &mut out, &mut trace).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(!active.load(Ordering::Relaxed), "failed enable must not activate capture");
    assert!(out.bytes.is_empty());
    assert_eq!(out.flushes, 0);
    assert_eq!(trace, ["enable"]);

    // A failed enable must not authorize a later disable.
    step(&active, false, false, &mut out, &mut trace).unwrap();
    assert_eq!(trace, ["enable"]);
    assert!(out.bytes.is_empty());

    // Queued write failure leaves the same inactive state.
    out.fail_write = Some(io::ErrorKind::BrokenPipe);
    let error = step(&active, true, true, &mut out, &mut trace).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert!(!active.load(Ordering::Relaxed));
    assert!(out.bytes.is_empty());
    assert_eq!(trace, ["enable", "queue-enable"]);

    // Flush failure after a successful write still leaves capture inactive.
    out.fail_flush = Some(io::ErrorKind::WouldBlock);
    let error = step(&active, true, false, &mut out, &mut trace).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert!(!active.load(Ordering::Relaxed), "unflushed enable must not activate capture");
    assert_eq!(out.bytes, ENABLE, "the command was written before the flush failed");
    assert_eq!(out.flushes, 1);
    assert_eq!(trace, ["enable", "queue-enable", "enable"]);

    out.bytes.clear();
    step(&active, true, false, &mut out, &mut trace).unwrap();
    assert!(active.load(Ordering::Relaxed));
    assert_eq!(out.bytes, ENABLE);
    assert_eq!(out.flushes, 2);
}

#[test]
fn b31_mouse_capture_immediate_disable_failures_retain_ownership_and_retry() {
    let active = AtomicBool::new(false);
    let mut out = ScriptedWriter::new();
    let mut trace = Vec::new();
    step(&active, true, false, &mut out, &mut trace).unwrap();
    out.bytes.clear();

    // Write failure on immediate disable: original error kind, ownership retained.
    out.fail_write = Some(io::ErrorKind::PermissionDenied);
    let error = step(&active, false, false, &mut out, &mut trace).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(active.load(Ordering::Relaxed), "failed disable must retain ownership");
    assert!(out.bytes.is_empty());
    let flushes = out.flushes;
    step(&active, false, false, &mut out, &mut trace).unwrap();
    assert!(!active.load(Ordering::Relaxed));
    assert_eq!(out.bytes, DISABLE);
    assert_eq!(out.flushes, flushes + 1);
    assert_eq!(trace, ["enable", "disable", "disable"]);

    // Flush failure on immediate disable: write accepted, ownership retained, retry works.
    step(&active, true, false, &mut out, &mut trace).unwrap();
    out.bytes.clear();
    out.fail_flush = Some(io::ErrorKind::BrokenPipe);
    let error = step(&active, false, false, &mut out, &mut trace).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert!(active.load(Ordering::Relaxed), "unflushed disable must retain ownership");
    assert_eq!(out.bytes, DISABLE);
    step(&active, false, false, &mut out, &mut trace).unwrap();
    assert!(!active.load(Ordering::Relaxed));
    assert_eq!(out.bytes, [DISABLE, DISABLE].concat());
}

#[test]
fn b31_mouse_capture_queued_disable_failure_retains_ownership_and_retry() {
    let active = AtomicBool::new(false);
    let mut out = ScriptedWriter::new();
    let mut trace = Vec::new();
    step(&active, true, false, &mut out, &mut trace).unwrap();
    out.bytes.clear();

    // Queued write failure: original error kind, ownership retained.
    out.fail_write = Some(io::ErrorKind::BrokenPipe);
    let error = step(&active, false, true, &mut out, &mut trace).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert!(active.load(Ordering::Relaxed), "failed queued disable must retain ownership");
    assert!(out.bytes.is_empty());
    assert_eq!(out.flushes, 1, "queued disable must not flush");

    // Retrying the queued disable succeeds and releases ownership.
    step(&active, false, true, &mut out, &mut trace).unwrap();
    assert!(!active.load(Ordering::Relaxed));
    assert_eq!(out.bytes, DISABLE);
    assert_eq!(out.flushes, 1);
    assert_eq!(trace, ["enable", "queue-disable", "queue-disable"]);
}

#[test]
fn b31_mouse_capture_queued_disable_acceptance_is_separate_from_flush_failure() {
    let active = AtomicBool::new(false);
    let mut out = ScriptedWriter::new();
    let mut trace = Vec::new();
    step(&active, true, false, &mut out, &mut trace).unwrap();
    out.bytes.clear();
    let flushes = out.flushes;

    // Queued acceptance only proves the bytes were written; it never flushes.
    out.fail_flush = Some(io::ErrorKind::BrokenPipe);
    step(&active, false, true, &mut out, &mut trace).unwrap();
    assert!(!active.load(Ordering::Relaxed), "accepted queued disable releases ownership");
    assert_eq!(out.bytes, DISABLE);
    assert_eq!(out.flushes, flushes, "queued disable must not flush");

    // The deferred flush failure still surfaces afterwards with its original kind.
    let error = out.flush().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(out.flushes, flushes + 1);
    out.flush().unwrap();
}

#[test]
fn b31_mouse_capture_policy() {
    let unset = None;
    let zero = Some(OsStr::new("0"));
    let one = Some(OsStr::new("1"));
    // Inline menus capture the mouse only when explicitly enabled.
    assert!(!mouse_enabled_for(unset));
    assert!(!mouse_enabled_for(zero));
    assert!(mouse_enabled_for(one));
    // Alternate full-screen mode captures the mouse unless opted out.
    assert!(alt_mouse_enabled_for(unset));
    assert!(!alt_mouse_enabled_for(zero));
    assert!(alt_mouse_enabled_for(one));
    // Suspend/resume restores capture only for scrollable alternate screens.
    assert!(!tty::resume_mouse_capture_for(false, alt_mouse_enabled_for(one)));
    assert!(tty::resume_mouse_capture_for(true, alt_mouse_enabled_for(unset)));
    assert!(!tty::resume_mouse_capture_for(true, alt_mouse_enabled_for(zero)));
}
