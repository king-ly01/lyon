"""Run with: python3 -I tests/bench.py /absolute/path/to/lyon-rust [--samples N]

Benchmarks cold start (alternate and inline), restoring a 1000-message session, peak RSS and
streaming first-token latency (keypress to the first token visible on the PTY) against a
loopback mock model. Everything runs in a throwaway HOME/XDG/TMPDIR with a minimal
environment, so the real config and session database are never touched. Only the result table
goes to stdout; progress and warnings go to stderr. A child that exits with a non-zero status
fails the run instead of contributing a sample.
Standard library only. The ready frame is detected by its 就绪 label, which the default colour
renderer prints; see environment() for why NO_COLOR is deliberately left unset.
"""

import argparse
import errno
import fcntl
import http.server
import json
import os
import pty
import select
import sqlite3
import statistics
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import traceback

MARKER = "FIRSTTOKENMARK"
READY = "就绪"
HISTORY_ROWS = 1000
START_TIMEOUT = 15.0
RESTORE_TIMEOUT = 30.0
TOKEN_TIMEOUT = 15.0
EXIT_TIMEOUT = 2.0


class BenchError(Exception):
    """A measurement failed; the message is meant for the operator."""


def log(message):
    print(f"bench: {message}", file=sys.stderr, flush=True)


def controlling_tty():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


class Model(http.server.BaseHTTPRequestHandler):
    """Loopback stand-in for the chat model: records each request, answers with SSE at once."""

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))))
        self.server.requests.append(body)
        events = [
            {"choices": [{"index": 0, "delta": {"content": MARKER}, "finish_reason": None}]},
            {"choices": [{"index": 0, "delta": {"content": " bench answer streamed in full."},
                          "finish_reason": "stop"}]},
        ]
        data = "".join("data: " + json.dumps(event) + "\n\n" for event in events)
        payload = (data + "data: [DONE]\n\n").encode()
        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.wfile.write(payload)
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass

    def log_message(self, *args):
        pass


class Session:
    """One lyon-rust process on a 24x80 PTY; `output` accumulates everything it wrote."""

    def __init__(self, command, env, cwd):
        self.master, slave = pty.openpty()
        try:
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
            self.process = subprocess.Popen(command, stdin=slave, stdout=slave, stderr=slave,
                                            cwd=cwd, env=env, preexec_fn=controlling_tty)
        except BaseException:
            os.close(self.master)
            os.close(slave)
            raise
        self.started = time.monotonic()
        self.output = bytearray()
        os.close(slave)  # so the master reports EIO once the child is gone

    def send(self, keys):
        """Write keys to the child; returns the moment just before the write."""
        moment = time.monotonic()
        os.write(self.master, keys.encode())
        return moment

    def _read(self):
        """Read one chunk; returns b"" once the child has closed the PTY."""
        try:
            return os.read(self.master, 65536)
        except OSError as error:
            if error.errno != errno.EIO:
                raise
            return b""

    def wait_for(self, needle, start, timeout):
        """Block until `needle` appears in output at or after `start`; returns when it was seen."""
        wanted = needle.encode()
        deadline = time.monotonic() + timeout
        while self.output.find(wanted, start) < 0:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise BenchError(f"timed out after {timeout:.0f}s waiting for {needle!r}; "
                                 f"last output: {self.tail()}")
            if not select.select([self.master], [], [], remaining)[0]:
                continue
            chunk = self._read()
            if not chunk:
                raise BenchError(f"lyon-rust exited (status {self.process.poll()}) before "
                                 f"{needle!r} appeared; last output: {self.tail()}")
            self.output.extend(chunk)
        return time.monotonic()

    def tail(self):
        return bytes(self.output[-400:]).decode(errors="replace")

    def finish(self):
        """Send /exit, give the child 2 s to leave (killing it otherwise), close the PTY.

        A child that left with a non-zero status fails the measurement when finish() is the
        last word; while another error is already on its way out that error wins and the
        status is only logged.
        """
        code = None
        try:
            if self.process.poll() is None:
                try:
                    os.write(self.master, b"/exit\r")
                except OSError as error:
                    if error.errno != errno.EIO:
                        log(f"warning: writing /exit failed: {error}")
                deadline = time.monotonic() + EXIT_TIMEOUT
                while self.process.poll() is None and select.select(
                        [self.master], [], [], max(0.0, min(deadline - time.monotonic(), 0.05)))[0]:
                    chunk = self._read()
                    if not chunk:  # the child closed the PTY: nothing left to drain
                        break
                    self.output.extend(chunk)
                try:
                    code = self.process.wait(timeout=max(0.0, deadline - time.monotonic()))
                except subprocess.TimeoutExpired:
                    log(f"warning: no exit within {EXIT_TIMEOUT:.0f}s of /exit; killing")
        finally:
            if self.process.poll() is None:
                self.process.kill()
            code = self.process.wait()
            os.close(self.master)
        if code != 0:
            message = f"lyon-rust exited with status {code}"
            if sys.exc_info()[0] is None:
                raise BenchError(message)
            log(f"warning: {message}")


