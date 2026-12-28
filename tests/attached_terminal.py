"""Exercise attached command dispatch against a real host and a loopback model.

Run with: python3 -B tests/attached_terminal.py /absolute/path/to/lyon-rust
(the path may also be given as LYON_RUST_BINARY). The product only ever runs under an
isolated HOME: a temporary directory under TMPDIR, never the operator's own.

One line per case, `PASS <case>: <detail>` or `FAIL <case>: <detail>`, between a first line
`binary sha256 <hex>` of the binary that ran and a last line `exit <code>` (0 only when every
case passed). A case that cannot run is reported FAIL, never omitted.

The host terminal owns the model; the attached terminals point at a dead model URL, so every
answer they show must have come through the host. Host idle: the engine commands are refused,
and the attached terminal is not over-blocked (`/rename` takes effect, `/undo` is not refused
with the busy message). Host busy, the turn held by a gate: `/undo`, `/redo`, `/cd`, `/project`,
`/add-dir`, `/permissions`, `/mode`, `/rename` and `/trust` are refused, the engine commands are
refused, the permission panel stays closed on a color terminal, and the host turn still finishes.
"""
import hashlib
import http.server
import os
import re
import sqlite3
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

from live import Model, Session

BUSY = '请等待队列完成后再切换'
ATTACHED = '当前为附着终端'
PANEL = 'Permission Config Editor'
ENGINE = ('/boost x', '/btw x', '/init', '/handoff')
IDLE_ENGINE = ENGINE + ('/compact', '/review', '/plan x', '/goal x', '/swarm x')
SWITCHES = ('/undo', '/redo', '/cd .', '/project .', '/add-dir .',
            '/permissions global on', '/permissions once', '/mode plan')
ESCAPES = re.compile(r'\x1b\[[0-9;?]*[A-Za-z]|\x1b\][^\x07]*\x07|\x1b[()][A-Za-z0-9]|\x1b[=>78]')
PLANNED = (
    'attached.attach',
    'attached.idle.refuses_engine_commands',
    'attached.idle.rename_allowed',
    'attached.idle.undo_not_busy',
    'attached.idle.permissions_panel_opens',
    'attached.idle.input_routed_to_host',
    'attached.busy.state_received',
    'attached.busy.refuses_switches',
    'attached.busy.refuses_rename_trust',
    'attached.busy.permissions_panel_closed',
    'attached.busy.refuses_engine_commands',
    'attached.busy.host_turn_completes',
    'attached.busy.second_turn_held',
    'attached.busy.diff_allowed',
    'attached.busy.cancel_reaches_host',
    'attached.exit.clean',
    'attached.host.still_responds',
)


class Gate:
    """Holds the model's answer until released; live.Model's own wait is capped at 10 s."""

    def __init__(self):
        self.event = threading.Event()

    def wait(self, timeout=None):
        return self.event.wait(300)

    def set(self):
        self.event.set()

    def clear(self):
        self.event.clear()


class Report:
    def __init__(self):
        self.redactions = []
        self.failed = []
        self.done = set()

    def redact(self, text):
        text = ESCAPES.sub('', str(text))
        for old, new in self.redactions:
            text = text.replace(old, new)
        text = ' '.join(re.sub(r'\b[0-9a-f]{32}\b', '<id>', text).split())
        return text[-700:]

    def pass_(self, case, detail):
        self.done.add(case)
        print(f'PASS {case}: {" ".join(str(detail).split())}', flush=True)

    def fail(self, case, detail):
        self.done.add(case)
        self.failed.append(case)
        print(f'FAIL {case}: {self.redact(detail)}', flush=True)

    def run(self, case, action, watch=None):
        """Run one case; its result is the detail, an exception is a FAIL with what was seen."""
        try:
            detail = action()
        except Exception as error:
            text = f'{type(error).__name__}: {error}'
            if watch is not None and 'tail:' not in str(error):
                text += ' | tail: ' + bytes(watch.raw[-700:]).decode(errors='replace')
            self.fail(case, text)
            return False
        self.pass_(case, detail)
        return True

    def finish(self):
        for case in PLANNED:
            if case not in self.done:
                self.fail(case, 'not run: an earlier case failed')


def tail(session):
    return bytes(session.raw[-800:]).decode(errors='replace')


def awaiting(session, state):
    """Poll /status until the attached terminal shows the host `state` (空闲 or 运行中)."""
    for _ in range(15):
        if state in session.send('/status\r', '会话：'):
            return
    raise AssertionError(f'attached terminal did not receive {state} host state; tail:\n{tail(session)}')


