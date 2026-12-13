'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const { tmpdir } = require('./helpers.cjs');

const BIN = path.join(__dirname, '..', 'bin', 'xerj.cjs');
const cli = (dir, args, env = {}) => spawnSync(process.execPath, [BIN, 'hooks', ...args, '--project-dir', dir],
  { encoding: 'utf8', env: { PATH: '/usr/bin:/bin', HOME: dir, ...env } });
const settings = (dir) => JSON.parse(fs.readFileSync(path.join(dir, '.claude', 'settings.json'), 'utf8'));
const backups = (dir) => fs.readdirSync(path.join(dir, '.claude')).filter((f) => f.includes('xerj-bak'));

const FOREIGN = { permissions: { allow: ['Bash(ls:*)'] }, hooks: {
  PreToolUse: [{ matcher: 'Grep|Glob', hooks: [{ type: 'command', command: 'my-linter --check' }] }],
  Stop: [{ hooks: [{ type: 'command', command: 'notify-send done' }] }] } };

function project(initial = FOREIGN) {
  const dir = tmpdir('proj');
  fs.mkdirSync(path.join(dir, '.claude'));
  if (initial !== null) fs.writeFileSync(path.join(dir, '.claude', 'settings.json'), typeof initial === 'string' ? initial : JSON.stringify(initial, null, 2));
  return dir;
}

