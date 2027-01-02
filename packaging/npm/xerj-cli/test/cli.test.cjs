'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const zlib = require('node:zlib');
const { spawn } = require('node:child_process');

const {
  ChecksumMismatchError,
  ensureBinary,
  extractFromTarGz,
  extractFromZip,
  parseSha256Sums,
  resolveTarget,
  sha256Buffer,
} = require('../lib/installer');

const BIN_JS = path.join(__dirname, '..', 'bin', 'xerj.js');
const POSTINSTALL_JS = path.join(__dirname, '..', 'scripts', 'postinstall.js');

function mkTmp(tag) {
  return fs.mkdtempSync(path.join(os.tmpdir(), `xerj-cli-test-${tag}-`));
}

/** Build a valid POSIX ustar .tar.gz buffer containing one regular file. */
function makeTarGz(memberPath, contentBuf) {
  const header = Buffer.alloc(512, 0);
  const nameBuf = Buffer.from(memberPath, 'utf8');
  assert.ok(nameBuf.length <= 100, 'test member path must fit in ustar name field');
  nameBuf.copy(header, 0);
  Buffer.from('0000755\0', 'ascii').copy(header, 100);
  Buffer.from('0000000\0', 'ascii').copy(header, 108);
  Buffer.from('0000000\0', 'ascii').copy(header, 116);
  Buffer.from(`${contentBuf.length.toString(8).padStart(11, '0')}\0`, 'ascii').copy(header, 124);
  Buffer.from('00000000000\0', 'ascii').copy(header, 136);
  header.fill(0x20, 148, 156); // checksum placeholder spaces
  header[156] = '0'.charCodeAt(0);
  Buffer.from('ustar\0', 'ascii').copy(header, 257);
  Buffer.from('00', 'ascii').copy(header, 263);

  let sum = 0;
  for (let i = 0; i < 512; i += 1) sum += header[i];
  Buffer.from(`${sum.toString(8).padStart(6, '0')}\0 `, 'ascii').copy(header, 148);

  const padLen = (512 - (contentBuf.length % 512)) % 512;
  const tar = Buffer.concat([header, contentBuf, Buffer.alloc(padLen, 0), Buffer.alloc(1024, 0)]);
  return zlib.gzipSync(tar);
}

/** Compute CRC-32 for building test ZIP archives without external dependencies. */
function crc32(buf) {
  let crc = 0xffffffff;
  for (let i = 0; i < buf.length; i += 1) {
    crc ^= buf[i];
    for (let b = 0; b < 8; b += 1) {
      crc = (crc >>> 1) ^ (crc & 1 ? 0xedb88320 : 0);
    }
  }
  return (crc ^ 0xffffffff) >>> 0;
}

/** Build a minimal deflated ZIP buffer containing one file. */
function makeZip(memberPath, contentBuf) {
  const nameBuf = Buffer.from(memberPath, 'utf8');
  const compBuf = zlib.deflateRawSync(contentBuf);
  const crc = crc32(contentBuf);

  const localHeader = Buffer.alloc(30);
  localHeader.writeUInt32LE(0x04034b50, 0);
  localHeader.writeUInt16LE(20, 4);
  localHeader.writeUInt16LE(0, 6);
  localHeader.writeUInt16LE(8, 8); // deflate
  localHeader.writeUInt32LE(crc, 14);
  localHeader.writeUInt32LE(compBuf.length, 18);
  localHeader.writeUInt32LE(contentBuf.length, 22);
  localHeader.writeUInt16LE(nameBuf.length, 26);
  localHeader.writeUInt16LE(0, 28);

  const cdOffset = localHeader.length + nameBuf.length + compBuf.length;
  const cdHeader = Buffer.alloc(46);
  cdHeader.writeUInt32LE(0x02014b50, 0);
  cdHeader.writeUInt16LE(20, 4);
  cdHeader.writeUInt16LE(20, 6);
  cdHeader.writeUInt16LE(0, 8);
  cdHeader.writeUInt16LE(8, 10);
  cdHeader.writeUInt32LE(crc, 16);
  cdHeader.writeUInt32LE(compBuf.length, 20);
  cdHeader.writeUInt32LE(contentBuf.length, 24);
  cdHeader.writeUInt16LE(nameBuf.length, 28);
  cdHeader.writeUInt32LE(0, 42); // localHeaderOffset

  const cdSize = cdHeader.length + nameBuf.length;
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0);
  eocd.writeUInt16LE(1, 8);
  eocd.writeUInt16LE(1, 10);
  eocd.writeUInt32LE(cdSize, 12);
  eocd.writeUInt32LE(cdOffset, 16);

  return Buffer.concat([localHeader, nameBuf, compBuf, cdHeader, nameBuf, eocd]);
}

