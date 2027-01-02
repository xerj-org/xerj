'use strict';
// rewrite + prefetch modes (hook.cjs). A fake `xerj` script stands in for the
// binary so these tests need neither a build nor a real node.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const H = require('../lib/hook.cjs');
const { tmpdir, fakeNode, run, runHook } = require('./helpers.cjs');

const X = '/opt/x/xerj';

test('rewrite: plain rg/grep, chains and head pipes', () => {
  assert.equal(H.rewriteBash('rg -n "foo bar" engine', X), `${X} rg -n "foo bar" engine`);
  assert.equal(H.rewriteBash('grep -rn foo . | head -20', X), `${X} grep -rn foo . | head -20`);
  assert.equal(H.rewriteBash('cd engine && rg -c x; rg -l y src', X), `cd engine && ${X} rg -c x; ${X} rg -l y src`);
  assert.equal(H.rewriteBash('egrep -rn "a|b" src', X), `${X} grep -E -rn "a|b" src`);
  assert.equal(H.rewriteBash('LC_ALL=C grep -rn foo src', X), `LC_ALL=C ${X} grep -rn foo src`);
  assert.equal(H.rewriteBash("rg -n 'a|b' src 2>/dev/null | head", X), `${X} rg -n 'a|b' src 2>/dev/null | head`);
  // A quoted `|` or `&&` is part of the pattern, not a pipe.
  assert.equal(H.rewriteBash('rg "x && y | z" src', X), `${X} rg "x && y | z" src`);
  // With --code: xerj's flags come first, `| head -N` becomes --lines N and
  // the bytes are divided over the searches of one command.
  assert.equal(H.rewriteBash('grep -rn foo . | head -20', X, 6000), `${X} grep --code 6000 --lines 20 -rn foo .`);
  assert.equal(H.rewriteBash('cd a && rg x; rg y | head', X, 6000), `cd a && ${X} rg --code 3000 x; ${X} rg --code 3000 --lines 10 y`);
});

test('rewrite: leaves everything else alone', () => {
  for (const c of ['ls -la', 'rg foo | wc -l', 'rg foo | sort', 'cat f | grep x', 'rg --files', 'rg --json foo',
    'echo $(rg foo)', 'rg foo `pwd`', 'rg -P "(?<=a)b"', 'rg -U "a\\nb"', 'grep -f pats.txt src', 'rg "unbalanced',
    'rg foo || echo none', 'sed -n 1,5p f', `${X} rg foo`]) {
    assert.equal(H.rewriteBash(c, X), null, c);
  }
});

test('Grep tool input -> xerj rg arguments', () => {
  assert.deepEqual(H.grepArgs({ pattern: 'foo' }), ['-l', '-e', 'foo']);
  assert.deepEqual(H.grepArgs({ pattern: 'a|b', path: 'engine', output_mode: 'content', '-i': true, '-C': 2, glob: '*.rs' }),
    ['-i', '-C2', '-g', '*.rs', '-e', 'a|b', 'engine']);
  assert.deepEqual(H.grepArgs({ pattern: 'x', output_mode: 'count', type: 'rust' }), ['-c', '-t', 'rust', '-e', 'x']);
  assert.equal(H.grepArgs({ pattern: 'x', multiline: true }), null);
  assert.equal(H.grepArgs({}), null);
});

test('prefetch query and identifiers', () => {
  assert.equal(H.promptQuery('  What does\n  HNSW_EF_FLOOR   do?  '), 'What does HNSW_EF_FLOOR do?');
  assert.deepEqual(H.identifiers('What does HNSW_EF_FLOOR do in search_bounded and Vec::new?'), ['HNSW_EF_FLOOR', 'search_bounded']);
  assert.deepEqual(H.identifiers('which beam width does the graph use'), []);
  assert.deepEqual(H.identifiers('the activeDialog and IndexStore types'), ['activeDialog', 'IndexStore']);
  assert.deepEqual(H.identifiers('a kNN query with HNSW and num_candidates'), ['num_candidates']);
});

test('parseArgs: modes combine only as prefetch/compact/rewrite', () => {
  assert.ok(H.parseArgs(['--mode', 'prefetch,rewrite', '--xerj-cmd', X]).modes.has('rewrite'));
  assert.ok(H.parseArgs(['--mode', 'prefetch,compact', '--xerj-cmd', X]).modes.has('compact'));
  assert.throws(() => H.parseArgs(['--mode', 'compact', '--xerj-cmd', '-']));
  assert.throws(() => H.parseArgs(['--mode', 'prefetch', '--prefetch-ms', 'x', '--xerj-cmd', X]));
  assert.throws(() => H.parseArgs(['--mode', 'redirect,rewrite', '--xerj-cmd', X]));
  assert.throws(() => H.parseArgs(['--mode', 'rewrite', '--xerj-cmd', '-']));
  assert.throws(() => H.parseArgs(['--mode', 'rewrite', '--grep', 'maybe', '--xerj-cmd', X]));
});

