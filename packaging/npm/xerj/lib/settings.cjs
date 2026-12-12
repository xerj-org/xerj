'use strict';
// Idempotent, non-clobbering edits of a Claude Code settings.json `hooks` block.
// An entry is ours when its command runs `.../xerj-hooks/hook.cjs`; nothing else is touched.

const fs = require('node:fs');
const path = require('node:path');

const MARK = '/xerj-hooks/hook.cjs';
const RUST_HINT = ' init hook --project '; // the `xerj init --hooks` group (search_hints.rs:101)

const owned = (h) => h && typeof h === 'object' && typeof h.command === 'string' && h.command.includes(MARK);

function readSettings(file) {
  let st;
  try { st = fs.lstatSync(file); } catch (e) { if (e.code === 'ENOENT') return { exists: false, raw: null, json: {} }; throw e; }
  if (st.isSymbolicLink() || !st.isFile()) throw new Error(`${file}: refusing a symlink or non-regular file`);
  const raw = fs.readFileSync(file, 'utf8');
  let json;
  try { json = raw.trim() ? JSON.parse(raw) : {}; } catch (e) { throw new Error(`${file}: malformed JSON (${e.message}); not rewriting it`); }
  if (!json || typeof json !== 'object' || Array.isArray(json)) throw new Error(`${file}: top level is not an object`);
  if (json.hooks !== undefined && (typeof json.hooks !== 'object' || Array.isArray(json.hooks) || json.hooks === null)) {
    throw new Error(`${file}: "hooks" is not an object; not rewriting it`);
  }
  for (const [ev, groups] of Object.entries(json.hooks || {})) {
    if (!Array.isArray(groups)) throw new Error(`${file}: hooks.${ev} is not an array; not rewriting it`);
  }
  return { exists: true, raw, json, mode: st.mode & 0o777 };
}

// Remove our hook objects; drop groups and event arrays that become empty because of it.
function stripOwned(json) {
  const out = JSON.parse(JSON.stringify(json));
  if (!out.hooks) return out;
  for (const ev of Object.keys(out.hooks)) {
    const before = out.hooks[ev];
    const after = [];
    for (const g of before) {
      if (!g || typeof g !== 'object' || !Array.isArray(g.hooks)) { after.push(g); continue; }
      const kept = g.hooks.filter((h) => !owned(h));
      if (kept.length === g.hooks.length) after.push(g);
      else if (kept.length) after.push({ ...g, hooks: kept });
    }
    if (after.length) out.hooks[ev] = after; else delete out.hooks[ev];
  }
  if (!Object.keys(out.hooks).length) delete out.hooks;
  return out;
}

function addGroups(json, groups) {
  const out = JSON.parse(JSON.stringify(json));
  out.hooks = out.hooks || {};
  for (const [ev, g] of groups) (out.hooks[ev] = out.hooks[ev] || []).push(g);
  return out;
}

function listOwned(json) {
  const found = [];
  for (const [ev, groups] of Object.entries(json.hooks || {})) {
    for (const g of groups) for (const h of (g && g.hooks) || []) if (owned(h)) found.push({ event: ev, matcher: g.matcher, command: h.command });
  }
  return found;
}

function hasRustHint(json) {
  return Object.values(json.hooks || {}).some((groups) => groups.some((g) => ((g && g.hooks) || [])
    .some((h) => typeof h.command === 'string' && h.command.includes(RUST_HINT))));
}

const serialize = (json) => JSON.stringify(json, null, 2) + '\n';

// Write atomically; back the previous bytes up first. Returns the backup path or null.
function writeSettings(file, prev, json) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  let backup = null;
  if (prev.exists) {
    backup = `${file}.xerj-bak-${new Date().toISOString().replace(/[-:]/g, '').replace(/\..*/, '')}`;
    let n = 1; while (fs.existsSync(backup)) backup = backup.replace(/(\.\d+)?$/, `.${n++}`);
    fs.writeFileSync(backup, prev.raw, { mode: prev.mode || 0o600, flag: 'wx' });
  }
  const tmp = `${file}.xerj-tmp-${process.pid}`;
  fs.writeFileSync(tmp, serialize(json), { mode: prev.mode || 0o644 });
  fs.renameSync(tmp, file);
  return backup;
}

module.exports = { MARK, owned, readSettings, stripOwned, addGroups, listOwned, hasRustHint, serialize, writeSettings };
