'use strict';

const crypto = require('node:crypto');
const fs = require('node:fs');
const http = require('node:http');
const https = require('node:https');
const os = require('node:os');
const path = require('node:path');
const zlib = require('node:zlib');

const PKG = require('../package.json');

const DEFAULT_REPO = 'xerj-org/xerj';
const DEFAULT_BASE_URL = `https://github.com/${DEFAULT_REPO}/releases/download`;
const SHA256_RE = /^[0-9a-f]{64}$/;
const MAX_REDIRECTS = 5;

class ChecksumMismatchError extends Error {
  constructor(asset, expected, actual) {
    super(`SHA-256 mismatch for ${asset}: expected ${expected}, got ${actual}`);
    this.name = 'ChecksumMismatchError';
    this.asset = asset;
    this.expected = expected;
    this.actual = actual;
  }
}

function resolveTarget(platform = process.platform, arch = process.arch, env = process.env) {
  const libc = (env.XERJ_LIBC || 'musl').toLowerCase();
  if (platform === 'darwin') {
    if (arch === 'arm64') return { triple: 'aarch64-apple-darwin', ext: 'tar.gz', bin: 'xerj' };
    if (arch === 'x64') return { triple: 'x86_64-apple-darwin', ext: 'tar.gz', bin: 'xerj' };
  } else if (platform === 'linux') {
    if (libc !== 'musl' && libc !== 'gnu') {
      throw new Error(`Unsupported XERJ_LIBC=${libc} (expected 'musl' or 'gnu')`);
    }
    if (arch === 'arm64') return { triple: `aarch64-unknown-linux-${libc}`, ext: 'tar.gz', bin: 'xerj' };
    if (arch === 'x64') return { triple: `x86_64-unknown-linux-${libc}`, ext: 'tar.gz', bin: 'xerj' };
  } else if (platform === 'win32') {
    if (arch === 'x64') return { triple: 'x86_64-pc-windows-msvc', ext: 'zip', bin: 'xerj.exe' };
    if (arch === 'arm64') return { triple: 'aarch64-pc-windows-msvc', ext: 'zip', bin: 'xerj.exe' };
  }
  throw new Error(`Unsupported platform/arch for XERJ binary: ${platform}/${arch}`);
}

function parseSha256Sums(text) {
  const map = new Map();
  const lines = text.split(/\r?\n/);
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i].trim();
    if (!line || line.startsWith('#')) continue;
    const match = /^([0-9a-fA-F]{64})\s+\*?(.+)$/.exec(line);
    if (!match) {
      throw new Error(`Malformed SHA256SUMS line ${i + 1}: ${line}`);
    }
    const digest = match[1].toLowerCase();
    const filename = match[2].trim();
    if (map.has(filename) && map.get(filename) !== digest) {
      throw new Error(`Conflicting SHA-256 entry for ${filename}`);
    }
    map.set(filename, digest);
  }
  return map;
}

function sha256Buffer(buf) {
  return crypto.createHash('sha256').update(buf).digest('hex');
}

function sha256File(filePath) {
  return new Promise((resolve, reject) => {
    const hash = crypto.createHash('sha256');
    const stream = fs.createReadStream(filePath);
    stream.on('error', reject);
    stream.on('data', (chunk) => hash.update(chunk));
    stream.on('end', () => resolve(hash.digest('hex')));
  });
}

function httpGet(urlStr, redirectsLeft = MAX_REDIRECTS) {
  return new Promise((resolve, reject) => {
    let parsed;
    try {
      parsed = new URL(urlStr);
    } catch (err) {
      reject(new Error(`Invalid download URL ${urlStr}: ${err.message}`));
      return;
    }
    const transport = parsed.protocol === 'https:' ? https : parsed.protocol === 'http:' ? http : null;
    if (!transport) {
      reject(new Error(`Unsupported URL protocol: ${parsed.protocol}`));
      return;
    }
    const req = transport.get(
      parsed,
      {
        headers: {
          'User-Agent': `@xerj/cli/${PKG.version}`,
          Accept: '*/*',
        },
      },
      (res) => {
        const status = res.statusCode || 0;
        if ([301, 302, 303, 307, 308].includes(status) && res.headers.location) {
          res.resume();
          if (redirectsLeft <= 0) {
            reject(new Error(`Too many redirects fetching ${urlStr}`));
            return;
          }
          const nextUrl = new URL(res.headers.location, parsed).toString();
          httpGet(nextUrl, redirectsLeft - 1).then(resolve, reject);
          return;
        }
        if (status !== 200) {
          res.resume();
          reject(new Error(`HTTP ${status} fetching ${urlStr}`));
          return;
        }
        resolve(res);
      }
    );
    req.on('error', reject);
    req.setTimeout(60000, () => {
      req.destroy(new Error(`Timed out fetching ${urlStr}`));
    });
  });
}

