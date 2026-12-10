'use strict';
// memory mode (hook.cjs): PostToolUse Write/Edit stores the written note in
// /_memory/{ns}; UserPromptSubmit injects `xerj prefetch --memory NS`. A fake
// node records the store requests and a fake `xerj` script stands in for the
// binary, so no build or real node is needed.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const H = require('../lib/hook.cjs');
const { tmpdir, fakeNode, runHook } = require('./helpers.cjs');

function fakeXerj(dir) {
  const p = path.join(dir, 'xerj');
  fs.writeFileSync(p, `#!/bin/sh
case "$1" in
  prefetch) shift; echo "$@" > "$(dirname "$0")/prefetch.args"
    case "$*" in *--memory*) printf 'XERJ memory (namespace "x"): everything saved there.\\n\\n=== [1] INC.md\\nroot cause: disk full\\n'; exit 0;; esac
    printf 'XERJ index search for this request (index prefix ax, bm25).\\n\\nsrc/a.rs\\n  1: x\\n'; exit 0;;
esac
exit 2
`, { mode: 0o755 });
  return p;
}

const nsFor = (dir) => 'mem-' + crypto.createHash('sha256').update(fs.realpathSync(dir)).digest('hex').slice(0, 16);

async function setup(t, nodeOpts = {}) {
  const root = tmpdir('mem');
  fs.mkdirSync(path.join(root, 'notes'));
  const bin = fakeXerj(tmpdir('bin'));
  const node = await fakeNode(nodeOpts);
  t.after(() => node.close());
  return { root, bin, node, env: { XERJ_HOOKS_STATE: tmpdir('state') } };
}

test('parseArgs: memory combines with prefetch, needs the binary, checks the namespace', () => {
  const o = H.parseArgs(['--mode', 'prefetch,memory', '--xerj-cmd', '/x', '--memory-dir', '.']);
  assert.ok(o.modes.has('memory') && o.modes.has('prefetch'));
  assert.equal(o.memoryDir, '.');
  assert.equal(H.parseArgs(['--mode', 'memory', '--xerj-cmd', '/x']).memoryDir, 'notes');
  assert.throws(() => H.parseArgs(['--mode', 'memory', '--xerj-cmd', '-']));
  assert.throws(() => H.parseArgs(['--mode', 'memory,hint', '--xerj-cmd', '/x']));
  assert.throws(() => H.parseArgs(['--mode', 'memory', '--xerj-cmd', '/x', '--memory-ns', 'Bad/NS']));
  assert.equal(H.parseArgs(['--mode', 'memory', '--xerj-cmd', '/x', '--memory-ns', 'team.notes-1']).memoryNs, 'team.notes-1');
});

test('the namespace is a stable function of the memory dir', () => {
  const root = tmpdir('ns');
  const o = H.parseArgs(['--mode', 'memory', '--xerj-cmd', '/x', '--memory-dir', '.']);
  const dir = H.memoryDir(o, root);
  assert.equal(dir, fs.realpathSync(root));
  assert.equal(H.memoryNs(o, dir), nsFor(root));
  assert.match(H.memoryNs(o, dir), /^mem-[0-9a-f]{16}$/);
  const pinned = H.parseArgs(['--mode', 'memory', '--xerj-cmd', '/x', '--memory-ns', 'team']);
  assert.equal(H.memoryNs(pinned, dir), 'team');
});

test('Write/Edit under the memory dir is stored, one memory per file, silently', async (t) => {
  const { root, bin, node, env } = await setup(t, { status: 201 });
  const file = path.join(root, 'notes', 'INC-2291.md');
  fs.writeFileSync(file, '# INC-2291\nRoot cause: snapshot repo on the data volume.\n');
  const args = ['--mode', 'memory', '--url', node.url, '--xerj-cmd', bin];
  const ev = { hook_event_name: 'PostToolUse', session_id: 's', cwd: root, tool_name: 'Write',
    tool_input: { file_path: file, content: 'ignored: the file on disk is what is stored' } };
  const log = path.join(tmpdir('log'), 'h.jsonl');
  const r = await runHook(args, ev, { ...env, XERJ_HOOKS_LOG: log });
  assert.equal(r.code, 0);
  assert.equal(r.out, '', 'nothing reaches the model');
  assert.equal(node.seen.length, 1);
  const { url, body } = node.seen[0];
  assert.equal(url, `/_memory/${nsFor(path.join(root, 'notes'))}`);
  assert.equal(body.text, '# INC-2291\nRoot cause: snapshot repo on the data volume.\n');
  assert.equal(body.metadata.path, path.join('notes', 'INC-2291.md'));
  assert.match(body.metadata.saved_at, /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$/);
  assert.match(body.id, /^file-[0-9a-f]{24}$/);
  assert.equal(JSON.parse(fs.readFileSync(log, 'utf8')).outcome, 'memory-capture');
  // An Edit of the same file upserts the same id with the new text.
  fs.appendFileSync(file, 'Owner: Tomasz.\n');
  await runHook(args, { ...ev, tool_name: 'Edit', tool_input: { file_path: 'notes/INC-2291.md', old_string: 'a', new_string: 'b' } }, env);
  assert.equal(node.seen[1].body.id, body.id);
  assert.match(node.seen[1].body.text, /Owner: Tomasz/);
});

