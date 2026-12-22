import { client } from "/core.js";
import { SourceMap } from "/map.js";
const $ = s => document.querySelector(s), run = client(p => fetch(p)), root = document.documentElement;
// All text from the index is inserted as text nodes, never as HTML.
function el(tag, props = {}, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) k === "class" ? (e.className = v) : k.startsWith("on") ? (e[k] = v) : /^aria-/.test(k) ? e.setAttribute(k, String(v)) : v === true ? e.setAttribute(k, "") : v != null && v !== false && e.setAttribute(k, v);
  e.append(...kids.flat().filter(x => x != null && x !== false)); return e;
}
const nf = n => Number(n).toLocaleString("en-US"), plain = s => (s || "").replaceAll("-", " ").replaceAll("_", " "), cut = (l, i = l.lastIndexOf(":")) => [l.slice(0, i), +l.slice(i + 1)];
const soft = s => s.split(/(?<=_)(?=[^_])/).flatMap((p, i) => i ? [document.createElement("wbr"), p] : [p]);   // long names break after an underscore
const plural = (n, one, many = one + "s") => `${nf(n)} ${n === 1 ? one : many}`;
const fnHash = (name, loc) => `#/fn/${encodeURIComponent(name)}/${encodeURIComponent(loc || "")}`, bugHash = id => `#/bug/${encodeURIComponent(id)}`, fileHash = p => `#/file/${encodeURIComponent(p)}`, subHash = s => `#/sub/${encodeURIComponent(s)}`;
const go = h => { if (location.hash === h) route(); else location.hash = h; };

let man, map, graph, fileAt, subAt, marks, commit;
const lens = { kind: "past", cls: "", callee: "", sub: "" };
let cur = null, view = "map", ticket = 0;
const setDock = v => { document.body.dataset.view = v; for (const b of document.querySelectorAll("#dock button")) { b.setAttribute("aria-pressed", b.dataset.dock === v); if (b.dataset.dock === "panel") b.disabled = $("#panel").hidden; } if (v === "stage") requestAnimationFrame(() => { map?.resize(); drawWires(); }); };

