#!/usr/bin/env node
// Launcher for the native lyon binary. Resolution order:
//   1. LYON_BIN (explicit path, for tests and vendored layouts)
//   2. vendor/<platform>/lyon[.exe] next to this package (offline installs)
//   3. optional platform package @king-ly01/lyon-<platform>
//   4. a clear error telling the user how to install offline.
'use strict';
const { spawn } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');

function detect() {
  const os = process.platform;
  const cpu = os === 'darwin' && process.arch === 'arm64' ? 'arm64' : process.arch;
  if (!['linux', 'darwin', 'win32'].includes(os) || !['x64', 'arm64'].includes(cpu)) {
    throw new Error(`lyon: unsupported platform ${os}-${process.arch}`);
  }
  const name = os === 'win32' ? 'win32' : os;
  let libc = '';
  if (os === 'linux' && process.report && typeof process.report.getReport === 'function') {
    try {
      const glibc = process.report.getReport().header.glibcVersionRuntime;
      if (!glibc) libc = '-musl';
    } catch { /* keep glibc */ }
  }
  return { key: `${name}-${cpu}${libc}`, exe: os === 'win32' ? 'lyon.exe' : 'lyon' };
}

function candidates(p) {
  const here = path.resolve(__dirname, '..');
  return [
    path.join(here, 'vendor', p.key, p.exe),
    path.join(here, 'vendor', p.exe),
    path.join(here, '..', `lyon-${p.key}`, 'vendor', p.key, p.exe),
    path.join(here, '..', `lyon-${p.key}`, p.exe),
  ];
}

function resolve() {
  if (process.env.LYON_BIN) return process.env.LYON_BIN;
  const p = detect();
  for (const file of candidates(p)) {
    try { if (fs.statSync(file).isFile()) return file; } catch { /* next */ }
  }
  throw new Error(
    `lyon: no native binary for ${p.key}.\n` +
    'Reinstall to fetch the platform package (npm i -g @king-ly01/lyon), or install offline:\n' +
    '  npm i -g ./lyon-npm-<version>-<platform>.tgz   (see the release assets)',
  );
}

if (require.main === module) {
  let bin;
  try { bin = resolve(); } catch (error) { process.stderr.write(`${error.message}\n`); process.exit(1); }
  const child = spawn(bin, process.argv.slice(2), { stdio: 'inherit' });
  const handlers = new Map();
  for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
    const forward = () => { if (child.exitCode === null && child.signalCode === null) child.kill(signal); };
    handlers.set(signal, forward);
    process.on(signal, forward);
  }
  child.once('error', error => { process.stderr.write(`${error.message}\n`); process.exitCode = 1; });
  child.once('close', (code, signal) => {
    for (const [sig, forward] of handlers) process.removeListener(sig, forward);
    if (signal && process.platform !== 'win32') process.kill(process.pid, signal);
    else process.exitCode = code ?? 1;
  });

}

module.exports = { detect, candidates, resolve };
