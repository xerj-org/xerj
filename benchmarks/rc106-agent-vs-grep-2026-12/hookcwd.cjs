#!/usr/bin/env node
'use strict';
// hookcwd.cjs -- benchmark adapter for the pinned XERJ hook (setup/hooks/hook.cjs).
//
//   node hookcwd.cjs FROM TO HOOK.cjs [hook args...]
//
// The hook acts only when the session cwd lies under the root the autoindex catalog
// records. Edit suites (code_edit, code_edit2, ref_code/ref_port) run the agent in a
// per-run scratch copy, which no catalog run covers, so the hook would abstain on
// every call. This adapter rewrites the event before the hook sees it: `cwd`, and the
// absolute `tool_input.path` / `tool_input.file_path`, from the scratch copy FROM to
// the indexed master TO (the same master the MCP/CLI arms search). Paths in the
// hook's output are relative to the index root, so they apply to the scratch copy
// unchanged. Nothing else is touched: same stdin JSON, same env, the hook's stdout
// passed through. Fails open like the hook: any error prints nothing and exits 0.
const { spawnSync } = require('node:child_process');

const [from, to, hook, ...args] = process.argv.slice(2);
const MAX = 256 * 1024;

function mapPath(p) {
  if (typeof p !== 'string' || !from || !to) return p;
  if (p === from) return to;
  const f = from.endsWith('/') ? from : from + '/';
  return p.startsWith(f) ? (to.endsWith('/') ? to : to + '/') + p.slice(f.length) : p;
}

const chunks = []; let n = 0;
process.stdin.on('data', (c) => { n += c.length; if (n <= MAX) chunks.push(c); });
process.stdin.on('end', () => {
  try {
    let input = Buffer.concat(chunks).toString('utf8');
    try {
      const ev = JSON.parse(input);
      if (ev && typeof ev === 'object') {
        ev.cwd = mapPath(ev.cwd);
        if (ev.tool_input && typeof ev.tool_input === 'object') {
          for (const k of ['path', 'file_path']) ev.tool_input[k] = mapPath(ev.tool_input[k]);
        }
        input = JSON.stringify(ev);
      }
    } catch { /* not JSON: hand it over unchanged; the hook abstains */ }
    const r = spawnSync(process.execPath, [hook, ...args], { input, env: process.env, timeout: 2500,
      maxBuffer: 1024 * 1024 });
    if (r.stdout && r.stdout.length) process.stdout.write(r.stdout);
  } catch { /* fail open */ }
  process.exitCode = 0;
});
process.stdin.on('error', () => { process.exitCode = 0; });
