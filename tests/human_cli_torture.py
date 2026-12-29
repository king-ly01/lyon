"""Exercise the shipped inline CLI through a controlling PTY, including scrollback."""
import codecs
import fcntl
import http.server
import json
import os
from pathlib import Path
import pty
import re
import select
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import unicodedata

TASK = '[2/2] ✓'
PROMPT = '› '
ESC = '\x1b'
UP, DOWN, RIGHT, LEFT = (ESC + '[' + c for c in 'ABCD')
HOME, END, DELETE = '\x1b[H', '\x1b[F', '\x1b[3~'
COMMAND = "printf '%s' 'copy-' && \\\nprintf '%s' 'clean'"
ROWS = [f'R{i:03} 中文🚀' for i in range(100)]


class Model(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        messages = json.loads(self.rfile.read(int(self.headers['Content-Length'])))['messages']
        prompt = next(m['content'] for m in reversed(messages) if m['role'] == 'user')
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()

        def send(reason=None, **delta):
            data = dict(choices=[dict(index=0, delta=delta, finish_reason=reason)])
            self.wfile.write(f'data: {json.dumps(data)}\n\n'.encode())
            self.wfile.flush()

        def tool(i, name, **args):
            return dict(index=i, id=f'call{i}', type='function',
                        function=dict(name=name, arguments=json.dumps(args)))

        try:
            if messages[-1]['role'] == 'user' and prompt == 'checklist':
                tasks = [dict(text=t, status='completed') for t in ('first', 'second')]
                send('tool_calls', tool_calls=[tool(0, 'update_tasks', tasks=tasks)])
            elif messages[-1]['role'] == 'user' and prompt == 'markdown':
                send(reasoning_content='inspect inputs')
                send('tool_calls', tool_calls=[tool(i, 'read_file', path=f'note{i}') for i in range(2)])
            else:
                if prompt == 'markdown':
                    send(content='| col | value |\n|---|---|\n| cell | `x|y` |\n\n```sh\n' + COMMAND + '\n```\n\n')
                    for row in ROWS:
                        send(content=row + '\n')
                        time.sleep(.018)
                if prompt == 'cancel':
                    for i in range(150):
                        send(content=f'Waiting{i}\n')
                        time.sleep(.04)
                send('stop', content='DONE_' + prompt)
            self.wfile.write(b'data: [DONE]\n\n')
        except (BrokenPipeError, ConnectionResetError):
            pass


def cells(c):
    if unicodedata.combining(c) or c in '\u200d\ufe0f':
        return 0
    return 2 if unicodedata.east_asian_width(c) in 'WF' else 1


class Grid:
    """Cell rows, explicit soft continuations, delayed wrap and a scrollback origin."""
    def __init__(self, reflow):
        self.reflow = reflow
        self.w, self.h = 240, 42
        self.lines = [[] for _ in range(self.h)]
        self.soft = set()
        self.x = self.y = 0
        self.awm = True
        self.region = None
        self.pending = ''
        self.decoder = codecs.getincrementaldecoder('utf-8')()

    @property
    def top(self):
        return len(self.lines) - self.h

    def text(self, screen=False):
        return ''.join(('' if i in self.soft else '\n') + ''.join(row)
                       for i, row in enumerate(self.lines) if not screen or i >= self.top)

    def resize(self, w, h):
        old_y = self.y
        saved = getattr(self, 'saved', None)
        new, soft = [], set()
        # Resizing a hard line may still split it, even if DECAWM was off when written.
        for i, line in enumerate(self.lines):
            if not self.reflow or i not in self.soft:
                new.append([])
            if self.reflow:
                if i == old_y:
                    dy, self.x = divmod(len(new[-1]) + self.x, w)
                    self.y = len(new) - 1 + dy
                # A reflow moves the saved cursor with its row, as it does the cursor.
                if saved and i == saved[1]:
                    dy, col = divmod(len(new[-1]) + saved[0], w)
                    self.saved = (col, len(new) - 1 + dy, saved[2])
                new[-1].extend(line)
                while len(new[-1]) > w:
                    cut = w - (new[-1][w] == '')
                    tail = new[-1][cut:]
                    del new[-1][cut:]
                    soft.add(len(new))
                    new.append(tail)
            else:
                new[-1] = line[:w]
        while len(new) > max(h, self.y + 1) and not new[-1]:
            new.pop()
        self.lines = new + [[] for _ in range(h - len(new))]
        self.soft = soft
        self.w, self.h = w, h
        self.y = max(self.top, self.y)
        self.x = min(w - 1, self.x)

    def lf(self, soft=False):
        # Margins are screen rows. Scrolling a region that starts at row 0 hands that
        # row to the scrollback, so the buffer grows instead of losing its oldest line.
        if self.region and self.y == self.top + self.region - 1:
            self.lines.insert(self.y + 1, [])
            self.y += 1
            return
        self.y += 1
        if self.y == len(self.lines):
            self.lines.append([])
        (self.soft.add if soft else self.soft.discard)(self.y)

    def csi(self, args, cmd):
        if cmd in 'hl':
            if args == '?7':
                if self.inline:
                    assert self.awm == (cmd == 'l') and (cmd == 'h' or self.x == 0)
                self.awm = cmd == 'h'
            return
        if cmd == 'm':
            return
        n = int(args.split(';')[0] or '1')
        if cmd == 'r':
            self.region = int(args.split(';')[1]) if args else None
            self.x = 0
            self.y = self.top
        elif cmd == 'A':
            assert self.y - n >= self.top, (self.y, n, self.top)
            self.y -= n
        elif cmd == 'B':
            self.y = min(len(self.lines) - 1, self.y + n)
        elif cmd == 'G':
            assert 1 <= n <= self.w, (n, self.w)
            self.x = n - 1
        elif cmd == 'H':
            self.y = self.top + n - 1
            self.x = int((args.split(';') + ['1'])[1]) - 1
        elif cmd == 'K':
            del self.lines[self.y][0 if n == 2 else self.x:]
        elif cmd == 'J':
            if n == 3:
                self.y -= self.top
                self.lines = self.lines[self.top:]
                self.soft.clear()
            else:
                start = self.top if n == 2 else self.y
                del self.lines[start][0 if n == 2 else self.x:]
                for i in range(start + 1, len(self.lines)):
                    self.lines[i].clear()
                    self.soft.discard(i)
        else:
            raise AssertionError((args, cmd))

    def feed(self, data):
        s = self.pending + self.decoder.decode(data)
        i = 0
        while i < len(s):
            c = s[i]
            if s.startswith('\x1b7', i):
                self.saved = (self.x, self.y, self.awm)
                i += 2
                continue
            if s.startswith('\x1b8', i):
                self.x, self.y, self.awm = self.saved
                i += 2
                continue
            if c == ESC:
                m = re.match(r'\x1b\[([?\d;]*)([A-Za-z])', s[i:])
                if not m:
                    assert len(s) - i < 32, repr(s[i:i+64])
                    break
                self.csi(*m.groups())
                i += m.end()
                continue
            i += 1
            if c == '\r':
                self.x = 0
            elif c == '\n':
                assert self.awm or not self.inline
                self.lf()
            elif c >= ' ':
                line = self.lines[self.y]
                prev = self.x - 1
                if prev > 0 and prev < len(line) and not line[prev]:
                    prev -= 1
                w = cells(c)
                if prev >= 0 and prev < len(line) and (not w or line[prev].endswith('\u200d')):
                    line[prev] += c
                    continue
                if self.x + w > self.w:
                    assert self.awm, ('clipped footer', line)
                    self.lf(True)
                    self.x = 0
                    line = self.lines[self.y]
                line.extend([' '] * (self.x - len(line)))
                line[self.x:self.x+w] = [c] + [''] * (w - 1)
                self.x += w
        self.pending = s[i:]


class Terminal:
    def __init__(self, root, base, reflow, alternate=False, pinned=True):
        self.grid = Grid(reflow)
        self.grid.inline = not alternate
        env = dict(HOME=str(root), PATH='/usr/bin:/bin', LANG='C.UTF-8',
                   TERM='xterm-256color' if reflow else 'screen-256color',
                   LYON_RUST_NO_UPDATE_CHECK='1', LYON_NO_TELEMETRY='1',
                   LYON_RUST_MODEL='human', LYON_RUST_BASE_URL=base)
        if not pinned:
            env['LYON_PINNED_DOCK'] = '0'  # native scrollback and resize debounce
        config = root / '.config/lyon-rust'
        config.mkdir(parents=True)
        profiles = {f"p{i}": dict(base_url=base, model=m)
                    for i, m in enumerate(("alpha", "中文模型", "beta"))}
        (config / 'profiles.json').write_text(json.dumps(dict(profiles=profiles)))
        for i in range(2):
            (root / f'note{i}').write_text(f'tool{i}')
        self.fd, slave = pty.openpty()
        self.resize(240, 42)

        def tty():
            os.setsid()
            fcntl.ioctl(0, termios.TIOCSCTTY, 0)

        args = [str(Path(sys.argv[1]).resolve())]
        if alternate:
            args.append('alternate')
        self.proc = subprocess.Popen([*args, '--allow-write'],
                                     stdin=slave, stdout=slave, stderr=slave, cwd=root, env=env, preexec_fn=tty)
        os.close(slave)

    def resize(self, w, h):
        self.grid.resize(w, h)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack('HHHH', h, w, 0, 0))

    def drain(self, duration=.08):
        end = time.monotonic() + duration
        raw = bytearray()
        while select.select([self.fd], [], [], max(0, end - time.monotonic()))[0]:
            data = os.read(self.fd, 65536)
            assert data, self.proc.poll()
            raw.extend(data)
            self.grid.feed(data)
        return bytes(raw)

    def send(self, keys, delay=.09):
        os.write(self.fd, keys.encode())
        return self.drain(delay)

    def send_parts(self, parts, delay=.035):
        for part in parts:
            os.write(self.fd, part.encode() if isinstance(part, str) else part)
            self.drain(delay)
        return self.drain(.05)

    def wait(self, *tokens):
        stop = time.monotonic() + 6
        while not all(t in self.grid.text(True) for t in tokens):
            assert time.monotonic() < stop, tokens
            self.drain(.05)
        self.drain(.05)
        assert (self.grid.awm or not self.grid.inline) and not self.grid.pending

    def close(self):
        self.proc.terminate()
        os.close(self.fd)
        self.proc.wait(timeout=4)


