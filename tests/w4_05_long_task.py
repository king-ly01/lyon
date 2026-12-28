"""ECO-09 offline long-task acceptance: loopback scripted models + real tmux PTY.

Run: python3 -I tests/w4_05_long_task.py /absolute/path/to/lyon-rust
Two fixed projects (parametric mesh, multi-file Python) run through model A->B
handoff, forced compaction with a summary HTTP 500, process exit, interrupted
turn, same-session resume and completion.  Artifacts are parsed independently.
"""
import hashlib
import http.server
import json
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile
import threading
import time

BINARY = str(Path(sys.argv[1]).resolve())
MESH_SCRIPT = r'''import sys
x,y,z = map(int, sys.argv[1:4])
v=[(a*x,b*y,c*z) for a in (0,1) for b in (0,1) for c in (0,1)]
f=[(0,1,3),(0,3,2),(4,6,7),(4,7,5),(0,4,5),(0,5,1),(2,3,7),(2,7,6),(0,2,6),(0,6,4),(1,5,7),(1,7,3)]
with open("mesh.obj","w") as o:
    for p in v: o.write("v %d %d %d\n" % p)
    for a,b,c in f: o.write("f %d %d %d\n" % (a+1,b+1,c+1))
def proj(points):
    return " ".join("%d,%d" % (p[0]*20+20, p[1]*20+20) for p in points)
with open("views.svg","w") as o:
    o.write('<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 160 160">')
    o.write('<g id="front"><polygon points="%s"/></g>' % proj([p for p in v if p[2]==0]))
    o.write('<g id="side"><polygon points="%s"/></g>' % proj([p for p in v if p[0]==0]))
    o.write('</svg>')
'''
LIB = "def add(a, b):\n    return a + b\n\ndef mul(a, b):\n    return a * b\n"
TEST = "import unittest, lib\nclass T(unittest.TestCase):\n    def test_values(self):\n        self.assertEqual(lib.add(2, 3), 5)\n        self.assertEqual(lib.mul(4, 5), 20)\nif __name__ == '__main__': unittest.main()\n"