test('install augment: adds owned groups, keeps foreign hooks, copies hook, backs up', () => {
  const dir = project();
  const r = cli(dir, ['install', '--mode', 'augment', '--url', 'http://127.0.0.1:19206', '--prefix', 'ax']);
  assert.equal(r.status, 0, r.stderr);
  const s = settings(dir);
  assert.deepEqual(s.permissions, FOREIGN.permissions);
  assert.deepEqual(s.hooks.Stop, FOREIGN.hooks.Stop);
  assert.deepEqual(s.hooks.PreToolUse[0], FOREIGN.hooks.PreToolUse[0]);
  assert.equal(s.hooks.PreToolUse.length, 2, 'foreign group + the shell guard');
  assert.equal(s.hooks.PreToolUse[1].matcher, 'Bash');
  assert.equal(s.hooks.PostToolUse[0].matcher, 'Grep|Glob|Bash');
  const cmd = s.hooks.PostToolUse[0].hooks[0].command;
  assert.match(cmd, /xerj-hooks\/hook\.cjs' --mode augment --url 'http:\/\/127\.0\.0\.1:19206' --prefix ax$/);
  assert.ok(cmd.startsWith(`'${process.execPath}'`), 'absolute node path: hooks may run without node on PATH');
  assert.equal(s.hooks.SessionStart.length, 1);
  assert.ok(fs.existsSync(path.join(dir, '.claude', 'xerj-hooks', 'hook.cjs')));
  assert.equal(backups(dir).length, 1);
  assert.deepEqual(JSON.parse(fs.readFileSync(path.join(dir, '.claude', backups(dir)[0]), 'utf8')), FOREIGN);
});

test('install is idempotent; switching mode replaces, never duplicates', () => {
  const dir = project();
  cli(dir, ['install', '--mode', 'augment']);
  const again = cli(dir, ['install', '--mode', 'augment']);
  assert.match(again.stdout, /unchanged/);
  assert.equal(backups(dir).length, 1, 'no backup for a no-op');
  cli(dir, ['install', '--mode', 'redirect', '--no-session-start']);
  const s = settings(dir);
  assert.equal(s.hooks.PostToolUse, undefined);
  assert.equal(s.hooks.SessionStart, undefined);
  assert.equal(s.hooks.PreToolUse.length, 3, 'foreign group + redirect + shell guard');
  assert.equal(s.hooks.PreToolUse[2].matcher, 'Bash');
  assert.match(s.hooks.PreToolUse[1].hooks[0].command, /--mode redirect .*--max-redirects 2/);
});

test('MCP server detected from .mcp.json; --mcp none forces CLI', () => {
  const dir = project();
  fs.writeFileSync(path.join(dir, '.mcp.json'), JSON.stringify({ mcpServers: { search: { command: '/home/u/.local/bin/xerj', args: ['mcp'] } } }));
  cli(dir, ['install', '--mode', 'redirect']);
  assert.match(settings(dir).hooks.PreToolUse[1].hooks[0].command, /--mcp search/);
  cli(dir, ['install', '--mode', 'redirect', '--mcp', 'none']);
  assert.doesNotMatch(settings(dir).hooks.PreToolUse[1].hooks[0].command, /--mcp/);
});

test('uninstall removes only ours and the copied script', () => {
  const dir = project();
  cli(dir, ['install', '--mode', 'augment']);
  const r = cli(dir, ['uninstall']);
  assert.equal(r.status, 0, r.stderr);
  assert.deepEqual(settings(dir), FOREIGN);
  assert.ok(!fs.existsSync(path.join(dir, '.claude', 'xerj-hooks')));
  assert.match(cli(dir, ['uninstall']).stdout, /no xerj hooks entries/);
});

test('a group shared with a foreign hook keeps the foreign hook', () => {
  const dir = project();
  cli(dir, ['install', '--mode', 'redirect', '--no-session-start']);
  const s = settings(dir);
  s.hooks.PreToolUse[1].hooks.push({ type: 'command', command: 'audit-log' });
  fs.writeFileSync(path.join(dir, '.claude', 'settings.json'), JSON.stringify(s));
  cli(dir, ['uninstall']);
  assert.deepEqual(settings(dir).hooks.PreToolUse[1].hooks, [{ type: 'command', command: 'audit-log' }]);
});

test('refusals: malformed settings, symlink, non-loopback URL, bad flags; dry-run writes nothing', () => {
  const bad = project('{ "hooks": [ ');
  const r = cli(bad, ['install', '--mode', 'augment']);
  assert.equal(r.status, 1);
  assert.match(r.stderr, /malformed JSON/);
  assert.equal(fs.readFileSync(path.join(bad, '.claude', 'settings.json'), 'utf8'), '{ "hooks": [ ');
  const arr = project({ hooks: { PreToolUse: {} } });
  assert.equal(cli(arr, ['install']).status, 1);
  const link = project(null);
  fs.writeFileSync(path.join(link, 'real.json'), '{}');
  fs.symlinkSync(path.join(link, 'real.json'), path.join(link, '.claude', 'settings.json'));
  assert.match(cli(link, ['install', '--mode', 'augment']).stderr, /symlink/);
  const dir = project();
  assert.equal(cli(dir, ['install', '--url', 'http://10.1.2.3:9200']).status, 1);
  assert.equal(cli(dir, ['install', '--mode', 'bogus']).status, 1);
  const dry = cli(dir, ['install', '--mode', 'augment', '--dry-run']);
  assert.equal(dry.status, 0);
  assert.match(dry.stdout, /would write/);
  assert.deepEqual(settings(dir), FOREIGN);
  assert.ok(!fs.existsSync(path.join(dir, '.claude', 'xerj-hooks')));
});

test('fresh project without settings.json; user scope writes under HOME', () => {
  const dir = project(null);
  assert.equal(cli(dir, ['install', '--mode', 'augment']).status, 0);
  assert.equal(backups(dir).length, 0);
  const home = tmpdir('home');
  const u = spawnSync(process.execPath, [BIN, 'hooks', 'install', '--scope', 'user', '--mode', 'redirect'], { encoding: 'utf8', env: { PATH: '/usr/bin:/bin', HOME: home } });
  assert.equal(u.status, 0, u.stderr);
  assert.ok(fs.existsSync(path.join(home, '.claude', 'settings.json')));
  assert.ok(fs.existsSync(path.join(home, '.claude', 'xerj-hooks', 'hook.cjs')));
});

test('hint delegates to `xerj init --hooks` when a binary is found', () => {
  const dir = project();
  const fake = path.join(tmpdir('bin'), 'xerj');
  const rec = path.join(dir, 'args.txt');
  fs.writeFileSync(fake, `#!/bin/sh\necho "$@" > ${JSON.stringify(rec)}\necho "enabled Claude Code search hints"\n`, { mode: 0o755 });
  const r = cli(dir, ['install', '--mode', 'hint', '--xerj-bin', fake, '--url', 'http://127.0.0.1:19206']);
  assert.equal(r.status, 0, r.stderr);
  // The engine's default is prefetch now; hint is asked for by name.
  assert.equal(fs.readFileSync(rec, 'utf8').trim(), 'init --hooks --mode hint --url http://127.0.0.1:19206');
  const s = settings(dir);
  assert.equal(s.hooks.PreToolUse.length, 1, 'no Node PreToolUse duplicate of the engine hint');
  assert.equal(s.hooks.SessionStart.length, 1);
  const mirror = project();
  cli(mirror, ['install', '--mode', 'hint', '--node-hint']);
  assert.equal(settings(mirror).hooks.PreToolUse[1].matcher, 'Grep|Glob|Read');
});

test('default mode is prefetch with a binary, hint without; compact opt-in; no deny anywhere', () => {
  const dir = project(null);
  const fake = path.join(tmpdir('bin'), 'xerj');
  fs.writeFileSync(fake, '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  const r = cli(dir, ['install', '--xerj-bin', fake, '--prefetch-ms', '5000']);
  assert.equal(r.status, 0, r.stderr);
  assert.match(r.stdout, /mode prefetch \(default\)/);
  const s = settings(dir);
  assert.deepEqual(Object.keys(s.hooks).sort(), ['PreToolUse', 'SessionStart', 'UserPromptSubmit']);
  assert.equal(s.hooks.PostToolUse, undefined, 'compact is opt-in');
  assert.deepEqual(s.hooks.PreToolUse.map((g) => g.matcher), ['Bash'], 'only the shell guard before a tool runs');
  const h = s.hooks.UserPromptSubmit[0].hooks[0];
  assert.match(h.command, /--mode prefetch .*--xerj-cmd .* --prefetch-ms 5000$/);
  assert.equal(h.timeout, 8, 'above the hook watchdog for a 5 s prefetch');
  assert.ok(!JSON.stringify(s).includes('redirect'));
  // compact by name adds PostToolUse Grep; modes normalise to one order.
  assert.equal(cli(dir, ['install', '--mode', 'prefetch,compact', '--xerj-bin', fake, '--prefetch-ms', '5000']).status, 0);
  assert.equal(settings(dir).hooks.PostToolUse[0].matcher, 'Grep');
  const again = cli(dir, ['install', '--mode', 'compact,prefetch', '--xerj-bin', fake, '--prefetch-ms', '5000']);
  assert.match(again.stdout, /unchanged/);
  assert.equal(cli(dir, ['install', '--mode', 'hint,compact', '--xerj-bin', fake]).status, 1);
  const none = project(null);
  const n = cli(none, ['install']);
  assert.equal(n.status, 0, n.stderr);
  assert.match(n.stdout, /mode hint \(default; no xerj binary found/);
});

test('--no-shell-guard drops the Bash group and turns the guard off in the command', () => {
  const dir = project(null);
  const fake = path.join(tmpdir('bin'), 'xerj');
  fs.writeFileSync(fake, '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  assert.equal(cli(dir, ['install', '--xerj-bin', fake, '--no-shell-guard']).status, 0);
  const s = settings(dir);
  assert.equal(s.hooks.PreToolUse, undefined);
  assert.match(s.hooks.UserPromptSubmit[0].hooks[0].command, /--shell-guard off$/);
  // rewrite already owns PreToolUse Bash: one group, not two.
  assert.equal(cli(dir, ['install', '--mode', 'rewrite', '--xerj-bin', fake]).status, 0);
  assert.deepEqual(settings(dir).hooks.PreToolUse.map((g) => g.matcher), ['Bash']);
});

test('install memory: PostToolUse on Write|Edit|MultiEdit and UserPromptSubmit, dir and namespace passed', () => {
  const dir = project(null);
  const fake = path.join(tmpdir('bin'), 'xerj');
  fs.writeFileSync(fake, '#!/bin/sh\nexit 0\n', { mode: 0o755 });
  const r = cli(dir, ['install', '--mode', 'memory,prefetch,compact', '--xerj-bin', fake, '--memory-dir', 'docs/notes',
    '--memory-ns', 'team-notes', '--no-session-start']);
  assert.equal(r.status, 0, r.stderr);
  const s = settings(dir);
  assert.deepEqual(Object.keys(s.hooks).sort(), ['PostToolUse', 'PreToolUse', 'UserPromptSubmit']);
  assert.deepEqual(s.hooks.PreToolUse.map((g) => g.matcher), ['Bash'], 'the shell guard rides along');
  assert.deepEqual(s.hooks.PostToolUse.map((g) => g.matcher).sort(), ['Grep', 'Write|Edit|MultiEdit']);
  assert.equal(s.hooks.UserPromptSubmit.length, 1, 'one prompt hook serves prefetch and memory');
  const h = s.hooks.UserPromptSubmit[0].hooks[0];
  assert.match(h.command, /--mode prefetch,compact,memory .*--memory-dir 'docs\/notes' --memory-ns team-notes$/);
  assert.equal(h.timeout, 7); // ceil((4000 ms prefetch budget + 2500) / 1000)
  assert.equal(cli(dir, ['install', '--mode', 'memory', '--xerj-bin', fake, '--memory-ns', 'Bad NS']).status, 1);
  assert.equal(cli(project(null), ['install', '--mode', 'memory']).status, 1, 'memory needs the binary');
});

test('install memory without index prefetch forwards both recall limits', () => {
  const dir = project(null);
  const r = cli(dir, ['install', '--mode', 'memory', '--xerj-bin', '/opt/xerj',
    '--prefetch-bytes', '1024', '--prefetch-ms', '9000']);
  assert.equal(r.status, 0, r.stderr);
  const h = settings(dir).hooks.UserPromptSubmit[0].hooks[0];
  assert.match(h.command, /--prefetch-bytes 1024\b/);
  assert.match(h.command, /--prefetch-ms 9000\b/);
  assert.equal(h.timeout, 12);
});

test('unknown subcommand prints usage', () => {
  const r = spawnSync(process.execPath, [BIN, 'autoindex', '.'], { encoding: 'utf8' });
  assert.equal(r.status, 2);
  assert.match(r.stderr, /only `hooks`/);
});

// Installation never asks for feedback (user decision, 2026-12-09): a field
// report is the user's yes/no, asked once by the xerj binary on its first
// interactive run, never by an installer, a hook or a SessionStart text.
const FEEDBACK_ASKS = [/field report/i, /xerj feedback/, /xerj_field_report/, /hub feedback/,
  /xerj_corpus_feedback/, /field-report/, /no need to ask/i];

test('install, its output and the shipped hook text carry no feedback ask', () => {
  const dir = project();
  const runs = [
    cli(dir, ['install', '--mode', 'augment', '--url', 'http://127.0.0.1:19206', '--prefix', 'ax']),
    cli(dir, ['uninstall']),
  ];
  for (const r of runs) {
    for (const ask of FEEDBACK_ASKS) {
      assert.doesNotMatch(r.stdout + r.stderr, ask, `installer output asks for feedback: ${ask}`);
    }
  }
  const root = path.join(__dirname, '..');
  for (const rel of ['bin/xerj.cjs', 'lib/hook.cjs', 'lib/settings.cjs', 'README.md']) {
    const text = fs.readFileSync(path.join(root, rel), 'utf8');
    for (const ask of FEEDBACK_ASKS) assert.doesNotMatch(text, ask, `${rel} asks for feedback: ${ask}`);
  }
});
