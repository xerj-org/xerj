'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const H = require('../lib/hook.cjs');
const { tmpdir, fakeNode, run, runHook } = require('./helpers.cjs');

test('pattern -> words', () => {
  assert.equal(H.regexWords('fn\\s+indexed_prefix\\('), 'fn indexed_prefix');
  assert.equal(H.regexWords('^use std::(io|fs)'), 'use std io fs');
  assert.equal(H.regexWords('[A-Z]+'), '');
  assert.equal(H.regexWords('RRF_K'), 'RRF_K');
  assert.equal(H.globWords('**/*.rs'), '');
  assert.equal(H.globWords('engine/**/search_hints*.rs'), 'engine search_hints');
});

test('bash rg/grep pattern extraction', () => {
  assert.equal(H.bashPattern('rg -n "strict_unknown_fields" engine | head'), 'strict_unknown_fields');
  assert.equal(H.bashPattern('grep -rn -e foo_bar src'), 'foo_bar');
  assert.equal(H.bashPattern('rg -t rust -g "*.rs" --max-count 3 needle .'), 'needle');
  assert.equal(H.bashPattern('cd x && LC_ALL=C grep -i "Hello World" f'), 'Hello World');
  assert.equal(H.bashPattern('ls -la'), null);
  assert.equal(H.bashPattern('echo rg foo'), null);
});

test('catalog coverage: exact, subdir, ambiguous, foreign cohort, empty, pinned', () => {
  const resp = (runs) => ({ hits: { total: { value: runs.length, relation: 'eq' }, hits: runs.map((r) => ({ _source: r })) } });
  assert.equal(H.coveringPrefix(resp([run('ax', '/w')]), '/w').prefix, 'ax');
  assert.equal(H.coveringPrefix(resp([run('ax', '/w')]), '/w/sub').prefix, 'ax');
  assert.equal(H.coveringPrefix(resp([run('ax', '/w')]), '/wx'), null);
  assert.equal(H.coveringPrefix(resp([run('ax', '/w'), run('bx', '/w')]), '/w'), null, 'ambiguous');
  assert.equal(H.coveringPrefix(resp([run('ax', '/w'), run('bx', '/w')]), '/w', 'bx').prefix, 'bx');
  assert.equal(H.coveringPrefix(resp([run('ax', '/w'), run('in', '/w/in')]), '/w/in/x').prefix, 'in', 'longest root');
  assert.equal(H.coveringPrefix(resp([run('ax', '/w', 0)]), '/w'), null, 'empty run');
  assert.equal(H.coveringPrefix(resp([run('ax', '/w', 5, '1'), run('ax', '/other', 5, '2')]), '/w'), null, 'latest cohort elsewhere');
  const truncated = resp([run('ax', '/w')]); truncated.hits.total.value = 500;
  assert.equal(H.coveringPrefix(truncated, '/w'), null, 'truncated catalog');
  assert.equal(H.coveringPrefix({ ...resp([run('ax', '/w')]), timed_out: true }, '/w'), null);
});

test('loopback only', () => {
  assert.ok(H.loopbackUrl('http://127.0.0.1:9200'));
  assert.ok(H.loopbackUrl('http://localhost:9200'));
  assert.throws(() => H.loopbackUrl('http://10.0.0.1:9200'));
  assert.throws(() => H.loopbackUrl('https://127.0.0.1:9200'));
  assert.throws(() => H.loopbackUrl('http://127.0.0.1.evil.com/'));
});

const HITS = [
  { _source: { ax_path: 'src/a.rs', line: 12, start_line: 12 }, fields: { _passage: [{ field: 'code', ordinal: 0, text: 'fn needle_fn() {}' }] } },
  { _source: { ax_path: 'src/b.rs', start_line: 100 }, fields: { _passage: [{ field: 'body', ordinal: 3, start_offset: 9, text: 'x\n  let y = needle_fn();\nz' }] } },
  { _source: { ax_path: 'src/a.rs', line: 12 }, fields: { _passage: [{ field: 'defs', ordinal: 0, text: 'needle_fn' }] } },
];

async function setup(t, opts) {
  const root = tmpdir('root');
  fs.mkdirSync(path.join(root, 'src'));
  fs.writeFileSync(path.join(root, 'src', 'a.rs'), 'fn needle_fn() {}\n');
  const node = await fakeNode({ runs: [run('ax', root)], hits: HITS, ...opts });
  const state = tmpdir('state');
  t.after(() => node.close());
  const env = { XERJ_HOOKS_STATE: state };
  return { root, node, env };
}
const ev = (root, e) => ({ session_id: 'sess-1', cwd: root, ...e });

