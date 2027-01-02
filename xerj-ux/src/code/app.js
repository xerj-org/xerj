// ============================================================
// XERJ Console — the code view
//
// What the console opens on when the engine holds indexed code: the source as
// a graph (map.js), a ranked list beside it, and for each function its callers,
// its calls with the dangerous ones first, and its code.
//
// boot.js starts it instead of app.js, so it owns the whole page. Everything
// it shows comes from `/_xerj-console/api/v1/code/*`
// (xerj-console-api/src/code.rs) with the console session.
//
// Routes: #/code/<index>                       the map
//         #/code/<index>/fn/<name>/<path>/<line>
//         #/code/<index>/file/<path>
//         #/code/<index>/dir/<name>
//
// Text from the index is inserted as text nodes, never parsed as HTML.
// ============================================================

import { SourceMap } from './map.js';
import { stashNext } from '../data/next-route.js';

const API = '/_xerj-console/api/v1';
const $ = (s) => document.querySelector(s);
const root = document.documentElement;
const enc = encodeURIComponent;
const nf = (n) => Number(n).toLocaleString('en-US');
const plain = (s) => (s || '').replaceAll('-', ' ').replaceAll('_', ' ');
const plural = (n, one, many = one + 's') => `${nf(n)} ${n === 1 ? one : many}`;
const base = (p) => p.slice(p.lastIndexOf('/') + 1);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const phone = () => innerWidth <= 960;

/** An element. Strings among `kids` become text nodes. */
function el(tag, props = {}, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (k === 'class') e.className = v;
    else if (k.startsWith('on')) e[k] = v;
    else if (k.startsWith('aria-')) e.setAttribute(k, String(v));
    else if (v === true) e.setAttribute(k, '');
    else if (v != null && v !== false) e.setAttribute(k, v);
  }
  e.append(...kids.flat().filter((x) => x != null && x !== false));
  return e;
}
const button = (props, ...kids) => el('button', { type: 'button', ...props }, ...kids);
/** Long names break after an underscore. */
const soft = (s) => s.split(/(?<=_)(?=[^_])/).flatMap((p, i) => (i ? [el('wbr'), p] : [p]));

let sources = [];
let source = null; // { index, title, security }
let g = null; // the map payload
let map = null;
let cur = null; // { fn } | { file } | { dir }
let view = 'map';
let ticket = 0; // the newest navigation wins
const lens = { kind: '', cls: '', callee: '', dir: '' };

const at = (...parts) => `#/code/${enc(source.index)}${parts.map((p) => '/' + enc(p)).join('')}`;
const fnHash = (name, path = '', line = 0) => at('fn', name, path, line);
const fileHash = (p) => at('file', p);
const dirHash = (d) => at('dir', d);
const go = (h) => { if (location.hash === h) route(); else location.hash = h; };
const pathOf = (file) => g.files[file][1];

/* ---------- data ---------- */

async function call(path, init = {}) {
  const r = await fetch(API + path, { credentials: 'same-origin', ...init, headers: { accept: 'application/json', ...init.headers } });
  if (r.status === 401) {
    stashNext(window.sessionStorage, location.hash);
    location.href = '/_xerj-console/login';
    return new Promise(() => {}); // the page is leaving
  }
  if (!r.ok) throw new Error('HTTP ' + r.status);
  return r.json();
}

/** One code-view read. A large index is still being read on first use: wait
 *  for it and report progress. */
async function code(what, params = {}, onRead) {
  const url = `/code/${enc(source.index)}/${what}?${new URLSearchParams(params)}`;
  for (;;) {
    const { data } = await call(url);
    if (data.ready !== false) return data;
    onRead?.(data.read);
    await sleep(400);
  }
}

/* ---------- the list ---------- */

const LENS = {
  past: { tab: 'Past bugs', pick: 'Bug class', why: () => ['Functions that look like code a security advisory had to fix. Similar code, ', el('strong', {}, 'not a confirmed bug'), '.'] },
  dangerous: { tab: 'Dangerous', pick: 'Kind', why: () => [g.classes.find((c) => c.id === lens.cls)?.why || 'Calls that do harm when an argument is wrong. A mark means check it, not that it is a bug.'] },
  called: { tab: 'Most called', why: () => ['The functions the most code leans on. Matched by name, so names with several definitions are left out.'] },
  long: { tab: 'Longest', why: () => ['The longest functions, by lines.'] },
};

function lensesHere() {
  return Object.keys(LENS).filter((k) => (k === 'past' ? g.past > 0 : k === 'dangerous' ? g.risky > 0 : true));
}

const PAGE = 60;
let listTicket = 0;
const pastClasses = new Map();

const query = (from, size) => ({ lens: lens.kind, class: lens.cls, callee: lens.callee, dir: lens.dir, from, size });

