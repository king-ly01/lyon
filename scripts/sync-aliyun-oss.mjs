// Syncs a Lyon release directory (archives, SHA256SUMS, npm tarballs, and
// mirror-configured install.sh / install.ps1) to Aliyun OSS using only Node.js
// built-ins (no third-party dependencies).
//
// Usage:
//   node scripts/sync-aliyun-oss.mjs <dist-dir> <tag>
//
// Required env:
//   ALIYUN_OSS_ACCESS_KEY_ID
//   ALIYUN_OSS_ACCESS_KEY_SECRET
//   ALIYUN_OSS_BUCKET
//   ALIYUN_OSS_ENDPOINT        e.g. oss-cn-hangzhou.aliyuncs.com (host only, or https://...)
//
// Optional env:
//   ALIYUN_OSS_PREFIX          default: "lyon" (set "" for bucket root)
//   ALIYUN_OSS_PUBLIC_URL      custom HTTPS base URL (e.g. https://dl.example.com/lyon)
//                              default: https://<bucket>.<endpoint>[/<prefix>]
//   ALIYUN_OSS_SKIP_LATEST     "1" to only upload releases/download/<tag>/
//   ALIYUN_OSS_BASE_URL_OVERRIDE  (tests only) local http://127.0.0.1:<port> endpoint
import { createHash, createHmac } from 'node:crypto';
import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const UPSTREAM_REPO = 'https://github.com/king-ly01/lyon';

