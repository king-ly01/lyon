import http.server
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import threading

binary = Path(sys.argv[1]).resolve()
KEY = 'sk-fixture-secret'


class Model(http.server.BaseHTTPRequestHandler):
    """Answers every request with the next scripted assistant message."""

    def do_POST(self):
        self.server.requests.append((self.headers.get('Authorization'),
                                     json.loads(self.rfile.read(int(self.headers['Content-Length'])))))
        message = server.script.pop(0) if server.script else dict(role='assistant', content='done')
        body = json.dumps(dict(choices=[dict(index=0, message=message, finish_reason='stop')]))
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body.encode())

    def log_message(self, *args):
        pass


def tool(name, args, id='call'):
    return dict(role='assistant', content=None, tool_calls=[
        dict(id=id, type='function', function=dict(name=name, arguments=json.dumps(args)))])


def outputs(body):
    return [message['content'] for message in body['messages'] if message['role'] == 'tool']


with tempfile.TemporaryDirectory() as tmp, http.server.HTTPServer(('127.0.0.1', 0), Model) as server:
    server.requests, server.script = [], []
    threading.Thread(target=server.serve_forever, daemon=True).start()
    home = Path(tmp)
    root, extra = home / 'work', home / 'work' / 'extra'
    config, data = home / 'xdg-config', home / 'xdg-data'
    for directory in (root, extra, config, data):
        directory.mkdir(parents=True)
    (extra / 'notes.txt').write_text('extra notes')
    (root / 'secret').write_text('SECRET')
    (root / 'link').symlink_to(extra)
    hooks = config / 'lyon-rust/hooks.json'
    agents = config / 'lyon-rust/agents'
    marker, posted, seen = home / 'marker', home / 'posted', home / 'seen.txt'
    # The key is live in the process: the model must see it, hooks must not.
    env = dict(HOME=tmp, XDG_CONFIG_HOME=str(config), XDG_DATA_HOME=str(data), PATH='/usr/bin:/bin',
               LYON_RUST_BASE_URL=f'http://127.0.0.1:{server.server_port}/v1', LYON_RUST_MODEL='test',
               LYON_RUST_API_KEY=KEY)

    def run(*args, ok=True):
        p = subprocess.run([binary, *args], env=env, cwd=root, capture_output=True, text=True, timeout=8)
        assert 'SECRET' not in p.stdout + p.stderr, p.stdout + p.stderr
        assert KEY not in p.stdout + p.stderr, p.stdout + p.stderr
        assert (p.returncode == 0) == ok, (p.returncode, p.stderr)
        if server.requests:
            assert server.requests[0][0] == f'Bearer {KEY}', 'the key is live in the process'
        return p

    def take(count):
        """The bodies of the `count` requests made so far, no more and no fewer."""
        assert len(server.requests) == count, len(server.requests)
        bodies = [body for _, body in server.requests]
        server.requests.clear()
        return bodies

    # --add-dir: the alias and the absolute prefix reach the added directory, traversal does not.
    server.script = [tool('read_file', dict(path='@extra/notes.txt'), 'a'),
                     tool('read_file', dict(path='@extra/../secret'), 'b')]
    p = run('-p', 'read the notes', '--add-dir', 'extra')
    assert 'done' in p.stdout
    first, second, third = take(3)
    hint = '\nhint: path is outside workspace; do not retry via shell, ask user to run /add-dir <dir>'
    assert outputs(third) == ['1: extra notes\n', 'tool error (read_file): path must be relative and cannot traverse parents' + hint]
    assert 'tools' in first, 'an added directory brings read access along'
    assert first['messages'][-1] == dict(role='user', content='read the notes') and first['messages'][0]['role'] == 'system'
    assert outputs(second) == ['1: extra notes\n'], second
    assert not server.requests
    server.script = [tool('read_file', dict(path='@extra/notes.txt'), 'a'),
                     tool('read_file', dict(path=str(extra.resolve() / 'notes.txt')), 'b')]
    assert 'done' in run('-p', 'read twice', '--add-dir', str(extra)).stdout
    assert [outputs(body) for body in take(3)[1:]] == [['1: extra notes\n'], ['1: extra notes\n', '1: extra notes\n']]
    server.script = [tool('read_file', dict(path='@extra/../secret'), 'a')]
    p = run('-p', 'traverse', '--add-dir', 'extra')
    assert 'done' in p.stdout and not (extra / 'notes.txt').is_symlink()
    assert outputs(take(2)[1]) == ['tool error (read_file): path must be relative and cannot traverse parents' + hint]
    # A symlinked target, a file, and a duplicate are refused at startup.
    for target, message in (('link', '附加目录不能是符号链接'), ('secret', '附加目录不存在或不是目录')):
        p = run('-p', 'x', '--add-dir', target, ok=False)
        assert message in p.stderr and not server.requests, p.stderr
    p = run('-p', 'x', '--add-dir', 'extra', '--add-dir', str(extra.resolve()), ok=False)
    assert '目录已在工作区中' in p.stderr and not server.requests, p.stderr
    p = run('--batch', 'tasks', '--workspaces', 'w', '--add-dir', 'extra', ok=False)
    assert p.returncode != 0 and 'add-dir' in p.stderr and not server.requests, p.stderr
    print('PASS --add-dir alias, absolute prefix, traversal refusal, symlink/duplicate/conflict refusal')

    # hooks.json: a failing pre_tool hook blocks the tool and its stderr reaches the model; the
    # hook receives the call on stdin and none of the process environment; post_tool follows
    # reads. (A key inside the arguments cannot be staged here: the model is refused when it
    # echoes the key, so the redaction of stdin is covered by the unit tests instead.)
    hooks.parent.mkdir()
    hooks.write_text(json.dumps({
        'pre_tool': [{'tool': 'shell', 'command': f"env > '{seen}'; cat > '{seen}.stdin'; "
                                                  "echo 'shell blocked by policy' >&2; exit 2"}],
        'post_tool': [{'tool': 'read_file', 'command': f"touch '{posted}'"}],
    }))
    command = f"touch '{marker}'"
    server.script = [tool('shell', dict(command=command), 's'),
                     tool('read_file', dict(path='extra/notes.txt'), 'r')]
    assert 'done' in run('-p', 'run it', '--allow-read', '--allow-shell').stdout
    second, third = take(3)[1:]
    assert outputs(second) == ['pre_tool hook blocked shell: shell blocked by policy'], second
    assert outputs(third) == ['pre_tool hook blocked shell: shell blocked by policy', '1: extra notes\n'], third
    assert not marker.exists() and posted.exists(), 'blocked shell never ran, post_tool hook did'
    lines = sorted(line for line in seen.read_text().splitlines() if not line.startswith('PWD='))
    assert lines == ['LYON_HOOK_EVENT=pre_tool', 'LYON_HOOK_TOOL=shell', 'PATH=/usr/bin:/bin'], lines
    assert json.loads(seen.with_name('seen.txt.stdin').read_text()) == dict(command=command)
    hooks.unlink()
    posted.unlink()
    # A symlinked, hardlinked or invalid hooks.json stops startup before any request.
    real = config / 'lyon-rust/real.json'
    real.write_text('{}')
    hooks.symlink_to(real)
    p = run('-p', 'x', ok=False)
    assert 'hooks 配置必须是单链接的常规文件' in p.stderr and not server.requests, p.stderr
    hooks.unlink()
    hooks.write_text('{"pre_tool": [{"tool": "shell"}]}')
    p = run('-p', 'x', ok=False)
    assert 'hooks 配置无效：pre_tool[0] command 必须是字符串' in p.stderr and not server.requests, p.stderr
    hooks.unlink()
    real.unlink()
    print('PASS hooks.json pre_tool blocking with clean environment and stdin, post_tool, refusal of links')

    # Custom agents: the global definition's body and effort reach the model, a project file
    # overrides it, and without --agent nothing of it is sent.
    agents.mkdir()
    (agents / 'reviewer.md').write_text('---\ndescription: 审查代码\neffort: high\n---\nGLOBAL REVIEWER BODY\n')
    run('-p', 'check', '--agent', 'reviewer')
    body = take(1)[0]
    system = body['messages'][0]
    assert system['role'] == 'system' and body['reasoning_effort'] == 'high', body
    for text in ('You are acting as the custom agent "reviewer".', '审查代码', 'GLOBAL REVIEWER BODY'):
        assert text in system['content'], system
    (root / '.lyon/agents').mkdir(parents=True)
    (config / 'lyon-rust/trusted.json').write_text(json.dumps([str(root.resolve())]))
    (root / '.lyon/agents/reviewer.md').write_text('---\neffort: low\n---\nPROJECT REVIEWER BODY\n')
    run('-p', 'check', '--agent', 'reviewer')
    body = take(1)[0]
    assert 'PROJECT REVIEWER BODY' in body['messages'][0]['content'] and body['reasoning_effort'] == 'low', body
    assert 'GLOBAL REVIEWER BODY' not in json.dumps(body)
    run('-p', 'check')
    body = take(1)[0]
    assert 'reasoning_effort' not in body and 'REVIEWER BODY' not in json.dumps(body), body
    p = run('-p', 'check', '--agent', 'nope', ok=False)
    assert '未找到自定义 Agent：nope（可用：reviewer）' in p.stderr and not server.requests, p.stderr
    (agents / 'broken.md').write_text('---\nmodel: no-such-profile\n---\nbody\n')
    p = run('-p', 'check', '--agent', 'broken', ok=False)
    assert '自定义 Agent broken 的模型 no-such-profile' in p.stderr and not server.requests, p.stderr
    p = run('-p', 'check', '--agent', 'nope', ok=False)
    assert '（可用：broken, reviewer）' in p.stderr, p.stderr
    print('PASS --agent system prompt and effort, project override, unknown agent and model refusal')
    server.shutdown()
