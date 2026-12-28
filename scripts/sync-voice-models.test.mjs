import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { existsSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, '..');
const BRANCH = 'voice-models-v1';
const REF = `refs/heads/${BRANCH}`;
const NO_COMMIT = '0'.repeat(40);
// The workflow derives its push URL from GITEE_DIST_REPO. A sandbox registers that exact URL as
// an alias of a bare repository in a temporary directory, so every push goes to a local path.
const GITEE_DIST_REPO = 'https://gitee.com/lyon-test/dist.git';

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

function makeSandbox() {
  const root = mkdtempSync(path.join(tmpdir(), 'lyon-voice-sync-'));
  const dirs = Object.fromEntries(['home', 'tmp', 'bin', 'release'].map((name) => [name, path.join(root, name)]));
  for (const dir of Object.values(dirs)) mkdirSync(dir, { recursive: true });
  const remote = path.join(root, 'remote.git');
  const hookLog = path.join(root, 'hook.log');

  execFileSync('git', ['init', '-q', '--bare', remote]);
  mkdirSync(path.join(remote, 'hooks'), { recursive: true });
  // Every ref update the repository accepts is recorded: one line per push that moved the branch.
  writeFileSync(path.join(remote, 'hooks', 'update'), `#!/bin/sh\nprintf '%s %s %s\\n' "$1" "$2" "$3" >> "${hookLog}"\n`);
  chmodSync(path.join(remote, 'hooks', 'update'), 0o755);
  writeFileSync(path.join(dirs.home, '.gitconfig'), `[url "${remote}"]\n\tinsteadOf = "${GITEE_DIST_REPO}"\n`);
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
    GITEE_DIST_REPO,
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
    // Runs the step the way the runner does: `bash -e <script>`.
    run: () => spawnSync('bash', ['-e', path.join(root, 'step.sh')], { cwd: root, env, encoding: 'utf8', timeout: 60_000 }),
    updates: () =>
      existsSync(hookLog)
        ? readFileSync(hookLog, 'utf8')
            .split('\n')
            .filter(Boolean)
            .filter((line) => line.startsWith(`${REF} `))
        : [],
    remoteSha: () => {
      try {
        return git(['rev-parse', REF], remote).trim();
      } catch {
        return '';
      }
    },
    remoteTree: () => git(['ls-tree', '-r', '--name-only', REF], remote).split('\n').filter(Boolean).sort(),
    cleanup: () => rmSync(root, { recursive: true, force: true }),
  };
}

const PREVIOUS = { SHA256SUMS: 'previous checksums\n', 'lyon-voice-v1.tar.bz2.part00': 'previous piece' };

// --- OPS-05: the workflow text -------------------------------------------------------

test('OPS-05: sync-voice-models.yml verifies strict checksums, uploads bounded chunks to a unique staging ref, and updates live with one force-with-lease push', () => {
  const step = stepScript();
  const lines = step.split('\n');
  const at = (pattern) => lines.findIndex((line) => pattern.test(line));
  const verify = at(/sha256sum --strict -c SHA256SUMS/);
  const stagingRef = at(/STAGING_REF="refs\/heads\/\$\{VOICE_TAG\}-staging-/);
  const stagingPushes = lines.flatMap((line, i) => (/git push .*STAGING_REF/.test(line) ? [i] : []));
  const livePushes = lines.flatMap((line, i) =>
    /git push .*--force-with-lease=refs\/heads\/\$\{VOICE_TAG\}:\$\{remote_sha\}/.test(line) ? [i] : [],
  );
  assert.ok(verify >= 0, 'every archive is verified with strict checksum mode');
  assert.ok(stagingRef >= 0, 'a unique staging ref is derived for this run');
  assert.ok(stagingPushes.length >= 1, 'chunks are pushed to the staging ref');
  assert.equal(livePushes.length, 1, 'the live branch is updated by a single push');
  assert.ok(livePushes[0] > stagingRef, 'the live update happens after the staging ref is set up');
  assert.match(step, /trap cleanup EXIT/, 'a cleanup trap owns the staging ref');
  assert.match(step, /--force-with-lease=\$\{STAGING_REF\}:/, 'staging creation is leased against absence');
  assert.match(step, /--force-with-lease=\$\{STAGING_REF\}:\$\{staging_sha\}/, 'staging updates and cleanup use the last owned staging SHA');
  assert.match(
    step,
    /git push "--force-with-lease=\$\{STAGING_REF\}:\$\{staging_sha\}" "\$REMOTE" ":\$\{STAGING_REF\}"/,
    'cleanup deletes only its leased staging ref',
  );
  assert.doesNotMatch(step, /--force(?!-with-lease)/, 'no plain --force remains');
  assert.ok(!step.includes('|| true'), 'no command ignores a failure');
});

// --- OPS-05: what the step does, run against a local repository -----------------------

test('OPS-05: a re-sync replaces the previous branch content in one ref update that holds every file', { timeout: 60_000 }, () => {
  const box = makeSandbox();
  try {
    box.seed(PREVIOUS);
    const before = box.remoteSha();
    assert.notEqual(before, '');
    box.release({ 'lyon-voice-v1.tar.bz2': 'voice model', 'lyon-vad-v1.tar.bz2': 'vad model' });

    const run = box.run();

    assert.equal(run.status, 0, run.stderr);
    const after = box.remoteSha();
    assert.deepEqual(box.updates(), [`${REF} ${before} ${after}`], 'the branch moved once, straight to the new commit');
    assert.deepEqual(box.remoteTree(), ['SHA256SUMS', 'lyon-vad-v1.tar.bz2', 'lyon-voice-v1.tar.bz2'], 'the published commit holds the whole new tree and nothing of the old one');
    assert.match(run.stdout, /synced cleanly/);
  } finally {
    box.cleanup();
  }
});

test('OPS-05: the first publish creates the branch once', { timeout: 60_000 }, () => {
  const box = makeSandbox();
  try {
    box.release({ 'lyon-voice-v1.tar.bz2': 'voice model' });
    const run = box.run();
    assert.equal(run.status, 0, run.stderr);
    assert.deepEqual(box.updates(), [`${REF} ${NO_COMMIT} ${box.remoteSha()}`]);
    assert.deepEqual(box.remoteTree(), ['SHA256SUMS', 'lyon-voice-v1.tar.bz2']);
  } finally {
    box.cleanup();
  }
});

test('OPS-05: an archive over 45 MB is published together with all of its pieces', { timeout: 60_000 }, () => {
  const box = makeSandbox();
  try {
    box.release({ 'lyon-voice-big.tar.bz2': Buffer.alloc(45 * 1024 * 1024 + 1, 0x5a) });
    const run = box.run();
    assert.equal(run.status, 0, run.stderr);
    assert.equal(box.updates().length, 1);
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
    assert.match(run.stdout, /lyon-voice-v1\.tar\.bz2: FAILED/);
    assert.match(run.stderr, /WARNING: 1 computed checksum did NOT match/);
    assert.deepEqual(box.updates(), [], 'nothing was pushed');
    assert.equal(box.remoteSha(), before, 'the published branch is untouched');
  } finally {
    box.cleanup();
  }
});
