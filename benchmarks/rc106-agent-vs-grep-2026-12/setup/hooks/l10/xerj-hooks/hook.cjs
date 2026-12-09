#!/usr/bin/env node
'use strict';
// XERJ agent hooks for Claude Code: one self-contained file, zero dependencies.
//
//   node hook.cjs --mode hint|augment|redirect|prefetch|compact|rewrite|memory[,…] --url http://127.0.0.1:9200
//                 [--prefix P] [--mcp NAME] [--xerj-cmd CMD] [--max-redirects N]
//                 [--cap BYTES] [--k N] [--grep compact|deny|off] [--budget CHARS]
//                 [--prefetch-bytes N] [--prefetch-ms MS] [--memory-dir DIR] [--memory-ns NS]
//
// `prefetch`, `compact` and `rewrite` combine (`--mode prefetch,compact` is
// what `npx xerj hooks install` picks when it finds the xerj binary):
//   * prefetch: UserPromptSubmit runs `xerj prefetch` on the prompt: the MCP
//     xerj_search reply (file-ranked, hybrid on a trained embedder, answer-
//     ready lines for the first files) as a labelled block of at most
//     --prefetch-bytes (6000) bytes; nothing when it takes over --prefetch-ms
//     (3000) ms. In the rc.106 search review, injecting this reply before
//     the first turn cut billed input 19-41% against grep.
//   * compact: PostToolUse Grep: a result over --budget chars is replaced by
//     `xerj rg --keep-top 3` (same matches read from disk, ranked; the first
//     three files keep every matching line) when that is >= 15% smaller.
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
const PREFETCH_BYTES = 6000;       // `xerj prefetch --budget`
const PREFETCH_MS = 3000;          // `xerj prefetch --timeout-ms`
const KEEP_TOP = 3;                // `xerj rg --keep-top`: files that keep every matching line
const MEMORY_DIR = 'notes';        // --memory-dir default, relative to the session folder
const MEMORY_TOOLS = new Set(['Write', 'Edit', 'MultiEdit']);
const MEMORY_MAX_BYTES = 64 * 1024; // a captured file's text is cut here
const STORE_MS = 3000;             // one POST /_memory/{ns}
const NS_RE = /^[a-z0-9][a-z0-9_.-]{0,199}$/;

