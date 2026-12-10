'use strict';
const http = require('node:http');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawn } = require('node:child_process');

const HOOK = path.join(__dirname, '..', 'lib', 'hook.cjs');

function tmpdir(tag) {
  return fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), `xerj-hooks-${tag}-`)));
}

// A fake XERJ node: catalog runs + canned search hits; records request bodies.
function fakeNode({ runs = [], hits = [], delayMs = 0, status = 200 } = {}) {
  const seen = [];
  const server = http.createServer((req, res) => {
    let body = '';
    req.on('data', (c) => { body += c; });
    req.on('end', () => {
      seen.push({ url: req.url, body: body ? JSON.parse(body) : null });
      const send = () => {
        res.writeHead(status, { 'content-type': 'application/json' });
        if (req.url.startsWith('/autoindex-catalog/_search')) {
          res.end(JSON.stringify({ timed_out: false, _shards: { failed: 0 },
            hits: { total: { value: runs.length, relation: 'eq' }, hits: runs.map((r) => ({ _source: r })) } }));
        } else {
          res.end(JSON.stringify({ timed_out: false, hits: { total: { value: hits.length, relation: 'eq' }, hits } }));
        }
      };
      if (delayMs) setTimeout(send, delayMs); else send();
    });
  });
  return new Promise((resolve) => server.listen(0, '127.0.0.1', () => {
    resolve({ url: `http://127.0.0.1:${server.address().port}`, seen, close: () => new Promise((r) => { server.closeAllConnections?.(); server.close(r); }) });
  }));
}

const run = (prefix, root, records = 10, started = '2026-12-01T00:00:00Z') =>
  ({ doc_kind: 'run', prefix, root, started, records_total: records });

function runHook(args, event, env = {}) {
  return new Promise((resolve) => {
    const t0 = Date.now();
    const p = spawn(process.execPath, [HOOK, ...args], { env: { PATH: process.env.PATH, HOME: process.env.HOME, ...env } });
    let out = ''; let err = '';
    p.stdout.on('data', (c) => { out += c; });
    p.stderr.on('data', (c) => { err += c; });
    p.on('close', (code) => resolve({ code, out, err, ms: Date.now() - t0, json: out.trim() ? JSON.parse(out) : null }));
    p.stdin.end(typeof event === 'string' ? event : JSON.stringify(event));
  });
}

module.exports = { HOOK, tmpdir, fakeNode, run, runHook };
