import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createHash, createHmac } from 'node:crypto';
import http from 'node:http';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
// Namespace import: a test for a function this module does not export yet fails on its own
// instead of stopping the whole file from loading.
import * as oss from './sync-aliyun-oss.mjs';

const { bakeInstaller, signOssPut, syncRelease } = oss;
const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, '..');

test('signOssPut produces valid Aliyun OSS HMAC-SHA1 header', () => {
  const auth = signOssPut({
    accessKeyId: 'LTAI-TEST-ID',
    accessKeySecret: 'TEST-SECRET-KEY',
    bucket: 'my-lyon-bucket',
    objectKey: 'lyon/install.sh',
    contentMd5: '1B2M2Y8AsgTpgAmY7PhCfg==',
    contentType: 'text/x-shellscript; charset=utf-8',
    date: 'Wed, 23 Dec 2026 06:00:00 GMT',
  });
  const expected = createHmac('sha1', 'TEST-SECRET-KEY')
    .update('PUT\n1B2M2Y8AsgTpgAmY7PhCfg==\ntext/x-shellscript; charset=utf-8\nWed, 23 Dec 2026 06:00:00 GMT\n/my-lyon-bucket/lyon/install.sh', 'utf8')
    .digest('base64');
  assert.equal(auth, `OSS LTAI-TEST-ID:${expected}`);
});

test('syncRelease uploads versioned, latest, npm tgz, and mirror-baked installers with verified HMAC & Content-MD5', async () => {
  const received = new Map();
  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => {
      const key = decodeURIComponent(req.url.slice(1));
      if (req.method === 'DELETE') {
        // The sync removes the stale latest/SHA256SUMS before it uploads anything.
        res.writeHead(204);
        res.end();
        return;
      }
      const body = Buffer.concat(chunks);
      const md5 = createHash('md5').update(body).digest('base64');
      assert.equal(req.headers['content-md5'], md5);
      const expectedAuth = signOssPut({
        accessKeyId: 'AK-UNIT',
        accessKeySecret: 'SK-UNIT',
        bucket: 'lyon-cn-mirror',
        objectKey: key,
        contentMd5: md5,
        contentType: req.headers['content-type'],
        date: req.headers['date'],
      });
      assert.equal(req.headers['authorization'], expectedAuth);
      received.set(key, { body, headers: req.headers });
      res.writeHead(200);
      res.end();
    });
  });

  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address();
  const distDir = mkdtempSync(path.join(tmpdir(), 'lyon-oss-test-'));
  try {
    const linuxTar = Buffer.from('fake-tar');
    const windowsZip = Buffer.from('fake-zip');
    writeFileSync(path.join(distDir, 'lyon-linux-x86_64.tar.gz'), linuxTar);
    writeFileSync(path.join(distDir, 'lyon-windows-x86_64.zip'), windowsZip);
    // SHA256SUMS has to describe the archives beside it: the sync verifies it before uploading.
    writeFileSync(
      path.join(distDir, 'SHA256SUMS'),
      `${sha256(linuxTar)}  lyon-linux-x86_64.tar.gz\n${sha256(windowsZip)}  lyon-windows-x86_64.zip\n`,
    );
    mkdirSync(path.join(distDir, 'npm'));
    writeFileSync(path.join(distDir, 'npm', 'lyon-npm-0.31.0-linux-x64.tgz'), Buffer.from('fake-npm'));

    const res = await syncRelease({
      repoRoot,
      distDir,
      tag: 'v0.31.0',
      env: {
        ALIYUN_OSS_ACCESS_KEY_ID: 'AK-UNIT',
        ALIYUN_OSS_ACCESS_KEY_SECRET: 'SK-UNIT',
        ALIYUN_OSS_BUCKET: 'lyon-cn-mirror',
        ALIYUN_OSS_ENDPOINT: 'oss-cn-hangzhou.aliyuncs.com',
        ALIYUN_OSS_PREFIX: 'lyon',
        ALIYUN_OSS_BASE_URL_OVERRIDE: `http://127.0.0.1:${port}`,
      },
    });

    assert.equal(res.publicBase, 'https://lyon-cn-mirror.oss-cn-hangzhou.aliyuncs.com/lyon');
    // Both archives and the checksums file under the tag and under latest/, the
    // tarball under the tag, and both installers: nothing else.
    const expectedKeys = [
      'lyon/releases/download/v0.31.0/lyon-linux-x86_64.tar.gz',
      'lyon/releases/download/v0.31.0/lyon-windows-x86_64.zip',
      'lyon/releases/download/v0.31.0/SHA256SUMS',
      'lyon/releases/download/v0.31.0/lyon-npm-0.31.0-linux-x64.tgz',
      'lyon/releases/latest/download/lyon-linux-x86_64.tar.gz',
      'lyon/releases/latest/download/lyon-windows-x86_64.zip',
      'lyon/releases/latest/download/SHA256SUMS',
      'lyon/install.sh',
      'lyon/install.ps1',
    ];
    assert.equal(res.count, expectedKeys.length);
    assert.deepEqual([...received.keys()].sort(), [...expectedKeys].sort(), 'exactly these objects are uploaded');

    const bakedSh = received.get('lyon/install.sh').body.toString('utf8');
    const bakedPs1 = received.get('lyon/install.ps1').body.toString('utf8');
    assert.ok(bakedSh.includes('https://lyon-cn-mirror.oss-cn-hangzhou.aliyuncs.com/lyon'));
    assert.ok(!bakedSh.includes('https://github.com/king-ly01/lyon'));
    assert.ok(bakedPs1.includes('https://lyon-cn-mirror.oss-cn-hangzhou.aliyuncs.com/lyon'));
    assert.ok(!bakedPs1.includes('https://github.com/king-ly01/lyon'));
  } finally {
    rmSync(distDir, { recursive: true, force: true });
    server.close();
  }
});

