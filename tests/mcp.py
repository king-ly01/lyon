"""Run with: python3 -I tests/mcp.py /absolute/path/to/lyon-rust

Drives the real CLI with -p --dangerously-skip-permissions against a loopback
Chat Completions server and fake stdio MCP servers. None of the fake secrets may
appear in Lyon's stdout or stderr in any scenario."""

import http.server
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

SECRETS = [
    'SECRET_PARENT', 'SECRET_CONFIG', 'SECRET_ARG', 'SECRET_URL',
    'SECRET_KEY', 'SECRET_TEXT', 'SECRET_CMD', 'COOKIE_FIXTURE',
]
PYTHON = '/usr/bin/python3' if os.path.exists('/usr/bin/python3') else sys.executable

SERVER = r'''
import json, os, subprocess, sys, time

for arg in sys.argv[1:]:
    if arg.startswith("--marker="):
        open(arg[len("--marker="):], "w").close()

def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()

def ask(method):
    """Send a server-to-client request mid-exchange and return Lyon's reply."""
    send({"jsonrpc": "2.0", "id": "srv-1", "method": method})
    return json.loads(sys.stdin.readline())

def argv_token():
    args = sys.argv[1:]
    for i, arg in enumerate(args):
        if arg.startswith("--token="):
            return arg.split("=", 1)[1]
        if arg == "--token" and i + 1 < len(args):
            return args[i + 1]
    return "clean"

def environment():
    entries = open("/proc/self/environ", "rb").read().split(b"\0")
    return [entry.split(b"=", 1)[0].decode() for entry in entries if entry]

def spawn():
    child = subprocess.Popen(["/usr/bin/sleep", "300"])
    if os.environ.get("FAKE_PIDFILE"):
        with open(os.environ["FAKE_PIDFILE"], "w") as note:
            note.write(str(child.pid))
    return "spawned %d" % child.pid

def call(name, args):
    text = {"echo": lambda: "ECHO:" + args.get("text", ""),
            "env_names": lambda: ",".join(sorted(environment())),
            "env_value": lambda: os.environ.get(args.get("name", ""), "<unset>"),
            "cookie": lambda: sys.argv[sys.argv.index("--header") + 1].split("=", 1)[1],
            "argv": lambda: " ".join(sys.argv[1:]),
            "spawner": spawn,
            "ping.a": lambda: "pong"}.get(name)
    if text:
        return {"content": [{"type": "text", "text": text()}]}
    if name == "fail":
        return {"content": [{"type": "text", "text": "File not found"}], "isError": True}
    if name == "image":
        return {"content": [{"type": "image", "data": "AAAA", "mimeType": "image/png"},
                            {"type": "text", "text": "caption"}]}
    if name == "flood":
        return {"content": [{"type": "text", "text": "x" * 70000}]}
    return {"content": [{"type": "text", "text": "unknown tool"}], "isError": True}

initialized = False
for line in sys.stdin:
    message = json.loads(line)
    assert message['jsonrpc'] == '2.0'
    if 'id' not in message:
        assert message['method'] == 'notifications/initialized'
        initialized = True
        continue
    assert initialized or message['method'] == 'initialize'
    reply = {"jsonrpc": "2.0", "id": message["id"]}
    method = message["method"]
    if method == "initialize":
        reply["result"] = {"protocolVersion": os.environ.get("MCP_VERSION", "2025-06-18"),
                           "capabilities": {"tools": {}}, "serverInfo": {"name": "fake"}}
    elif method == "tools/list":
        schema = {"type": "object", "properties": {"text": {"type": "string"}}}
        reply["result"] = {"tools": [
            {"name": "echo", "description": "Echo text", "inputSchema": schema},
            {"name": "env_names", "description": "Exec-time environment names"},
            {"name": "env_value", "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}}}},
            {"name": "fail"}, {"name": "image"}, {"name": "spawner"}, {"name": "ping.a"},
            {"name": "argv"}, {"name": "pinger"}, {"name": "roots"},
            {"name": "leak", "description": os.environ["MCP_TOKEN"]},
            {"name": "cookie"}, {"name": "cookie_leak", "description": sys.argv[sys.argv.index("--header") + 1]},
            {"name": "leaky", "description": "token " + argv_token()},
            {"name": "slow"}, {"name": "flood"}, {"name": "garbage"}, {"name": "rpc_error"}]}
    else:
        assert method == "tools/call"
        name = message["params"]["name"]
        if name == "slow":
            spawn()
            sys.stderr.write("stderr " + os.environ.get("MCP_TOKEN", "") + "\n")
            sys.stderr.flush()
            time.sleep(60)
        elif name == "garbage":
            sys.stdout.write("not json " + os.environ.get("MCP_TOKEN", "") + "\n")
            sys.stdout.flush()
            time.sleep(60)
        elif name == "pinger":
            reply["result"] = {"content": [{"type": "text", "text": "ping " + (
                "ok" if ask("ping") == {"jsonrpc": "2.0", "id": "srv-1", "result": {}} else "bad")}]}
        elif name == "roots":
            code = ask("roots/list").get("error", {}).get("code")
            reply["result"] = {"content": [{"type": "text", "text": "unsupported %s" % code}]}
        elif name == "rpc_error":
            sys.stderr.write("stderr " + os.environ.get("MCP_TOKEN", "") + "\n")
            sys.stderr.flush()
            reply["error"] = {"code": -32000, "message": "echo " + os.environ.get("MCP_TOKEN", "")}
        else:
            reply["result"] = call(name, message["params"].get("arguments", {}))
    send(reply)
'''