function note([, n, detail]) {
  if (lens.kind === 'past') return `like ${detail[2]}, ${detail[0]}, ${plain(detail[1])}`;
  if (lens.kind === 'dangerous') return `${plural(n, 'call')}: ${detail.join(', ')}`;
  return lens.kind === 'called' ? `called by ${plural(n, 'function')}` : plural(n, 'line');
}

function listRow(row) {
  const [file, , name, line] = row[0];
  const missing = lens.kind === 'past' ? row[2][3] : [];
  return button({ class: 'row', 'data-at': `${file}:${line}`, onclick: () => { go(fnHash(name, pathOf(file), line)); if (phone()) setDock('stage'); } },
    el('b', {}, soft(name)), el('span', {}, `${pathOf(file)}:${line}`), el('span', {}, note(row)),
    missing.length > 0 && el('span', {}, `the fix added ${missing.slice(0, 3).join(', ')}; not called here`));
}

async function setLens(kind, cls = '', callee = '') {
  Object.assign(lens, { kind, cls, callee });
  for (const b of document.querySelectorAll('[data-lens]')) { b.setAttribute('aria-selected', b.dataset.lens === kind); b.tabIndex = b.dataset.lens === kind ? 0 : -1; }
  await loadList();
}

function options() {
  const all = lens.kind === 'dangerous'
    ? g.classes.filter((c) => c.calls).sort((a, b) => b.calls - a.calls).map((c) => [c.id, c.calls])
    : [...pastClasses].sort((a, b) => b[1] - a[1]);
  const total = lens.kind === 'dangerous' ? all.reduce((a, c) => a + c[1], 0) : g.past;
  $('#pick').hidden = !LENS[lens.kind].pick;
  $('#pick-l').textContent = LENS[lens.kind].pick || '';
  $('#cls').replaceChildren(...[['', total, 'All'], ...all].map(([id, n, label]) => el('option', { value: id }, `${label || plain(id)}, ${nf(n)}`)));
  $('#cls').value = lens.cls;
}

async function loadList(from = 0) {
  const t = from ? listTicket : ++listTicket;
  const box = $('#list');
  if (!from) {
    options();
    $('#why').replaceChildren(...LENS[lens.kind].why());
    $('#scope').hidden = !lens.dir && !lens.callee;
    $('#scope').replaceChildren(`Only ${[lens.callee && `calls to ${lens.callee}`, lens.dir && `in ${lens.dir}`].filter(Boolean).join(' ')}. `,
      button({ onclick: () => { lens.dir = lens.callee = ''; loadList(); } }, 'Show all'));
    box.replaceChildren(el('p', { class: 'none' }, 'Loading'));
    legend();
  }
  try {
    const r = await code('list', query(from, from ? PAGE : 400));
    if (t !== listTicket) return;
    let rows = r.rows;
    if (!from) {
      if (lens.kind === 'past' && !lens.cls && !lens.dir) { pastClasses.clear(); for (const x of rows) pastClasses.set(x[2][1], (pastClasses.get(x[2][1]) || 0) + 1); options(); }
      // The map marks what the lens ranks; plain dangerous calls tint files instead.
      const marks = lens.kind === 'dangerous' && !lens.callee ? [] : rows.map((x) => ({ file: x[0][0], k: x[0][1], name: x[0][2], line: x[0][3], note: note(x) }));
      map.setLens(lens, marks);
      box.replaceChildren(); box.scrollTop = 0; rows = rows.slice(0, PAGE);
      if (!r.total) return void box.append(el('p', { class: 'none' }, `Nothing ${lens.dir ? `in ${lens.dir}` : 'here'}. Pick another kind, or show all.`));
    }
    box.querySelector('.more')?.remove();
    box.append(...rows.map(listRow));
    const seen = from + rows.length;
    if (seen < r.total) box.append(button({ class: 'more', onclick: () => loadList(seen) }, `Show more (${nf(seen)} of ${nf(r.total)})`));
    markRow();
  } catch {
    if (t === listTicket) box.replaceChildren(el('p', { class: 'none' }, 'The list could not be loaded.'), button({ class: 'more', onclick: () => loadList() }, 'Try again'));
  }
}

const markRow = () => { for (const r of document.querySelectorAll('#list .row')) r.classList.toggle('on', !!cur?.fn && r.dataset.at === `${cur.fn.file}:${cur.fn.line}`); };

function legend() {
  const l = $('#legend');
  l.hidden = !!cur?.fn && view === 'calls';
  const what = lens.callee ? `calls ${lens.callee}` : { past: 'resembles a past bug', dangerous: "share of a file's functions with such a call", called: 'called by the most functions', long: 'among the longest' }[lens.kind];
  l.replaceChildren(el('i'), `${what}. Each circle is a file, sized by its functions. Zoom in for functions.`);
}

