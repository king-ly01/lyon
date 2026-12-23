import { test } from 'node:test';
import assert from 'node:assert/strict';
import { detect, candidates, resolve } from '../bin/lyon.js';
import { mkdtempSync, writeFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';

test('detect maps this process to one platform key', () => {
  const p = detect();
  assert.match(p.key, /^(linux|darwin|win32)-(x64|arm64)(-musl)?$/);
  assert.equal(p.exe, process.platform === 'win32' ? 'lyon.exe' : 'lyon');
});

test('candidates look in vendor/<key> then the platform package', () => {
  const list = candidates({ key: 'linux-x64', exe: 'lyon' });
  assert.equal(list.length, 4);
  assert.ok(list[0].endsWith(path.join('vendor', 'linux-x64', 'lyon')));
  assert.ok(list[2].endsWith(path.join('lyon-linux-x64', 'vendor', 'linux-x64', 'lyon')));
});

test('resolve prefers LYON_BIN and fails clearly without a binary', () => {
  const dir = mkdtempSync(path.join(tmpdir(), 'lyon-npm-test-'));
  const save = process.env.LYON_BIN;
  try {
    writeFileSync(path.join(dir, 'custom'), '');
    process.env.LYON_BIN = path.join(dir, 'custom');
    assert.equal(resolve(), path.join(dir, 'custom'));
    delete process.env.LYON_BIN;
    assert.throws(() => resolve(), /no native binary.*npm i -g/s);
  } finally {
    if (save === undefined) delete process.env.LYON_BIN; else process.env.LYON_BIN = save;
    rmSync(dir, { recursive: true, force: true });
  }
});
