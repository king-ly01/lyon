import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { parseRepoSlug, syncGiteeDist } from './sync-gitee-dist.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, '..');

test('parseRepoSlug accepts owner/repo and full gitee URLs', () => {
  assert.equal(parseRepoSlug('king-ly01/lyon-dist'), 'king-ly01/lyon-dist');
  assert.equal(parseRepoSlug('https://gitee.com/king-ly01/lyon-dist.git'), 'king-ly01/lyon-dist');
  assert.throws(() => parseRepoSlug('bad/slug/extra'));
});

test('syncGiteeDist force-pushes single commit and get.sh installs matching OS/arch binary offline', () => {
  const work = mkdtempSync(path.join(tmpdir(), 'lyon-gitee-test-'));
  try {
    const bare = path.join(work, 'lyon-dist.git');
    const dist = path.join(work, 'dist');
    const installDir = path.join(work, 'bin');
    mkdirSync(bare, { recursive: true });
    mkdirSync(dist, { recursive: true });
    assert.equal(spawnSync('git', ['init', '--bare', bare]).status, 0);

    // Create two platform tar.gz files where alphabetically-first (arm64) is NOT x86_64,
    // verifying install.sh selects the right platform archive from a multi-archive directory!
    const fakeBinDir = path.join(work, 'fakebin');
    mkdirSync(fakeBinDir);
    const fakeBin = path.join(fakeBinDir, 'lyon-rust');
    writeFileSync(fakeBin, '#!/bin/sh\necho "Lyon 0.31.0"\n', { mode: 0o755 });

    const fakeWrong = path.join(work, 'wrongbin');
    mkdirSync(fakeWrong);
    writeFileSync(path.join(fakeWrong, 'lyon-rust'), '#!/bin/sh\necho "WRONG ARCH"\nexit 9\n', { mode: 0o755 });

    const arch = process.arch === 'arm64' ? 'arm64' : 'x86_64';
    const otherArch = arch === 'x86_64' ? 'arm64' : 'x86_64';
    const matchingName = `lyon-linux-${arch}.tar.gz`;
    const wrongName = `lyon-linux-${otherArch}.tar.gz`;

    assert.equal(spawnSync('tar', ['-czf', path.join(dist, matchingName), '-C', fakeBinDir, 'lyon-rust']).status, 0);
    assert.equal(spawnSync('tar', ['-czf', path.join(dist, wrongName), '-C', fakeWrong, 'lyon-rust']).status, 0);

    const sha = (p) => createHash('sha256').update(readFileSync(p)).digest('hex');
    writeFileSync(
      path.join(dist, 'SHA256SUMS'),
      `${sha(path.join(dist, matchingName))}  ${matchingName}\n${sha(path.join(dist, wrongName))}  ${wrongName}\n`,
    );

    const out = syncGiteeDist({
      repoRoot,
      distDir: dist,
      tag: 'v0.31.0',
      env: {
        GITEE_DIST_REPO: 'king-ly01/lyon-dist',
        GITEE_BRANCH: 'main',
        GITEE_PUSH_URL_OVERRIDE: bare,
        GITEE_CLONE_URL_OVERRIDE: bare,
      },
    });
    assert.equal(out.slug, 'king-ly01/lyon-dist');
    assert.equal(out.getShUrl, 'https://gitee.com/king-ly01/lyon-dist/raw/main/get.sh');

    // Verify get.sh & get.ps1 are tiny (< 2 KB, well below Gitee's 1 MB anonymous raw limit)
    const getSh = spawnSync('git', ['--git-dir', bare, 'show', 'main:get.sh'], { encoding: 'utf8' });
    assert.equal(getSh.status, 0);
    assert.ok(Buffer.byteLength(getSh.stdout, 'utf8') < 2048);

    const getPs1 = spawnSync('git', ['--git-dir', bare, 'show', 'main:get.ps1'], { encoding: 'utf8' });
    assert.equal(getPs1.status, 0);
    assert.ok(Buffer.byteLength(getPs1.stdout, 'utf8') < 2048);

    // Syntax check and real end-to-end execution of get.sh
    const shFile = path.join(work, 'get.sh');
    writeFileSync(shFile, getSh.stdout, { mode: 0o755 });
    assert.equal(spawnSync('sh', ['-n', shFile]).status, 0);

    if (process.platform === 'linux') {
      const run = spawnSync('sh', [shFile], {
        env: { ...process.env, LYON_INSTALL_DIR: installDir, LYON_LIBC: 'gnu' },
        encoding: 'utf8',
      });
      assert.equal(run.status, 0, run.stderr);
      assert.match(run.stdout, /Lyon 0\.31\.0/);
    }
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
});