function startMockServer(routes) {
  const hits = [];
  const server = http.createServer((req, res) => {
    hits.push(req.url);
    const handler = routes[req.url];
    if (!handler) {
      res.writeHead(404);
      res.end('not found');
      return;
    }
    if (typeof handler === 'function') {
      handler(req, res);
    } else if (Buffer.isBuffer(handler) || typeof handler === 'string') {
      res.writeHead(200);
      res.end(handler);
    } else {
      res.writeHead(handler.status || 200, handler.headers || {});
      res.end(handler.body || '');
    }
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      resolve({
        baseUrl: `http://127.0.0.1:${port}`,
        hits,
        close: () => new Promise((r) => {
          server.closeAllConnections?.();
          server.close(r);
        }),
      });
    });
  });
}

function runNode(script, args, env = {}, stdinData = null) {
  return new Promise((resolve) => {
    const child = spawn(process.execPath, [script, ...args], {
      env: { PATH: process.env.PATH, HOME: process.env.HOME, ...env },
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (c) => { stdout += c; });
    child.stderr.on('data', (c) => { stderr += c; });
    child.on('close', (code, signal) => resolve({ code, signal, stdout, stderr }));
    if (stdinData !== null) {
      child.stdin.end(stdinData);
    } else {
      child.stdin.end();
    }
  });
}

test('resolveTarget maps supported OS/arch combinations and rejects unsupported ones', () => {
  assert.deepEqual(resolveTarget('darwin', 'arm64', {}), {
    triple: 'aarch64-apple-darwin', ext: 'tar.gz', bin: 'xerj',
  });
  assert.deepEqual(resolveTarget('darwin', 'x64', {}), {
    triple: 'x86_64-apple-darwin', ext: 'tar.gz', bin: 'xerj',
  });
  assert.deepEqual(resolveTarget('linux', 'arm64', {}), {
    triple: 'aarch64-unknown-linux-musl', ext: 'tar.gz', bin: 'xerj',
  });
  assert.deepEqual(resolveTarget('linux', 'x64', { XERJ_LIBC: 'gnu' }), {
    triple: 'x86_64-unknown-linux-gnu', ext: 'tar.gz', bin: 'xerj',
  });
  assert.deepEqual(resolveTarget('win32', 'x64', {}), {
    triple: 'x86_64-pc-windows-msvc', ext: 'zip', bin: 'xerj.exe',
  });
  assert.throws(() => resolveTarget('freebsd', 'x64', {}), /Unsupported platform/);
  assert.throws(() => resolveTarget('linux', 'x64', { XERJ_LIBC: 'uclibc' }), /Unsupported XERJ_LIBC/);
});

test('parseSha256Sums parses standard, binary-marker, and CRLF formats', () => {
  const h1 = 'a'.repeat(64);
  const h2 = 'b'.repeat(64);
  const parsed = parseSha256Sums(`# comment\r\n${h1.toUpperCase()}  foo.tar.gz\r\n${h2} *bar.zip\n`);
  assert.equal(parsed.get('foo.tar.gz'), h1);
  assert.equal(parsed.get('bar.zip'), h2);
  assert.throws(() => parseSha256Sums('badhash  foo.tar.gz\n'), /Malformed SHA256SUMS/);
});

for (const signal of ['SIGINT', 'SIGTERM']) {
  test(`bin/xerj.js reports child termination by ${signal}`, { skip: process.platform === 'win32' }, async () => {
    const result = await runNode(BIN_JS, ['-e', `process.kill(process.pid, '${signal}')`], {
      XERJ_BIN: process.execPath,
    });
    assert.deepEqual([result.code, result.signal], [null, signal], result.stderr);
  });
}

test('postinstall + bin/xerj.js download, verify SHA-256, cache, and forward argv/stdio/exit', async () => {
  const tmp = mkTmp('e2e');
  const version = '1.0.0-rc.107';
  const target = resolveTarget(process.platform, process.arch, {});
  const stage = `xerj-${version}-${target.triple}`;
  const archiveName = `${stage}.${target.ext}`;
  const mockScript = Buffer.from(
    '#!/bin/sh\n' +
    'if [ "$1" = "mcp" ]; then\n' +
    '  read line\n' +
    '  printf \'{"jsonrpc":"2.0","echo":"%s"}\\n\' "$line"\n' +
    '  exit 0\n' +
    'fi\n' +
    'if [ "$1" = "--fail" ]; then exit 42; fi\n' +
    'printf "xerj-mock args=%s\\n" "$*"\n',
    'utf8'
  );
  const archiveBuf =
    target.ext === 'zip'
      ? makeZip(`${stage}/${target.bin}`, mockScript)
      : makeTarGz(`${stage}/${target.bin}`, mockScript);
  const archiveSha = sha256Buffer(archiveBuf);
  const sumsText = `${archiveSha}  ${archiveName}\n`;

  const srv = await startMockServer({
    [`/v${version}/SHA256SUMS`]: sumsText,
    [`/v${version}/${archiveName}`]: {
      status: 302,
      headers: { Location: `/cdn/${archiveName}` },
    },
    [`/cdn/${archiveName}`]: archiveBuf,
  });

  try {
    const env = {
      XERJ_VERSION: version,
      XERJ_RELEASE_BASE_URL: srv.baseUrl,
      XERJ_CACHE_DIR: tmp,
      XERJ_STRICT_POSTINSTALL: '1',
    };

    // 1. postinstall downloads via redirect and verifies SHA-256
    const pi = await runNode(POSTINSTALL_JS, [], env);
    assert.equal(pi.code, 0, `postinstall failed: ${pi.stderr}`);
    assert.ok(srv.hits.includes(`/v${version}/SHA256SUMS`));
    assert.ok(srv.hits.includes(`/cdn/${archiveName}`));

    // Shut down mock server: cached binary must run completely offline!
    await srv.close();

    // 2. bin/xerj.js forwards args
    const r1 = await runNode(BIN_JS, ['--version', '--json'], env);
    assert.equal(r1.code, 0, r1.stderr);
    assert.equal(r1.stdout.trim(), 'xerj-mock args=--version --json');

    // 3. bin/xerj.js forwards stdin/stdout cleanly (xerj mcp stdio contract)
    const r2 = await runNode(BIN_JS, ['mcp'], env, 'initialize-ping\n');
    assert.equal(r2.code, 0, r2.stderr);
    assert.equal(r2.stdout.trim(), '{"jsonrpc":"2.0","echo":"initialize-ping"}');

    // 4. bin/xerj.js forwards non-zero exit codes
    const r3 = await runNode(BIN_JS, ['--fail'], env);
    assert.equal(r3.code, 42);
  } finally {
    await srv.close().catch(() => {});
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('tampered tarball is rejected with ChecksumMismatchError and nothing is cached', async () => {
  const tmp = mkTmp('badsha');
  const version = '1.0.0-rc.107';
  const target = resolveTarget(process.platform, process.arch, {});
  const stage = `xerj-${version}-${target.triple}`;
  const archiveName = `${stage}.${target.ext}`;
  const goodBuf = makeTarGz(`${stage}/${target.bin}`, Buffer.from('#!/bin/sh\necho good\n'));
  const tamperedBuf = makeTarGz(`${stage}/${target.bin}`, Buffer.from('#!/bin/sh\necho evil\n'));
  const expectedSha = sha256Buffer(goodBuf);

  const srv = await startMockServer({
    [`/v${version}/SHA256SUMS`]: `${expectedSha}  ${archiveName}\n`,
    [`/v${version}/${archiveName}`]: tamperedBuf,
  });

  try {
    await assert.rejects(
      () =>
        ensureBinary({
          version,
          baseUrl: srv.baseUrl,
          cacheDir: tmp,
          env: {},
        }),
      (err) => err instanceof ChecksumMismatchError
    );

    // Postinstall also exits non-zero on checksum mismatch even without strict mode
    const pi = await runNode(POSTINSTALL_JS, [], {
      XERJ_VERSION: version,
      XERJ_RELEASE_BASE_URL: srv.baseUrl,
      XERJ_CACHE_DIR: tmp,
    });
    assert.equal(pi.code, 1);
    assert.match(pi.stderr, /SHA-256 mismatch/);

    const expectedBin = path.join(tmp, version, target.triple, target.bin);
    assert.equal(fs.existsSync(expectedBin), false, 'poisoned binary must not exist on disk');
  } finally {
    await srv.close();
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('extractFromZip extracts deflated Windows binary archive accurately', async () => {
  const tmp = mkTmp('zip');
  try {
    const version = '1.0.0-rc.107';
    const stage = `xerj-${version}-x86_64-pc-windows-msvc`;
    const archiveName = `${stage}.zip`;
    const payload = crypto.randomBytes(2048);
    const zipBuf = makeZip(`${stage}/xerj.exe`, payload);
    const zipSha = sha256Buffer(zipBuf);

    const srv = await startMockServer({
      [`/v${version}/SHA256SUMS`]: `${zipSha}  ${archiveName}\n`,
      [`/v${version}/${archiveName}`]: zipBuf,
    });
    try {
      const res = await ensureBinary({
        version,
        platform: 'win32',
        arch: 'x64',
        baseUrl: srv.baseUrl,
        cacheDir: tmp,
        env: {},
      });
      assert.equal(res.downloaded, true);
      assert.deepEqual(fs.readFileSync(res.binaryPath), payload);
    } finally {
      await srv.close();
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
