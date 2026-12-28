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
//
// Publication order:
//   1. Every archive that will be uploaded is verified against SHA256SUMS from
//      the buffers that are sent. A wrong hash, an unlisted archive, a listed
//      file that is missing, a malformed, duplicate or empty listing, or a
//      release without archives aborts the sync before any request, DELETE
//      included.
//   2. Unless latest/ is skipped, releases/latest/download/SHA256SUMS is
//      deleted first, so no checksums file is visible while the archives beside
//      it are being replaced. A DELETE that fails aborts before any PUT.
//   3. Archives, npm tarballs and installers are uploaded, then the tagged
//      SHA256SUMS, then latest/SHA256SUMS as the final PUT.
import { createHash, createHmac } from 'node:crypto';
import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as sleep } from 'node:timers/promises';

const UPSTREAM_REPO = 'https://github.com/king-ly01/lyon';
const SUMS_NAME = 'SHA256SUMS';
const LATEST_DIR = 'releases/latest/download';
const ARCHIVE_NAME = /\.(tar\.gz|zip)$/;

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
  if (name === SUMS_NAME || name.endsWith('.sha256')) return 'text/plain; charset=utf-8';
  if (name.endsWith('.tar.gz') || name.endsWith('.tgz')) return 'application/gzip';
  if (name.endsWith('.zip')) return 'application/zip';
  return 'application/octet-stream';
}

// Aliyun OSS V1 signature. DELETE is signed with no Content-MD5 and no
// Content-Type, which is what the request sends.
export function signOssRequest({ method, accessKeyId, accessKeySecret, bucket, objectKey, contentMd5 = '', contentType = '', date }) {
  const resource = `/${bucket}/${objectKey}`;
  const stringToSign = [method, contentMd5, contentType, date, resource].join('\n');
  const sig = createHmac('sha1', accessKeySecret).update(stringToSign, 'utf8').digest('base64');
  return `OSS ${accessKeyId}:${sig}`;
}

export function signOssPut({ accessKeyId, accessKeySecret, bucket, objectKey, contentMd5, contentType, date }) {
  return signOssRequest({ method: 'PUT', accessKeyId, accessKeySecret, bucket, objectKey, contentMd5, contentType, date });
}

// The upstream installers attribute installs through LYON_INSTALL_SOURCE and
// default it to "github". The baked copy is served by the mirror, so it must
// default to "mirror" before any installer logic runs; a nonempty value from
// the caller (e.g. the npm launcher) still wins.
const SH_INSTALL_SOURCE_DEFAULT =
  'LYON_INSTALL_SOURCE="${LYON_INSTALL_SOURCE:-mirror}"; export LYON_INSTALL_SOURCE';
const PS1_INSTALL_SOURCE_DEFAULT =
  "if (-not $env:LYON_INSTALL_SOURCE) { $env:LYON_INSTALL_SOURCE = 'mirror' }";

