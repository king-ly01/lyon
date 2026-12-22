import http.server
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import threading


class Model(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        self.server.requests.append((self.headers.get('Authorization'),
                                     json.loads(self.rfile.read(int(self.headers['Content-Length'])))))
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.end_headers()
        self.wfile.write(b'{"choices":[{"index":0,"message":{"role":"assistant","content":"received"},"finish_reason":"stop"}]}')

    def log_message(self, *args):
        pass


binary = Path(sys.argv[1]).resolve()
with tempfile.TemporaryDirectory() as tmp, http.server.HTTPServer(('127.0.0.1', 0), Model) as server:
    server.requests = []
    threading.Thread(target=server.serve_forever, daemon=True).start()
    home = Path(tmp)
    root = home / 'work'
    config = home / '.config/lyon-rust'
    for directory, name in ((root / '.lyon', 'project'), (config, 'global')):
        skill = directory / 'skills' / name
        skill.mkdir(parents=True)
        (skill / 'SKILL.md').write_text(f'---\nname: {name}\ndescription: index-{name}\n---\nBODY_PRIVATE')
    (root / 'AGENTS.md').write_text('project instructions')
    (root / 'LYON.md').write_text('lyon instructions')
    token = home / 'key'
    token.write_text('fixture-credential\r\n')
    token.chmod(0o600)
    (root / 'link').symlink_to(token)
    (root / 'text').write_text('attached-utf8-中文')
    profile = dict(base_url=f'http://127.0.0.1:{server.server_port}/v1', model='test',
                   key_file='~/key', no_proxy=True)
    profiles = config / 'profiles.json'
    env = dict(HOME=tmp, PATH='/usr/bin:/bin', http_proxy='http://127.0.0.1:1', NO_PROXY='')

    def run(*args, ok=True):
        profiles.write_text(json.dumps(dict(default='test', profiles=dict(test=profile))))
        p = subprocess.run([binary, *args], env=env, cwd=root, capture_output=True, text=True, timeout=8)
        assert 'fixture-credential' not in p.stdout + p.stderr
        assert (p.returncode == 0) == ok, p.stderr
        return p.stdout

    prompt = 'inspect @text @link @../key'
    assert 'received' in run('-p', prompt)
    auth, body = server.requests.pop()
    assert auth == 'Bearer fixture-credential' and 'tools' not in body
    system, user = body['messages']
    assert system['role'] == 'system'
    for text in ('project instructions', 'lyon instructions', 'global', 'index-project'):
        assert text in system['content'], text
    assert 'BODY_PRIVATE' not in str(body) and 'fixture-credential' not in str(body)
    assert 'attached-utf8-中文' in user['content']
    replay = run('-c')
    assert prompt in replay and 'attached-utf8' not in replay and 'instructions' not in replay
    (root / 'report').write_text('WRONG_FILE')
    (root / 'report!').write_text('EXACT_FILE')
    for mention in ('@report!', '@report!。', '（@report!）。'):
        run('-p', f'请看{mention} （@text）')
        _, body = server.requests.pop()
        attached = body['messages'][-1]['content']
        assert 'EXACT_FILE' in attached and 'WRONG_FILE' not in attached and 'attached-utf8' in attached
    (root / 'batch').write_text(prompt + '\n')
    run('--batch', 'batch')
    _, batch = server.requests.pop()
    assert batch['messages'] == [dict(role='user', content=prompt)] and 'tools' not in batch
    real = config / 'original.json'
    profiles.rename(real)
    profiles.symlink_to(real)
    run('-p', 'reject symlink config', ok=False)
    assert not server.requests
    profiles.unlink()
    real.rename(profiles)
    profile['no_proxy'] = False
    run('-p', 'authenticated loopback bypass')
    assert server.requests.pop()[0] == 'Bearer fixture-credential'
    key_file = profile.pop('key_file')
    env['LYON_MAX_RETRIES'] = '0'  # The proxy deliberately refuses connections.
    run('-p', 'proxy control', ok=False)
    del env['LYON_MAX_RETRIES']
    assert not server.requests
    profile['key_file'] = key_file
    profile['no_proxy'] = True
    token.chmod(0o640)
    run('-p', 'unsafe', ok=False)
    assert not server.requests
    server.shutdown()
    print('PASS key_file, proxy control, global/project skills, @file, clean replay')
