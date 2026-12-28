import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, '..');
const BRANCH = 'voice-models-v1';
const REF = `refs/heads/${BRANCH}`;
const NO_COMMIT = '0'.repeat(40);
const CANONICAL_REPO = 'https://gitee.com/lyon-test/dist.git';

const sha256 = (data) => createHash('sha256').update(data).digest('hex');

// The `run:` script of the workflow's only step, read as text and de-indented.
function readRunBlock() {
  const lines = readFileSync(path.join(repoRoot, '.github/workflows/sync-voice-models.yml'), 'utf8').split('\n');
  const starts = lines.flatMap((line, i) => (/^ *run: \|\s*$/.test(line) ? [i] : []));
  assert.equal(starts.length, 1, 'the workflow has exactly one `run:` block');
  let first = starts[0] + 1;
  while (lines[first].trim() === '') first += 1;
  const indent = lines[first].match(/^ */)[0].length;
  const block = [];
  for (let i = first; i < lines.length; i += 1) {
    if (lines[i].trim() !== '' && lines[i].match(/^ */)[0].length < indent) break;
    block.push(lines[i].slice(indent));
  }
  return block.join('\n');
}

let cachedStep;
// The script exactly as the runner would execute it, with the one expression GitHub substitutes.
function stepScript() {
  if (cachedStep === undefined) {
    const raw = readRunBlock();
    assert.ok(raw.includes('${{ github.repository }}'), 'the step names the repository through a GitHub expression');
    cachedStep = raw.replaceAll('${{ github.repository }}', 'lyon-test/lyon');
    assert.ok(!cachedStep.includes('${{'), 'no other GitHub expression is left to substitute');
  }
  return cachedStep;
}

