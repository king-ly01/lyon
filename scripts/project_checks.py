"""Local supervisor checks. Trust and command definitions come from the supervisor, never checkout files."""
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import tempfile
import time


@dataclass(frozen=True)
class Check:
    name: str
    category: str
    argv: tuple[str, ...]
    parser: str
    version: str
    artifact: str = ''
    expected_sha256: str = ''


def verdict(parser, code, output):
    if code != 0:
        return 'FAIL'
    if parser == 'exit':
        return 'OK'  # a lint command succeeded, not a test verdict
    if re.search(r'(?m)^(FAIL\b|test result: FAILED|not ok\b|npm (?:ERR!|error)\b)|\b[1-9]\d* (?:failed|errors?)\b', output):
        return 'FAIL'
    output = output.rstrip()
    if '\ufffd' in output:
        return 'UNKNOWN'
    last = output.split('\n')[-1]
    if parser == 'cargo':
        results = re.findall(r'^test result: ok\. (\d+) passed; 0 failed;', output, re.M)
        valid = (len(results)==output.count('test result:') and any(int(n) for n in results)) and re.fullmatch(
            r'test result: ok\. \d+ passed; 0 failed; \d+ ignored;(?: \d+ measured; \d+ filtered out; finished in \d+(?:\.\d+)?s)?',last)
    elif parser == 'go':
        valid = bool(re.search(r'^ok\s+\S+\s+\d+(?:\.\d+)?s$', last)) and '[no tests to run]' not in output
    elif parser == 'pytest':
        valid = bool(re.search(r'^(?:=+ )?[1-9]\d* passed(?:, \d+ (?:skipped|warnings?))* in \d+(?:\.\d+)?s(?: =+)?$', last))
    elif parser == 'npm':
        valid = bool(output.count('# pass ')==output.count('# fail ')==1 and re.search(r'^# pass [1-9]\d*$', output, re.M) and re.search(r'^# fail 0$', output, re.M)
                     and not re.search(r'^# (?:cancelled|fail) [1-9]', output, re.M)
                     and re.fullmatch(r'# (?:fail 0|duration_ms \d+(?:\.\d+)?)',last))
    else:
        valid = False
    return 'PASS' if valid else 'UNKNOWN'


def inside(root, relative):
    path = root / relative
    if not relative or Path(relative).is_absolute() or '..' in Path(relative).parts or path.resolve() != path:
        raise ValueError('expected a non-linked project file')
    return path


def tail(path):
    with path.open('rb') as stream:
        stream.seek(max(0, path.stat().st_size - 32768))
        return stream.read().decode('utf-8', 'replace')


class Registry:
    def __init__(self, workspace, trusted, evidence_root, checks):
        self.root = Path(workspace).resolve(strict=True)
        self.logs = Path(evidence_root).resolve()
        if self.root not in {Path(p).resolve(strict=True) for p in trusted} or self.logs.is_relative_to(self.root):
            raise PermissionError('workspace not trusted or logs in checkout')
        self.checks = {}
        for spec in checks:
            if (not spec.name or not spec.version or spec.name in self.checks or
                    spec.category not in {'unit','integration','pty','lint','artifact'} or
                    not spec.argv or not Path(spec.argv[0]).is_absolute()):
                raise ValueError('invalid supervisor command')
            if spec.category == 'artifact' and (spec.parser != 'exit' or not spec.artifact or not re.fullmatch('[a-f0-9]{64}',spec.expected_sha256)):
                raise ValueError('artifact digest required')
            self.checks[spec.name] = spec

    def run(self, name, node, *, timeout=120, target=None):
        spec = self.checks[name]
        if not node or timeout <= 0:
            raise ValueError('node and positive timeout required')
        argv = list(spec.argv)
        if '{file}' in argv:
            path = inside(self.root,target)
            if not path.is_file():
                raise ValueError('not a file')
            argv = [str(path) if a == '{file}' else a for a in argv]
        self.logs.mkdir(parents=True, exist_ok=True, mode=0o700)
        folder = Path(tempfile.mkdtemp(dir=self.logs))
        out, err = folder/'stdout', folder/'stderr'
        env = dict(PATH=os.defpath, HOME=str(folder), LANG='C.UTF-8', GIT_TERMINAL_PROMPT='0',
                   CARGO_NET_OFFLINE='true', GOPROXY='off', npm_config_offline='true')
        start = time.monotonic()
        timed_out = False
        with out.open('xb') as stdout, err.open('xb') as stderr:
            proc = subprocess.Popen(argv, shell=False, cwd=self.root, env=env, stdin=subprocess.DEVNULL,
                                    stdout=stdout, stderr=stderr, start_new_session=True)
            try:
                code = proc.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                timed_out = True
                if os.name == 'posix':
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                else:
                    proc.kill()
                code = proc.wait()
        duration = time.monotonic()-start
        stdout, stderr = tail(out), tail(err)
        if timed_out:
            result = 'TIMEOUT'
        elif out.stat().st_size + err.stat().st_size > 32768 and spec.parser != 'exit' and code == 0:
            result = 'UNKNOWN'  # a failure might have scrolled out of both tails
        else:
            result = verdict(spec.parser, code, stdout+'\n'+stderr)
        if spec.category == 'artifact' and result == 'OK':
            artifact = inside(self.root,spec.artifact)
            if artifact.is_file():
                with artifact.open('rb') as f:
                    digest = hashlib.file_digest(f,'sha256').hexdigest()
                result = 'PASS' if digest == spec.expected_sha256 else 'FAIL'
            else:
                result = 'FAIL'
        record = dict(node=node, name=name, version=spec.version, category=spec.category, environment=env,
                      exit=code, duration=duration, stdout=stdout, stderr=stderr, stdout_ref=str(out),
                      stderr_ref=str(err), result=result, target=target)
        (folder/'result.json').write_text(json.dumps(record,ensure_ascii=False))
        return record

    def diagnose(self, node, relative, by_extension):
        """The supervisor chooses format/check pairs; never consult project scripts."""
        path = inside(self.root, relative)
        names = by_extension[path.suffix]
        for name in names:
            spec = self.checks[name]
            if spec.category != 'lint' or '{file}' not in spec.argv:
                raise ValueError('expected targeted diagnostic')
        records = []
        for name in names:
            record = self.run(name,node,target=relative)
            records.append(record)
            if record['result'] != 'OK':
                break
        return records