def exercise(t, pinned):
    g = t.grid
    mode = 'pinned' if pinned else 'reflow' if g.reflow else 'clip'

    def check(label, ok):
        assert ok, (mode, label)
        print('PASS', mode, label, flush=True)

    def single():
        lines = g.text().splitlines()
        assert TASK not in g.text() and '任务清单 · 2/2' not in g.text()
        assert lines.count(PROMPT) == 1 and g.text().count('就绪') == 1
        assert all(not line.endswith(' ') for line in lines[lines.index(PROMPT)+1:])
        return g.text().count('DONE_checklist') == 1

    t.wait('就绪')
    t.send('checklist\r')
    t.wait('DONE_checklist', '就绪')
    # Unpinned inline keeps the tool event in the transcript, not the idle footer.
    transcript = g.text().split('DONE_checklist')[0]
    check('completed tasks hidden at idle', single() and all(transcript.count(item) == int(not pinned)
          for item in ('☑ first', '☑ second')))
    t.send('/tasks\r')
    t.wait('当前空闲 · 上次记录：已完成 2/2', '☑ first', '☑ second', 'Tasks [1-3/3]')
    panel = g.text(True).split('当前空闲 · 上次记录：已完成 2/2')[-1]
    check('/tasks saved progress', '☑ first' in panel and '☑ second' in panel and '下一项' not in panel)
    t.send(ESC, .18)
    t.wait('就绪')
    check('/tasks closes', single() and '☑ first' not in g.text().split('DONE_checklist')[-1])
    if pinned:
        t.resize(90, 24)
        t.drain(.18)
        check('repaint', g.text(True).count('DONE_checklist') == 1 and g.text(True).count(PROMPT) == 1
              and TASK not in g.text(True) and '任务清单 · 2/2' not in g.text(True))
        return
    rapid = [240, 200, 170, 140, 112, 95, 80, 60, 45]
    saw = [240, 60, 240, 48, 180, 95, 220]
    for label, widths, delay in [('rapid', rapid, .055), ('220ms', rapid, .22), ('saw', saw, .068)]:
        frame = b''
        for w in widths:
            if w == g.w:
                continue
            t.resize(w, max(13, w // 6))
            raw = t.drain(delay)
            if not frame:
                assert raw.startswith(b'\x1b[?2026h') and raw.endswith(b'\x1b[?2026l'), raw
                assert b'\x1b[J' in raw and b'\x1b[?7l' not in raw
                frame = raw
            else:
                assert not raw, raw
            assert TASK not in g.text() and PROMPT not in g.text()
        assert not t.drain(.29 - delay)
        raw = t.drain(.18)
        assert TASK.encode() not in raw and raw.count(PROMPT.encode()) == 1
        check(label, single())
    t.resize(90, 24)
    t.drain(.06)
    t.send('k')
    check('key breaks silence', '› k' in g.text(True))
    t.send('\x15')
    for cmd, token in [('/', '/help'), ('/model\r', 'alpha'), ('/permissions\r', 'Permission Config')]:
        t.send(cmd)
        t.wait(token)
        t.resize(52, 22)
        t.drain(.09)
        t.send(DOWN)
        t.wait(token)
        t.resize(120, 32)
        t.drain(.4)
        t.send(UP)
        t.send(ESC, .18)
        t.send('\x15')
        t.wait('就绪')
        check('menu ' + cmd.strip(), token not in g.text().split('DONE_checklist')[-1])
    t.send('ab中👩‍💻z')
    t.send(LEFT + LEFT + RIGHT + '\x7f')
    check('left right grapheme backspace', '› ab中z' in g.text(True))
    t.send(HOME + DELETE + END + '!')
    check('home delete end', '› b中z!' in g.text(True))
    t.send('\x01' + 'A' + '\x05' + ' tail')
    check('ctrl-a ctrl-e', '› Ab中z! tail' in g.text(True))
    t.send('\x17')
    check('ctrl-w', '› Ab中z! ' in g.text(True) and 'tail' not in g.text(True))
    t.send('\x15')
    check('ctrl-u', single())
    t.send(UP)
    check('history up', '› /permissions' in g.text(True))
    t.send(DOWN)
    check('history down', single())
    draft = ['中文👩‍💻paste', 'second-line', 'last-line']
    t.send('\x1b[200~' + '\n'.join(draft) + '\x1b[201~')
    t.resize(49, 15)
    t.drain(.48)
    check('multiline paste resize', all(g.text().count(line) == 1 for line in draft))
    t.send('\x15')
    t.send('markdown\r')
    t.wait(ROWS[0])
    for w in (rapid + saw) * 2:
        t.resize(w, max(15, w // 6))
        t.drain(.036)
    t.wait('DONE_markdown', '就绪')
    text = g.text()
    check('stream order and contents', re.findall(r'R\d{3}[^\n]*', text) == ROWS)
    check('table and inline pipe', 'x|y' in text and 'cell' in text)
    copied = text[text.index("printf '%s'"):].splitlines()[:2]
    assert all(line == line.rstrip() for line in copied) and '\n'.join(copied) == COMMAND
    check('copy', subprocess.check_output(['sh', '-c', '\n'.join(copied)]) == b'copy-clean')
    for keys in ('\x1b[5~', '\x1b[6~', END):
        t.send(keys)
    check('inline keeps native scrollback', g.text() == text)
    t.send('\x0f')
    t.wait('工具详情：展开', 'Read note0', 'Read note1')
    check('ctrl-o parallel tool details', g.text().count('工具详情：展开') == 1)
    t.send('/verbose\r')
    t.wait('工具详情：折叠')
    check('/verbose', g.text().count('工具详情：折叠') == 1)
    t.send('frag-enter')
    t.send_parts([b'\x1b[', b'1;'])
    t.send('\r', .25)
    t.wait('DONE_frag-enter', '就绪')
    check('interrupted CSI keeps enter', 'DONE_frag-enter' in g.text() and '[1;' not in g.text(True))
    t.send('cancel\r')
    t.wait('Waiting0')
    t.send('keep-input')
    t.send_parts([b'\x1b[5'])
    t.send('\x03', .36)
    tail = g.text(True).split('Waiting0')[-1]
    check('cancel preserves draft', '› keep-input' in g.text(True) and '[5' not in tail)
    t.send('\x15')
    t.send('/new\r')
    t.wait('新会话：', '就绪')
    check('/new', 'keep-input' not in g.text(True))
    t.send('/resume\r')
    t.wait('恢复会话', 'checklist')
    t.send(DOWN + '\r', .2)
    t.wait('已恢复', '就绪')
    check('/resume', '恢复会话 [' not in g.text(True))
    assert 'DONE_markdown' in g.text(), 'history lost before /clear'
    raw = t.send('/clear\r')
    t.wait(PROMPT, '就绪')
    check('/clear keeps inline history', b'\x1b[3J' not in raw and 'DONE_markdown' in g.text()
          and g.text(True).count(PROMPT) == 1)


def review(t):
    t.wait('就绪')
    t.send('markdown\r')
    t.wait('DONE_markdown', '就绪')
    t.send_parts([b'\x1b', b'[', b'5', b'~'])
    t.wait('回看中', 'R040')
    assert 'DONE_markdown' not in t.grid.text(True) and '[5~' not in t.grid.text(True)
    t.send_parts([b'\x1b', b'[', b'6', b'~'])
    t.wait('DONE_markdown', '就绪')
    assert '回看中' not in t.grid.text(True) and '[6~' not in t.grid.text(True)
    t.send('\x1b[5~')
    t.wait('回看中', 'R040')
    assert 'DONE_markdown' not in t.grid.text(True)
    t.send(END)
    t.wait('DONE_markdown', '就绪')
    assert '回看中' not in t.grid.text(True)
    print('PASS alternate split PageUp PageDown End')


def main():
    with http.server.ThreadingHTTPServer(('127.0.0.1', 0), Model) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        for reflow, alternate, pinned in ((True, False, True), (True, False, False), (False, False, False), (False, True, True)):
            with tempfile.TemporaryDirectory() as root:
                term = Terminal(Path(root), f'http://127.0.0.1:{server.server_port}/v1', reflow, alternate, pinned)
                try:
                    if alternate:
                        review(term)
                    else:
                        exercise(term, pinned)
                except Exception:
                    print(term.grid.text()[-2500:], file=sys.stderr)
                    raise
                finally:
                    term.close()
        server.shutdown()


if __name__ == '__main__':
    main()