// A stand-in binary: echoes its argv so the test can see what the hook ran.
function fakeXerj(dir) {
  const p = path.join(dir, 'xerj');
  fs.writeFileSync(p, `#!/bin/sh
case "$1" in
  find) echo "src/a.rs:12 [function needle_fn]  fn needle_fn() {}"; echo "docs/x.md:3  needle docs"; echo "-- 2 hits (lexical index). More: ..."; exit 0;;
  def) echo "src/a.rs:12 function fn needle_fn() {}"; echo "-- 1 definition(s)"; exit 0;;
  rg) shift; echo "$@" > "$(dirname "$0")/rg.args"; echo "src/a.rs"; echo " 12: fn needle_fn() {}"
    if [ -n "$FAKE_RG_CODE" ]; then printf '\\nXERJ added the code around the best matches, read from the files:\\n'; fi
    exit 0;;
  prefetch) shift; echo "$@" > "$(dirname "$0")/prefetch.args"
    if [ -n "$FAKE_PREFETCH_SLEEP" ]; then sleep "$FAKE_PREFETCH_SLEEP"; fi
    printf 'XERJ index search for this request (index prefix ax, hybrid). Verify with Read before citing.\n\nsrc/a.rs  (function needle_fn)\n  12: fn needle_fn() {}\n  13:     call_it();\n'; exit 0;;
esac
exit 2
`, { mode: 0o755 });
  return p;
}

async function setup(t) {
  const root = tmpdir('rw');
  const bin = fakeXerj(tmpdir('bin'));
  const node = await fakeNode({ runs: [run('ax', root)] });
  t.after(() => node.close());
  const state = tmpdir('state');
  return { root, bin, node, env: { XERJ_HOOKS_STATE: state } };
}

test('rewrite hook emits updatedInput with the whole tool_input kept', async (t) => {
  const { root, bin, node, env } = await setup(t);
  const ev = { hook_event_name: 'PreToolUse', session_id: 's', cwd: root, tool_name: 'Bash',
    tool_input: { command: 'rg -n needle_fn src', description: 'search' } };
  const r = await runHook(['--mode', 'rewrite', '--url', node.url, '--xerj-cmd', bin], ev, env);
  assert.equal(r.code, 0);
  const o = r.json.hookSpecificOutput;
  assert.equal(o.updatedInput.command, `${bin} rg -n needle_fn src`);
  assert.equal(o.updatedInput.description, 'search');
  assert.equal(o.permissionDecision, undefined, 'never auto-allows');
});

test('rewrite hook fails open: node down, unindexed cwd, garbage stdin', async (t) => {
  const { root, bin, env } = await setup(t);
  const ev = { hook_event_name: 'PreToolUse', session_id: 's', cwd: root, tool_name: 'Bash', tool_input: { command: 'rg x' } };
  const down = await runHook(['--mode', 'rewrite', '--url', 'http://127.0.0.1:1', '--xerj-cmd', bin], ev, env);
  assert.equal(down.code, 0); assert.equal(down.out, '');
  const other = await runHook(['--mode', 'rewrite', '--url', 'http://127.0.0.1:1', '--xerj-cmd', bin], { ...ev, cwd: tmpdir('other') }, env);
  assert.equal(other.out, '');
  const junk = await runHook(['--mode', 'rewrite', '--xerj-cmd', bin], 'not json', env);
  assert.equal(junk.code, 0); assert.equal(junk.out, '');
});

test('Grep: deny names the equivalent command; compact replaces a large result', async (t) => {
  const { root, bin, node, env } = await setup(t);
  const pre = { hook_event_name: 'PreToolUse', session_id: 's', cwd: root, tool_name: 'Grep',
    tool_input: { pattern: 'needle_fn', output_mode: 'content', path: 'src' } };
  const d = await runHook(['--mode', 'rewrite', '--grep', 'deny', '--url', node.url, '--xerj-cmd', bin], pre, env);
  assert.equal(d.json.hookSpecificOutput.permissionDecision, 'deny');
  assert.match(d.json.hookSpecificOutput.permissionDecisionReason, /rg -e needle_fn src$/);
  const big = 'src/a.rs:12:fn needle_fn() {}\n'.repeat(200);
  const post = { ...pre, hook_event_name: 'PostToolUse', tool_response: { mode: 'content', numFiles: 0, filenames: [], content: big, numLines: 200 } };
  const c = await runHook(['--mode', 'rewrite', '--url', node.url, '--xerj-cmd', bin], post, env);
  const u = c.json.hookSpecificOutput.updatedToolOutput;
  assert.equal(u.mode, 'content');
  assert.equal(u.content, 'src/a.rs\n 12: fn needle_fn() {}');
  // Small results are left as they are.
  const small = { ...post, tool_response: { ...post.tool_response, content: 'src/a.rs:12:x' } };
  assert.equal((await runHook(['--mode', 'rewrite', '--url', node.url, '--xerj-cmd', bin], small, env)).out, '');
});