/* ---------- call graph of one function ---------- */

function graph(d) {
  const shut = (nodes, cap = 22) => (nodes.length > cap + 1
    ? [...nodes.slice(0, cap), button({ class: 'n', onclick: (e) => { e.currentTarget.replaceWith(...nodes.slice(cap)); drawWires(); } }, `${nodes.length - cap} more`)]
    : nodes);
  const callers = d.callers.map(([file, , name, line]) => button({ class: 'n in', title: `${pathOf(file)}:${line}`, onclick: () => go(fnHash(name, pathOf(file), line)) }, soft(name)));
  const byClass = new Map();
  for (const s of d.sinks) { const c = byClass.get(s[2]) || new Map(); byClass.set(s[2], c); c.set(s[1], [...(c.get(s[1]) || []), s]); }
  const danger = [...byClass].flatMap(([c, calls]) => [el('h2', {}, plain(c)), ...[...calls].map(([name, ss]) => button({ class: 'n out d', title: `line ${ss.map((s) => s[0]).join(', ')}`, onclick: (e) => { hot(e.currentTarget); showCall(name, ss); } }, soft(name), ss.length > 1 && el('small', {}, ` ${ss.length} times`)))]);
  const node = ([name, lines]) => button({ class: 'n out', title: lines[0] ? `line ${lines.join(', ')}` : name, onclick: () => go(fnHash(name)) }, soft(name));
  const mine = d.calls.filter((c) => c[2] > 0).map(node), other = d.calls.filter((c) => !c[2]).map(node);
  const about = [d.entry?.length && `entry point: ${d.entry.map(plain).join(', ')}`, ...(d.features || []).map(plain)].filter(Boolean).join('; ');
  const eg = el('div', { class: 'eg' }, document.createElementNS('http://www.w3.org/2000/svg', 'svg'),
    el('div', { class: 'l' }, el('h2', {}, d.n_callers ? `Called by ${plural(d.n_callers, 'function')}` : 'No caller found by name'), shut(callers), d.n_callers > callers.length && el('h2', {}, `${nf(d.n_callers - callers.length)} not listed`)),
    el('div', { class: 'me' }, el('strong', { class: d.past.length ? 'like' : '' }, soft(d.name)), about && el('p', {}, about),
      d.past.length > 0 && el('div', { class: 'past' }, el('p', {}, 'Resembles the code before'), d.past.slice(0, 3).map((p) => button({ onclick: () => tab('past') }, el('b', {}, p.advisory), soft(p.like), `, ${plain(p.class)}`)))),
    el('div', { class: 'r' }, danger, mine.length > 0 && el('h2', {}, 'Calls in this source'), shut(mine), other.length > 0 && el('h2', {}, 'Calls outside it'), shut(other, 12), !danger.length && !mine.length && !other.length && el('h2', {}, 'Calls nothing')));
  $('#ego').replaceChildren(eg); $('#ego').scrollTop = 0; requestAnimationFrame(drawWires);
}
const hot = (n) => { for (const x of document.querySelectorAll('#ego .hot')) x.classList.remove('hot'); n?.classList.add('hot'); drawWires(); };

function drawWires() {
  const eg = $('#ego .eg');
  if (!eg || $('#ego').hidden) return;
  const svg = eg.querySelector('svg'), o = eg.getBoundingClientRect(), me = eg.querySelector('.me strong').getBoundingClientRect(), y0 = me.top + me.height / 2 - o.top;
  svg.setAttribute('width', o.width); svg.setAttribute('height', o.height);
  svg.replaceChildren(...[...eg.querySelectorAll('.n.in,.n.out')].map((n) => {
    const b = n.getBoundingClientRect(), into = n.classList.contains('in'), y = b.top + b.height / 2 - o.top;
    const x1 = into ? b.right - o.left + 4 : me.right - o.left + 4, x2 = into ? me.left - o.left - 4 : b.left - o.left - 4, m = (x1 + x2) / 2, [a, z] = into ? [y, y0] : [y0, y];
    const p = document.createElementNS('http://www.w3.org/2000/svg', 'path');
    p.setAttribute('d', `M${x1} ${a}C${m} ${a} ${m} ${z} ${x2} ${z}`);
    p.setAttribute('class', n.classList.contains('hot') ? 'hot' : n.classList.contains('d') ? 'd' : '');
    return p;
  }));
}

/* ---------- details ---------- */