test('bakeInstaller rejects template without upstream repo URL', () => {
  assert.throws(() => bakeInstaller('#!/bin/sh\necho hi', 'https://dl.example.com/lyon'));
});

// --- OPS-04: helpers -----------------------------------------------------------------

const sha256 = (data) => createHash('sha256').update(data).digest('hex');
const PUBLIC_BASE = 'https://lyon-cn-mirror.oss-cn-hangzhou.aliyuncs.com/lyon';
const LATEST = 'lyon/releases/latest/download';
const TAGGED = 'lyon/releases/download/v1.0.0';
const UPSTREAM = 'https://github.com/king-ly01/lyon';

// A `sha256sum` listing for { name: content }, in the format the release workflow writes.
function sumsText(files) {
  return `${Object.entries(files).map(([name, data]) => `${sha256(Buffer.from(data))}  ${name}`).join('\n')}\n`;
}

// A dist directory as `gh release download` leaves it. Every top-level file is listed in
// SHA256SUMS unless `sums` overrides the listing.
function makeDist(files, sums) {
  const distDir = mkdtempSync(path.join(tmpdir(), 'lyon-oss-dist-'));
  const listed = {};
  for (const [name, data] of Object.entries(files)) {
    const full = path.join(distDir, name);
    mkdirSync(path.dirname(full), { recursive: true });
    writeFileSync(full, data);
    if (!name.includes('/')) listed[name] = data;
  }
  writeFileSync(path.join(distDir, 'SHA256SUMS'), sums ?? sumsText(listed));
  return distDir;
}

function fakeEnv(baseUrl, extra = {}) {
  return {
    ALIYUN_OSS_ACCESS_KEY_ID: 'AK-UNIT',
    ALIYUN_OSS_ACCESS_KEY_SECRET: 'SK-UNIT',
    ALIYUN_OSS_BUCKET: 'lyon-cn-mirror',
    ALIYUN_OSS_ENDPOINT: 'oss-cn-hangzhou.aliyuncs.com',
    ALIYUN_OSS_PREFIX: 'lyon',
    ALIYUN_OSS_BASE_URL_OVERRIDE: baseUrl,
    ...extra,
  };
}