class Model(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        with self.server.lock:
            self.server.requests.append(body)
            num = len(self.server.requests)
        tools = body.get('tools') or []
        msgs = body.get('messages', [])
        if not tools:
            with self.server.lock:
                fail = self.server.fail_summary > 0
                if fail:
                    self.server.fail_summary -= 1
            if fail:
                self.server.summary_500 += 1
                self.send_response(500)
                self.end_headers()
                self.wfile.write(b'summary boom')
                return
            self.server.summaries += 1
            return self.reply_text('SUMMARY_COMPACT_OK')
        user = next((m.get('content', '') for m in reversed(msgs) if m.get('role') == 'user'), '')
        last = msgs[-1] if msgs else {}
        prev = msgs[-2] if len(msgs) >= 2 else {}
        if self.server.pause_request == num:
            self.server.paused.set()
            assert self.server.resume.wait(10), 'test did not release paused model request'
        if user == 'INTERRUPT' and last.get('role') == 'user':
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.end_headers()
            self.wfile.write(('data: ' + json.dumps({'choices': [{'index': 0, 'delta': {'content': 'PARTIAL'}, 'finish_reason': None}]}) + '\n\n').encode())
            self.wfile.flush()
            self.server.partial.set()
            self.server.resume.wait(10)
            return
        if last.get('role') == 'user':
            if user == 'MESH':
                return self.tool_call('w1', 'write_file', {'path': 'mesh/build_mesh.py', 'content': MESH_SCRIPT})
            if user == 'CODE':
                return self.tool_call('c1', 'write_file', {'path': 'code/lib.py', 'content': LIB})
            if user == 'RESUME':
                return self.reply_text('RESUMED_DONE')
            return self.reply_text('SIMPLE_DONE')
        # A tool result must retain its assistant tool call in the same request.
        if last.get('role') == 'tool':
            assert prev.get('role') == 'assistant' and prev.get('tool_calls'), 'orphan tool result in request %d' % num
            call = prev['tool_calls'][0]['function']['name']
            if call == 'write_file':
                path = json.loads(prev['tool_calls'][0]['function']['arguments'])['path']
                if path.endswith('build_mesh.py'):
                    return self.tool_call('m2', 'shell', {'command': 'cd mesh && python3 build_mesh.py 1 2 3 && python3 -c "print(\'BLOB\'*900)"'})
                if path == 'code/lib.py':
                    return self.tool_call('c2', 'write_file', {'path': 'code/test_lib.py', 'content': TEST})
                if path == 'code/test_lib.py':
                    return self.tool_call('c3', 'shell', {'command': 'cd code && python3 -m unittest -q'})
            if call == 'shell':
                if prev['tool_calls'][0]['function']['arguments'].find('unittest') >= 0:
                    return self.reply_text('CODE_DONE')
                return self.reply_text('MESH_DONE')
        return self.reply_text('CONTINUED')

    def tool_call(self, ident, name, args):
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        ev = {'choices': [{'index': 0, 'delta': {'tool_calls': [{'index': 0, 'id': ident, 'type': 'function',
              'function': {'name': name, 'arguments': json.dumps(args)}}]}, 'finish_reason': 'tool_calls'}]}
        self.wfile.write(('data: ' + json.dumps(ev) + '\n\n').encode())
        self.wfile.write(b'data: [DONE]\n\n')
        self.wfile.flush()

    def reply_text(self, text):
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        for delta, reason in ((text, 'stop'),):
            ev = {'choices': [{'index': 0, 'delta': {'content': delta}, 'finish_reason': reason}]}
            self.wfile.write(('data: ' + json.dumps(ev) + '\n\n').encode())
        self.wfile.write(b'data: [DONE]\n\n')
        self.wfile.flush()


class Pane:
    def __init__(self, root, base):
        self.root = root
        self.env = dict(HOME=str(root), PATH='/usr/bin:/bin', LANG='C.UTF-8', TERM='xterm-256color',
                        LYON_RUST_NO_UPDATE_CHECK='1', LYON_NO_TELEMETRY='1',
                        XDG_CONFIG_HOME=str(root / '.config'), XDG_DATA_HOME=str(root / 'data'),
                        XDG_CACHE_HOME=str(root / 'cache'), LYON_RUST_MODEL='alpha', LYON_RUST_BASE_URL=base,
                        LYON_RUST_STORE=str(root / 'store.db'))
        cfg = root / '.config/lyon-rust'
        cfg.mkdir(parents=True, exist_ok=True)
        (cfg / 'profiles.json').write_text(json.dumps({'profiles': {
            'alpha': {'base_url': base, 'model': 'alpha'}, 'beta': {'base_url': base, 'model': 'beta'}}}))
        (root / 'seed.txt').write_text('UNTOUCHED_SENTINEL\n')

    def tm(self, *args, check=True):
        return subprocess.run(['tmux', '-S', str(self.root / 'sock'), '-f', '/dev/null', *args],
                              env=self.env, cwd=self.root, text=True, capture_output=True, check=check, timeout=8).stdout

    def start(self):
        self.tm('new-session', '-d', shlex.join([
            'env', *(f'{k}={v}' for k, v in self.env.items()), BINARY,
            '--compact-bytes', '700', '--allow-write', '--allow-shell', '--copy-mode', 'classic', 'alternate']))
        self.tm('resize-window', '-x', '120', '-y', '40')
        self.wait('›')
        return self

    def stop(self):
        self.tm('kill-server', check=False)

    def frame(self):
        return self.tm('capture-pane', '-p')

    def wait(self, *need, absent=(), timeout=10):
        end = time.monotonic() + timeout
        frame = ''
        while time.monotonic() < end:
            frame = self.frame()
            if all(x in frame for x in need) and not any(x in frame for x in absent):
                return frame
            time.sleep(.04)
        raise AssertionError((need, frame))

    def send(self, *keys):
        self.tm('send-keys', *keys, 'Enter')

    def wait_idle(self, *need, timeout=12):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            frame = self.frame()
            if all(x in frame for x in need) and '就绪' in frame and '回复中' not in frame:
                return frame
            time.sleep(.05)
        raise AssertionError((need, frame))


def hash_file(p):
    return hashlib.sha256(p.read_bytes()).hexdigest()


def check_mesh(root):
    obj = root / 'mesh/mesh.obj'
    verts, faces = [], []
    for line in obj.read_text().splitlines():
        bits = line.split()
        if bits and bits[0] == 'v': verts.append(tuple(map(int, bits[1:4])))
        if bits and bits[0] == 'f': faces.append(tuple(int(x) - 1 for x in bits[1:4]))
    assert len(verts) == 8 and len(faces) == 12, (len(verts), len(faces))
    dims = tuple(max(p[i] for p in verts) - min(p[i] for p in verts) for i in range(3))
    assert dims == (1, 2, 3), dims
    edges = {}
    for a, b, c in faces:
        for u, v in ((a, b), (b, c), (c, a)):
            e = tuple(sorted((u, v)))
            edges[e] = edges.get(e, 0) + 1
    assert len(edges) == 18 and set(edges.values()) == {2}, edges
    svg = (root / 'mesh/views.svg').read_text()
    assert svg.startswith('<svg') and svg.endswith('</svg>'), svg
    assert len(re.findall(r'<polygon points="[0-9, ]+"/>', svg)) == 2
    assert '<g id="front">' in svg and '<g id="side">' in svg


def check_code(root, hashes):
    lib = root / 'code/lib.py'
    test = root / 'code/test_lib.py'
    assert "def add(a, b)" in lib.read_text() and "def mul(a, b)" in lib.read_text()
    assert 'unittest' in test.read_text()
    out = subprocess.run([sys.executable, '-m', 'unittest', '-q'], cwd=root / 'code', text=True, capture_output=True)
    assert out.returncode == 0, out.stderr
    assert subprocess.run([sys.executable, '-c', 'import sys; sys.path.insert(0,"code"); import lib; assert lib.add(2,3)==5 and lib.mul(4,5)==20'], cwd=root).returncode == 0
    for path, digest in hashes.items():
        assert hash_file(path) == digest, path
    assert (root / 'seed.txt').read_text() == 'UNTOUCHED_SENTINEL\n'


def check_groups(requests):
    for i, req in enumerate(requests, 1):
        msgs = req.get('messages', [])
        for j, m in enumerate(msgs):
            if m.get('role') == 'tool':
                assert j > 0 and msgs[j-1].get('role') == 'assistant' and msgs[j-1].get('tool_calls'), (i, j)


def main():
    with tempfile.TemporaryDirectory(prefix='lyon-w4-05-') as tmp, \
            http.server.ThreadingHTTPServer(('127.0.0.1', 0), Model) as server:
        root = Path(tmp)
        server.requests = []
        server.summary_500 = server.summaries = 0
        server.fail_summary = 1
        server.pause_request = None
        server.paused = threading.Event()
        server.partial = threading.Event()
        server.resume = threading.Event()
        server.lock = threading.Lock()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        pane = Pane(root, f'http://127.0.0.1:{server.server_port}/v1').start()
        try:
            # A->B handoff at the next request boundary: pause request #2, switch while
            # request #1's tool group is live, then require B on the following request.
            server.pause_request = 2
            pane.send('MESH')
            assert server.paused.wait(10), ('model never reached request #2', [r.get('model') for r in server.requests], pane.frame())
            pane.send('/models beta')
            pane.wait('已选择 beta')
            assert '已切换模型' in pane.frame(), pane.frame()
            server.resume.set()
            pane.wait_idle('MESH_DONE', timeout=20)
            meshes = [r for r in server.requests if r.get('model') == 'alpha']
            betas = [r for r in server.requests if r.get('model') == 'beta']
            assert meshes and betas, [r.get('model') for r in server.requests]
            assert server.requests[0]['model'] == 'alpha' and server.requests[1]['model'] == 'alpha'
            calls = [r for r in server.requests if r.get('tools')]
            assert calls[2]['model'] == 'beta', [(r.get('model'), bool(r.get('tools')), r.get('messages', [{}])[-1].get('role')) for r in server.requests]
            assert server.summary_500 >= 1, 'automatic compaction summary HTTP 500 was not exercised'
            check_mesh(root)
            # Explicit compaction with an injected summary 500 must not lose the session.
            server.fail_summary = 1
            pane.send('/compact')
            pane.wait_idle(timeout=10)
            assert server.summary_500 >= 2, 'explicit /compact did not hit injected 500'
            # Multi-file project continues on model B and survives process exit/resume.
            pane.send('CODE')
            pane.wait_idle('CODE_DONE', timeout=20)
            lib, test = root / 'code/lib.py', root / 'code/test_lib.py'
            hashes = {lib: hash_file(lib), test: hash_file(test)}
            check_code(root, hashes)
            check_groups(server.requests)
            # Exit and relaunch the same store/session, then continue the code project.
            pane.send('C-d')
            time.sleep(.4)
            pane.stop()
            pane = Pane(root, f'http://127.0.0.1:{server.server_port}/v1').start()
            pane.send('/continue')
            pane.wait('已恢复')
            time.sleep(1.2)
            pane.send('RESUME')
            pane.wait_idle('RESUMED_DONE', timeout=12)
            check_code(root, hashes)
            # Interrupted turn: pause mid-stream, cancel, exit, relaunch and resume.
            server.partial.clear()
            server.resume.clear()
            pane.send('INTERRUPT')
            assert server.partial.wait(10), 'interrupted stream never started'
            pane.tm('send-keys', 'C-c')
            time.sleep(.3)
            server.resume.set()
            pane.wait_idle(timeout=8)
            pane.send('C-d')
            time.sleep(.3)
            pane.stop()
            pane = Pane(root, f'http://127.0.0.1:{server.server_port}/v1').start()
            pane.send('/continue')
            pane.wait('已恢复')
            time.sleep(1.2)
            pane.send('RESUME')
            pane.wait_idle('RESUMED_DONE', timeout=12)
            check_code(root, hashes)
            check_groups(server.requests)
            assert (root / 'seed.txt').stat().st_mtime_ns > 0
            print('PASS ECO-09 long-task: handoff, compaction HTTP500, exit/resume, mesh+code artifacts')
        finally:
            pane.stop()
            server.resume.set()
            server.shutdown()


if __name__ == '__main__':
    main()
