#!/usr/bin/env node
'use strict';
// npx xerj hooks install|uninstall|status — wire XERJ into Claude Code hooks.

const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const { spawnSync } = require('node:child_process');
const S = require('../lib/settings.cjs');
const { loopbackUrl } = require('../lib/hook.cjs');

const HOOK_SRC = path.join(__dirname, '..', 'lib', 'hook.cjs');
const USAGE = `usage:
  npx xerj hooks install   [--mode prefetch|prefetch,compact|hint|augment|redirect|prefetch|compact|rewrite|memory|…]
                           [--url URL] [--prefix P] [--prefetch-bytes N] [--prefetch-ms MS]
                           [--memory-dir DIR] [--memory-ns NS]
                           [--scope project|user] [--mcp NAME|none] [--max-redirects N]
                           [--no-session-start] [--no-shell-guard] [--node PATH] [--xerj-bin PATH] [--node-hint]
                           [--project-dir DIR] [--dry-run]
  npx xerj hooks uninstall [--scope project|user] [--project-dir DIR] [--dry-run]
  npx xerj hooks status    [--scope project|user] [--project-dir DIR]

modes (all fail open; nothing happens unless the loopback node's autoindex catalog
records a nonempty run covering the session folder). Default: prefetch
when a xerj binary is found (PATH or --xerj-bin), else hint. Nothing is denied
or redirected unless you pick redirect or --grep deny.
  hint      advisory one-liner on Grep/Glob/3rd Read, once per 10 calls. Delegates to
            \`xerj init --hooks\` when a xerj binary is found (project scope), else
            installs the Node mirror of the same behaviour.
  augment   PostToolUse on Grep/Glob/Bash(rg|grep): appends the top XERJ matches for the
            same pattern as additionalContext (<= 1200 bytes).
  redirect  PreToolUse on Grep/Glob: denies the first call per pattern with the exact
            XERJ tool to use; a repeated call, or any call after --max-redirects (2)
            denials in a session, passes. Read is never blocked.
  rewrite   PreToolUse Bash: \`rg …\`/\`grep …\` run as \`<xerj> rg …\` (updatedInput; same
            matches from disk, ranked, compact). PostToolUse Grep: a result over 1500
            bytes is replaced by the compact \`xerj rg\` rendering (updatedToolOutput).
            A xerj with \`rg --code\` also adds the code around the best matches, to
            results of any size.
  prefetch  UserPromptSubmit: adds the \`xerj prefetch\` page for the prompt: the lines of
            the files that answer it, numbered and read from disk, <= --prefetch-bytes
            (9700) bytes; nothing after --prefetch-ms (4000).
  compact   PostToolUse Grep: a result over 1500 chars is replaced by \`xerj rg --keep-top 3\`
            (same matches; every matching line of the first three files kept) when
            that is at least 15% smaller.
  memory    agent memory with no tool call: PostToolUse Write/Edit/MultiEdit of a file under
            --memory-dir (default notes/) stores its text in the node's /_memory namespace
            (--memory-ns, default mem-<hash of the dir>); UserPromptSubmit injects the saved
            memories that match the prompt (\`xerj prefetch --memory\`). Needs no autoindex run.
  prefetch, compact, rewrite and memory need the xerj binary (found on PATH or --xerj-bin) and combine.
  Every mode also adds a one-line SessionStart note unless --no-session-start.
shell guard (every mode, unless --no-shell-guard; needs no node, binary or index):
  PreToolUse Bash. A wait loop whose \`pgrep -f\`/\`pkill -f\` pattern matches the
  command's own text (Claude Code runs it as bash -c "<command>", so
  \`while pgrep -f "run.sh"\` finds its own shell and never ends) is rewritten to
  the bracket form (\`[r]un.sh\`) through updatedInput, or denied with a one-line
  reason and the PID-based alternative when it cannot be rewritten. Every other
  command passes untouched.
This npm package provides only \`hooks\`; the engine is the xerj binary
(curl -fsSL https://xerj.org/get | sh).`;