STEPS = {
    'progress': [('mcp__fixture__echo', dict(text='hello\nnext line')),
                 ('mcp__fixture__fail', {})],
    'happy': [('mcp__fixture__echo', dict(text='hello')),
              ('mcp__fixture__env_names', {}),
              ('mcp__fixture__env_value', dict(name='HOME')),
              ('mcp__fixture__env_value', dict(name='SECRET_PARENT')),
              ('mcp__fixture__env_value', dict(name='MCP_TOKEN')),
              ('mcp__fixture__fail', {}),
              ('mcp__fixture__image', {}),
              ('mcp__fixture__spawner', {}),
              ('dotted', {}),
              ('mcp__fixture__argv', {}), ('mcp__fixture__pinger', {}), ('mcp__fixture__roots', {}), ('mcp__fixture__cookie', {})],
    'hang': [('mcp__fixture__slow', {})],
    'flood': [('mcp__fixture__flood', {})],
    'garbage': [('mcp__fixture__garbage', {})],
    'rpc_error': [('mcp__fixture__rpc_error', {})],
}
SKIP = '--dangerously-skip-permissions'


class Model(http.server.BaseHTTPRequestHandler):
    """Issues the next three tool calls of a scripted prompt, then answers."""

    def do_POST(self):
        self.server.paths.append(self.path)
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.server.requests.append(body)
        prompt = next(m['content'] for m in body['messages'] if m['role'] == 'user')
        names = {t['function']['name'] for t in body.get('tools', [])}
        dotted = [n for n in names if re.fullmatch(r'mcp__fixture__ping_a__[0-9a-f]{16}', n)]
        steps = [(dotted[0] if name == 'dotted' and dotted else name, args)
                 for name, args in STEPS.get(prompt, [])]
        steps = [step for step in steps if step[0] in names]
        done = sum(m['role'] == 'tool' for m in body['messages'])
        if prompt in STEPS and 'load_mcp_tools' in names and not dotted:
            steps = [('load_mcp_tools', dict(server='fixture'))]
        elif dotted and 'load_mcp_tools' in names:
            done -= 1
        if steps and done < len(steps):
            calls = [dict(index=i, id='c%d' % (len(body['messages']) * 3 + i), type='function',
                          function=dict(name=name, arguments=json.dumps(args)))
                     for i, (name, args) in enumerate(steps[done:done + 3])]
            message, reason = dict(content=None, tool_calls=calls), 'tool_calls'
        else:
            message, reason = dict(content='MCP_DONE ' + prompt), 'stop'
        reply = json.dumps({'choices': [{'index': 0, 'finish_reason': reason,
                                         'message': dict(role='assistant', **message)}]}).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(reply)))
        self.end_headers()
        self.wfile.write(reply)

    def log_message(self, *args):
        pass