function openPanel(...kids) {
  const p = $('#panel');
  p.hidden = false; $('main').classList.add('open');
  p.replaceChildren(button({ class: 'x', 'aria-label': 'Close details', onclick: () => go(at()) }, '×'), ...kids);
  p.scrollTop = 0; setDock(document.body.dataset.view); map.resize(); drawWires();
}
const head = (title, ...rest) => el('div', { class: 'ph' }, el('h2', { class: 'id' }, title), ...rest);
const row = (title, note, act) => button({ class: 'row', onclick: act }, el('b', {}, title), el('span', {}, note));

function codeView(d) {
  if (!d.code) return el('p', {}, 'The index holds no code for this function.');
  const by = new Map();
  for (const s of d.sinks) by.set(s[0], [...(by.get(s[0]) || []), plain(s[2])]);
  const lines = d.code.replace(/\n$/, '').split('\n').map((t, i) => {
    const n = d.code_line + i, s = by.get(n);
    return el('div', { class: s ? 's' : '', id: 'L' + n }, el('i', {}, String(n)), el('span', {}, t || ' '), s && el('em', {}, [...new Set(s)].join(', ')));
  });
  const cut = d.code_line + lines.length - 1 < d.end;
  return [el('div', { class: 'code' }, lines), cut && el('p', {}, `The index keeps the first ${nf(lines.length)} lines of this function. It ends at line ${nf(d.end)}.`)].filter(Boolean);
}
const diffView = (t) => el('div', { class: 'code' }, t.replace(/^--- .*\n\+\+\+ .*\n/, '').trimEnd().split('\n').map((l) => el('div', { class: /^\+(?!\+\+)/.test(l) ? 'add' : /^-(?!--)/.test(l) ? 'del' : l.startsWith('@@') ? 'hunk' : '' }, el('i'), el('span', {}, l || ' '))));
const pastView = (d) => d.past.flatMap((p) => [el('h3', {}, p.advisory, ' ', p.title || ''),
  el('p', {}, `${Math.round(p.score * 100)}% similar to ${p.like} before it was fixed. `, p.missing.length ? `The fix added ${p.missing.slice(0, 6).join(', ')}, which this function does not call. Check whether it needs to.` : 'The fix added no new call, so compare the change itself.'),
  p.diff ? diffView(p.diff) : '']);

let tabs = {};
function tab(id, showPanel = true) {
  for (const b of document.querySelectorAll('#panel [data-tab]')) b.setAttribute('aria-selected', b.dataset.tab === id);
  if (phone() && showPanel) setDock('panel');
  $('#panel .pb').replaceChildren(...[tabs[id]()].flat());
}
function showCall(name, ss) {
  tab('code');
  const c = g.classes.find((x) => x.id === ss[0][2]);
  $('#panel .pb').prepend(el('p', {}, el('strong', {}, name), `, line ${ss.map((s) => s[0]).join(', ')}. ${c?.why || ''} `,
    button({ class: 'lnk', onclick: () => { lens.dir = ''; setLens('dangerous', '', name); if (phone()) setDock('rail'); } }, `See every ${name} call`)));
  if (!document.getElementById('L' + ss[0][0])) $('#panel .pb').children[0].after(el('p', {}, `Line ${ss[0][0]} is past the part of this function the index keeps. Open the file to read it.`));
  for (const s of ss) document.getElementById('L' + s[0])?.classList.add('at');
  document.getElementById('L' + ss[0][0])?.scrollIntoView({ block: 'center' });
}

async function openFn(name, path, line) {
  const t = ++ticket, d = await code('function', { name, path: path || '', line: line || 0, near: path ? '' : cur?.fn?.path || '' });
  if (t !== ticket) return;
  if (!d.defined) {
    cur = { gone: name }; view = 'map'; map.select(null); stage(); crumbs([name]);
    openPanel(head(name, el('p', {}, `No definition in this index. It comes from a library, a macro, or a file that was not indexed. ${d.n_callers ? `Called by ${plural(d.n_callers, 'function')}:` : ''}`)),
      el('div', { class: 'pb' }, d.callers.map(([f, , n, l]) => row(n, `${pathOf(f)}:${l}`, () => go(fnHash(n, pathOf(f), l))))));
    return;
  }
  cur = { fn: d }; view = 'calls';
  tabs = { code: () => codeView(d), past: () => pastView(d) };
  const where = `${d.path}:${d.line}`, others = d.n_definitions - 1;
  openPanel(head(d.name, el('p', {}, el('a', { href: fileHash(d.path) }, d.path), `, lines ${d.line} to ${d.end}. `, button({ class: 'lnk', onclick: async (e) => { const b = e.currentTarget; try { await navigator.clipboard.writeText(where); b.textContent = 'Copied'; } catch { b.textContent = where; } } }, 'Copy location')),
    el('ul', { class: 'facts' },
      d.past.length > 0 && el('li', {}, el('b', {}, `Resembles ${d.past[0].advisory}`), `, ${plain(d.past[0].class)}. `, d.past.some((p) => p.missing.length) ? 'It lacks a call that the fix added.' : 'Compare it with the fix.'),
      d.entry?.length > 0 && el('li', {}, el('b', {}, 'Entry point: '), d.entry.map(plain).join(', '), '. Outside input can arrive here.'),
      others > 0 && el('li', {}, `${plural(others, 'other function')} ${others === 1 ? 'has' : 'have'} this name, so some callers may mean another one: `,
        d.definitions.slice(0, 4).flatMap(([f, , n, l], i) => [i ? ', ' : '', el('a', { href: fnHash(n, pathOf(f), l) }, `${pathOf(f)}:${l}`)]), others > 4 && ` and ${nf(others - 4)} more`))),
  el('div', { class: 'tabs', role: 'tablist' }, [['code', d.sinks.length ? `Code, ${plural(d.sinks.length, 'dangerous call')}` : 'Code'], ...(d.past.length ? [['past', 'Past fix']] : [])].map(([id, label]) => button({ role: 'tab', 'data-tab': id, onclick: () => tab(id) }, label))),
  el('div', { class: 'pb' }));
  tab(d.past.length ? 'past' : 'code', false); graph(d); stage(); map.select(d); markRow();
  crumbs([g.dirs[g.files[d.file][0]][0], d.path, d.name]);
  const hit = line && line !== d.line ? d.sinks.filter((s) => s[0] === line) : [];
  if (hit.length) showCall(hit[0][1], hit);
}

