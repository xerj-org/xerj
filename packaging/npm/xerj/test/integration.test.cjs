'use strict';
// Real-node tests. Run with XERJ_IT_URL=http://127.0.0.1:19206 (plus XERJ_IT_CODE / XERJ_IT_CORP:
// the indexed corpus roots). Skipped otherwise. Prints wall latency (process spawn to exit,
// Node startup included) and model-visible bytes per mode.
const test = require('node:test');
const assert = require('node:assert/strict');
const { tmpdir, runHook } = require('./helpers.cjs');

const URL_ = process.env.XERJ_IT_URL;
const CODE = process.env.XERJ_IT_CODE || '/home/make/ai/xerj-bench-data/corpus/xerj-6dc137b19';
const CORP = process.env.XERJ_IT_CORP || '/home/make/ai/xerj-bench-data/corpus/corp-brain-6dc137b19';
const skip = !URL_ && 'set XERJ_IT_URL to run against a real node';

const stats = (xs) => { const s = [...xs].sort((a, b) => a - b); return { n: s.length, p50: s[Math.floor(s.length / 2)], p95: s[Math.min(s.length - 1, Math.floor(s.length * 0.95))], max: s[s.length - 1] }; };
const bytes = (r) => { const o = r.json && r.json.hookSpecificOutput; return o ? Buffer.byteLength(o.additionalContext || o.permissionDecisionReason || '') : 0; };

test('real node: catalog picks ax for the code corpus and corp for the docs corpus', { skip }, async () => {
  const env = { XERJ_HOOKS_STATE: tmpdir('it') };
  for (const [root, prefix] of [[CODE, 'ax'], [CORP, 'corp']]) {
    const r = await runHook(['--mode', 'augment', '--url', URL_, '--mcp', 'xerj'], { session_id: 's', cwd: root, hook_event_name: 'SessionStart' }, env);
    assert.match(r.json.hookSpecificOutput.additionalContext, new RegExp(`XERJ index "${prefix}"`));
  }
  const pinnedWrong = await runHook(['--mode', 'augment', '--url', URL_, '--prefix', 'corp'], { session_id: 's', cwd: CODE, hook_event_name: 'SessionStart' }, env);
  assert.equal(pinnedWrong.out, '', 'a pinned prefix that does not cover cwd abstains');
  const unindexed = await runHook(['--mode', 'redirect', '--url', URL_], { session_id: 's', cwd: tmpdir('x'), hook_event_name: 'PreToolUse', tool_name: 'Grep', tool_input: { pattern: 'foo' } }, env);
  assert.equal(unindexed.out, '');
});

test('real node: augment finds the definition; latency and bytes', { skip }, async () => {
  const env = { XERJ_HOOKS_STATE: tmpdir('it') };
  const r = await runHook(['--mode', 'augment', '--url', URL_], { session_id: 's', cwd: CODE, hook_event_name: 'PostToolUse', tool_name: 'Grep', tool_input: { pattern: 'fn indexed_prefix' } }, env);
  assert.match(r.json.hookSpecificOutput.additionalContext, /engine\/crates\/xerj-autoindex\/src\/search_hints\.rs:315 fn indexed_prefix/);
  const pats = ['indexed_prefix', 'RRF_K', 'strict_unknown_fields', 'fn search_query_body_for_mapping', 'flood stage', 'resume journal', 'catalog alias sweep', 'HNSW', 'admin.key', 'Retention'];
  const ms = []; const by = [];
  for (const p of pats) {
    const x = await runHook(['--mode', 'augment', '--url', URL_], { session_id: 's', cwd: CODE, hook_event_name: 'PostToolUse', tool_name: 'Grep', tool_input: { pattern: p } }, env);
    ms.push(x.ms); by.push(bytes(x));
  }
  const corp = await runHook(['--mode', 'augment', '--url', URL_], { session_id: 's', cwd: CORP, hook_event_name: 'PostToolUse', tool_name: 'Bash', tool_input: { command: 'grep -rn "field report" .' } }, env);
  assert.match(corp.json.hookSpecificOutput.additionalContext, /XERJ results \(index corp/);
  console.log('augment wall ms', stats(ms), 'context bytes', stats(by));
  assert.ok(Math.max(...by) <= 1200);
});

test('real node: redirect and SessionStart latency and bytes', { skip }, async () => {
  const env = { XERJ_HOOKS_STATE: tmpdir('it') };
  const ms = []; const by = []; const ss = []; const ssb = []; const allow = [];
  for (let i = 0; i < 10; i++) {
    const e = { session_id: `r${i}`, cwd: CODE, hook_event_name: 'PreToolUse', tool_name: 'Grep', tool_input: { pattern: `pattern_${i}` } };
    const d = await runHook(['--mode', 'redirect', '--url', URL_, '--mcp', 'xerj'], e, env);
    assert.equal(d.json.hookSpecificOutput.permissionDecision, 'deny');
    ms.push(d.ms); by.push(bytes(d));
    const a = await runHook(['--mode', 'redirect', '--url', URL_, '--mcp', 'xerj'], e, env);
    assert.equal(a.out, ''); allow.push(a.ms);
    const s = await runHook(['--mode', 'redirect', '--url', URL_, '--mcp', 'xerj'], { session_id: 's', cwd: CODE, hook_event_name: 'SessionStart' }, env);
    ss.push(s.ms); ssb.push(bytes(s));
  }
  console.log('redirect deny wall ms', stats(ms), 'reason bytes', stats(by));
  console.log('redirect retry-allowed wall ms', stats(allow));
  console.log('SessionStart wall ms', stats(ss), 'context bytes', stats(ssb));
});
