"""Linux: real background Lyon -> nested Lyon -> shell with local SSE fixture."""
import http.server
import json
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import threading


class Model(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        messages = json.loads(self.rfile.read(int(self.headers['Content-Length'])))['messages']
        prompt = next(m['content'] for m in messages if m['role'] == 'user')
        results = [m['content'] for m in messages if m['role'] == 'tool']
        if not results and prompt == 'outer':
            name, args = 'background_run', dict(command=inner)
        elif not results:
            name, args = 'shell', dict(command='printf nested-ok > proof')
        elif prompt == 'outer' and len(results) == 1:
            name, args = 'manage_task', dict(action='wait', task_id=json.loads(results[0])['task_id'])
        else:
            name = None
            outcomes[prompt] = results[-1]
        delta = dict(content='done')
        if name:
            delta = dict(tool_calls=[dict(index=0, id=str(len(results)), type='function',
                                         function=dict(name=name, arguments=json.dumps(args)))])
        event = dict(choices=[dict(index=0, delta=delta, finish_reason='tool_calls' if name else 'stop')])
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        self.wfile.write(f'data: {json.dumps(event)}\n\ndata: [DONE]\n\n'.encode())


if __name__ == '__main__':
    outcomes = {}
    binary = str(Path(sys.argv[1]).resolve())
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(('127.0.0.1', 0), Model) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        env = dict(HOME=tmp, PATH='/usr/bin:/bin', LANG='C.UTF-8', LYON_RUST_MODEL='fixture',
                   LYON_RUST_NO_UPDATE_CHECK='1', LYON_RUST_BASE_URL=f'http://127.0.0.1:{server.server_port}/v1')
        cli = [binary, '--allow-shell', '-p']
        inner = shlex.join(['env', *(f'{k}={v}' for k, v in env.items()), *cli, 'inner'])
        subprocess.run([*cli, 'outer'], cwd=tmp, env=env, timeout=20, check=True)
        print(outcomes)
        assert json.loads(outcomes['outer'])['exit_code'] == 0
        assert (Path(tmp) / 'proof').read_text() == 'nested-ok'
