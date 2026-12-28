import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, writeFileSync, readFileSync, rmSync, existsSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { syncGiteeDist } from './sync-gitee-dist.mjs';

const repoRoot = fileURLToPath(new URL('../', import.meta.url));
for (const mode of ['ok', 'transient', 'denied', 'cancel', 'offline', 'cleanup']) {
  test(`OPS-06: ${mode}`, () => {
    const dir = mkdtempSync(path.join(tmpdir(), 'git-stub-'));
    const oldPath = process.env.PATH;
    const token = 'dummy-only-48';
    try {
      // PATH deliberately contains no real git. No network, repository or credentials.
      writeFileSync(path.join(dir, 'git'), `#!/bin/sh
printf '%s\\n' "$*" >> '${dir}/calls'
if [ "$1" = init ]; then /bin/mkdir .git; fi
case " $* " in *' push '*) ;; *) exit 0;; esac
case "$*" in
 *' :refs/heads/staging-sync-'*) [ '${mode}' != cleanup ] || exit 1;exit 0;;
esac
if [ '${mode}' = offline ]; then
  [ -z "$LYON_DIST_PASSWORD$GIT_ASKPASS" ] || exit 6
else
  [ "$GIT_ASKPASS" != '' ] || exit 4
  [ "$("$GIT_ASKPASS" 'Password for test:')" = '${token}' ] || exit 5
fi
case '${mode}' in
 transient) if [ ! -f '${dir}/once' ]; then : > '${dir}/once'; echo 'HTTP 503' >&2;exit 1;fi;;
 denied) echo 'denied ${token}' >&2;exit 1;;
 cancel) kill -TERM $$;;
esac
`, { mode: 0o700 });
      for (const f of ['SHA256SUMS', 'sample.zip']) writeFileSync(path.join(dir, f), 'fixture');
      process.env.PATH = dir;
      const env = { GITEE_DIST_REPO: 'fixture/dist', GITEE_TOKEN: token };
      if (mode === 'offline') env.GITEE_PUSH_URL_OVERRIDE = path.join(dir, 'local');
      let error;
      try { syncGiteeDist({repoRoot, distDir: dir, tag: 'v1', env}); } catch (e) { error = e; }
      const calls = readFileSync(path.join(dir, 'calls'), 'utf8');
      assert.ok(!calls.includes(token) && !String(error).includes(token));
      const pushes = calls.trim().split('\n').filter(line => line.includes(' push '));
      const ref = pushes[0].match(/HEAD:(refs\/heads\/staging-sync-[\w-]+)$/)?.[1];
      assert.ok(ref && pushes.at(-1).endsWith(` :${ref}`));
      assert.equal(!!error, ['denied', 'cancel', 'cleanup'].includes(mode));
      assert.equal(pushes.filter(p => p.endsWith('HEAD:refs/heads/main')).length,
        ['denied', 'cancel'].includes(mode) ? 0 : 1);
      assert.equal(pushes.length, mode === 'transient' ? 5 : ['denied','cancel'].includes(mode) ? 2 : 4);
      assert.equal(existsSync(path.join(dir, 'once')), mode === 'transient');
    } finally {
      process.env.PATH = oldPath;
      rmSync(dir, {recursive:true,force:true});
    }
  });
}