function makeSandbox({ distRepo = CANONICAL_REPO, decoyUrls = [] } = {}) {
  const root = mkdtempSync(path.join(tmpdir(), 'lyon-voice-ops05-'));
  const dirs = Object.fromEntries(['home', 'tmp', 'bin', 'release'].map((name) => [name, path.join(root, name)]));
  for (const dir of Object.values(dirs)) mkdirSync(dir, { recursive: true });
  const remote = path.join(root, 'remote.git');
  const decoy = path.join(root, 'decoy.git');
  const hookLog = path.join(root, 'hook.log');
  const decoyHookLog = path.join(root, 'decoy-hook.log');

  const initBare = (dir, log) => {
    execFileSync('git', ['init', '-q', '--bare', dir]);
    mkdirSync(path.join(dir, 'hooks'), { recursive: true });
    // Every ref update the repository accepts is recorded: one line per push that moved the branch.
    writeFileSync(path.join(dir, 'hooks', 'update'), `#!/bin/sh\nprintf '%s %s %s\\n' "$1" "$2" "$3" >> "${log}"\n`);
    chmodSync(path.join(dir, 'hooks', 'update'), 0o755);
  };
  initBare(remote, hookLog);
  if (decoyUrls.length > 0) initBare(decoy, decoyHookLog);

  const urlMappings = [`[url "${remote}"]`, `\tinsteadOf = ${CANONICAL_REPO}`];
  for (const url of decoyUrls) urlMappings.push(`[url "${decoy}"]`, `\tinsteadOf = ${url}`);
  writeFileSync(path.join(dirs.home, '.gitconfig'), `${urlMappings.join('\n')}\n`);

  // Stands in for `gh release download <tag> -R <repo> -D <dir>`: hands out the release fixture.
  writeFileSync(
    path.join(dirs.bin, 'gh'),
    [
      '#!/bin/sh',
      'set -eu',
      '[ "$1" = release ] && [ "$2" = download ] || { echo "fake gh: unsupported call: $*" >&2; exit 2; }',
      'tag=$3',
      'dir=',
      'shift 3',
      'while [ $# -gt 0 ]; do',
      '  case $1 in',
      '    -R) shift 2 ;;',
      '    -D) dir=$2; shift 2 ;;',
      '    *) echo "fake gh: unsupported argument: $1" >&2; exit 2 ;;',
      '  esac',
      'done',
      '[ "$tag" = "$VOICE_TAG" ] && [ -n "$dir" ] || { echo "fake gh: expected the tag and -D <dir>" >&2; exit 2; }',
      'mkdir -p "$dir"',
      'cp "$GH_FIXTURE"/* "$dir"/',
      '',
    ].join('\n'),
  );
  chmodSync(path.join(dirs.bin, 'gh'), 0o755);

  const script = path.join(root, 'step.sh');
  writeFileSync(script, `${stepScript()}\n`);
  // Only what the step declares: nothing from this shell or this machine's git configuration.
  const env = {
    PATH: `${dirs.bin}:${process.env.PATH}`,
    HOME: dirs.home,
    TMPDIR: dirs.tmp,
    LANG: 'C.UTF-8',
    GIT_CONFIG_NOSYSTEM: '1',
    GH_FIXTURE: dirs.release,
    VOICE_TAG: BRANCH,
    GITEE_DIST_REPO: distRepo,
    GITEE_TOKEN: 'test-token',
  };
  const identity = {
    GIT_AUTHOR_NAME: 'lyon-test',
    GIT_AUTHOR_EMAIL: 'lyon-test@example.invalid',
    GIT_COMMITTER_NAME: 'lyon-test',
    GIT_COMMITTER_EMAIL: 'lyon-test@example.invalid',
  };
  const git = (args, cwd) =>
    execFileSync('git', args, { cwd, env: { ...env, ...identity }, stdio: ['ignore', 'pipe', 'pipe'] }).toString();

  return {
    // The GitHub release: its archives and the SHA256SUMS that lists them.
    release(files, sums) {
      const listed = [];
      for (const [name, data] of Object.entries(files)) {
        writeFileSync(path.join(dirs.release, name), data);
        listed.push(`${sha256(data)}  ${name}`);
      }
      writeFileSync(path.join(dirs.release, 'SHA256SUMS'), sums ?? `${listed.join('\n')}\n`);
    },
    // Puts an earlier tree on the branch, as a previous run left it.
    seed(files) {
      const work = path.join(root, 'previous');
      mkdirSync(work);
      git(['init', '-q'], work);
      git(['checkout', '-q', '--orphan', BRANCH], work);
      for (const [name, data] of Object.entries(files)) writeFileSync(path.join(work, name), data);
      git(['add', '-A'], work);
      git(['commit', '-q', '-m', 'previous'], work);
      git(['push', '-q', remote, `HEAD:${REF}`], work);
      writeFileSync(hookLog, '');
    },
    // Pushes a separate commit object to the bare remote and leaves it on `refName`.
    createExtraRef(files, refName) {
      const work = path.join(root, 'extra');
      mkdirSync(work);
      git(['init', '-q'], work);
      git(['checkout', '-q', '--orphan', 'extra'], work);
      for (const [name, data] of Object.entries(files)) writeFileSync(path.join(work, name), data);
      git(['add', '-A'], work);
      git(['commit', '-q', '-m', 'extra'], work);
      const sha = git(['rev-parse', 'HEAD'], work).trim();
      git(['push', '-q', remote, `HEAD:${refName}`], work);
      writeFileSync(hookLog, '');
      return sha;
    },
    // Rejects only live branch updates, after every staging upload has succeeded.
    rejectLiveRef() {
      writeFileSync(
        path.join(remote, 'hooks', 'update'),
        [
          '#!/bin/sh',
          `if [ "$1" = "${REF}" ]; then`,
          '  echo "injected live rejection" >&2',
          '  exit 1',
          'fi',
          `printf '%s %s %s\\n' "$1" "$2" "$3" >> "${hookLog}"`,
          '',
        ].join('\n'),
      );
      chmodSync(path.join(remote, 'hooks', 'update'), 0o755);
    },
    // Replaces the staging ref with `foreignSha` when the live update is pushed.
    replaceStagingWhenLivePushed(stagingRef, foreignSha) {
      const marker = path.join(root, 'replace-marker');
      writeFileSync(
        path.join(remote, 'hooks', 'update'),
        [
          '#!/bin/sh',
          `if [ "$1" = "${REF}" ] && [ ! -f "${marker}" ]; then`,
          `  : > "${marker}"`,
          `  if ! git --git-dir="${remote}" update-ref "${stagingRef}" "${foreignSha}"; then`,
          '    echo "failed to replace staging ref" >&2',
          '    exit 1',
          '  fi',
          'fi',
          `printf '%s %s %s\\n' "$1" "$2" "$3" >> "${hookLog}"`,
          '',
        ].join('\n'),
      );
      chmodSync(path.join(remote, 'hooks', 'update'), 0o755);
    },
    // Accepts `count` staging ref updates, then rejects further staging updates until cleanup deletes it.
    rejectStagingAfter(count) {
      const countFile = path.join(root, 'staging-count');
      writeFileSync(
        path.join(remote, 'hooks', 'update'),
        [
          '#!/bin/sh',
          'is_staging=0',
          'case "$1" in',
          '  refs/heads/*-staging-*) is_staging=1 ;;',
          'esac',
          'if [ "$is_staging" -eq 1 ] && [ "$3" != "0000000000000000000000000000000000000000" ]; then',
          `  n=0; [ ! -f "${countFile}" ] || n=$(cat "${countFile}")`,
          `  if [ "$n" -ge ${count} ]; then`,
          '    echo "injected staging rejection" >&2',
          '    exit 1',
          '  fi',
          `  echo $((n + 1)) > "${countFile}"`,
          'fi',
          `printf '%s %s %s\\n' "$1" "$2" "$3" >> "${hookLog}"`,
          '',
        ].join('\n'),
      );
      chmodSync(path.join(remote, 'hooks', 'update'), 0o755);
    },
    // Moves the live branch to `sha` on the first staging update, simulating a concurrent writer.
    concurrentlyMoveLive(sha) {
      const marker = path.join(root, 'concurrent-marker');
      writeFileSync(
        path.join(remote, 'hooks', 'update'),
        [
          '#!/bin/sh',
          'is_staging=0',
          'case "$1" in',
          '  refs/heads/*-staging-*) is_staging=1 ;;',
          'esac',
          `if [ "$is_staging" -eq 1 ] && [ "$3" != "0000000000000000000000000000000000000000" ] && [ ! -f "${marker}" ]; then`,
          `  : > "${marker}"`,
          `  if ! git --git-dir="${remote}" update-ref "refs/heads/${BRANCH}" "${sha}"; then`,
          '    echo "failed to move live ref concurrently" >&2',
          '    exit 1',
          '  fi',
          'fi',
          `printf '%s %s %s\\n' "$1" "$2" "$3" >> "${hookLog}"`,
          '',
        ].join('\n'),
      );
      chmodSync(path.join(remote, 'hooks', 'update'), 0o755);
    },
    // Runs the step the way the runner does: `bash -e <script>`.
    run: () => spawnSync('bash', ['-e', path.join(root, 'step.sh')], { cwd: root, env, encoding: 'utf8', timeout: 60_000 }),
    allUpdates: () => (existsSync(hookLog) ? readFileSync(hookLog, 'utf8').split('\n').filter(Boolean) : []),
    updates: () =>
      existsSync(hookLog)
        ? readFileSync(hookLog, 'utf8')
            .split('\n')
            .filter(Boolean)
            .filter((line) => line.startsWith(`${REF} `))
        : [],
    decoyUpdates: () =>
      existsSync(decoyHookLog) ? readFileSync(decoyHookLog, 'utf8').split('\n').filter(Boolean) : [],
    remoteSha: () => {
      try {
        return execFileSync('git', ['--git-dir', remote, 'rev-parse', REF]).toString().trim();
      } catch {
        return '';
      }
    },
    refSha: (refName) => {
      try {
        return execFileSync('git', ['--git-dir', remote, 'rev-parse', refName]).toString().trim();
      } catch {
        return '';
      }
    },
    remoteTree: () =>
      execFileSync('git', ['--git-dir', remote, 'ls-tree', '-r', '--name-only', REF]).toString().split('\n').filter(Boolean).sort(),
    remoteRefs: () =>
      execFileSync('git', ['--git-dir', remote, 'for-each-ref', '--format=%(refname)']).toString().split('\n').filter(Boolean).sort(),
    commitFiles: (commit) =>
      execFileSync('git', ['--git-dir', remote, 'diff-tree', '--root', '--no-commit-id', '--name-only', '-r', commit])
        .toString()
        .split('\n')
        .filter(Boolean),
    blobSize: (commit, file) =>
      Number(execFileSync('git', ['--git-dir', remote, 'cat-file', '-s', `${commit}:${file}`]).toString().trim()),
    cleanup: () => rmSync(root, { recursive: true, force: true }),
  };
}

