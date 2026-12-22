import http.server
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path


class Chat(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        if self.path != '/v1/chat/completions':
            self.send_error(404)
            return
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.server.requests.append(body)
        if len(self.server.requests) == 1:
            shell = dict(name='shell', arguments=json.dumps({'command': self.server.command}))
            delta = dict(tool_calls=[dict(index=0, id='fixture', type='function', function=shell)])
            reason = 'tool_calls'
        else:
            delta = dict(content='done')
            reason = 'stop'
        event = dict(choices=[dict(index=0, delta=delta, finish_reason=reason)])
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        self.wfile.write(f'data: {json.dumps(event)}\n\ndata: [DONE]\n\n'.encode())

    def log_message(self, *args):
        pass


def run(binary, root, base_url, *args):
    home = root / 'home'
    home.mkdir(parents=True)
    workspace = root / 'workspace'
    workspace.mkdir()
    env = dict(os.environ, HOME=str(home), USERPROFILE=str(home), OPENAI_API_KEY='fake',
               LOCALAPPDATA=str(home), APPDATA=str(home), XDG_CONFIG_HOME=str(home),
               LYON_RUST_NO_UPDATE_CHECK='1', NO_PROXY='127.0.0.1')
    return subprocess.check_output([binary, '-m', 'mock', '--base-url', base_url, *args],
                                   cwd=workspace, env=env, stdin=subprocess.DEVNULL, timeout=30)


def check_shell(binary, root, server, policy):
    server.command = 'echo ran>marker'
    server.requests = []
    run(binary, root, f'http://127.0.0.1:{server.server_port}/v1', '--allow-shell',
        '--api', 'chat', '-p', 'fixture', '--sandbox', policy)
    assert len(server.requests) >= 2, policy
    replies = [m['content'] for m in server.requests[1]['messages']
               if m['role'] == 'tool' and m['tool_call_id'] == 'fixture']
    assert len(replies) == 1, (policy, replies)
    marker = root / 'workspace' / 'marker'
    if policy == 'off':
        assert marker.is_file(), replies
    else:
        assert not marker.exists(), policy
        assert replies[0].startswith('tool error (shell)'), (policy, replies)


def check_inherited_pipes(binary, root, server):
    # A GUI child may hold stdout and stderr open well beyond the launcher lifetime.
    script = root / 'child.py'
    script.write_text('''from pathlib import Path
import os
import time
for _ in range(150):
    if Path("released").exists():
        marker = Path("survived").absolute()
        os.chdir(os.environ["SYSTEMROOT"])
        marker.touch()
        break
    time.sleep(.05)
''')
    server.command = f'start "" /b "{sys.executable}" -I "{script}"'
    server.requests = []
    run(binary, root / 'pipes', f'http://127.0.0.1:{server.server_port}/v1', '--allow-shell',
        '--api', 'chat', '-p', 'fixture', '--sandbox', 'off')
    workspace = root / 'pipes' / 'workspace'
    (workspace / 'released').touch()
    for _ in range(60):
        if (workspace / 'survived').exists():
            return
        time.sleep(.05)
    raise AssertionError('child did not survive Lyon shutdown with inherited pipes')


def main():
    expected = {'darwin': 'seatbelt', 'win32': 'unavailable'}[sys.platform]
    name = 'lyon-rust.exe' if sys.platform == 'win32' else 'lyon-rust'
    binary = Path(__file__).resolve().parents[1] / 'target' / 'debug' / name
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        info = json.loads(run(binary, root, 'http://127.0.0.1:1/v1',
                              '--runtime-info', '--output-format', 'json'))
        assert info['sandbox_backend'] == expected, info['sandbox_backend']
        if sys.platform == 'win32':
            with http.server.HTTPServer(('127.0.0.1', 0), Chat) as server:
                thread = threading.Thread(target=server.serve_forever, daemon=True)
                thread.start()
                try:
                    for policy in ('workspace-write', 'read-only', 'off'):
                        check_shell(binary, root / policy, server, policy)
                    check_inherited_pipes(binary, root, server)
                finally:
                    server.shutdown()
                    thread.join()


if __name__ == '__main__':
    main()