function parseArgs(argv) {
  const o = { mode: 'hint', url: process.env.XERJ_URL || 'http://127.0.0.1:9200', prefix: null,
    mcp: null, xerjCmd: 'xerj', maxRedirects: 2, cap: 1200, k: 5, grep: 'compact', budget: 1500,
    prefetchBytes: PREFETCH_BYTES, prefetchMs: PREFETCH_MS, memoryDir: MEMORY_DIR, memoryNs: null };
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
  if (o.prefix !== null && !PREFIX_RE.test(o.prefix)) throw new Error('prefix');
  if (o.mcp !== null && !/^[A-Za-z0-9_-]{1,64}$/.test(o.mcp)) throw new Error('mcp');
  if (o.xerjCmd === '-' && !o.mcp && o.mode !== 'augment') throw new Error('hint/redirect must name a tool');
  if (BINARY_MODES.some((m) => o.modes.has(m)) && (o.xerjCmd === '-' || !o.xerjCmd)) throw new Error('prefetch/compact/rewrite/memory need --xerj-cmd');
  if (typeof o.memoryDir !== 'string' || !o.memoryDir || o.memoryDir.includes('\0')) throw new Error('memory-dir');
  if (o.memoryNs !== null && (!NS_RE.test(o.memoryNs) || o.memoryNs.includes('..'))) throw new Error('memory-ns');
  for (const n of ['maxRedirects', 'cap', 'k', 'budget', 'prefetchBytes', 'prefetchMs']) if (!Number.isInteger(o[n]) || o[n] < 0) throw new Error(n);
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

// Rewrite one `&&`/`||`/`;` segment; null when it is not a plain rg/grep.
function rewriteSegment(seg, xerjCmd) {
  const pipes = splitTop(seg, ['||', '|']);
  if (!pipes) return null;
  if (pipes.some((p) => p.sep === '||')) return null;
  const head = pipes[0].text;
  if (!pipes.slice(1).every((p) => HEAD_RE.test(p.text))) return null; // other filters change semantics
  const m = PROG_RE.exec(head);
  if (!m) return null;
  const [, lead, env, prog, rest] = m;
  if (/(^|\s)(--files|--json|--type-list|--pre|-f|--file|--null-data|-z|-U|--multiline|-P|--pcre2|-r\S*\s*--replace|--passthru)(\s|=|$)/.test(rest)) return null;
  const sub = prog === 'rg' ? 'rg' : 'grep';
  const extra = prog === 'egrep' ? ' -E' : prog === 'fgrep' ? ' -F' : '';
  const out = `${lead}${env}${sq(xerjCmd)} ${sub}${extra}${rest}`;
  return [out, ...pipes.slice(1).map((p) => p.text)].join('|');
}

function rewriteBash(cmd, xerjCmd) {
  if (typeof cmd !== 'string' || !cmd.trim() || cmd.length > 4096) return null;
  if (/[`\n]|\$\(|<<|<\(|>\(/.test(cmd)) return null;
  if (cmd.includes(xerjCmd + ' rg') || cmd.includes(xerjCmd + ' grep')) return null;
  const segs = splitTop(cmd, ['&&', ';']);
  if (!segs) return null;
  let changed = 0;
  const out = segs.map(({ text, sep }) => {
    const r = rewriteSegment(text, xerjCmd);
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
  let p = prompt;
  // A benchmark-style prompt is rules + "QUESTION: ..."; a normal prompt is the question itself.
  const m = /(?:^|\n)\s*(?:QUESTION|TASK|Question|Task)\s*:\s*([\s\S]+)$/.exec(p);
  if (m) p = m[1];
  return p.replace(/\s+/g, ' ').trim().slice(0, 1200);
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

// `xerj prefetch` prints the MCP xerj_search reply as one labelled block (or
// nothing), already inside --budget bytes and --timeout-ms: one ranking,
// shared with `xerj search` and the MCP tool (xerj-mcp search_cli.rs).
async function prefetchBlock(o, cov, cwd, prompt) {
  const q = promptQuery(prompt);
  if (q.split(/\s+/).filter((w) => w.length > 2).length < 2 && !identifiers(q).length) return null;
  const args = ['prefetch', '--prefix', cov.prefix, '--url', o.url, '--budget', String(o.prefetchBytes),
    '--timeout-ms', String(o.prefetchMs), '--', q];
  const r = await runXerj(o, args, cwd, o.prefetchMs + 700);
  if (r.code !== 0) return null;
  const text = r.out.trim();
  if (!text || Buffer.byteLength(text) > o.prefetchBytes) return null;
  return text;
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
  if (typeof prompt !== 'string') return null;
  const dir = memoryDir(o, cwd);
  if (!fs.existsSync(dir)) return null; // nothing was ever captured from here
  const q = prompt.replace(/\s+/g, ' ').trim().slice(0, 1200);
  if (q.split(' ').filter((w) => w.length > 2).length < 2) return null;
  const args = ['prefetch', '--memory', memoryNs(o, dir), '--url', o.url, '--budget', String(o.prefetchBytes),
    '--timeout-ms', String(o.prefetchMs), '--', q];
  const r = await runXerj(o, args, cwd, o.prefetchMs + 700);
  if (r.code !== 0) return null;
  const text = r.out.trim();
  if (!text || Buffer.byteLength(text) > o.prefetchBytes) return null;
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
    // Both blocks start at once; each fails open on its own.
    const search = o.modes.has('prefetch')
      ? catalog(base, cwd, o.prefix).then((cov) => (cov ? prefetchBlock(o, cov, cwd, ev.prompt) : null)).catch(() => null)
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
    const next = rewriteBash(input.command, o.xerjCmd);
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
    if (Buffer.byteLength(orig) <= o.budget) return 'small-enough';
    const cov = await catalog(base, cwd, o.prefix);
    if (!cov) return 'not-indexed';
    // --keep-top: the first files keep every matching line (only their
    // context and later files are trimmed), so the line that answers is not
    // hidden behind "+N more" in a long Markdown file.
    const r = await runXerj(o, ['rg', '--budget', String(o.budget), '--keep-top', String(KEEP_TOP), ...args], cwd);
    // Replace only for a real saving (>= 15%): a near-equal swap just reorders.
    if (r.code !== 0 || !r.out.trim() || Buffer.byteLength(r.out) > 0.85 * Buffer.byteLength(orig)) return 'not-smaller';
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
    if (pre.modes.has('prefetch')) wd = Math.max(wd, pre.prefetchMs + CATALOG_MS + 1200);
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
  rewriteBash, grepArgs, promptQuery, identifiers, splitTop, BINARY_MODES, PREFETCH_BYTES, PREFETCH_MS };
