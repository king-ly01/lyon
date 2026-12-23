import base64
import http.server
import json
from pathlib import Path
import re
import select
import shutil
import shlex
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time


ANSWER = '## 检查结果\n- **通过** `notes.md`\nFINAL_OK'
PARTS = ['先检查文件内容。\n', '读取 notes.md 的前四行，核对每一行里的 check 标记。\n'
         '接着验证两种退出结果，确认标准输出和标准错误都能看到。\n'
         '最后让子任务复核结果，并把检查结论整理为 Markdown。\n'
         '如果出现非零退出码，保留这次检查的失败记录。\n', '准备运行检查。']


class Model(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        messages = json.loads(self.rfile.read(int(self.headers['Content-Length'])))['messages']
        last = messages[-1]
        prompt = last['content'] if last['role'] == 'user' else None
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()

        def emit(delta, finish=None):
            chunk = dict(choices=[dict(index=0, delta=delta, finish_reason=finish)])
            self.wfile.write(('data: ' + json.dumps(chunk) + '\n\n').encode())
            self.wfile.flush()

        calls = []

        def tool(name, **args):
            i = len(calls)
            calls.append(dict(index=i, id=f'call{i}', type='function',
                              function=dict(name=name, arguments=json.dumps(args))))

        if prompt == 'generate-directly':
            tool('read_file', path='notes.md')
            tool('shell', command='echo generated > direct-output')
        elif prompt == 'kill-after-write':
            tool('shell', command='echo once >> checkpoint; echo checkpoint-saved')
        elif last['role'] == 'tool' and 'checkpoint-saved' in last['content']:
            self.server.waiting.set()
            self.server.resume.wait(10)
            return
        elif prompt == 'resume-checkpoint':
            saved = [m for m in messages if m['role'] == 'tool' and 'checkpoint-saved' in m['content']]
            emit(dict(content='RESUMED' if len(saved) == 1 else 'MISSING'), 'stop')
        elif prompt == 'pipe-after-write':
            tool('shell', command='echo saved > piped; echo pipe-output')
        elif last['role'] == 'tool' and 'pipe-output' in last['content']:
            self.server.pipe_ready.set()
            self.server.pipe_closed.wait(8)
            emit(dict(content='partial response'))
            self.server.pipe_done.wait(8)
            return
        elif prompt == 'interrupt-after-write':
            tool('shell', command='echo saved > interrupted; echo persisted-output')
        elif last['role'] == 'tool' and 'persisted-output' in last['content']:
            self.server.waiting.set()
            self.server.resume.wait(10)
            return
        elif prompt in ('inspect', 'hidden'):
            for field, part in zip(['reasoning_content', 'reasoning_content', 'thinking'], PARTS):
                emit({field: part})
            if prompt == 'inspect':
                self.server.resume.wait(10)
                tool('read_file', path='notes.md', start_line=1, end_line=4)
                tool('grep_search', query='check', path='notes.md')
                tool('shell', command='sleep 1; printf "ready\\n"; printf "stderr-line\\n" >&2')
                tool('shell', command='exit 7')
                tool('delegate', tasks=['复核结果'])
        elif prompt == 'deny':
            tool('write_file', path='denied', content='no')
        elif prompt == 'silent':
            time.sleep(.37)
        elif prompt == 'silent-tool':
            emit(dict(role='assistant', content='', tool_calls=[]))
            time.sleep(.37)
            tool('list_dir', path='items')
        elif prompt == 'live-json':
            emit(dict(reasoning='in-flight'))
            self.server.resume.wait(10)
            tool('shell', command='printf "one\\ntwo\\nthree\\nfour\\nfive\\n"')
        elif prompt == 'failure':
            tool('read_file', path='absent')
        elif prompt == 'safety':
            for part in ['safe\x1b[2J ', 'fixture-', 'credential']:
                emit(dict(reasoning=part))
            tool('shell', command='cat unsafe')
        if prompt == 'resume-checkpoint':
            self.wfile.write(b'data: [DONE]\n\n')
            return
        if calls:
            emit(dict(tool_calls=calls), 'tool_calls')
        elif any(m.get('content') == 'generate-directly' for m in messages):
            blocked = any(m['role'] == 'tool' and '--max-read-calls 0' in m['content'] for m in messages)
            emit(dict(content='BLOCKED' if blocked else 'READ'), 'stop')
        elif prompt == '复核结果':
            emit(dict(content='复核通过\n第二行不预览'), 'stop')
        else:
            emit(dict(content=ANSWER[:-8]))
            if last['role'] == 'tool':
                self.server.finish.wait(10)
            emit(dict(content=ANSWER[-8:]), 'stop')
        self.wfile.write(b'data: [DONE]\n\n')


def run(root, server):
    binary = str(Path(sys.argv[1]).resolve())
    env = dict(LYON_RUST_NO_UPDATE_CHECK='1', LYON_NO_TELEMETRY='1', LYON_NO_NOTES='1', HOME=str(root), PATH='/usr/bin:/bin', TERM='xterm-256color', LANG='C.UTF-8',
               LYON_RUST_MODEL='fixture', LYON_RUST_API_KEY='fixture-credential',
               LYON_RUST_BASE_URL=f'http://127.0.0.1:{server.server_port}/v1',
               LYON_RUST_STORE=str(root / 'store.db'))
    (root / 'notes.md').write_text(''.join(f'check {i}\n' for i in range(1, 5)))
    (root / 'items').mkdir()
    for name in ('first', 'second'):
        (root / 'items' / name).touch()
    (root / 'unsafe').write_text('fixture-credential\nAuthorization: Bearer FAKE_PASS\n')
    args = [binary, '--agents', '2', '--allow-shell']

    def tm(*cmd, check=True):
        return subprocess.run(['tmux', '-S', str(root / 'sock'), '-f', '/dev/null', *cmd],
                              env=env, cwd=root, capture_output=True, text=True,
                              timeout=5, check=check).stdout

    def wait(*strings, absent=()):
        end = time.monotonic() + 8
        while time.monotonic() < end:
            frame = tm('capture-pane', '-p')
            if all(s in frame for s in strings) and not any(s in frame for s in absent):
                return frame
            time.sleep(.02)
        raise AssertionError((strings, frame))

    def send(text):
        tm('send-keys', text, 'Enter')

    try:
        tm('new-session', '-d', '-x', '85', '-y', '38', shlex.join([*args, 'alternate']))
        wait('就绪')
        # An old setting must keep using the modern layout.
        send('/copy-mode off')
        wait('完整复制排版：开')
        send('/verbose')
        wait('工具详情：展开')
        tm('pipe-pane', 'cat > wire')
        send('inspect')
        wait('思考中', absent=['● Read'])
        server.resume.set()
        status = wait('调用工具: Shell', '排队 0', 'Ctrl+C 取消').splitlines()[-1]
        wait('调用工具: Shell', absent=[status])
        wait('回复中', '检查结果')
        server.finish.set()
        frame = wait('先检查文件内容。', '最后让子任务复核结果', '保留这次检查的失败记录。',
                     '准备运行检查。', 'FINAL_OK', '就绪', '▾ 思考过程 · ', '● Read notes.md', '4 lines',
                     '● Grep', '4 matches', 'exit 0 · 1 line stdout · 1 line stderr [ ✓ · ',
                     'exit 7 · no output [ ✗ · ', '● Subagent #1:', '  Subagent #1 · completed', '通过 notes.md',
                     absent=['notes.md:4: check 4', '第二行不预览'])
        assert re.search(r'▾ 思考过程 · \d+\.\ds', frame)
        if len(sys.argv) > 2:
            Path(sys.argv[2]).write_text(frame)
        send('/copy')
        # Lyon hands the text to a local clipboard program when one exists and otherwise
        # asks the terminal (OSC 52), so the wire only carries the sequence in the latter case.
        local = any(shutil.which(name) for name in ('wl-copy', 'xclip', 'xsel'))
        wait('已复制到系统剪贴板。' if local else '已向终端发送复制请求')
        tm('pipe-pane')
        # `cat` drains the pipe after tmux closes it; under load the last bytes land a moment later.
        for _ in range(40):
            if local or b'\x1b]52;' in (root / 'wire').read_bytes():
                break
            time.sleep(0.05)
        wire = (root / 'wire').read_bytes()
        copies = re.findall(rb'\x1b\]52;[^;]*;([a-zA-Z0-9+/=]+)', wire)
        assert [base64.b64decode(item).decode() for item in copies] == ([] if local else [ANSWER]), copies
        assert b'\x1b[2m' in wire and re.search(rb'\x1b\[(?:91|38;5;210|38;2;255;133;147)m', wire)
        send('/clear')
        wait('就绪', absent=['FINAL_OK'])
        send('/thinking off')
        wait('thinking off')
        send('hidden')
        wait('▸ 思考过程 · ', 'FINAL_OK', '就绪', absent=['先检查', '最后让子任务', '准备运行'])
        send('deny')
        wait('需要授权')
        tm('send-keys', 'n')
        wait('[ ✗ · ', 'tool permission denied by user', '就绪')
        assert not (root / 'denied').exists()
        tm('resize-window', '-x', '65', '-y', '24')
        send('/clear')
        wait('就绪', absent=['FINAL_OK'])
        send('silent')
        silent = wait('▸ 思考过程 · ', 'FINAL_OK', '就绪')
        assert silent.index('▸ 思考过程 · ') < silent.index('检查结果')
        tm('new-window', '-n', 'plain', shlex.join(['env', 'NO_COLOR=1', *args]))
        tm('resize-window', '-x', '25', '-y', '9')
        wait('›')
        send('silent')
        # The fresh process starts in the clean layout: a folded muted title, no rails, no body under NO_COLOR.
        wait('▸ 思考过程 · ', 'FINAL_OK', '›')
    finally:
        server.resume.set()
        server.finish.set()
        tm('kill-server', check=False)

    def ask(prompt, fmt='stream-json', ok=True):
        proc = subprocess.run([*args, '-p', prompt, '--output-format', fmt], env=env,
                              cwd=root, text=True, capture_output=True, timeout=10)
        assert (proc.returncode == 0) == ok, proc.stderr
        return [json.loads(line) for line in proc.stdout.splitlines()]

    server.resume.clear()
    with subprocess.Popen([*args, '-p', 'live-json', '--output-format', 'stream-json'],
                          env=env, cwd=root, stdout=subprocess.PIPE, text=True) as proc:
        try:
            assert select.select([proc.stdout], [], [], 4)[0], 'no live thinking event'
            first = json.loads(proc.stdout.readline())
            assert first['type'] == 'thinking' and first['text'] == 'in-flight'
        finally:
            server.resume.set()
        rest = [json.loads(line) for line in proc.communicate(timeout=8)[0].splitlines()]
        assert proc.returncode == 0 and rest[0]['type'] == 'thinking' and 'elapsed_ms' in rest[0]
        assert rest[1]['type'] == 'tool_start' and rest[2]['type'] == 'tool_end'
        assert rest[2]['preview'] == ['one', 'two', 'three', 'four']
    events = ask('inspect')
    assert ''.join(e['text'] for e in events if e['type'] == 'thinking') == ''.join(PARTS)
    assert events[-1]['type'] == 'result' and events[-1]['text'] == ANSWER
    assert all(e['session'] == events[-1]['session'] for e in events)
    assert any(e['type'] == 'tool_start' and e['name'] == 'grep_search' for e in events)
    assert any(e['type'] == 'tool_end' and not e['ok'] and 'elapsed_ms' in e for e in events)
    assert ask('hidden', 'json')[0]['text'] == ANSWER
    silent = ask('silent-tool')
    assert silent[0]['type'] == 'thinking' and silent[0]['elapsed_ms'] >= 300
    assert silent[1]['type'] == 'tool_start' and silent[1]['name'] == 'list_dir'
    assert silent[2]['ok'] and '2 entries' in silent[2]['summary']
    recovered = ask('failure')
    assert recovered[-1]['type'] == 'result' and recovered[-1]['text'] == ANSWER
    failure = next(event for event in recovered if event['type'] == 'tool_end')
    assert failure['type'] == 'tool_end' and not failure['ok'] and 'does not exist' in failure['summary']
    safe = ask('safety')
    assert all(s not in str(safe) for s in ['fixture-', 'FAKE_PASS', '\\x1b'])
    assert any(e['type'] == 'thinking' and 'safe' in e['text'] for e in safe)
    server.resume.clear()
    with subprocess.Popen([*args, '-p', 'interrupt-after-write'], env=env, cwd=root,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
        try:
            assert server.waiting.wait(8), 'missing follow-up after shell'
            proc.send_signal(signal.SIGINT)
            _, err = proc.communicate(timeout=5)
            assert proc.returncode > 0 and '已取消' in err.decode(), err
        finally:
            server.resume.set()
    assert (root / 'interrupted').read_text() == 'saved\n'
    server.waiting.clear()
    server.resume.clear()
    with subprocess.Popen([*args, '-p', 'kill-after-write'], env=env, cwd=root,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
        try:
            assert server.waiting.wait(8), 'no checkpoint before follow-up'
            proc.kill()
            _, err = proc.communicate(timeout=5)
            session = re.search(rb'session ([a-f0-9]+)', err).group(1).decode()
        finally:
            server.resume.set()
    resumed = subprocess.run([*args, '--resume', session, '-p', 'resume-checkpoint'], env=env,
                             cwd=root, capture_output=True, text=True, timeout=10, check=True)
    assert resumed.stdout.strip() == 'RESUMED', resumed
    assert (root / 'checkpoint').read_text() == 'once\n'
    direct = subprocess.run([*args, '--max-read-calls', '0', '-p', 'generate-directly'], env=env,
                            cwd=root, capture_output=True, text=True, timeout=10, check=True)
    assert direct.stdout.strip() == 'BLOCKED', direct
    assert (root / 'direct-output').read_text() == 'generated\n'
    with subprocess.Popen([*args, '-p', 'pipe-after-write', '--output-format', 'stream-json'],
                          env=env, cwd=root, stdout=subprocess.PIPE) as proc:
        try:
            assert server.pipe_ready.wait(8), 'missing follow-up after shell'
            proc.stdout.close()
            server.pipe_closed.set()
            assert proc.wait(timeout=5) == 0
        finally:
            server.pipe_done.set()
    assert (root / 'piped').read_text() == 'saved\n'
    with sqlite3.connect(root / 'store.db') as db:
        for prompt, output in [('interrupt-after-write', 'persisted-output'), ('pipe-after-write', 'pipe-output')]:
            tail = [json.loads(row[0]) for row in db.execute(
                'select data from messages where session_id in (select id from sessions where title=?) order by seq', (prompt,))]
            assert [m['role'] for m in tail] == ['user', 'assistant', 'tool', 'assistant'], tail
            assert tail[0]['content'] == prompt and tail[-1]['content'] == '工具执行后回合中止。', tail
            assert tail[1]['tool_calls'][0]['id'] == tail[2]['tool_call_id'] and output in tail[2]['content']
        history = ''.join(row[0] for row in db.execute('select data from messages'))
        assert 'FINAL_OK' in history and 'lyon_thinking' in history and all(s not in history for s in ['○ Thought for', '● Read', '✓ exit'])


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as directory, http.server.ThreadingHTTPServer(('127.0.0.1', 0), Model) as server:
        server.resume = threading.Event()
        server.waiting = threading.Event()
        server.pipe_ready = threading.Event()
        server.pipe_closed = threading.Event()
        server.pipe_done = threading.Event()
        server.finish = threading.Event()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            run(Path(directory), server)
        finally:
            server.shutdown()
    print('PASS tmux progress, timings, previews, OSC 52, stream-json, SQLite')