def launch(binary, env, workdir, *args):
    return Session([binary, *args], env, workdir)


def cold_start(binary, env, workdir, mode):
    session = launch(binary, env, workdir, *mode)
    try:
        return (session.wait_for(READY, 0, START_TIMEOUT) - session.started) * 1000
    finally:
        session.finish()


def peak_rss_mib(pid):
    try:
        with open(f"/proc/{pid}/status", encoding="utf-8") as status:
            for line in status:
                if line.startswith("VmHWM:"):
                    return int(line.split()[1]) / 1024
    except (OSError, ValueError, IndexError):
        pass
    raise BenchError(f"could not read VmHWM for pid {pid}; the process has already exited")


def restore(binary, env, workdir, session_id):
    session = launch(binary, env, workdir, "-s", session_id)
    try:
        ready = session.wait_for(READY, 0, RESTORE_TIMEOUT)
        return (ready - session.started) * 1000, peak_rss_mib(session.process.pid)
    finally:
        session.finish()


def first_token(binary, env, workdir, requests):
    """Milliseconds from the keypress to the first streamed token being visible on the PTY,
    which is what a user waits for (rendering included). A child that dies mid-turn or never
    returns to the idle frame fails the run rather than contributing a sample."""
    session = launch(binary, env, workdir)
    try:
        session.wait_for(READY, 0, START_TIMEOUT)
        mark = len(session.output)
        called = len(requests)
        sent = session.send("hello\r")
        seen = session.wait_for(MARKER, mark, TOKEN_TIMEOUT)
        if len(requests) == called:
            raise BenchError("the mock model never received the request for 'hello'")
        try:  # the turn has to come back to idle; a missing frame is not a sample
            session.wait_for(READY, session.output.find(MARKER.encode(), mark), TOKEN_TIMEOUT)
        except BenchError as error:
            raise BenchError(f"the idle frame did not return after the answer ({error})") from None
        return (seen - sent) * 1000
    finally:
        session.finish()


def environment(root, port):
    """Fresh HOME, XDG dirs, TMPDIR and work directory plus the minimal env for the children.

    NO_COLOR is deliberately not set: it switches lyon-rust to its plain renderer, whose input
    row never prints the idle label 就绪 (only transient statuses such as 回复中), so the ready
    frame this script times would be undetectable. The default colour renderer draws the ready
    frame exactly as tests/slash.py expects (last line 就绪, input line starting with "› ").
    """
    places = {name: os.path.join(root, name) for name in
              ("home", "config", "data", "state", "cache", "tmp", "work")}
    for path in places.values():
        os.mkdir(path)
    lyon_config = os.path.join(places["config"], "lyon-rust")
    os.mkdir(lyon_config)
    profile = {"default": "bench",
               "profiles": {"bench": {"base_url": f"http://127.0.0.1:{port}/v1", "model": "bench"}}}
    with open(os.path.join(lyon_config, "profiles.json"), "w", encoding="utf-8") as file:
        json.dump(profile, file)
    with open(os.path.join(lyon_config, "update-check.json"), "w", encoding="utf-8") as file:
        json.dump({"checked_at": int(time.time()), "latest_version": "0.18.0"}, file)
    env = {"HOME": places["home"], "XDG_CONFIG_HOME": places["config"],
           "XDG_DATA_HOME": places["data"], "XDG_STATE_HOME": places["state"],
           "XDG_CACHE_HOME": places["cache"], "TMPDIR": places["tmp"],
           "PATH": "/usr/bin:/bin", "TERM": "xterm-256color", "LANG": "C.UTF-8"}
    return env, places["work"]


def seed(binary, env, workdir, requests):
    """Create the session with one real turn; returns its id."""
    called = len(requests)
    result = subprocess.run([binary, "-p", "seed", "--output-format", "json"], cwd=workdir, env=env,
                            capture_output=True, encoding="utf-8", timeout=60)
    if result.returncode != 0:
        raise BenchError(f"seeding the session failed (status {result.returncode}): "
                         f"{result.stderr.strip() or result.stdout.strip()}")
    lines = [line for line in result.stdout.splitlines() if line.strip()]
    try:
        final = json.loads(lines[-1])
        session_id = final["session"]
    except (IndexError, ValueError, KeyError, TypeError):
        raise BenchError(f"no result line with a session id in -p output: {result.stdout!r}")
    if MARKER not in final.get("text", ""):
        raise BenchError(f"seed answer lacks {MARKER}: {final.get('text')!r}")
    if len(requests) == called:
        raise BenchError("the mock model never received the seed request")
    return session_id


def body(index):
    return (f"History {index:04d}: " + "pack my box with five dozen liquor jugs " * 3)[:80]