const PREVIOUS = { SHA256SUMS: 'previous checksums\n', 'lyon-voice-v1.tar.bz2.part00': 'previous piece' };

test('OPS-05: trailing slash forms publish to the canonical remote in one atomic update', { timeout: 60_000 }, () => {
  const variants = [
    ['gitee URL trailing slash', 'https://gitee.com/lyon-test/dist/', 'https://gitee.com/lyon-test/dist/.git'],
    ['gitee .git URL trailing slash', 'https://gitee.com/lyon-test/dist.git/', 'https://gitee.com/lyon-test/dist.git/.git'],
    ['owner/repo trailing slash', 'lyon-test/dist/', 'https://gitee.com/lyon-test/dist/.git'],
  ];
  for (const [label, distRepo, wrongUrl] of variants) {
    const box = makeSandbox({ distRepo, decoyUrls: [wrongUrl] });
    try {
      box.seed(PREVIOUS);
      const before = box.remoteSha();
      box.release({ 'lyon-voice-v1.tar.bz2': 'voice model' });
      const run = box.run();
      assert.equal(run.status, 0, `${label}: ${run.stderr}`);
      assert.notEqual(box.remoteSha(), before, `${label}: the canonical branch moved`);
      assert.deepEqual(box.updates(), [`${REF} ${before} ${box.remoteSha()}`], `${label}: one ref update holds the new tree`);
      assert.deepEqual(box.remoteTree(), ['SHA256SUMS', 'lyon-voice-v1.tar.bz2'], `${label}: full tree published`);
      assert.deepEqual(box.decoyUpdates(), [], `${label}: malformed URL was never pushed`);
    } finally {
      box.cleanup();
    }
  }
});