test('augment: Grep -> compact path:line results, capped, labelled', async (t) => {
  const { root, node, env } = await setup(t);
  const r = await runHook(['--mode', 'augment', '--url', node.url],
    ev(root, { hook_event_name: 'PostToolUse', tool_name: 'Grep', tool_input: { pattern: 'needle_fn\\(' } }), env);
  assert.equal(r.code, 0);
  const ctx = r.json.hookSpecificOutput.additionalContext;
  assert.equal(r.json.hookSpecificOutput.hookEventName, 'PostToolUse');
  assert.match(ctx, /^XERJ results \(index ax, lexical\) for "needle_fn":/);
  assert.match(ctx, /\nsrc\/a\.rs:12 fn needle_fn\(\) \{\}/);
  assert.match(ctx, /\nsrc\/b\.rs:104 let y = needle_fn\(\);/, 'start_line + ordinal + matched line');
  assert.equal(ctx.split('\n').length, 3, 'deduplicated by path:line');
  const search = node.seen.find((s) => s.url.startsWith('/ax-*/_search'));
  assert.ok(search.url.includes('strict_unknown_fields=false'));
  const capped = await runHook(['--mode', 'augment', '--url', node.url, '--cap', '80'],
    ev(root, { hook_event_name: 'PostToolUse', tool_name: 'Grep', tool_input: { pattern: 'needle_fn' } }), env);
  assert.ok(Buffer.byteLength(capped.json.hookSpecificOutput.additionalContext) <= 80);
});

test('augment: Bash rg is searched; other Bash is not; pure globs abstain', async (t) => {
  const { root, node, env } = await setup(t);
  const a = await runHook(['--mode', 'augment', '--url', node.url],
    ev(root, { hook_event_name: 'PostToolUse', tool_name: 'Bash', tool_input: { command: 'rg -n needle_fn src' } }), env);
  assert.ok(a.json);
  const b = await runHook(['--mode', 'augment', '--url', node.url],
    ev(root, { hook_event_name: 'PostToolUse', tool_name: 'Bash', tool_input: { command: 'cargo test' } }), env);
  assert.equal(b.out, '');
  const c = await runHook(['--mode', 'augment', '--url', node.url],
    ev(root, { hook_event_name: 'PostToolUse', tool_name: 'Glob', tool_input: { pattern: '**/*.rs' } }), env);
  assert.equal(c.out, '');
});

test('redirect: deny once per pattern, retry passes, budget passes, Read never', async (t) => {
  const { root, node, env } = await setup(t);
  const args = ['--mode', 'redirect', '--url', node.url, '--mcp', 'xerj', '--max-redirects', '2'];
  const grep = (p, extra = {}) => runHook(args, ev(root, { hook_event_name: 'PreToolUse', tool_name: 'Grep', tool_input: { pattern: p }, ...extra }), env);
  const first = await grep('needle_fn');
  const out = first.json.hookSpecificOutput;
  assert.equal(out.permissionDecision, 'deny');
  assert.match(out.permissionDecisionReason, /mcp__xerj__xerj_def \{"symbol":"needle_fn","prefix":"ax"\} \(load it via ToolSearch "select:mcp__xerj__xerj_def"\)/);
  assert.equal(out.updatedInput, undefined);
  assert.equal((await grep('needle_fn')).out, '', 'same pattern retried -> allowed');
  const second = await grep('some words here');
  assert.match(second.json.hookSpecificOutput.permissionDecisionReason, /mcp__xerj__xerj_search \{"prefix":"ax","query":"some words here"\}/);
  assert.equal((await grep('third pattern')).out, '', 'budget of 2 spent -> allowed');
  const other = await runHook(args, { ...ev(root, { hook_event_name: 'PreToolUse', tool_name: 'Grep', tool_input: { pattern: 'fresh' } }), session_id: 'sess-2' }, env);
  assert.equal(other.json.hookSpecificOutput.permissionDecision, 'deny', 'budget is per session');
  const read = await runHook(args, ev(root, { hook_event_name: 'PreToolUse', tool_name: 'Read', tool_input: { file_path: 'src/a.rs' } }), env);
  assert.equal(read.out, '');
  const file = await runHook(args, { ...ev(root, { hook_event_name: 'PreToolUse', tool_name: 'Grep', tool_input: { pattern: 'x1', path: 'src/a.rs' } }), session_id: 's3' }, env);
  assert.equal(file.out, '', 'grep inside one file is not redirected');
  const outside = await runHook(args, { ...ev(root, { hook_event_name: 'PreToolUse', tool_name: 'Grep', tool_input: { pattern: 'x2', path: '/usr' } }), session_id: 's4' }, env);
  assert.equal(outside.out, '', 'path outside the indexed root');
  const state = fs.readFileSync(path.join(env.XERJ_HOOKS_STATE, 'sessions.json'), 'utf8');
  assert.ok(!state.includes('needle_fn') && !state.includes('sess-1'), 'state holds hashes only');
});