export function normalizeEndpoint(raw) {
  const trimmed = String(raw || '').trim().replace(/^https?:\/\//i, '').replace(/\/+$/, '');
  if (!trimmed || /[\s/?#@]/.test(trimmed)) {
    throw new Error(`Invalid ALIYUN_OSS_ENDPOINT: ${raw}`);
  }
  return trimmed;
}

export function normalizePrefix(raw) {
  if (raw === undefined || raw === null) return 'lyon';
  return String(raw).trim().replace(/^\/+|\/+$/g, '');
}

export function joinKey(prefix, rel) {
  const cleanRel = rel.replace(/^\/+/, '');
  return prefix ? `${prefix}/${cleanRel}` : cleanRel;
}

export function computePublicBase({ bucket, endpoint, prefix, publicUrl }) {
  if (publicUrl && String(publicUrl).trim()) {
    const u = String(publicUrl).trim().replace(/\/+$/, '');
    if (!/^https:\/\/[^/\s@?#]+/.test(u)) {
      throw new Error(`ALIYUN_OSS_PUBLIC_URL must be a clean https:// URL: ${u}`);
    }
    return u;
  }
  const base = `https://${bucket}.${endpoint}`;
  return prefix ? `${base}/${prefix}` : base;
}

export function contentTypeFor(name) {
  if (name.endsWith('.sh')) return 'text/x-shellscript; charset=utf-8';
  if (name.endsWith('.ps1')) return 'text/plain; charset=utf-8';
  if (name === 'SHA256SUMS' || name.endsWith('.sha256')) return 'text/plain; charset=utf-8';
  if (name.endsWith('.tar.gz') || name.endsWith('.tgz')) return 'application/gzip';
  if (name.endsWith('.zip')) return 'application/zip';
  return 'application/octet-stream';
}

export function signOssPut({ accessKeyId, accessKeySecret, bucket, objectKey, contentMd5, contentType, date }) {
  const resource = `/${bucket}/${objectKey}`;
  const stringToSign = ['PUT', contentMd5, contentType, date, resource].join('\n');
  const sig = createHmac('sha1', accessKeySecret).update(stringToSign, 'utf8').digest('base64');
  return `OSS ${accessKeyId}:${sig}`;
}

export function bakeInstaller(source, publicBase) {
  if (!source.includes(UPSTREAM_REPO)) {
    throw new Error(`Installer template missing ${UPSTREAM_REPO}`);
  }
  return source.replaceAll(UPSTREAM_REPO, publicBase);
}

export function collectUploads({ repoRoot, distDir, tag, prefix, publicBase, skipLatest }) {
  const uploads = [];
  const entries = readdirSync(distDir).sort();
  const releaseFiles = entries.filter((name) => {
    const full = path.join(distDir, name);
    if (!statSync(full).isFile()) return false;
    return name === 'SHA256SUMS' || name.endsWith('.tar.gz') || name.endsWith('.zip');
  });
  if (!releaseFiles.includes('SHA256SUMS')) {
    throw new Error(`Missing SHA256SUMS in ${distDir}`);
  }
  for (const name of releaseFiles) {
    const body = readFileSync(path.join(distDir, name));
    uploads.push({
      key: joinKey(prefix, `releases/download/${tag}/${name}`),
      body,
      contentType: contentTypeFor(name),
      cacheControl: 'public, max-age=31536000, immutable',
    });
    if (!skipLatest) {
      uploads.push({
        key: joinKey(prefix, `releases/latest/download/${name}`),
        body,
        contentType: contentTypeFor(name),
        cacheControl: 'public, max-age=300',
      });
    }
  }

  const npmDir = path.join(distDir, 'npm');
  if (existsSync(npmDir) && statSync(npmDir).isDirectory()) {
    for (const name of readdirSync(npmDir).sort()) {
      if (!name.endsWith('.tgz')) continue;
      const full = path.join(npmDir, name);
      if (!statSync(full).isFile()) continue;
      uploads.push({
        key: joinKey(prefix, `releases/download/${tag}/${name}`),
        body: readFileSync(full),
        contentType: contentTypeFor(name),
        cacheControl: 'public, max-age=31536000, immutable',
      });
    }
  }

  if (!skipLatest) {
    for (const scriptName of ['install.sh', 'install.ps1']) {
      const src = readFileSync(path.join(repoRoot, scriptName), 'utf8');
      const baked = bakeInstaller(src, publicBase);
      uploads.push({
        key: joinKey(prefix, scriptName),
        body: Buffer.from(baked, 'utf8'),
        contentType: contentTypeFor(scriptName),
        cacheControl: 'public, max-age=300',
      });
    }
  }
  return uploads;
}

export async function putObject({
  accessKeyId,
  accessKeySecret,
  bucket,
  endpoint,
  baseUrlOverride,
  key,
  body,
  contentType,
  cacheControl,
}) {
  const contentMd5 = createHash('md5').update(body).digest('base64');
  const date = new Date().toUTCString();
  const auth = signOssPut({
    accessKeyId,
    accessKeySecret,
    bucket,
    objectKey: key,
    contentMd5,
    contentType,
    date,
  });
  const encodedKey = key.split('/').map(encodeURIComponent).join('/');
  const origin = baseUrlOverride ? baseUrlOverride.replace(/\/+$/, '') : `https://${bucket}.${endpoint}`;
  const url = `${origin}/${encodedKey}`;
  const res = await fetch(url, {
    method: 'PUT',
    headers: {
      Date: date,
      'Content-Type': contentType,
      'Content-MD5': contentMd5,
      'Cache-Control': cacheControl,
      Authorization: auth,
    },
    body,
  });
  if (!res.ok) {
    const detail = (await res.text().catch(() => '')).slice(0, 400);
    throw new Error(`OSS PUT ${key} failed (${res.status}): ${detail}`);
  }
  return { key, bytes: body.length, status: res.status };
}

export async function syncRelease({ repoRoot, distDir, tag, env = process.env }) {
  const accessKeyId = String(env.ALIYUN_OSS_ACCESS_KEY_ID || '').trim();
  const accessKeySecret = String(env.ALIYUN_OSS_ACCESS_KEY_SECRET || '').trim();
  const bucket = String(env.ALIYUN_OSS_BUCKET || '').trim();
  const endpoint = normalizeEndpoint(env.ALIYUN_OSS_ENDPOINT);
  if (!accessKeyId || !accessKeySecret || !bucket) {
    throw new Error('ALIYUN_OSS_ACCESS_KEY_ID, ALIYUN_OSS_ACCESS_KEY_SECRET, ALIYUN_OSS_BUCKET are required');
  }
  if (!/^[a-z0-9][a-z0-9-]{1,61}[a-z0-9]$/.test(bucket)) {
    throw new Error(`Invalid ALIYUN_OSS_BUCKET: ${bucket}`);
  }
  if (!/^v[0-9A-Za-z._+-]+$/.test(tag)) {
    throw new Error(`Invalid release tag: ${tag}`);
  }
  const prefix = normalizePrefix(env.ALIYUN_OSS_PREFIX);
  const publicBase = computePublicBase({
    bucket,
    endpoint,
    prefix,
    publicUrl: env.ALIYUN_OSS_PUBLIC_URL,
  });
  const skipLatest = env.ALIYUN_OSS_SKIP_LATEST === '1';
  const baseUrlOverride = env.ALIYUN_OSS_BASE_URL_OVERRIDE || '';
  const uploads = collectUploads({ repoRoot, distDir, tag, prefix, publicBase, skipLatest });
  const results = [];
  for (const item of uploads) {
    const r = await putObject({
      accessKeyId,
      accessKeySecret,
      bucket,
      endpoint,
      baseUrlOverride,
      ...item,
    });
    results.push(r);
  }
  return { publicBase, count: results.length, results };
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  const [distArg, tag] = process.argv.slice(2);
  if (!distArg || !tag) {
    console.error('usage: node scripts/sync-aliyun-oss.mjs <dist-dir> <tag>');
    process.exit(2);
  }
  const here = path.dirname(fileURLToPath(import.meta.url));
  const repoRoot = path.resolve(here, '..');
  const distDir = path.resolve(distArg);
  const out = await syncRelease({ repoRoot, distDir, tag });
  console.log(`Synced ${out.count} objects to Aliyun OSS (${out.publicBase})`);
  for (const r of out.results) {
    console.log(`  PUT ${r.key} (${r.bytes} bytes)`);
  }
}