// A checksums file stored in the bucket must describe the release archives
// stored beside it. npm tarballs sit under the tag too but are not part of the
// release listing, so they are not held against it.
const ARCHIVE_NAME = /\.(tar\.gz|zip)$/;
function contradictions(store) {
  const bad = [];
  for (const [key, sums] of store) {
    if (path.posix.basename(key) !== 'SHA256SUMS') continue;
    const dir = path.posix.dirname(key);
    const listed = new Map();
    for (const line of sums.toString('utf8').split('\n')) {
      const match = /^([0-9a-f]{64})\s+\*?(.+)$/.exec(line.replace(/\r$/, ''));
      if (match) listed.set(match[2], match[1]);
    }
    for (const [other, body] of store) {
      if (other === key || !ARCHIVE_NAME.test(other) || path.posix.dirname(other) !== dir) continue;
      if (listed.get(path.posix.basename(other)) !== sha256(body)) bad.push(other);
    }
  }
  return bad;
}

// In-memory stand-in for the bucket. Every request is applied to `store` and logged to
// `events`. `reply({ method, key, attempt })` returns { status } for a request, or 'hang' to
// leave it unanswered until the client gives up.
async function startFakeOss(reply = () => ({ status: 200 })) {
  const store = new Map();
  const events = [];
  const violations = [];
  const seen = new Map();
  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => {
      const body = Buffer.concat(chunks);
      const method = req.method;
      const key = decodeURIComponent(req.url.slice(1));
      const attempt = (seen.get(`${method} ${key}`) ?? 0) + 1;
      seen.set(`${method} ${key}`, attempt);
      events.push({ method, key, body, headers: req.headers });
      const settle = (status) => {
        if (status < 300) {
          if (method === 'DELETE') store.delete(key);
          else store.set(key, body);
        }
        for (const other of contradictions(store)) {
          violations.push(`${method} ${key} left ${other} at odds with its SHA256SUMS`);
        }
        if (!res.destroyed) {
          res.writeHead(status);
          res.end();
        }
      };
      const answer = reply({ method, key, body, attempt });
      if (answer === 'hang') {
        // A client with no timeout is answered late; one that already gave up is not.
        setTimeout(() => {
          if (!res.destroyed) settle(200);
        }, 1500).unref();
        return;
      }
      settle(answer.status);
    });
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  return {
    store,
    events,
    violations,
    baseUrl: `http://127.0.0.1:${server.address().port}`,
    close: () =>
      new Promise((resolve) => {
        server.closeAllConnections();
        server.close(resolve);
      }),
  };
}

const putsOf = (fake, suffix) => fake.events.filter((e) => e.method === 'PUT' && e.key.endsWith(suffix));
const isSumsKey = (key) => path.posix.basename(key) === 'SHA256SUMS';
// The distinct keys PUT so far, in the order of their first attempt.
const putKeys = (fake) => [...new Set(fake.events.filter((e) => e.method === 'PUT').map((e) => e.key))];
const sorted = (keys) => [...keys].sort();

// Every key a sync uploads for `archives` ({ name: content }) and the npm
// `tarballs` (names): each archive and the checksums file under the tag and
// under latest/, the tarballs under the tag, and both installers at the root.
function uploadedKeys(archives, tarballs = []) {
  return [
    ...[...Object.keys(archives), 'SHA256SUMS'].flatMap((name) => [`${TAGGED}/${name}`, `${LATEST}/${name}`]),
    ...tarballs.map((name) => `${TAGGED}/${name}`),
    'lyon/install.sh',
    'lyon/install.ps1',
  ];
}

// --- OPS-04: publish order -----------------------------------------------------------

