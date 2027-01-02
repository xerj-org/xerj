#!/usr/bin/env node
'use strict';
// XERJ agent hooks for Claude Code: one self-contained file, zero dependencies.
//
//   node hook.cjs --mode hint|augment|redirect|prefetch|compact|rewrite|memory[,…] --url http://127.0.0.1:9200
//                 [--prefix P] [--mcp NAME] [--xerj-cmd CMD] [--max-redirects N]
//                 [--cap BYTES] [--k N] [--grep compact|deny|off] [--budget CHARS]
//                 [--prefetch-bytes N] [--prefetch-ms MS] [--code BYTES] [--shell-guard on|off]
//                 [--memory-dir DIR] [--memory-ns NS]
//
// Shell guard (on unless --shell-guard off; PreToolUse Bash, any mode, no node
// needed): a `pgrep -f`/`pkill -f` whose pattern matches the command's own
// text, in a while/until wait loop (or any `pkill -f`), is rewritten to the
// bracket form (`[r]un.sh`) via updatedInput, or denied with a one-line reason
// when it cannot be rewritten safely. Every other command passes untouched.
//
// `prefetch`, `compact` and `rewrite` combine (`--mode prefetch` is what
// `npx xerj hooks install` picks when it finds the xerj binary; round 3 of
// the agent-vs-grep benchmark found compact added nothing on top of it):
//   * prefetch: UserPromptSubmit runs `xerj prefetch` on the prompt: one page
//     with the lines of the files that answer it, numbered and read from
//     disk, of at most --prefetch-bytes (9700) bytes (Claude Code puts at most
//     10,000 characters of a hook's text in the conversation); nothing when
//     it takes over --prefetch-ms (4000) ms.
//   * compact: PostToolUse Grep: a result over --budget chars is replaced by
//     `xerj rg --keep-top 3` (same matches read from disk, ranked; the first
//     three files keep every matching line) when that is >= 15% smaller.
//     With --code BYTES (the installer passes it when the xerj binary has
//     it) the code around the best matches is added, so no file has to be
//     opened for it, and a result of any size is replaced.
//   * memory: agent memory with no tool call. PostToolUse Write/Edit/MultiEdit
//     of a file under --memory-dir (default `notes`, relative to the session
//     folder) stores the file's text in the node's /_memory/{ns} namespace
//     (one memory per file, upserted on every edit, metadata path + saved_at;
//     the hook prints nothing). UserPromptSubmit runs
//     `xerj prefetch --memory NS` on the prompt and injects the matching
//     memories, verbatim under their source, so a later session answers from
//     what an earlier one saved without listing, grepping or reading the
//     notes. NS is --memory-ns, else `mem-` + 16 hex of sha256(the memory
//     dir's real path): the same folder always maps to the same namespace.
//     Needs no autoindex run. Why: in the rc.106 agent-vs-grep round 3 the
//     MCP memory tools cost +35 % billed input over notes + grep, because
//     agents saved to both and read the notes anyway.
//   * rewrite: compact, plus PreToolUse Bash `rg …`/`grep …` (alone, in a
//     `&&`/`;` chain, or piped only into `head`) becomes `<xerj-cmd> rg …` via
//     updatedInput. `--grep deny` denies Grep with the equivalent command
//     instead of compacting it; `--grep off` leaves Grep alone.
//
// Reads one hook event (JSON) on stdin and prints at most one JSON object.
// Every error, timeout, offline node, unindexed root or malformed input
// prints nothing and exits 0: the host's normal tool flow continues.
//
// Safety properties (mirrors `xerj init --hooks`, engine/crates/xerj-autoindex/src/search_hints.rs):
//   * loopback node only; no proxies (node:http does not read proxy env), no redirects;
//   * acts only when the node's autoindex catalog records a nonempty run whose
//     root covers the session cwd (latest cohort of that prefix, one root);
//   * never emits permissionDecision "allow"; `redirect` emits "deny" only, with
//     escape hatches so it cannot deadlock; Read is never denied; `rewrite` emits
//     updatedInput without a decision, so the host's permission rules still
//     judge the rewritten command;
//   * the search pattern goes to the loopback node (augment/redirect) and nowhere
//     else; local state keeps SHA-256 hashes of session ids and patterns only.

const http = require('node:http');
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const crypto = require('node:crypto');

const WATCHDOG_MS = 1500;          // hard wall for the whole process
const CONNECT_MS = 150;
const CATALOG_MS = 300;
const SEARCH_MS = 700;
const MAX_STDIN = 256 * 1024;
const MAX_BODY = 512 * 1024;
const MAX_SESSIONS = 64;
const HINT_INTERVAL = 10;
const PREFIX_RE = /^[a-z0-9_-]{1,128}$/;
const MODES = ['hint', 'augment', 'redirect', 'rewrite', 'prefetch', 'compact', 'memory'];
const BINARY_MODES = ['rewrite', 'prefetch', 'compact', 'memory'];
const PREFETCH_WATCHDOG_MS = 4500; // the modes that spawn the xerj binary
const XERJ_RUN_MS = 3500;
const RG_BUDGET = 8000;            // `xerj rg --budget`: matches are dropped only past this
const PREFETCH_BYTES = 9700;       // `xerj prefetch --budget`: Claude Code shows at most 10,000 characters
const MEMORY_BYTES = 2500;         // of these, the most the saved notes take
const CODE_MARK = '\nXERJ added the code around the best matches'; // evidence/around.rs
const PREFETCH_MS = 4000;          // `xerj prefetch --timeout-ms` (cold prompts took 1-3 s, round 3)
const KEEP_TOP = 3;                // `xerj rg --keep-top`: files that keep every matching line
const MEMORY_DIR = 'notes';        // --memory-dir default, relative to the session folder
const MEMORY_TOOLS = new Set(['Write', 'Edit', 'MultiEdit']);
const MEMORY_MAX_BYTES = 64 * 1024; // a captured file's text is cut here
const STORE_MS = 3000;             // one POST /_memory/{ns}
const NS_RE = /^[a-z0-9][a-z0-9_.-]{0,199}$/;

function parseArgs(argv) {
  const o = { mode: 'hint', url: process.env.XERJ_URL || 'http://127.0.0.1:9200', prefix: null, code: 0,
    mcp: null, xerjCmd: 'xerj', maxRedirects: 2, cap: 1200, k: 5, grep: 'compact', budget: 1500,
    prefetchBytes: PREFETCH_BYTES, prefetchMs: PREFETCH_MS, shellGuard: 'on', memoryDir: MEMORY_DIR, memoryNs: null };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i], v = argv[i + 1];
    switch (a) {
      case '--mode': o.mode = v; i++; break;
      case '--url': o.url = v; i++; break;
      case '--prefix': o.prefix = v; i++; break;
      case '--mcp': o.mcp = v; i++; break;
      case '--xerj-cmd': o.xerjCmd = v; i++; break;
      case '--max-redirects': o.maxRedirects = Number(v); i++; break;
      case '--cap': o.cap = Number(v); i++; break;
      case '--k': o.k = Number(v); i++; break;
      case '--grep': o.grep = v; i++; break;
      case '--budget': o.budget = Number(v); i++; break;
      case '--prefetch-bytes': o.prefetchBytes = Number(v); i++; break;
      case '--prefetch-ms': o.prefetchMs = Number(v); i++; break;
      case '--code': o.code = Number(v); i++; break;
      case '--shell-guard': o.shellGuard = v; i++; break;
      case '--memory-dir': o.memoryDir = v; i++; break;
      case '--memory-ns': o.memoryNs = v; i++; break;
      default: break; // unknown flags are ignored (forward compatible)
    }
  }
  o.modes = new Set(String(o.mode).split(',').filter(Boolean));
  if (!o.modes.size || [...o.modes].some((m) => !MODES.includes(m))) throw new Error('mode');
  const legacy = ['hint', 'augment', 'redirect'].filter((m) => o.modes.has(m));
  if (legacy.length && o.modes.size > 1) throw new Error('hint/augment/redirect do not combine');
  if (!['compact', 'deny', 'off'].includes(o.grep)) throw new Error('grep');
  if (!['on', 'off'].includes(o.shellGuard)) throw new Error('shell-guard');
  if (o.prefix !== null && !PREFIX_RE.test(o.prefix)) throw new Error('prefix');
  if (o.mcp !== null && !/^[A-Za-z0-9_-]{1,64}$/.test(o.mcp)) throw new Error('mcp');
  if (o.xerjCmd === '-' && !o.mcp && o.mode !== 'augment') throw new Error('hint/redirect must name a tool');
  if (BINARY_MODES.some((m) => o.modes.has(m)) && (o.xerjCmd === '-' || !o.xerjCmd)) throw new Error('prefetch/compact/rewrite/memory need --xerj-cmd');
  if (typeof o.memoryDir !== 'string' || !o.memoryDir || o.memoryDir.includes('\0')) throw new Error('memory-dir');
  if (o.memoryNs !== null && (!NS_RE.test(o.memoryNs) || o.memoryNs.includes('..'))) throw new Error('memory-ns');
  for (const n of ['maxRedirects', 'cap', 'k', 'budget', 'prefetchBytes', 'prefetchMs', 'code']) if (!Number.isInteger(o[n]) || o[n] < 0) throw new Error(n);
  return o;
}

