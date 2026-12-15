"""Run with: python3 -I tests/slash.py /absolute/path/to/lyon-rust (requires tmux)."""

import http.server
import json
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time


class Model(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(body)
        prompt = body['messages'][-1]['content']
        if prompt in ('stream-probe', 'fence-probe'):
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.end_headers()
            chunks = [('A' * 65, None), ('B**done**', 'stop')] if prompt == 'stream-probe' else [
                ('```rust\nfirst_line\n', None), ('**literal**\n```\n' + '中' * 100 + 'TAIL', 'stop')]
            for text, reason in chunks:
                event = dict(choices=[dict(index=0, delta=dict(content=text), finish_reason=reason)])
                self.wfile.write(('data: ' + json.dumps(event) + '\n\n').encode())
                self.wfile.flush()
                if reason is None:
                    self.server.resume.wait(5)
            self.wfile.write(b'data: [DONE]\n\n')
            return
        reply = json.dumps({"choices": [{"index": 0, "finish_reason": "stop",
                           "message": {"role": "assistant", "content": "## 检查结果\n- **通过** `cargo test`\n> 可运行示例\n```rust\nfn main() {}\n```\nSLASH_MODEL_OK"}}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(reply)))
        self.end_headers()
        self.wfile.write(reply)

    def log_message(self, *args):
        pass


def check(binary, tmux, mode, live):
    label = f"{mode}/{'live' if live else 'preview'}"
    with tempfile.TemporaryDirectory(prefix="lyon-slash-") as directory:
        root = Path(directory)
        env = dict(HOME=directory, PATH="/usr/bin:/bin", TERM="xterm-256color",
                   LANG="C.UTF-8", XDG_CONFIG_HOME=str(root / "config"),
                   XDG_DATA_HOME=str(root / "data"), XDG_CACHE_HOME=str(root / "cache"))
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model)
        server.requests = []
        server.resume = threading.Event()
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        if live:
            env.update(LYON_RUST_MODEL="slash-test",
                       LYON_RUST_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1")
        command = [tmux, "-S", str(root / "tmux.sock"), "-f", "/dev/null"]

        def tm(*args, check=True):
            return subprocess.run(command + list(args), env=env, cwd=directory,
                                  text=True, capture_output=True, check=check, timeout=5)

        def frame():
            return tm("capture-pane", "-p", "-t", "slash:0.0").stdout

        def wait(description, predicate):
            deadline = time.monotonic() + 5
            screen = ""
            while time.monotonic() < deadline:
                screen = frame()
                if predicate(screen):
                    return screen
                dead = tm("display-message", "-p", "-t", "slash:0.0", "#{pane_dead}").stdout.strip()
                if dead == "1":
                    break
            raise AssertionError(f"{label}: {description}\n--- visible 65x24 frame ---\n{screen}")

        def send(*keys):
            tm("send-keys", "-t", "slash:0.0", *keys)

        def nonempty(screen):
            return [l for l in screen.splitlines() if l.strip()]

        def draft(text):
            return lambda screen: len(nonempty(screen)) >= 2 and nonempty(screen)[-2].rstrip() == f"› {text}".rstrip()

        try:
            launch = shlex.join(["env", "-i", *(f"{k}={v}" for k, v in env.items()),
                                 str(binary), *(["inline"] if mode == "inline" else [])])
            exit_file = root / 'exit-status'
            launch += '; rc=$?; echo "$rc" > exit-status; exit "$rc"'
            tm("new-session", "-d", "-s", "slash", "-x", "65", "-y", "24", launch)
            tm("set-option", "-w", "-t", "slash:0", "remain-on-exit", "on")
            size = tm("display-message", "-p", "-t", "slash:0.0", "#{pane_width}x#{pane_height}").stdout.strip()
            assert size == "65x24", size
            initial = wait("initial prompt", draft(""))
            permissions = 'tools: read/write?/shell?/web?' if live else 'mode: auto · chat only'
            assert 'Lyon 0.7.0' in initial and permissions in initial, initial
            last_nonempty = lambda s: nonempty(s)[-1] if nonempty(s) else ''
            assert 'Ctrl+R 历史' in initial and '就绪' in last_nonempty(initial)
            assert nonempty(initial)[-3] == '─' * 64, initial
            assert ('slash-test' if live else '未连接模型 · /connect 选择') in initial.splitlines()[1]
            send('/connect', 'Enter')
            wait('provider list', lambda s: 'AI Union' in s)
            send('ollama', 'Enter')
            wait('local endpoint', lambda s: '127.0.0.1:11434/v1' in s)
            send('Enter')
            wait('credential prompt', lambda s: 'API Key' in s)
            send('mock-secret')
            masked = wait('masked input', lambda s: '••••' in s)
            assert 'mock-' not in masked
            send('Escape')
            wait('cancel provider', lambda s: draft('')(s) and 'API Key' not in s)
            assert not (root / 'config/lyon-rust/profiles.json').exists()
            if live:
                send("slash-model-probe", "Enter")
                screen = wait("dummy loopback model reply", lambda s: "SLASH_MODEL_OK" in s and draft("")(s) and '就绪' in last_nonempty(s))
                assert '\n\n› slash-model-probe\n\n检查结果\n  • 通过 cargo test\n│ 可运行示例\n─ rust ' in screen, screen
                assert '  fn main() {}' in screen and '任务完成。' not in screen
                print(screen, end='')
                assert len(server.requests) == 1, server.requests

            send("/")
            wait("/ must show /help and /connect together",
                 lambda s: draft("/")(s) and "/help" in s and "/connect" in s)
            send("NPage")
            page = wait("PageDown must reveal /resume and /history together",
                        lambda s: draft("/")(s) and "[/resume]" in s and "/history" in s)
            row = next(i for i, line in enumerate(page.splitlines(), 1) if line.strip().startswith('/history'))
            tm("send-keys", "-l", f"\x1b[<0;3;{row}M\x1b[<0;3;{row}m")
            wait("mouse fills history", draft("/history"))
            send("Escape")
            wait("Escape clears menu", draft(""))
            send("/res", "Tab")
            wait("Tab fills /resume without executing", draft("/resume"))
            send("C-u", "/", "NPage", "NPage")
            wait("last page", lambda s: "/quit" in s and "/agents" in s)
            send("PPage", "Tab")
            wait("previous page completion", draft("/resume"))
            send("C-u", "/co")
            wait("filter", lambda s: "[/connect]" in s and "/compact" in s and "/copy" in s)
            tm("resize-window", "-x", "25", "-y", "9")
            narrow = wait("narrow list", lambda s: "[/connect]" in s and "/copy" in s and draft("/co")(s) and '[1-4/' in s)
            assert '/continue' not in '\n'.join(narrow.splitlines()[:2]) and '/cost' not in narrow, narrow
            send("Down", "Tab")
            wait("narrow completion", draft("/copy"))
            tm("resize-window", "-x", "65", "-y", "24")
            restored = wait("prompt restored at bottom", lambda s: draft('/copy')(s) and s.count('› /copy') == 1 and len(nonempty(s)) >= 3 and nonempty(s)[-3] == '─' * 64)
            assert '[/connect]' not in restored and '/cost' not in restored and '/continue' not in restored, restored
            if mode == "alternate":
                assert restored.count('SLASH_MODEL_OK') == int(live), restored
            send("C-u", "/", "PPage")
            wait("last page lists the engine lane's commands and /title",
                 lambda s: draft("/")(s) and "[/hooks]" in s and "/open" in s and "/title" in s)
            send("C-u", "/he", "Enter", "Enter")
            wait("rapid double Enter", lambda s: "/quit  退出 Lyon" in s and draft("")(s))
            if mode == "inline":
                scrollback = tm("capture-pane", "-p", "-S", "-200", "-t", "slash:0.0").stdout
                assert "Lyon 0.7.0" in scrollback, "inline mode must push history into native scrollback"
                if live:
                    assert "SLASH_MODEL_OK" in scrollback, scrollback
            send("/status", "Enter")
            wait("exact command", lambda s: ("排队 0" if live else "未连接模型") in s and draft("")(s))
            assert len(server.requests) == int(live), "completion contacted the model"

            if live:
                # Shift+Tab cycles the execution mode without contacting the model.
                for execution in ("accept-edits", "plan", "auto"):
                    send("BTab")
                    cycled = wait(f"BTab switches to {execution}",
                                  lambda s, e=execution: f"已切换模式：{e}" in s and draft("")(s)
                                  and e in last_nonempty(s))
                assert cycled.count("已切换模式：") == 3, cycled
                # `?` on an empty draft prints the cheat sheet instead of typing.
                send("-l", "?")
                sheet = wait("cheat sheet", lambda s: "快捷键" in s and "Shift+Tab" in s and draft("")(s))
                for keys in ("Ctrl+R", "PgUp/PgDn", "Ctrl+C", "F6"):
                    assert keys in sheet, (keys, sheet)
                # OSC 0 titles: tmux records them as the pane title.
                def pane_title():
                    return tm("display-message", "-p", "-t", "slash:0.0", "#{pane_title}").stdout.strip()
                send("/title", "Enter")
                wait("bare /title reports off", lambda s: "终端标题：off。" in s and draft("")(s))
                assert not pane_title().startswith("Lyon · "), pane_title()
                send("/title on", "Enter")
                wait("/title on", lambda s: "已开启终端标题。" in s and draft("")(s))
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline and not pane_title().startswith("Lyon · "):
                    time.sleep(.05)
                assert pane_title().startswith("Lyon · "), pane_title()
                send("/title off", "Enter")
                wait("/title off", lambda s: "已关闭终端标题。" in s and draft("")(s))
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline and pane_title().startswith("Lyon · "):
                    time.sleep(.05)
                assert not pane_title().startswith("Lyon · "), pane_title()
                # /copy N counts back from the newest reply; only one exists so far.
                send("/copy 2", "Enter")
                wait("/copy past the replies", lambda s: "没有可复制的回复" in s and draft("")(s))
                send("/copy x", "Enter")
                wait("/copy rejects a non-number", lambda s: "用法：/copy" in s and draft("")(s))
                send("/copy", "Enter")
                wait("/copy uses a local clipboard or the terminal",
                     lambda s: draft("")(s) and ("已复制到系统剪贴板。" in s or "已向终端发送复制请求。" in s))
            # After text, `?` is an ordinary character; /help / lists every command.
            send("-l", "ab?")
            wait("? joins a non-empty draft", draft("ab?"))
            send("C-u")
            wait("C-u empties the draft", draft(""))
            send("/help /", "Enter")
            wait("full listing names the engine lane's commands",
                 lambda s: "/add-dir" in s and "/hooks" in s and "/open" in s and "/title" in s
                 and draft("")(s))

            if live:
                send('stream-probe', 'Enter')
                wait('increment before line end', lambda s: 'A' * 65 in s and '回复中' in s)
                send('/co')
                wait('menu while streaming', lambda s: '[/connect]' in s)
                server.resume.set()
                wait('stream with open menu', lambda s: 'Bdone' in s)
                send('Escape')
                final = wait('idle after streaming', lambda s: draft('')(s) and '就绪' in s)
                assert 'A' * 65 + '\nBdone' in final, final
                server.resume.clear()
                send('fence-probe', 'Enter')
                wait('open code fence', lambda s: 'first_line' in s)
                send('/status', 'Enter')
                wait('command mid-fence', lambda s: '运行中 · 排队 0' in s)
                server.resume.set()
                final = wait('close code fence', lambda s: 'TAIL' in s and '就绪' in s)
                assert '  **literal**' in final, final
                tm('resize-window', '-x', '25', '-y', '9')
                wait('wrapped tail', lambda s: '中中TAIL' in s and len(nonempty(s)) >= 3 and nonempty(s)[-3] == '─' * 24)
                tm('resize-window', '-x', '65', '-y', '24')
                wait('restored tail', lambda s: 'TAIL' in s and len(nonempty(s)) >= 3 and nonempty(s)[-3] == '─' * 64)

            send("Escape")
            wait("Escape clears input", draft(""))
            send("/ex")
            wait("/ex input", draft("/ex"))
            send("Enter")
            wait("first Enter fills /exit without exiting", draft("/exit"))
            assert tm("display-message", "-p", "-t", "slash:0.0", "#{pane_dead}").stdout.strip() == "0"
            send("Enter")
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                status = tm("display-message", "-p", "-t", "slash:0.0",
                            "#{pane_dead}:#{pane_dead_status}").stdout.strip()
                if status.startswith("1:"):
                    assert exit_file.read_text().strip() == '0', f"{label}: exit status {status}\n{frame()}"
                    break
            else:
                raise AssertionError(f"{label}: second Enter did not exit\n{frame()}")
            assert len(server.requests) == 3 * int(live), "slash commands contacted the model"
            print(f"PASS {label}")
        finally:
            tm("kill-server", check=False)
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)


def main():
    if len(sys.argv) != 2:
        raise SystemExit("usage: python3 -I tests/slash.py BINARY")
    binary = Path(sys.argv[1]).resolve(strict=True)
    tmux = shutil.which("tmux")
    if not tmux:
        raise SystemExit("tmux is required")
    failures = []
    for live in (False, True):
        for mode in ("alternate", "inline"):
            try:
                check(binary, tmux, mode, live)
            except (AssertionError, subprocess.SubprocessError) as error:
                failures.append(str(error))
                print(f"FAIL {error}", file=sys.stderr)
    if failures:
        raise SystemExit(f"{len(failures)}/4 slash-menu cases failed")
    print("PASS all four isolated tmux slash-menu cases")


if __name__ == "__main__":
    main()