test('redirect without MCP names the CLI command line', async (t) => {
  const { root, node, env } = await setup(t);
  const r = await runHook(['--mode', 'redirect', '--url', node.url, '--xerj-cmd', '/opt/xerj'],
    ev(root, { hook_event_name: 'PreToolUse', tool_name: 'Grep', tool_input: { pattern: 'two words' } }), env);
  assert.match(r.json.hookSpecificOutput.permissionDecisionReason, new RegExp(`/opt/xerj search --prefix ax --url ${node.url} 'two words'`));
});

test('fail open: unindexed root, offline node, slow node, non-loopback, garbage', async (t) => {
  const { root, node, env } = await setup(t);
  const e = ev(root, { hook_event_name: 'PreToolUse', tool_name: 'Grep', tool_input: { pattern: 'needle' } });
  const other = tmpdir('other');
  assert.equal((await runHook(['--mode', 'redirect', '--url', node.url], { ...e, cwd: other }, env)).out, '');
  assert.equal((await runHook(['--mode', 'redirect', '--url', 'http://127.0.0.1:9'], e, env)).out, '');
  assert.equal((await runHook(['--mode', 'redirect', '--url', 'http://192.0.2.1:9200'], e, env)).out, '');
  assert.equal((await runHook(['--mode', 'redirect', '--url', node.url], 'not json', env)).out, '');
  const err = await fakeNode({ runs: [run('ax', root)], status: 500 });
  t.after(() => err.close());
  assert.equal((await runHook(['--mode', 'redirect', '--url', err.url], e, env)).out, '');
  const slow = await fakeNode({ runs: [run('ax', root)], delayMs: 5000 });
  t.after(() => slow.close());
  const s = await runHook(['--mode', 'redirect', '--url', slow.url], e, env);
  assert.equal(s.out, '');
  assert.equal(s.code, 0);
  assert.ok(s.ms < 1600, `slow node bounded: ${s.ms} ms`);
});

test('hint mirror: Grep hints, then at most once per 10 calls; Read from the 3rd', async (t) => {
  const { root, node, env } = await setup(t);
  const call = (tool, sid = 'h1') => runHook(['--mode', 'hint', '--url', node.url],
    { ...ev(root, { hook_event_name: 'PreToolUse', tool_name: tool, tool_input: {} }), session_id: sid }, env);
  assert.equal((await call('Read', 'h2')).out, '');
  assert.equal((await call('Read', 'h2')).out, '');
  assert.ok((await call('Read', 'h2')).json, 'third Read hints');
  const outs = [];
  for (let i = 0; i < 11; i++) outs.push((await call('Grep')).out !== '');
  assert.deepEqual(outs, [true, false, false, false, false, false, false, false, false, false, true]);
  const r = await call('Glob', 'h3');
  assert.equal(r.json.hookSpecificOutput.permissionDecision, undefined, 'advisory only');
});

test('SessionStart: one line, only when indexed', async (t) => {
  const { root, node, env } = await setup(t);
  const r = await runHook(['--mode', 'redirect', '--url', node.url, '--mcp', 'xerj'],
    { session_id: 'x', cwd: root, hook_event_name: 'SessionStart', source: 'startup' }, env);
  const ctx = r.json.hookSpecificOutput.additionalContext;
  assert.equal(ctx.split('\n').length, 1);
  assert.ok(Buffer.byteLength(ctx) < 300, `${Buffer.byteLength(ctx)} bytes`);
  const none = await runHook(['--mode', 'redirect', '--url', node.url],
    { session_id: 'x', cwd: tmpdir('none'), hook_event_name: 'SessionStart' }, env);
  assert.equal(none.out, '');
});

test('metrics log records bytes and outcome, never the pattern', async (t) => {
  const { root, node, env } = await setup(t);
  const log = path.join(tmpdir('log'), 'm.jsonl');
  await runHook(['--mode', 'augment', '--url', node.url],
    ev(root, { hook_event_name: 'PostToolUse', tool_name: 'Grep', tool_input: { pattern: 'needle_fn' } }), { ...env, XERJ_HOOKS_LOG: log });
  const m = JSON.parse(fs.readFileSync(log, 'utf8').trim());
  assert.equal(m.outcome, 'augment');
  assert.ok(m.bytes > 0 && typeof m.ms === 'number');
  assert.ok(!fs.readFileSync(log, 'utf8').includes('needle'));
});
