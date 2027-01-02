import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

const indexer = fileURLToPath(new URL('./xerj-index.mjs', import.meta.url));

async function fixture(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'xerj-index-test-'));
  const requests = [];
  const server = http.createServer((req, res) => {
    requests.push(`${req.method} ${req.url}`);
    req.resume();
    res.end(req.url.endsWith('/_bulk') ? '{"items":[{"index":{"status":201}}]}' : '{}');
  });
  t.after(() => {
    server.close();
    fs.rmSync(dir, { recursive: true, force: true });
  });
  server.listen(0, 'localhost');
  await once(server, 'listening');
  const run = (...args) => promisify(execFile)(process.execPath,
    [indexer, '--dir', dir, '--recreate', ...args],
    { env: { ...process.env, XERJ_PORT: String(server.address().port) } });
  return { dir, requests, run };
}

test('a missing input directory fails without recreating the index', async (t) => {
  const { dir, requests, run } = await fixture(t);
  fs.rmdirSync(dir);
  await assert.rejects(run(), { code: 1 });
  assert.deepEqual(requests, []);
});

test('an empty extraction leaves the existing index intact', async (t) => {
  const { dir, requests, run } = await fixture(t);
  fs.writeFileSync(path.join(dir, 'empty.txt'), '  \n');
  await assert.rejects(run(), { code: 1 });
  assert.deepEqual(requests, []);
});

test('live indexing recreates once across batches and dry runs make no requests', async (t) => {
  const { dir, requests, run } = await fixture(t);
  fs.writeFileSync(path.join(dir, 'a.txt'), 'first document');
  fs.writeFileSync(path.join(dir, 'b.txt'), 'second document');
  await run('--dry-run');
  assert.deepEqual(requests, []);
  await run('--batch', '1');
  assert.deepEqual(requests, [
    'HEAD /docfolder', 'DELETE /docfolder', 'PUT /docfolder',
    'POST /docfolder/_bulk', 'POST /docfolder/_bulk', 'POST /docfolder/_refresh',
  ]);
});