function loopbackUrl(raw) {
  const u = new URL(raw);
  if (u.protocol !== 'http:') throw new Error('only http loopback');
  const h = u.hostname.replace(/^\[|\]$/g, '');
  if (!(h === 'localhost' || h === '::1' || /^127\.\d+\.\d+\.\d+$/.test(h))) throw new Error('not loopback');
  return u;
}

function auth() {
  if (process.env.XERJ_AUTH) return process.env.XERJ_AUTH;
  if (process.env.XERJ_API_KEY) return 'ApiKey ' + process.env.XERJ_API_KEY;
  return null;
}

// POST JSON to the loopback node with connect + total timeouts and a body cap.
function post(base, pathname, body, totalMs) {
  return new Promise((resolve, reject) => {
    const data = Buffer.from(JSON.stringify(body));
    const headers = { 'content-type': 'application/json', 'content-length': data.length };
    const a = auth();
    if (a) headers.authorization = a;
    const req = http.request({ host: base.hostname.replace(/^\[|\]$/g, ''), port: base.port || 80,
      method: 'POST', path: pathname, headers, agent: false }, (res) => {
      if (res.statusCode < 200 || res.statusCode > 299) { res.resume(); reject(new Error('status ' + res.statusCode)); return; }
      const chunks = []; let n = 0;
      res.on('data', (c) => { n += c.length; if (n > MAX_BODY) { req.destroy(new Error('body cap')); } else chunks.push(c); });
      res.on('end', () => { try { resolve(JSON.parse(Buffer.concat(chunks).toString('utf8'))); } catch (e) { reject(e); } });
      res.on('error', reject);
    });
    const total = setTimeout(() => req.destroy(new Error('timeout')), totalMs);
    req.on('socket', (s) => {
      const c = setTimeout(() => req.destroy(new Error('connect timeout')), CONNECT_MS);
      s.once('connect', () => clearTimeout(c));
      s.once('close', () => clearTimeout(c));
    });
    req.on('error', (e) => { clearTimeout(total); reject(e); });
    req.on('close', () => clearTimeout(total));
    req.end(data);
  });
}

// --- catalog: which prefix covers this cwd? ---------------------------------
function coveringPrefix(resp, cwd, pinned) {
  if (!resp || resp.timed_out === true) return null;
  if (resp._shards && resp._shards.failed) return null;
  const hits = resp.hits && resp.hits.hits;
  const total = resp.hits && resp.hits.total;
  if (!Array.isArray(hits) || !total || total.relation !== 'eq' || total.value > hits.length) return null;
  const runs = hits.map((h) => h && h._source).filter((r) => r && r.doc_kind === 'run'
    && typeof r.prefix === 'string' && typeof r.root === 'string' && typeof r.started === 'string');
  const covers = (root) => cwd === root || cwd.startsWith(root.endsWith('/') ? root : root + '/');
  // A prefix is usable when its latest cohort has one root, covering cwd, all nonempty.
  const usable = new Map();
  for (const p of new Set(runs.map((r) => r.prefix))) {
    if (!PREFIX_RE.test(p)) continue;
    const mine = runs.filter((r) => r.prefix === p);
    const latest = mine.map((r) => r.started).sort().pop();
    const cohort = mine.filter((r) => r.started === latest);
    const roots = new Set(cohort.map((r) => r.root));
    if (roots.size !== 1) continue;
    const root = cohort[0].root;
    if (!covers(root) || !cohort.every((r) => Number(r.records_total) > 0)) continue;
    usable.set(p, { prefix: p, root, started: latest });
  }
  if (pinned) return usable.get(pinned) || null;
  let best = [];
  for (const u of usable.values()) {
    if (!best.length || u.root.length > best[0].root.length) best = [u];
    else if (u.root.length === best[0].root.length) best.push(u);
  }
  return best.length === 1 ? best[0] : null; // two prefixes on one root: ambiguous, abstain
}

async function catalog(base, cwd, pinned) {
  const resp = await post(base, '/autoindex-catalog/_search', {
    size: 200, track_total_hits: true, query: { term: { doc_kind: 'run' } },
    _source: ['doc_kind', 'root', 'prefix', 'started', 'records_total'] }, CATALOG_MS);
  return coveringPrefix(resp, cwd, pinned);
}

// --- pattern -> search words -------------------------------------------------
const EXT = new Set(['rs', 'ts', 'tsx', 'js', 'jsx', 'cjs', 'mjs', 'py', 'go', 'java', 'kt', 'c', 'h', 'cc',
  'cpp', 'hpp', 'cs', 'rb', 'php', 'swift', 'md', 'txt', 'json', 'toml', 'yaml', 'yml', 'sh', 'html', 'css',
  'sql', 'lock', 'xml', 'jsonl', 'csv']);

function regexWords(p) {
  if (typeof p !== 'string') return '';
  let s = p.slice(0, 512)
    .replace(/\\[pP]\{[^}]*\}/g, ' ')
    .replace(/\[[^\]]*\]/g, ' ')            // character classes
    .replace(/\{\d*,?\d*\}/g, ' ')          // quantifiers
    .replace(/\(\?[:=!<]+/g, ' ')            // group flags
    .replace(/\\[bBsSwWdDnrtAzZ]/g, ' ')    // escapes that are classes/anchors
    .replace(/\\(.)/g, '$1')                // escaped literals
    .replace(/\.[*+?]/g, ' ')
    .replace(/[\^$*+?()|\\]/g, ' ');
  return words(s);
}

function globWords(p) {
  if (typeof p !== 'string') return '';
  const parts = p.slice(0, 512).replace(/[*?{}\[\],!]/g, ' ').split(/[\/\s.]+/)
    .filter((t) => t && !EXT.has(t.toLowerCase()));
  return words(parts.join(' '), 3);
}

function words(s, min = 2) {
  const seen = new Set(); const out = [];
  for (const t of s.split(/[^A-Za-z0-9_:.\-]+/)) {
    const w = t.replace(/^[.:\-]+|[.:\-]+$/g, '');
    if (w.length < min || seen.has(w.toLowerCase())) continue;
    seen.add(w.toLowerCase()); out.push(w);
    if (out.length >= 8) break;
  }
  return out.join(' ');
}

