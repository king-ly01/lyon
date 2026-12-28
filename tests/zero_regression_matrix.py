"""Loopback SSE + real tmux PTY: assertions on the terminal's rendered cells, not redraw bytes."""
import http.server
import json
from pathlib import Path
import re
import sqlite3
import shlex
import subprocess
import sys
import tempfile
import threading
import time

from live import width

BINARY = str(Path(sys.argv[1]).resolve())
LONG = [f'ROW{i:03d} data' for i in range(100)]
REFLOW = 'BEGIN_' + 'abcdefghij' * 8 + '_END'
TABLE = '| 语言 | 值 |\n| --- | ---: |\n| `a|b|c` | 123 |\n| 中文🙂 | 4 |\n\n> 引用\t保留\n'


class Model(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.server.requests.append(data)
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()

        def event(obj):
            self.wfile.write(f'data: {json.dumps(obj)}\n\n'.encode())
            self.wfile.flush()

        if self.path.endswith('/responses'):
            if self.server.mid_turn and len(self.server.requests) <= 2:
                def call(key, name='read_tasks', **args):
                    return dict(type='function_call', call_id=key, name=name, arguments=json.dumps(args))
                calls = ([call('first', 'read_file', path='large')] if len(self.server.requests) == 1
                         else [call('a'), call('b')])
                event(dict(type='response.completed', response=dict(status='completed', output=calls)))
                return
            text = 'COMPACT_OK_' + str(len(self.server.requests)) + 'x' * 1200
            event(dict(type='response.output_text.delta', delta=text))
            event(dict(type='response.completed', response=dict(status='completed', output=[dict(
                type='message', role='assistant', content=[dict(type='output_text', text=text)])])))
            return
        msg = data['messages'][-1]
        prompt = msg['content'] if msg['role'] == 'user' else ''

        def send(delta, reason=None):
            event(dict(choices=[dict(index=0, delta=delta, finish_reason=reason)]))

        if prompt == 'partial':
            fn = dict(name='shell', arguments=json.dumps(dict(command="printf '%s_%s' PARTIAL RESULT; exit 1")))
            send(dict(tool_calls=[dict(index=0, id='cmd', type='function', function=fn)]), 'tool_calls')
        else:
            if prompt == 'long':
                for row in LONG:
                    send(dict(content=row + '\n'))
                    time.sleep(.003)
            if prompt == 'table':
                for char in TABLE:
                    send(dict(content=char))
            send(dict(content=(REFLOW + '\n' if prompt == 'wide' else '') + 'TURN_OK'), 'stop')
        self.wfile.write(b'data: [DONE]\n\n')


class Pane:
    def __init__(self, root, base):
        self.root = root
        self.env = dict(HOME=str(root), PATH='/usr/bin:/bin', LANG='C.UTF-8', TERM='xterm-256color',
                        LYON_RUST_NO_UPDATE_CHECK='1', LYON_NO_TELEMETRY='1', LYON_RUST_MODEL='matrix',
                        LYON_RUST_BASE_URL=base, LYON_RUST_STORE=str(root / 'store.db'))
        config = root / '.config/lyon-rust'
        config.mkdir(parents=True)
        profiles = {f'p{i}': dict(base_url=base, model=m) for i, m in enumerate(('alpha', '中文模型', 'beta'))}
        (config / 'profiles.json').write_text(json.dumps(dict(profiles=profiles)))
        (root / '.lyon').mkdir()
        (root / '.lyon/notes.md').write_text('PRIOR_SESSION_SENTINEL\n')

    def tm(self, *args, check=True):
        return subprocess.run(['tmux', '-S', str(self.root / 'socket'), '-f', '/dev/null', *args],
                              env=self.env, cwd=self.root, check=check, timeout=5,
                              text=True, capture_output=True).stdout

    started = False

    def start(self, *args, compact=262144):
        create = ('new-window', '-a') if self.started else ('new-session', '-d')
        self.tm(*create, shlex.join(['env', *args, BINARY, '--compact-bytes', str(compact),
                                    '--allow-shell', '--copy-mode', 'classic', 'alternate']))
        self.started = True
        self.resize(110, 30)
        return self.wait('›')

    def resize(self, cols, rows=30):
        self.tm('resize-window', '-x', str(cols), '-y', str(rows))

    def wait(self, *need, absent=()):
        until = time.monotonic() + 8
        while time.monotonic() < until:
            frame = self.tm('capture-pane', '-p')
            if all(t in frame for t in need) and not any(t in frame for t in absent):
                return frame
            time.sleep(.03)
        raise AssertionError((need, frame))

    def ask(self, prompt, *need):
        self.tm('send-keys', prompt, 'Enter')
        return self.wait(*need, '就绪')


def check(p, server):
    start_frame = p.start()
    assert re.search(r'agents: \d+', start_frame), start_frame
    frame = p.ask('long', LONG[-1], 'TURN_OK')
    found = set()
    for _ in range(12):
        found.update(line.strip() for line in frame.splitlines() if 'ROW' in line)
        if LONG[0] in found:
            break
        p.tm('send-keys', 'PageUp')
        time.sleep(.1)
        frame = p.wait('回看中')
    assert found == set(LONG), set(LONG) - found
    p.tm('send-keys', 'End')
    p.wait(LONG[-1], '就绪')
    print('PASS B20 first stream, scrollback and End')
    start = time.monotonic()
    for i in range(8):
        p.resize(70 + 4*i, 23+i)
        if i < 7:
            time.sleep(.016)
    assert time.monotonic() - start < .240
    time.sleep(.35)
    frame = p.wait(LONG[-1], 'TURN_OK', '就绪')
    numbers = list(map(int, re.findall(r'ROW(\d+)', frame)))
    assert numbers == list(range(100-len(numbers), 100)) and len(numbers) >= 15, frame
    assert frame.count('TURN_OK') == frame.count('›') == frame.count('就绪') == 1, frame
    print('PASS B22 resize burst')
    p.resize(38)
    p.ask('wide', 'BEGIN_', '_END')
    p.resize(120)
    assert p.wait(REFLOW).count(REFLOW) == 1
    print('PASS B23 reflow')
    frame = p.ask('table', 'a|b|c', '中文🙂', '引用  保留')
    assert '`a|' not in frame and '123' in frame
    print('PASS B25 markdown')
    p.tm('send-keys', '/model', 'Enter')
    frame = p.wait('alpha', 'beta', '中文模型')
    rows = [line for line in frame.splitlines() if re.search('alpha|beta|中文模型', line)]
    assert len(rows) == 3 and sum(line.startswith('› ') for line in rows) == 1, rows
    assert len({width(re.split('alpha|beta|中文模型', line)[0]) for line in rows}) == 1, rows
    print('PASS B27 model rows')
    p.tm('send-keys', 'Escape')
    p.wait('就绪')
    frame = p.ask('partial', 'TURN_OK', '!')
    assert 'PARTIAL_RESULT' not in frame
    ansi = p.tm('capture-pane', '-pe')
    assert re.search(r'\x1b\[(?:[0-9;]*;)?(?:38;5;222|33|93|38;2;255;208;128)m!', ansi), ansi
    p.ask('/verbose', 'PARTIAL_RESULT', '工具详情：展开')
    p.ask('/verbose', '工具详情：折叠')
    print('PASS B36 partial, folded and verbose')
    p.tm('send-keys', '/new', 'Enter')
    time.sleep(.3)
    with sqlite3.connect(p.root / 'store.db') as db:
        db.execute("CREATE TRIGGER block_title BEFORE UPDATE OF title ON sessions BEGIN SELECT RAISE(IGNORE); END")
    frame = p.ask('/rename blocked', '无法重命名会话')
    assert frame.count('无法重命名会话') == 1
    with sqlite3.connect(p.root / 'store.db') as db:
        db.execute('DROP TRIGGER block_title')
    print('PASS B28 single rename error')
    p.ask('fresh', 'TURN_OK')
    assert server.requests[-1]['messages'][-1]['content'] == 'fresh'
    assert not any(t in json.dumps(server.requests[-1]) for t in ['PRIOR_SESSION_SENTINEL', 'ROW099', '<lyon-notes>'])
    print('PASS B06 fresh session')
    frame = p.start('LYON_LANG=ja')
    assert re.search('[ぁ-んァ-ン]', frame) and not re.search('就绪|选择模型|恢复会话|思考中|帮助', frame), frame
    print('PASS B30 Japanese startup')
    server.requests.clear()
    p.start('LYON_API=responses')
    p.ask('before', 'COMPACT_OK_1')
    p.tm('send-keys', '/compact', 'Enter')
    time.sleep(.8)
    p.ask('after', 'COMPACT_OK_3')
    assert len(server.requests) == 3
    for req in server.requests:
        assert all(item.get('role') != 'system' for item in req['input'])
    assert 'COMPACT_OK_2' in json.dumps(server.requests[-1])
    server.requests.clear()
    server.mid_turn = True
    (p.root / 'large').write_text('z' * 4096)
    p.start('LYON_API=responses', compact=1024)
    p.ask('inspect', 'COMPACT_OK_4')
    assert len(server.requests) == 4
    first, second, summary, final = server.requests
    assert 'z' * 1024 in json.dumps(second) and 'tools' not in summary
    assert 'COMPACT_OK_3' in json.dumps(final) and 'z' * 1024 not in json.dumps(final)
    assert all(item.get('role') != 'system' for req in server.requests for item in req['input'])
    print('PASS B03 explicit and mid-turn Responses compaction')


with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(('127.0.0.1', 0), Model) as server:
    server.requests = []
    server.mid_turn = False
    threading.Thread(target=server.serve_forever, daemon=True).start()
    pane = Pane(Path(tmp), f'http://127.0.0.1:{server.server_port}/v1')
    try:
        check(pane, server)
    finally:
        pane.tm('kill-server', check=False)
        server.shutdown()
