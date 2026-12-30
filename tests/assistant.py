import fcntl
import http.server
import json
import os
import re
from pathlib import Path
import pty
import select
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time


# The checked checklist row reaches the PTY styled: the dock paints the glyph and
# the task text with separate SGR attributes, so '✓ check-it' never appears
# literally. Match the glyph and text through any run of style codes or spaces.
CHECKED_ROW = re.compile(r'[☑✓](?:\x1b\[[0-9;]*m|\s)+check-it')


class Model(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.server.requests.append(body)
        last = body['messages'][-1]
        prompt = last['content']
        if prompt == 'blocking':
            self.server.started.set()
            self.server.release.wait(10)
        delta = {'content': 'ANSWER_' + prompt}
        reason = 'stop'
        if next(m for m in body['messages'] if m['role'] == 'user')['content'] == 'tool-cycle':
            steps = [('write_file', dict(path='src/sample.rs', content='One\nTwo\nThree\n')),
                     ('edit_file', dict(path='src/sample.rs', edits=[dict(target='Two', replacement='HELLO'),
                                                                   dict(target='Three', replacement='World')])),
                     ('read_file', dict(path='src/sample.rs', start_line=2, end_line=2)),
                     ('find_files', dict(pattern='*.rs')),
                     ('grep_search', dict(query='hello', case_insensitive=True, path='src')),
                     ('shell', dict(command='cat src/sample.rs', timeout_secs=2))]
            index = sum(m['role'] == 'tool' for m in body['messages'])
            if index < len(steps):
                name, args = steps[index]
                delta = dict(tool_calls=[dict(index=0, id=str(index), type='function',
                                              function=dict(name=name, arguments=json.dumps(args)))])
                reason = 'tool_calls'
            else:
                delta = dict(content='cycle-complete')
        elif prompt in ('deny', 'store-probe', 'tasks-probe', 'read-probe', 'recall-probe', 'mcp-probe'):
            name, args = {
                'deny': ('write_file', dict(path='denied', content='bad')),
                'mcp-probe': ('mcp__local__probe', dict(path='example', nested=dict(token='HIDDEN_ARG'))),
                'store-probe': ('remember', dict(note='persistent-note')),
                'read-probe': ('read_file', dict(path='note')),
                'recall-probe': ('recall_memory', dict(query='persistent-note')),
                'tasks-probe': ('update_tasks', dict(tasks=[dict(text='check-it', status='completed')]))
            }[prompt]
            delta = dict(tool_calls=[dict(index=0, id='t', type='function',
                                         function=dict(name=name, arguments=json.dumps(args)))])
            if prompt == 'recall-probe':
                delta['content'] = 'TOOL_PREAMBLE'
            reason = 'tool_calls'
        elif prompt.startswith('Summarize this conversation'):
            delta = dict(content='PRIVATE_COMPACTION')
        if last['role'] == 'tool' and last['content'] == 'Task checklist updated.':
            # The checklist follow-up request ends with the tool result, so its last
            # message is the tool role with that content — not the 'tasks-probe'
            # prompt. Hold the answer until the PTY watcher reports the styled
            # checked row, which makes the dock render deterministic; bounded by the
            # watcher timeout so a missing row still fails the assertion promptly.
            server.tasks_seen.wait(5)
        events = [({'reasoning_content': 'THOUGHT_PROBE'}, None), (delta, reason)]
        data = ''.join('data: ' + json.dumps(dict(choices=[dict(index=0, delta=d, finish_reason=r)]))
                       + '\n\n' for d, r in events) + 'data: [DONE]\n\n'
        try:
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.end_headers()
            self.wfile.write(data.encode())
        except (BrokenPipeError, ConnectionResetError):
            pass

    def log_message(self, *args):
        pass


def tty():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


def plain_approval(binary, server):
    with tempfile.TemporaryDirectory() as tmp:
        env = dict(LYON_RUST_NO_UPDATE_CHECK='1', HOME=tmp, PATH='/usr/bin:/bin', LANG='C.UTF-8', TERM='xterm-256color',
                   NO_COLOR='1', LYON_RUST_MODEL='fixture',
                   LYON_RUST_BASE_URL=f'http://127.0.0.1:{server.server_port}/v1')
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 9, 25, 0, 0))
        proc = subprocess.Popen([binary], stdin=slave, stdout=slave, stderr=slave,
                                cwd=tmp, env=env, preexec_fn=tty)
        output = bytearray()

        def wait(text):
            deadline = time.monotonic() + 5
            start = len(output)
            while text.encode() not in output[start:]:
                assert select.select([master], [], [], max(0, deadline-time.monotonic()))[0], output[-600:]
                output.extend(os.read(master, 65536))

        try:
            wait('› ')
            os.write(master, b'deny\r')
            wait('需要授权')
            assert b'\x1b[?2004h' in output
            os.write(master, b'\x1b[200~a\x1b[201~\x1b[200~y\x1b[201~')
            os.write(master, b'\x1b')
            wait('tool permission denied by user')
            assert not (Path(tmp) / 'denied').exists() and b'\x1b' not in output.replace(b'\x1b[?2004h', b'').replace(b'\x1b[>1u', b'').replace(b'\x1b[>4;2m', b'')
            os.write(master, b'/exit\r')
            assert proc.wait(timeout=4) == 0
            print('PASS NO_COLOR 25x9 Esc denies write')
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            os.close(master)
            os.close(slave)