// Minimal POSIX-ish word splitter for `rg ...` / `grep ...` Bash commands.
function shellWords(cmd) {
  const out = []; let cur = ''; let q = null; let any = false;
  for (let i = 0; i < cmd.length; i++) {
    const c = cmd[i];
    if (q) { if (c === q) q = null; else if (c === '\\' && q === '"' && i + 1 < cmd.length) cur += cmd[++i]; else cur += c; continue; }
    if (c === "'" || c === '"') { q = c; any = true; continue; }
    if (c === '\\' && i + 1 < cmd.length) { cur += cmd[++i]; any = true; continue; }
    if (/\s/.test(c)) { if (any || cur) out.push(cur); cur = ''; any = false; continue; }
    if (c === '|' || c === ';' || c === '&') { if (any || cur) out.push(cur); out.push(c); cur = ''; any = false; continue; }
    cur += c;
  }
  if (any || cur) out.push(cur);
  return out;
}

const RG_ARG = new Set(['-g', '--glob', '-t', '--type', '-T', '--type-not', '-A', '-B', '-C', '-m', '--max-count',
  '--context', '--after-context', '--before-context', '-M', '--max-columns', '-j', '--threads', '--iglob',
  '--max-depth', '-d', '--color', '--colors', '--sort', '--sortr', '-E', '--encoding', '--include', '--exclude',
  '--exclude-dir', '-r', '--replace']);

function bashPattern(cmd) {
  if (typeof cmd !== 'string' || cmd.length > 4096) return null;
  const toks = shellWords(cmd);
  for (let i = 0; i < toks.length; i++) {
    const prev = toks[i - 1];
    if (i > 0 && !['|', ';', '&'].includes(prev)) continue;
    let j = i;
    while (j < toks.length && /^[A-Za-z_][A-Za-z0-9_]*=/.test(toks[j])) j++;
    const prog = path.basename(toks[j] || '');
    if (!['rg', 'grep', 'egrep', 'fgrep'].includes(prog)) continue;
    let pat = null;
    for (let k = j + 1; k < toks.length && !['|', ';', '&'].includes(toks[k]); k++) {
      const t = toks[k];
      if (t === '-e' || t === '--regexp') { pat = toks[k + 1]; break; }
      if (t.startsWith('--regexp=')) { pat = t.slice(9); break; }
      if (t === '--') { pat = toks[k + 1]; break; }
      if (RG_ARG.has(t)) { k++; continue; }
      if (t.startsWith('-')) continue;
      pat = t; break;
    }
    if (pat) return pat;
  }
  return null;
}

// --- search + compact rendering ---------------------------------------------
async function search(base, prefix, q, k) {
  const one = /^[A-Za-z_][A-Za-z0-9_]*$/.test(q);
  const should = [{ simple_query_string: { query: q, default_operator: 'or' } }];
  if (one) {
    should.push({ term: { name: { value: q, boost: 10 } } });
    should.push({ match_phrase: { defs: { query: q, boost: 8 } } });
  }
  return post(base, `/${prefix}-*/_search?strict_unknown_fields=false`, {
    size: Math.max(k * 2, 6), query: { bool: { should } },
    _source: ['ax_path', 'path', 'line', 'start_line', 'ax_locator'], fields: ['_passage'] }, SEARCH_MS);
}

const SYNTHETIC = new Set(['defs', 'title', 'name']);

// Port of passage_text_and_origin + matched line (engine/crates/xerj-common/src/xccode/passage.rs:661).
function locate(hit, terms) {
  const src = hit._source || {};
  const file = src.ax_path || src.path;
  if (typeof file !== 'string') return null;
  const pos = (v) => (Number.isInteger(v) && v > 0 ? v : null);
  const startLine = pos(src.start_line); const line = pos(src.line);
  const p = hit.fields && Array.isArray(hit.fields._passage) ? hit.fields._passage[0] : null;
  let text = p && typeof p.text === 'string' ? p.text : '';
  let origin = line || startLine;
  if (p && !SYNTHETIC.has(p.field) && text) {
    const ord = Number.isInteger(p.ordinal) ? p.ordinal : 0;
    if (startLine) origin = startLine + ord;
    else if (p.start_offset !== undefined && p.field === 'body') origin = ord || null;
  }
  const lines = text.split('\n');
  let idx = lines.findIndex((l) => terms.some((t) => l.toLowerCase().includes(t)));
  if (idx < 0) idx = lines.findIndex((l) => l.trim());
  if (idx < 0) idx = 0;
  const at = origin ? origin + idx : null;
  const snippet = (lines[idx] || '').replace(/\s+/g, ' ').trim().slice(0, 120);
  return { loc: at ? `${file}:${at}` : file, snippet };
}

function render(resp, q, prefix, k, cap) {
  const hits = resp && resp.hits && Array.isArray(resp.hits.hits) ? resp.hits.hits : [];
  const terms = q.toLowerCase().split(/\s+/).filter(Boolean);
  const seen = new Set(); const rows = [];
  for (const h of hits) {
    const r = locate(h, terms);
    if (!r || seen.has(r.loc)) continue;
    seen.add(r.loc);
    rows.push(r.snippet ? `${r.loc} ${r.snippet}` : r.loc);
    if (rows.length >= k) break;
  }
  if (!rows.length) return null;
  let out = `XERJ results (index ${prefix}, lexical) for "${q.slice(0, 80)}":`;
  for (const row of rows) {
    if (Buffer.byteLength(out + '\n' + row) > cap) break;
    out += '\n' + row;
  }
  return out.includes('\n') ? out : null;
}

