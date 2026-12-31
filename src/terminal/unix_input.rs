use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use std::collections::VecDeque;
use std::io;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use crossterm::terminal;

const ESC: u8 = 0x1b;
const ESC_IDLE: Duration = Duration::from_millis(30);
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

fn key(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> Event {
    Event::Key(KeyEvent::new_with_kind(code, modifiers, kind))
}

fn press(code: KeyCode, modifiers: KeyModifiers) -> Event {
    key(code, modifiers, KeyEventKind::Press)
}

fn decode_modifiers(mask: u16) -> KeyModifiers {
    let mask = mask.saturating_sub(1);
    let mut modifiers = KeyModifiers::empty();
    if mask & 1 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if mask & 2 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if mask & 4 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    if mask & 8 != 0 {
        modifiers |= KeyModifiers::SUPER;
    }
    if mask & 16 != 0 {
        modifiers |= KeyModifiers::HYPER;
    }
    if mask & 32 != 0 {
        modifiers |= KeyModifiers::META;
    }
    modifiers
}

fn parse_modifier_param(param: Option<&&[u8]>) -> KeyModifiers {
    let Some(param) = param else { return KeyModifiers::NONE };
    let Some(first) = param.split(|b| *b == b':').next() else { return KeyModifiers::NONE };
    std::str::from_utf8(first)
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .map(decode_modifiers)
        .unwrap_or(KeyModifiers::NONE)
}

fn parse_kind_param(param: Option<&&[u8]>) -> KeyEventKind {
    let Some(param) = param else { return KeyEventKind::Press };
    let Some(last) = param.split(|b| *b == b':').nth(1) else { return KeyEventKind::Press };
    match std::str::from_utf8(last).ok().and_then(|s| s.parse::<u8>().ok()) {
        Some(2) => KeyEventKind::Repeat,
        Some(3) => KeyEventKind::Release,
        _ => KeyEventKind::Press,
    }
}

fn parse_number<T: std::str::FromStr>(bytes: &[u8]) -> Option<T> {
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn mouse_modifiers(cb: u8) -> KeyModifiers {
    let mut modifiers = KeyModifiers::NONE;
    if cb & 0b0100 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if cb & 0b1000 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if cb & 0b1_0000 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    modifiers
}

fn mouse_kind(cb: u8) -> Option<MouseEventKind> {
    let button = (cb & 0b11) | ((cb & 0b1100_0000) >> 4);
    let drag = cb & 0b10_0000 != 0;
    Some(match (button, drag) {
        (0, false) => MouseEventKind::Down(MouseButton::Left),
        (1, false) => MouseEventKind::Down(MouseButton::Middle),
        (2, false) => MouseEventKind::Down(MouseButton::Right),
        (0, true) => MouseEventKind::Drag(MouseButton::Left),
        (1, true) => MouseEventKind::Drag(MouseButton::Middle),
        (2, true) => MouseEventKind::Drag(MouseButton::Right),
        (3, false) => MouseEventKind::Up(MouseButton::Left),
        (3, true) | (4, true) | (5, true) => MouseEventKind::Moved,
        (4, false) => MouseEventKind::ScrollUp,
        (5, false) => MouseEventKind::ScrollDown,
        (6, false) => MouseEventKind::ScrollLeft,
        (7, false) => MouseEventKind::ScrollRight,
        _ => return None,
    })
}

fn sgr_mouse(payload: &[u8], released: bool) -> Option<Event> {
    let body = payload.strip_prefix(b"<")?;
    let mut parts = body.split(|b| *b == b';');
    let cb = parse_number::<u8>(parts.next()?)?;
    let x = parse_number::<u16>(parts.next()?)?.saturating_sub(1);
    let y = parse_number::<u16>(parts.next()?)?.saturating_sub(1);
    let mut kind = mouse_kind(cb)?;
    if released {
        kind = match kind {
            MouseEventKind::Down(b) | MouseEventKind::Drag(b) => MouseEventKind::Up(b),
            MouseEventKind::Up(b) => MouseEventKind::Up(b),
            other => other,
        };
    }
    Some(Event::Mouse(MouseEvent {
        kind,
        column: x,
        row: y,
        modifiers: mouse_modifiers(cb),
    }))
}

fn rxvt_mouse(payload: &[u8]) -> Option<Event> {
    let mut parts = payload.split(|b| *b == b';');
    let cb = parse_number::<u8>(parts.next()?)?.checked_sub(32)?;
    let x = parse_number::<u16>(parts.next()?)?.saturating_sub(1);
    let y = parse_number::<u16>(parts.next()?)?.saturating_sub(1);
    Some(Event::Mouse(MouseEvent {
        kind: mouse_kind(cb)?,
        column: x,
        row: y,
        modifiers: mouse_modifiers(cb),
    }))
}

fn normal_mouse(bytes: &[u8]) -> Option<Event> {
    let cb = bytes[3].checked_sub(32)?;
    let x = u16::from(bytes[4].checked_sub(32)?);
    let y = u16::from(bytes[5].checked_sub(32)?);
    Some(Event::Mouse(MouseEvent {
        kind: mouse_kind(cb)?,
        column: x,
        row: y,
        modifiers: mouse_modifiers(cb),
    }))
}

fn codepoint_key(codepoint: u32) -> Option<KeyCode> {
    Some(match codepoint {
        13 => KeyCode::Enter,
        27 => KeyCode::Esc,
        9 => KeyCode::Tab,
        127 => KeyCode::Backspace,
        57399..=57410 => KeyCode::Char(char::from_u32(0x30 + codepoint - 57399)?),
        57414 => KeyCode::Enter,
        57417 => KeyCode::Left,
        57418 => KeyCode::Right,
        57419 => KeyCode::Up,
        57420 => KeyCode::Down,
        57421 => KeyCode::PageUp,
        57422 => KeyCode::PageDown,
        57423 => KeyCode::Home,
        57424 => KeyCode::End,
        57425 => KeyCode::Insert,
        57426 => KeyCode::Delete,
        57376..=57398 => KeyCode::F((codepoint - 57376 + 13) as u8),
        _ => KeyCode::Char(char::from_u32(codepoint)?),
    })
}

fn control_key(byte: u8, extra: KeyModifiers) -> Option<Event> {
    Some(match byte {
        b'\r' | b'\n' => press(KeyCode::Enter, extra),
        b'\t' => press(KeyCode::Tab, extra),
        0x7f => press(KeyCode::Backspace, extra),
        0x00 => press(KeyCode::Char(' '), extra | KeyModifiers::CONTROL),
        0x01..=0x1a => press(
            KeyCode::Char((byte - 1 + b'a') as char),
            extra | KeyModifiers::CONTROL,
        ),
        0x1c..=0x1f => press(
            KeyCode::Char((byte - 0x1c + b'4') as char),
            extra | KeyModifiers::CONTROL,
        ),
        _ => return None,
    })
}

#[derive(Default)]
struct Decoder {
    buf: Vec<u8>,
    events: VecDeque<Event>,
    paste: bool,
}

impl Decoder {
    fn pop(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    fn take_lone_esc(&mut self) -> bool {
        if self.paste || self.buf != [ESC] {
            return false;
        }
        self.buf.clear();
        self.events.push_back(press(KeyCode::Esc, KeyModifiers::NONE));
        true
    }

    fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.buf.extend_from_slice(bytes);
        loop {
            if self.paste {
                if let Some(pos) = self.buf.windows(PASTE_END.len()).position(|w| w == PASTE_END) {
                    let payload: Vec<u8> = self.buf.drain(..pos).collect();
                    self.buf.drain(..PASTE_END.len());
                    self.paste = false;
                    self.events
                        .push_back(Event::Paste(String::from_utf8_lossy(&payload).into_owned()));
                    continue;
                }
                break;
            }
            let Some(&first) = self.buf.first() else { break };
            if first != ESC {
                let Some(len) = self.normal_len() else { break };
                let byte = self.buf[0];
                if byte < 0x80 {
                    self.buf.drain(..1);
                    if let Some(event) = normal_ascii(byte, KeyModifiers::NONE) {
                        self.events.push_back(event);
                    }
                } else {
                    let text = std::str::from_utf8(&self.buf[..len]).ok().and_then(|s| s.chars().next());
                    self.buf.drain(..len);
                    if let Some(c) = text {
                        let shift = if c.is_uppercase() { KeyModifiers::SHIFT } else { KeyModifiers::NONE };
                        self.events.push_back(press(KeyCode::Char(c), shift));
                    }
                }
                continue;
            }
            if self.buf.len() == 1 {
                break;
            }
            if self.buf.len() < PASTE_START.len() && PASTE_START.starts_with(&self.buf) {
                break;
            }
            if self.buf.starts_with(PASTE_START) {
                self.buf.drain(..PASTE_START.len());
                self.paste = true;
                continue;
            }
            match self.buf[1] {
                b'[' => {
                    if self.buf.len() == 2 {
                        break;
                    }
                    if self.buf[2] == b'M' {
                        if self.buf.len() < 6 {
                            break;
                        }
                        let seq: Vec<u8> = self.buf.drain(..6).collect();
                        if let Some(event) = normal_mouse(&seq) {
                            self.events.push_back(event);
                        }
                        continue;
                    }
                    let mut end = None;
                    let mut aborted = false;
                    let mut i = 2;
                    while i < self.buf.len() {
                        let b = self.buf[i];
                        if b < 0x20 || b == 0x7f {
                            // Drop the incomplete CSI but keep the interrupting
                            // byte: a replacement ESC starts a fresh sequence and
                            // flushes as a lone Esc only after the idle timeout.
                            self.buf.drain(..i);
                            aborted = true;
                            break;
                        }
                        if (0x40..=0x7e).contains(&b) {
                            end = Some(i);
                            break;
                        }
                        if !(0x20..=0x3f).contains(&b) {
                            self.buf.drain(..i);
                            aborted = true;
                            break;
                        }
                        i += 1;
                    }
                    if aborted {
                        continue;
                    }
                    let Some(end) = end else { break };
                    let seq: Vec<u8> = self.buf.drain(..=end).collect();
                    self.csi(&seq);
                    continue;
                }
                b'O' => {
                    if self.buf.len() == 2 {
                        break;
                    }
                    let b = self.buf[2];
                    if !(0x20..0x7f).contains(&b) {
                        self.buf.drain(..2);
                        continue;
                    }
                    self.buf.drain(..3);
                    let code = match b {
                        b'A' => Some(KeyCode::Up),
                        b'B' => Some(KeyCode::Down),
                        b'C' => Some(KeyCode::Right),
                        b'D' => Some(KeyCode::Left),
                        b'H' => Some(KeyCode::Home),
                        b'F' => Some(KeyCode::End),
                        b'P' => Some(KeyCode::F(1)),
                        b'Q' => Some(KeyCode::F(2)),
                        b'R' => Some(KeyCode::F(3)),
                        b'S' => Some(KeyCode::F(4)),
                        _ => None,
                    };
                    if let Some(code) = code {
                        self.events.push_back(press(code, KeyModifiers::NONE));
                    }
                    continue;
                }
                ESC => {
                    self.buf.drain(..1);
                    self.events.push_back(press(KeyCode::Esc, KeyModifiers::NONE));
                    continue;
                }
                b'/' => {
                    // `lyon` has no Alt+/ binding; treating ESC / as Alt+/ swallows
                    // a quick Esc that cancels a picker right before typing a slash command.
                    self.buf.drain(..1);
                    self.events.push_back(press(KeyCode::Esc, KeyModifiers::NONE));
                    continue;
                }
                _ => {
                    let Some(len) = self.normal_len_at(1) else { break };
                    let b = self.buf[1];
                    if b < 0x80 {
                        self.buf.drain(..2);
                        if let Some(mut event) = normal_ascii(b, KeyModifiers::ALT) {
                            if let Event::Key(ref mut k) = event {
                                k.modifiers |= KeyModifiers::ALT;
                            }
                            self.events.push_back(event);
                        }
                    } else {
                        let c = std::str::from_utf8(&self.buf[1..1 + len]).ok().and_then(|s| s.chars().next());
                        self.buf.drain(..1 + len);
                        if let Some(c) = c {
                            let mut modifiers = KeyModifiers::ALT;
                            if c.is_uppercase() {
                                modifiers |= KeyModifiers::SHIFT;
                            }
                            self.events.push_back(press(KeyCode::Char(c), modifiers));
                        }
                    }
                    continue;
                }
            }
        }
    }

    fn normal_len(&self) -> Option<usize> {
        self.normal_len_at(0)
    }

    fn normal_len_at(&self, at: usize) -> Option<usize> {
        let b = *self.buf.get(at)?;
        if b < 0x80 {
            return Some(1);
        }
        let width = if b & 0b1110_0000 == 0b1100_0000 {
            2
        } else if b & 0b1111_0000 == 0b1110_0000 {
            3
        } else if b & 0b1111_1000 == 0b1111_0000 {
            4
        } else {
            return Some(1);
        };
        (self.buf.len() >= at + width).then_some(width)
    }

    fn csi(&mut self, seq: &[u8]) {
        let final_byte = *seq.last().unwrap();
        let payload = &seq[2..seq.len() - 1];
        if final_byte == b'M' || final_byte == b'm' {
            if payload.first() == Some(&b'<') {
                if let Some(event) = sgr_mouse(payload, final_byte == b'm') {
                    self.events.push_back(event);
                }
                return;
            }
            if !payload.is_empty() {
                if let Some(event) = rxvt_mouse(payload) {
                    self.events.push_back(event);
                }
                return;
            }
        }
        let parts: Vec<&[u8]> = payload.split(|b| *b == b';').collect();
        match final_byte {
            b'A' | b'B' | b'C' | b'D' | b'F' | b'H' | b'P' | b'Q' | b'S' => {
                let code = match final_byte {
                    b'A' => KeyCode::Up,
                    b'B' => KeyCode::Down,
                    b'C' => KeyCode::Right,
                    b'D' => KeyCode::Left,
                    b'F' => KeyCode::End,
                    b'H' => KeyCode::Home,
                    b'P' => KeyCode::F(1),
                    b'Q' => KeyCode::F(2),
                    _ => KeyCode::F(4),
                };
                let modifiers = if payload.is_empty() {
                    KeyModifiers::NONE
                } else {
                    parse_modifier_param(parts.get(1))
                };
                self.events.push_back(press(code, modifiers));
            }
            b'Z' => self.events.push_back(press(KeyCode::BackTab, KeyModifiers::SHIFT)),
            b'~' => {
                if parts.first().is_some_and(|p| parse_number::<u8>(p) == Some(27)) {
                    if let Some(keycode) = parts
                        .get(2)
                        .and_then(|p| parse_number::<u32>(p))
                        .and_then(codepoint_key)
                    {
                        self.events
                            .push_back(press(keycode, parse_modifier_param(parts.get(1))));
                    }
                    return;
                }
                let Some(code) = parts.first().and_then(|p| parse_number::<u8>(p)) else { return };
                let keycode = match code {
                    1 | 7 => KeyCode::Home,
                    2 => KeyCode::Insert,
                    3 => KeyCode::Delete,
                    4 | 8 => KeyCode::End,
                    5 => KeyCode::PageUp,
                    6 => KeyCode::PageDown,
                    v @ 11..=15 => KeyCode::F(v - 10),
                    v @ 17..=21 => KeyCode::F(v - 11),
                    v @ 23..=26 => KeyCode::F(v - 12),
                    v @ 28..=29 => KeyCode::F(v - 15),
                    v @ 31..=34 => KeyCode::F(v - 17),
                    _ => return,
                };
                let modifiers = parse_modifier_param(parts.get(1));
                let kind = parse_kind_param(parts.get(2));
                self.events.push_back(key(keycode, modifiers, kind));
            }
            b'u' => {
                let Some(codepoint) = parts.first().and_then(|p| parse_number::<u32>(p)) else { return };
                let Some(keycode) = codepoint_key(codepoint) else { return };
                let modifiers = parse_modifier_param(parts.get(1));
                let kind = parse_kind_param(parts.get(1));
                self.events.push_back(key(keycode, modifiers, kind));
            }
            b'I' => self.events.push_back(Event::FocusGained),
            b'O' => self.events.push_back(Event::FocusLost),
            _ => {}
        }
    }
}

fn normal_ascii(byte: u8, extra: KeyModifiers) -> Option<Event> {
    if let Some(event) = control_key(byte, extra) {
        return Some(event);
    }
    if byte < 0x20 {
        return None;
    }
    let c = byte as char;
    let mut modifiers = extra;
    if c.is_uppercase() {
        modifiers |= KeyModifiers::SHIFT;
    }
    Some(press(KeyCode::Char(c), modifiers))
}

#[derive(Default)]
pub(crate) struct Input {
    decoder: Decoder,
    size: Option<(u16, u16)>,
    last_input: Option<Instant>,
}


impl Input {
    pub(crate) fn guard(&mut self, _guarded: bool) {}

    fn resize(&mut self) -> Option<Event> {
        let Ok((cols, rows)) = terminal::size() else { return None };
        match self.size {
            None => {
                self.size = Some((cols, rows));
                None
            }
            Some(old) if old != (cols, rows) => {
                self.size = Some((cols, rows));
                Some(Event::Resize(cols, rows))
            }
            _ => None,
        }
    }

    fn idle_esc(&mut self) -> Option<Event> {
        let idle = self.last_input.map(|at| at.elapsed()).unwrap_or_default();
        if idle >= ESC_IDLE && self.decoder.take_lone_esc() {
            self.last_input = None;
            return self.decoder.pop();
        }
        None
    }

    pub(crate) fn next(&mut self, wait_ms: u64) -> io::Result<Option<Event>> {
        let start = Instant::now();
        let wait = Duration::from_millis(wait_ms);
        let mut stdin = io::stdin();
        loop {
            if let Some(event) = self.decoder.pop() {
                return Ok(Some(event));
            }
            if let Some(event) = self.idle_esc() {
                return Ok(Some(event));
            }
            if let Some(event) = self.resize() {
                return Ok(Some(event));
            }
            let remaining = if wait_ms == 0 {
                Duration::ZERO
            } else {
                wait.saturating_sub(start.elapsed())
            };
            if wait_ms > 0 && remaining.is_zero() {
                return Ok(None);
            }
            let slice = remaining.min(Duration::from_millis(24));
            let mut fd = libc::pollfd {
                fd: stdin.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let timeout = i32::try_from(slice.as_millis()).unwrap_or(0);
            let rc = unsafe { libc::poll(&mut fd, 1, timeout) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if rc == 0 {
                if wait_ms == 0 {
                    return Ok(None);
                }
                continue;
            }
            if fd.revents & (libc::POLLIN | libc::POLLHUP) != 0 {
                use std::io::Read;
                let mut bytes = [0u8; 4096];
                match stdin.read(&mut bytes) {
                    Ok(0) => {
                        if wait_ms == 0 {
                            return Ok(None);
                        }
                        let remain = wait.saturating_sub(start.elapsed());
                        if remain.is_zero() {
                            return Ok(None);
                        }
                        std::thread::sleep(remain.min(Duration::from_millis(20)));
                        if wait_ms > 0 && start.elapsed() >= wait {
                            return Ok(None);
                        }
                    }
                    Ok(n) => {
                        self.last_input = Some(Instant::now());
                        self.decoder.feed(&bytes[..n]);
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock || err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) => return Err(err),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(decoder: &mut Decoder, bytes: &[u8]) -> Vec<Event> {
        decoder.feed(bytes);
        let mut events = Vec::new();
        while let Some(event) = decoder.pop() {
            events.push(event);
        }
        events
    }

    #[test]
    fn option_v_and_l_shortcuts_cover_glyphs_alt_csi_and_opt_out() {
        use crate::terminal::misc::{
            darwin_glyph_opt_out, darwin_glyph_shortcuts, voice_live_shortcut_with,
            voice_record_shortcut_with,
        };
        let ev = |code, modifiers| KeyEvent::new(code, modifiers);

        assert!(voice_record_shortcut_with(&ev(KeyCode::Char('√'), KeyModifiers::NONE), true));
        assert!(!voice_record_shortcut_with(&ev(KeyCode::Char('√'), KeyModifiers::NONE), false));
        assert!(!voice_record_shortcut_with(&ev(KeyCode::Char('√'), KeyModifiers::CONTROL), true));
        assert!(voice_live_shortcut_with(&ev(KeyCode::Char('¬'), KeyModifiers::NONE), true));
        assert!(!voice_live_shortcut_with(&ev(KeyCode::Char('¬'), KeyModifiers::NONE), false));
        assert!(!voice_live_shortcut_with(&ev(KeyCode::Char('¬'), KeyModifiers::CONTROL), true));
        for glyphs in [false, true] {
            assert!(voice_record_shortcut_with(&ev(KeyCode::F(8), KeyModifiers::NONE), glyphs));
            assert!(voice_record_shortcut_with(&ev(KeyCode::Char('v'), KeyModifiers::ALT), glyphs));
            assert!(voice_record_shortcut_with(&ev(KeyCode::Char('V'), KeyModifiers::ALT), glyphs));
            assert!(voice_live_shortcut_with(&ev(KeyCode::Char('l'), KeyModifiers::ALT), glyphs));
            assert!(voice_live_shortcut_with(&ev(KeyCode::Char('L'), KeyModifiers::ALT), glyphs));
            assert!(!voice_live_shortcut_with(&ev(KeyCode::Char('l'), KeyModifiers::NONE), glyphs));
        }
        assert!(darwin_glyph_opt_out(Some("off")) && darwin_glyph_opt_out(Some("FALSE")));
        assert!(darwin_glyph_opt_out(Some("0")) && darwin_glyph_opt_out(Some("No")));
        assert!(!darwin_glyph_opt_out(Some("1")) && !darwin_glyph_opt_out(None));
        assert_eq!(darwin_glyph_shortcuts(), cfg!(target_os = "macos"));

        for (bytes, code, kind) in [
            (b"\x1b[27;3;118~".as_slice(), KeyCode::Char('v'), KeyEventKind::Press),
            (b"\x1b[27;3;86~".as_slice(), KeyCode::Char('V'), KeyEventKind::Press),
            (b"\x1b[27;3;108~".as_slice(), KeyCode::Char('l'), KeyEventKind::Press),
            (b"\x1b[27;3;76~".as_slice(), KeyCode::Char('L'), KeyEventKind::Press),
            (b"\x1b[118;3u".as_slice(), KeyCode::Char('v'), KeyEventKind::Press),
            (b"\x1b[118;3:2u".as_slice(), KeyCode::Char('v'), KeyEventKind::Repeat),
            (b"\x1b[118;3:3u".as_slice(), KeyCode::Char('v'), KeyEventKind::Release),
            (b"\x1b[108;3u".as_slice(), KeyCode::Char('l'), KeyEventKind::Press),
        ] {
            let mut decoder = Decoder::default();
            let events = feed(&mut decoder, bytes);
            let Event::Key(key) = &events[events.len() - 1] else { panic!("{bytes:?}") };
            assert_eq!(
                (key.code, key.modifiers, key.kind),
                (code, KeyModifiers::ALT, kind),
                "{bytes:?}"
            );
        }
        let mut decoder = Decoder::default();
        let events = feed(&mut decoder, "\x1b[200~√¬\x1b[201~".as_bytes());
        assert!(matches!(events.as_slice(), [Event::Paste(text)] if text == "√¬"), "{events:?}");
    }

    fn code(event: Event) -> (KeyCode, KeyModifiers) {
        match event {
            Event::Key(k) => (k.code, k.modifiers),
            other => panic!("expected key event, got {other:?}"),
        }
    }

    #[test]
    fn fragmented_page_keys_buffer_without_literal_output() {
        let mut decoder = Decoder::default();
        for byte in b"\x1b[5~" {
            let events = feed(&mut decoder, &[*byte]);
            if *byte == b'~' {
                assert_eq!(events.len(), 1);
                assert_eq!(code(events[0].clone()), (KeyCode::PageUp, KeyModifiers::NONE));
            } else {
                assert!(events.is_empty(), "no literal chars before sequence completes");
            }
        }
        let events = feed(&mut decoder, b"\x1b[");
        assert!(events.is_empty());
        let events = feed(&mut decoder, b"6~");
        assert_eq!(events.len(), 1);
        assert_eq!(code(events[0].clone()), (KeyCode::PageDown, KeyModifiers::NONE));
    }

    #[test]
    fn incomplete_csi_aborts_on_control_and_preserves_key() {
        let mut decoder = Decoder::default();
        assert!(feed(&mut decoder, b"\x1b[").is_empty());
        assert!(feed(&mut decoder, b"5").is_empty());
        let events = feed(&mut decoder, b"\x03");
        assert_eq!(events.len(), 1);
        assert_eq!(code(events[0].clone()), (KeyCode::Char('c'), KeyModifiers::CONTROL));

        assert!(feed(&mut decoder, b"\x1b[1;").is_empty());
        let events = feed(&mut decoder, b"\r");
        assert_eq!(events.len(), 1);
        assert_eq!(code(events[0].clone()), (KeyCode::Enter, KeyModifiers::NONE));

        assert!(feed(&mut decoder, b"\x1b[5").is_empty());
        let events = feed(&mut decoder, b"\n");
        assert_eq!(events.len(), 1);
        assert_eq!(code(events[0].clone()), (KeyCode::Enter, KeyModifiers::NONE));

        for (byte, expected) in [(0x18, 'x'), (0x1a, 'z')] {
            assert!(feed(&mut decoder, b"\x1b[2").is_empty());
            let events = feed(&mut decoder, &[byte]);
            assert_eq!(events.len(), 1);
            assert_eq!(code(events[0].clone()), (KeyCode::Char(expected), KeyModifiers::CONTROL));
        }
    }

    #[test]
    fn incomplete_csi_replacement_esc_continues_as_new_sequence() {
        let mut decoder = Decoder::default();
        assert!(feed(&mut decoder, b"\x1b[5").is_empty());
        assert!(feed(&mut decoder, b"\x1b").is_empty());
        let events = feed(&mut decoder, b"[6~");
        assert_eq!(events.len(), 1);
        assert_eq!(code(events[0].clone()), (KeyCode::PageDown, KeyModifiers::NONE));
    }

    #[test]
    fn incomplete_csi_replacement_esc_flushes_on_idle_timeout() {
        let mut decoder = Decoder::default();
        assert!(feed(&mut decoder, b"\x1b[5").is_empty());
        assert!(feed(&mut decoder, b"\x1b").is_empty());
        assert!(decoder.take_lone_esc());
        assert_eq!(code(decoder.pop().unwrap()), (KeyCode::Esc, KeyModifiers::NONE));
    }

    #[test]
    fn esc_followed_immediately_by_slash_emits_esc_then_slash() {
        let mut decoder = Decoder::default();
        let events = feed(&mut decoder, b"\x1b/new");
        let codes: Vec<_> = events.into_iter().map(code).collect();
        assert_eq!(
            codes,
            vec![
                (KeyCode::Esc, KeyModifiers::NONE),
                (KeyCode::Char('/'), KeyModifiers::NONE),
                (KeyCode::Char('n'), KeyModifiers::NONE),
                (KeyCode::Char('e'), KeyModifiers::NONE),
                (KeyCode::Char('w'), KeyModifiers::NONE),
            ]
        );
    }

    #[test]
    fn normal_sequences_and_paste_remain_compatible() {
        let mut decoder = Decoder::default();
        let events = feed(&mut decoder, b"\x1b[A\x1b[1;5C\x1b[5~\x1b[6~");
        let codes: Vec<_> = events.into_iter().map(code).collect();
        assert_eq!(
            codes,
            vec![
                (KeyCode::Up, KeyModifiers::NONE),
                (KeyCode::Right, KeyModifiers::CONTROL),
                (KeyCode::PageUp, KeyModifiers::NONE),
                (KeyCode::PageDown, KeyModifiers::NONE),
            ]
        );
        let events = feed(&mut decoder, b"\x1b[200~a\rb\x1b[201~");
        assert!(matches!(events.as_slice(), [Event::Paste(text)] if text == "a\rb"));
        let events = feed(&mut decoder, b"\x1b[<64;1;1M\x1b[<65;1;1M\x1b[<0;3;4M\x1b[<0;3;4m");
        let kinds: Vec<_> = events.into_iter().map(|e| match e {
            Event::Mouse(m) => (m.kind, m.column, m.row),
            other => panic!("expected mouse, got {other:?}"),
        }).collect();
        assert_eq!(
            kinds,
            vec![
                (MouseEventKind::ScrollUp, 0, 0),
                (MouseEventKind::ScrollDown, 0, 0),
                (MouseEventKind::Down(MouseButton::Left), 2, 3),
                (MouseEventKind::Up(MouseButton::Left), 2, 3),
            ]
        );
    }

    #[test]
    fn lone_escape_flushes_after_idle_timeout() {
        let mut decoder = Decoder::default();
        assert!(feed(&mut decoder, b"\x1b").is_empty());
        assert!(decoder.take_lone_esc());
        assert_eq!(code(decoder.pop().unwrap()), (KeyCode::Esc, KeyModifiers::NONE));
    }

    #[test]
    fn kitty_csiu_esc_with_numlock_modifier_129_decodes_to_esc() {
        let mut decoder = Decoder::default();
        decoder.feed(b"\x1b[27;129u");
        assert_eq!(code(decoder.pop().unwrap()), (KeyCode::Esc, KeyModifiers::NONE));
    }
}