test('prefetch injects the `xerj prefetch` block with its byte and time budgets', async (t) => {
  const { root, bin, node, env } = await setup(t);
  const ev = { hook_event_name: 'UserPromptSubmit', session_id: 's', cwd: root,
    prompt: 'where is needle_fn defined and what calls it?' };
  const r = await runHook(['--mode', 'prefetch', '--url', node.url, '--xerj-cmd', bin], ev, env);
  const ctx = r.json.hookSpecificOutput.additionalContext;
  assert.match(ctx, /^XERJ index search for this request/);
  assert.match(ctx, /Verify with Read/);
  assert.match(ctx, /12: fn needle_fn\(\) \{\}/);
  const argv = fs.readFileSync(path.join(path.dirname(bin), 'prefetch.args'), 'utf8').trim();
  assert.equal(argv, `--prefix ax --url ${node.url} --budget 9700 --timeout-ms 4000 -- where is needle_fn defined and what calls it?`);
  await runHook(['--mode', 'prefetch', '--url', node.url, '--xerj-cmd', bin, '--prefetch-bytes', '4000', '--prefetch-ms', '1500'], ev, env);
  assert.match(fs.readFileSync(path.join(path.dirname(bin), 'prefetch.args'), 'utf8'), /--budget 4000 --timeout-ms 1500 /);
  // A block over the byte budget is dropped, not cut.
  const tight = await runHook(['--mode', 'prefetch', '--url', node.url, '--xerj-cmd', bin, '--prefetch-bytes', '50'], ev, env);
  assert.equal(tight.out, '');
  // Over the time budget: nothing, and the hook still exits 0 promptly.
  const slow = await runHook(['--mode', 'prefetch', '--url', node.url, '--xerj-cmd', bin, '--prefetch-ms', '300'], ev, { ...env, FAKE_PREFETCH_SLEEP: '3' });
  assert.equal(slow.code, 0); assert.equal(slow.out, '');
  assert.ok(slow.ms < 2500, `${slow.ms} ms`);
  // One-word prompts are skipped.
  const short = await runHook(['--mode', 'prefetch', '--url', node.url, '--xerj-cmd', bin], { ...ev, prompt: 'hi' }, env);
  assert.equal(short.out, '');
});

test('compact mode compacts Grep with --keep-top and leaves Bash alone', async (t) => {
  const { root, bin, node, env } = await setup(t);
  const bash = { hook_event_name: 'PreToolUse', session_id: 's', cwd: root, tool_name: 'Bash', tool_input: { command: 'rg -n needle_fn src' } };
  assert.equal((await runHook(['--mode', 'prefetch,compact', '--url', node.url, '--xerj-cmd', bin], bash, env)).out, '');
  const big = 'docs/long.md:12:needle_fn mentioned\n'.repeat(200);
  const post = { hook_event_name: 'PostToolUse', session_id: 's', cwd: root, tool_name: 'Grep',
    tool_input: { pattern: 'needle_fn', output_mode: 'content' },
    tool_response: { mode: 'content', numFiles: 0, filenames: [], content: big, numLines: 200 } };
  const c = await runHook(['--mode', 'prefetch,compact', '--url', node.url, '--xerj-cmd', bin], post, env);
  assert.equal(c.json.hookSpecificOutput.updatedToolOutput.content, 'src/a.rs\n 12: fn needle_fn() {}');
  assert.match(fs.readFileSync(path.join(path.dirname(bin), 'rg.args'), 'utf8'), /^--budget 8000 --keep-top 3 -e needle_fn/);
});

test('--code: a result of any size is replaced when code was added, a count never is', async (t) => {
  const { root, bin, node, env } = await setup(t);
  const args = ['--mode', 'compact', '--code', '6000', '--url', node.url, '--xerj-cmd', bin];
  const post = { hook_event_name: 'PostToolUse', session_id: 's', cwd: root, tool_name: 'Grep',
    tool_input: { pattern: 'needle_fn', output_mode: 'content' },
    tool_response: { mode: 'content', numFiles: 0, filenames: [], content: 'src/a.rs:12:fn needle_fn() {}', numLines: 1 } };
  // This stand-in adds nothing, so the small result stays as it is.
  assert.equal((await runHook(args, post, env)).out, '');
  assert.match(fs.readFileSync(path.join(path.dirname(bin), 'rg.args'), 'utf8'), /^--budget 8000 --keep-top 3 --code 6000 -e needle_fn/);
  const added = await runHook(args, post, { ...env, FAKE_RG_CODE: '1' });
  assert.match(added.json.hookSpecificOutput.updatedToolOutput.content, /XERJ added the code around the best matches/);
  const count = { ...post, tool_input: { pattern: 'needle_fn', output_mode: 'count' } };
  assert.equal((await runHook(args, count, { ...env, FAKE_RG_CODE: '1' })).out, '');
});