test('OPS-05: a release with no archives is rejected and preserves the live branch', { timeout: 60_000 }, () => {
  const box = makeSandbox();
  try {
    box.seed(PREVIOUS);
    const before = box.remoteSha();
    box.release({ 'notes.txt': 'not an archive' });
    const run = box.run();
    assert.notEqual(run.status, 0, 'the step fails');
    assert.match(run.stderr, /No voice model archives/);
    assert.deepEqual(box.updates(), [], 'nothing was pushed');
    assert.equal(box.remoteSha(), before, 'the published branch is untouched');
    assert.deepEqual(box.remoteTree(), ['SHA256SUMS', 'lyon-voice-v1.tar.bz2.part00']);
  } finally {
    box.cleanup();
  }
});

test('OPS-05: a missing manifest archive is rejected and preserves the live branch', { timeout: 60_000 }, () => {
  const box = makeSandbox();
  try {
    box.seed(PREVIOUS);
    const before = box.remoteSha();
    const sums = [
      `${sha256('voice model')}  lyon-voice-v1.tar.bz2`,
      `${sha256('missing vad model')}  lyon-vad-v1.tar.bz2`,
    ].join('\n');
    box.release({ 'lyon-voice-v1.tar.bz2': 'voice model' }, `${sums}\n`);
    const run = box.run();
    assert.notEqual(run.status, 0, 'the step fails');
    assert.match(`${run.stdout}\n${run.stderr}`, /lyon-vad-v1\.tar\.bz2: FAILED open or read/);
    assert.deepEqual(box.updates(), [], 'nothing was pushed');
    assert.equal(box.remoteSha(), before, 'the published branch is untouched');
    assert.deepEqual(box.remoteTree(), ['SHA256SUMS', 'lyon-voice-v1.tar.bz2.part00']);
  } finally {
    box.cleanup();
  }
});