async function openFile(path) {
  const t = ++ticket, f = g.files.find((x) => x[1] === path);
  if (!f) return go(at());
  cur = { file: path }; view = 'map'; map.select(null); stage(); map.fly({ file: path }); crumbs([g.dirs[f[0]][0], path]);
  const { functions } = await code('file', { path });
  if (t !== ticket) return;
  const danger = functions.reduce((a, r) => a + r[2].length, 0);
  openPanel(head(base(path), el('p', {}, `${path}. ${plural(functions.length, 'function')}, ${plural(danger, 'dangerous call')}.`)),
    el('div', { class: 'pb' }, functions.map((r) => row(r[0], [r[4] && 'resembles a past bug', r[2].length && plural(r[2].length, 'dangerous call'), r[3] && `called by ${nf(r[3])}`, `line ${r[1]}`].filter(Boolean).join(', '), () => go(fnHash(r[0], path, r[1]))))));
}

function openDir(name) {
  const i = g.dirs.findIndex((d) => d[0] === name);
  if (i < 0) return go(at());
  ticket++; cur = { dir: name }; view = 'map'; map.select(null); stage(); map.fly({ dir: name }); crumbs([name]);
  const files = g.files.filter((f) => f[0] === i).sort((a, b) => b[4] - a[4]);
  const link = (side) => g.edges.filter((e) => e[side] === i).slice(0, 6).flatMap((e, j) => { const d = g.dirs[e[1 - side]][0]; return [j ? ', ' : '', el('a', { href: dirHash(d) }, d), ` ${nf(e[2])}`]; });
  const out = link(0), into = link(1);
  openPanel(head(name, el('p', {}, `${plural(g.dirs[i][4], 'function')} in ${plural(files.length, 'file')}.`),
    el('ul', { class: 'facts' }, out.length > 0 && el('li', {}, el('b', {}, 'Calls into '), out), into.length > 0 && el('li', {}, el('b', {}, 'Called from '), into))),
  el('div', { class: 'pb' }, files.slice(0, 150).map((f) => row(base(f[1]), plural(f[4], 'function'), () => go(fileHash(f[1])))), files.length > 150 && el('p', {}, `The 150 largest of ${nf(files.length)} files.`)));
  if (lens.dir !== name) { lens.dir = name; loadList(); }
}

function home() {
  ticket++; cur = null; view = 'map';
  $('#panel').hidden = true; $('main').classList.remove('open');
  map.select(null); stage(); crumbs([]); markRow();
  if (document.body.dataset.view === 'panel') setDock('stage');
  if (lens.dir) { lens.dir = ''; loadList(); }
}

/* ---------- stage and routes ---------- */

