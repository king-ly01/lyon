"""Drive the release or Cargo test binary through a controlling Linux PTY."""

import fcntl
import http.server
import json
import os
from pathlib import Path
import pty
import secrets
import select
import stat
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time


KEY = 'pty-' + secrets.token_hex(12)
ENV_KEY = 'env-' + secrets.token_hex(12)


class Provider(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def respond(self, code, payload):
        data = json.dumps(payload).encode()
        self.send_response(code)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.server.gets.append((self.path, self.headers.get('Authorization'), self.headers.get('x-api-key')))
        if self.server.block:
            self.server.started.set()
            self.connection.settimeout(4)
            if not self.connection.recv(1):
                self.server.cancelled.set()
            return
        if self.server.fail:
            self.respond(404, {'error': ENV_KEY})
        else:
            self.respond(200, {'data': [{'id': name} for name in ['z-last', 'a-first', 'z-last']]})

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.server.chats.append((self.path, self.headers.get('Authorization'), self.headers.get('x-api-key'), body))
        text = 'reply-' + body['model']
        if self.path.endswith('/messages'):
            # Anthropic Messages: the whole-message JSON answer.
            self.respond(200, {'id': 'msg_fixture', 'type': 'message', 'role': 'assistant', 'model': body['model'],
                               'content': [{'type': 'text', 'text': text}], 'stop_reason': 'end_turn',
                               'usage': {'input_tokens': 1, 'output_tokens': 1}})
            return
        self.respond(200, {'choices': [{'finish_reason': 'stop', 'message': {'role': 'assistant',
                                                   'content': text}}]})


def tty():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


def plain(binary):
    with tempfile.TemporaryDirectory() as home:
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 24, 100, 0, 0))
        env = dict(LYON_RUST_NO_UPDATE_CHECK='1', HOME=home, PATH='/usr/bin:/bin', TERM='xterm-256color', LANG='C.UTF-8', NO_COLOR='1')
        config = Path(home) / '.config/lyon-rust/profiles.json'
        config.parent.mkdir(parents=True)
        original = json.dumps({'default': 'missing', 'profiles': {'missing': {
            'base_url': 'https://example.invalid/v1', 'model': 'test', 'key_env': 'MISSING_KEY'}}})
        config.write_text(original)
        proc = subprocess.Popen([binary], cwd=home, env=env, preexec_fn=tty,
                                stdin=slave, stdout=slave, stderr=slave)
        try:
            output = bytearray()
            for keys, marker in [('', '› '), ('/connect\r', 'OpenAI'), ('ollama\r', '11434'),
                                 ('\r', 'API Key'), ('\x1b[200~' + KEY + '\n\x1b[201~', '•' * len(KEY)), ('\x1b', '› ')]:
                start = len(output)
                if keys:
                    os.write(master, keys.encode())
                until = time.monotonic() + 5
                while marker.encode() not in output[start:]:
                    assert select.select([master], [], [], max(0, until - time.monotonic()))[0], marker
                    output.extend(os.read(master, 65536))
            os.write(master, b'/exit\r')
            assert proc.wait(timeout=5) == 0
            while select.select([master], [], [], 0)[0]:
                output.extend(os.read(master, 65536))
            assert KEY[:6].encode() not in output
            assert b'\x1b[?2004h' in output and b'\x1b[?2004l' in output
            assert '默认配置不可用'.encode() in output and config.read_text() == original
            print('PASS NO_COLOR masked entry and cancellation')
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            os.close(master)
            os.close(slave)


