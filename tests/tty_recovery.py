"""Run the real CLI or the aborting test child on an isolated controlling tty."""
import fcntl
import os
import pty
import resource
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time


def child_setup():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))


case, binary = sys.argv[1:]
with tempfile.TemporaryDirectory() as home:
    master, slave = pty.openpty()
    before = termios.tcgetattr(slave)
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 24, 100, 0, 0))
    env = dict(HOME=home, PATH='/usr/bin:/bin', TERM='xterm-256color', LYON_RUST_NO_UPDATE_CHECK='1')
    args = ['alternate']
    if case == 'panic':
        args = ['--exact', 'terminal::tty::abort_restores_pty', '--nocapture']
        env['LYON_TEST_ABORT_RESTORE_CHILD'] = '1'
    elif case == 'live':
        env.update(LYON_RUST_MODEL='offline', LYON_RUST_BASE_URL='http://127.0.0.1:1/v1')
    child = subprocess.Popen([os.path.abspath(binary), *args], stdin=slave, stdout=slave,
                             stderr=slave, env=env, cwd=home, preexec_fn=child_setup)
    try:
        output = bytearray()
        deadline = time.monotonic() + 5
        ready = '› '.encode() if case in ('idle', 'live') else b'\x1b[?2004h'
        while ready not in output:
            assert select.select([master], [], [], max(0, deadline - time.monotonic()))[0], output
            output.extend(os.read(master, 65536))
        if case != 'panic':
            assert not termios.tcgetattr(slave)[3] & termios.ICANON
            child.terminate()
        assert child.wait(timeout=5) == (-signal.SIGABRT if case == 'panic' else 1), child.returncode
        while select.select([master], [], [], 0)[0]:
            output.extend(os.read(master, 65536))
        assert before == termios.tcgetattr(slave)
        for marker in (b'\x1b[?1049h', b'\x1b[r', b'\x1b[?2004l', b'\x1b[?25h', b'\x1b[?1049l'):
            assert marker in output, (marker, output)
    finally:
        if child.poll() is None:
            child.kill()
            child.wait()
        os.close(master)
        os.close(slave)
