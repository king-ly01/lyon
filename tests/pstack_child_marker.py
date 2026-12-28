"""LYON-PSTACK-144: a nested dispatcher's guard must see the marker in every shell child.

With a nonempty LYON_PSTACK_CHILD in its own environment, Lyon hands each `shell` and
`background_run` child the constant `1` (never its own value), so a nested route.py
refuses to dispatch again. With an empty or absent marker the child gets none, and no
other variable of the host (API keys above all) reaches a child either way. Each case
drives a real Lyon binary (`--agents 0`) through a local SSE model fixture.

A foreground `shell` takes one of two paths. The default policy spawns a cold process
for every call. `--sandbox off` hands an eligible command to the warm pool worker
instead, whose environment is fixed when Lyon spawns it. So the pool cases send two
distinct commands and prove, rather than assume, that one worker ran both. Each command
reports its process group, which is the worker's own because the worker is made a group
leader at spawn; and the fixture reads the Linux process tree while Lyon is idle between
the two calls and again after the second, finding the same worker child of Lyon both
times. A call that ran cold, or in a second worker, fails the case. Command
substitution, `/proc/` and `$$` each make a command ineligible, so the bash PROBE below
never reaches the worker and serves the cold and background paths. Outside Linux the
pool cases still check the marker and secrets but cannot verify which process ran them.

Usage: python3 tests/pstack_child_marker.py /path/to/lyon
"""
import http.server
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading

SECRETS = ('OPENAI_API_KEY', 'ANTHROPIC_API_KEY', 'AWS_SECRET_ACCESS_KEY', 'LYON_API_KEY')
# Everything a shell child may legitimately carry: the basics Lyon rebuilds after
# env_clear, what bash sets for itself, and the marker under test.
ALLOWED = {'PATH', 'PWD', 'SHLVL', '_', 'HOME', 'USER', 'LANG', 'TMPDIR', 'TEMP', 'TMP',
           'PLAYWRIGHT_BROWSERS_PATH', 'LYON_PSTACK_CHILD'}
# `unset` is printed only when the variable is absent, not when it is empty.
PROBE = ('printf \'marker=%s\' "${LYON_PSTACK_CHILD-unset}"; '
         + ''.join(f'printf \';{name}=%s\' "${{{name}-unset}}"; ' for name in SECRETS)
         + 'printf \';names=%s\\n\' "$(env | cut -d= -f1 | sort | tr \'\\n\' \',\')"')
# What the pool worker was spawned as, `bash -c "set -o pipefail; ..."`, as /proc shows it.
WORKER = 'while IFS= read -r REPLY'
# Eligible for the pool: nothing in the command itself that Lyon keeps from a worker.
# Written to the workspace as probe.py and run with the python3 on the child's PATH, it
# reports where it ran (its process group, which the worker leads) and what it sees, by
# variable name only.
POOL_PROBE = f"""import json, os, sys
from pathlib import Path
group = os.getpgrp()
leader = Path('/proc/' + str(group) + '/cmdline').read_bytes()
print(json.dumps(dict(step=sys.argv[1], group=group, worker={WORKER.encode()!r} in leader,
                      marker=os.getenv('LYON_PSTACK_CHILD'), names=sorted(os.environ))))
"""
POOL = ('--sandbox', 'off')
LINUX = sys.platform.startswith('linux')
# (label, the host's own LYON_PSTACK_CHILD or None for absent, what the child must see)
CASES = (
    ('marker-1', '1', '1'),
    ('marker-other-value', 'dispatch-token-7f3a', '1'),
    ('marker-empty', '', 'unset'),
    ('marker-absent', None, 'unset'),
)
# What the fixture learns about the Lyon process it is driving: its pid, and its children
# as /proc listed them after each foreground shell returned.
CURRENT = {'pid': None, 'snapshots': {}}


def children(pid):
    """(pid, start time, command line) of every direct child of `pid`, from Linux /proc."""
    found = []
    for entry in os.listdir('/proc'):
        if not entry.isdigit():
            continue
        try:
            with open(f'/proc/{entry}/stat') as handle:
                stat = handle.read()
            with open(f'/proc/{entry}/cmdline', 'rb') as handle:
                cmdline = handle.read()
        except OSError:
            continue  # gone before both reads were done
        # Past the "(comm)" field state is field 3: ppid (4) is index 1, start time (22) is 19.
        fields = stat[stat.rindex(')') + 2:].split()
        if int(fields[1]) == pid:
            found.append((int(entry), fields[19], cmdline.replace(b'\0', b' ').decode(errors='replace').strip()))
    return sorted(found)