test('OPS-05: an archive not listed in SHA256SUMS is rejected and preserves the live branch', { timeout: 60_000 }, () => {
  const box = makeSandbox();
  try {
    box.seed(PREVIOUS);
    const before = box.remoteSha();
    box.release(
      { 'lyon-voice-v1.tar.bz2': 'voice model', 'lyon-extra-v1.tar.bz2': 'extra model' },
      `${sha256('voice model')}  lyon-voice-v1.tar.bz2\n`,
    );
    const run = box.run();
    assert.notEqual(run.status, 0, 'the step fails');
    assert.match(run.stderr, /not listed in SHA256SUMS/);
    assert.deepEqual(box.updates(), [], 'nothing was pushed');
    assert.equal(box.remoteSha(), before, 'the published branch is untouched');
    assert.deepEqual(box.remoteTree(), ['SHA256SUMS', 'lyon-voice-v1.tar.bz2.part00']);
  } finally {
    box.cleanup();
  }
});

test('OPS-05: every archive and split piece is published together in one ref update', { timeout: 60_000 }, () => {
  const box = makeSandbox();
  try {
    box.seed(PREVIOUS);
    const before = box.remoteSha();
    box.release({ 'lyon-voice-big.tar.bz2': Buffer.alloc(45 * 1024 * 1024 + 1, 0x5a) });
    const run = box.run();
    assert.equal(run.status, 0, run.stderr);
    assert.deepEqual(box.updates(), [`${REF} ${before} ${box.remoteSha()}`], 'the branch moved once');
    assert.deepEqual(box.remoteTree(), ['SHA256SUMS', 'lyon-voice-big.tar.bz2.part00', 'lyon-voice-big.tar.bz2.part01']);
  } finally {
    box.cleanup();
  }
});

test('OPS-05: a checksum mismatch aborts before anything is pushed', { timeout: 60_000 }, () => {
  const box = makeSandbox();
  try {
    box.seed(PREVIOUS);
    const before = box.remoteSha();
    box.release({ 'lyon-voice-v1.tar.bz2': 'voice model' }, `${sha256('a different voice model')}  lyon-voice-v1.tar.bz2\n`);
    const run = box.run();
    assert.notEqual(run.status, 0, 'the step fails');
    assert.match(`${run.stdout}\n${run.stderr}`, /lyon-voice-v1\.tar\.bz2: FAILED|computed checksum did NOT match/);
    assert.deepEqual(box.updates(), [], 'nothing was pushed');
    assert.equal(box.remoteSha(), before, 'the published branch is untouched');
    assert.deepEqual(box.remoteTree(), ['SHA256SUMS', 'lyon-voice-v1.tar.bz2.part00']);
  } finally {
    box.cleanup();
  }
});

test('OPS-05: a rejected live push after successful staging leaves the previous branch intact', { timeout: 90_000 }, () => {
  const box = makeSandbox();
  try {
    box.seed(PREVIOUS);
    const before = box.remoteSha();
    box.release({ 'lyon-voice-v1.tar.bz2': 'voice model' });
    box.rejectLiveRef();
    const run = box.run();
    assert.notEqual(run.status, 0, 'the step fails');
    assert.match(run.stderr, /injected live rejection/);
    assert.deepEqual(box.updates(), [], 'no live ref update was accepted');
    assert.equal(box.remoteSha(), before, 'the live branch still points at the previous commit');
    assert.deepEqual(box.remoteTree(), ['SHA256SUMS', 'lyon-voice-v1.tar.bz2.part00']);
    const stagingWrites = box
      .allUpdates()
      .filter((line) => line.split(' ')[0].includes('-staging-') && line.split(' ')[2] !== NO_COMMIT);
    assert.equal(stagingWrites.length, 2, 'checksums and the archive were staged before the live rejection');
    assert.deepEqual(box.remoteRefs(), [REF], 'own staging ref is removed after the rejected live push');
  } finally {
    box.cleanup();
  }
});

