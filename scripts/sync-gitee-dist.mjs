// Builds a clean single-commit distribution tree (all platform archives,
// SHA256SUMS, install.sh, install.ps1, and <1KB anonymous-curl bootstrappers
// get.sh / get.ps1) and force-pushes it to a public Gitee mirror repo.
//
// Why this works on Gitee free tier with zero login required to install:
//   - get.sh / get.ps1 are <1KB so Gitee serves them anonymously via /raw/main/.
//   - git clone --depth=1 on a public Gitee repo works anonymously (no >1MB login wall).
//   - Force-pushing a single orphan commit keeps repo size ~45 MB forever (<500 MB free limit).
//
// Usage:
//   node scripts/sync-gitee-dist.mjs <dist-dir> <tag>
//
// Required env:
//   GITEE_DIST_REPO   e.g. "king-ly01/lyon-dist" (or full https://gitee.com/owner/repo)
//   GITEE_TOKEN       Gitee personal access token (or local git test URL via GITEE_PUSH_URL_OVERRIDE)
//
// Optional env:
//   GITEE_BRANCH      default: "main"
//   GITEE_USERNAME    default: owner part of GITEE_DIST_REPO
import { randomUUID } from 'node:crypto';
import { spawnSync } from 'node:child_process';
import { copyFileSync, mkdirSync, mkdtempSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

export function parseRepoSlug(raw) {
  const s = String(raw || '')
    .trim()
    .replace(/^https?:\/\/gitee\.com\//i, '')
    .replace(/\.git$/i, '')
    .replace(/^\/+|\/+$/g, '');
  if (!/^[A-Za-z0-9._-]+\/[A-Za-z0-9._-]+$/.test(s)) {
    throw new Error(`Invalid GITEE_DIST_REPO (expected owner/repo): ${raw}`);
  }
  return s;
}

export function renderGetSh({ cloneUrl, branch }) {
  return `#!/bin/sh
# China mirror installer for Lyon (no VPN, no Gitee login required)
set -eu
die() { printf 'lyon: %s\\n' "$*" >&2; exit 1; }
command -v git >/dev/null 2>&1 || die '请先安装 git（例如 apt install git / xcode-select --install）'
tmp=$(mktemp -d "\${TMPDIR:-/tmp}/lyon-gitee.XXXXXXXX")
trap 'rm -rf "$tmp"' EXIT
trap 'exit 1' HUP INT TERM
git clone --depth=1 --branch "${branch}" "${cloneUrl}" "$tmp/dist"
LYON_INSTALL_SOURCE=gitee sh "$tmp/dist/install.sh" "$tmp/dist"
`;
}

export function renderGetPs1({ cloneUrl, branch }) {
  return `# China mirror installer for Lyon (no VPN, no Gitee login required)
& {
    $ErrorActionPreference = 'Stop'
    if (!(Get-Command git -ErrorAction SilentlyContinue)) {
        throw '请先安装 Git for Windows（https://git-scm.com/download/win）后重试。'
    }
    $tmp = Join-Path $env:TEMP ("lyon-gitee-" + [guid]::NewGuid().ToString('N').Substring(0, 8))
    try {
        & git clone --depth=1 --branch "${branch}" "${cloneUrl}" $tmp
        if ($LASTEXITCODE -ne 0) { throw 'git clone 失败，请检查网络连接' }
        $env:LYON_INSTALL_SOURCE = 'gitee'
        $installScript = [IO.File]::ReadAllText((Join-Path $tmp 'install.ps1'), [Text.Encoding]::UTF8)
        & ([scriptblock]::Create($installScript)) $tmp
    } finally {
        if (Test-Path -LiteralPath $tmp) { Remove-Item -Recurse -Force -LiteralPath $tmp -ErrorAction SilentlyContinue }
    }
}
`;
}

export function renderDistReadme({ slug, branch, tag }) {
  const rawBase = `https://gitee.com/${slug}/raw/${branch}`;
  const cloneUrl = `https://gitee.com/${slug}.git`;
  return `# Lyon 中国大陆镜像仓库（${tag}）

本仓库由 [king-ly01/lyon](https://github.com/king-ly01/lyon) GitHub Actions 自动同步，仅保留最新一个发布版本的编译产物与校验和（\`SHA256SUMS\`），国内免梯子、免登录 Gitee 即可一行安装。

## 一行安装（国内免梯子、免登录）

**Windows（PowerShell 5.1+ / pwsh）**

\`\`\`powershell
irm ${rawBase}/get.ps1 | iex
\`\`\`

**Linux / macOS / HarmonyOS PC**

\`\`\`sh
curl -fsSL ${rawBase}/get.sh | sh
\`\`\`

> 若目标机器未安装 \`curl\`，也可以直接用 \`git\`：
> \`git clone --depth=1 --branch ${branch} ${cloneUrl} /tmp/lyon-dist && sh /tmp/lyon-dist/install.sh /tmp/lyon-dist\`
`;
}

function runGit(args, { cwd, env, redact = [] }) {
  const { GITEE_TOKEN, LYON_DIST_PASSWORD, LYON_DIST_USERNAME, GIT_ASKPASS, ...baseEnv } = process.env;
  const res = spawnSync('git', args, {
    cwd,
    env: { ...baseEnv, GIT_TERMINAL_PROMPT: '0', ...env },
    encoding: 'utf8',
  });
  if (res.status !== 0) {
    let detail = `${res.stdout || ''}\n${res.stderr || ''}`.trim();
    for (const secret of redact) {
      if (secret) detail = detail.replaceAll(secret, '***');
    }
    throw new Error(`git ${args[0]} failed (${res.status}): ${detail}`);
  }
  return res.stdout;
}

export function stageScripts({ repoRoot, distDir, stageDir, slug, branch, tag, cloneUrlOverride }) {
  const cloneUrl = cloneUrlOverride || `https://gitee.com/${slug}.git`;
  const files = readdirSync(distDir).sort().filter((name) => {
    const full = path.join(distDir, name);
    if (!statSync(full).isFile()) return false;
    return name === 'SHA256SUMS' || name.endsWith('.tar.gz') || name.endsWith('.zip');
  });
  if (!files.includes('SHA256SUMS')) {
    throw new Error(`Missing SHA256SUMS in ${distDir}`);
  }
  copyFileSync(path.join(distDir, 'SHA256SUMS'), path.join(stageDir, 'SHA256SUMS'));
  copyFileSync(path.join(repoRoot, 'install.sh'), path.join(stageDir, 'install.sh'));
  copyFileSync(path.join(repoRoot, 'install.ps1'), path.join(stageDir, 'install.ps1'));
  writeFileSync(path.join(stageDir, 'get.sh'), renderGetSh({ cloneUrl, branch }), { mode: 0o755 });
  writeFileSync(path.join(stageDir, 'get.ps1'), renderGetPs1({ cloneUrl, branch }), 'utf8');
  writeFileSync(path.join(stageDir, 'README.md'), renderDistReadme({ slug, branch, tag }), 'utf8');
  return files.filter((f) => f !== 'SHA256SUMS');
}

export function syncGiteeDist({ repoRoot, distDir, tag, env = process.env }) {
  const slug = parseRepoSlug(env.GITEE_DIST_REPO);
  const branch = String(env.GITEE_BRANCH || 'main').trim();
  if (!/^[A-Za-z0-9._/-]+$/.test(branch)) {
    throw new Error(`Invalid GITEE_BRANCH: ${branch}`);
  }
  if (!/^v[0-9A-Za-z._+-]+$/.test(tag)) {
    throw new Error(`Invalid release tag: ${tag}`);
  }
  const pushOverride = env.GITEE_PUSH_URL_OVERRIDE || '';
  const token = String(env.GITEE_TOKEN || '').trim();
  if (!pushOverride && !token) {
    throw new Error('GITEE_TOKEN is required');
  }
  const owner = slug.split('/')[0];
  const username = String(env.GITEE_USERNAME || owner).trim();

  const stageDir = mkdtempSync(path.join(tmpdir(), 'lyon-gitee-sync-'));
  try {
    const archives = stageScripts({
      repoRoot,
      distDir,
      stageDir,
      slug,
      branch,
      tag,
      cloneUrlOverride: env.GITEE_CLONE_URL_OVERRIDE || '',
    });

    const pushUrl = pushOverride || `https://gitee.com/${slug}.git`;
    const auth = {};
    if (!pushOverride) {
      const helper = path.join(stageDir, '.git', 'lyon-askpass');
      Object.assign(auth, { GIT_ASKPASS: helper, LC_ALL: 'C', LYON_DIST_USERNAME: username, LYON_DIST_PASSWORD: token });
    }
    const pushBaseArgs = [
      '-c', 'credential.helper=',
      '-c', 'http.followRedirects=false',
      '-c', 'http.version=HTTP/1.1',
      '-c', 'http.postBuffer=524288000',
      '-c', 'pack.compression=0',
      '-c', 'http.lowSpeedLimit=1000',
      '-c', 'http.lowSpeedTime=120',
      'push',
    ];
    const redact = [token, encodeURIComponent(token)];

    // 1. Push incrementally to a staging ref so `main` stays 100% atomic (never half-synced
    //    missing macOS/Windows archives while Gitee is uploading). Once all archives land,
    //    atomically flip `refs/heads/${branch}` in <1s and delete the staging ref.
    const stagingRef = `refs/heads/staging-sync-${randomUUID()}`;
    function send(...args) {
      for (let attempt = 0; ; attempt++) {
        try {
          runGit([...pushBaseArgs, ...args], { cwd: stageDir, env: auth, redact });
          return;
        } catch (error) {
          if (attempt >= 5 || !/HTTP (?:429|5\d\d)|timed out|connection reset|returned error: (?:429|5\d\d)|could not resolve host|failed to connect|could not connect|TLS|GnuTLS|RPC failed|unexpected disconnect|early EOF/i.test(error.message)) throw error;
          Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 2000 * 2 ** attempt);
        }
      }
    }
    runGit(['init', '-b', branch], { cwd: stageDir });
    if (auth.GIT_ASKPASS) {
      writeFileSync(auth.GIT_ASKPASS, `#!/bin/sh
case "$1" in
  Username*) printf '%s\\n' "$LYON_DIST_USERNAME" ;;
  Password*) printf '%s\\n' "$LYON_DIST_PASSWORD" ;;
  *) exit 1 ;;
esac
`, { mode: 0o700 });
    }
    runGit(['config', 'user.name', 'Lyon Release Bot'], { cwd: stageDir });
    runGit(['config', 'user.email', 'release-bot@users.noreply.github.com'], { cwd: stageDir });
    runGit(['add', '-A'], { cwd: stageDir });
    runGit(['commit', '-m', `release: Lyon ${tag} (installers & checksums)`], { cwd: stageDir });
    let t0 = Date.now();
    let primaryError;
    try {
      send('--force', pushUrl, `HEAD:${stagingRef}`);
      console.log(`  staged scripts & SHA256SUMS in ${((Date.now() - t0) / 1000).toFixed(1)}s`);

      // 2. Push one platform archive (~5-8 MB) per commit to stagingRef so Gitee never throttles.
      for (const name of archives) {
        const src = path.join(distDir, name);
        const mb = (statSync(src).size / (1024 * 1024)).toFixed(1);
        copyFileSync(src, path.join(stageDir, name));
        runGit(['add', name], { cwd: stageDir });
        runGit(['commit', '-m', `release: Lyon ${tag} (${name})`], { cwd: stageDir });
        t0 = Date.now();
        send(pushUrl, `HEAD:${stagingRef}`);
        console.log(`  staged ${name} (${mb} MiB) in ${((Date.now() - t0) / 1000).toFixed(1)}s`);
      }

      // 3. Atomic swap: publish complete tree (all platforms + scripts) to `branch` in one instant ref update.
      t0 = Date.now();
      send('--force', pushUrl, `HEAD:refs/heads/${branch}`);
    } catch (error) {
      primaryError = error;
      throw error;
    } finally {
      try {
        send(pushUrl, `:${stagingRef}`);
      } catch (cleanup) {
        if (!primaryError) throw cleanup;
        primaryError.message += `; staging cleanup failed: ${cleanup.message}`;
      }
    }
    console.log(`  published complete ${tag} to ${branch} atomically in ${((Date.now() - t0) / 1000).toFixed(1)}s`);

    return {
      slug,
      branch,
      tag,
      fileCount: archives.length + 1,
      getShUrl: `https://gitee.com/${slug}/raw/${branch}/get.sh`,
      getPs1Url: `https://gitee.com/${slug}/raw/${branch}/get.ps1`,
    };
  } finally {
    rmSync(stageDir, { recursive: true, force: true });
  }
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  const [distArg, tag] = process.argv.slice(2);
  if (!distArg || !tag) {
    console.error('usage: node scripts/sync-gitee-dist.mjs <dist-dir> <tag>');
    process.exit(2);
  }
  const here = path.dirname(fileURLToPath(import.meta.url));
  const repoRoot = path.resolve(here, '..');
  const distDir = path.resolve(distArg);
  const out = syncGiteeDist({ repoRoot, distDir, tag });
  console.log(`Synced Lyon ${out.tag} (${out.fileCount} release files) to gitee.com/${out.slug} (${out.branch})`);
  console.log(`  Linux/macOS/HarmonyOS: curl -fsSL ${out.getShUrl} | sh`);
  console.log(`  Windows PowerShell:    irm ${out.getPs1Url} | iex`);
}
