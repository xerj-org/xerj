#!/usr/bin/env node
'use strict';
// hookcwd-r3.cjs -- round-3 benchmark adapter for the pinned product hook
// (setup/hooks/r3/xerj-hooks/hook.cjs = packaging/npm/xerj/lib/hook.cjs, sha256 in
// setup/hooks/r3/PINNED.sha256).
//
//   node hookcwd-r3.cjs FROM TO HOOK.cjs [hook args...]
//
// Same job as ../../../hookcwd.cjs (used by the round-2 hook arms, unchanged): the
// edit suites run the agent in a per-run scratch copy FROM that no autoindex catalog
// run covers, so the hook would abstain on every event. The event's `cwd` is rewritten
// to the indexed master TO so the catalog check passes. Two differences, both needed
// by the round-3 modes (prefetch, compact), which run the xerj binary:
//   1. the child timeout is 5500 ms (hookcwd.cjs: 2500 ms, shorter than the hook's own
//      prefetch budget of 3000 ms + catalog, so it would kill every prefetch);
//   2. on a Grep event the tool's search path is NOT mapped to TO: compact re-runs the
//      Grep with `xerj rg` from disk, and it must read the live scratch tree (the
//      agent's edits), not the pre-edit master. A Grep without a path searches the
//      session cwd, so the original cwd FROM is passed as an explicit absolute path.
//      In a real session cwd = the indexed root and both coincide.
// Fails open like the hook: any error prints nothing and exits 0.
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
        const orig = ev.cwd;
        ev.cwd = mapPath(ev.cwd);
        if (ev.tool_input && typeof ev.tool_input === 'object') {
          if (ev.tool_name === 'Grep') {
            if (typeof ev.tool_input.path !== 'string' || !ev.tool_input.path) ev.tool_input.path = orig;
            else if (!ev.tool_input.path.startsWith('/') && typeof orig === 'string') {
              ev.tool_input.path = require('node:path').resolve(orig, ev.tool_input.path);
            }
          } else {
            for (const k of ['path', 'file_path']) ev.tool_input[k] = mapPath(ev.tool_input[k]);
          }
        }
        input = JSON.stringify(ev);
      }
    } catch { /* not JSON: hand it over unchanged; the hook abstains */ }
    const r = spawnSync(process.execPath, [hook, ...args], { input, env: process.env, timeout: 5500,
      maxBuffer: 1024 * 1024 });
    if (r.stdout && r.stdout.length) process.stdout.write(r.stdout);
  } catch { /* fail open */ }
  process.exitCode = 0;
});
process.stdin.on('error', () => { process.exitCode = 0; });