test('OPS-05: a preexisting staging collision survives and the run does not touch it', { timeout: 60_000 }, () => {
  const box = makeSandbox();
  try {
    box.seed(PREVIOUS);
    const before = box.remoteSha();
    const stagingRef = `refs/heads/${BRANCH}-staging-local-0`;
    const collisionSha = box.createExtraRef({ 'collision.txt': 'existing staging' }, stagingRef);
    box.release({ 'lyon-voice-v1.tar.bz2': 'voice model' });
    const run = box.run();
    assert.notEqual(run.status, 0, 'the run refuses the collision');
    assert.match(run.stderr, /Staging ref already exists/);
    assert.equal(box.refSha(stagingRef), collisionSha, 'the preexisting staging branch survives');
    assert.equal(box.remoteSha(), before, 'the live branch is untouched');
    assert.deepEqual(box.remoteRefs(), [REF, stagingRef].sort());
  } finally {
    box.cleanup();
  }
});

test('OPS-05: a staging ref replaced by another writer survives cleanup', { timeout: 90_000 }, () => {
  const box = makeSandbox();
  try {
    box.seed(PREVIOUS);
    const before = box.remoteSha();
    box.release({ 'lyon-voice-v1.tar.bz2': 'voice model' });
    const stagingRef = `refs/heads/${BRANCH}-staging-local-0`;
    const holderRef = 'refs/heads/foreign-staging-holder';
    const foreignSha = box.createExtraRef({ 'foreign.txt': 'foreign staging' }, holderRef);
    box.replaceStagingWhenLivePushed(stagingRef, foreignSha);
    const run = box.run();
    assert.equal(run.status, 0, run.stderr);
    assert.notEqual(box.remoteSha(), before, 'the live branch was updated');
    assert.deepEqual(box.remoteTree(), ['SHA256SUMS', 'lyon-voice-v1.tar.bz2']);
    assert.equal(box.refSha(stagingRef), foreignSha, 'the replaced staging ref survives cleanup');
    assert.deepEqual(box.remoteRefs(), [REF, holderRef, stagingRef].sort());
    assert.match(run.stderr, /Warning: failed to delete staging ref/);
  } finally {
    box.cleanup();
  }
});

test('OPS-05: malformed SHA256SUMS lines are rejected and preserve the live branch', { timeout: 60_000 }, () => {
  const box = makeSandbox();
  try {
    box.seed(PREVIOUS);
    const before = box.remoteSha();
    const sums = `${sha256('voice model')}  lyon-voice-v1.tar.bz2\nnot a valid checksum line\n`;
    box.release({ 'lyon-voice-v1.tar.bz2': 'voice model' }, sums);
    const run = box.run();
    assert.notEqual(run.status, 0, 'the step fails');
    assert.match(run.stderr, /improperly formatted/);
    assert.deepEqual(box.updates(), [], 'nothing was pushed');
    assert.equal(box.remoteSha(), before, 'the published branch is untouched');
    assert.deepEqual(box.remoteTree(), ['SHA256SUMS', 'lyon-voice-v1.tar.bz2.part00']);
  } finally {
    box.cleanup();
  }
});