const setDock = (v) => {
  document.body.dataset.view = v;
  for (const b of document.querySelectorAll('#dock button')) { b.setAttribute('aria-pressed', b.dataset.dock === v); if (b.dataset.dock === 'panel') b.disabled = $('#panel').hidden; }
  if (v === 'stage') requestAnimationFrame(() => { map?.resize(); drawWires(); });
};
function stage() {
  const calls = view === 'calls' && !!cur?.fn;
  $('#ego').hidden = !calls; $('#map').style.visibility = calls ? 'hidden' : ''; $('#zoom').hidden = calls; $('#tip').hidden = true;
  if (calls) requestAnimationFrame(drawWires); else map.resize();
  legend();
}
function crumbs(parts) {
  const c = $('#crumbs');
  c.hidden = !parts.length;
  if (!parts.length) return;
  const links = [dirHash(parts[0]), parts[1] && fileHash(parts[1])];
  c.replaceChildren(button({ onclick: () => { go(at()); map.fit(); } }, source.title), ...parts.flatMap((p, i) => ['/', i < parts.length - 1 ? button({ onclick: () => go(links[i]) }, i === 1 ? base(p) : p) : el('b', {}, i === 1 ? base(p) : p)]));
  if (cur?.fn) c.append(el('span', { class: 'mode' }, [['calls', 'Call graph'], ['map', 'On the map']].map(([v, label]) => button({ 'aria-pressed': view === v, onclick: () => { view = v; stage(); if (v === 'map') map.fly({ file: cur.fn.path }); crumbs(parts); } }, label))));
}
async function route() {
  const [, , index, kind, a, b, c] = location.hash.split('/').map((x) => { try { return decodeURIComponent(x); } catch { return ''; } });
  if (index && index !== source.index && sources.some((s) => s.index === index)) return start(index);
  try {
    if (kind === 'fn' && a) await openFn(a, b, +c || 0);
    else if (kind === 'file' && a) await openFile(a);
    else if (kind === 'dir' && a) openDir(a);
    else home();
  } catch (e) {
    console.error(e);
    openPanel(el('div', { class: 'ph' }, el('h2', {}, 'Could not load this'), el('p', {}, 'Check that the XERJ node is running, then try again.'), button({ class: 'go', onclick: route }, 'Try again')));
  }
}
function showTip(t, x, y) {
  const b = $('#tip');
  if (!t) return void (b.hidden = true);
  b.replaceChildren(el('b', {}, t.title), t.note); b.hidden = false;
  b.style.left = Math.max(4, Math.min(x + 14, $('#stage').clientWidth - b.offsetWidth - 8)) + 'px';
  b.style.top = Math.max(4, Math.min(y + 14, $('#stage').clientHeight - b.offsetHeight - 8)) + 'px';
}

/* ---------- search ---------- */

let searchTicket = 0, active = -1, timer;
const showHits = (on) => { $('#hits').hidden = !on; $('#q').setAttribute('aria-expanded', on); if (!on) { $('#q').removeAttribute('aria-activedescendant'); active = -1; } };
function setActive(i) {
  const o = $('#hits').querySelectorAll('[role=option]');
  if (!o.length) return;
  active = (i + o.length) % o.length;
  o.forEach((x, j) => x.setAttribute('aria-selected', j === active));
  $('#q').setAttribute('aria-activedescendant', o[active].id); o[active].scrollIntoView({ block: 'nearest' });
}

/** Functions whose code mentions the words, by the engine's own ranking. */
async function inCode(q) {
  const body = { size: 8, _source: ['name', 'path', 'ax_path', 'line'], query: { bool: { must: [{ match: { [source.security ? 'code' : 'impl']: { query: q, operator: 'and' } } }], filter: source.security ? [] : [{ terms: { kind: ['function', 'method'] } }] } } };
  const r = await call(`/data-sources/connections/built-in/indices/${enc(source.index)}/search`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) });
  return r.hits.hits.map((h) => h._source).map((s) => [s.name, s.ax_path || s.path, s.line]);
}

async function suggest() {
  const t = ++searchTicket, raw = $('#q').value.trim(), seen = new Set(), groups = [[], [], [], []];
  if (raw.length < 2) return showHits(false);
  const fn = (name, path, line, n) => { seen.add(`${name}@${path}:${line}`); return [name, n > 1 ? `${nf(n)} definitions` : `${path}:${line}`, () => go(fnHash(name, path, line))]; };
  const paint = (done) => {
    if (t !== searchTicket) return;
    let n = 0; const keep = active;
    $('#hits').replaceChildren(...groups.flatMap((list, i) => (list.length ? [el('h2', {}, ['Functions', 'Dangerous calls', 'Folders and files', 'In the code'][i]), ...list.map(([name, sub, act]) => el('div', { role: 'option', id: 'o' + n++, 'aria-selected': false, onmousedown: (e) => e.preventDefault(), onclick: () => { showHits(false); $('#q').blur(); act(); if (phone() && i !== 1) setDock('stage'); } }, el('b', {}, name), el('span', {}, sub)))] : [])));
    if (!n) $('#hits').append(el('p', {}, done ? `Nothing matches “${raw}”. Try the start of a name, or a word from the code.` : 'Searching'));
    showHits(true); if (n) setActive(Math.max(0, Math.min(keep, n - 1)));
  };
  paint(false);
  const names = code('find', { q: raw }).then((r) => {
    groups[0] = r.functions.map(([[f, , name, line], n]) => fn(name, pathOf(f), line, n));
    groups[1] = r.calls.map(([name, n]) => [name, plural(n, 'call'), () => { lens.dir = ''; go(at()); setLens('dangerous', '', name); setDock('rail'); }]);
    groups[2] = [...r.dirs.map(([d, n]) => [d, plural(n, 'function'), () => go(dirHash(d))]), ...r.files.map(([f]) => [base(pathOf(f)), pathOf(f), () => go(fileHash(pathOf(f)))])];
    paint(false);
  });
  const words = raw.length < 3 ? null : inCode(raw).then((r) => { groups[3] = r.filter(([n, p, l]) => !seen.has(`${n}@${p}:${l}`)).map((x) => fn(...x, 1)); });
  const failed = (await Promise.allSettled([names, words])).every((r) => r.status === 'rejected');
  if (failed && t === searchTicket) return $('#hits').replaceChildren(el('p', {}, 'Search is not answering. Check that the XERJ node is running.'));
  paint(true);
}

