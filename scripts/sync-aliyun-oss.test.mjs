import assert from 'node:assert/strict';
import { createHash, createHmac } from 'node:crypto';
import http from 'node:http';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { bakeInstaller, signOssPut, syncRelease } from './sync-aliyun-oss.mjs';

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
      const body = Buffer.concat(chunks);
      const md5 = createHash('md5').update(body).digest('base64');
      assert.equal(req.headers['content-md5'], md5);
      const key = decodeURIComponent(req.url.slice(1));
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
    writeFileSync(path.join(distDir, 'lyon-linux-x86_64.tar.gz'), Buffer.from('fake-tar'));
    writeFileSync(path.join(distDir, 'lyon-windows-x86_64.zip'), Buffer.from('fake-zip'));
    writeFileSync(path.join(distDir, 'SHA256SUMS'), 'deadbeef  lyon-linux-x86_64.tar.gz\n');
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
    for (const expectedKey of [
      'lyon/releases/download/v0.31.0/lyon-linux-x86_64.tar.gz',
      'lyon/releases/download/v0.31.0/lyon-windows-x86_64.zip',
      'lyon/releases/download/v0.31.0/SHA256SUMS',
      'lyon/releases/download/v0.31.0/lyon-npm-0.31.0-linux-x64.tgz',
      'lyon/releases/latest/download/lyon-linux-x86_64.tar.gz',
      'lyon/releases/latest/download/lyon-windows-x86_64.zip',
      'lyon/releases/latest/download/SHA256SUMS',
      'lyon/install.sh',
      'lyon/install.ps1',
    ]) {
      assert.ok(received.has(expectedKey), `missing uploaded key ${expectedKey}`);
    }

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