test('OPS-05: incompressible chunks upload in bounded staging updates before one live update', { timeout: 120_000 }, () => {
  const box = makeSandbox();
  try {
    box.seed(PREVIOUS);
    const before = box.remoteSha();
    box.release({ 'lyon-incompressible.tar.bz2': randomBytes(46 * 1024 * 1024) });
    const run = box.run();
    assert.equal(run.status, 0, run.stderr);
    const staging = box.allUpdates().map((line) => line.split(' ')).filter(([ref]) => ref.includes('-staging-'));
    const stagingWrites = staging.filter(([, , next]) => next !== NO_COMMIT);
    assert.equal(stagingWrites.length, 3, 'checksums and both split chunks are staged separately');
    assert.equal(new Set(stagingWrites.map(([ref]) => ref)).size, 1, 'all chunks use one staging ref');
    for (const [, , commit] of stagingWrites) {
      const files = box.commitFiles(commit);
      assert.equal(files.length, 1, `staging commit ${commit} carries one file`);
      assert.ok(box.blobSize(commit, files[0]) <= 45 * 1024 * 1024, `${files[0]} is bounded to 45 MiB`);
    }
    const after = box.remoteSha();
    assert.deepEqual(box.updates(), [`${REF} ${before} ${after}`], 'live branch moves once');
    assert.deepEqual(box.remoteRefs(), [REF], 'own staging ref is removed after success');
    assert.deepEqual(box.remoteTree(), [
      'SHA256SUMS',
      'lyon-incompressible.tar.bz2.part00',
      'lyon-incompressible.tar.bz2.part01',
    ]);
  } finally {
    box.cleanup();
  }
});

test('OPS-05: a mid-stage upload failure preserves live and removes only its staging ref', { timeout: 90_000 }, () => {
  const box = makeSandbox();
  try {
    box.seed(PREVIOUS);
    const before = box.remoteSha();
    box.release({ 'lyon-vad-v1.tar.bz2': 'vad model', 'lyon-voice-v1.tar.bz2': 'voice model' });
    box.rejectStagingAfter(1);
    const run = box.run();
    assert.notEqual(run.status, 0, 'the step fails');
    assert.match(run.stderr, /injected staging rejection/);
    assert.deepEqual(box.updates(), [], 'live branch was never updated');
    assert.equal(box.remoteSha(), before, 'live branch stays on the previous commit');
    assert.deepEqual(box.remoteTree(), ['SHA256SUMS', 'lyon-voice-v1.tar.bz2.part00']);
    assert.deepEqual(box.remoteRefs(), [REF], 'own staging ref was deleted after failure');
    const staging = box.allUpdates().filter((line) => line.split(' ')[0].includes('-staging-'));
    assert.ok(staging.some((line) => line.split(' ')[2] === NO_COMMIT), 'staging ref deletion was accepted');
  } finally {
    box.cleanup();
  }
});

test('OPS-05: a concurrent live change wins over the stale lease and staging is cleaned', { timeout: 90_000 }, () => {
  const box = makeSandbox();
  try {
    box.seed(PREVIOUS);
    const before = box.remoteSha();
    box.release({ 'lyon-voice-v1.tar.bz2': 'voice model' });
    const holderRef = 'refs/heads/concurrent-holder';
    const concurrent = {
      SHA256SUMS: 'concurrent checksums\n',
      'lyon-voice-v1.tar.bz2.part00': 'concurrent piece',
    };
    const concurrentSha = box.createExtraRef(concurrent, holderRef);
    box.concurrentlyMoveLive(concurrentSha);
    const run = box.run();
    assert.notEqual(run.status, 0, 'the stale-lease live update is rejected');
    assert.deepEqual(box.updates(), [], 'no live ref update from this run was accepted');
    assert.equal(box.remoteSha(), concurrentSha, 'the concurrent live commit is preserved');
    assert.notEqual(box.remoteSha(), before);
    assert.deepEqual(box.remoteTree(), ['SHA256SUMS', 'lyon-voice-v1.tar.bz2.part00']);
    assert.deepEqual(box.remoteRefs(), [REF, holderRef].sort(), 'staging is removed and the unrelated ref remains');
  } finally {
    box.cleanup();
  }
});
