'use strict';
// Shell guard (hook.cjs): a wait loop whose `pgrep -f`/`pkill -f` pattern
// matches the loop's own `bash -c "<command>"` argv can never end.
const test = require('node:test');
const assert = require('node:assert/strict');
const { spawn, spawnSync } = require('node:child_process');
const H = require('../lib/hook.cjs');
const { runHook } = require('./helpers.cjs');
const FIX = require('./fixtures/shell-guard-2026-12-09.json');

test('the two named stuck loops are rewritten to the bracket form', () => {
  const a = H.shellGuard('until ! pgrep -f "cargo build --release -p xerj-server" >/dev/null; do sleep 10; done; tail -3 build1.log');
  assert.equal(a.command, 'until ! pgrep -f "[c]argo build --release -p xerj-server" >/dev/null; do sleep 10; done; tail -3 build1.log');
  const b = H.shellGuard('while pgrep -f "run.sh --agent claude-opus" >/dev/null; do sleep 30; done');
  assert.equal(b.command, 'while pgrep -f "[r]un.sh --agent claude-opus" >/dev/null; do sleep 30; done');
  assert.match(b.note, /could never end/);
});

test('every self-matching wait loop sent on 2026-12-09 is caught', () => {
  assert.equal(FIX.stuck_loops.length, 25);
  for (const f of FIX.stuck_loops) {
    const g = H.shellGuard(f.command);
    assert.ok(g, f.command);
    assert.equal(g.deny ? 'deny' : 'rewrite', f.expect, f.command);
    if (g.command) {
      assert.equal(g.command, f.rewritten);
      assert.deepEqual(H.selfMatches(g.command), [], g.command);
      // Only the pattern changed (brackets, and quotes around a bare word).
      const bare = (s) => s.replace(/\[(.)\]/g, '$1').replace(/['"]/g, '');
      assert.equal(bare(g.command), bare(f.command));
    } else {
      assert.match(g.deny, /kill -0 \$P/);
      assert.ok(!g.deny.includes('\n'));
    }
  }
});

test('the rest of that session passes untouched or is only rewritten (never denied)', () => {
  for (const f of FIX.other) {
    const g = H.shellGuard(f.command);
    assert.equal(g ? (g.deny ? 'deny' : 'rewrite') : 'allow', f.expect, f.command);
    assert.notEqual(f.expect, 'deny', f.command);
  }
});

test('negatives: bracket patterns, PID waits, one-shot pgrep, heredoc text, variables', () => {
  for (const c of [
    "while pgrep -f '[r]un.sh --agent' >/dev/null; do sleep 30; done",
    "pgrep -f '[r]un.sh'",
    'while kill -0 $P 2>/dev/null; do sleep 5; done',
    'pgrep -af foo | wc -l',
    'pgrep -af "cargo build" | grep -v pgrep | head',
    'while pgrep sleep >/dev/null; do sleep 1; done',          // no -f: process names only
    'while pgrep -f "$PAT" >/dev/null; do sleep 1; done',      // value unknown from the text
    "python3 - <<'EOF'\nprint('while pgrep -f \"run.sh\"; do sleep 1; done')\nEOF",
    'for p in $(pgrep -f "old-job"); do kill $p; done',
    'until curl -sf localhost:9200; do sleep 1; done',
    'ls -la',
  ]) assert.equal(H.shellGuard(c), null, c);
});

test('loops inside sh -c, alternations, -i and pkill', () => {
  const alt = H.shellGuard('while pgrep -f "cargo build -p a|cargo test -p b" >/dev/null; do sleep 10; done');
  assert.equal(alt.command, 'while pgrep -f "[c]argo build -p a|[c]argo test -p b" >/dev/null; do sleep 10; done');
  // Nested inside another quoted script: not rewritten in place, so denied.
  const nested = H.shellGuard(`timeout 600 sh -c 'until ! pgrep -f "foo bar"; do sleep 1; done'`);
  assert.ok(nested.deny);
  const ci = H.shellGuard('while pgrep -if "RUN.SH" >/dev/null; do sleep 1; done');
  assert.equal(ci.command, 'while pgrep -if "[R]UN.SH" >/dev/null; do sleep 1; done');
  const plain = H.shellGuard('while pgrep -f sim_fetch.py >/dev/null; do sleep 5; done');
  assert.equal(plain.command, "while pgrep -f '[s]im_fetch.py' >/dev/null; do sleep 5; done");
  // A pattern that still appears elsewhere in the command cannot be fixed by brackets.
  const twice = H.shellGuard('while pgrep -f "make all" >/dev/null; do sleep 1; done; make all');
  assert.ok(twice.deny);
  // One-shot pkill -f: rewritten, never denied.
  assert.equal(H.shellGuard('pkill -f "my-server --port 1"; sleep 1').command, 'pkill -f "[m]y-server --port 1"; sleep 1');
  assert.equal(H.shellGuard('pkill -f "my-server --port 1"; my-server --port 1 &'), null);
});

test('ERE translation and the bracket form', () => {
  assert.equal(H.ereTest('rustc.*xerj_server', 'x rustc.*xerj_server', false), true);
  assert.equal(H.ereTest('[[:digit:]]+ jobs', 'run 12 jobs', false), true);
  assert.equal(H.ereTest('\\<run\\>', 'a run b', false), true);
  assert.equal(H.ereTest('run\\.sh', 'pgrep -f run\\.sh', false), false);
  assert.equal(H.ereTest('(unbalanced', 'x', false), null);
  assert.equal(H.bracketPattern('run.sh'), '[r]un.sh');
  assert.equal(H.bracketPattern('^(cargo|rustc) x'), '^([c]argo|[r]ustc) x');
  assert.equal(H.bracketPattern('.*'), null);
});

// The real thing: run the loop the way Claude Code does (`bash -c "<command>"`).
test('bash: the original loop never ends, the rewritten one ends with its target', { timeout: 20000 }, async () => {
  const marker = `xerj-guard-${process.pid}-${Date.now()}`;
  const loop = `while pgrep -f "${marker}" >/dev/null; do sleep 0.2; done; echo ended`;
  const target = spawn('bash', ['-c', `sleep 1; : ${marker}`], { stdio: 'ignore' });
  const fixed = H.shellGuard(loop).command;
  const t0 = Date.now();
  const after = spawnSync('timeout', ['5', 'bash', '-c', fixed], { encoding: 'utf8' });
  assert.equal(after.status, 0);
  assert.equal(after.stdout.trim(), 'ended');
  assert.ok(Date.now() - t0 >= 500, 'the rewritten loop waited for its target');
  await new Promise((r) => target.on('close', r));
  const before = spawnSync('timeout', ['2', 'bash', '-c', loop], { encoding: 'utf8' });
  assert.equal(before.status, 124, 'the original loop found its own shell and was still waiting');
});

test('hook: PreToolUse Bash rewrites or denies with no node at all; off switch', async () => {
  const ev = (command) => ({ hook_event_name: 'PreToolUse', tool_name: 'Bash', cwd: '/', session_id: 's1',
    tool_input: { command, description: 'wait' } });
  const dead = ['--url', 'http://127.0.0.1:9'];
  const r1 = await runHook(['--mode', 'hint', ...dead], ev('while pgrep -f "run.sh --agent x" >/dev/null; do sleep 30; done'));
  assert.equal(r1.code, 0);
  assert.equal(r1.json.hookSpecificOutput.updatedInput.command, 'while pgrep -f "[r]un.sh --agent x" >/dev/null; do sleep 30; done');
  assert.equal(r1.json.hookSpecificOutput.updatedInput.description, 'wait');
  assert.equal(r1.json.hookSpecificOutput.permissionDecision, undefined);
  const r2 = await runHook(['--mode', 'prefetch,compact', '--xerj-cmd', '/bin/false', ...dead],
    ev('while pgrep -f "make all" >/dev/null; do sleep 1; done; make all'));
  assert.equal(r2.json.hookSpecificOutput.permissionDecision, 'deny');
  const r3 = await runHook(['--mode', 'hint', ...dead], ev('pgrep -af foo | wc -l'));
  assert.equal(r3.out, '');
  const r4 = await runHook(['--mode', 'hint', '--shell-guard', 'off', ...dead], ev('while pgrep -f "run.sh" >/dev/null; do sleep 1; done'));
  assert.equal(r4.out, '');
});