/* ---------- page ---------- */

const AGENT = () => `claude mcp add xerj -e XERJ_URL=${location.origin} -- xerj mcp`;

function page() {
  const night = () => root.dataset.theme === 'night';
  const theme = button({ class: 'nav', onclick: () => { root.dataset.theme = night() ? 'day' : 'night'; try { localStorage.setItem('xerj.theme', root.dataset.theme); } catch { /* not remembered */ } theme.textContent = night() ? 'Day' : 'Night'; map?.recolor(); } }, night() ? 'Day' : 'Night');
  const q = el('input', { id: 'q', type: 'text', role: 'combobox', 'aria-expanded': false, 'aria-controls': 'hits', 'aria-autocomplete': 'list', 'aria-label': 'Search functions, files, dangerous calls and code', placeholder: 'Search a function, file, dangerous call or code', autocomplete: 'off', autocapitalize: 'off', spellcheck: 'false' });
  q.oninput = () => { clearTimeout(timer); active = -1; timer = setTimeout(suggest, 120); };
  q.onfocus = () => { q.select(); if (q.value) suggest(); };
  q.onblur = () => showHits(false);
  q.onkeydown = (e) => {
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') { e.preventDefault(); if ($('#hits').hidden) suggest(); else setActive(active + (e.key === 'ArrowDown' ? 1 : -1)); }
    else if (e.key === 'Escape') { showHits(false); q.blur(); }
  };
  const submit = async (e) => { e.preventDefault(); clearTimeout(timer); if ($('#hits').hidden || active < 0) await suggest(); $(`#hits #o${Math.max(active, 0)}`)?.click(); };
  const pick = sources.length > 1
    ? el('select', { id: 'source', 'aria-label': 'Indexed source', onchange: (e) => { location.hash = `#/code/${enc(e.target.value)}`; } }, sources.map((s) => el('option', { value: s.index }, s.security ? `${s.title}, security` : s.title)))
    : el('a', { class: 'here', href: at() }, source.title);
  const agents = el('dialog', { id: 'agents', 'aria-labelledby': 'ag-h', onclick: (e) => { if (e.target === agents) agents.close(); } },
    el('h2', { id: 'ag-h' }, 'Give it to your AI agent'), el('p', {}, 'The agent reads the same index as this page.'),
    el('h3', {}, 'Claude Code'), el('pre', {}, AGENT()),
    el('h3', {}, 'Shell'), el('pre', {}, 'xerj def "<function>"\nxerj search "<what you need>"'),
    el('p', {}, 'If the node needs a key, set XERJ_AUTH to "ApiKey <key>". The key is in admin.key in the data directory.'),
    button({ class: 'go', onclick: () => agents.close() }, 'Close'));
  const zoom = (k, label, text) => button({ 'aria-label': label, onclick: () => (k ? map.zoom(k) : map.fit()) }, text);
  $('#app').replaceChildren(
    el('header', {}, el('a', { class: 'brand', href: at() }, 'XERJ'), pick,
      el('form', { id: 'search', role: 'search', onsubmit: submit }, q, el('kbd', { 'aria-hidden': true }, '/'), el('div', { id: 'hits', role: 'listbox', 'aria-label': 'Results', hidden: true })),
      button({ class: 'nav opt', onclick: () => agents.showModal() }, 'For AI agents'), el('a', { class: 'nav', href: '#/corpus' }, 'Console'), theme),
    el('main', {},
      el('section', { id: 'rail', 'aria-label': 'What to look at' }, el('h1', { id: 'title' }), el('div', { class: 'tabs', role: 'tablist', 'aria-label': 'Show', id: 'lenses' }),
        el('label', { class: 'pick', id: 'pick' }, el('span', { id: 'pick-l' }), el('select', { id: 'cls', onchange: (e) => setLens(lens.kind, e.target.value) })), el('p', { id: 'why' }), el('p', { id: 'scope', hidden: true }), el('div', { id: 'list' })),
      el('section', { id: 'stage', 'aria-label': 'Source graph' }, el('nav', { id: 'crumbs', 'aria-label': 'Location', hidden: true }),
        el('canvas', { id: 'map', tabindex: 0, 'aria-label': 'Map of the source. Arrow keys pan, plus and minus zoom. The list beside it holds the same functions.' }),
        el('div', { id: 'ego', hidden: true, onscroll: drawWires }), el('p', { id: 'legend' }), el('div', { id: 'zoom' }, zoom(1.6, 'Zoom in', '+'), zoom(0.625, 'Zoom out', '−'), zoom(0, 'Fit the whole map', 'Fit')), el('div', { id: 'tip', hidden: true })),
      el('section', { id: 'panel', 'aria-label': 'Details', hidden: true })),
    el('nav', { id: 'dock', 'aria-label': 'Views' }, [['rail', 'List'], ['stage', 'Graph'], ['panel', 'Details']].map(([id, label]) => button({ 'data-dock': id, onclick: () => setDock(id) }, label))),
    agents);
  if (sources.length > 1) $('#source').value = source.index;
}