test('capture skips files outside the memory dir, empty or binary files, other tools', async (t) => {
  const { root, bin, node, env } = await setup(t, { status: 201 });
  const args = ['--mode', 'memory', '--url', node.url, '--xerj-cmd', bin];
  const outside = path.join(root, 'src.rs'); fs.writeFileSync(outside, 'fn main() {}');
  const empty = path.join(root, 'notes', 'e.md'); fs.writeFileSync(empty, '  \n');
  const bin0 = path.join(root, 'notes', 'b.bin'); fs.writeFileSync(bin0, Buffer.from([1, 0, 2]));
  for (const [tool, fp] of [['Write', outside], ['Write', empty], ['Write', bin0], ['Read', path.join(root, 'notes', 'x.md')],
    ['Write', path.join(root, 'notes', 'missing.md')], ['Write', path.join(root, 'notes', '..', 'src.rs')]]) {
    const r = await runHook(args, { hook_event_name: 'PostToolUse', session_id: 's', cwd: root, tool_name: tool, tool_input: { file_path: fp } }, env);
    assert.equal(r.code, 0); assert.equal(r.out, '');
  }
  assert.equal(node.seen.length, 0);
});

test('capture fails open on a down node', async (t) => {
  const { root, bin, env } = await setup(t);
  const file = path.join(root, 'notes', 'a.md'); fs.writeFileSync(file, 'x y z');
  const r = await runHook(['--mode', 'memory', '--url', 'http://127.0.0.1:1', '--xerj-cmd', bin],
    { hook_event_name: 'PostToolUse', session_id: 's', cwd: root, tool_name: 'Write', tool_input: { file_path: file } }, env);
  assert.equal(r.code, 0); assert.equal(r.out, '');
});

test('UserPromptSubmit injects `xerj prefetch --memory NS` for the prompt', async (t) => {
  const { root, bin, node, env } = await setup(t);
  const ev = { hook_event_name: 'UserPromptSubmit', session_id: 's', cwd: root,
    prompt: 'Answer from what was saved.\n\nQUESTIONS:\n1. What was the root cause?' };
  const r = await runHook(['--mode', 'memory', '--url', node.url, '--xerj-cmd', bin], ev, env);
  assert.match(r.json.hookSpecificOutput.additionalContext, /^XERJ memory \(namespace "x"\)/);
  const argv = fs.readFileSync(path.join(path.dirname(bin), 'prefetch.args'), 'utf8').trim();
  assert.equal(argv, `--memory ${nsFor(path.join(root, 'notes'))} --url ${node.url} --budget 6000 --timeout-ms 4000 -- ` +
    'Answer from what was saved. QUESTIONS: 1. What was the root cause?');
  // No memory dir yet: nothing was ever captured, nothing is run.
  const bare = tmpdir('bare');
  const none = await runHook(['--mode', 'memory', '--url', node.url, '--xerj-cmd', bin], { ...ev, cwd: bare }, env);
  assert.equal(none.out, '');
});

test('prefetch,memory: the index block and the memory block are joined; each fails open alone', async (t) => {
  const { root, bin, env } = await setup(t);
  const run = { doc_kind: 'run', prefix: 'ax', root, started: '2026-12-01T00:00:00Z', records_total: 5 };
  const node = await fakeNode({ runs: [run] });
  t.after(() => node.close());
  const ev = { hook_event_name: 'UserPromptSubmit', session_id: 's', cwd: root, prompt: 'what was the root cause of the stall?' };
  const both = await runHook(['--mode', 'prefetch,memory', '--url', node.url, '--xerj-cmd', bin], ev, env);
  const ctx = both.json.hookSpecificOutput.additionalContext;
  assert.match(ctx, /^XERJ index search/);
  assert.match(ctx, /\n\nXERJ memory/);
  // Not indexed: only the memory block.
  const node2 = await fakeNode({ runs: [] });
  t.after(() => node2.close());
  const mem = await runHook(['--mode', 'prefetch,memory', '--url', node2.url, '--xerj-cmd', bin], ev, env);
  assert.match(mem.json.hookSpecificOutput.additionalContext, /^XERJ memory/);
});
