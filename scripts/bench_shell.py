"""Loopback SSE round trips: from tool dispatch to receipt of the actual shell result."""
import http.server, json, os, pathlib, statistics, subprocess, sys, tempfile, threading, time

samples, peaks = [], []
class Model(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        msg = json.loads(self.rfile.read(int(self.headers['Content-Length'])))['messages'][-1]
        if msg['role'] == 'tool':
            elapsed = (time.perf_counter() - self.server.start) * 1000
            assert 'M0_OK' in msg['content'], msg
            if sys.platform.startswith('linux'):
                status = pathlib.Path(f'/proc/{self.server.pid}/status').read_text()
                peaks.append(int(status.split('VmRSS:')[1].split()[0]))
            samples.append(elapsed)
            delta, reason = {'content': 'done'}, 'stop'
        else:
            # A builtin of cmd.exe (Windows default), /bin/sh and PowerShell alike: cmd has no printf.
            fn = dict(name='shell', arguments=json.dumps(dict(command='echo M0_OK')))
            delta = dict(tool_calls=[dict(index=0, id='bench', type='function', function=fn)])
            reason = 'tool_calls'
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        chunk = json.dumps(dict(choices=[dict(index=0, delta=delta, finish_reason=reason)]))
        self.server.start = time.perf_counter()
        self.wfile.write(f'data: {chunk}\n\ndata: [DONE]\n\n'.encode())

binary = pathlib.Path(sys.argv[1]).resolve()
with tempfile.TemporaryDirectory() as tmp, http.server.HTTPServer(('127.0.0.1', 0), Model) as server:
    threading.Thread(target=server.serve_forever, daemon=True).start()
    env = dict(PATH=os.environ['PATH'], HOME=tmp, LYON_RUST_NO_UPDATE_CHECK='1', LYON_NO_TELEMETRY='1')
    start = time.perf_counter()
    subprocess.run([binary, '--version'], env=env, check=True, stdout=subprocess.DEVNULL)
    print(f'--version: {(time.perf_counter()-start)*1000:.3f} ms')
    for i in range(20):
        with subprocess.Popen([binary, '--base-url', f'http://127.0.0.1:{server.server_port}/v1',
                        '-m', 'bench', '--allow-shell', '--sandbox', 'off', '-p', 'bench'], cwd=tmp, env=env,
                       stdout=subprocess.DEVNULL, stderr=subprocess.PIPE) as proc:
            server.pid = proc.pid
            try:
                _, err = proc.communicate(timeout=15)
            except subprocess.TimeoutExpired:
                proc.kill()
                raise
            assert proc.returncode == 0, err
        assert len(samples) == i+1
    server.shutdown()
if peaks:
    print('Lyon active RSS at tool result, median KiB:', statistics.median(peaks))
print('shell RTT ms:', ' '.join(f'{x:.2f}' for x in samples))
print(f'median {statistics.median(samples):.2f} p95 {sorted(samples)[18]:.2f} ms')