function parse(argv) {
  const o = { mode: null, prefetchBytes: null, prefetchMs: null, url: process.env.XERJ_URL || 'http://127.0.0.1:9200', prefix: null, scope: 'project',
    mcp: null, maxRedirects: 2, sessionStart: true, shellGuard: true, node: process.execPath, xerjBin: null, nodeHint: false,
    projectDir: process.cwd(), dryRun: false, memoryDir: null, memoryNs: null };
  const need = (i) => { if (argv[i + 1] === undefined) throw new Error(`${argv[i]} needs a value`); return argv[i + 1]; };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    switch (a) {
      case '--mode': o.mode = need(i); i++; break;
      case '--url': o.url = need(i); i++; break;
      case '--prefix': o.prefix = need(i); i++; break;
      case '--scope': o.scope = need(i); i++; break;
      case '--mcp': o.mcp = need(i); i++; break;
      case '--max-redirects': o.maxRedirects = Number(need(i)); i++; break;
      case '--no-session-start': o.sessionStart = false; break;
      case '--no-shell-guard': o.shellGuard = false; break;
      case '--node': o.node = need(i); i++; break;
      case '--xerj-bin': o.xerjBin = need(i); i++; break;
      case '--node-hint': o.nodeHint = true; break;
      case '--prefetch-bytes': o.prefetchBytes = Number(need(i)); i++; break;
      case '--prefetch-ms': o.prefetchMs = Number(need(i)); i++; break;
      case '--project-dir': o.projectDir = path.resolve(need(i)); i++; break;
      case '--memory-dir': o.memoryDir = need(i); i++; break;
      case '--memory-ns': o.memoryNs = need(i); i++; break;
      case '--dry-run': o.dryRun = true; break;
      default: throw new Error(`unknown argument ${a}`);
    }
  }
  if (o.mode !== null) o.mode = normalizeMode(o.mode);
  for (const n of ['prefetchBytes', 'prefetchMs']) {
    if (o[n] !== null && (!Number.isInteger(o[n]) || o[n] < 0 || o[n] > 60000)) throw new Error(`--${n === 'prefetchMs' ? 'prefetch-ms' : 'prefetch-bytes'}: 0..60000`);
  }
  if (!['project', 'user'].includes(o.scope)) throw new Error('--scope must be project or user');
  if (o.memoryNs !== null && (!/^[a-z0-9][a-z0-9_.-]{0,199}$/.test(o.memoryNs) || o.memoryNs.includes('..'))) throw new Error('--memory-ns: a-z 0-9 _ - ., starting with a letter or digit');
  if (o.memoryDir !== null && (!o.memoryDir || /[\0\n]/.test(o.memoryDir))) throw new Error('--memory-dir: a directory');
  if (o.prefix !== null && !/^[a-z0-9_-]{1,128}$/.test(o.prefix)) throw new Error('--prefix: lowercase letters, digits, - and _');
  if (o.mcp !== null && o.mcp !== 'none' && !/^[A-Za-z0-9_-]{1,64}$/.test(o.mcp)) throw new Error('--mcp: a server name');
  if (!Number.isInteger(o.maxRedirects) || o.maxRedirects < 0 || o.maxRedirects > 20) throw new Error('--max-redirects: 0..20');
  loopbackUrl(o.url); // throws on a non-loopback or non-http URL
  o.url = o.url.replace(/\/+$/, '');
  return o;
}

const LEGACY = ['hint', 'augment', 'redirect'];
const BINARY = ['prefetch', 'compact', 'rewrite', 'memory'];
// One legacy mode alone, or any set of prefetch/compact/rewrite in a fixed order.
function normalizeMode(m) {
  const parts = [...new Set(String(m).split(',').filter(Boolean))];
  if (parts.length === 1 && LEGACY.includes(parts[0])) return parts[0];
  if (parts.length && parts.every((p) => BINARY.includes(p))) return BINARY.filter((p) => parts.includes(p)).join(',');
  throw new Error('--mode must be hint, augment or redirect, or a comma list of prefetch, compact, rewrite, memory');
}