def workers(snapshot):
    """The pool workers in a snapshot of Lyon's children."""
    return [child for child in snapshot if WORKER in child[2]]


class Model(http.server.BaseHTTPRequestHandler):
    """Foreground shell(s) with the probe, then background_run with PROBE, then a wait for
    it, then stop. Pool cases get two foreground shells. After each foreground shell, with
    Lyon idle awaiting its reply, the handler records Lyon's children."""

    def do_POST(self):
        messages = json.loads(self.rfile.read(int(self.headers['Content-Length'])))['messages']
        prompt = next(m['content'] for m in messages if m['role'] == 'user')
        results = [m['content'] for m in messages if m['role'] == 'tool']
        pool = prompt.endswith(' [pool]')
        shells = 2 if pool else 1
        if LINUX and CURRENT['pid'] and 1 <= len(results) <= shells:
            CURRENT['snapshots'].setdefault(len(results), children(CURRENT['pid']))
        if len(results) < shells:
            command = f'python3 probe.py {len(results)}' if pool and LINUX else PROBE
            name, args = 'shell', dict(command=command)
        elif len(results) == shells:
            name, args = 'background_run', dict(command=PROBE)
        elif len(results) == shells + 1:
            name, args = 'manage_task', dict(action='wait', timeout_secs=30,
                                             task_id=json.loads(results[-1])['task_id'])
        else:
            name = None
            outcomes[prompt] = results
        delta = dict(content='done')
        if name:
            delta = dict(tool_calls=[dict(index=0, id=str(len(results)), type='function',
                                          function=dict(name=name, arguments=json.dumps(args)))])
        event = dict(choices=[dict(index=0, delta=delta, finish_reason='tool_calls' if name else 'stop')])
        body = f'data: {json.dumps(event)}\n\ndata: [DONE]\n\n'.encode()
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


def observed(stdout):
    """The probe's fields; `names` becomes the set of variables the child saw."""
    fields = dict(part.split('=', 1) for part in stdout.strip().split(';'))
    fields['names'] = {name for name in fields['names'].split(',') if name}
    return fields


def problems_in(stdout, expected, where):
    """Why the probe output at `where` falls short of `expected`; empty when it does not."""
    fields = observed(stdout)
    leaked = sorted(fields['names'] - ALLOWED)
    inherited = sorted(name for name in SECRETS if fields[name] != 'unset')
    found = []
    if fields['marker'] != expected:
        found.append(f'marker is {fields["marker"]!r}, expected {expected!r}')
    if inherited:
        found.append(f'host secrets inherited: {inherited}')
    if leaked:
        found.append(f'unexpected variables: {leaked}')
    if ('LYON_PSTACK_CHILD' in fields['names']) != (expected == '1'):
        found.append(f'LYON_PSTACK_CHILD {"present" if expected == "unset" else "absent"} in env names')
    return [f'{where}: {problem}' for problem in found] + (
        [f'{where} probe output: {stdout.strip()!r}'] if found else [])


def isolation_problems(seen, expected, where):
    """Why the pool probe's report `seen` falls short of `expected`; empty when it does not."""
    marker = None if expected == 'unset' else expected
    found = []
    if seen['marker'] != marker:
        found.append(f'marker is {seen["marker"]!r}, expected {marker!r}')
    if ('LYON_PSTACK_CHILD' in seen['names']) != (expected == '1'):
        found.append(f'LYON_PSTACK_CHILD {"present" if expected == "unset" else "absent"} in env names')
    leaked = sorted(set(seen['names']) - ALLOWED)
    if leaked:
        found.append(f'unexpected variables: {leaked}')
    return [f'{where}: {problem}' for problem in found]