function waiting(title, text, retry) {
  $('#app').replaceChildren(el('div', { class: 'wait', role: 'status' }, el('h1', {}, title), el('p', { id: 'wait' }, text), retry && button({ class: 'go', onclick: retry }, 'Try again')));
}

async function start(index) {
  source = sources.find((s) => s.index === index) || sources[0];
  delete root.dataset.ready;
  document.title = `${source.title} · XERJ`;
  waiting(`Reading ${source.title}`, 'Building the call graph from the index.');
  try {
    g = await code('map', {}, (n) => { const p = $('#wait'); if (p && n) p.textContent = `Building the call graph from the index. ${nf(n)} records read.`; });
  } catch (e) {
    console.error(e);
    return waiting('Could not read the code', 'The XERJ node did not answer with a map. Check that it is running, then try again.', () => start(index));
  }
  if (!g.functions) return waiting(`No functions in ${source.title}`, 'The index holds code files, but no functions were found in them.', () => { location.hash = '#/corpus'; });
  page();
  const [n, words] = g.past ? [g.past, g.past === 1 ? 'resembles a bug an advisory already fixed.' : 'resemble a bug an advisory already fixed.'] : g.risky ? [g.risky, g.risky === 1 ? 'makes a dangerous call.' : 'make a dangerous call.'] : [0, ''];
  $('#title').replaceChildren(`${plural(g.functions, 'function')}${g.truncated ? ', the first million' : ''}. `, ...(n ? [el('span', { id: 'h-m' }, nf(n)), ` ${words}`] : [`${plural(g.files.length, 'file')}.`]));
  const here = lensesHere();
  $('#lenses').replaceChildren(...here.map((k, i) => button({ role: 'tab', 'data-lens': k, onclick: () => setLens(k), onkeydown: (e) => { const d = { ArrowRight: 1, ArrowLeft: here.length - 1 }[e.key]; if (d) { const b = $('#lenses').children[(i + d) % here.length]; b.click(); b.focus(); } } }, LENS[k].tab)));
  setDock('stage');
  map = new SourceMap($('#map'), g, { rows: (p) => code('file', { path: p }).then((r) => r.functions), tip: showTip, pick: (t) => go(t.fn ? fnHash(...t.fn) : t.file ? fileHash(t.file) : dirHash(t.dir)) });
  Object.assign(lens, { cls: '', callee: '', dir: '' }); pastClasses.clear();
  await Promise.race([document.fonts?.ready, sleep(1500)]);
  map.fit(true);
  await Promise.all([setLens(here[0]), route()]);
  root.dataset.ready = '1';
}

/** Take over the page. `list` is what `GET /code` reported, never empty. */
export async function startCode(list) {
  sources = list;
  addEventListener('hashchange', () => { if (g && /^#?\/?$|^#\/code(\/|$)/.test(location.hash)) route(); });
  addEventListener('resize', () => { map?.resize(); drawWires(); });
  addEventListener('keydown', (e) => { if (e.key === '/' && !e.ctrlKey && !e.metaKey && !/INPUT|SELECT|TEXTAREA/.test(document.activeElement.tagName) && $('#q')) { e.preventDefault(); $('#q').focus(); } });
  let index = '';
  try { index = decodeURIComponent(location.hash.split('/')[2] || ''); } catch { /* a broken link opens the first source */ }
  await start(index);
}
