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
    tables = []
    for table in raw.split(b'\0\0\n')[:-1]:
        fields = table.decode().split('\0')
        rows = list(zip(fields[::2], fields[1::2], strict=True))
        assert [k for k, _ in rows] == sorted(set(k for k, _ in rows))
        tables.append(dict(rows))
    assert len(tables) == len(LANGS)-1
    return [[k, *(t.get(k, '') for t in tables)] for k in sorted(set().union(*tables))]


def encode(rows):
    def escape(s):
        return json.dumps(s, ensure_ascii=False)[1:-1]
    return ''.join('\t'.join(map(escape, row))+'\n' for row in [LANGS, *rows]).encode()


def decode(data):
    header, *lines = data.decode().removesuffix('\n').split('\n')
    assert header.split('\t') == LANGS
    rows = [[json.loads(f'"{s}"') for s in line.split('\t')] for line in lines]
    keys = [row[0] for row in rows]
    assert keys and keys == sorted(set(keys)) and keys[0]
    assert all(len(row) == len(LANGS) for row in rows)
    assert encode(rows) == data, 'non-canonical TSV'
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
        assert decode(gzip.decompress(blob)) == rows
        CAT.write_bytes(blob)
    data = gzip.decompress(CAT.read_bytes())
    actual = decode(data)
    if args.export:
        args.export.write_bytes(data)
    if args.legacy or args.compare:
        original = legacy(args.compare) if args.compare else rows
        assert len(original) == len(actual)
        for old, new in zip(original, actual):
            for lang, a, b in zip(LANGS, old, new):
                assert a.encode() == b.encode(), (lang, old[0])
    print(f'{len(actual)} rows × {len(LANGS)} languages OK, {CAT.stat().st_size} bytes')