// --- rewrite: Bash rg/grep -> xerj rg/grep --------------------------------------
const sq = (s) => (/^[A-Za-z0-9_\/.:=@%+,-]+$/.test(String(s)) ? String(s) : `'${String(s).replace(/'/g, `'\\''`)}'`);

// Split at top-level separators (outside quotes): returns [{text, sep}] pieces.
function splitTop(cmd, seps) {
  const out = []; let cur = ''; let q = null;
  for (let i = 0; i < cmd.length; i++) {
    const c = cmd[i];
    if (q) { cur += c; if (c === q) q = null; else if (c === '\\' && q === '"' && i + 1 < cmd.length) cur += cmd[++i]; continue; }
    if (c === "'" || c === '"') { q = c; cur += c; continue; }
    if (c === '\\' && i + 1 < cmd.length) { cur += c + cmd[++i]; continue; }
    const sep = seps.find((s) => cmd.startsWith(s, i));
    if (sep) { out.push({ text: cur, sep }); cur = ''; i += sep.length - 1; continue; }
    cur += c;
  }
  if (q) return null; // unbalanced quotes: do not touch
  out.push({ text: cur, sep: '' });
  return out;
}

const HEAD_RE = /^\s*head(\s+(-n\s*)?-?\d+|\s+-n\d+)?\s*$/;
const PROG_RE = /^(\s*)((?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*)(rg|grep|egrep|fgrep)(?=\s|$)([\s\S]*)$/;

// The N of a plain `head` tail.
const headLines = (tail) => Number((/\d+/.exec(tail) || ['10'])[0]);

// Rewrite one `&&`/`||`/`;` segment; null when it is not a plain rg/grep.
// `flags`: xerj's own, put before the caller's.
function rewriteSegment(seg, xerjCmd, flags = '') {
  const pipes = splitTop(seg, ['||', '|']);
  if (!pipes) return null;
  if (pipes.some((p) => p.sep === '||')) return null;
  const head = pipes[0].text;
  if (!pipes.slice(1).every((p) => HEAD_RE.test(p.text))) return null; // other filters change semantics
  const m = PROG_RE.exec(head);
  if (!m) return null;
  const [, lead, env, prog] = m;
  let rest = m[4];
  if (/(^|\s)(--files|--json|--type-list|--pre|-f|--file|--null-data|-z|-U|--multiline|-P|--pcre2|-r\S*\s*--replace|--passthru)(\s|=|$)/.test(rest)) return null;
  const sub = prog === 'rg' ? 'rg' : 'grep';
  const extra = prog === 'egrep' ? ' -E' : prog === 'fgrep' ? ' -F' : '';
  let tails = pipes.slice(1).map((p) => p.text);
  // `| head -N` limits the matching lines; as a flag it does not also cut the
  // code printed after them.
  if (flags && tails.length === 1) { flags += ` --lines ${headLines(tails[0])}`; rest = rest.trimEnd(); tails = []; }
  const out = `${lead}${env}${sq(xerjCmd)} ${sub}${extra}${tails.length ? '' : flags}${rest}`;
  return [out, ...tails].join('|');
}

function rewriteBash(cmd, xerjCmd, code = 0) {
  if (typeof cmd !== 'string' || !cmd.trim() || cmd.length > 4096) return null;
  if (/[`\n]|\$\(|<<|<\(|>\(/.test(cmd)) return null;
  if (cmd.includes(xerjCmd + ' rg') || cmd.includes(xerjCmd + ' grep')) return null;
  const segs = splitTop(cmd, ['&&', ';']);
  if (!segs) return null;
  const searches = segs.filter(({ text }) => rewriteSegment(text, xerjCmd) !== null).length;
  const flags = code && searches ? ` --code ${Math.floor(code / searches)}` : '';
  let changed = 0;
  const out = segs.map(({ text, sep }) => {
    const r = rewriteSegment(text, xerjCmd, flags);
    if (r !== null) changed++;
    return (r === null ? text : r) + sep;
  }).join('');
  return changed ? out : null;
}

// The built-in Grep tool's input as `xerj rg` arguments; null when unsupported.
function grepArgs(input) {
  if (!input || typeof input.pattern !== 'string' || !input.pattern) return null;
  if (input.multiline) return null;
  const a = [];
  const mode = input.output_mode || 'files_with_matches';
  if (mode === 'files_with_matches') a.push('-l');
  else if (mode === 'count') a.push('-c');
  else if (mode !== 'content') return null;
  if (input['-i']) a.push('-i');
  for (const f of ['-A', '-B', '-C']) if (Number.isInteger(input[f]) && input[f] > 0 && mode === 'content') a.push(`${f}${input[f]}`);
  if (Number.isInteger(input.context) && input.context > 0 && mode === 'content') a.push(`-C${input.context}`);
  if (typeof input.glob === 'string' && input.glob) a.push('-g', input.glob);
  if (typeof input.type === 'string' && input.type) a.push('-t', input.type);
  a.push('-e', input.pattern);
  if (typeof input.path === 'string' && input.path) a.push(input.path);
  return a;
}

function runXerj(o, args, cwd, ms = XERJ_RUN_MS) {
  const { execFile } = require('node:child_process');
  return new Promise((resolve) => {
    execFile(o.xerjCmd, args, { cwd, timeout: ms, maxBuffer: 1 << 20, env: { ...process.env, XERJ_URL: o.url } },
      (err, stdout) => resolve({ code: err ? (err.code ?? 1) : 0, out: String(stdout || '') }));
  });
}

// --- prefetch: prompt -> the xerj_search reply -------------------------------
const STOP = new Set(['what', 'which', 'when', 'where', 'does', 'that', 'this', 'with', 'from', 'into', 'have',
  'there', 'their', 'about', 'would', 'should', 'could', 'after', 'before', 'value', 'actually', 'really']);

function promptQuery(prompt) {
  if (typeof prompt !== 'string') return '';
  return prompt.replace(/\s+/g, ' ').trim().slice(0, 1200);
}

function identifiers(q) {
  const out = [];
  for (const t of q.match(/[A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)*/g) || []) {
    const name = t.includes('::') ? t.split('::').pop() : t;
    // snake_case, camelCase/PascalCase with a lower-case run after the hump, or CONST_CASE;
    // not short acronyms (kNN, HNSW) the index cannot resolve to one definition.
    const shaped = /[A-Za-z0-9]_[A-Za-z0-9]/.test(name) || /[a-z][A-Z][a-z]/.test(name) || /^[A-Z][A-Z0-9]*_[A-Z0-9_]+$/.test(name);
    if (name.length >= 5 && shaped && !STOP.has(name.toLowerCase()) && !out.includes(name)) out.push(name);
    if (out.length >= 2) break;
  }
  return out;
}

function isNonSearchPrompt(q) {
  const s = (q || '').trim();
  if (!s) return true;
  if (identifiers(s).length > 0) return false;
  if (/(?:^|\s)[\w.-]+\/[\w./-]+|\.(?:rs|py|ts|tsx|js|jsx|go|java|c|cpp|h|md|toml|yaml|yml|json)\b/i.test(s)) {
    return false;
  }
  const low = s.toLowerCase().replace(/[^a-z0-9\s]/g, ' ').replace(/\s+/g, ' ').trim();
  const words = low ? low.split(' ') : [];
  if (words.length === 0) return true;
  // Pure arithmetic / numeric question (e.g., "what is 17 * 23?")
  const nonNum = words.filter((w) => !/^\d+$/.test(w) && !['what', 'is', 'equals', 'plus', 'minus', 'times', 'divided', 'by', 'compute', 'calculate'].includes(w));
  if (nonNum.length === 0) return true;
  if (words.length <= 12) {
    const conversational = /^(?:looks good|thanks|thank you|thx|yes|yep|yeah|ok|okay|sure|sounds good|sounds great|great|nice|awesome|cool|perfect|go ahead|proceed|continue|please|lgtm|approved|do it)\b/;
    const shellAction = /\b(?:cargo\s+(?:test|fmt|clippy|check|build)|git\s+(?:status|diff|log|commit|push|pull|add|rebase)|npm\s+test|pytest|commit and push|rename that|format with)\b/;
    const searchIntent = /\b(?:where|how\s+does|which\s+callers|explain|find|search|trace|compare|architecture|implement(?:ed|ation)?|defined)\b/;
    if ((conversational.test(low) || shellAction.test(low)) && !searchIntent.test(low)) {
      return true;
    }
  }
  return false;
}

// `xerj prefetch` prints one page (or nothing), already inside --budget bytes
// and --timeout-ms (xerj-mcp prefetch.rs).
async function prefetchBlock(o, cov, cwd, prompt, bytes = o.prefetchBytes) {
  const q = promptQuery(prompt);
  if (isNonSearchPrompt(q)) return null;
  if (q.split(/\s+/).filter((w) => w.length > 2).length < 2 && !identifiers(q).length) return null;
  const args = ['prefetch', '--prefix', cov.prefix, '--url', o.url, '--budget', String(bytes),
    '--timeout-ms', String(o.prefetchMs), '--', q];
  const r = await runXerj(o, args, cwd, o.prefetchMs + 700);
  if (r.code !== 0) return null;
  const text = r.out.trim();
  if (!text || Buffer.byteLength(text) > bytes) return null;
  return text;
}

// --- shell guard: a wait loop whose `pgrep -f` matches its own shell ---------
// Claude Code runs a Bash command as `bash -c "<the whole command>"`, so
// `while pgrep -f "run.sh --agent"; do sleep 30; done` finds its own shell
// (the pattern is in that shell's argv) and never ends; `pkill -f PAT` kills
// its own shell before the rest of the command runs. On 2026-12-09 21 such
// loops slept for up to 14 h across one session's agents. The check is pure
// text, needs no node, and acts only when the pattern, compiled as the
// extended regex pgrep uses, matches the command's own text.
const GUARD_MAX = 16 * 1024;
const PG_ARG = new Set(['d', 'g', 'G', 'P', 's', 't', 'u', 'U', 'F', 'r', 'O']);
const PG_LONG_ARG = new Set(['--delimiter', '--pgroup', '--group', '--parent', '--session', '--terminal', '--euid',
  '--uid', '--pidfile', '--signal', '--ns', '--nslist', '--runstates', '--older', '--env', '--cgroup']);
const POSIX_CLASS = { alpha: 'A-Za-z', digit: '0-9', alnum: 'A-Za-z0-9', upper: 'A-Z', lower: 'a-z', space: ' \\t\\n\\r\\f\\v',
  blank: ' \\t', punct: '!-\\/:-@\\[-`{-~', xdigit: '0-9A-Fa-f', word: 'A-Za-z0-9_', cntrl: '\\x00-\\x1f\\x7f',
  print: '\\x20-\\x7e', graph: '\\x21-\\x7e' };

// POSIX extended regex (as pgrep compiles it) -> JS RegExp source; null when unsure.
function ereToJs(p) {
  let out = '';
  for (let i = 0; i < p.length; i++) {
    const c = p[i];
    if (c === '\\') {
      const n = p[++i];
      if (n === undefined) return null;
      if (n === '<' || n === '>') out += '\\b';
      else if ('wWsSbB'.includes(n) || /[1-9]/.test(n)) out += '\\' + n;
      else if (/[A-Za-z0-9]/.test(n)) out += n;            // `\d` is a literal d in ERE
      else out += '\\' + n;
      continue;
    }
    if (c === '[') {
      let j = i + 1; let cls = '[';
      if (p[j] === '^') { cls += '^'; j++; }
      if (p[j] === ']') { cls += '\\]'; j++; }
      for (; j < p.length && p[j] !== ']'; j++) {
        const m = /^\[:([a-z]+):\]/.exec(p.slice(j));
        if (m) { if (!POSIX_CLASS[m[1]]) return null; cls += POSIX_CLASS[m[1]]; j += m[0].length - 1; continue; }
        cls += (p[j] === '\\' || p[j] === '[') ? '\\' + p[j] : p[j];
      }
      if (j >= p.length) return null;
      out += cls + ']'; i = j;
      continue;
    }
    out += c;
  }
  return out;
}

function ereTest(pattern, text, ci) {
  const src = ereToJs(pattern);
  if (src === null) return null;
  try { return new RegExp(src, ci ? 'i' : '').test(text); } catch { return null; }
}

// What the guarded shell's own argv looks like: the command itself, and the
// form Claude Code passes it in (`eval '<command>'`, each ' written '"'"').
const selfTexts = (cmd) => ['/bin/bash -c ' + cmd, `eval '${cmd.replace(/'/g, `'"'"'`)}'`];

// One shell word from `i`: its value, raw span and quoting.
function shellWord(cmd, i) {
  while (i < cmd.length && /[ \t]/.test(cmd[i])) i++;
  const start = i; let value = ''; let kinds = new Set(); let expands = false;
  while (i < cmd.length) {
    const c = cmd[i];
    if (c === "'") {
      const e = cmd.indexOf("'", i + 1);
      if (e < 0) return null;
      value += cmd.slice(i + 1, e); kinds.add('single'); i = e + 1; continue;
    }
    if (c === '"') {
      let j = i + 1;
      for (; j < cmd.length && cmd[j] !== '"'; j++) {
        if (cmd[j] === '\\' && j + 1 < cmd.length) { value += cmd[++j]; expands = true; continue; }
        if (cmd[j] === '$' || cmd[j] === '`') expands = true;
        value += cmd[j];
      }
      if (j >= cmd.length) return null;
      kinds.add('double'); i = j + 1; continue;
    }
    if (/[\s;&|<>()]/.test(c)) break;
    if (c === '\\') { value += cmd[i + 1] || ''; i += 2; kinds.add('plain'); expands = true; continue; }
    if (c === '$' || c === '`' || c === '*' || c === '?' || c === '[' || c === '{' || c === '~') expands = true;
    value += c; kinds.add('plain'); i++;
  }
  if (i === start) return null;
  return { value, start, end: i, quote: kinds.size === 1 ? [...kinds][0] : 'mixed', expands };
}

// Is offset `at` inside a quoted string of the top-level command?
function quotedAt(cmd, at) {
  let q = null;
  for (let i = 0; i < at; i++) {
    const c = cmd[i];
    if (q === "'") { if (c === "'") q = null; continue; }
    if (q === '"') { if (c === '\\') i++; else if (c === '"') q = null; continue; }
    if (c === '\\') { i++; continue; }
    if (c === "'" || c === '"') q = c;
  }
  return q !== null;
}

// Every `pgrep`/`pkill` with -f: {prog, at, word (the pattern), ci}.
function pgrepCalls(cmd) {
  const out = [];
  const re = /(^|[\s;&|(){}!`'"$])((?:\/[\w.\/-]*\/)?(pgrep|pkill))(?=[ \t])/g;
  let m;
  while ((m = re.exec(cmd))) {
    const at = m.index + m[1].length;
    let i = at + m[2].length; let full = false; let ci = false; let word = null;
    for (let n = 0; n < 32; n++) {
      const w = shellWord(cmd, i);
      if (!w) break;
      i = w.end;
      const v = w.value;
      if (v === '--') { word = shellWord(cmd, i); break; }
      if (v === '--full') { full = true; continue; }
      if (v === '--ignore-case') { ci = true; continue; }
      if (v.startsWith('--')) { if (PG_LONG_ARG.has(v)) { const a = shellWord(cmd, i); if (!a) break; i = a.end; } continue; }
      if (/^-[A-Z0-9]+$/.test(v) || /^-SIG/.test(v)) continue;  // pkill -9 / -TERM / -SIGKILL
      if (v.startsWith('-') && v.length > 1) {
        for (let k = 1; k < v.length; k++) {
          const f = v[k];
          if (f === 'f') full = true;
          else if (f === 'i') ci = true;
          else if (PG_ARG.has(f)) { if (k === v.length - 1) { const a = shellWord(cmd, i); if (a) i = a.end; } break; }
        }
        continue;
      }
      word = w; break;
    }
    if (full && word) out.push({ prog: m[3], at, word, ci, subst: m[1] === '(' && cmd[m.index - 1] === '$' });
  }
  return out;
}

// [start, end) spans of while/until loops (keyword .. its `done`), quote-blind
// so a loop inside `timeout 600 sh -c '…'` counts too.
function loopSpans(cmd) {
  const re = /(^|[\s;&|(){}!'"])(while|until|for|select|done)(?=[\s;&|()'"]|$)/g;
  const stack = []; const spans = []; let m;
  while ((m = re.exec(cmd))) {
    const at = m.index + m[1].length;
    if (m[2] === 'done') { const o = stack.pop(); if (o && (o.kw === 'while' || o.kw === 'until')) spans.push([o.at, at]); }
    else stack.push({ kw: m[2], at });
  }
  return spans;
}

// `run.sh --agent` -> `[r]un.sh --agent`: the first literal character of each
// alternative becomes a one-character bracket expression. Same matches, but
// the command's own text (`[r]un.sh`) no longer matches it.
function bracketPattern(p) {
  let out = ''; let want = true; let changed = false;
  for (let i = 0; i < p.length; i++) {
    const c = p[i];
    if (c === '\\') { out += c + (p[i + 1] || ''); i++; want = false; continue; }
    if (c === '[') {
      const j = p.indexOf(']', p[i + 1] === ']' ? i + 2 : i + 1);
      if (j < 0) return null;
      out += p.slice(i, j + 1); i = j; want = false; continue;
    }
    if (c === '|') { out += c; want = true; continue; }
    if (c === '{' && /^\{\d*(,\d*)?\}/.test(p.slice(i))) { const j = p.indexOf('}', i); out += p.slice(i, j + 1); i = j; continue; }
    if (want && !'.[]()|*+?{}^$\\'.includes(c)) {
      out += `[${c}]`; want = false; changed = true; continue;
    }
    if (want && c !== '(' && c !== '^') want = false;
    out += c;
  }
  return changed ? out : null;
}

const GUARD_HINT = 'wait on a PID instead: `P=$(pgrep -of \'[x]yz\'); while kill -0 $P 2>/dev/null; do sleep 10; done`, or `$!` from the command you started';

// The calls that cannot work: a pgrep/pkill -f inside a while/until loop (or
// any pkill -f) whose pattern matches the command's own text.
// Heredoc bodies are data (a script that only mentions `while pgrep`), not
// commands: blank them, keeping every offset, before looking for calls/loops.
function maskHeredocs(cmd) {
  const re = /<<(-?)[ \t]*(['"]?)([A-Za-z_][A-Za-z0-9_]*)\2/g;
  let out = cmd; let m;
  while ((m = re.exec(cmd))) {
    const bodyStart = cmd.indexOf('\n', m.index);
    if (bodyStart < 0) break;
    const lines = cmd.slice(bodyStart + 1).split('\n');
    let end = cmd.length; let off = bodyStart + 1;
    for (const l of lines) {
      if ((m[1] ? l.replace(/^\t+/, '') : l) === m[3]) { end = off; break; }
      off += l.length + 1;
    }
    out = out.slice(0, bodyStart + 1) + out.slice(bodyStart + 1, end).replace(/[^\n]/g, ' ') + out.slice(end);
    re.lastIndex = Math.max(re.lastIndex, end);
  }
  return out;
}

// The calls that cannot work: a pgrep/pkill -f whose pattern matches the
// command's own text, either inside a while/until loop (`hard`: rewritten, or
// denied when that is impossible) or a one-shot pkill -f / a `$(pgrep -f …)`
// feeding `tail --pid` or `kill -0` (`soft`: rewritten when possible, never denied).
function selfMatches(cmd) {
  const texts = selfTexts(cmd);
  const code = maskHeredocs(cmd);
  const loops = loopSpans(code);
  const waits = /--pid[= ]|\bkill -0\b/.test(code);
  const bad = [];
  for (const call of pgrepCalls(code)) {
    const pat = call.word.value;
    if (!pat || (call.word.expands && call.word.quote !== 'single')) continue; // `$VAR`, globs: text unknown
    const looping = loops.some(([a, b]) => a < call.at && call.at < b);
    const soft = call.prog === 'pkill' || (waits && call.subst);
    if (!looping && !soft) continue;                                        // one-shot pgrep: allowed
    if (!texts.some((t) => ereTest(pat, t, call.ci))) continue;
    bad.push({ ...call, looping });
  }
  return bad;
}

// null = allow untouched; {command, note} = rewrite; {deny} = block with a reason.
function shellGuard(cmd) {
  if (typeof cmd !== 'string' || !cmd || cmd.length > GUARD_MAX) return null;
  if (!/\bp(grep|kill)\b/.test(cmd)) return null;
  const bad = selfMatches(cmd);
  if (!bad.length) return null;
  const b = bad.find((x) => x.looping) || bad[0];
  const why = b.looping ? 'the wait loop could never end' : 'pkill would kill this shell';
  // Rewrite every offending pattern to its bracket form, back to front.
  let next = cmd;
  for (const call of [...bad].sort((x, y) => y.word.start - x.word.start)) {
    const w = call.word; const nb = bracketPattern(w.value);
    let raw = null;
    if (nb && !quotedAt(cmd, call.at)) {
      if ((w.quote === 'single' || w.quote === 'plain') && !nb.includes("'")) raw = `'${nb}'`;
      else if (w.quote === 'double' && !/[$`"\\]/.test(nb)) raw = `"${nb}"`;
    }
    if (raw === null) { next = null; break; }
    next = next.slice(0, w.start) + raw + next.slice(w.end);
  }
  // Accept the rewrite only when nothing in the new command still matches itself.
  if (next !== null && !selfMatches(next).length) {
    const pats = [...new Set(bad.map((x) => JSON.stringify(x.word.value)))].join(', ');
    return { command: next, note: `xerj shell guard: ${b.prog} -f ${pats} matched this command's own shell (Claude Code runs it as bash -c "<command>"), so ${why}. The pattern now starts with a one-character bracket ([x]yz): same processes, but not this command.` };
  }
  if (!bad.some((x) => x.looping)) return null; // soft cases are never denied
  return { deny: `xerj shell guard: \`${b.prog} -f ${JSON.stringify(b.word.value)}\` matches this command's own text (Claude Code runs it as bash -c "<command>"), so ${why}. Write the pattern as '[x]yz' (first character in brackets), or ${GUARD_HINT}.` };
}

// --- memory: capture written notes, recall them before the first turn ---------
// The memory dir, resolved against the session folder (real path when it exists).
function memoryDir(o, cwd) {
  const d = path.resolve(cwd, o.memoryDir);
  try { return fs.realpathSync(d); } catch { return d; }
}
const memoryNs = (o, dir) => o.memoryNs || 'mem-' + sha(dir).slice(0, 16);
const inside = (file, dir) => file === dir || file.startsWith(dir.endsWith('/') ? dir : dir + '/');

// PostToolUse Write/Edit/MultiEdit: store the file as one memory (upsert by path).
async function captureMemory(o, base, cwd, input) {
  if (!input || typeof input.file_path !== 'string' || !input.file_path) return 'no-path';
  const dir = memoryDir(o, cwd);
  let file;
  try { file = fs.realpathSync(path.resolve(cwd, input.file_path)); } catch { return 'no-file'; }
  if (!inside(file, dir) || file === dir) return 'outside-memory-dir';
  let st;
  try { st = fs.lstatSync(file); } catch { return 'no-file'; }
  if (!st.isFile()) return 'not-a-file';
  const fd = fs.openSync(file, 'r');
  let buf;
  try {
    buf = Buffer.alloc(Math.min(st.size, MEMORY_MAX_BYTES));
    const n = fs.readSync(fd, buf, 0, buf.length, 0);
    buf = buf.subarray(0, n);
  } finally { fs.closeSync(fd); }
  if (buf.includes(0)) return 'binary';
  const text = buf.toString('utf8');
  if (!text.trim()) return 'empty';
  const rel = inside(file, cwd) ? path.relative(cwd, file) : file;
  const savedAt = new Date().toISOString().replace(/\.\d+Z$/, 'Z');
  await post(base, `/_memory/${memoryNs(o, dir)}`, { id: 'file-' + sha(file).slice(0, 24), text,
    metadata: { path: rel, saved_at: savedAt, source: 'file', truncated: st.size > MEMORY_MAX_BYTES } }, STORE_MS);
  return 'memory-capture';
}

// UserPromptSubmit: `xerj prefetch --memory NS` on the prompt; null when it prints nothing.
async function memoryBlock(o, cwd, prompt) {
  const bytes = o.modes.has('prefetch') ? Math.min(o.prefetchBytes, MEMORY_BYTES) : o.prefetchBytes;
  if (typeof prompt !== 'string') return null;
  const dir = memoryDir(o, cwd);
  if (!fs.existsSync(dir)) return null; // nothing was ever captured from here
  const q = prompt.replace(/\s+/g, ' ').trim().slice(0, 1200);
  if (q.split(' ').filter((w) => w.length > 2).length < 2) return null;
  const args = ['prefetch', '--memory', memoryNs(o, dir), '--url', o.url, '--budget', String(bytes),
    '--timeout-ms', String(o.prefetchMs), '--', q];
  const r = await runXerj(o, args, cwd, o.prefetchMs + 700);
  if (r.code !== 0) return null;
  const text = r.out.trim();
  if (!text || Buffer.byteLength(text) > bytes) return null;
  return text;
}

// --- per-session state (hashed) ---------------------------------------------
function stateFile() {
  const dir = process.env.XERJ_HOOKS_STATE
    || path.join(process.env.XDG_STATE_HOME || path.join(os.homedir(), '.local', 'state'), 'xerj-hooks');
  return path.join(dir, 'sessions.json');
}
const sha = (s) => crypto.createHash('sha256').update(String(s)).digest('hex').slice(0, 32);

function loadState(file) {
  try {
    const st = fs.lstatSync(file);
    if (!st.isFile() || st.size > 256 * 1024) return { sessions: {} };
    const v = JSON.parse(fs.readFileSync(file, 'utf8'));
    return v && typeof v.sessions === 'object' ? v : { sessions: {} };
  } catch { return { sessions: {} }; }
}
function saveState(file, state) {
  const keys = Object.keys(state.sessions);
  keys.sort((a, b) => (state.sessions[a].t || 0) - (state.sessions[b].t || 0));
  while (keys.length > MAX_SESSIONS) delete state.sessions[keys.shift()];
  fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 });
  const tmp = `${file}.${process.pid}.tmp`;
  fs.writeFileSync(tmp, JSON.stringify(state), { mode: 0o600 });
  fs.renameSync(tmp, file);
}

// --- output ------------------------------------------------------------------
function toolLine(o, prefix, q) {
  if (!o.mcp && o.xerjCmd === '-') return null; // `--xerj-cmd -`: name no tool (augment arm without MCP or CLI)
  const one = q && /^[A-Za-z_][A-Za-z0-9_]*$/.test(q) && /[a-z][A-Z]|_|^[A-Z][a-z]/.test(q);
  const jq = (s) => JSON.stringify(s);
  if (o.mcp) {
    // Claude Code defers MCP schemas behind ToolSearch; an unloaded MCP tool call
    // errors, so the line says how to load the one tool it names.
    const name = `mcp__${o.mcp}__xerj_${one ? 'def' : 'search'}`;
    const args = one ? `{"symbol":${jq(q)},"prefix":${jq(prefix)}}` : `{"prefix":${jq(prefix)},"query":${jq(q || '<words>')}}`;
    return `${name} ${args} (load it via ToolSearch "select:${name}")`;
  }
  const sq = (s) => `'${String(s).replace(/'/g, `'\\''`)}'`;
  return one
    ? `${o.xerjCmd} def --prefix ${prefix} --url ${o.url} ${sq(q)}`
    : `${o.xerjCmd} search --prefix ${prefix} --url ${o.url} ${sq(q || '<words>')}`;
}

function emit(event, fields, metrics) {
  const out = JSON.stringify({ hookSpecificOutput: { hookEventName: event, ...fields } });
  process.stdout.write(out + '\n');
  metrics.bytes = Buffer.byteLength(fields.additionalContext || fields.permissionDecisionReason || '');
  metrics.stdout = Buffer.byteLength(out) + 1;
}

async function handle(o, ev, metrics) {
  const event = ev.hook_event_name;
  metrics.event = event; metrics.tool = ev.tool_name || null; metrics.mode = o.mode;
  // The shell guard needs no node, catalog or index: it reads the command only.
  if (event === 'PreToolUse' && ev.tool_name === 'Bash' && o.shellGuard === 'on') {
    const g = shellGuard(ev.tool_input && ev.tool_input.command);
    if (g && g.command) {
      emit(event, { updatedInput: { ...ev.tool_input, command: g.command }, additionalContext: g.note }, metrics);
      return 'guard-rewrite';
    }
    if (g && g.deny) {
      emit(event, { permissionDecision: 'deny', permissionDecisionReason: g.deny }, metrics);
      return 'guard-deny';
    }
  }
  const base = loopbackUrl(o.url);
  if (typeof ev.cwd !== 'string' || typeof ev.session_id !== 'string' || !ev.session_id) return 'bad-input';
  metrics.sid = sha(ev.session_id).slice(0, 12); // join key: sha256(session_id) prefix, never the raw id
  const cwd = fs.realpathSync(ev.cwd);

  if (event === 'SessionStart') {
    const cov = await catalog(base, cwd, o.prefix);
    if (!cov) return 'not-indexed';
    if (BINARY_MODES.some((m) => o.modes.has(m))) {
      const x = sq(o.xerjCmd);
      const parts = [`XERJ index "${cov.prefix}" covers this folder.`];
      if (o.modes.has('rewrite')) parts.push(`rg/grep in Bash run as ${x} rg (same matches from disk, ranked, compact; --budget N or --all for more).`);
      else if (o.modes.has('compact') && o.grep === 'compact') parts.push('Large Grep results come back ranked and compacted (every matching line of the first files kept).');
      if (o.modes.has('prefetch')) parts.push(`Ranked lines: ${x} search <words>.`);
      parts.push(`Concepts: ${x} find <words>; symbols: ${x} def --brief NAME; uses: ${x} refs NAME.`);
      emit(event, { additionalContext: parts.join(' ') }, metrics);
      return 'session-line';
    }
    const extra = o.mode === 'redirect' ? ' Grep/Glob are redirected to it once per new pattern.'
      : o.mode === 'augment' ? ' Grep/Glob results get XERJ matches appended.' : '';
    const line = toolLine(o, cov.prefix, '');
    if (!line && !extra) return 'no-tool';
    emit(event, { additionalContext: `XERJ index "${cov.prefix}" covers this folder${line ? `: ${line} returns ranked path:line passages.` : '.'}${extra}` }, metrics);
    return 'session-line';
  }

  const tool = ev.tool_name; const input = ev.tool_input || {};
  if (o.modes.has('memory') && event === 'PostToolUse' && MEMORY_TOOLS.has(tool)) {
    return captureMemory(o, base, cwd, input);
  }
  if (event === 'UserPromptSubmit' && o.modes.has('memory')) {
    // Both blocks start at once and share the bytes; each fails open on its own.
    const room = fs.existsSync(memoryDir(o, cwd)) ? Math.max(0, o.prefetchBytes - MEMORY_BYTES - 2) : o.prefetchBytes;
    const search = o.modes.has('prefetch')
      ? catalog(base, cwd, o.prefix).then((cov) => (cov ? prefetchBlock(o, cov, cwd, ev.prompt, room) : null)).catch(() => null)
      : Promise.resolve(null);
    const [a, b] = await Promise.all([search, memoryBlock(o, cwd, ev.prompt).catch(() => null)]);
    if (!a && !b) return 'no-memory';
    emit(event, { additionalContext: [a, b].filter(Boolean).join('\n\n') }, metrics);
    return a && b ? 'prefetch+memory' : a ? 'prefetch' : 'memory-prefetch';
  }
  if (event === 'UserPromptSubmit' && o.modes.has('prefetch')) {
    const cov = await catalog(base, cwd, o.prefix);
    if (!cov) return 'not-indexed';
    const text = await prefetchBlock(o, cov, cwd, ev.prompt);
    if (!text) return 'no-hits';
    emit(event, { additionalContext: text }, metrics);
    return 'prefetch';
  }
  if ((o.modes.has('rewrite') || o.modes.has('compact')) && (event === 'PreToolUse' || event === 'PostToolUse')) {
    return handleRewrite(o, ev, event, tool, input, base, cwd, metrics);
  }
  if (event === 'PreToolUse' && o.mode === 'hint') {
    if (!['Grep', 'Glob', 'Read'].includes(tool)) return 'unmatched';
    const file = stateFile(); const state = loadState(file);
    const sid = sha(ev.session_id);
    const s = state.sessions[sid] || (state.sessions[sid] = { calls: 0, reads: 0, lastHint: null, r: 0, p: [] });
    s.calls += 1; s.t = Date.now(); if (tool === 'Read') s.reads += 1;
    let result = 'throttled';
    if ((tool !== 'Read' || s.reads >= 3) && (s.lastHint === null || s.calls - s.lastHint >= HINT_INTERVAL)) {
      const cov = await catalog(base, cwd, o.prefix).catch(() => null);
      if (cov) {
        s.lastHint = s.calls;
        emit(event, { additionalContext: `This folder has an indexed XERJ corpus: try ${toolLine(o, cov.prefix, '')} or the def form for a symbol, for cited passages.` }, metrics);
        result = 'hint';
      } else result = 'not-indexed';
    }
    saveState(file, state);
    return result;
  }

  if (event === 'PreToolUse' && o.mode === 'redirect') {
    if (tool !== 'Grep' && tool !== 'Glob') return 'unmatched';   // Read is never blocked
    const q = tool === 'Grep' ? regexWords(input.pattern) : globWords(input.pattern);
    if (!q) return 'no-words';
    if (typeof input.path === 'string' && input.path) {
      const target = path.resolve(cwd, input.path);
      try { if (fs.statSync(target).isFile()) return 'single-file'; } catch { /* nonexistent: let the tool say so */ }
    }
    const file = stateFile(); const state = loadState(file);
    const sid = sha(ev.session_id);
    const s = state.sessions[sid] || (state.sessions[sid] = { calls: 0, reads: 0, lastHint: null, r: 0, p: [] });
    s.t = Date.now();
    const key = sha(`${tool}\0${input.pattern}\0${input.path || ''}`);
    if (s.p.includes(key)) { saveState(file, state); return 'retry-allowed'; }
    if (s.r >= o.maxRedirects) { saveState(file, state); return 'budget-spent'; }
    const cov = await catalog(base, cwd, o.prefix);
    if (!cov) return 'not-indexed';
    if (typeof input.path === 'string' && input.path) {
      const target = path.resolve(cwd, input.path);
      if (!(target === cov.root || target.startsWith(cov.root + '/'))) return 'outside-root';
    }
    s.r += 1; s.p.push(key); if (s.p.length > 32) s.p.shift();
    saveState(file, state);
    emit(event, { permissionDecision: 'deny', permissionDecisionReason:
      `XERJ index "${cov.prefix}" covers this folder; first run ${toolLine(o, cov.prefix, q)} (ranked path:line passages). Repeating this exact ${tool} call is allowed.` }, metrics);
    return 'redirect';
  }

  if (event === 'PostToolUse' && o.mode === 'augment') {
    let q = '';
    if (tool === 'Grep') q = regexWords(input.pattern);
    else if (tool === 'Glob') q = globWords(input.pattern);
    else if (tool === 'Bash') { const p = bashPattern(input.command); q = p ? regexWords(p) : ''; }
    else return 'unmatched';
    if (!q) return 'no-words';
    const cov = await catalog(base, cwd, o.prefix);
    if (!cov) return 'not-indexed';
    const text = render(await search(base, cov.prefix, q, o.k), q, cov.prefix, o.k, o.cap);
    if (!text) return 'no-hits';
    emit(event, { additionalContext: text }, metrics);
    return 'augment';
  }
  return 'unmatched';
}

async function handleRewrite(o, ev, event, tool, input, base, cwd, metrics) {
  if (event === 'PreToolUse' && tool === 'Bash') {
    if (!o.modes.has('rewrite')) return 'unmatched';
    const next = rewriteBash(input.command, o.xerjCmd, o.code);
    if (!next) return 'no-rewrite';
    const cov = await catalog(base, cwd, o.prefix);
    if (!cov) return 'not-indexed';
    emit(event, { updatedInput: { ...input, command: next } }, metrics);
    metrics.bytes = 0;
    return 'rewrite';
  }
  if (tool !== 'Grep' || o.grep === 'off') return 'unmatched';
  const args = grepArgs(input);
  if (!args) return 'grep-unsupported';
  if (event === 'PreToolUse' && o.grep === 'deny') {
    const cov = await catalog(base, cwd, o.prefix);
    if (!cov) return 'not-indexed';
    emit(event, { permissionDecision: 'deny', permissionDecisionReason:
      `Run this in Bash instead (same matches, ranked, compact): ${sq(o.xerjCmd)} rg ${args.map(sq).join(' ')}` }, metrics);
    return 'grep-deny';
  }
  if (event === 'PostToolUse' && o.grep === 'compact') {
    // A paged call (offset) asks for a later page; a compacted first page would repeat.
    if (Number.isInteger(input.offset) && input.offset > 0) return 'paged';
    const resp = ev.tool_response;
    if (!resp || typeof resp !== 'object') return 'no-response';
    const orig = typeof resp.content === 'string' && resp.content ? resp.content
      : Array.isArray(resp.filenames) ? resp.filenames.join('\n') : '';
    const withCode = o.code > 0 && input.output_mode !== 'count';
    if (!orig || (!withCode && Buffer.byteLength(orig) <= o.budget)) return 'small-enough';
    const cov = await catalog(base, cwd, o.prefix);
    if (!cov) return 'not-indexed';
    // --keep-top: the first files keep every matching line (only their
    // context and later files are trimmed), so the line that answers is not
    // hidden behind "+N more" in a long Markdown file.
    const r = await runXerj(o, ['rg', '--budget', String(Math.max(o.budget, RG_BUDGET)), '--keep-top', String(KEEP_TOP),
      ...(withCode ? ['--code', String(o.code)] : []), ...args], cwd);
    // Without added code, replace only for a real saving (>= 15%): a
    // near-equal swap just reorders.
    const saves = Buffer.byteLength(orig) > o.budget && Buffer.byteLength(r.out) <= 0.85 * Buffer.byteLength(orig);
    if (r.code !== 0 || !r.out.trim() || !(saves || r.out.includes(CODE_MARK))) return 'not-smaller';
    const out = JSON.stringify({ hookSpecificOutput: { hookEventName: event, updatedToolOutput:
      { ...resp, mode: 'content', filenames: [], content: r.out.replace(/\n$/, ''), numLines: r.out.split('\n').length - 1 } } });
    process.stdout.write(out + '\n');
    metrics.bytes = Buffer.byteLength(r.out); metrics.orig = Buffer.byteLength(orig); metrics.stdout = Buffer.byteLength(out) + 1;
    return 'grep-compact';
  }
  return 'unmatched';
}

function readStdin() {
  return new Promise((resolve, reject) => {
    const chunks = []; let n = 0;
    process.stdin.on('data', (c) => { n += c.length; if (n > MAX_STDIN) reject(new Error('stdin cap')); else chunks.push(c); });
    process.stdin.on('end', () => resolve(Buffer.concat(chunks).toString('utf8')));
    process.stdin.on('error', reject);
  });
}

// Optional metrics: XERJ_HOOKS_LOG=<file> appends one JSON line per call
// (sid hash, event, tool, mode, outcome, ms, bytes of the model-visible text). No patterns.
function logMetrics(m) {
  const f = process.env.XERJ_HOOKS_LOG;
  if (!f) return;
  try { fs.appendFileSync(f, JSON.stringify(m) + '\n'); } catch { /* fail open */ }
}

async function main() {
  const t0 = process.hrtime.bigint();
  const metrics = { ts: new Date().toISOString(), bytes: 0, stdout: 0 };
  let wd = WATCHDOG_MS;
  try {
    const pre = parseArgs(process.argv.slice(2));
    if (BINARY_MODES.some((m) => pre.modes.has(m))) wd = PREFETCH_WATCHDOG_MS;
    if (pre.modes.has('prefetch') || pre.modes.has('memory')) wd = Math.max(wd, pre.prefetchMs + CATALOG_MS + 1200);
  } catch { /* parse again below */ }
  const watchdog = setTimeout(() => { metrics.outcome = 'watchdog'; logMetrics(metrics); process.exit(0); }, wd);
  try {
    const o = parseArgs(process.argv.slice(2));
    const ev = JSON.parse(await readStdin());
    metrics.outcome = await handle(o, ev, metrics);
  } catch (e) {
    metrics.outcome = 'abstain:' + String((e && e.code) || (e && e.message) || e).slice(0, 40);
  }
  metrics.ms = Number(process.hrtime.bigint() - t0) / 1e6;
  logMetrics(metrics);
  clearTimeout(watchdog);
  process.exitCode = 0;
}

if (require.main === module) main();
module.exports = { memoryDir, memoryNs, captureMemory, parseArgs, coveringPrefix, regexWords, globWords, bashPattern, shellWords, render, locate, toolLine, loopbackUrl,
  rewriteBash, grepArgs, promptQuery, identifiers, splitTop, BINARY_MODES, PREFETCH_BYTES, PREFETCH_MS,
  shellGuard, maskHeredocs, selfMatches, pgrepCalls, loopSpans, bracketPattern, ereToJs, ereTest };
