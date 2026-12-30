import errno
import fcntl
import os
import pty
import select
import signal
import sqlite3
import struct
import subprocess
import sys
import tempfile
import termios
import time

sys.argv[1] = os.path.abspath(sys.argv[1])  # the processes below run with a temporary cwd


def controlling_tty():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


def wait_prompt(master):
    data = bytearray()
    deadline = time.monotonic() + 4
    while '› '.encode() not in data:
        assert select.select([master], [], [], max(0, deadline - time.monotonic()))[0], data
        data.extend(os.read(master, 65536))
    return data


def check(mode):
    with tempfile.TemporaryDirectory(prefix="lyon-terminal-") as directory:
        dbpath = os.path.join(directory, "fixture.db")
        db = sqlite3.connect(dbpath)
        db.execute("CREATE TABLE session_v2(id, title, directory, parent_id, time_archived, time_updated)")
        db.execute("INSERT INTO session_v2 VALUES ('s','当前会话',?,NULL,NULL,1)", (directory,))
        db.execute("INSERT INTO session_v2 VALUES ('other','不可见','/elsewhere',NULL,NULL,2)")
        db.commit()
        db.close()
        original = open(dbpath, "rb").read()
        master, slave = pty.openpty()
        before = termios.tcgetattr(slave)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 120, 0, 0))
        process = subprocess.Popen([sys.argv[1], *mode, "--db", dbpath], stdin=slave,
                                   stdout=slave, stderr=slave, cwd=directory,
                                   preexec_fn=controlling_tty, env={"TERM": "xterm-256color", "LANG": "C.UTF-8"})

        def drain():
            until = time.monotonic() + 0.15
            while time.monotonic() < until:
                if select.select([master], [], [], 0.03)[0]:
                    try:
                        output.extend(os.read(master, 65536))
                    except OSError as error:
                        if error.errno != errno.EIO:
                            raise
                        break

        def send(data):
            os.write(master, data.encode())
            drain()

        try:
            output = wait_prompt(master)
            assert "EDGE".encode() in output
            assert b"\x1b[94m" in output
            send("中文\x7f")
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
            process.send_signal(signal.SIGWINCH)
            drain()
            send("\r")
            assert "仅预览，未发送：中".encode() in output
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 22, 0, 0))
            send("中" * 30 + "END")
            deadline = time.monotonic() + 3
            while b"END" not in output and time.monotonic() < deadline:
                drain()
            assert b"END" in output, output[-400:]
            send("\x1b")  # first Esc arms clear
            send("\x1b")  # second Esc clears the draft
            start = len(output)
            send("/\x1b[A")
            assert b"[/list]" in output[start:]
            send("\x1b")  # hide the picker
            send("\x1b")  # clear the retained slash
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
            send("\x1b[200~粘贴\x1b[2J\n\r\x03\x1b[201~")
            assert process.poll() is None
            send("\r")
            assert "仅预览，未发送：粘贴".encode() in output
            assert "仅预览，未发送：粘贴[2J".encode() not in output
            start = len(output)
            send("/he\r")
            assert "可用命令：".encode() not in output[start:]
            start = len(output)
            send("\r")
            assert "可用命令：".encode() in output[start:]
            assert "本地命令帮助".encode() in output[start:]
            send("/li\t")
            start = len(output)
            send("\r")
            assert "s    当前会话".encode() in output[start:] or "s\t当前会话".encode() in output[start:]
            assert "不可见".encode() not in output
            start = len(output)
            send('/connect\r')
            send('/models\r')
            assert b'OpenAI' not in output[start:] and b'API Key' not in output[start:]
            assert open(dbpath, "rb").read() == original
            os.unlink(dbpath)
            send("/list\r")
            assert "✗ ".encode() in output[start:]
            if mode != ["alternate"]:
                assert b"\x1b[3J" not in output
            send("/clear\r")
            start = len(output)
            send("/")
            for command in (b"/help", b"/exit", b"/clear", b"/list"):
                assert command in output[start:]
            send("\x1b")
            send("\x1b")
            start = len(output)
            send("\x1b[Z")  # Shift+Tab cycles modes only in a live session
            send("?\r")  # and `?` is plain text in the preview
            assert "仅预览，未发送：?".encode() in output[start:]
            assert "已切换模式".encode() not in output[start:] and "快捷键".encode() not in output[start:]
            send("/exit\x1b")
            send("\x1b")
            assert process.poll() is None
            send("/\x1b[B\r")
            assert process.poll() is None
            send("\r")
            assert process.wait(timeout=3) == 0
            drain()
            assert termios.tcgetattr(slave) == before
            assert b"\x1b[?2004l" in output and b"\x1b[?25h" in output
            if mode == ["alternate"]:
                assert b"\x1b[?1049h" in output and b"\x1b[?1049l" in output
            else:
                assert b"\x1b[?1049h" not in output
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            os.close(master)
            os.close(slave)


check([])
check(["inline"])
check(["alternate"])

with tempfile.TemporaryDirectory() as directory:
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 24, 80, 0, 0))
    proc = subprocess.Popen([sys.argv[1]], stdin=slave, stdout=slave, stderr=slave,
                            cwd=directory, preexec_fn=controlling_tty,
                            env={'LYON_RUST_NO_UPDATE_CHECK': '1', 'HOME': directory, 'TERM': 'xterm-256color', 'NO_COLOR': '1'})
    try:
        plain = wait_prompt(master)
        os.write(master, '中文\x1b[Z\r/exit\r'.encode())
        assert proc.wait(timeout=4) == 0
        while select.select([master], [], [], 0.05)[0]:
            plain.extend(os.read(master, 65536))
        assert b'\x1b' not in plain.replace(b'\x1b[>1u', b'').replace(b'\x1b[>4;2m', b'').replace(b'\x1b[<u', b'').replace(b'\x1b[>4;0m', b'') and '未发送：中文'.encode() in plain, plain
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        os.close(master)
        os.close(slave)

master, slave = pty.openpty()
before = termios.tcgetattr(slave)
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
process = subprocess.Popen([sys.argv[1]], stdin=slave, stdout=slave, stderr=slave,
                           env={'LYON_RUST_NO_UPDATE_CHECK': '1', 'TERM': 'xterm-256color', 'HOME': directory}, preexec_fn=controlling_tty)
try:
    wait_prompt(master)
    os.write(master, b"\x03")
    time.sleep(0.1)
    assert process.poll() is None, "single Ctrl+C on empty prompt warns instead of exiting"
    os.write(master, b"\x03")
    assert process.wait(timeout=3) == 0
    assert termios.tcgetattr(slave) == before
finally:
    if process.poll() is None:
        process.kill()
        process.wait()
    os.close(master)
    os.close(slave)
print("PTY alternate + inline + Ctrl+C passed")