/* ---------- list of leads ---------- */
const LENS = {
  past: { label: "Bug class", key: () => `next|class=${lens.cls}|entry=|sub=${lens.sub}`, why: () => ["Current functions that look like code a security advisory had to fix. Similar code, ", el("strong", {}, "not a confirmed bug"), "."] },
  calls: { label: "Kind", key: () => `sinks|${lens.callee ? "callee=" + lens.callee : "class=" + lens.cls}|sub=${lens.sub}`, why: () => [man.sink_info?.[lens.cls]?.why || "Calls that are dangerous when an argument is wrong."] },
  risk: { label: "Pattern", key: () => `funcs|feature=${lens.cls}|sub=${lens.sub}`, why: () => {
    const f = man.feature_info?.[lens.cls], p = f?.precision; if (!f) return [];
    return [f.description[0].toUpperCase() + f.description.slice(1) + ". ", p?.sampled && p.review != null ? el("strong", {}, `${p.review} of ${p.sampled} sampled hits were worth a review.`) : "Context for a review, not a lead by itself."]; } },
};
function options(kind) {
  if (kind === "past") { const c = {}; for (const m of marks) c[m.bug] = (c[m.bug] || 0) + 1; return [["", `All, ${nf(marks.length)}`], ...Object.entries(c).sort((a, b) => b[1] - a[1]).map(([k, n]) => [k, `${plain(k)}, ${nf(n)}`])]; }
  const src = kind === "calls" ? man.by_sink_class : man.by_feature, score = k => { const p = man.feature_info?.[k]?.precision; return p?.sampled && p.review != null ? p.review / p.sampled : -1; };
  return Object.entries(src).sort((a, b) => (kind === "risk" ? score(b[0]) - score(a[0]) : 0) || b[1] - a[1]).map(([k, n]) => [k, `${plain(k)}, ${nf(n)}`]);
}
function setLens(kind, cls, callee = "") {
  lens.kind = kind; lens.callee = callee; const o = options(kind);
  lens.cls = cls ?? (kind === "calls" ? "user-copyin" : o[0][0]);
  $("#cls").replaceChildren(...o.map(([v, t]) => el("option", { value: v, selected: v === lens.cls }, t))); $("#pick-l").textContent = LENS[kind].label;
  for (const b of document.querySelectorAll("[data-lens]")) { const on = b.dataset.lens === kind; b.setAttribute("aria-selected", on); b.tabIndex = on ? 0 : -1; }
  $("#why").replaceChildren(...LENS[kind].why()); map.setLens(lens, man); legend(); loadList();
}
function listRow(r) {
  const k = lens.kind, [path] = cut(r[0]), name = r[1], b = k === "past" ? r[4][0] : null;
  return el("button", { class: "row", type: "button", "data-fn": name, "data-loc": r[0], onclick: () => { map.fly({ fn: [name, r[0]] }); go(fnHash(name, r[0])); if (innerWidth <= 960) setDock("stage"); } },
    el("b", {}, name), k === "calls" && el("span", {}, el("code", {}, r[4])), el("span", {}, r[0].replace(/^sys\//, "")),
    b && el("span", {}, `like ${b[2]}, ${b[0]}, ${plain(b[1])}`), b?.[5].length > 0 && el("span", {}, `the fix added ${b[5].slice(0, 3).join(", ")}; not called here`));
}
let listTicket = 0;
async function loadList(page = 0) {
  const t = page ? listTicket : ++listTicket, box = $("#list"), scope = $("#scope");
  scope.hidden = !lens.sub && !lens.callee;
  scope.replaceChildren(`Only ${[lens.callee && `calls to ${lens.callee}`, lens.sub && `in ${lens.sub}`].filter(Boolean).join(" ")}. `, el("button", { type: "button", onclick: () => { lens.callee = lens.sub = ""; map.setLens(lens, man); loadList(); } }, "Show all"));
  if (!page) box.replaceChildren(el("p", { class: "none" }, "Loading"));
  try {
    const r = await run.kv("l", `${LENS[lens.kind].key()}|${page}`); if (t !== listTicket) return;
    box.querySelector(".more")?.remove(); if (!page) { box.replaceChildren(); box.scrollTop = 0; }
    if (!r) return void box.append(el("p", { class: "none" }, `Nothing ${lens.sub ? "in " + lens.sub : "here"} for this ${LENS[lens.kind].label.toLowerCase()}. Pick another, or show all.`));
    box.append(...r[1].map(listRow)); const seen = page * man.page + r[1].length;
    if (seen < r[0] && seen < man.cap) box.append(el("button", { class: "more", type: "button", onclick: () => loadList(page + 1) }, `Show more (${nf(seen)} of ${nf(r[0])})`));
    else if (seen < r[0]) box.append(el("p", { class: "none" }, `First ${nf(seen)} of ${nf(r[0])}. Pick a subsystem on the map to see the rest.`));
    markRow();
  } catch { if (t === listTicket) box.replaceChildren(el("p", { class: "none" }, "The list could not be loaded. "), el("button", { class: "more", type: "button", onclick: () => loadList() }, "Try again")); }
}
const markRow = () => { for (const r of document.querySelectorAll("#list .row")) r.classList.toggle("on", !!cur?.fn && r.dataset.fn === cur.fn && cut(r.dataset.loc)[0] === cut(cur.d.loc)[0]); };
function legend() {
  const l = $("#legend"), dot = el("i");
  l.hidden = !!cur?.fn && view === "calls"; if (l.hidden) return;
  if (cur?.bug) return l.replaceChildren(dot, map.sel?.files?.length ? "files this advisory's fix changed." : "This advisory did not change the kernel.");
  l.replaceChildren(...(lens.kind === "past" ? [dot, "resembles a past bug. Each circle is a file, sized by its functions. Zoom in for functions."] : [dot, `share of a file's functions with ${lens.kind === "calls" ? "this kind of call" : "this pattern"}. Each circle is a file. Zoom in for functions.`]));
}

/* ---------- call graph ---------- */
function ego(name, d) {
  const box = $("#ego"), like = n => marks.byName.has(n);
  const shut = (nodes, n, cap = 22) => { const first = nodes.slice(0, cap), rest = nodes.slice(cap); return rest.length ? [...first, el("button", { class: "n", type: "button", onclick: e => { e.currentTarget.replaceWith(...rest); drawWires(); } }, `${rest.length} more`)] : first; };
  const callers = d.callers.map(c => { const i = c.indexOf("@"), n = c.slice(0, i), loc = c.slice(i + 1); return el("button", { type: "button", class: "n in" + (like(n) ? " like" : ""), title: `${n}\n${loc}`, onclick: () => go(fnHash(n, loc)) }, soft(n)); });
  const groups = {}; for (const s of d.sinks) ((groups[s[2]] ??= {})[s[1]] ??= []).push(s);
  const danger = Object.entries(groups).flatMap(([c, by]) => [el("h2", {}, plain(c)), ...Object.entries(by).map(([n, ss]) => el("button", { type: "button", class: "n out d", title: ss.map(s => `${s[0]}: ${s[3]}`).join("\n"), onclick: e => { hot(e.currentTarget); showCall(n, ss); } }, soft(n), ss.length > 1 && el("small", {}, ` ${ss.length} times`)))]);
  const bad = new Set(d.sinks.map(s => s[1])), rest = d.calls.filter(c => !bad.has(c)).map(c => el("button", { type: "button", class: "n out" + (like(c) ? " like" : ""), title: c, onclick: () => go(fnHash(c)) }, soft(c)));
  const past = {}; for (const l of d.like) past[l[0]] ??= l;
  const eg = el("div", { class: "eg" }, document.createElementNS("http://www.w3.org/2000/svg", "svg"),
    el("div", { class: "l" }, el("h2", {}, d.n_callers ? `Called by ${plural(d.n_callers, "function")}` : "No caller found by name"), shut(callers), d.n_callers > callers.length && el("h2", {}, `${nf(d.n_callers - callers.length)} not listed`)),
    el("div", { class: "me" }, el("strong", { class: d.like.length ? "like" : "" }, soft(name)), el("p", {}, [d.entry.length && "entry point: " + d.entry.map(plain).join(", "), ...d.features.map(plain)].filter(Boolean).join("; ")),
      d.like.length > 0 && el("div", { class: "past" }, el("p", {}, "Resembles the code before"), Object.values(past).slice(0, 3).map(l => el("button", { type: "button", onclick: () => tab("past") }, el("b", {}, l[0]), soft(l[2]), `, ${plain(l[1])}`)))),
    el("div", { class: "r" }, danger.length ? danger : el("h2", {}, "No dangerous call listed"), rest.length > 0 && el("h2", {}, danger.length ? "Other calls" : "Calls"), shut(rest)));
  box.replaceChildren(eg); box.scrollTop = 0; requestAnimationFrame(drawWires);
}
const hot = n => { for (const x of document.querySelectorAll("#ego .hot")) x.classList.remove("hot"); n?.classList.add("hot"); drawWires(); };
function drawWires() {
  const eg = $("#ego .eg"); if (!eg || $("#ego").hidden) return; const svg = eg.querySelector("svg"), o = eg.getBoundingClientRect(), me = eg.querySelector(".me strong").getBoundingClientRect(), y0 = me.top + me.height / 2 - o.top;
  svg.setAttribute("width", o.width); svg.setAttribute("height", o.height);
  svg.replaceChildren(...[...eg.querySelectorAll(".n.in,.n.out")].map(n => {
    const b = n.getBoundingClientRect(), into = n.classList.contains("in"), x1 = into ? b.right - o.left + 4 : me.right - o.left + 4, x2 = into ? me.left - o.left - 4 : b.left - o.left - 4, y = b.top + b.height / 2 - o.top, [a, z] = into ? [y, y0] : [y0, y], m = (x1 + x2) / 2;
    const p = document.createElementNS("http://www.w3.org/2000/svg", "path"); p.setAttribute("d", `M${x1} ${a}C${m} ${a} ${m} ${z} ${x2} ${z}`); p.setAttribute("class", n.classList.contains("hot") ? "hot" : n.classList.contains("d") ? "d" : ""); return p;
  }));
}
document.addEventListener("scroll", e => { if (e.target.id === "ego") drawWires(); }, true);

/* ---------- details ---------- */
const src = (path, a, b) => `https://github.com/freebsd/freebsd-src/blob/${commit}/${path}#L${a}${b ? "-L" + b : ""}`;
function openPanel(...kids) {
  const p = $("#panel"); p.hidden = false; $("main").classList.add("open"); p.replaceChildren(el("button", { class: "x", type: "button", "aria-label": "Close details", onclick: () => go("#/") }, "×"), ...kids); p.scrollTop = 0; setDock(document.body.dataset.view); map.resize(); drawWires();
}
function codeView(d) {
  const [, start] = cut(d.loc), by = {}; for (const s of d.sinks) (by[s[0]] ??= []).push(s);
  return el("div", { class: "code" }, d.code.replace(/\n$/, "").split("\n").map((t, i) => { const s = by[start + i]; return el("div", { class: s ? "s" : "", id: "L" + (start + i) }, el("i", {}, String(start + i)), el("span", {}, t || " "), s && el("em", {}, [...new Set(s.map(x => plain(x[2])))].join(", "))); }));
}
const diffView = t => el("div", { class: "code" }, t.replace(/^--- .*\n\+\+\+ .*\n/, "").trimEnd().split("\n").map(l => el("div", { class: /^\+(?!\+\+)/.test(l) ? "add" : /^-(?!--)/.test(l) ? "del" : l.startsWith("@@") ? "hunk" : "" }, el("i", {}, ""), el("span", {}, l || " "))));
function parseTree(s) {            // (type:line child ...) with bare or JSON-quoted leaves
  const re = /\(([^\s():]+)(?::(\d+))?|\)|"(?:[^"\\]|\\.)*"|[^\s()]+/g, top = { kids: [] }, st = [top]; let m;
  while ((m = re.exec(s))) { const p = st.at(-1); if (m[1]) { const n = { type: m[1], line: m[2] ? +m[2] : p.line, kids: [] }; p.kids.push(n); st.push(n); } else if (m[0] === ")") st.length > 1 && st.pop(); else { let t = m[0]; if (t[0] === '"') try { t = JSON.parse(t); } catch {} p.kids.push(t); } }
  return top.kids[0];
}
function treeView(n, bad, depth = 0) {
  if (typeof n === "string") return el("div", { class: "leaf" }, n);
  if (n.kids.every(k => typeof k === "string")) return el("div", { class: "leaf" }, el("i", {}, plain(n.type) + " "), n.kids.join(" "));
  const f = n.type === "call_expression" && n.kids[0]?.kids?.[0], label = f && typeof f === "string" ? [el("i", {}, "call "), bad.has(f) ? el("mark", {}, f) : f] : [el("i", {}, plain(n.type))];
  const d = el("details", { open: depth < 3 }, el("summary", {}, label, n.line && el("i", {}, `  ${n.line}`))), fill = () => { if (d.childElementCount === 1) d.append(...n.kids.map(k => treeView(k, bad, depth + 1))); };
  if (depth < 3) fill(); else d.addEventListener("toggle", fill, { once: true }); return d;
}
async function pastView(d) {
  const ids = [...new Set(d.like.map(l => l[0]))].slice(0, 4), bs = await Promise.all(ids.map(i => run.kv("b", i)));
  return ids.flatMap((id, i) => { const ls = d.like.filter(l => l[0] === id), b = bs[i], fx = b.fixed.find(f => f.name === ls[0][2] && f.path === ls[0][3]);
    return [el("h3", {}, el("a", { href: bugHash(id) }, id), " ", b.adv.title), el("p", {}, `${Math.round(ls[0][4] * 100)}% similar to ${ls[0][2]} before it was fixed. `, ls[0][5].length ? `The fix added ${ls[0][5].slice(0, 6).join(", ")}, which this function does not call. Check whether it needs to.` : "The fix added no new call, so compare the change itself."), fx?.diff && diffView(fx.diff)]; });
}
let tabs = {};
async function tab(id, after) {
  const box = $("#panel .pb"); if (!tabs[id] || !box) return; const mine = cur;
  for (const b of document.querySelectorAll("#panel [data-tab]")) b.setAttribute("aria-selected", b.dataset.tab === id);
  if (innerWidth <= 960 && after !== false) setDock("panel");
  let kids; try { kids = await tabs[id](); } catch { kids = [el("p", {}, "This could not be loaded. Close it and try again.")]; }
  if (mine !== cur) return; box.replaceChildren(...[kids].flat()); if (typeof after === "function") after();
}
function showCall(name, ss) {
  tab("code", () => {
    const info = man.sink_info?.[ss[0][2]]?.why, n = man.by_callee[name], box = $("#panel .pb");
    box.prepend(el("p", {}, el("strong", {}, name), `, ${ss.length > 1 ? "lines" : "line"} ${ss.map(s => s[0]).join(", ")}. ${info || ""} `, n > 0 && el("button", { type: "button", class: "lnk", onclick: () => { lens.sub = ""; setLens("calls", ss[0][2], name); if (innerWidth <= 960) setDock("rail"); } }, `See all ${plural(n, "call")}`)));
    for (const s of ss) document.getElementById("L" + s[0])?.classList.add("at"); document.getElementById("L" + ss[0][0])?.scrollIntoView({ block: "center" });
  });
}
const pick = (defs, loc, near) => { const [p, l] = loc ? cut(loc) : [near], inFile = defs.filter(d => cut(d.loc)[0] === p); return inFile.find(d => cut(d.loc)[1] === l) || inFile.find(d => l >= cut(d.loc)[1] && l <= d.end) || inFile[0] || (near && defs.find(d => fileAt.get(cut(d.loc)[0])?.sub === fileAt.get(near)?.sub)) || defs[0]; };
async function openFn(name, loc) {
  const t = ++ticket, near = cur?.d && cut(cur.d.loc)[0], defs = await run.kv("f", name); if (t !== ticket) return;
  if (!defs) {
    const n = man.by_callee[name]; cur = null; view = "map"; stage();
    openPanel(el("div", { class: "ph" }, el("h2", { class: "id" }, name), el("p", {}, "No function body in the index. It is a macro, assembly, a function pointer, or defined outside sys/."), n > 0 && el("p", {}, el("button", { type: "button", class: "lnk", onclick: () => { lens.sub = ""; setLens("calls", undefined, name); setDock("rail"); } }, `See all ${plural(n, "call")}`)), el("p", {}, el("button", { type: "button", class: "lnk", onclick: () => history.back() }, "Go back"))));
    return crumbs([name]);
  }
  const d = pick(defs, loc, loc ? null : near), [path, line] = cut(d.loc); cur = { fn: name, d }; view = "calls";
  const others = defs.filter(x => x !== d), call = d.sinks.length, missing = d.like.flatMap(l => l[5]);
  tabs = { code: () => codeView(d), tree: async () => { const a = await run.kv("a", name), s = a?.[d.loc]; return s ? el("div", { class: "tree" }, treeView(parseTree(s), new Set(d.sinks.map(x => x[1])))) : el("p", {}, "No syntax tree for this function."); }, past: () => pastView(d) };
  openPanel(el("div", { class: "ph" }, el("h2", { class: "id" }, name), el("p", {}, el("a", { href: fileHash(path) }, path.replace(/^sys\//, "")), `, lines ${line} to ${d.end}. `, el("a", { href: src(path, line, d.end), rel: "external" }, "View on GitHub")),
      el("ul", { class: "facts" },
        d.like.length > 0 && el("li", {}, el("b", {}, `Resembles ${d.like[0][0]}`), `, ${plain(d.like[0][1])}. `, missing.length ? "It lacks a call that the fix added." : "Compare it with the fix."),
        d.past.length > 0 && el("li", {}, el("b", {}, "Fixed before: "), d.past.map((p, i) => [i ? ", " : "", el("a", { href: bugHash(p.split("[")[0]) }, p.split("[")[0])]).flat()),
        d.entry.length > 0 && el("li", {}, el("b", {}, "Entry point: "), d.entry.map(plain).join(", "), ". Outside input can arrive here."),
        d.features.map(f => el("li", {}, el("b", {}, plain(f)), ". ", man.feature_info?.[f]?.description || "")),
        others.length > 0 && el("li", {}, `${plural(others.length, "other definition")} of this name: `, others.slice(0, 4).map((o, i) => [i ? ", " : "", el("a", { href: fnHash(name, o.loc) }, o.loc.replace(/^sys\//, ""))]).flat(), others.length > 4 && ` and ${others.length - 4} more`))),
    el("div", { class: "tabs", role: "tablist" }, el("button", { role: "tab", "data-tab": "code", onclick: () => tab("code") }, call ? `Code, ${plural(call, "dangerous call")}` : "Code"), el("button", { role: "tab", "data-tab": "tree", onclick: () => tab("tree") }, "Syntax tree"), d.like.length > 0 && el("button", { role: "tab", "data-tab": "past", onclick: () => tab("past") }, "Past fix")),
    el("div", { class: "pb" }));
  tab(d.like.length ? "past" : "code", false); ego(name, d); stage(); map.select(name, d); markRow(); crumbs([fileAt.get(path)?.sub, path, name]);
  const want = loc && cut(loc)[1], hit = want !== line && d.sinks.filter(s => s[0] === want); if (hit?.length) showCall(hit[0][1], hit);
}
async function openBug(id) {
  const t = ++ticket, b = await run.kv("b", id); if (t !== ticket) return; if (!b) return go("#/"); const x = b.adv; cur = { bug: id }; view = "map"; stage();
  const row = (n, loc, note) => el("button", { class: "row", type: "button", onclick: () => go(fnHash(n, loc)) }, el("b", {}, n), el("span", {}, (loc || "").replace(/^sys\//, "")), note && el("span", {}, note));
  tabs = { about: () => [el("div", { class: "prose" }, x.problem || ""), x.impact && el("h3", {}, "Impact"), x.impact && el("div", { class: "prose" }, x.impact)].filter(Boolean),
    fix: () => b.fixed.length ? b.fixed.flatMap(f => [el("h3", {}, el("a", { href: fnHash(f.name, f.path + ":0") }, f.name), ` in ${f.path.replace(/^sys\//, "")}`), f.diff && diffView(f.diff)].filter(Boolean)) : el("p", {}, "This advisory did not change the kernel."),
    like: () => b.like.length ? b.like.map(l => row(l[1], l[0], `${Math.round(l[2] * 100)}% similar to ${l[3]}${l[4].length ? "; lacks " + l[4].slice(0, 3).join(", ") : ""}`)) : el("p", {}, "No current function resembles it closely enough.") };
  openPanel(el("div", { class: "ph" }, el("h2", {}, x.title), el("p", {}, `${id}, ${x.announced}, ${plain(x.bug_class)}${x.cve?.length ? ", " + x.cve.join(", ") : ""}. `, el("a", { href: x.url || `https://www.freebsd.org/security/advisories/FreeBSD-${id}.asc`, rel: "external" }, "Read the advisory"))),
    el("div", { class: "tabs", role: "tablist" }, [["about", "Problem"], ["fix", `Fix, ${plural(b.fixed.length, "change")}`], ["like", `Similar now, ${b.like.length}`]].map(([k, l]) => el("button", { role: "tab", "data-tab": k, onclick: () => tab(k) }, l))), el("div", { class: "pb" }));
  tab("about", false); map.focusFiles([...new Set(b.fixed.map(f => f.path))]); legend(); crumbs([id]);
}
async function openFile(path) {
  const f = fileAt.get(path); if (!f) return go("#/"); const t = ++ticket; cur = { file: path }; view = "map"; map.select(null); stage(); map.fly({ file: path }); crumbs([f.sub, path]);
  const rows = (await run.kv("m", path)) || []; if (t !== ticket) return; const many = rows.reduce((a, r) => a + r[2], 0);
  openPanel(el("div", { class: "ph" }, el("h2", { class: "id" }, path.split("/").at(-1)), el("p", {}, `${path.replace(/^sys\//, "")}. ${plural(rows.length, "function")}, ${plural(many, "dangerous call")}. `, el("a", { href: src(path, 1), rel: "external" }, "View on GitHub"))),
    el("div", { class: "pb" }, [...rows].sort((a, b) => b[5] - a[5] || b[3].length - a[3].length || b[2] - a[2] || a[1] - b[1]).map(r => el("button", { class: "row", type: "button", onclick: () => go(fnHash(r[0], `${path}:${r[1]}`)) }, el("b", {}, r[0]), el("span", {}, [r[5] && "resembles a past bug", r[2] && plural(r[2], "dangerous call"), r[4].length && "entry point: " + r[4].map(plain).join(", "), ...r[3].map(i => plain(graph.features[i]))].filter(Boolean).join("; ") || `line ${r[1]}`)))));
}
function openSub(name) {
  const s = subAt.get(name); if (!s) return go("#/"); ticket++; cur = { sub: name }; view = "map"; map.select(null); stage(); map.fly({ sub: name }); crumbs([name]);
  const fs = graph.files.filter(f => f[0] === s.i), link = d => graph.edges.filter(e => e[d] === s.i).slice(0, 6).map((e, i) => [i ? ", " : "", el("a", { href: subHash(graph.subs[e[1 - d]][0]) }, graph.subs[e[1 - d]][0]), ` ${nf(e[2])}`]).flat(), out = link(0), inn = link(1);
  openPanel(el("div", { class: "ph" }, el("h2", {}, name), el("p", {}, `${plural(s.n, "function")} in ${plural(fs.length, "file")}.`), el("ul", { class: "facts" }, out.length > 0 && el("li", {}, el("b", {}, "Calls into "), out), inn.length > 0 && el("li", {}, el("b", {}, "Called from "), inn))),
    el("div", { class: "pb" }, fs.slice(0, 150).map(f => el("button", { class: "row", type: "button", onclick: () => go(fileHash(f[1])) }, el("b", {}, f[1].split("/").at(-1)), el("span", {}, plural(f[4], "function")))), fs.length > 150 && el("p", {}, `The 150 largest of ${nf(fs.length)} files.`)));
  if (lens.sub !== name) { lens.sub = name; loadList(); }
}
function home() { ticket++; cur = null; view = "map"; $("#panel").hidden = true; $("main").classList.remove("open"); map.select(null); stage(); crumbs([]); markRow(); if (document.body.dataset.view === "panel") setDock("stage"); map.resize(); if (lens.sub) { lens.sub = ""; loadList(); } }

/* ---------- stage, breadcrumbs, routes ---------- */
function stage() { const calls = view === "calls" && !!cur?.fn; $("#ego").hidden = !calls; $("#map").style.visibility = calls ? "hidden" : ""; $("#zoom").hidden = calls; $("#tip").hidden = true; if (calls) requestAnimationFrame(drawWires); else map.resize(); legend(); }
let trail = [];
function crumbs(parts = trail) {
  trail = parts; $("#crumbs").hidden = !parts.length; const mk = p => p.startsWith?.("sys/") ? ["file", p.split("/").at(-1), fileHash(p)] : [0, p, subAt.has(p) ? subHash(p) : null], c = $("#crumbs");
  const items = parts.filter(Boolean).map(mk); c.replaceChildren(items.length ? el("button", { type: "button", onclick: () => { go("#/"); map.fit(); } }, "sys") : "", ...items.flatMap(([, t, h], i) => ["/", i < items.length - 1 && h ? el("button", { type: "button", onclick: () => go(h) }, t) : el("b", {}, t)]));
  if (cur?.fn) c.append(el("span", { class: "mode" }, [["calls", "Call graph"], ["map", "On the map"]].map(([v, t]) => el("button", { type: "button", "aria-pressed": view === v, onclick: () => { view = v; stage(); if (v === "map") map.fly({ fn: [cur.fn, cur.d.loc] }); crumbs(); } }, t))));
}
async function route() {
  const [, kind, a, b] = location.hash.split("/").map(x => { try { return decodeURIComponent(x); } catch { return ""; } });
  try { if (kind === "fn" && a) await openFn(a, b); else if (kind === "bug" && a) await openBug(a); else if (kind === "file" && a) await openFile(a); else if (kind === "sub" && a) openSub(a); else home(); }
  catch (e) { console.error(e); openPanel(el("div", { class: "ph" }, el("h2", {}, "Could not load this"), el("p", {}, "Check the connection, then try again."), el("button", { type: "button", class: "go", onclick: route }, "Try again"))); }
}

/* ---------- search ---------- */
const q = $("#q"), hits = $("#hits"); let st = 0, active = -1, timer;
const showHits = on => { hits.hidden = !on; q.setAttribute("aria-expanded", on); if (!on) { q.removeAttribute("aria-activedescendant"); active = -1; } };
const setActive = i => { const o = hits.querySelectorAll("[role=option]"); if (!o.length) return; active = (i + o.length) % o.length; o.forEach((x, j) => x.setAttribute("aria-selected", j === active)); q.setAttribute("aria-activedescendant", o[active].id); o[active].scrollIntoView({ block: "nearest" }); };
async function suggest() {
  const t = ++st, raw = q.value.trim(), s = raw.toLowerCase(); if (s.length < 2 || !graph) return showHits(false);
  const groups = [[], [], [], [], []], seen = new Set();
  const paint = done => {
    if (t !== st) return; let n = 0; const keep = active; hits.replaceChildren(...groups.flatMap((g, i) => g.length ? [el("h2", {}, ["Functions", "Dangerous calls", "Subsystems and files", "Security advisories", "In the code"][i]), ...g.map(([name, note, act]) => el("div", { role: "option", id: "o" + n++, "aria-selected": "false", onmousedown: e => e.preventDefault(), onclick: () => { showHits(false); q.blur(); act(); if (innerWidth <= 960 && document.body.dataset.view === "rail" && i !== 1) setDock("stage"); } }, el("b", {}, name), el("span", {}, note)))] : []));
    if (!n) hits.append(el("p", {}, done ? `Nothing matches “${raw}”. Try the start of a function name, or a word from an advisory.` : "Searching")); showHits(true); if (n) setActive(Math.max(0, Math.min(keep, n - 1)));
  };
  const fn = (name, loc, note) => { seen.add(name + loc); return [name, note ?? loc.replace(/^sys\//, ""), () => go(fnHash(name, loc))]; };
  groups[1] = Object.entries(man.by_callee).filter(([k]) => k.toLowerCase().startsWith(s)).slice(0, 3).map(([k, n]) => [k, plural(n, "call"), () => { lens.sub = ""; go("#/"); setLens("calls", undefined, k); setDock("rail"); }]);
  const p = s.replace(/^sys\//, "");
  groups[2] = [...graph.subs.filter(x => x[0].toLowerCase().includes(p)).slice(0, 3).map(x => [x[0], plural(x[4], "function"), () => go(subHash(x[0]))]), ...graph.files.filter(f => f[1].slice(4).toLowerCase().includes(p)).slice(0, 4).map(f => [f[1].split("/").at(-1), f[1].replace(/^sys\//, ""), () => go(fileHash(f[1]))])];
  const id = s.replace(/^freebsd-/, ""); groups[3] = man.advisory_ids.filter(x => x[0].toLowerCase().startsWith(id) || (x[2] || "").toLowerCase().includes(s)).reverse().slice(0, 4).map(x => [x[0], x[2], () => go(bugHash(x[0]))]);
  paint(false);
  const pre = s.length >= 3 ? run.kv("p", s.slice(0, 3)).then(r => { groups[0] = (r || []).filter(x => x[0].toLowerCase().startsWith(s)).sort((a, b) => (b[0].toLowerCase() === s) - (a[0].toLowerCase() === s) || b[3] - a[3] || a[0].length - b[0].length).slice(0, 8).map(x => fn(x[0], x[1], x[2] > 1 ? `${x[2]} definitions` : undefined)); paint(false); }) : 0;
  const deep = s.length >= 3 ? run("search", { q: s, k: 8 }).then(({ json }) => { groups[4] = json.functions.map(f => { const [loc, name] = [f.slice(0, f.lastIndexOf(":")), f.slice(f.lastIndexOf(":") + 1)]; return seen.has(name + loc) ? null : fn(name, loc); }).filter(Boolean).slice(0, 6); const have = new Set(groups[3].map(x => x[0])); groups[3].push(...json.advisories.filter(x => !have.has(x[0])).slice(0, 4 - groups[3].length).map(x => [x[0], x[2], () => go(bugHash(x[0]))])); }) : 0;
  await Promise.allSettled([pre, deep]); paint(true);
}
q.oninput = () => { clearTimeout(timer); active = -1; timer = setTimeout(suggest, 90); }; q.onfocus = () => { q.select(); if (q.value) suggest(); }; q.onblur = () => showHits(false);
q.onkeydown = e => { if (e.key === "ArrowDown" || e.key === "ArrowUp") { e.preventDefault(); if (hits.hidden) suggest(); else setActive(active + (e.key === "ArrowDown" ? 1 : -1)); } else if (e.key === "Escape") { showHits(false); q.blur(); } };
$("#search").onsubmit = async e => { e.preventDefault(); clearTimeout(timer); if (hits.hidden || active < 0) await suggest(); hits.querySelector(`#o${Math.max(active, 0)}`)?.click(); };
addEventListener("keydown", e => { if (e.key === "/" && !e.ctrlKey && !e.metaKey && !/INPUT|SELECT|TEXTAREA/.test(document.activeElement.tagName)) { e.preventDefault(); q.focus(); } });

/* ---------- start ---------- */
const themeLabel = () => { $("#theme").textContent = root.dataset.theme === "night" ? "Day" : "Night"; };
$("#theme").onclick = () => { root.dataset.theme = root.dataset.theme === "night" ? "day" : "night"; try { localStorage.setItem("xerj.theme", root.dataset.theme); } catch {} themeLabel(); map?.recolor(); }; themeLabel();
$("#agents-open").onclick = () => $("#agents").showModal(); $("#agents-close").onclick = () => $("#agents").close(); $("#agents").onclick = e => { if (e.target.id === "agents") e.target.close(); };
for (const b of document.querySelectorAll("#dock button")) b.onclick = () => setDock(b.dataset.dock); setDock("stage");
for (const b of document.querySelectorAll("[data-lens]")) { b.onclick = () => setLens(b.dataset.lens); b.onkeydown = e => { if (/Arrow(Left|Right)/.test(e.key)) { const all = [...document.querySelectorAll("[data-lens]")], n = all[(all.indexOf(b) + (e.key === "ArrowRight" ? 1 : 2)) % 3]; n.click(); n.focus(); } }; }
$("#cls").onchange = e => setLens(lens.kind, e.target.value);
for (const b of document.querySelectorAll("[data-z]")) b.onclick = () => (+b.dataset.z ? map.zoom(+b.dataset.z) : map.fit());
addEventListener("resize", () => { map?.resize(); drawWires(); });
async function start() {
  $("#list").replaceChildren(el("p", { class: "none" }, "Loading the source map"));
  try { [man, graph] = await Promise.all([run.manifest(), run.map()]); }
  catch { return $("#list").replaceChildren(el("p", { class: "none" }, "The index could not be loaded. Check the connection."), el("button", { class: "more", type: "button", onclick: start }, "Try again")); }
  commit = man.source?.commit || "main"; fileAt = new Map(graph.files.map((f, i) => [f[1], { i, sub: graph.subs[f[0]][0] }])); subAt = new Map(graph.subs.map((s, i) => [s[0], { i, n: s[4] }]));
  marks = graph.marks.map(m => ({ file: m[0], k: m[1], name: m[2], line: m[3], bug: m[4], adv: m[5] })); marks.byName = new Set(marks.map(m => m.name));
  $("#h-n").textContent = nf(man.functions); $("#h-m").textContent = nf(marks.length);
  map = new SourceMap($("#map"), graph, marks, { rows: p => run.kv("m", p), tip: showTip, pick: t => { if (t.fn) go(fnHash(...t.fn)); else if (t.file) go(fileHash(t.file)); else if (t.sub) go(subHash(t.sub)); } });
  await Promise.race([document.fonts?.ready, new Promise(r => setTimeout(r, 1500))]); map.fit(true); setLens("past"); await route(); addEventListener("hashchange", route); root.dataset.ready = "1";
}
function showTip(t, x, y) {
  const b = $("#tip"); if (!t) return void (b.hidden = true); b.replaceChildren(el("b", {}, t.title), t.note); b.hidden = false; const w = $("#stage").clientWidth, h = $("#stage").clientHeight;
  b.style.left = Math.max(4, Math.min(x + 14, w - b.offsetWidth - 8)) + "px"; b.style.top = Math.max(4, Math.min(y + 14, h - b.offsetHeight - 8)) + "px";
}
start();
