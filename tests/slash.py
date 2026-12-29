"""Run with: python3 -I tests/slash.py /absolute/path/to/lyon-rust (requires tmux)."""

import http.server
import json
from pathlib import Path
import shlex
import shutil
import sqlite3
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
        if prompt in ('stream-probe', 'fence-probe', 'mcps-probe'):
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.end_headers()
            chunks = [('A' * 65, None), ('B**done**', 'stop')] if prompt == 'stream-probe' else [
                ('```rust\nfirst_line\n', None), ('**literal**\n```\n' + '中' * 100 + 'TAIL', 'stop')]
            if prompt == 'mcps-probe':
                # The renderer buffers the first eight bytes to detect Markdown blocks.
                chunks = [('BEFORE--', None), ('MIDDLE--', None), ('LAST', 'stop')]
            for text, reason in chunks:
                event = dict(choices=[dict(index=0, delta=dict(content=text), finish_reason=reason)])
                self.wfile.write(('data: ' + json.dumps(event) + '\n\n').encode())
                self.wfile.flush()
                if reason is None:
                    if not self.server.resume.wait(15):
                        return
                    self.server.resume.clear()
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
        env = dict(LYON_RUST_NO_UPDATE_CHECK='1', HOME=directory, PATH="/usr/bin:/bin", TERM="xterm-256color",
                   LANG="C.UTF-8", XDG_CONFIG_HOME=str(root / "config"),
                   XDG_DATA_HOME=str(root / "data"), XDG_CACHE_HOME=str(root / "cache"))
        # /editor runs this: it records where it ran, appends a line to the draft's file,
        # or fails while the `editor-fails` marker exists.
        editor = root / 'mock-editor'
        editor.write_text('#!/bin/sh\npwd > "$HOME/editor-cwd"\n[ -e "$HOME/editor-fails" ] && exit 1\nprintf \'编辑内容\\n\' >> "$1"\n')
        editor.chmod(0o700)
        env['EDITOR'] = str(editor)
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

        def wait(description, predicate, pane="slash:0.0"):
            deadline = time.monotonic() + 5
            screen = ""
            while time.monotonic() < deadline:
                screen = tm("capture-pane", "-p", "-t", pane).stdout
                if predicate(screen):
                    return screen
                dead = tm("display-message", "-p", "-t", pane, "#{pane_dead}").stdout.strip()
                if dead == "1":
                    break
            raise AssertionError(f"{label}: {description}\n--- visible 65x24 frame ---\n{screen}")

        def send(*keys):
            tm("send-keys", "-t", "slash:0.0", *keys)

        def nonempty(screen):
            return [l for l in screen.splitlines() if l.strip()]

        def draft(text):
            return lambda screen: len(nonempty(screen)) >= 2 and nonempty(screen)[-2].rstrip() == f"› {text}".rstrip()

        def sessions():
            # Rows in the session store; a command must not create one by answering.
            path = root / 'data/lyon-rust/sessions.db'
            if not path.exists():
                return 0
            with sqlite3.connect(path) as db:
                return db.execute('select count(*) from sessions').fetchone()[0]

        def settled(count, description):
            # Waits for the model to have seen `count` requests in all, then for the
            # prompt to be idle again.
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline and len(server.requests) < count:
                time.sleep(0.05)
            assert len(server.requests) == count, f"{label}: {description}: {len(server.requests)} requests\n{frame()}"
            return wait(description, lambda s: draft('')(s) and '就绪' in last_nonempty(s))

        try:
            launch = 'env -i TMUX="$TMUX" ' + shlex.join([*(f"{k}={v}" for k, v in env.items()),
                                 str(binary), mode])
            exit_file = root / 'exit-status'
            launch += '; rc=$?; echo "$rc" > exit-status; exit "$rc"'
            tm("new-session", "-d", "-s", "slash", "-x", "65", "-y", "24", launch)
            tm("set-option", "-w", "-t", "slash:0", "remain-on-exit", "on")
            size = tm("display-message", "-p", "-t", "slash:0.0", "#{pane_width}x#{pane_height}").stdout.strip()
            assert size == "65x24", size
            initial = wait("initial prompt", draft(""))
            banner = '╭─ ╱╱ LYON '
            assert initial.startswith(banner), initial
            assert ('~ · slash-test' if live else '~ · 未连…nect 选择') in initial.splitlines()[1], initial
            shortcuts = initial.splitlines()[2].split()
            assert shortcuts == ['│', '/model', '/resume', '●', 'ready', '│'], initial
            last_nonempty = lambda s: nonempty(s)[-1] if nonempty(s) else ''
            status = last_nonempty(initial)
            model = '● slash-test' if live else '未连接模型'
            fields = 'none · ~ · auto' if live else 'auto · none · ~'
            assert status.startswith(f'{model} · {fields}') and status.endswith('就绪'), initial
            assert nonempty(initial)[-3] == '─' * 64, initial
            send('/connect', 'Enter')
            wait('provider list', lambda s: 'OpenAI' in s)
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
            # An unknown name suggests the nearest few, in a session and in preview alike;
            # /worktrees outside a repository is a soft line in both. While the picker
            # highlights the nearest name, Enter only completes the draft and prints
            # nothing; the reply comes once the same name is sent as typed, with the
            # picker dismissed.
            send('/hlep', 'Enter')
            completed = wait('typo completes without executing', draft('/help'))
            assert '[/help]' not in completed and '未找到命令' not in completed and '命令帮助' not in completed, completed
            send('C-u', '/hlep', 'Escape')
            wait('dismiss typo completion', lambda s: draft('/hlep')(s) and '[/help]' not in s)
            send('Enter')
            wait('unknown command suggests the nearest name',
                 lambda s: draft('')(s) and '未找到命令 /hlep，你是不是想输入：/help' in s)
            send('/qqqqqqqqqq', 'Enter')
            wait('unknown command without a near name',
                 lambda s: draft('')(s) and '未找到命令 /qqqqqqqqqq' in s and '/help 查看全部' in s)
            send('/worktrees', 'Enter')
            wait('worktrees outside a repository',
                 lambda s: draft('')(s) and '· 当前目录不是 Git 仓库' in s)
            if live:
                # Without a session the commands that need one answer with a line, never a
                # failure, and create no session.
                for slash, expected in [
                    ('/usage', '0 轮 · 0 字符 · 未返回 usage，估算约 0 tokens'),
                    ('/context', '消息 0 · 上下文 0 字节 · 阈值 '),
                    ('/tasks', '当前暂无任务清单'),
                    ('/timeline', '当前还没有对话记录，发送一条消息后即可使用'),
                ]:
                    send(slash, 'Enter')
                    screen = wait(f'{slash} without a session',
                                  lambda s, e=expected: draft('')(s) and e in s)
                    assert '✗' not in screen, screen
                assert sessions() == 0, "a command answered before any session existed created one"
                send("slash-model-probe", "Enter")
                screen = wait("dummy loopback model reply", lambda s: "SLASH_MODEL_OK" in s and draft("")(s) and '就绪' in last_nonempty(s))
                assert '\n\n▎ 你    slash-model-probe\n\n  检查结果\n  • 通过 cargo test\n  ▎ 可运行示例\n─── rust ' in screen, screen
                assert '\nfn main() {}\n───' in screen and '任务完成。' not in screen, screen
                print(screen, end='')
                assert len(server.requests) == 1, server.requests
                # /pin marks the current session: the picker puts the pin before the
                # title and keeps the current mark after it, /sessions marks the row too,
                # an unknown id is a soft line, and /unpin takes the pin off.
                send('/pin', 'Enter')
                wait('/pin the current session', lambda s: draft('')(s) and '· 已置顶 ' in s)
                send('/resume', 'Enter')
                marked = wait('/resume shows the pinned session', lambda s: draft('')(s) and '恢复会话' in s)
                assert '📌' in nonempty(marked)[-4] and '当前' in nonempty(marked)[-4], marked
                send('Escape')
                wait('picker closes', lambda s: draft('')(s) and '恢复会话' not in s)
                send('/sessions', 'Enter')
                wait('/sessions marks the pinned session', lambda s: draft('')(s) and '📌' in s)
                send('/pin nosuchsession', 'Enter')
                wait('/pin an unknown id',
                     lambda s: draft('')(s) and '· 未找到会话 nosuchsession，可用 /resume 查看' in s)
                send('/unpin', 'Enter')
                wait('/unpin the current session', lambda s: draft('')(s) and '· 已取消置顶 ' in s)
                send('/resume', 'Enter')
                plain = wait('/resume lists the session without the pin',
                             lambda s: draft('')(s) and '恢复会话' in s)
                assert '📌' not in nonempty(plain)[-4] and '当前' in nonempty(plain)[-4], plain
                send('Escape')
                wait('picker closes again', lambda s: draft('')(s) and '恢复会话' not in s)
                assert sessions() == 1, "pinning must not create a session"

            send("/")
            wait("/ must show /help and /connect together",
                 lambda s: draft("/")(s) and "/help" in s and "/connect" in s)
            send('Escape')
            wait('Escape hides slash suggestions but preserves /', lambda s: draft('/')(s) and '[/help]' not in s)
            send('Tab')
            wait('Tab reopens dismissed slash suggestions', lambda s: draft('/')(s) and '[/help]' in s)
            if live and mode == 'inline':
                tm('resize-window', '-x', '54', '-y', '24')
                wait('narrow menu keeps transcript', lambda s: draft('/')(s) and nonempty(s)[-3] == '─' * 53
                     and 'SLASH_MODEL_OK' in s and s.count('[/help]') == 1)
                tm('resize-window', '-x', '65', '-y', '24')
                wait('menu restored', lambda s: draft('/')(s) and nonempty(s)[-3] == '─' * 64 and '[/help]' in s)
            send("NPage")
            page = wait("PageDown must reveal /resume and /history together",
                        lambda s: draft("/")(s) and "[/resume]" in s and "/history" in s)
            row = next(i for i, line in enumerate(page.splitlines(), 1) if line.strip().startswith('/history'))
            tm("send-keys", "-l", f"\x1b[<0;3;{row}M\x1b[<0;3;{row}m")
            wait("mouse fills history", draft("/history"))
            send("Escape")
            wait('first Escape preserves completion', draft('/history'))
            send('Escape')
            wait('second Escape clears completion', draft(''))
            send("/res", "Tab")
            wait("Tab fills /resume without executing", draft("/resume"))
            send("C-u", "/", "NPage", "NPage")
            wait("third page", lambda s: "/rename" in s and "/agents" in s)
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
            send('C-u', '/hook')
            wait('filter finds the alias first, beside the hooks command',
                 lambda s: draft('/hook')(s) and '[/hook]' in s and '/hooks' in s)
            send("Enter")
            # Enter on the alias runs the command it stands for: the hooks panel in a
            # session, the same "needs a live session" reply as /hooks in preview.
            wait('Enter on the alias runs the hooks command',
                 lambda s: draft('')(s) and ('未配置钩子' if live else '此命令需要实时会话') in s)
            send("Escape")
            wait('hooks panel closes', lambda s: draft('')(s) and '未配置钩子' not in s)
            send("C-u", "/he", "Enter", "Enter")
            # Bare /help opens one picker with three tabs; the tab bar names the open tab.
            wait('rapid double Enter opens the tabbed help panel on general',
                 lambda s: draft('')(s) and '命令帮助' in s and '[general]' in s and '工作目录' in s)
            send("Escape")
            wait('help closes without printing',
                 lambda s: draft('')(s) and '命令帮助' not in s and '工作目录' not in s)
            if mode == "inline":
                scrollback = tm("capture-pane", "-p", "-S", "-200", "-t", "slash:0.0").stdout
                assert banner in scrollback, "inline mode must push history into native scrollback"
                if live:
                    assert "SLASH_MODEL_OK" in scrollback, scrollback
            # Reopened, Left/Right/Tab switch tabs from the first row; Shift+Tab does not.
            send("/he", "Enter", "Enter")
            wait('reopen lands on general', lambda s: draft('')(s) and '[general]' in s and '工作目录' in s)
            send("Down", "Down")
            send("Tab")
            wait('Tab shows commands from the first row',
                 lambda s: '[commands]' in s and '[/help' in s and '工作目录' not in s)
            send("Tab")
            wait('Tab again shows shortcuts', lambda s: '[shortcuts]' in s and 'Shift+Tab' in s)
            send("Tab")
            wait('a third Tab reopens general', lambda s: '[general]' in s and '工作目录' in s)
            send("Left")
            wait('Left wraps back to shortcuts', lambda s: '[shortcuts]' in s)
            send("BTab")
            time.sleep(.3)
            assert '[shortcuts]' in frame(), "Shift+Tab must not switch help tabs"
            send("Right")
            wait('Right returns to general', lambda s: '[general]' in s)
            send("Escape")
            wait('tab navigation closes without printing',
                 lambda s: draft('')(s) and '命令帮助' not in s and '工作目录' not in s)
            # Esc remembers the tab and the highlighted row (agy parity); a tab switch
            # starts the next tab from its first row, even when switching back.
            send("/he", "Enter", "Enter")
            wait('reopen lands on the remembered general', lambda s: draft('')(s) and '[general]' in s and '工作目录' in s)
            send("Right", "Down")
            wait('Right then Down highlights the second command', lambda s: '[commands]' in s and '[/exit  退出]' in s)
            send("Escape")
            wait('closes with the second command highlighted',
                 lambda s: draft('')(s) and '命令帮助' not in s and '[commands]' not in s)
            send("/he", "Enter", "Enter")
            wait('reopen keeps the commands tab and its highlighted row',
                 lambda s: draft('')(s) and '[commands]' in s and '[/exit  退出]' in s and '工作目录' not in s)
            send("Tab")
            wait('Tab starts shortcuts from its first row', lambda s: '[shortcuts]' in s and '[快捷键]' in s)
            send("Left")
            wait('Left back to commands starts from the first row again',
                 lambda s: '[commands]' in s and '[/help' in s and '[/exit  退出]' not in s)
            # Typing into the panel is ignored: characters, Backspace and Ctrl+U neither
            # filter nor move nor reach the draft.
            send("Down")
            wait('Down highlights the second command', lambda s: '[commands]' in s and '[/exit  退出]' in s)
            send("zzz", "BSpace", "C-u")
            time.sleep(.3)
            ignored = frame()
            assert 'zzz' not in ignored and '[/exit  退出]' in ignored, ignored
            send("Escape")
            wait('Escape closes with the draft untouched',
                 lambda s: draft('')(s) and '命令帮助' not in s and '[commands]' not in s)
            # Narrow terminals still name the open tab in the footer, with rows or without.
            send("/he", "Enter", "Enter")
            wait('reopen keeps commands where it was left', lambda s: draft('')(s) and '[commands]' in s)
            send("Tab")
            wait('shortcuts', lambda s: '[shortcuts]' in s and 'Shift+Tab' in s)
            tm('resize-window', '-x', '24', '-y', '12')
            wait('a 24-column footer still names the open tab',
                 lambda s: '[shortcuts] ←/→/Tab' in last_nonempty(s) and 'Shift+Tab' in s)
            tm('resize-window', '-x', '32', '-y', '4')
            wait('four rows leave no room for menu rows and the footer names the tab and row',
                 lambda s: '[shortcuts] · 快捷键 · Esc 返回' in last_nonempty(s))
            tm('resize-window', '-x', '65', '-y', '24')
            wait('restored', lambda s: draft('')(s) and '命令帮助' in s and '[shortcuts]' in s and 'Shift+Tab' in s
                 and len(nonempty(s)) >= 3 and nonempty(s)[-3] == '─' * 64)
            send("Escape")
            wait('narrow navigation closes without printing',
                 lambda s: draft('')(s) and '命令帮助' not in s and '[shortcuts]' not in s)
            send("/help 关键词", "Enter")
            wait('explicit /help query still prints filtered lines',
                 lambda s: '/help 关键词 筛选' in s and '[general]' not in s and draft('')(s))
            send("/status", "Enter")
            wait("exact command", lambda s: ("排队 0" if live else "未连接模型") in s and draft("")(s))
            assert len(server.requests) == int(live), "completion contacted the model"
            # /editor runs $EDITOR on the draft's file from the working directory and
            # loads what it left without sending; a failing editor leaves the draft alone.
            send("C-u")
            wait("draft cleared", draft(""))
            send("/editor", "Enter")
            wait("/editor loads what the editor left",
                 lambda s: draft("编辑内容")(s) and "· 已载入编辑内容，按 Enter 发送。" in s)
            assert (root / 'editor-cwd').read_text().strip() == str(root), "the editor runs in the root"
            assert len(server.requests) == int(live), "/editor must not send"
            # A failing editor is a red line and no draft change: an empty draft stays empty.
            (root / 'editor-fails').touch()
            send("C-u")
            wait("draft cleared again", draft(""))
            send("/editor", "Enter")
            wait("a failing editor keeps the draft",
                 lambda s: draft("")(s) and "✗ 编辑器以 1 退出；草稿未改动。" in s)
            (root / 'editor-fails').unlink()
            assert len(server.requests) == int(live), "/editor must not send"
            if live:
                # An $EDITOR that does not exist: the exec fails after the child had already
                # taken the terminal's foreground, and Lyon must take the foreground back
                # before the terminal is set up again. Without that it is a background
                # process from here on: stopped by SIGTTOU on the way back, or, in an
                # orphaned group as under tmux, dead with EIO on its first read. A second
                # Lyon on the same server and root keeps the main pane out of it; it sends
                # nothing and creates no session.
                pane = "editorfail:0.0"
                failing = dict(env, EDITOR='/nonexistent/lyon-editor')
                tm("new-session", "-d", "-s", "editorfail", "-x", "65", "-y", "24",
                   shlex.join(["env", "-i", *(f"{k}={v}" for k, v in failing.items()),
                               str(binary), *(["inline"] if mode == "inline" else [])]))
                tm("set-option", "-w", "-t", "editorfail:0", "remain-on-exit", "on")
                size = tm("display-message", "-p", "-t", pane, "#{pane_width}x#{pane_height}").stdout.strip()
                assert size == "65x24", size
                wait("second Lyon shows its prompt", draft(""), pane)
                tm("send-keys", "-t", pane, "/editor", "Enter")
                refused = wait("an $EDITOR that cannot start is a red line, with the draft empty",
                               lambda s: draft("")(s) and "✗ 无法启动编辑器" in s and "No such file" in s,
                               pane)
                assert "已载入编辑内容" not in refused, refused
                tm("send-keys", "-t", pane, "/pwd", "Enter")
                wait("Lyon still holds the terminal after the failed editor and answers /pwd",
                     lambda s: draft("")(s) and f"· {root}" in s, pane)
                assert sessions() == 1, "the second Lyon must not create a session"
                tm("kill-session", "-t", "editorfail")
                assert len(server.requests) == int(live), "/editor must not send"
            # /terminal hands the pane to the shell and returns when it exits.
            send("/terminal", "Enter")
            wait("/terminal gives the pane to the shell",
                 lambda s: nonempty(s) and nonempty(s)[-1].rstrip().endswith('$'))
            send("exit", "Enter")
            wait("/terminal returns to Lyon", lambda s: draft("")(s) and "· 已返回 Lyon。" in s)

            # /theme previews the highlighted palette live; Esc rolls back, Enter commits.
            OCEAN_PROMPT, OCEAN_ROW, DEFAULT_PROMPT = '\x1b[38;5;39m', '38;5;51', '\x1b[94m'

            def colored():
                return tm("capture-pane", "-p", "-e", "-t", "slash:0.0").stdout

            send('/theme', 'Enter')
            wait('singular /theme opens the selector on the committed theme',
                 lambda s: '终端主题' in s and '[default]' in s and '当前' in s)
            send('Down')
            wait('Down previews ocean while the current mark stays', lambda s: '[ocean]' in s and '当前' in s)
            previewed = colored()
            assert OCEAN_PROMPT + '›' in previewed and OCEAN_ROW in previewed, repr(previewed)
            send('Escape')
            wait('theme closes without applying', lambda s: draft('')(s) and '[default]' not in s and '[ocean]' not in s)
            rolled_back = colored()
            assert OCEAN_PROMPT not in rolled_back and OCEAN_ROW not in rolled_back, repr(rolled_back)
            assert DEFAULT_PROMPT + '›' in rolled_back, repr(rolled_back)
            send('/theme', 'Enter')
            wait('reopen lands on the still-committed default', lambda s: '终端主题' in s and '[default]' in s)
            send('Down', 'Enter')
            wait('Enter applies ocean through the existing command',
                 lambda s: draft('')(s) and '已切换主题 ocean' in s)
            committed = colored()
            assert OCEAN_PROMPT + '›' in committed, repr(committed)
            send('/theme', 'Enter')
            wait('reopen lands on the committed ocean', lambda s: '终端主题' in s and '[ocean]' in s)
            send('Down', 'Escape')
            wait('Esc from the mono preview keeps ocean', lambda s: draft('')(s) and '终端主题' not in s)
            kept = colored()
            assert OCEAN_PROMPT + '›' in kept, repr(kept)
            send('/themes default', 'Enter')
            wait('restore default', lambda s: draft('')(s) and '已切换主题 default' in s)
            restored = colored()
            assert DEFAULT_PROMPT + '›' in restored and OCEAN_PROMPT not in restored, repr(restored)

            if live:
                profile = root / 'config/lyon-rust/profiles.json'
                profile.parent.mkdir(parents=True, exist_ok=True)
                profile.write_text(json.dumps({'profiles': {'fixture': {
                    'base_url': env['LYON_RUST_BASE_URL'], 'model': 'slash-test'}}}))
                send('/model', 'Enter')
                wait('singular /model opens the Lyon model picker', lambda s: '选择模型' in last_nonempty(s)
                     and '› fixture → slash-test' in ' '.join(s.split()))
                send('Escape')
                wait('model picker closes', lambda s: draft('')(s) and '选择模型' not in s)
                send('/effort', 'Enter')
                wait('effort opens at its current value', lambda s: '选择思考强度' in last_nonempty(s)
                     and '[none] [当前]' in ' '.join(s.split()))
                send('Right', 'Enter')
                wait('Right and Enter apply effort', lambda s: draft('')(s) and 'effort low' in s)
                for slash, title in [('/agents', '选择 Agent'), ('/hooks', 'Hooks'),
                                     ('/permissions', 'Permission Config Editor'), ('/context', '上下文'),
                                     ('/tasks', 'Tasks')]:
                    send(slash, 'Enter')
                    wait(f'{slash} opens a panel', lambda s: title in last_nonempty(s) and 'Esc ' in last_nonempty(s))
                    send('Escape')
                    wait(f'{slash} closes its panel', lambda s: draft('')(s) and title not in last_nonempty(s))
                subprocess.run(['/usr/bin/git', 'init', '-q'], cwd=root, env=env, check=True)
                long_path = 'a' * 65 + 'visible-file-tail.txt'
                (root / long_path).touch()
                send('/diff', 'Enter')
                wait('diff wraps a long path without dropping its tail',
                     lambda s: '工作区变更' in last_nonempty(s) and 'visible-file-tail.txt' in s)
                send('Escape')
                wait('diff closes', lambda s: draft('')(s) and '工作区变更' not in last_nonempty(s))
                # /worktrees lists the repository's worktrees, marks the current one, and
                # adds one below the store directory while the session stays where it is.
                subprocess.run(['/usr/bin/git', '-c', 'user.name=Lyon', '-c', 'user.email=lyon@example',
                                'commit', '-q', '--allow-empty', '-m', 'init'], cwd=root, env=env, check=True)
                send('/worktrees', 'Enter')

                def current_row(screen):
                    # Compared without whitespace: a long root path (a long TMPDIR)
                    # wraps the row at the pane width and drops the space before `当前`.
                    joined = ''.join(screen.split())
                    return any(part.split('·1个工作树')[0].endswith('·当前')
                               for part in joined.split(f'·{root}·')[1:])

                wait('/worktrees lists the main worktree as the current one',
                     lambda s: draft('')(s) and current_row(s) and '· 1 个工作树' in s)
                send('/worktrees add bad..name', 'Enter')
                wait('/worktrees add rejects the branch name', lambda s: draft('')(s) and '✗ 分支名无效' in s)
                send('/worktrees add feature', 'Enter')
                created = wait('/worktrees add creates the worktree',
                               lambda s: draft('')(s) and '· 已创建工作树 ' in s and '切换目录' in s)
                worktree = root / 'data/lyon-rust/worktrees' / root.name / 'feature'
                assert str(worktree) in ''.join(created.split()), created
                assert (worktree / '.git').is_file(), "a linked worktree keeps a .git file"
                assert sessions() == 1, "adding a worktree must not create a session"
                send('/pwd', 'Enter')
                wait('/pwd still shows the root', lambda s: draft('')(s) and f'· {root}' in s)
                send('/worktrees list', 'Enter')
                wait('/worktrees lists both', lambda s: draft('')(s) and 'feature' in s and '· 2 个工作树' in s)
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
                mcp = root / "config/lyon-rust/mcp.json"
                mcp.parent.mkdir(parents=True, exist_ok=True)
                send('/mcp', 'Enter')
                wait('empty MCP panel', lambda s: 'MCP Servers' in s and 'No MCP servers configured' in s)
                send('Escape')
                wait('empty MCP panel closes', lambda s: draft('')(s) and 'MCP Servers' not in s)
                mcp.write_text('{')
                send('/mcp', 'Enter')
                wait('malformed config stays in MCP panel', lambda s: 'MCP Servers' in s and '配置' in s)
                send('Escape')
                wait('configuration error disappears with panel', lambda s: draft('')(s) and 'MCP Servers' not in s and '配置失败' not in s)
                release = root / 'release-mcp'
                started = root / 'mcp-started'
                probe = ('import os, sys, time\nsys.stdin.readline()\n'
                         'open(sys.argv[2], "w").close()\n'
                         'while not os.path.exists(sys.argv[1]): time.sleep(0.01)')
                servers = json.dumps({"mcpServers": {"slashDemo": {
                    "command": sys.executable, "args": ["-I", "-c", probe, str(release), str(started)]}}})
                mcp.write_text(servers)
                send('/mode plan', 'Enter')
                wait('plan label before MCP', lambda s: ' · ~ · plan ' in last_nonempty(s))
                send('/mcp', 'Enter')
                wait('plan MCP lists config without discovery', lambda s: 'MCP Servers' in s and '按需连接' in s)
                send('Enter')
                actions = wait('plan MCP actions are read-only', lambda s: '[返回]' in s)
                assert '禁用服务' not in actions and not started.exists(), actions
                send('Escape')
                wait('plan actions return to MCP list', lambda s: 'MCP Servers' in s and '按需连接' in s)
                send('Escape')
                wait('plan panel closes', lambda s: draft('')(s) and 'MCP Servers' not in s)
                send('/mode auto', 'Enter')
                wait('auto label before MCP discovery', lambda s: ' · ~ · auto ' in last_nonempty(s))
                send('/mcp', 'Enter')
                wait('discovery stays in panel', lambda s: 'MCP Servers' in s and '正在发现' in s)
                release.touch()
                wait('named MCP result in panel', lambda s: 'MCP Servers' in s and 'slashDemo' in s and '启动失败' in s)
                send('Enter')
                wait('server actions', lambda s: 'slashDemo' in s and ('禁用' in s or 'Disable' in s))
                send('Escape')
                wait('back to MCP list', lambda s: 'MCP Servers' in s and 'slashDemo' in s)
                send('Enter')
                wait('disable is available for a local server', lambda s: '[禁用服务]' in s)
                send('Enter')
                wait('server disabled in panel', lambda s: 'slashDemo' in s and 'stdio · 已禁用' in s)
                assert json.loads(mcp.read_text())['mcpServers']['slashDemo']['enabled'] is False
                send('Enter')
                wait('enable is available for a disabled server', lambda s: '[启用服务]' in s)
                send('Enter')
                wait('server enabled in panel', lambda s: 'slashDemo' in s and '启动失败' in s)
                send('Escape')
                wait('MCP results are not added to chat', lambda s: draft('')(s) and 'slashDemo' not in s and 'MCP Servers' not in s)
                release.unlink()
                send("/mcps", "Enter")
                wait('legacy alias opens panel', lambda s: 'MCP Servers' in s and '正在发现' in s)
                send('Escape')
                wait('Esc cancels discovery without transcript noise', lambda s: draft('')(s) and '正在发现' not in s and 'MCP Servers' not in s)
                mcp.unlink()
                send("mcps-probe", "Enter")
                wait("streaming reply before its line ends", lambda s: "BEFORE" in s and "回复中" in s)
                mcp.write_text(servers)
                send("/mcps", "Enter")
                wait('discovery during the stream', lambda s: 'BEFORE' in s and 'MCP Servers' in s)
                server.resume.set()
                wait('stream continues during discovery', lambda s: 'MIDDLE' in s and 'MCP Servers' in s)
                release.touch()
                wait('MCP result appears in panel during stream', lambda s: 'slashDemo' in s and '启动失败' in s)
                send('C-c')
                wait('Ctrl+C closes only the MCP panel during streaming', lambda s: 'MIDDLE' in s and '回复中' in s and 'slashDemo' not in s and 'MCP Servers' not in s)
                server.resume.set()
                wait("stream finished after the result",
                     lambda s: "LAST" in s and draft("")(s) and "就绪" in last_nonempty(s))
                server.resume.clear()
                mcp.unlink()
            # After text, `?` is an ordinary character; /help / lists every command.
            send("-l", "ab?")
            wait("? joins a non-empty draft", draft("ab?"))
            send("C-u")
            wait("C-u empties the draft", draft(""))
            # The full listing outgrows the 24-row alternate screen; a taller window
            # keeps its engine-lane rows in view for the check.
            tm('resize-window', '-x', '65', '-y', '30')
            wait('taller window', lambda s: draft("")(s) and len(s.splitlines()) == 30)
            send("/help /", "Enter")
            wait("full listing names the engine lane's commands",
                 lambda s: "/add-dir" in s and "/hooks" in s and "/open" in s and "/title" in s
                 and "/reload" in s and "/init" in s and "/schedule" in s
                 and "（/agents 别名）" in s and draft("")(s))
            tm('resize-window', '-x', '65', '-y', '24')
            wait('window back to 24 rows',
                 lambda s: draft("")(s) and '─' * 64 in s and len(s.splitlines()) == 24)

            if live:
                # /reload rereads the project: a skill and a custom command appear in the
                # menu; `/name args` sends the expanded body at once, while `/name` and
                # `/<skill>` without arguments only fill the draft, for the arguments to be
                # typed and the prompt edited.
                (root / '.lyon/commands').mkdir(parents=True)
                (root / '.lyon/commands/notes.md').write_text('---\ndescription: 记录笔记\n---\n请记录：$ARGUMENTS\n')
                (root / '.lyon/skills/demo').mkdir(parents=True)
                skill = '---\nname: Demo Skill\ndescription: 演示\n---\nBody\n'
                (root / '.lyon/skills/demo/SKILL.md').write_text(skill)
                # Nine built-ins plus the local demo skill.
                send('/reload', 'Enter')
                wait('reload reports what it reread',
                     lambda s: draft('')(s) and '已重载配置：1 模型 · 10 技能 · 0 Agent · 1 自定义命令' in s)
                send('/not')
                wait('menu lists the custom command with its description',
                     lambda s: draft('/not')(s) and '[/notes]' in s and '记录笔记' in s)
                send('C-u', '/notes', 'Enter')
                wait('custom command without arguments fills the draft', draft('请记录：'))
                send('C-u', '/notes')
                send('-l', ' hello')
                send('Enter')
                wait('custom command with arguments sends the expanded body',
                     lambda s: '▎ 你    请记录：hello' in s and 'SLASH_MODEL_OK' in s and draft('')(s) and '就绪' in last_nonempty(s))
                assert server.requests[-1]['messages'][-1]['content'] == '请记录：hello', server.requests[-1]['messages'][-1]
                send('/demo', 'Enter')
                wait('skill preserves the typed directory alias', draft('/demo'))
                send('-l', '请这样做')
                send('Enter')
                wait('skill with arguments sends its prompt',
                     lambda s: '[Skill: Demo Skill]' in s and 'SLASH_MODEL_OK' in s and draft('')(s) and '就绪' in last_nonempty(s))
                assert server.requests[-1]['messages'][-1]['content'] == f'[Skill: Demo Skill]\n{skill}\n请这样做', server.requests[-1]['messages'][-1]
                send('/plugins', 'Enter')
                wait('native plugins overview lists extensions', lambda s: '插件与扩展检索中心' in last_nonempty(s)
                     and '[[Skill] Demo Skill] 演示' in s and draft('')(s))
                send('Escape')
                wait('close plugins', lambda s: '插件与扩展检索中心' not in s and draft('')(s))
                send('/variants', 'Enter')
                wait('variants opens the effort selector', lambda s: '选择思考强度' in last_nonempty(s) and 'Enter 确认' in s)
                send('Escape')
                wait('close variants', lambda s: draft('')(s) and 'Enter 确认' not in s)
                send('/debug', 'Enter')
                wait('diagnostics show the process without config', lambda s: '进程 PID' in s and '本地诊断' in s)
                send('Escape')
                wait('close diagnostics', lambda s: draft('')(s) and '进程 PID' not in s)
                (root / 'other project').mkdir()
                send('/project other project', 'Enter')
                wait('open project by path', lambda s: str(root / 'other project') in s.replace('\n', '') and draft('')(s))
                send('/resume', 'Enter')
                wait('project created its own session', lambda s: '[项目会话 · 当前]' in s)
                send('title:no match')
                wait('resume title search', lambda s: '无匹配' in s and 'Esc 清搜索' in s)
                send('Escape')
                wait('first Escape clears resume search', lambda s: '[项目会话 · 当前]' in s and 'title:no match' not in s)
                send('Escape')
                wait('second Escape closes resume', lambda s: draft('')(s) and '恢复会话' not in s)
                send('/projects', 'Enter')
                wait('project selector lists recorded directories', lambda s: '近期项目' in s and 'other project' in s)
                send('Escape')
                wait('close projects', lambda s: '近期项目' not in last_nonempty(s) and draft('')(s))
                send('/cd ..', 'Enter')
                wait('switch back to the fixture root', lambda s: f'· 工作目录：{root}' in s.splitlines() and draft('')(s))
                send('/continue', 'Enter')
                wait('restore the fixture session', lambda s: '已恢复：' in s and draft('')(s))
                send('草稿', 'C-r', 'missing')
                wait('history query', lambda s: '搜索历史 [missing]' in s)
                send('C-u')
                wait('clear history query', lambda s: '搜索历史 []' in s)
                send('C-c')
                wait('cancel search without quitting', lambda s: draft('草稿')(s) and '就绪' in s)
                send('C-u')
                send('stream-probe', 'Enter')
                wrapped = '  ' + 'A' * 63 + '\nAA'  # two-cell prose gutter in the 65-column pane
                wait('increment before line end', lambda s: wrapped in s and '回复中' in s)
                send('/co')
                wait('menu while streaming', lambda s: '[/connect]' in s)
                server.resume.set()
                wait('stream with open menu', lambda s: 'Bdone' in s)
                send('Escape')
                wait('Escape preserves draft after stream', lambda s: draft('/co')(s) and '[/connect]' not in s)
                send('C-u')
                final = wait('idle after streaming', lambda s: draft('')(s) and '就绪' in s)
                assert wrapped + 'Bdone' in final, final
                server.resume.clear()
                send('fence-probe', 'Enter')
                wait('open code fence', lambda s: 'first_line' in s)
                send('/status', 'Enter')
                wait('command mid-fence', lambda s: '运行中 · 排队 0' in s)
                server.resume.set()
                final = wait('close code fence', lambda s: 'TAIL' in s and '就绪' in s)
                # Check after the other commands so a rendering regression doesn't mask them.
                fence = final
                # Leave room for the wrapped separator and elapsed-time footer in inline mode.
                tm('resize-window', '-x', '25', '-y', '12')
                wait('wrapped tail', lambda s: '中中TAIL' in s and len(nonempty(s)) >= 3 and nonempty(s)[-3] == '─' * 24)
                tm('resize-window', '-x', '65', '-y', '24')
                wait('restored tail', lambda s: 'TAIL' in s and len(nonempty(s)) >= 3 and nonempty(s)[-3] == '─' * 64)
                # /schedule sends a delayed prompt as a turn of its own; list shows what
                # is pending, and a cancelled prompt never reaches the model.
                before = len(server.requests)
                session_effort = server.requests[-1].get('reasoning_effort')
                send('/schedule 1 你好', 'Enter')
                wait('schedule confirms', lambda s: '· 已安排 #1：1 秒后发送 你好' in s and draft('')(s))
                send('/schedule 1 x', 'Enter')
                wait('second schedule confirms', lambda s: '· 已安排 #2：1 秒后发送 x' in s and draft('')(s))
                send('/schedule list', 'Enter')
                wait('schedule list', lambda s: '· 定时任务：' in s and '#1 · 剩余' in s and '#2 · 剩余' in s
                     and '秒 · x' in s and draft('')(s))
                send('/schedule cancel 2', 'Enter')
                wait('schedule cancel', lambda s: '· 已取消 #2' in s and draft('')(s))
                assert len(server.requests) == before, server.requests[before:]
                settled(before + 1, 'fired prompt goes out')
                assert '· 定时任务 #1 触发' in frame(), frame()
                assert server.requests[-1]['messages'][-1]['content'] == '你好', server.requests[-1]['messages'][-1]
                # The cancelled #2 deadline is actually crossed; no stale prompt may fire.
                time.sleep(1.6)
                assert len(server.requests) == before + 1, f"a cancelled prompt reached the model: {server.requests[before + 1:]}"
                send('/schedule list', 'Enter')
                wait('schedule list after cancel', lambda s: '· 暂无定时任务' in s and draft('')(s))
                # An explicit /boost override runs one turn at high effort; the session's own effort is
                # what the next plain message carries.
                send('/boost', 'Enter')
                wait('boost waits for an argument', draft('/boost'))
                send('C-u', '/boost --effort high', 'Enter')
                wait('boost usage', lambda s: '· 用法：/boost [--effort none|minimal|low|medium|high|xhigh|max] <任务>' in ' '.join(s.split()) and draft('')(s))
                assert len(server.requests) == before + 1
                send('/boost --effort high 整理测试', 'Enter')
                settled(before + 2, 'boost turn')
                assert '▎ 你    推进：整理测试' in frame(), frame()
                boost = server.requests[-1]
                assert boost.get('reasoning_effort') == 'high', boost.get('reasoning_effort')
                assert '严格验证' in boost['messages'][-1]['content'], boost['messages'][-1]
                send('after-boost', 'Enter')
                settled(before + 3, 'plain turn after boost')
                plain = server.requests[-1]
                assert plain.get('reasoning_effort') == session_effort != 'high', (
                    session_effort, plain.get('reasoning_effort'))
                # /init and /handoff send their fixed prompts as turns; a path outside
                # the directory is refused before anything is sent.
                send('/init', 'Enter')
                # The mock makes no edits or checks, so /init gets one verification retry.
                settled(before + 5, 'init turn and verification retry')
                assert '▎ 你    初始化：分析仓库并生成或更新 LYON.md' in frame(), frame()
                init, retry = (request['messages'][-1]['content'] for request in server.requests[-2:])
                assert init.startswith('请分析当前代码仓库并生成或更新根目录的 LYON.md'), init
                assert retry.startswith('[lyon verification] UNVERIFIED · Code'), retry
                send('/handoff', 'Enter')
                settled(before + 6, 'handoff turn')
                assert server.requests[-1]['messages'][-1]['content'].startswith('请把本次会话的交接记录写到 docs/handoff/HANDOFF.md'), (
                    server.requests[-1]['messages'][-1])
                send('/handoff ../x', 'Enter')
                wait('handoff refuses a path outside the directory',
                     lambda s: '· 路径必须位于当前目录内' in s and draft('')(s))
                assert len(server.requests) == before + 6, server.requests[before + 6:]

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
            assert len(server.requests) == 12 * int(live), "slash commands contacted the model"
            if live:
                # /status ran inside the open code fence: the rest of that block is still
                # code, so its asterisks stay literal instead of becoming bold prose.
                assert '\n**literal**\n' in fence, f'{label}: /status interrupted code formatting\n{fence}'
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
