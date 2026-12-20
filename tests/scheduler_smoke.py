"""Exercise the packaged CLI's delegation and result reuse on each native runner."""
import http.server
import json
import sys
import tempfile
import threading
from pathlib import Path

from sandbox_windows import run


class Chat(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        last = body['messages'][-1]
        self.server.messages.append(last)
        if last['content'] == 'parent':
            args = json.dumps({'tasks': ['inspect one', 'inspect one', 'inspect two']})
            tool = dict(name='delegate', arguments=args)
            delta = dict(tool_calls=[dict(index=0, id='batch', type='function', function=tool)])
            reason = 'tool_calls'
        else:
            delta = dict(content='done' if last['role'] == 'tool' else last['content'])
            reason = 'stop'
        event = dict(choices=[dict(index=0, delta=delta, finish_reason=reason)])
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        self.wfile.write(f'data: {json.dumps(event)}\n\ndata: [DONE]\n\n'.encode())


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(('127.0.0.1', 0), Chat) as server:
        server.messages = []
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            # macOS TMPDIR uses /var -> /private/var; SQLite rejects symlinked HOME paths.
            output = run(Path(sys.argv[1]).resolve(), Path(tmp).resolve(), f'http://127.0.0.1:{server.server_port}/v1',
                         '--api', 'chat', '--agents', '3', '--jobs', '2', '-p', 'parent')
            assert b'done' in output and len(server.messages) == 4, server.messages
            assert json.loads(server.messages[-1]['content']) == ['inspect one', 'inspect one', 'inspect two']
        finally:
            server.shutdown()
            thread.join()
