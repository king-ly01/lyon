// Builds offline npm tarballs: node scripts/pack-npm.mjs [<dist-dir>]
// Reads lyon-<platform>[-musl].(tar.gz|zip) from <dist-dir> (default ./dist) and writes
//   <dist-dir>/npm/@king-ly01-lyon-<version>.tgz        launcher only (optionalDependencies kept)
//   <dist-dir>/npm/lyon-npm-<version>-<platform>.tgz    launcher + vendor/<platform>/, no registry needed
// so `npm i -g ./lyon-npm-0.31.0-linux-x64.tgz` installs with zero network access.
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync, cpSync, statSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, '..');
const dist = path.resolve(process.argv[2] || path.join(root, 'dist'));
const version = /version\s*=\s*"([^"]+)"/.exec(readFileSync(path.join(root, 'Cargo.toml'), 'utf8'))[1];

const PLATFORMS = {
  'lyon-linux-x86_64.tar.gz': 'linux-x64',
  'lyon-linux-x86_64-musl.tar.gz': 'linux-x64-musl',
  'lyon-linux-arm64.tar.gz': 'linux-arm64',
  'lyon-linux-arm64-musl.tar.gz': 'linux-arm64-musl',
  'lyon-macos-arm64.tar.gz': 'darwin-arm64',
  'lyon-macos-x86_64.tar.gz': 'darwin-x64',
  'lyon-windows-x86_64.zip': 'win32-x64',
};

const out = path.join(dist, 'npm');
mkdirSync(out, { recursive: true });
const pkgDir = path.join(root, 'npm', 'lyon');
const base = JSON.parse(readFileSync(path.join(pkgDir, 'package.json'), 'utf8'));
if (base.version !== version) throw new Error(`npm/lyon/package.json is ${base.version}, Cargo.toml is ${version}`);

function pack(dir, name) {
  const packDir = mkdtempSync(path.join(tmpdir(), 'lyon-npm-pack-'));
  const res = spawnSync('npm', ['pack', '--json', '--ignore-scripts', dir], { encoding: 'utf8', cwd: packDir });
  if (res.status !== 0) throw new Error(res.stderr);
  // npm <=10 prints an array; npm 12 prints an object keyed by package name.
  const json = JSON.parse(res.stdout || '{}');
  const packed = (Array.isArray(json) ? json[0] : Object.values(json)[0])?.filename;
  if (!packed) throw new Error(`npm pack produced no tarball for ${dir}`);
  cpSync(path.join(packDir, packed), path.join(out, name));
  rmSync(packDir, { recursive: true, force: true });
  console.log(`${name}  ${statSync(path.join(out, name)).size} bytes`);
}

function stage() {
  const dir = mkdtempSync(path.join(tmpdir(), 'lyon-npm-'));
  cpSync(pkgDir, dir, { recursive: true });
  return dir;
}

const launcher = stage();
pack(launcher, `@king-ly01-lyon-${version}.tgz`);
rmSync(launcher, { recursive: true, force: true });

function extract(archive, exe) {
  if (archive.endsWith('.zip')) {
    const dir = path.dirname(exe);
    const res = spawnSync('unzip', ['-o', '-q', archive, '-d', dir], { encoding: 'utf8' });
    if (res.status !== 0) throw new Error(res.stderr);
    if (path.join(dir, 'lyon.exe') !== exe) cpSync(path.join(dir, 'lyon.exe'), exe);
    return;
  }
  // tar: stream the single member to disk; archive paths never touch the filesystem.
  const res = spawnSync('tar', ['-xOzf', archive, 'lyon-rust'], { maxBuffer: 1 << 30 });
  if (res.status !== 0 || !res.stdout.length) throw new Error(`tar failed for ${archive}`);
  writeFileSync(exe, res.stdout, { mode: 0o755 });
}

let built = 0;
for (const [asset, platform] of Object.entries(PLATFORMS)) {
  const archive = path.join(dist, asset);
  if (!existsSync(archive)) { console.log(`skip ${platform}: ${asset} missing`); continue; }
  const [os, cpu] = platform.split('-');
  const exe = platform.startsWith('win32') ? 'lyon.exe' : 'lyon';
  const { optionalDependencies, ...manifest } = base;

  // 1. `@king-ly01/lyon-<platform>`: what a registry install of the launcher resolves to.
  const platformDir = stage();
  const vendor = path.join(platformDir, 'vendor', platform);
  mkdirSync(vendor, { recursive: true });
  rmSync(path.join(platformDir, 'bin'), { recursive: true, force: true });
  extract(archive, path.join(vendor, exe));
  writeFileSync(path.join(platformDir, 'package.json'), JSON.stringify({
    name: `@king-ly01/lyon-${platform}`, version, description: `Lyon native binary (${platform})`,
    license: manifest.license, repository: manifest.repository, files: ['vendor'], os: [os], cpu: [cpu],
  }, null, 2) + '\n');
  pack(platformDir, `king-ly01-lyon-${platform}-${version}.tgz`);
  rmSync(platformDir, { recursive: true, force: true });

  // 2. Offline bundle: launcher + vendor/<platform>/, no optionalDependencies, no registry.
  const bundleDir = stage();
  writeFileSync(path.join(bundleDir, 'package.json'), JSON.stringify(manifest, null, 2) + '\n');
  const bundleExe = path.join(bundleDir, 'vendor', platform, exe);
  mkdirSync(path.dirname(bundleExe), { recursive: true });
  extract(archive, bundleExe);
  pack(bundleDir, `lyon-npm-${version}-${platform}.tgz`);
  rmSync(bundleDir, { recursive: true, force: true });
  built++;
}

if (!built) throw new Error(`no platform archives in ${dist}`);