async function fetchText(urlStr) {
  const res = await httpGet(urlStr);
  const chunks = [];
  for await (const chunk of res) {
    chunks.push(chunk);
  }
  return Buffer.concat(chunks).toString('utf8');
}

async function downloadFile(urlStr, destPath) {
  const res = await httpGet(urlStr);
  await fs.promises.mkdir(path.dirname(destPath), { recursive: true });
  return new Promise((resolve, reject) => {
    const out = fs.createWriteStream(destPath);
    res.pipe(out);
    res.on('error', (err) => {
      out.destroy();
      reject(err);
    });
    out.on('error', reject);
    out.on('finish', () => out.close(() => resolve(destPath)));
  });
}

function readCString(buf, start, length) {
  let end = start;
  const max = start + length;
  while (end < max && buf[end] !== 0) end += 1;
  return buf.subarray(start, end).toString('utf8');
}

function extractFromTarGz(archivePath, wantedMember) {
  const compressed = fs.readFileSync(archivePath);
  const tar = zlib.gunzipSync(compressed);
  let offset = 0;
  let paxPath = null;

  while (offset + 512 <= tar.length) {
    const header = tar.subarray(offset, offset + 512);
    let allZero = true;
    for (let i = 0; i < 512; i += 1) {
      if (header[i] !== 0) {
        allZero = false;
        break;
      }
    }
    if (allZero) break;

    const namePart = readCString(header, 0, 100);
    const prefixPart = readCString(header, 345, 155);
    const sizeOctal = readCString(header, 124, 12).trim();
    const size = sizeOctal ? parseInt(sizeOctal, 8) : 0;
    if (Number.isNaN(size) || size < 0) {
      throw new Error(`Invalid tar entry size at offset ${offset}`);
    }
    const typeFlag = String.fromCharCode(header[156] || 0);
    const dataStart = offset + 512;
    const dataEnd = dataStart + size;
    if (dataEnd > tar.length) {
      throw new Error(`Truncated tar entry at offset ${offset}`);
    }

    let fullName = prefixPart ? `${prefixPart}/${namePart}` : namePart;
    if (paxPath) {
      fullName = paxPath;
      paxPath = null;
    }
    fullName = fullName.replace(/^\.\//, '');

    if (typeFlag === 'x') {
      const paxText = tar.subarray(dataStart, dataEnd).toString('utf8');
      const m = /\d+ path=([^\n]+)\n/.exec(paxText);
      if (m) paxPath = m[1];
    } else if (typeFlag === 'L') {
      paxPath = readCString(tar, dataStart, size);
    } else if ((typeFlag === '0' || typeFlag === '\0') && fullName === wantedMember) {
      return Buffer.from(tar.subarray(dataStart, dataEnd));
    }

    offset = dataStart + Math.ceil(size / 512) * 512;
  }
  throw new Error(`Member ${wantedMember} not found in ${path.basename(archivePath)}`);
}

function extractFromZip(archivePath, wantedMember) {
  const buf = fs.readFileSync(archivePath);
  // Locate End of Central Directory record (0x06054b50)
  let eocdOffset = -1;
  const minOffset = Math.max(0, buf.length - 65557);
  for (let i = buf.length - 22; i >= minOffset; i -= 1) {
    if (buf.readUInt32LE(i) === 0x06054b50) {
      eocdOffset = i;
      break;
    }
  }
  if (eocdOffset < 0) {
    throw new Error(`Invalid zip archive (missing EOCD): ${path.basename(archivePath)}`);
  }
  const cdEntries = buf.readUInt16LE(eocdOffset + 10);
  let cdOffset = buf.readUInt32LE(eocdOffset + 16);

  for (let i = 0; i < cdEntries; i += 1) {
    if (buf.readUInt32LE(cdOffset) !== 0x02014b50) {
      throw new Error(`Invalid zip central directory header in ${path.basename(archivePath)}`);
    }
    const method = buf.readUInt16LE(cdOffset + 10);
    const compSize = buf.readUInt32LE(cdOffset + 20);
    const nameLen = buf.readUInt16LE(cdOffset + 28);
    const extraLen = buf.readUInt16LE(cdOffset + 30);
    const commentLen = buf.readUInt16LE(cdOffset + 32);
    const localHeaderOffset = buf.readUInt32LE(cdOffset + 42);
    const entryName = buf.subarray(cdOffset + 46, cdOffset + 46 + nameLen).toString('utf8').replace(/\\/g, '/');

    if (entryName === wantedMember) {
      if (buf.readUInt32LE(localHeaderOffset) !== 0x04034b50) {
        throw new Error(`Invalid zip local file header for ${entryName}`);
      }
      const lNameLen = buf.readUInt16LE(localHeaderOffset + 26);
      const lExtraLen = buf.readUInt16LE(localHeaderOffset + 28);
      const dataStart = localHeaderOffset + 30 + lNameLen + lExtraLen;
      const compData = buf.subarray(dataStart, dataStart + compSize);
      if (method === 0) return Buffer.from(compData);
      if (method === 8) return zlib.inflateRawSync(compData);
      throw new Error(`Unsupported zip compression method ${method} for ${entryName}`);
    }
    cdOffset += 46 + nameLen + extraLen + commentLen;
  }
  throw new Error(`Member ${wantedMember} not found in ${path.basename(archivePath)}`);
}

function defaultCacheDir(env = process.env) {
  if (env.XERJ_CACHE_DIR) return env.XERJ_CACHE_DIR;
  return path.join(__dirname, '..', 'vendor');
}

function normalizeVersion(v) {
  return String(v || PKG.version).replace(/^v/, '');
}

async function ensureBinary(options = {}) {
  const env = options.env || process.env;
  if (env.XERJ_BIN) {
    if (!fs.existsSync(env.XERJ_BIN)) {
      throw new Error(`XERJ_BIN points to missing file: ${env.XERJ_BIN}`);
    }
    return { binaryPath: env.XERJ_BIN, downloaded: false, cached: false };
  }

  const version = normalizeVersion(options.version || env.XERJ_VERSION || PKG.version);
  const target = resolveTarget(options.platform || process.platform, options.arch || process.arch, env);
  const stage = `xerj-${version}-${target.triple}`;
  const archiveName = `${stage}.${target.ext}`;
  const memberName = `${stage}/${target.bin}`;

  const cacheRoot = options.cacheDir || defaultCacheDir(env);
  const targetDir = path.join(cacheRoot, version, target.triple);
  const binaryPath = path.join(targetDir, target.bin);
  const markerPath = `${binaryPath}.sha256`;

  if (fs.existsSync(binaryPath) && fs.existsSync(markerPath)) {
    const recorded = fs.readFileSync(markerPath, 'utf8').trim().toLowerCase();
    if (SHA256_RE.test(recorded)) {
      const actual = await sha256File(binaryPath);
      if (actual === recorded) {
        return { binaryPath, downloaded: false, cached: true, sha256: recorded };
      }
    }
  }

  const baseUrl = (options.baseUrl || env.XERJ_RELEASE_BASE_URL || DEFAULT_BASE_URL).replace(/\/+$/, '');
  const tag = `v${version}`;
  const sumsUrl = `${baseUrl}/${tag}/SHA256SUMS`;
  const archiveUrl = `${baseUrl}/${tag}/${archiveName}`;

  const sumsText = await fetchText(sumsUrl);
  const sums = parseSha256Sums(sumsText);
  const expectedArchiveSha = sums.get(archiveName);
  if (!expectedArchiveSha) {
    throw new Error(`SHA256SUMS at ${sumsUrl} does not contain ${archiveName}`);
  }

  const tmpDir = await fs.promises.mkdtemp(path.join(os.tmpdir(), 'xerj-cli-'));
  try {
    const archivePath = path.join(tmpDir, archiveName);
    await downloadFile(archiveUrl, archivePath);
    const actualArchiveSha = await sha256File(archivePath);
    if (actualArchiveSha !== expectedArchiveSha) {
      throw new ChecksumMismatchError(archiveName, expectedArchiveSha, actualArchiveSha);
    }

    const binBytes =
      target.ext === 'zip'
        ? extractFromZip(archivePath, memberName)
        : extractFromTarGz(archivePath, memberName);

    await fs.promises.mkdir(targetDir, { recursive: true });
    const tmpBin = path.join(targetDir, `.${target.bin}.${process.pid}.${Date.now()}.tmp`);
    await fs.promises.writeFile(tmpBin, binBytes);
    if ((options.platform || process.platform) !== 'win32') {
      await fs.promises.chmod(tmpBin, 0o755);
    }
    const binSha = sha256Buffer(binBytes);
    const tmpMarker = `${tmpBin}.sha256`;
    await fs.promises.writeFile(tmpMarker, `${binSha}\n`, 'utf8');
    await fs.promises.rename(tmpBin, binaryPath);
    await fs.promises.rename(tmpMarker, markerPath);
    return {
      binaryPath,
      downloaded: true,
      cached: false,
      archiveSha256: actualArchiveSha,
      sha256: binSha,
    };
  } finally {
    await fs.promises.rm(tmpDir, { recursive: true, force: true });
  }
}

module.exports = {
  ChecksumMismatchError,
  DEFAULT_BASE_URL,
  ensureBinary,
  extractFromTarGz,
  extractFromZip,
  parseSha256Sums,
  resolveTarget,
  sha256Buffer,
  sha256File,
};
