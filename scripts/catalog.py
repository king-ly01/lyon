#!/usr/bin/env python3
"""Migrate with --legacy DIR (original .rs tables); edit via --export FILE / --pack FILE.
TSV fields use JSON string escaping without the surrounding quotes. No options: verify.
"""
import argparse
import gzip
import json
from pathlib import Path
import subprocess
import tempfile

LANGS = 'zh-CN zh-TW en ja ko es fr de pt ru ar hi'.split()
CAT = Path(__file__).resolve().parents[1] / 'src/i18n/catalog.tsv.gz'


def check(ok, message):
    # Not `assert`: `python -O` drops assert statements, and verify is the default run.
    if not ok:
        raise ValueError(f'catalog: {message}')


def legacy(root):
    # Let rustc, not a regex, interpret raw strings and escaped Rust literals.
    code = ["type Row = (&'static str, &'static str);"]
    calls = []
    for lang in LANGS[1:]:
        name = lang.lower().replace('-', '_')
        path = json.dumps(str((root / f'{name}.rs').resolve()), ensure_ascii=False)
        code.append(f'#[path={path}] mod {name};')
        calls.append(f'for (k,v) in {name}::{name.upper()} {{ print!("{{k}}\\0{{v}}\\0"); }} println!("\\0");')
    with tempfile.TemporaryDirectory() as tmp:
        exe = Path(tmp) / 'dump'
        subprocess.run(['rustc', '--edition=2024', '-', '-o', exe], check=True,
                       input='\n'.join(code + ['fn main(){', *calls, '}']), text=True)
        raw = subprocess.check_output([exe])
    chunks = raw.split(b'\0\0\n')[:-1]
    check(len(chunks) == len(LANGS)-1, f'expected {len(LANGS)-1} legacy tables, parsed {len(chunks)}')
    tables = []
    for lang, table in zip(LANGS[1:], chunks):
        fields = table.decode().split('\0')
        rows = list(zip(fields[::2], fields[1::2], strict=True))
        check([k for k, _ in rows] == sorted(set(k for k, _ in rows)), f'{lang}: legacy keys must be sorted and unique')
        tables.append(dict(rows))
    return [[k, *(t.get(k, '') for t in tables)] for k in sorted(set().union(*tables))]


def encode(rows):
    def escape(s):
        return json.dumps(s, ensure_ascii=False)[1:-1]
    return ''.join('\t'.join(map(escape, row))+'\n' for row in [LANGS, *rows]).encode()


def decode(data):
    header, *lines = data.decode().removesuffix('\n').split('\n')
    check(header.split('\t') == LANGS, f'header must be {LANGS}')
    rows = [[json.loads(f'"{s}"') for s in line.split('\t')] for line in lines]
    keys = [row[0] for row in rows]
    check(keys and keys == sorted(set(keys)) and keys[0], 'keys must be non-empty, sorted and unique')
    check(all(len(row) == len(LANGS) for row in rows), f'every row must have {len(LANGS)} fields')
    check(encode(rows) == data, 'non-canonical TSV')
    return rows


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    action = parser.add_mutually_exclusive_group()
    for flag in ('legacy', 'pack', 'export', 'compare'):
        action.add_argument('--'+flag, type=Path)
    args = parser.parse_args()
    if args.legacy or args.pack:
        rows = legacy(args.legacy) if args.legacy else decode(args.pack.read_bytes())
        blob = gzip.compress(encode(rows), mtime=0)
        check(decode(gzip.decompress(blob)) == rows, 'packed catalog does not read back')
        CAT.write_bytes(blob)
    data = gzip.decompress(CAT.read_bytes())
    actual = decode(data)
    if args.export:
        args.export.write_bytes(data)
    if args.legacy or args.compare:
        original = legacy(args.compare) if args.compare else rows
        check(len(original) == len(actual), f'{len(original)} legacy rows but {len(actual)} catalog rows')
        for old, new in zip(original, actual):
            for lang, a, b in zip(LANGS, old, new):
                check(a.encode() == b.encode(), f'{old[0]}: {lang} text differs between legacy and catalog')
    print(f'{len(actual)} rows × {len(LANGS)} languages OK, {CAT.stat().st_size} bytes')