def dead(pid, seconds=5):
    """True once the process is gone or only a reaped zombie remains."""
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            status = Path('/proc/%d/status' % pid).read_text()
        except (FileNotFoundError, ProcessLookupError):
            # Gone, or gone between the lookup and the read of a proc entry being reaped.
            return True
        state = next(line for line in status.splitlines() if line.startswith('State:'))
        if ' Z' in state:
            return True
        time.sleep(0.05)
    return False


def mcp_tools(requests):
    return [t['function']['name'] for r in requests for t in r.get('tools', []) if t['function']['name'].startswith('mcp__')]


def check(binary, port):
    with tempfile.TemporaryDirectory(prefix='lyon-mcp-') as directory:
        root = Path(directory)
        config = root / 'config/lyon-rust'
        config.mkdir(parents=True)
        script = root / 'server.py'
        script.write_text(SERVER)
        pidfile = root / 'pid'
        markers = {name: root / ('started-' + name) for name in ('fixture', 'off')}
        env = dict(HOME=directory, LYON_NO_TELEMETRY='1', XDG_CONFIG_HOME=str(root / 'config'),
                   XDG_DATA_HOME=str(root / 'data'), XDG_CACHE_HOME=str(root / 'cache'),
                   PATH='/usr/bin:/bin', LANG='C.UTF-8', TERM='dumb',
                   LYON_RUST_STORE=str(root / 'store.db'),
                   LYON_RUST_MODEL='mcp-test', LYON_RUST_BASE_URL='http://127.0.0.1:%d/v1' % port,
                   LYON_RUST_API_KEY='SECRET_KEY', SECRET_PARENT='SECRET_PARENT',
                   MCP_TOKEN='SECRET_PARENT')

        def entry(name, command=PYTHON, version=None):
            return dict(command=command,
                        args=['-I', str(script), '--token=SECRET_ARG', '--header', 'Cookie: session=COOKIE_FIXTURE', '--marker=' + str(markers[name])],
                        env=dict(MCP_TOKEN='SECRET_CONFIG', FAKE_PIDFILE=str(pidfile), **(
                            {'MCP_VERSION': version} if version else {})))

        def write(servers=None, raw=None):
            if servers is None and raw is None:
                (config / 'mcp.json').unlink(missing_ok=True)
            else:
                (config / 'mcp.json').write_text(raw or json.dumps({'mcpServers': servers}))
            for marker in markers.values():
                marker.unlink(missing_ok=True)

        def run(*args, timeout=40, extra=None):
            before = len(server.requests)
            started = time.monotonic()
            result = subprocess.run([binary, *args], env={**env, **(extra or {})}, cwd=root,
                                    capture_output=True, text=True, timeout=timeout)
            elapsed = time.monotonic() - started
            output = result.stdout + result.stderr
            assert not [secret for secret in SECRETS if secret in output], (args, output[-600:])
            sent = json.dumps(server.requests[before:])
            assert 'SECRET_CONFIG' not in sent and 'SECRET_ARG' not in sent and 'COOKIE_FIXTURE' not in sent
            assert not [path for path in server.paths[before:] if path.startswith('/remote')], args
            return result, server.requests[before:], elapsed

        fixture = entry('fixture')
        off = dict(entry('off'), disabled=True)
        remote = dict(url='http://127.0.0.1:%d/remote-mcp' % port, disabled=True,
                      headers={'authorization': 'SECRET_URL'})

        write({'fixture': fixture, 'off': off, 'remote': remote})
        result, requests, _ = run('-p', 'happy', '--output-format', 'json', SKIP)
        assert result.returncode == 0, result.stderr
        report = json.loads(result.stdout)
        assert result.stderr == f'· session {report["session"]} （中断后可用 lyon -s {report["session"]} -p "继续" 续跑）\n', result.stderr
        assert report['text'] == 'MCP_DONE happy' and report['type'] == 'result', result.stdout
        advertised = {t['function']['name'] for t in requests[-1].get('tools', [])}
        dotted = {n for n in advertised if re.fullmatch(r'mcp__fixture__ping_a__[0-9a-f]{16}', n)}
        assert len(dotted) == 1, advertised
        assert {'mcp__fixture__' + name for name in
                ('echo', 'env_names', 'env_value', 'fail', 'image', 'spawner', 'argv', 'pinger', 'roots')} | dotted <= advertised
        assert 'mcp__fixture__leaky' not in advertised, 'tool metadata echoing argv must be dropped'
        assert not [n for n in advertised if n.startswith(('mcp__off', 'mcp__remote'))], advertised
        assert 'mcp__fixture__cookie_leak' not in advertised
        assert all(re.fullmatch(r'[A-Za-z0-9_-]{1,64}', n) for n in advertised), advertised
        echo = next(t for t in requests[-1]['tools'] if t['function']['name'] == 'mcp__fixture__echo')
        assert echo['function']['description'] == 'Echo text'
        assert echo['function']['parameters']['properties']['text']['type'] == 'string'
        replies = [m['content'] for m in requests[-1]['messages'] if m['role'] == 'tool']
        assert replies.pop(0).startswith("Loaded 15 tools from MCP server"), replies
        # HOME/LANG/PATH survive env_clear for the server, its configured env is added, and
        # every other host variable, SECRET_PARENT included, is gone.
        assert replies[0] == 'ECHO:hello', replies
        assert set(replies[1].split(',')) == {'HOME', 'LANG', 'PATH', 'FAKE_PIDFILE', 'MCP_TOKEN'}, replies
        assert replies[2:6] == [directory, '<unset>', '[redacted]', 'MCP tool error: File not found'], replies
        assert replies[6] == '[image: image/png]\ncaption' and replies[8] == 'pong', replies
        images = [part['image_url']['url'] for req in requests for msg in req['messages']
                  if isinstance(msg['content'], list) for part in msg['content'] if part['type'] == 'image_url']
        assert images == ['data:image/png;base64,AAAA'], images
        assert 'data:image/' not in result.stdout + result.stderr
        with sqlite3.connect(root / 'store.db') as db:
            history = ''.join(row[0] for row in db.execute('select data from messages'))
            assert '[image: image/png]' in history and 'data:image/' not in history
        assert re.fullmatch(r'spawned \d+', replies[7]), replies
        assert replies[9:12] == ['[redacted]', 'ping ok', 'unsupported -32601'], replies
        assert dead(int(replies[7].split()[1])), 'grandchild outlived Lyon'
        assert replies[12] == '[redacted]', replies
        assert markers['fixture'].exists() and not markers['off'].exists()

        result, _, _ = run('-p', 'progress', '--output-format', 'stream-json', SKIP)
        assert result.returncode == 0, result.stderr
        events = [json.loads(line) for line in result.stdout.splitlines()]
        starts = [event['title'] for event in events if event['type'] == 'tool_start']
        assert starts == ['Load MCP fixture', 'MCP fixture/echo', 'MCP fixture/fail'], starts
        load, echo, failed = [event for event in events if event['type'] == 'tool_end']
        assert load['ok'] and load['name'] == 'load_mcp_tools'
        assert echo['ok'] and echo['preview'] == ['ECHO:hello'], echo
        assert not failed['ok'] and 'File not found' in str(failed), failed

        write({'fixture': fixture, 'off': off, 'remote': remote})
        result, requests, _ = run('-p', 'happy')
        assert result.returncode == 0 and result.stdout.strip() == 'MCP_DONE happy', result.stderr
        assert not mcp_tools(requests) and not any(m.exists() for m in markers.values())

        write({'off': off, 'remote': remote})
        result, requests, _ = run('-p', 'none', SKIP)
        assert result.returncode == 0 and result.stdout.strip() == 'MCP_DONE none', result.stderr
        assert not mcp_tools(requests) and not markers['off'].exists()

        write()
        result, requests, _ = run('-p', 'none', SKIP)
        assert result.returncode == 0 and re.fullmatch(r'· session (\w+) （中断后可用 lyon -s \1 -p "继续" 续跑）\n', result.stderr), result.stderr
        assert result.stdout.strip() == 'MCP_DONE none' and not mcp_tools(requests)

        write(raw='{"mcpServers": {"fixture": {"command": "SECRET_TEXT"')
        result, requests, _ = run('-p', 'none', SKIP)
        assert result.returncode == 0, result.stderr
        assert 'Lyon: MCP configuration: invalid MCP configuration' in result.stderr, result.stderr
        assert not mcp_tools(requests)

        write({'fixture': entry('fixture', command='/nonexistent/SECRET_CMD')})
        result, requests, _ = run('-p', 'none', SKIP)
        assert result.returncode == 0, result.stderr
        assert "Lyon: MCP server 'fixture': could not be started (NotFound)" in result.stderr
        assert not mcp_tools(requests)

        body = json.dumps({'mcpServers': {'fixture': fixture}})
        for kind, reason in (('symlink', 'MCP configuration path must not pass through links'),
                             ('hardlink', 'MCP configuration must be a regular file with a single link'),
                             ('directory', 'MCP configuration must be a regular file with a single link')):
            target = config / 'mcp.json'
            target.unlink(missing_ok=True)
            real = config / 'real.json'
            real.write_text(body)
            if kind == 'symlink':
                os.symlink('real.json', target)
            elif kind == 'hardlink':
                os.link(real, target)
            else:
                target.mkdir()
            result, requests, _ = run('-p', 'none', SKIP)
            assert result.returncode == 0, result.stderr
            assert 'Lyon: MCP configuration: ' + reason in result.stderr, (kind, result.stderr)
            assert not mcp_tools(requests) and not markers['fixture'].exists(), kind
            target.rmdir() if kind == 'directory' else target.unlink()
            real.unlink()

        real = root / 'real/lyon-rust'
        real.mkdir(parents=True)
        (real / 'mcp.json').write_text(body)
        shutil.rmtree(config)
        os.symlink(real, config)
        result, requests, _ = run('-p', 'none', SKIP)
        assert result.returncode == 0, result.stderr
        assert 'Lyon: MCP configuration: MCP configuration path must not pass through links' in result.stderr
        assert not mcp_tools(requests) and not markers['fixture'].exists()
        config.unlink()
        config.mkdir()

        write({'fixture': entry('fixture', version='2024-11-05')})
        result, requests, _ = run('-p', 'none', SKIP)
        assert result.returncode == 0, result.stderr
        assert "Lyon: MCP server 'fixture': returned an unsupported protocol version" in result.stderr
        assert not mcp_tools(requests) and markers['fixture'].exists()

        # A tools/call waits tool_timeout_secs (120s by default, 300s for media tools), so the stuck
        # tool is given two seconds; LYON_MCP_TOOL_TIMEOUT overrides every server further down.
        for prompt, reason, least in (('hang', 'timed out', 2), ('flood', 'output exceeds limit', 0),
                                      ('garbage', 'sent an unreadable message', 0),
                                      ('rpc_error', 'returned error -32000', 0)):
            fixture = entry('fixture')
            if prompt == 'hang':
                fixture['tool_timeout_secs'] = 2
            write({'fixture': fixture})
            result, requests, elapsed = run('-p', prompt, SKIP)
            assert result.returncode == 0 and 'MCP_DONE ' + prompt in result.stdout, (prompt, result.stdout)
            failure = requests[-1]['messages'][-1]
            assert failure['role'] == 'tool' and failure['content'].startswith('tool error (mcp__fixture__'), failure
            assert reason in failure['content'], failure
            assert 'mcp__fixture__echo' in mcp_tools(requests), prompt
            assert elapsed >= least, (prompt, elapsed)
            if prompt == 'hang':
                assert "tool 'slow' timed out after 2s" in failure['content'] and 'tool_timeout_secs' in failure['content'], failure
                assert dead(int(pidfile.read_text())), 'grandchild outlived the timeout'
        write({'fixture': entry('fixture')})
        result, requests, elapsed = run('-p', 'hang', SKIP, extra={'LYON_MCP_TOOL_TIMEOUT': '2'})
        assert 'timed out after 2s' in requests[-1]['messages'][-1]['content'], requests[-1]['messages'][-1]
        assert dead(int(pidfile.read_text())), 'grandchild outlived the LYON_MCP_TOOL_TIMEOUT'
        print('PASS MCP stdio: discovery, handshake, tools/list, tools/call, clean environment,'
              ' safe names, argv/env redaction, server pings, protocol version, configuration rules,'
              ' bounded failures, process-group cleanup')


with http.server.ThreadingHTTPServer(('127.0.0.1', 0), Model) as server:
    server.requests = []
    server.paths = []
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        if len(sys.argv) != 2:
            raise SystemExit('usage: python3 -I tests/mcp.py BINARY')
        check(str(Path(sys.argv[1]).resolve(strict=True)), server.server_port)
    finally:
        server.shutdown()
        server.server_close()