const sq = (s) => `'${String(s).replace(/'/g, `'\\''`)}'`;
const claudeDir = (o) => (o.scope === 'user' ? path.join(os.homedir(), '.claude') : path.join(o.projectDir, '.claude'));
const settingsFile = (o) => path.join(claudeDir(o), 'settings.json');
const hookDest = (o) => path.join(claudeDir(o), 'xerj-hooks', 'hook.cjs');

// A server in the project's .mcp.json that runs `xerj mcp` (by command or args).
function detectMcp(dir) {
  try {
    const j = JSON.parse(fs.readFileSync(path.join(dir, '.mcp.json'), 'utf8'));
    for (const [name, s] of Object.entries(j.mcpServers || {})) {
      const cmd = String(s.command || ''); const args = (s.args || []).map(String);
      if (/(^|[\/\\])xerj(\.exe)?$/.test(cmd) && args[0] === 'mcp') return name;
    }
  } catch { /* none */ }
  return null;
}

function findXerj(explicit) {
  if (explicit) return explicit;
  for (const d of (process.env.PATH || '').split(path.delimiter)) {
    const f = path.join(d, 'xerj');
    try {
      fs.accessSync(f, fs.constants.X_OK);
      const real = fs.realpathSync(f);
      if (!real.endsWith('.cjs') && !real.includes(`${path.sep}node_modules${path.sep}`)) return f; // not this npm shim
    } catch { /* next */ }
  }
  return null;
}

// Bytes of code the hook asks `xerj rg` to add; 0 when this binary cannot.
const CODE_BYTES = 6000;
function codeBytes(bin) {
  const r = spawnSync(bin, ['rg', '--help'], { encoding: 'utf8', timeout: 10000 });
  return r.status === 0 && /--code\b/.test(r.stdout || '') ? CODE_BYTES : 0;
}

function command(o, mcp) {
  const parts = [sq(o.node), sq(hookDest(o)), '--mode', o.mode, '--url', sq(o.url)];
  if (o.prefix) parts.push('--prefix', o.prefix);
  if (mcp) parts.push('--mcp', mcp);
  if (o.mode === 'redirect') parts.push('--max-redirects', String(o.maxRedirects));
  if (usesBinary(o)) parts.push('--xerj-cmd', sq(o.xerjCmd));
  if (o.code) parts.push('--code', String(o.code));
  if (usesPrefetch(o) && o.prefetchBytes !== null) parts.push('--prefetch-bytes', String(o.prefetchBytes));
  if (usesPrefetch(o) && o.prefetchMs !== null) parts.push('--prefetch-ms', String(o.prefetchMs));
  if (!o.shellGuard) parts.push('--shell-guard', 'off');
  if (modeHas(o, 'memory') && o.memoryDir !== null) parts.push('--memory-dir', sq(o.memoryDir));
  if (modeHas(o, 'memory') && o.memoryNs !== null) parts.push('--memory-ns', o.memoryNs);
  return parts.join(' ');
}

const modeHas = (o, m) => String(o.mode).split(',').includes(m);
const usesBinary = (o) => BINARY.some((m) => modeHas(o, m));
const usesPrefetch = (o) => modeHas(o, 'prefetch') || modeHas(o, 'memory');
// Seconds the host waits for the hook: above the hook's own watchdog.
const hookTimeout = (o) => {
  if (!usesBinary(o)) return 3;
  const ms = usesPrefetch(o) ? (o.prefetchMs ?? 4000) : 0;
  return Math.max(6, Math.ceil((ms + 2500) / 1000));
};

function groupsFor(o, mcp, withToolHook) {
  const hook = { type: 'command', command: command(o, mcp), timeout: hookTimeout(o) };
  const g = [];
  if (o.sessionStart) g.push(['SessionStart', { hooks: [hook] }]);
  if (withToolHook) {
    if (o.mode === 'hint') g.push(['PreToolUse', { matcher: 'Grep|Glob|Read', hooks: [hook] }]);
    if (o.mode === 'augment') g.push(['PostToolUse', { matcher: 'Grep|Glob|Bash', hooks: [hook] }]);
    if (o.mode === 'redirect') g.push(['PreToolUse', { matcher: 'Grep|Glob', hooks: [hook] }]);
    if (modeHas(o, 'rewrite')) g.push(['PreToolUse', { matcher: 'Bash', hooks: [hook] }]);
    if (modeHas(o, 'rewrite') || modeHas(o, 'compact')) g.push(['PostToolUse', { matcher: 'Grep', hooks: [hook] }]);
    if (modeHas(o, 'memory')) g.push(['PostToolUse', { matcher: 'Write|Edit|MultiEdit', hooks: [hook] }]);
    if (usesPrefetch(o)) g.push(['UserPromptSubmit', { hooks: [hook] }]);
    // The shell guard rides on PreToolUse Bash; `rewrite` already has that group.
    // A delegated `xerj init --hooks` installs the engine's own guard instead.
    if (o.shellGuard && !modeHas(o, 'rewrite')) g.push(['PreToolUse', { matcher: 'Bash', hooks: [hook] }]);
  }
  return g;
}

function apply(o, next, cur, log) {
  const file = settingsFile(o);
  if (cur.exists && S.serialize(next) === S.serialize(cur.json)) { log(`${file}: unchanged`); return; }
  if (o.dryRun) { log(`would write ${file}:\n${S.serialize(next)}`); return; }
  const backup = S.writeSettings(file, cur, next);
  log(`wrote ${file}${backup ? ` (previous bytes in ${backup})` : ''}`);
}

function install(o, log) {
  const file = settingsFile(o);
  const cur = S.readSettings(file);
  const mcp = o.mcp === 'none' ? null : (o.mcp || detectMcp(o.projectDir));
  let nodeToolHook = true;
  if (o.mode === null) {
    // Default: prefetch the ranked reply before the first turn; nothing is
    // denied or rewritten. compact is opt-in: in round 3 of the agent-vs-grep
    // benchmark (BENCH ROUND3.md) prefetch alone was as good or better on
    // every suite but the docs corpus. Without the binary only the advisory
    // hint is possible.
    o.mode = findXerj(o.xerjBin) ? 'prefetch' : 'hint';
    log(`mode ${o.mode} (default${o.mode === 'hint' ? '; no xerj binary found, so prefetch is not available' : ''})`);
  }
  if (usesBinary(o)) {
    const bin = findXerj(o.xerjBin);
    if (!bin) throw new Error(`--mode ${o.mode} needs the xerj binary: put it on PATH or pass --xerj-bin`);
    o.xerjCmd = path.resolve(bin);
    if (modeHas(o, 'rewrite') || modeHas(o, 'compact')) o.code = codeBytes(o.xerjCmd);
  }
  if (o.mode === 'hint' && !o.nodeHint && o.scope === 'project') {
    const bin = findXerj(o.xerjBin);
    if (bin) {
      // The canonical advisory hint lives in the engine; do not duplicate it.
      const args = ['init', '--hooks', '--mode', 'hint', '--url', o.url]
        .concat(o.shellGuard ? [] : ['--no-shell-guard'], o.dryRun ? ['--dry-run'] : []);
      log(`hint: delegating to ${bin} ${args.join(' ')}`);
      const r = spawnSync(bin, args, { cwd: o.projectDir, encoding: 'utf8', timeout: 60000 });
      process.stdout.write(r.stdout || ''); process.stderr.write(r.stderr || '');
      if (r.status !== 0) throw new Error(`xerj init --hooks exited ${r.status}; nothing else changed`);
      nodeToolHook = false;
    } else log('hint: no xerj binary found (use --xerj-bin); installing the Node mirror');
  }
  // Re-read: a delegated `xerj init --hooks` may just have rewritten the file.
  const fresh = o.dryRun ? cur : S.readSettings(file);
  const next = S.addGroups(S.stripOwned(fresh.json), groupsFor(o, mcp, nodeToolHook));
  if (!next.hooks || !Object.keys(next.hooks).length) delete next.hooks;
  if (!o.dryRun && (nodeToolHook || o.sessionStart || o.shellGuard)) {
    fs.mkdirSync(path.dirname(hookDest(o)), { recursive: true, mode: 0o700 });
    fs.copyFileSync(HOOK_SRC, hookDest(o));
    log(`copied hook to ${hookDest(o)}`);
  }
  apply(o, next, fresh, log);
  log(`mode ${o.mode}, node ${o.url}${o.prefix ? `, prefix ${o.prefix}` : ', prefix from the catalog'}, ` +
    `${mcp ? `MCP server "${mcp}"` : 'CLI suggestions (no xerj MCP server detected)'}. Restart Claude Code to load hooks.`);
}

function uninstall(o, log) {
  const file = settingsFile(o);
  const cur = S.readSettings(file);
  if (o.scope === 'project' && S.hasRustHint(cur.json)) {
    const bin = findXerj(o.xerjBin);
    if (bin) {
      const args = ['init', '--hooks', '--remove'].concat(o.dryRun ? ['--dry-run'] : []);
      log(`removing the engine's advisory hint: ${bin} ${args.join(' ')}`);
      const r = spawnSync(bin, args, { cwd: o.projectDir, encoding: 'utf8', timeout: 60000 });
      process.stdout.write(r.stdout || ''); process.stderr.write(r.stderr || '');
    } else log('an `xerj init --hooks` group is present; run `xerj init --hooks --remove` to remove it');
  }
  const fresh = o.dryRun ? cur : S.readSettings(file);
  if (!S.listOwned(fresh.json).length) log(`${file}: no xerj hooks entries`);
  else apply(o, S.stripOwned(fresh.json), fresh, log);
  if (!o.dryRun) {
    try { fs.unlinkSync(hookDest(o)); fs.rmdirSync(path.dirname(hookDest(o))); log(`removed ${hookDest(o)}`); } catch { /* absent or not empty */ }
  }
}

function status(o, log) {
  const cur = S.readSettings(settingsFile(o));
  const list = S.listOwned(cur.json);
  log(list.length ? list.map((e) => `${e.event}${e.matcher ? ` [${e.matcher}]` : ''}: ${e.command}`).join('\n')
    : `${settingsFile(o)}: no xerj hooks entries`);
  if (S.hasRustHint(cur.json)) log('PreToolUse: `xerj init --hooks` advisory hint group present');
}

function main(argv) {
  const log = (s) => process.stdout.write(s + '\n');
  if (argv[0] !== 'hooks' || !['install', 'uninstall', 'status'].includes(argv[1])) {
    process.stderr.write(USAGE + '\n');
    return argv.length && !['-h', '--help', 'help'].includes(argv[0]) ? 2 : 0;
  }
  try {
    const o = parse(argv.slice(2));
    ({ install, uninstall, status })[argv[1]](o, log);
    return 0;
  } catch (e) {
    process.stderr.write(`xerj hooks: ${e.message}\n`);
    return 1;
  }
}

if (require.main === module) process.exitCode = main(process.argv.slice(2));
module.exports = { main, parse, command, groupsFor, detectMcp, normalizeMode, hookTimeout };