def check(binary, root, server, report):
    store = root / 'store.db'
    env = dict(HOME=str(root), PATH='/usr/bin:/bin', TERM='xterm', LANG='C.UTF-8',
               NO_COLOR='1', LYON_RUST_NO_UPDATE_CHECK='1', LYON_NO_TELEMETRY='1',
               LYON_RUST_STORE=str(store), LYON_RUST_MODEL='live-test',
               LYON_RUST_BASE_URL=f'http://127.0.0.1:{server.server_port}/v1')
    subprocess.run(['git', 'init', '-q', str(root)], check=True)
    host = Session(binary, root, env)
    client = color = None
    try:
        host.send('', '› ')
        host.send('/new shared\r', '新会话：')
        with sqlite3.connect(store) as db:
            session, = db.execute('SELECT id FROM sessions').fetchone()
        report.redactions.append((session, '<session>'))
        # An answer to client input must come from the host, never the client's model.
        dead = {'LYON_RUST_BASE_URL': 'http://127.0.0.1:1/v1'}
        client = Session(binary, root, dict(env, **dead), mode=('--session', session))

        def attach():
            client.send('', '已连接到活跃会话')
            return 'the second terminal joined the live session'
        if not report.run('attached.attach', attach, client):
            return

        def idle_engine():
            for command in IDLE_ENGINE:
                client.send(command + '\r', ATTACHED)
            with sqlite3.connect(store) as db:
                assert db.execute('SELECT count(*) FROM messages').fetchone() == (0,)
            return (', '.join(IDLE_ENGINE) + ' each answered 当前为附着终端; messages=0')
        report.run('attached.idle.refuses_engine_commands', idle_engine, client)

        def idle_rename():
            awaiting(client, '空闲')
            out = client.send('/rename attached-26\r', '已重命名：attached-26')
            assert BUSY not in out, f'/rename was refused while the host was idle; tail:\n{tail(client)}'
            with sqlite3.connect(store) as db:
                title, = db.execute('SELECT title FROM sessions WHERE id=?', (session,)).fetchone()
            assert title == 'attached-26', f'store title is {title!r}'
            return ('host idle: /rename attached-26 answered 已重命名：attached-26 and the store '
                    'title is attached-26; no 请等待队列完成后再切换')
        report.run('attached.idle.rename_allowed', idle_rename, client)

        def idle_undo():
            out = client.send('/undo\r', None, settle=0.4)
            out += client.send('/status\r', '会话：')
            assert BUSY not in out, f'/undo was refused while the host was idle; tail:\n{tail(client)}'
            answer = next((text for text in ('已撤销最后一轮对话', '没有可撤销的对话') if text in out),
                          'nothing')
            return f'host idle: /undo answered {answer}; no 请等待队列完成后再切换'
        report.run('attached.idle.undo_not_busy', idle_undo, client)

        # Only a color terminal opens the permission panel for /permissions; NO_COLOR never draws it.
        color_env = {key: value for key, value in env.items() if key != 'NO_COLOR'}
        color = Session(binary, root, dict(color_env, TERM='xterm-256color', **dead), mode=('--session', session))

        def panel_control():
            color.send('', '已连接到活跃会话')
            awaiting(color, '空闲')
            color.send('/permissions\r', PANEL)
            color.send('\x1b', None, settle=0.4)
            out = color.send('/status\r', '会话：')
            assert PANEL not in out, f'Esc did not close the permission panel; tail:\n{tail(color)}'
            return 'color terminal, host idle: /permissions drew the Permission Config Editor and Esc closed it'
        report.run('attached.idle.permissions_panel_opens', panel_control, color)

        def routed():
            client.send('via-host\r', 'ANSWER_via-host')
            return 'via-host typed on the attached terminal was answered ANSWER_via-host by the host model'
        report.run('attached.idle.input_routed_to_host', routed, client)

        def busy_state():
            client.send('hold\r', 'hold')
            host.send('', 'hold')
            awaiting(client, '运行中')
            return 'while the host turn was held, /status on the attached terminal showed 运行中'
        busy = report.run('attached.busy.state_received', busy_state, client)
        if busy:
            def busy_switches():
                extra = ('/mcps', '/mcps remove fixture49', '/new', '/resume', '/continue', '/fork',
                         '/remember fixture49', '/forget fixture49', '/export tmp49', '/worktrees add tmp49',
                         '/workflow', '/update', '/plugins', '/agents schedule tasks 2')
                for command in SWITCHES + extra:
                    client.send(command + '\r', BUSY)
                assert not (root / 'tmp49').exists()
                for query in ('/agents schedule', '/agents model'):
                    out = client.send(query + '\r', None, settle=0.4)
                    assert BUSY not in out and query in out, query
                return ', '.join(SWITCHES + extra) + ' each answered 请等待队列完成后再切换'
            report.run('attached.busy.refuses_switches', busy_switches, client)

            def busy_rename_trust():
                trusted = root / '.config' / 'lyon-rust' / 'trusted.json'
                before = trusted.read_bytes() if trusted.exists() else None
                for command in ('/rename busy-name', '/trust allow'):
                    client.send(command + '\r', BUSY)
                after = trusted.read_bytes() if trusted.exists() else None
                assert after == before, 'trusted.json changed while /trust allow was refused'
                with sqlite3.connect(store) as db:
                    title, = db.execute('SELECT title FROM sessions WHERE id=?', (session,)).fetchone()
                assert title == 'attached-26', f'/rename busy-name took effect: store title is {title!r}'
                return ('/rename busy-name and /trust allow each answered 请等待队列完成后再切换; the store title '
                        'is still attached-26; trusted.json ' + ('absent' if after is None else 'unchanged'))
            report.run('attached.busy.refuses_rename_trust', busy_rename_trust, client)

            def busy_panel():
                awaiting(color, '运行中')
                out = color.send('/permissions\r', None, settle=0.6)
                out += color.send('/status\r', '会话：')
                assert '运行中' in out, f'the host was no longer busy; tail:\n{tail(color)}'
                assert PANEL not in out, f'the permission panel opened while the host was busy; tail:\n{tail(color)}'
                return 'color terminal: /permissions while busy drew no Permission Config Editor; /status still showed 运行中'
            report.run('attached.busy.permissions_panel_closed', busy_panel, color)

            def busy_engine():
                for command in ENGINE:
                    client.send(command + '\r', ATTACHED)
                return ', '.join(ENGINE) + ' each answered 当前为附着终端 while the host was busy'
            report.run('attached.busy.refuses_engine_commands', busy_engine, client)

            def completes():
                server.gates['hold'].set()
                host.send('', 'ANSWER_hold')
                client.send('', 'ANSWER_hold')
                color.send('', 'ANSWER_hold')
                awaiting(client, '空闲')
                with sqlite3.connect(store) as db:
                    count, = db.execute('SELECT count(*) FROM messages').fetchone()
                return (f'the held turn finished after the refusals: the host and both attached terminals '
                        f'showed ANSWER_hold, then 空闲; messages={count}')
            report.run('attached.busy.host_turn_completes', completes, host)
        server.gates['hold'].set()

        def second_hold():
            server.gates['hold'].clear()
            client.send('hold\r', 'hold')
            host.send('', 'hold')
            awaiting(client, '运行中')
            return 'a second held turn put the attached terminal back into 运行中'
        report.run('attached.busy.second_turn_held', second_hold, client)

        def diff():
            client.send('/diff\r', '## ')
            return '/diff still answered with the diff while the host was busy'
        report.run('attached.busy.diff_allowed', diff, client)

        def cancel():
            client.send('\x03', '已取消当前任务')
            return 'Ctrl+C on the attached terminal cancelled the host turn: 已取消当前任务'
        report.run('attached.busy.cancel_reaches_host', cancel, client)

        def exits():
            color.send('/exit\r', '已退出')
            first = color.proc.wait(timeout=3)
            client.send('/exit\r', '已退出')
            second = client.proc.wait(timeout=3)
            assert (first, second) == (0, 0), f'exit codes {(first, second)}'
            return 'both attached terminals answered 已退出 and exited 0'
        report.run('attached.exit.clean', exits, client)

        def still():
            host.send('still-host\r', 'ANSWER_still-host')
            return 'the host answered still-host with ANSWER_still-host after the attached terminals left'
        report.run('attached.host.still_responds', still, host)
    finally:
        for terminal in (color, client, host):
            if terminal is not None:
                terminal.close()


def main():
    args = sys.argv[1:]
    binary = args[0] if args else os.environ.get('LYON_RUST_BINARY')
    if not binary or len(args) > 1:
        print('usage: attached_terminal.py /path/to/lyon-rust (or LYON_RUST_BINARY=...)', file=sys.stderr)
        return 2
    binary = str(Path(binary).resolve())
    digest = hashlib.sha256()
    with open(binary, 'rb') as source:
        for chunk in iter(lambda: source.read(1 << 20), b''):
            digest.update(chunk)
    print(f'binary sha256 {digest.hexdigest()}', flush=True)
    report = Report()
    with tempfile.TemporaryDirectory() as home, http.server.ThreadingHTTPServer(('127.0.0.1', 0), Model) as server:
        root = Path(home)
        report.redactions.append((str(root), '<home>'))
        server.requests = []
        server.gates = {'hold': Gate()}
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            check(binary, root, server, report)
        except Exception as error:
            report.fail('attached.setup', f'{type(error).__name__}: {error}')
        finally:
            server.gates['hold'].set()
            server.shutdown()
    report.finish()
    code = 1 if report.failed else 0
    print(f'exit {code}', flush=True)
    return code


if __name__ == '__main__':
    sys.exit(main())