def run(binary, root, server, mode):
    version = subprocess.check_output([binary, "--version"], text=True).strip()
    base = f'http://127.0.0.1:{server.server_port}/v1'
    config = root / 'xdg/lyon-rust'
    path = config / 'profiles.json'
    key_file = config / 'keys/custom.key'
    env = dict(LYON_RUST_NO_UPDATE_CHECK='1', HOME=str(root), XDG_CONFIG_HOME=str(config.parent), PATH='/usr/bin:/bin',
               LANG='C.UTF-8', TERM='xterm-256color', MOCK_TOKEN=ENV_KEY)
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 36, 140, 0, 0))
    proc = subprocess.Popen([binary, *mode], cwd=root, env=env, preexec_fn=tty,
                            stdin=slave, stdout=slave, stderr=slave)
    output = bytearray()

    def send(keys, expected, *, ready=False):
        start = len(output)
        if keys:
            os.write(master, keys.encode())
        deadline = time.monotonic() + 8
        while True:
            match = output.find(expected.encode(), start)
            if match >= 0 and (not ready or '就绪'.encode() in output[match:]):
                return
            if not select.select([master], [], [], max(0, deadline - time.monotonic()))[0]:
                raise AssertionError((expected, output[-900:].decode(errors='replace')))
            output.extend(os.read(master, 65536))
            for secret in (KEY, ENV_KEY):
                if secret[:6].encode() in output:
                    raise AssertionError('credential visible in terminal output')

    def wizard(url=base):
        send('/connect\r', 'OpenAI')
        # `custom` names both custom rows; the legacy OpenAI-compatible one is second.
        send('custom\x1b[B\r', 'Base URL')
        send(url + '\r', 'API Key')

    def native():
        """The custom-native flow: provider, protocol, base, key, listing, model."""
        send('/connect\r', 'OpenAI')
        send('custom-native\r', '选择协议')
        send('anthropic\r', 'Base URL')
        send(base + '\r', 'API Key')
        send(KEY + '\r', 'a-first')
        send('a-first\r', '选择思考强度')
        send('\x1b', '就绪')
        entries = profiles()['profiles']
        name, = set(entries) - {first}
        entry = entries[name]
        assert entry['api'] == 'anthropic' and entry['base_url'] == base and entry['model'] == 'a-first', entry
        assert profiles()['default'] == first
        assert Path(entry['key_file']) != key_file and Path(entry['key_file']).read_text().strip() == KEY
        assert server.gets[-1] == ('/v1/models', None, KEY), server.gets[-1]
        send('native-message\r', 'reply-a-first', ready=True)
        assert server.chats[-1][:3] == ('/v1/messages', None, KEY), server.chats[-1][:3]
        return name

    def profiles():
        return json.loads(path.read_text())

    server.fail = False
    server.block = True
    server.started = threading.Event()
    server.cancelled = threading.Event()
    try:
        send('', '› ')
        send('/models\r', '暂无已配置模型，请输入 /connect 接入供应商')
        wizard()
        send(KEY[:12], '•' * 12)
        send('\x1b', '就绪')
        assert not path.exists() and not key_file.exists()
        wizard()
        os.write(master, b'\r')
        assert server.started.wait(4)
        send('\x1b', '就绪')
        assert server.cancelled.wait(3) and not path.exists()
        assert server.gets[-1] == ('/v1/models', None, None)
        server.block = False
        wizard()
        send('\x1b[200~' + KEY + '\x1b[201~', '•' * len(KEY))
        send('\r', 'a-first')
        assert server.gets[-1] == ('/v1/models', 'Bearer ' + KEY, None)
        send('z-last\r', '选择思考强度')
        send('\r', '就绪')
        first = profiles()['default']
        entry = profiles()['profiles'][first]
        assert entry['model'] == 'z-last' and entry['base_url'] == base
        assert Path(entry['key_file']) == key_file and key_file.read_text().strip() == KEY
        for p in (config, key_file.parent, key_file, path):
            assert stat.S_IMODE(p.stat().st_mode) == (0o700 if p.is_dir() else 0o600)
        send('first-message\r', 'reply-z-last', ready=True)
        assert server.chats[-1][:3] == ('/v1/chat/completions', 'Bearer ' + KEY, None)
        wizard()
        send('\r', 'a-first')
        assert server.gets[-1] == ('/v1/models', 'Bearer ' + KEY, None)
        send('\x1b', '就绪')
        assert list(profiles()['profiles']) == [first]
        wizard(base + '/other')
        send('\r', 'a-first')
        assert server.gets[-1] == ('/v1/other/models', None, None)
        send('\x1b', '就绪')
        server.fail = True
        wizard()
        send('$MOCK_TOKEN', '•' * len('$MOCK_TOKEN'))
        assert b'MOCK_TOKEN' not in output
        send('\r', '404')
        assert server.gets[-1] == ('/v1/models', 'Bearer ' + ENV_KEY, None)
        send('manual/model\r', '选择思考强度')
        send('\x1b', '就绪')
        entries = profiles()['profiles']
        second, = set(entries) - {first}
        assert entries[second]['key_env'] == 'MOCK_TOKEN' and 'key_file' not in entries[second]
        assert profiles()['default'] == first and key_file.read_text().strip() == KEY
        send('second-message\r', 'reply-manual/model', ready=True)
        assert server.chats[-1][1] == 'Bearer ' + ENV_KEY
        assert any(m['content'] == 'first-message' for m in server.chats[-1][3]['messages'])
        send('\x1b[A', 'second-message')
        send('\x1b[A', '/connect')
        send('\x15', '› ')
        send('\x12', '搜索历史')
        send('MOCK_TOKEN', '搜索历史 [MOCK_TOKEN]')
        assert b'$MOCK_TOKEN' not in output
        send('\x1b', '就绪')
        send('/models\r', '[当前]')
        send('z-last\r', '选择思考强度')
        send('\r', '就绪')
        send('picker-message\r', 'reply-z-last', ready=True)
        assert server.chats[-1][1] == 'Bearer ' + KEY
        send('/connect default ' + second + '\r', '就绪')
        send('/models\r', '[默认]')
        assert profiles()['default'] == second
        send('\x1b', '就绪')
        send('/connect remove ' + second + '\r', '就绪')
        send('/models\r', '[当前]')
        assert 'default' not in profiles() and list(profiles()['profiles']) == [first]
        send('\x1b', '就绪')
        send('/models default ' + first + '\r', '就绪')
        server.fail = False
        native_name = native()
        native_key = Path(profiles()['profiles'][native_name]['key_file'])
        send('/connect remove ' + native_name + '\r', '已移除')
        assert list(profiles()['profiles']) == [first] and profiles()['default'] == first, profiles()
        # Removing a profile keeps its key file; the scan below must not see this one.
        assert native_key.read_text().strip() == KEY
        native_key.unlink()
        assert key_file.read_text().strip() == KEY
        mcp = config / 'mcp.json'
        original = dict(command='/bin/true', disabled=True, env={'TOKEN': 'preserve-this'})
        mcp.write_text(json.dumps({'mcpServers': {'old': original}}))
        send('/mcps add helper /bin/echo one two\r', '已添加 MCP')
        send('/models\r', '[当前]')
        servers = json.loads(mcp.read_text())['mcpServers']
        assert servers['old'] == original and servers['helper']['args'] == ['one', 'two']
        assert stat.S_IMODE(mcp.stat().st_mode) == 0o600
        send('\x1b', '就绪')
        before = mcp.stat().st_ino
        send('/mcps remove helper\r', '已移除 MCP')
        assert mcp.stat().st_ino != before
        send('/mcps add slow /bin/sleep 30\r', '已添加 MCP')
        send('/mcps\r', '正在发现 MCP 工具')
        send('\x03', '就绪')
        send('/mcps remove slow\r', '已移除 MCP')
        send('/exit\r', '已退出')
        assert proc.wait(timeout=5) == 0 and profiles()['default'] == first
        assert json.loads(mcp.read_text())['mcpServers'] == {'old': original}
        assert b'preserve-this' not in output
        for file in root.rglob('*'):
            if file.is_file() and file != key_file:
                data = file.read_bytes()
                assert KEY.encode() not in data and ENV_KEY.encode() not in data, file.name
        print('PASS', mode or ['alternate'], 'PTY masked onboarding, native protocol, discovery, live switch, fallback, defaults')
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        os.close(master)
        os.close(slave)


if __name__ == '__main__':
    with http.server.ThreadingHTTPServer(('127.0.0.1', 0), Provider) as mock:
        mock.gets, mock.chats = [], []
        threading.Thread(target=mock.serve_forever, daemon=True).start()
        for args in ([], ['inline']):
            with tempfile.TemporaryDirectory() as home:
                run(Path(sys.argv[1]).resolve(), Path(home), mock, args)
        mock.shutdown()
    plain(Path(sys.argv[1]).resolve())