def run_case(binary, port, label, host_marker, expected, pool=False):
    prompt = f'probe-{label}'
    outcomes.pop(prompt, None)
    prove = pool and LINUX
    shells = 2 if pool else 1
    with tempfile.TemporaryDirectory() as tmp:
        env = dict(HOME=tmp, PATH='/usr/bin:/bin', LANG='C.UTF-8', LYON_RUST_MODEL='fixture',
                   LYON_RUST_NO_UPDATE_CHECK='1', LYON_RUST_BASE_URL=f'http://127.0.0.1:{port}/v1',
                   **{name: f'host-secret-{index}' for index, name in enumerate(SECRETS)})
        if host_marker is not None:
            env['LYON_PSTACK_CHILD'] = host_marker
        if prove:
            Path(tmp, 'probe.py').write_text(POOL_PROBE)
        cli = [binary, '--allow-shell', '--agents', '0', '--api', 'chat', *(POOL if pool else ()), '-p', prompt]
        CURRENT.update(pid=None, snapshots={})
        lyon = subprocess.Popen(cli, cwd=tmp, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        CURRENT['pid'] = lyon.pid
        try:
            _, stderr = lyon.communicate(timeout=90)
        except subprocess.TimeoutExpired:
            lyon.kill()
            lyon.communicate()
            raise
    assert lyon.returncode == 0, f'{label}: lyon exited {lyon.returncode}\n{stderr}'
    results = outcomes[prompt]
    assert len(results) == shells + 2, f'{label}: {len(results)} tool results, expected {shells + 2}'
    waited = json.loads(results[-1])
    problems = []
    if not (waited['status'] == 'exited' and waited['exit_code'] == 0 and waited['timed_out'] is False):
        problems.append(f'background_run: {waited}')
    else:
        problems += problems_in(waited['output'], expected, 'background_run')
    snapshots = [CURRENT['snapshots'].get(count) for count in range(1, shells + 1)]

    if not prove:
        for index, raw in enumerate(results[:shells]):
            foreground = json.loads(raw)
            where = 'foreground shell' if shells == 1 else f'foreground call {index + 1}'
            if foreground['status'] != 0 or foreground['stderr'] != '':
                problems.append(f'{where}: {foreground}')
            else:
                problems += problems_in(foreground['stdout'], expected, where)
        if snapshots[-1] is not None and (left := workers(snapshots[-1])):
            problems.append(f'a cold call left a pool worker behind: {left}')
        assert not problems, '\n'.join(problems)
        where = 'cold foreground shell and background_run' if LINUX else 'foreground shell and background_run'
        print(f'PASS {label}: {where} see marker={expected}, secrets unset')
        return

    groups, names = [], []
    for index, raw in enumerate(results[:shells]):
        call = json.loads(raw)
        where = f'foreground call {index + 1}'
        if call['status'] != 0 or call['stderr'] != '':
            problems.append(f'{where}: {call}')
            continue
        seen = json.loads(call['stdout'])
        if seen['step'] != str(index):
            problems.append(f'{where}: answered as step {seen["step"]!r}')
        if not seen['worker']:
            problems.append(f'{where} ran outside the pool worker: its process group {seen["group"]} is led '
                            f'by a process whose command line lacks {WORKER!r}')
        groups.append(seen['group'])
        names.append(seen['names'])
        problems += isolation_problems(seen, expected, where)
    after = [workers(snapshot) for snapshot in snapshots if snapshot is not None]
    worker = after[0][0] if len(after) == shells and len(after[0]) == 1 else None
    if len(after) != shells:
        problems.append(f'the fixture saw Lyon\'s children after {len(after)} of {shells} calls')
    elif worker is None or after[0] != after[-1]:
        problems.append(f'the worker children of Lyon after call 1 and after call {shells}: {after}')
    elif groups != [worker[0]] * shells:
        problems.append(f'the calls ran in process groups {groups}; the worker is pid {worker[0]}')
    others = sorted(child for snapshot in snapshots if snapshot is not None for child in snapshot if child != worker)
    if others:
        problems.append(f'other children of Lyon besides the worker: {others}')
    assert not problems, '\n'.join(problems)
    print(f'PASS {label}: {shells} distinct foreground calls both ran in worker pid {worker[0]} '
          f'(started {worker[1]}), Lyon\'s only child after each call; background_run cold; '
          f'marker={expected}, secrets unset, env names={names[0]}')


if __name__ == '__main__':
    outcomes = {}
    binary = str(os.path.realpath(sys.argv[1]))
    with http.server.ThreadingHTTPServer(('127.0.0.1', 0), Model) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        port = server.server_port
        failures = []
        for label, host_marker, expected in CASES:
            # The default policy runs the foreground shell cold; `--sandbox off` hands it to
            # the warm pool worker, whose environment is fixed when it is spawned.
            for pool in (False, True):
                case = f'{label}{" [pool]" if pool else ""}'
                try:
                    run_case(binary, port, case, host_marker, expected, pool)
                except (AssertionError, ValueError, KeyError, IndexError,
                        OSError, subprocess.TimeoutExpired) as exc:
                    failures.append(case)
                    print(f'FAIL {case}: {exc}')
        sys.exit(f'{len(failures)} case(s) failed: {failures}' if failures else 0)
