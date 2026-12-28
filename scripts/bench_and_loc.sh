#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
python3 - "$@" <<'PY'
import pathlib, re, sys
from collections import Counter

# Physical lines including comments/blanks; balance Rust items after masking literals/comments.
tokens = re.compile(r'''//[^\n]*|/\*.*?\*/|\bb?r(\#*)".*?"\1|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\\n])' ''', re.S | re.X)
cfg = re.compile(r'#\[cfg\((?:test|all\(test,[^\]]*\))\)\]')
def test_lines(text):
    code = tokens.sub(lambda m: re.sub('[^\n]', ' ', m[0]), text)
    lines, end = set(), 0
    for m in cfg.finditer(code):
        if m.start() < end:
            continue
        depth = 0
        # Individual fields in a struct declaration/initializer end with a comma.
        field = re.match(r'\s*(?:pub\s+)?\w+\s*[:,]', code[m.end():])
        for t in re.finditer(r'[{}()\[\];,]', code[m.end():]):
            c = t[0]
            depth += (c in '{([') - (c in '})]')
            if c == ',' and not field:
                continue
            if depth == 0 and c in '};,':
                end = m.end() + t.end()
                break
        else:
            raise ValueError(str(p)+code[m.start():m.start()+80])
        lines.update(range(code.count('\n', 0, m.start()), code.count('\n', 0, end)+1))
    return len(lines)

prod, tests = Counter(), Counter()
for root in ['src', 'tests', 'build.rs']:
    for p in sorted(pathlib.Path(root).rglob('*.rs')) if root != 'build.rs' else [pathlib.Path(root)]:
        s = p.read_text()
        n = s.count('\n') + int(not s.endswith('\n') and bool(s))
        if root == 'tests' or p.name.endswith(('_tests.rs',)) or p.name == 'tests.rs':
            tests['integration' if root == 'tests' else 'test files'] += n
        else:
            k = test_lines(s)
            tests['cfg(test)'] += k
            prod[str(p)] = n-k
print('Prod LOC:', sum(prod.values()), 'Test LOC:', sum(tests.values()), dict(tests))
for path, n in prod.most_common(15):
    print(f'{n:7}  {path}')
PY
[[ ${1:-} != --loc-only ]] || exit 0
cargo build --release --locked
bin=${CARGO_TARGET_DIR:-target}/release/lyon-rust
printf 'release bytes: '; wc -c < "$bin"
# macOS ships BSD time: no GNU -v. Its -l prints the rusage block (real/user/sys line, RSS in bytes).
case $(uname -s) in
  Darwin) time_opt=-l; time_re='lyon|real|maximum resident' ;;
  *) time_opt=-v; time_re='lyon|Elapsed|Maximum resident' ;;
esac
LC_ALL=C /usr/bin/time "$time_opt" "$bin" --version 2>&1 | grep -E "$time_re"
python3 scripts/bench_shell.py "$bin"
LYON_RUN_BENCH=1 cargo test --locked --bin lyon-rust _bench -- --test-threads=1 --nocapture
cargo test --locked --bin lyon-rust autosafe