def check(binary, server, mode):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        base = f'http://127.0.0.1:{server.server_port}/v1'
        env = dict(LYON_RUST_NO_UPDATE_CHECK='1', HOME=tmp, PATH='/usr/bin:/bin', LANG='C.UTF-8', TERM='xterm-256color',
                   LYON_RUST_MODEL='initial', LYON_RUST_BASE_URL=base)
        config = root / '.config/lyon-rust'
        config.mkdir(parents=True)
        profiles = {name: dict(base_url=base, model=name) for name in ['alpha', 'beta']}
        (config / 'profiles.json').write_text(json.dumps(dict(profiles=profiles)))
        (config / 'mcp.json').write_text(json.dumps({'mcpServers': {'fixture': {'url': 'https://example.invalid/SECRET_URL', 'disabled': True}}}))
        skill = root / '.lyon/skills/check'
        skill.mkdir(parents=True)
        (skill / 'SKILL.md').write_text('ok')
        (root / 'other').mkdir()
        (root / 'other/note').write_text('NEW_ROOT')
        subprocess.run(['/usr/bin/git', 'init', '-q'], cwd=root, env=env, check=True)
        subprocess.run(['/usr/bin/git', 'add', 'other/note'], cwd=root, env=env, check=True)

        def run(*args, ok=True):
            result = subprocess.run([binary, *args], env=env, cwd=root, capture_output=True,
                                    text=True, timeout=10)
            assert (result.returncode == 0) == ok, result
            assert 'PRIVATE_COMPACTION' not in result.stdout
            if 'stream-json' in args:
                events = [json.loads(line) for line in result.stdout.splitlines()]
                assert any(e['type'] == 'thinking' and e['text'] == 'THOUGHT_PROBE' for e in events)
                assert all('THOUGHT_PROBE' not in str(e) for e in events if e['type'] != 'thinking')
            else:
                assert 'THOUGHT_PROBE' not in result.stdout
            return result.stdout

        result = json.loads(run('-p', 'first', '--effort', 'max', '--output-format', 'json'))
        assert result['text'] == 'ANSWER_first' and server.requests[-1]['reasoning_effort'] == 'max'
        assert 'tools' not in server.requests[-1]
        run('--dangerously-skip-permissions', '-p', 'permissions')
        assert {'write_file', 'edit_file', 'shell', 'remember'} <= {
            t['function']['name'] for t in server.requests[-1]['tools']}
        assert 'reasoning_effort' not in server.requests[-1]
        events = [json.loads(line) for line in run('-r', result['session'], '-p', 'second',
                  '--output-format', 'stream-json').splitlines()]
        assert events[-1]['session'] == result['session'] and events[-1]['type'] == 'result'
        assert ''.join(e['text'] for e in events[:-1] if e['type'] == 'delta') == 'ANSWER_second'
        assert 'lyon_elapsed_ms' not in str(server.requests[-1])
        for flags in ([], ['--allow-read'], ['--allow-shell']):
            run(*flags, '-p', 'deny', ok=False)
            assert 'write_file' not in str(server.requests[-1].get('tools', []))
            assert not (root / 'denied').exists()
        run('--dangerously-skip-permissions', '--mode', 'plan', '-p', 'deny', ok=False)
        names = {t['function']['name'] for t in server.requests[-1]['tools']}
        assert names == {'read_file', 'view_image', 'list_dir', 'find_files', 'grep_search', 'recall_memory', 'load_skill', 'read_tasks', 'tasks'}
        assert not (root / 'denied').exists()
        run('--allow-write', '-p', 'store-probe')
        assert server.requests[-1]['messages'][-1]['role'] == 'tool'
        assert 'persistent-note' in run('--allow-read', '-p', 'recall-probe')
        for fmt in ['json', 'stream-json']:
            lines = run('--allow-read', '-p', 'recall-probe', '--output-format', fmt).splitlines()
            assert json.loads(lines[-1])['text'] == 'ANSWER_1: persistent-note'
        assert 'remember' not in {t['function']['name'] for t in server.requests[-1]['tools']}
        assert 'ANSWER_second' in run('--resume', result['session'])
        assert run('--dangerously-skip-permissions', '-p', 'tool-cycle').strip() == 'cycle-complete'
        replies = [m['content'] for m in server.requests[-1]['messages'] if m['role'] == 'tool']
        assert '2' in replies[2] and 'HELLO' in replies[2] and 'World' not in replies[2]
        assert 'src/sample.rs' in replies[3] and 'src/sample.rs:2: HELLO' in replies[4]
        assert json.loads(replies[5])['stdout'] == 'One\nHELLO\nWorld\n'
        cycle = [json.loads(line) for line in run('--dangerously-skip-permissions', '-p', 'tool-cycle',
                                                  '--output-format', 'stream-json').splitlines()]
        ends = {e['name']: e for e in cycle if e['type'] == 'tool_end'}
        assert all(e['ok'] and e['elapsed_ms'] >= 0 for e in ends.values()), ends
        assert 'bytes' in ends['write_file']['summary'] and 'edit_file' in ends
        assert '1 file' in ends['find_files']['summary']
        assert ends['grep_search']['preview'] == ['src/sample.rs:2: HELLO']
        assert ends['shell']['preview'] == ['One', 'HELLO', 'World']

        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 36, 140, 0, 0))
        proc = subprocess.Popen([binary, *mode, '--allow-write'], stdin=slave, stdout=slave,
                                stderr=slave, cwd=root, env=env, preexec_fn=tty)
        server.started.clear()
        server.release.clear()

        def send(keys, expected, seen=None):
            os.write(master, keys.encode())
            data = bytearray()
            deadline = time.monotonic() + 5
            def received():
                if expected is not None:
                    return expected.encode() in data
                running = data.find('Ctrl+C 取消'.encode())
                return running >= 0 and '就绪'.encode() in data[running:]

            while not received():
                if not select.select([master], [], [], max(0, deadline - time.monotonic()))[0]:
                    raise AssertionError((keys, expected, data[-1200:].decode(errors='replace')))
                data.extend(os.read(master, 65536))
                if seen is not None and CHECKED_ROW.search(data.decode(errors='replace')):
                    seen.set()
            for hidden in (b'SECRET_URL', b'HIDDEN_ARG', b'PRIVATE_COMPACTION', '任务完成。'.encode()):
                assert hidden not in data
            return data.decode(errors='replace')

        try:
            send('', '› ')
            send('/connect\r', 'OpenAI')
            send('\x1b', '就绪')
            # Legacy setting still accepts the unified layout.
            send('/copy-mode off\r', '完整复制排版：开')
            def startup_model(*args):
                clean = {k: v for k, v in env.items() if k not in ('LYON_RUST_MODEL', 'LYON_RUST_BASE_URL')}
                output = subprocess.check_output([binary, '--runtime-info', *args], env=clean, cwd=root, timeout=10)
                return json.loads(output)['model']
            send('/models\r', 'alpha')
            send('\x1b[B\r', '选择思考强度')
            send('\r', '就绪')
            assert startup_model() == 'beta'
            send('/connect alpha\r', '已选择 alpha')
            assert startup_model() == 'alpha'
            send('/model alpha/alternate\r', '已选择 alternate')
            assert startup_model('-m', 'beta') == 'beta'
            assert startup_model() == 'alternate'
            send('/models beta\r', '已选择 beta')
            assert startup_model() == 'beta'
            send('/models\r', 'alpha')
            send('\x1b', '就绪')
            send('/new ORIGINAL\r', '新会话：')
            send('/rename UNIQUE_TITLE\r', '已重命名')
            send('/sessions\r', 'UNIQUE_TITLE')
            send('/continue\r', '当前已在会话')
            send('/effort high\r', 'effort high ·')
            send('/mode plan\r', 'mode plan ·')
            send('/remember forbidden\r', 'plan 模式禁止修改记忆')
            send('/forget persistent-note\r', 'plan 模式禁止修改记忆')
            send('/thinking off\r', 'thinking off ·')
            out = send('probe\r', None)
            assert 'THOUGHT_PROBE' not in out and '▸ 思考 · ' in out and 'ANSWER_probe' in out
            req = server.requests[-1]
            assert req['model'] == 'beta' and req['reasoning_effort'] == 'high'
            saved = json.loads((config / 'profiles.json').read_text())['profiles']['beta']
            assert saved['model_efforts']['beta'] == 'high' and 'effort' not in saved, saved
            assert req['messages'][0]['role'] == 'system'
            send('/thinking on\r', 'thinking on ·')
            assert 'THOUGHT_PROBE' in send('visible\r', None)
            send('/mode accept-edits\r', 'mode accept-edits ·')
            send('/thinking off\r', 'thinking off ·')
            send('/agents 3\r', '子任务上限 3')
            send('/status\r', 'write allow')
            send('/context\r', '阈值')
            send('\x1b', '就绪')
            send('/stats\r', '已记录耗时')
            send('/usage\r', 'tokens')
            send('/cost\r', '无计费单价')
            send('/permissions\r', 'Permission Config Editor')
            send('\x1b', '就绪')
            send('/pwd\r', tmp)
            send('/help memory\r', '/memory')
            send('/diff\r', 'A  other/note')
            send('\x1b', '就绪')
            send('/fork COPY_TITLE\r', '已分叉')
            send('/undo\r', '已撤销')
            assert 'ANSWER_visible' not in run('-c') and 'ANSWER_probe' in run('-c')
            send('/redo\r', '已重做')
            assert 'ANSWER_visible' in run('-c')
            send('/timeline\r', 'ANSWER_probe')
            send('/resume\r', 'COPY_TITLE')
            send('UNIQUE', 'UNIQUE_TITLE')
            send('\r', '已恢复')
            send('/memory\r', 'persistent-note')
            send('/remember unique-note\r', '已记住')
            send('/memory\r', 'unique-note')
            send('/forget unique-note\r', '已删除 1 条记忆')
            assert 'unique-note' not in send('/memory\r', 'persistent-note')
            send('/mcps\r', 'fixture')
            send('\x1b', '就绪')
            send('/skills\r', '选择技能')
            send('\r', '/check ')
            send('\x15', '› ')
            send('/btw aside\r', None)
            system, user = server.requests[-1]['messages']
            assert system['role'] == 'system' and 'check' in system['content']
            assert user == dict(role='user', content='aside')
            send('/goal goal-probe\r', None)
            goal = server.requests[-1]['messages'][-1]['content']
            assert 'goal-probe' in goal and goal != 'goal-probe'
            send('/plan temporary\r', None)
            assert 'write_file' not in str(server.requests[-1]['tools'])
            send('blocking\r', 'Ctrl+C 取消')
            assert server.started.wait(3)
            send('/review\r', '排队 1')
            (root / 'other/note').write_text('UPDATED_AFTER_QUEUE')
            send('\x03', None)
            server.release.set()
            assert '+UPDATED_AFTER_QUEUE' in server.requests[-1]['messages'][-1]['content']
            assert '+NEW_ROOT' in server.requests[-1]['messages'][-1]['content']
            assert 'write_file' not in str(server.requests[-1]['tools'])
            (root / '.gitattributes').write_text('other/note filter=local\n')
            (root / 'other/note').write_text('NEW_ROOT changed')
            subprocess.run(['/usr/bin/git', 'config', 'filter.local.clean',
                            '/usr/bin/touch unexpected; /usr/bin/cat'], cwd=root, env=env, check=True)
            send('/diff\r', '无法安全读取差异')
            assert not (root / 'unexpected').exists()
            server.tasks_seen.clear()
            tasks_out = send('tasks-probe\r', None, server.tasks_seen)
            plain = re.sub(r'\x1b\[[0-9;]*m', '', tasks_out)
            assert ('☑ check-it' in plain or '✓ check-it' in plain), tasks_out[-800:]
            send('/tasks\r', '☑ check-it')
            send('\x1b', '就绪')
            server.started.clear()
            server.release.clear()
            send('blocking\r', 'Ctrl+C 取消')
            assert server.started.wait(3)
            send('/later discarded\r', '排队 1')
            send('/queue\r', 'discarded')
            send('/queue clear\r', '已清空排队（1 项）')
            send('/later queued\r', '排队 1')
            assert 'ANSWER_queued' in send('\x03', None)
            server.release.set()
            send('/compact\r', None)
            send('/export out/chat.md\r', '已导出')
            text = (root / 'out/chat.md').read_text()
            assert 'ANSWER_queued' in text and 'ANSWER_probe' in text
            # A turn cancelled before any reply keeps its prompt beside the marker; a side
            # question, a queued prompt that never ran and the compaction summary stay out.
            assert all(x not in text for x in ['aside', 'discarded', 'PRIVATE_COMPACTION'])
            assert '## user\n\nblocking\n\n## assistant\n\n[已取消]' in text, text
            send('/cd other\r', '工作目录：')
            send('/read note\r', 'NEW_ROOT')
            send('/verbose\r', '工具详情：展开')
            out = send('read-probe\r', None)
            assert all(x in re.sub(r'\x1b\[[0-9;]*m', '', out) for x in ('● Read note', '  Read note', '[ ✓ ·', 'ANSWER_1: NEW_ROOT')), out[-1200:]
            out = send('recall-probe\r', None)
            assert 'ANSWER_1: persistent-note' not in out and '  Recall memory' in out and '[ ✓ ·' in out
            mock = root / 'mock.py'
            mock.write_text('''import json, sys, subprocess, time
from pathlib import Path
for line in sys.stdin:
    request = json.loads(line)
    method = request['method']
    if method == 'notifications/initialized':
        continue
    if method == 'initialize':
        result = dict(protocolVersion=request['params']['protocolVersion'], capabilities={'tools':{}}, serverInfo={'name':'local','version':'1'})
    elif method == 'tools/list':
        result = {'tools':[{'name':'probe','description':'approval probe','inputSchema':{'type':'object','properties':{}}}]}
    elif method == 'tools/call':
        if Path(__file__).with_suffix('.block').exists():
            child = subprocess.Popen(['/usr/bin/sleep', '30'])
            Path(__file__).with_suffix('.pid').write_text(str(child.pid))
            time.sleep(30)
        Path(__file__).with_suffix('.called').touch()
        result = {'content':[{'type':'text','text':'approved-result'}]}
    print(json.dumps(dict(jsonrpc='2.0', id=request['id'], result=result)), flush=True)
''')
            (config / 'mcp.json').write_text(json.dumps({'mcpServers': {
                'local': {'command': '/usr/bin/python3', 'args': [str(mock)]}}}))
            send('/mcps\r', '1 工具')
            send('\r', 'mcp__local__probe')
            send('\x1b', 'enter Actions')
            send('\x1b', '就绪')
            run('-p', 'mcp-probe', ok=False)
            assert 'tools' not in server.requests[-1]
            run('--dangerously-skip-permissions', '--mode', 'plan', '-p', 'mcp-probe', ok=False)
            assert 'mcp__local__probe' not in str(server.requests[-1]['tools'])
            assert not mock.with_suffix('.called').exists()
            details = send('mcp-probe\r', 'example')
            assert '需要授权：mcp__local__probe' in details and '[redacted]' in details
            send('n', 'tool permission denied by user')
            assert not mock.with_suffix('.called').exists()
            send('mcp-probe\r', '需要授权：mcp__local__probe')
            send('y', 'approved-result')
            assert mock.with_suffix('.called').exists()
            if mode:
                os.write(master, b'/q\r')
                assert proc.wait(timeout=4) == 0
            else:
                mock.with_suffix('.block').touch()
                for live in (True, False):
                    if live:
                        current = proc
                        send('mcp-probe\r', '需要授权：mcp__local__probe')
                        os.write(master, b'y')
                    else:
                        current = subprocess.Popen([binary, '-p', 'mcp-probe', '--dangerously-skip-permissions'],
                                                   cwd=root, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                    try:
                        pidfile = mock.with_suffix('.pid')
                        deadline = time.monotonic() + 5
                        while not pidfile.exists() or not pidfile.stat().st_size:
                            assert time.monotonic() < deadline
                            time.sleep(0.02)
                        child = Path('/proc') / pidfile.read_text() / 'stat'
                        pidfile.unlink()
                        current.terminate()
                        assert current.wait(timeout=4) == 1
                        while child.exists():
                            try:
                                if child.read_text().split()[2] == 'Z':
                                    break
                            except FileNotFoundError:
                                break
                            assert time.monotonic() < deadline, 'MCP child outlived SIGTERM'
                            time.sleep(0.02)
                    finally:
                        if current.poll() is None:
                            current.kill()
                            current.wait()
                print('PASS live and -p SIGTERM cleanup during MCP call')
            assert 'UNIQUE_TITLE' in run('--list') and 'COPY_TITLE' in run('--list')
            print('PASS', mode or 'alternate', 'CLI JSON, SSE, permissions, selectors, history, memory, queue, workspace')
        finally:
            server.release.set()
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            os.close(master)
            os.close(slave)


with http.server.ThreadingHTTPServer(('127.0.0.1', 0), Model) as server:
    server.requests = []
    server.started = threading.Event()
    server.release = threading.Event()
    server.tasks_seen = threading.Event()
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        plain_approval(Path(sys.argv[1]).resolve(), server)
        for mode in ([], ['inline']):
            check(Path(sys.argv[1]).resolve(), server, mode)
    finally:
        server.shutdown()
