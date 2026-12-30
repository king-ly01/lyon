use super::*;
use std::sync::{Arc, Mutex};

/// Kitty CSI-u plus xterm modifyOtherKeys level 2: without them a terminal folds
/// Ctrl+Enter, Shift+Enter and the other modified keys into plain bytes.
pub(crate) const ENABLE: &str = "\x1b[>1u\x1b[>4;2m";
/// The pops: Kitty restores the stack entry it pushed, modifyOtherKeys goes back to off.
pub(crate) const DISABLE: &str = "\x1b[<u\x1b[>4;0m";

/// Owns the keyboard protocol `enter` asks for. `Drop` runs on a normal return and
/// while unwinding, so a terminal never keeps reporting CSI-u for a Lyon that exited,
/// panicked or was aborted; `release` writes the same pops before a child owns the tty.
pub(crate) struct KeyboardProtocol {
    vt: bool,
    armed: std::cell::Cell<bool>,
    /// The pops go to stdout in production; a test redirects them to a buffer.
    sink: Option<Arc<Mutex<Vec<u8>>>>,
}

impl KeyboardProtocol {
    pub(crate) fn new(vt: bool) -> Self {
        Self { vt, armed: std::cell::Cell::new(false), sink: None }
    }

    /// Windows Terminal / ConPTY injects Kitty CSI-u sequences (`\x1b[27;129u`) as raw
    /// character events into Win32 ReadConsoleInputW, where native KEY_EVENT_RECORD already
    /// carries Shift/Ctrl/Alt modifiers. Only enable VT keyboard protocols on non-Windows.
    pub(crate) fn for_host(vt: bool) -> Self {
        Self::new(!cfg!(windows) && vt)
    }

    /// A console without VT processing prints a raw sequence as text, so nothing is
    /// written there and nothing is popped on the way out.
    pub(crate) fn enable(&self, out: &mut impl Write) -> io::Result<()> {
        if !self.vt || self.armed.get() {
            return Ok(());
        }
        out.write_all(ENABLE.as_bytes())?;
        self.armed.set(true);
        Ok(())
    }

    /// Pops only what was pushed: a protocol that was never enabled (no VT, or a release
    /// that already ran) writes nothing, so `Drop` stays quiet after `release`.
    pub(crate) fn release(&self, out: &mut impl Write) {
        if !self.armed.replace(false) {
            return;
        }
        let _ = out.write_all(DISABLE.as_bytes());
    }

    #[cfg(test)]
    fn recording(vt: bool, sink: Arc<Mutex<Vec<u8>>>) -> Self {
        Self { vt, armed: std::cell::Cell::new(false), sink: Some(sink) }
    }
}

impl Drop for KeyboardProtocol {
    fn drop(&mut self) {
        if !self.armed.replace(false) {
            return;
        }
        match &self.sink {
            Some(sink) => {
                if let Ok(mut sink) = sink.lock() {
                    sink.extend_from_slice(DISABLE.as_bytes());
                }
            }
            None => {
                let _ = io::stdout().write_all(DISABLE.as_bytes());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kbd_p1_enable_then_release_writes_both_protocols_once() {
        let mut out = Vec::new();
        let protocol = KeyboardProtocol::new(true);
        protocol.enable(&mut out).unwrap();
        protocol.enable(&mut out).unwrap();
        protocol.release(&mut out);
        protocol.release(&mut out);
        assert_eq!(String::from_utf8(out).unwrap(), format!("{ENABLE}{DISABLE}"));
    }

    #[test]
    fn kbd_p1_console_without_vt_writes_no_escape_bytes() {
        let mut out = Vec::new();
        let protocol = KeyboardProtocol::new(false);
        protocol.enable(&mut out).unwrap();
        protocol.release(&mut out);
        drop(protocol);
        assert!(out.is_empty(), "{:?}", String::from_utf8_lossy(&out));
    }

    #[test]
    fn kbd_p1_drop_pops_on_a_normal_return() {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let protocol = KeyboardProtocol::recording(true, sink.clone());
        protocol.enable(&mut Vec::new()).unwrap();
        drop(protocol);
        assert_eq!(String::from_utf8(sink.lock().unwrap().clone()).unwrap(), DISABLE);
    }

    #[test]
    fn kbd_p1_drop_pops_while_unwinding_from_a_panic() {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let protocol = KeyboardProtocol::recording(true, sink.clone());
        protocol.enable(&mut Vec::new()).unwrap();
        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _owned = protocol;
            panic!("unwind probe");
        }));
        assert!(crashed.is_err(), "the probe must unwind");
        assert_eq!(String::from_utf8(sink.lock().unwrap().clone()).unwrap(), DISABLE);
    }

    #[test]
    fn kbd_p1_for_host_disables_kitty_protocol_on_windows() {
        let mut out = Vec::new();
        let protocol = KeyboardProtocol::for_host(true);
        protocol.enable(&mut out).unwrap();
        protocol.release(&mut out);
        if cfg!(windows) {
            assert!(out.is_empty(), "Windows ConPTY must not emit Kitty CSI-u: {:?}", String::from_utf8_lossy(&out));
        } else {
            assert_eq!(String::from_utf8(out).unwrap(), format!("{ENABLE}{DISABLE}"));
        }
    }
}