function installerKind(source, scriptName) {
  if (/\.ps1$/i.test(scriptName)) return 'ps1';
  if (/\.sh$/i.test(scriptName)) return 'sh';
  return /\$env:|\bparam\s*\(|<#/.test(source) ? 'ps1' : 'sh';
}

// PowerShell only allows comments, #requires, using statements, attributes and
// a param(...) block before the first statement, so the injected statement has
// to go after all of those. Returns the offset of the first statement.
function ps1HeaderEnd(source) {
  let i = 0;
  for (;;) {
    while (i < source.length && /\s/.test(source[i])) i += 1;
    if (source.startsWith('<#', i)) {
      const end = source.indexOf('#>', i + 2);
      if (end === -1) return i;
      i = end + 2;
      continue;
    }
    if (source[i] === '#') {
      const end = source.indexOf('\n', i);
      if (end === -1) return source.length;
      i = end + 1;
      continue;
    }
    const rest = source.slice(i);
    const using = /^using\s[^\n]*(?:\n|$)/.exec(rest);
    const param = /^param\s*\(/.exec(rest);
    if (using) {
      i += using[0].length;
    } else if (param) {
      i = skipBalanced(source, i + param[0].length, '(', ')');
    } else if (source[i] === '[') {
      const after = skipBalanced(source, i + 1, '[', ']');
      // Only an attribute ([CmdletBinding()] & co.) may precede param; a type
      // literal such as [Net.ServicePointManager]::... is already a statement.
      if (!/^\s*(?:param\b|\[)/.test(source.slice(after))) return i;
      i = after;
    } else {
      return i;
    }
  }
}

// `index` sits just past an opening bracket; returns just past the matching
// closing bracket. Quoted strings and comments are skipped so brackets inside
// them do not count towards the depth.
function skipBalanced(source, index, open, close) {
  let depth = 1;
  let i = index;
  while (i < source.length && depth > 0) {
    const quote = source[i];
    if (quote === '\'' || quote === '"') {
      i += 1;
      while (i < source.length && source[i] !== quote) {
        i += quote === '"' && source[i] === '`' ? 2 : 1;
      }
      i += 1;
    } else if (quote === '#' && (i === 0 || /[\s([{,;|=]/.test(source[i - 1]))) {
      const end = source.indexOf('\n', i);
      i = end === -1 ? source.length : end + 1;
    } else {
      if (quote === open) depth += 1;
      else if (quote === close) depth -= 1;
      i += 1;
    }
  }
  return i;
}

export function bakeInstaller(source, publicBase, scriptName = '') {
  if (!source.includes(UPSTREAM_REPO)) {
    throw new Error(`Installer template missing ${UPSTREAM_REPO}`);
  }
  const baked = source.replaceAll(UPSTREAM_REPO, publicBase);
  const eol = baked.includes('\r\n') ? '\r\n' : '\n';
  if (installerKind(baked, scriptName) === 'ps1') {
    const at = ps1HeaderEnd(baked);
    // After a one-line `param(...)` block `at` sits between ")" and the newline;
    // the statement is put on a line of its own either way.
    const startsLine = at === 0 || baked[at - 1] === '\n';
    const endsLine = at === baked.length || baked[at] === '\r' || baked[at] === '\n';
    return `${baked.slice(0, at)}${startsLine ? '' : eol}${PS1_INSTALL_SOURCE_DEFAULT}${endsLine ? '' : eol}${baked.slice(at)}`;
  }
  // Keep the shebang as line 1 so `curl ... | sh` and direct execution still work.
  let at = 0;
  if (baked.startsWith('#!')) {
    const eolIdx = baked.indexOf('\n');
    at = eolIdx === -1 ? baked.length : eolIdx + 1;
  }
  return `${baked.slice(0, at)}${SH_INSTALL_SOURCE_DEFAULT}${eol}${baked.slice(at)}`;
}

// --- verify before upload ----------------------------------------------------------

// Parses a `sha256sum` listing into name -> digest. Every non-blank line must
// be what sha256sum prints: 64 lowercase hex digits, ONE space, a space or
// `*` (text or binary mode), then the name at once. Anything else, a name
// listed twice, and a listing with no entry at all, is an error.
export function parseSha256Sums(text) {
  const listed = new Map();
  for (const raw of text.split('\n')) {
    const line = raw.replace(/\r$/, '');
    if (line.trim() === '') continue;
    const match = /^([0-9a-f]{64}) ([ *])(\S.*)$/.exec(line);
    if (!match) {
      throw new Error(`Malformed ${SUMS_NAME} line: ${JSON.stringify(line)}`);
    }
    const [, digest, , name] = match;
    if (listed.has(name)) {
      throw new Error(`${SUMS_NAME} lists ${name} more than once`);
    }
    listed.set(name, digest);
  }
  if (listed.size === 0) {
    throw new Error(`${SUMS_NAME} lists no files`);
  }
  return listed;
}

// `archives` are the buffers that will be uploaded as release archives. Each
// must be listed in `sums` with the hash of that very buffer, and `sums` must
// not list anything else. npm tarballs are not part of the release listing.
// Neither side may be empty: a release with nothing to verify is not pushed.
export function verifyReleaseArchives({ sums, archives }) {
  const listed = parseSha256Sums(String(sums));
  const names = new Set(archives.map((archive) => archive.name));
  if (archives.length === 0) {
    throw new Error(`No release archives to verify against ${SUMS_NAME}`);
  }
  for (const { name, body } of archives) {
    const digest = listed.get(name);
    if (digest === undefined) {
      throw new Error(`${SUMS_NAME} does not list the release archive ${name}`);
    }
    const actual = createHash('sha256').update(body).digest('hex');
    if (digest !== actual) {
      throw new Error(`${SUMS_NAME} mismatch for ${name}: listed ${digest}, archive is ${actual}`);
    }
  }
  for (const name of listed.keys()) {
    if (!names.has(name)) {
      throw new Error(`${SUMS_NAME} lists ${name}, but no such release archive exists`);
    }
  }
}

export function collectUploads({ repoRoot, distDir, tag, prefix, publicBase, skipLatest }) {
  const entries = readdirSync(distDir)
    .sort()
    .filter((name) => statSync(path.join(distDir, name)).isFile());
  if (!entries.includes(SUMS_NAME)) {
    throw new Error(`Missing ${SUMS_NAME} in ${distDir}`);
  }
  // Read every archive that will be uploaded and verify those buffers, so what
  // is checked is exactly what is sent, and nothing is sent when it is wrong.
  const sums = readFileSync(path.join(distDir, SUMS_NAME));
  const archives = entries
    .filter((name) => ARCHIVE_NAME.test(name))
    .map((name) => ({ name, body: readFileSync(path.join(distDir, name)) }));
  verifyReleaseArchives({ sums, archives });

  const uploads = [];
  // releases/latest/ is served with a short max-age and the installers verify
  // against latest/SHA256SUMS, so that file must not become visible while any
  // latest/ archive is still the previous release. planSync orders the whole
  // list: checksums last, latest/SHA256SUMS as the final PUT.
  for (const [name, body] of [...archives.map(({ name, body }) => [name, body]), [SUMS_NAME, sums]]) {
    uploads.push({
      key: joinKey(prefix, `releases/download/${tag}/${name}`),
      body,
      contentType: contentTypeFor(name),
      cacheControl: 'public, max-age=31536000, immutable',
    });
    if (!skipLatest) {
      uploads.push({
        key: joinKey(prefix, `${LATEST_DIR}/${name}`),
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
      const baked = bakeInstaller(src, publicBase, scriptName);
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

const isSumsKey = (key) => path.posix.basename(key) === SUMS_NAME;
const isLatestSums = (item) => item.alias === 'latest' || /(^|\/)releases\/latest\/download\/SHA256SUMS$/.test(item.key);

// The requests a sync makes, in order: the stale latest/SHA256SUMS to delete
// first (only when a new one is about to be uploaded), then every PUT with all
// checksums files behind the archives they describe and latest/SHA256SUMS last.
export function planSync(uploads) {
  const puts = [];
  const taggedSums = [];
  const latestSums = [];
  for (const item of uploads) {
    if (!isSumsKey(item.key)) puts.push(item);
    else if (isLatestSums(item)) latestSums.push(item);
    else taggedSums.push(item);
  }
  return { deletes: latestSums.map((item) => item.key), puts: [...puts, ...taggedSums, ...latestSums] };
}

// --- requests ----------------------------------------------------------------------

const REQUEST_DEFAULTS = { timeoutMs: 120_000, maxAttempts: 3, backoffMs: 500 };

// A request is safe to repeat only when it did not take effect or the server
// asked for it again: a timeout, an aborted request, a dropped connection,
// 429 or a 5xx. Everything else is final: other 4xx responses (408 included,
// the request may well have been processed), bad credentials, DNS failures,
// refused connections, certificate errors and unknown errors.
const TRANSIENT_CODES = new Set([
  'ECONNRESET',
  'EPIPE',
  'ETIMEDOUT',
  'ECONNABORTED',
  'UND_ERR_SOCKET',
  'UND_ERR_CONNECT_TIMEOUT',
  'ERR_SOCKET_CONNECTION_TIMEOUT',
]);

export function isTransientError(err) {
  if (!err || typeof err !== 'object') return false;
  const { status } = err;
  if (status === 429 || (Number.isInteger(status) && status >= 500 && status <= 599)) return true;
  if (err.name === 'TimeoutError' || err.name === 'AbortError') return true;
  return TRANSIENT_CODES.has(err.code) || TRANSIENT_CODES.has(err.cause?.code);
}

// One OSS request with retries. PUTs carry Content-MD5 and an identical body,
// and DELETE is idempotent, so a repeated request is safe. Date and
// Authorization are rebuilt on every attempt because the signature covers the
// Date header.
async function ossRequest({
  method,
  key,
  body,
  contentMd5,
  contentType,
  cacheControl,
  accessKeyId,
  accessKeySecret,
  bucket,
  endpoint,
  baseUrlOverride,
  timeoutMs = REQUEST_DEFAULTS.timeoutMs,
  maxAttempts = REQUEST_DEFAULTS.maxAttempts,
  backoffMs = REQUEST_DEFAULTS.backoffMs,
}) {
  const encodedKey = key.split('/').map(encodeURIComponent).join('/');
  const origin = baseUrlOverride ? baseUrlOverride.replace(/\/+$/, '') : `https://${bucket}.${endpoint}`;
  const url = `${origin}/${encodedKey}`;
  for (let attempt = 1; ; attempt += 1) {
    const date = new Date().toUTCString();
    const headers = {
      Date: date,
      Authorization: signOssRequest({ method, accessKeyId, accessKeySecret, bucket, objectKey: key, contentMd5, contentType, date }),
    };
    if (contentMd5) headers['Content-MD5'] = contentMd5;
    if (contentType) headers['Content-Type'] = contentType;
    if (cacheControl) headers['Cache-Control'] = cacheControl;
    let res;
    try {
      res = await fetch(url, { method, headers, body, signal: AbortSignal.timeout(timeoutMs) });
    } catch (err) {
      if (attempt >= maxAttempts || !isTransientError(err)) {
        throw new Error(`OSS ${method} ${key} failed after ${attempt} attempt(s): ${err.message}`, { cause: err });
      }
      console.warn(`OSS ${method} ${key} attempt ${attempt}/${maxAttempts} failed (${err.message}); retrying`);
      await sleep(backoffMs * 2 ** (attempt - 1));
      continue;
    }
    if (res.ok) {
      return res;
    }
    const detail = (await res.text().catch(() => '')).slice(0, 400);
    if (attempt >= maxAttempts || !isTransientError({ status: res.status })) {
      throw new Error(`OSS ${method} ${key} failed (${res.status}): ${detail}`);
    }
    console.warn(`OSS ${method} ${key} attempt ${attempt}/${maxAttempts} failed (${res.status}: ${detail}); retrying`);
    await sleep(backoffMs * 2 ** (attempt - 1));
  }
}

export async function putObject({ key, body, ...options }) {
  const res = await ossRequest({ ...options, method: 'PUT', key, body, contentMd5: createHash('md5').update(body).digest('base64') });
  return { key, bytes: body.length, status: res.status };
}

export async function deleteObject({ key, ...options }) {
  const res = await ossRequest({ ...options, method: 'DELETE', key });
  return { key, status: res.status };
}

export async function syncRelease({ repoRoot, distDir, tag, env = process.env, request = {} }) {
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
  // Reads and verifies every buffer to upload; throws before any request.
  const uploads = collectUploads({ repoRoot, distDir, tag, prefix, publicBase, skipLatest });
  const { deletes, puts } = planSync(uploads);
  const options = {
    accessKeyId,
    accessKeySecret,
    bucket,
    endpoint,
    baseUrlOverride: env.ALIYUN_OSS_BASE_URL_OVERRIDE || '',
    ...REQUEST_DEFAULTS,
    ...request,
  };
  const deleted = [];
  for (const key of deletes) {
    // The stale latest/SHA256SUMS goes before anything is uploaded, and a
    // DELETE that cannot be done stops the sync here: no PUT follows it.
    await deleteObject({ ...options, key });
    deleted.push(key);
  }
  const results = [];
  for (const item of puts) {
    results.push(await putObject({ ...options, ...item }));
  }
  return { publicBase, count: results.length, results, deleted };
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
  for (const key of out.deleted) {
    console.log(`  DELETE ${key}`);
  }
  for (const r of out.results) {
    console.log(`  PUT ${r.key} (${r.bytes} bytes)`);
  }
}