test('OPS-04: syncRelease deletes the stale latest/SHA256SUMS first and uploads every SHA256SUMS last', { timeout: 30_000 }, async () => {
  const fake = await startFakeOss();
  const archives = { 'lyon-linux-x86_64.tar.gz': 'new-tar', 'lyon-windows-x86_64.zip': 'new-zip' };
  const distDir = makeDist({ ...archives, 'npm/lyon-npm-1.0.0-linux-x64.tgz': 'new-npm' });
  try {
    // The mirror before this release: an older set under latest/ whose checksums file matches it.
    const oldArchives = { 'lyon-linux-x86_64.tar.gz': 'old-tar', 'lyon-windows-x86_64.zip': 'old-zip' };
    for (const [name, data] of Object.entries(oldArchives)) fake.store.set(`${LATEST}/${name}`, Buffer.from(data));
    fake.store.set(`${LATEST}/SHA256SUMS`, Buffer.from(sumsText(oldArchives)));

    const res = await syncRelease({ repoRoot, distDir, tag: 'v1.0.0', env: fakeEnv(fake.baseUrl) });

    const deletes = fake.events.filter((e) => e.method === 'DELETE');
    assert.equal(fake.events[0]?.method, 'DELETE', 'the first request removes the stale checksums file');
    assert.deepEqual(deletes.map((e) => e.key), [`${LATEST}/SHA256SUMS`]);
    // Signed the way OSS signs a DELETE: no Content-MD5 and no Content-Type.
    const expectedAuth = createHmac('sha1', 'SK-UNIT')
      .update(`DELETE\n\n\n${deletes[0].headers.date}\n/lyon-cn-mirror/${LATEST}/SHA256SUMS`, 'utf8')
      .digest('base64');
    assert.equal(deletes[0].headers.authorization, `OSS AK-UNIT:${expectedAuth}`);

    const puts = fake.events.filter((e) => e.method === 'PUT').map((e) => e.key);
    assert.equal(puts.length, 9, '2 archives x (tagged + latest) + 2 checksums files + 1 tarball + 2 installers');
    assert.equal(res.count, puts.length);
    assert.deepEqual(res.deleted, [`${LATEST}/SHA256SUMS`]);
    const firstSums = puts.findIndex(isSumsKey);
    assert.ok(firstSums > 0, 'archives, tarballs and installers are uploaded before any SHA256SUMS');
    assert.ok(puts.slice(firstSums).every(isSumsKey), 'nothing is uploaded after the first SHA256SUMS');
    assert.equal(puts.at(-1), `${LATEST}/SHA256SUMS`, 'the last key uploaded is latest/SHA256SUMS');
    assert.deepEqual(fake.violations, [], 'at no point could a checksums file disagree with the archives beside it');
    // `npm/` is the fixture path only: the tarball is stored under the tag without it
    // and never under latest/.
    for (const [name, data] of Object.entries({ ...archives, SHA256SUMS: sumsText(archives), 'npm/lyon-npm-1.0.0-linux-x64.tgz': 'new-npm' })) {
      const objectName = name.replace(/^npm\//, '');
      assert.ok(fake.store.get(`${TAGGED}/${objectName}`).equals(Buffer.from(data)), `${TAGGED}/${objectName} holds the new content`);
      if (!name.includes('/')) {
        assert.ok(fake.store.get(`${LATEST}/${objectName}`).equals(Buffer.from(data)), `${LATEST}/${objectName} holds the new content`);
      } else {
        for (const key of [`${LATEST}/${objectName}`, `${LATEST}/${name}`]) {
          assert.equal(fake.store.has(key), false, `${key} is not published: npm tarballs sit under the tag only`);
        }
      }
    }
  } finally {
    rmSync(distDir, { recursive: true, force: true });
    await fake.close();
  }
});

test('OPS-04: planSync keeps every SHA256SUMS last and has nothing to delete when latest is skipped', () => {
  const item = (key, alias) => ({ key, alias, body: Buffer.alloc(0) });
  // puts holds the upload objects themselves, so the plan is compared by key, in order.
  const planKeys = (uploads) => {
    const { deletes, puts } = oss.planSync(uploads);
    return { deletes, puts: puts.map(({ key }) => key) };
  };
  assert.deepEqual(
    planKeys([item(`${LATEST}/SHA256SUMS`, 'latest'), item(`${TAGGED}/SHA256SUMS`), item(`${LATEST}/lyon-linux-x86_64.tar.gz`, 'latest')]),
    { deletes: [`${LATEST}/SHA256SUMS`], puts: [`${LATEST}/lyon-linux-x86_64.tar.gz`, `${TAGGED}/SHA256SUMS`, `${LATEST}/SHA256SUMS`] },
  );
  assert.deepEqual(planKeys([item(`${TAGGED}/SHA256SUMS`), item(`${TAGGED}/lyon-linux-x86_64.tar.gz`)]), {
    deletes: [],
    puts: [`${TAGGED}/lyon-linux-x86_64.tar.gz`, `${TAGGED}/SHA256SUMS`],
  });
});

test('OPS-04: a stale checksums file that cannot be deleted stops the sync before any upload', { timeout: 30_000 }, async () => {
  const fake = await startFakeOss(({ method }) => (method === 'DELETE' ? { status: 403 } : { status: 200 }));
  const distDir = makeDist({ 'lyon-linux-x86_64.tar.gz': 'new-tar' });
  try {
    fake.store.set(`${LATEST}/lyon-linux-x86_64.tar.gz`, Buffer.from('old-tar'));
    fake.store.set(`${LATEST}/SHA256SUMS`, Buffer.from(sumsText({ 'lyon-linux-x86_64.tar.gz': 'old-tar' })));
    await assert.rejects(
      syncRelease({ repoRoot, distDir, tag: 'v1.0.0', env: fakeEnv(fake.baseUrl) }),
      /OSS DELETE .*latest\/download\/SHA256SUMS failed \(403\)/,
    );
    assert.equal(fake.events.filter((e) => e.method === 'PUT').length, 0, 'no archive is uploaded beside a stale checksums file');
    assert.deepEqual(fake.violations, []);
  } finally {
    rmSync(distDir, { recursive: true, force: true });
    await fake.close();
  }
});

// --- OPS-04: timeout and retry -------------------------------------------------------

test('OPS-04: a put that times out twice is retried and succeeds', { timeout: 30_000 }, async () => {
  let unanswered = 2;
  const fake = await startFakeOss(({ method, key }) => {
    if (method === 'PUT' && key === `${TAGGED}/lyon-linux-x86_64.tar.gz` && unanswered > 0) {
      unanswered -= 1;
      return 'hang';
    }
    return { status: 200 };
  });
  const distDir = makeDist({ 'lyon-linux-x86_64.tar.gz': 'tar-bytes', 'lyon-windows-x86_64.zip': 'zip-bytes' });
  try {
    const res = await syncRelease({
      repoRoot,
      distDir,
      tag: 'v1.0.0',
      env: fakeEnv(fake.baseUrl),
      request: { timeoutMs: 400, backoffMs: 1 },
    });
    assert.equal(unanswered, 0, 'two attempts were left unanswered');
    assert.equal(putsOf(fake, `${TAGGED}/lyon-linux-x86_64.tar.gz`).length, 3, 'two timed-out attempts, then a third that succeeds');
    assert.equal(res.count, 8, 'every object was uploaded exactly once in the end');
    assert.ok(fake.store.get(`${TAGGED}/lyon-linux-x86_64.tar.gz`).equals(Buffer.from('tar-bytes')));
    assert.deepEqual(
      sorted(fake.store.keys()),
      sorted(uploadedKeys({ 'lyon-linux-x86_64.tar.gz': 'tar-bytes', 'lyon-windows-x86_64.zip': 'zip-bytes' })),
      'exactly both archives under the tag and latest/, both checksums files and both installers, nothing else',
    );
  } finally {
    rmSync(distDir, { recursive: true, force: true });
    await fake.close();
  }
});

test('OPS-04: a put answered 503 once is retried', { timeout: 30_000 }, async () => {
  const fake = await startFakeOss(({ method, key, attempt }) =>
    method === 'PUT' && key === `${TAGGED}/lyon-linux-x86_64.tar.gz` && attempt === 1 ? { status: 503 } : { status: 200 },
  );
  const distDir = makeDist({ 'lyon-linux-x86_64.tar.gz': 'tar-bytes' });
  try {
    const res = await syncRelease({ repoRoot, distDir, tag: 'v1.0.0', env: fakeEnv(fake.baseUrl), request: { backoffMs: 1 } });
    assert.equal(res.count, 6, 'the archive under the tag and latest/, both checksums files and both installers');
    assert.equal(putsOf(fake, `${TAGGED}/lyon-linux-x86_64.tar.gz`).length, 2, 'one 503, then one success');
    assert.deepEqual(
      sorted(fake.store.keys()),
      sorted(uploadedKeys({ 'lyon-linux-x86_64.tar.gz': 'tar-bytes' })),
      'exactly the expected objects are in the bucket once the retry succeeded, both installers included',
    );
  } finally {
    rmSync(distDir, { recursive: true, force: true });
    await fake.close();
  }
});

test('OPS-04: a put that fails with 400 is not retried and the sync fails', { timeout: 30_000 }, async () => {
  const fake = await startFakeOss(({ method, key }) =>
    method === 'PUT' && key === `${TAGGED}/lyon-linux-x86_64.tar.gz` ? { status: 400 } : { status: 200 },
  );
  const distDir = makeDist({ 'lyon-linux-x86_64.tar.gz': 'new-tar', 'lyon-windows-x86_64.zip': 'new-zip' });
  try {
    // The mirror holds the previous release under latest/ before the run.
    const oldArchives = { 'lyon-linux-x86_64.tar.gz': 'old-tar', 'lyon-windows-x86_64.zip': 'old-zip' };
    for (const [name, data] of Object.entries(oldArchives)) fake.store.set(`${LATEST}/${name}`, Buffer.from(data));
    fake.store.set(`${LATEST}/SHA256SUMS`, Buffer.from(sumsText(oldArchives)));

    await assert.rejects(
      syncRelease({ repoRoot, distDir, tag: 'v1.0.0', env: fakeEnv(fake.baseUrl), request: { backoffMs: 1 } }),
      /OSS PUT .*\/lyon-linux-x86_64\.tar\.gz failed \(400\)/,
    );
    assert.equal(putsOf(fake, `${TAGGED}/lyon-linux-x86_64.tar.gz`).length, 1, 'a 400 is final: there is no second attempt');
    assert.equal(fake.events.filter((e) => e.method === 'PUT').length, 1, 'the sync stops at the first failed upload');
    assert.equal(fake.store.has(`${LATEST}/SHA256SUMS`), false, 'the failed run left no checksums file that could contradict the mirror');
    assert.deepEqual(fake.violations, []);
  } finally {
    rmSync(distDir, { recursive: true, force: true });
    await fake.close();
  }
});

test('OPS-04: only timeouts, 5xx, 429 and dropped connections are retried', () => {
  const http = (status) => Object.assign(new Error(`status ${status}`), { status });
  for (const status of [429, 500, 502, 503, 504]) assert.equal(oss.isTransientError(http(status)), true, `retry ${status}`);
  for (const status of [400, 401, 403, 404, 408, 409, 422]) assert.equal(oss.isTransientError(http(status)), false, `never retry ${status}`);
  const network = (code) => Object.assign(new TypeError('fetch failed'), { cause: Object.assign(new Error(code), { code }) });
  for (const code of ['ECONNRESET', 'EPIPE', 'ETIMEDOUT', 'UND_ERR_SOCKET']) assert.equal(oss.isTransientError(network(code)), true, `retry ${code}`);
  for (const code of ['ENOTFOUND', 'ECONNREFUSED', 'EACCES', 'CERT_HAS_EXPIRED']) assert.equal(oss.isTransientError(network(code)), false, `never retry ${code}`);
  assert.equal(oss.isTransientError(new DOMException('The operation was aborted due to timeout', 'TimeoutError')), true, 'retry a timeout');
  assert.equal(oss.isTransientError(new DOMException('This operation was aborted', 'AbortError')), true, 'retry an aborted request');
  assert.equal(oss.isTransientError(new Error('unrelated')), false, 'an unknown error is not retried');
  assert.equal(oss.isTransientError(null), false);
});

// --- OPS-04: verify before upload ----------------------------------------------------

test('OPS-04: syncRelease aborts without a single request when SHA256SUMS does not match the archives', { timeout: 30_000 }, async (t) => {
  const archives = { 'lyon-linux-x86_64.tar.gz': 'tar-bytes', 'lyon-windows-x86_64.zip': 'zip-bytes' };
  const cases = {
    'a wrong hash': sumsText({ 'lyon-linux-x86_64.tar.gz': 'other-bytes', 'lyon-windows-x86_64.zip': 'zip-bytes' }),
    'an archive missing from the listing': `${sha256('tar-bytes')}  lyon-linux-x86_64.tar.gz\n`,
    'a listed file that is missing': `${sumsText(archives)}${'0'.repeat(64)}  lyon-linux-arm64.tar.gz\n`,
    'a malformed line': 'deadbeef  lyon-linux-x86_64.tar.gz\n',
    'an archive listed twice, even with the right hash': `${sumsText(archives)}${sha256('tar-bytes')}  lyon-linux-x86_64.tar.gz\n`,
    'an empty listing': '',
  };
  for (const [name, sums] of Object.entries(cases)) {
    await t.test(name, async () => {
      const fake = await startFakeOss();
      const distDir = makeDist(archives, sums);
      try {
        await assert.rejects(syncRelease({ repoRoot, distDir, tag: 'v1.0.0', env: fakeEnv(fake.baseUrl) }));
        assert.equal(fake.events.length, 0, 'nothing reached OSS');
      } finally {
        rmSync(distDir, { recursive: true, force: true });
        await fake.close();
      }
    });
  }
});

// --- OPS-04: installers count as mirror installs -------------------------------------

test('OPS-04: the uploaded installers set LYON_INSTALL_SOURCE=mirror before any install code runs', { timeout: 30_000 }, async () => {
  const fake = await startFakeOss();
  const distDir = makeDist({ 'lyon-linux-x86_64.tar.gz': 'tar-bytes' });
  try {
    await syncRelease({ repoRoot, distDir, tag: 'v1.0.0', env: fakeEnv(fake.baseUrl) });
    const bakedSh = fake.store.get('lyon/install.sh').toString('utf8');
    const bakedPs1 = fake.store.get('lyon/install.ps1').toString('utf8');
    const isComment = (line) => line === '' || line.trim().startsWith('#');
    // The index of the line holding the ")" that closes the param( block opened at `from`.
    const closesParam = (lines, from) => {
      let depth = 0;
      for (let i = from; i < lines.length; i += 1) {
        for (const ch of lines[i]) depth += ch === '(' ? 1 : ch === ')' ? -1 : 0;
        if (depth === 0) return i;
      }
      return -1;
    };

    // install.sh: the conditional default is line 2, right after the shebang, so it runs ahead of the
    // first line of installer code. A value the caller exported still wins; unset or empty means mirror.
    const SH_DEFAULT = 'LYON_INSTALL_SOURCE="${LYON_INSTALL_SOURCE:-mirror}"; export LYON_INSTALL_SOURCE';
    const shLines = bakedSh.split('\n');
    assert.match(shLines[0], /^#!/);
    assert.equal(shLines[1], SH_DEFAULT, 'the conditional default is set directly after the shebang');
    assert.equal(shLines.filter((line) => line === SH_DEFAULT).length, 1, 'it is injected exactly once');
    assert.equal(spawnSync('sh', ['-n'], { input: bakedSh }).status, 0, 'the baked install.sh still parses');

    // A shell running a baked installer sees the variable.
    const probe = bakeInstaller(`#!/bin/sh\nprintf '%s\\n' "\${LYON_INSTALL_SOURCE:-github}" # ${UPSTREAM}\n`, PUBLIC_BASE);
    assert.equal(probe.split('\n')[1], SH_DEFAULT, 'the probe is baked the same way');
    const shellEnv = { PATH: process.env.PATH };
    const run = spawnSync('sh', [], { input: probe, encoding: 'utf8', env: shellEnv });
    assert.equal(run.status, 0, run.stderr);
    assert.equal(run.stdout.trim(), 'mirror');
    assert.ok(probe.includes(PUBLIC_BASE) && !probe.includes(UPSTREAM), 'the mirror base URL is still baked in');

    // An explicit value from the caller (e.g. the npm launcher) is not overwritten by the mirror default.
    const override = spawnSync('sh', [], { input: probe, encoding: 'utf8', env: { ...shellEnv, LYON_INSTALL_SOURCE: 'npm' } });
    assert.equal(override.status, 0, override.stderr);
    assert.equal(override.stdout.trim(), 'npm', 'an explicit LYON_INSTALL_SOURCE wins over the mirror default');
    const empty = spawnSync('sh', [], { input: probe, encoding: 'utf8', env: { ...shellEnv, LYON_INSTALL_SOURCE: '' } });
    assert.equal(empty.status, 0, empty.stderr);
    assert.equal(empty.stdout.trim(), 'mirror', 'an empty value counts as unset');

    // install.ps1: a conditional default after param(), which has to stay the first statement, and
    // before the first statement of the script body.
    const PS1_DEFAULT = "if (-not $env:LYON_INSTALL_SOURCE) { $env:LYON_INSTALL_SOURCE = 'mirror' }";
    const ps1Lines = bakedPs1.split(/\r?\n/);
    const ps1At = ps1Lines.indexOf(PS1_DEFAULT);
    assert.ok(ps1At > 0, 'the baked install.ps1 contains the conditional default');
    assert.equal(ps1Lines.filter((line) => line === PS1_DEFAULT).length, 1, 'it is injected exactly once');
    const paramAt = ps1Lines.findIndex((line) => /^param\s*\(/.test(line));
    assert.ok(paramAt >= 0 && paramAt < ps1At, 'param() stays the first statement');
    assert.ok(ps1Lines.slice(0, paramAt).every(isComment), 'only comments precede param()');
    // The whole param(...) block is skipped, however many lines it spans.
    const paramEnd = closesParam(ps1Lines, paramAt);
    assert.ok(paramEnd >= paramAt && paramEnd < ps1At, 'the whole param() block is skipped');
    assert.ok(ps1Lines.slice(paramEnd + 1, ps1At).every(isComment), 'nothing but comments sit between param() and the default');
    assert.equal(ps1At, paramEnd + 1, 'set directly after the param() block');

    // A param() block spanning several lines is skipped as a whole.
    const multiLine = bakeInstaller(`param(\n  [string]$File = ''\n)\n& { }\n# ${UPSTREAM}\n`, PUBLIC_BASE).split('\n');
    assert.deepEqual(multiLine.slice(0, 3), ['param(', "  [string]$File = ''", ')']);
    assert.equal(multiLine[3], PS1_DEFAULT);
    assert.equal(multiLine[4], '& { }');
    assert.equal(multiLine[5], `# ${PUBLIC_BASE}`, 'the mirror base URL is still baked in');

    // After a one-line param() the default is still put on a line of its own.
    const oneLine = bakeInstaller(`param([string]$File = '')\n& { }\n# ${UPSTREAM}\n`, PUBLIC_BASE).split('\n');
    assert.deepEqual(oneLine.slice(0, 3), ["param([string]$File = '')", PS1_DEFAULT, '& { }']);
  } finally {
    rmSync(distDir, { recursive: true, force: true });
    await fake.close();
  }
});

// --- OPS-04: release workflow --------------------------------------------------------

// The lines of one job, from its key up to the next job key.
function jobLines(yml, jobName) {
  const lines = yml.split('\n');
  const start = lines.indexOf(`  ${jobName}:`);
  assert.ok(start >= 0, `${jobName} job exists`);
  let end = lines.findIndex((line, i) => i > start && /^ {2}\S/.test(line));
  if (end < 0) end = lines.length;
  return lines.slice(start, end);
}

test('OPS-04: release.yml verifies every archive before the OSS sync and no longer swallows failures', () => {
  const job = jobLines(readFileSync(path.join(repoRoot, '.github/workflows/release.yml'), 'utf8'), 'aliyun-oss');
  // Compared without their indentation, so the shell content is checked and not its YAML nesting.
  const shell = job.map((line) => line.trim());
  const verify = shell.findIndex((line) => /sha256sum -c SHA256SUMS/.test(line));
  const sync = shell.findIndex((line) => /sync-aliyun-oss\.mjs dist "\$TAG"/.test(line));
  assert.ok(verify >= 0, 'the aliyun-oss job runs `sha256sum -c SHA256SUMS`');
  assert.ok(sync >= 0, 'the aliyun-oss job runs the sync script');
  assert.ok(verify < sync, 'the checksum verification precedes the sync');
  const errexit = shell.findIndex((line) => /^set -euo pipefail\b/.test(line));
  assert.ok(errexit >= 0 && errexit < verify, 'the verification runs under errexit');
  const indent = (line) => line.match(/^\s*/)[0].length;
  assert.equal(indent(job[verify]), indent(job[errexit]), 'the verification sits in the same run block as set -euo pipefail');
  assert.match(
    shell[verify],
    /^\([^()]*sha256sum -c SHA256SUMS[^()]*\)$/,
    'the checksum runs as a standalone subshell: nothing around it on its line can absorb its exit status',
  );
  assert.ok(!job.join('\n').includes('|| true'), 'no command in the job ignores a failure any more');
  assert.equal(
    job.filter((line) => line.trim() !== '').at(-1),
    job[sync],
    'the sync is the last command of the job, so its exit status is the result of the step',
  );
});