def grow_history(dbpath, session_id):
    """Append alternating user/assistant rows after the seed turn until the session has 1000."""
    db = sqlite3.connect(dbpath)
    try:
        (count,) = db.execute("SELECT count(*) FROM messages WHERE session_id=?",
                              (session_id,)).fetchone()
        if not count:
            raise BenchError(f"the seed turn left no messages in session {session_id}")
        (last,) = db.execute("SELECT data FROM messages WHERE session_id=? ORDER BY seq DESC LIMIT 1",
                             (session_id,)).fetchone()
        (first_seq,) = db.execute("SELECT max(seq)+1 FROM messages WHERE session_id=?",
                                  (session_id,)).fetchone()
        role = "assistant" if json.loads(last)["role"] == "user" else "user"
        rows = []
        for offset in range(HISTORY_ROWS - count):
            rows.append((session_id, first_seq + offset, json.dumps({"role": role, "content": body(count + offset)})))
            role = "assistant" if role == "user" else "user"
        db.executemany("INSERT INTO messages (session_id, seq, data) VALUES (?, ?, ?)", rows)
        db.commit()
        (total,) = db.execute("SELECT count(*) FROM messages WHERE session_id=?",
                              (session_id,)).fetchone()
    finally:
        db.close()
    if total != HISTORY_ROWS:
        raise BenchError(f"history has {total} rows, expected {HISTORY_ROWS}")
    return len(rows)


def check_requests(requests, expected):
    if len(requests) < expected:
        raise BenchError(f"the mock model received {len(requests)} request(s), expected at least {expected}")
    for index, body_ in enumerate(requests):
        if body_.get("stream") is not True:
            raise BenchError(f"request {index} was not sent with \"stream\": true")
        if body_.get("stream_options") != {"include_usage": True}:
            raise BenchError(f"request {index} did not request usage")
        if body_.get("model") != "bench":
            raise BenchError(f"request {index} used model {body_.get('model')!r}, not 'bench'")
    log(f"sanity: {len(requests)} chat request(s) all used stream=true, include_usage=true, model=bench")


def table(rows):
    lines = ["| 指标 | 中位数 | 样本 |", "|---|---|---|"]
    for label, samples in rows:
        lines.append(f"| {label} | {statistics.median(samples):.1f} | {len(samples)} |")
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(prog="bench.py",
                                     description="Benchmark lyon-rust against a loopback mock model.")
    parser.add_argument("binary", help="path to the lyon-rust executable")
    parser.add_argument("--samples", type=int, default=5, metavar="N",
                        help="samples per measurement (default 5, minimum 1)")
    args = parser.parse_args()
    if args.samples < 1:
        parser.error("--samples must be at least 1")
    binary = os.path.abspath(args.binary)
    if not os.path.isfile(binary) or not os.access(binary, os.X_OK):
        raise BenchError(f"{args.binary} is not an executable file")
    wall = time.monotonic()
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model)
    server.requests = []
    threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.2}, daemon=True).start()
    results = []
    try:
        with tempfile.TemporaryDirectory(prefix="lyon-bench-") as directory:
            root = os.path.realpath(directory)
            env, workdir = environment(root, server.server_port)
            log(f"isolated root {root}; mock model on 127.0.0.1:{server.server_port}; binary {binary}")
            for mode, label in (((), "alternate"), (("inline",), "inline")):
                samples = []
                for _ in range(args.samples):
                    ms = cold_start(binary, env, workdir, mode)
                    samples.append(ms)
                    log(f"cold start {label}: {ms:.1f} ms")
                results.append((f"冷启动 {label.capitalize()} (ms)", samples))
            session_id = seed(binary, env, workdir, server.requests)
            added = grow_history(os.path.join(env["XDG_DATA_HOME"], "lyon-rust", "sessions.db"), session_id)
            log(f"session {session_id} now holds {HISTORY_ROWS} messages (+{added})")
            restore_ms, rss = [], []
            for _ in range(args.samples):
                ms, mib = restore(binary, env, workdir, session_id)
                restore_ms.append(ms)
                rss.append(mib)
                log(f"restore: {ms:.1f} ms, peak RSS {mib:.1f} MiB")
            results.append(("1000 条历史恢复 (ms)", restore_ms))
            results.append(("峰值 RSS (MiB)", rss))
            tokens = []
            for _ in range(args.samples):
                ms = first_token(binary, env, workdir, server.requests)
                tokens.append(ms)
                log(f"first token: {ms:.1f} ms")
            results.append(("首个流式 token (ms)", tokens))
            check_requests(server.requests, 1 + args.samples)
    finally:
        server.shutdown()
        server.server_close()
    if sys.stdout.encoding and sys.stdout.encoding.lower().replace("-", "") != "utf8":
        sys.stdout.reconfigure(encoding="utf-8")
    print(table(results), flush=True)
    log(f"done in {time.monotonic() - wall:.1f}s wall clock")


def run():
    try:
        main()
    except BenchError as error:
        log(f"FAIL: {error}")
        return 1
    except Exception:  # anything unexpected is still a failed run with a clear trail
        traceback.print_exc()
        log("FAIL: unexpected error (traceback above)")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(run())
