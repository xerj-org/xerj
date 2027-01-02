// The code view's map: indexed source as one zoomable picture on a canvas.
// Directories hold files, files hold functions. Positions come from the server
// (xerj-console-api/src/code_layout.rs); a function sits at spot(k) in its file.
//
// Marks are the functions the current lens ranks (most called, longest, past
// bugs). The "dangerous" lens has no marks: it tints whole files by share.
const GOLD = 2.399963, TAU = Math.PI * 2, still = matchMedia("(prefers-reduced-motion: reduce)");
const spot = i => { const r = .6 * Math.sqrt(i + .3), a = i * GOLD; return [r * Math.cos(a), r * Math.sin(a)]; };
const radius = n => .6 * Math.sqrt(n) + .5, num = n => n.toLocaleString("en-US");
export class SourceMap {
  constructor(canvas, g, on) {
    Object.assign(this, { c: canvas, x: canvas.getContext("2d"), on, marks: [], marked: new Set(), rows: new Map(), s: 1, tx: 0, ty: 0, hover: null, sel: null, lens: { kind: "", cls: "" } });
    this.subs = g.dirs.map(([name, x, y, r, n], i) => ({ i, name, x, y, r, n })); this.classes = g.classes.map(c => c.id); this.edges = g.edges;
    this.files = g.files.map(([s, path, x, y, n, sc], i) => ({ i, s, path, x, y, n, r: radius(n), sc, base: path.slice(path.lastIndexOf("/") + 1) })); this.at = new Map(this.files.map(f => [f.path, f]));
    for (const s of this.subs) s.files = []; for (const f of this.files) this.subs[f.s].files.push(f);
    this.box = [Math.min(...this.subs.map(s => s.x - s.r)), Math.min(...this.subs.map(s => s.y - s.r)), Math.max(...this.subs.map(s => s.x + s.r)), Math.max(...this.subs.map(s => s.y + s.r))];
    this.recolor(); this.resize(); this.input();
  }
  recolor() { const v = getComputedStyle(document.documentElement), k = n => v.getPropertyValue("--" + n).trim(); this.k = Object.fromEntries(["bg", "ink", "mute", "faint", "line", "accent", "brand", "deep", "dot", "display", "mono"].map(n => [n, k(n)])); this.draw(); }
  resize() {
    const w = this.c.clientWidth, h = this.c.clientHeight, d = Math.min(devicePixelRatio || 1, 2); if (!w || !h || (w === this.w && h === this.h && d === this.d)) return;
    if (this.w) { this.tx += (w - this.w) / 2; this.ty += (h - this.h) / 2; } const first = !this.w; this.w = w; this.h = h; this.d = d; this.c.width = w * d; this.c.height = h * d;
    if (first || this.fitted) this.fit(true); else this.draw();
  }
  // marks: [{ file, k, name, line, note }]
  setLens(l, marks = []) {
    this.lens = { ...l }; const one = this.classes.indexOf(l.cls);
    for (const f of this.files) { f.hit = 0; if (l.kind === "dangerous") for (let j = 0; j < f.sc.length; j += 2) if (!l.cls || f.sc[j] === one) f.hit = l.cls ? f.sc[j + 1] : Math.max(f.hit, f.sc[j + 1]); }
    for (const m of marks) { const f = this.files[m.file], [dx, dy] = spot(m.k); m.x = f.x + dx; m.y = f.y + dy; }
    this.marks = marks; this.marked = new Set(marks.map(m => `${m.file}:${m.k}`)); this.draw();
  }
  tinted() { return this.lens.kind === "dangerous" && !this.lens.callee; }
  view(b, max = 40) { const pad = 44, s = Math.min((this.w - pad * 2) / (b[2] - b[0]), (this.h - pad * 2 - 30) / (b[3] - b[1]), max); return [s, this.w / 2 - s * (b[0] + b[2]) / 2, this.h / 2 + 8 - s * (b[1] + b[3]) / 2]; }
  fit(now) { if (!this.w) return; this.to(this.view(this.box), now); this.fitted = true; }
  fly(t) {
    if (!this.w) return; const f = this.at.get(t.file), s = t.dir && this.subs.find(x => x.name === t.dir);
    const o = f || s; if (o) this.to(this.view([o.x - o.r * 1.15, o.y - o.r * 1.15, o.x + o.r * 1.15, o.y + o.r * 1.15], f ? 62 : 40));
  }
  // d: { name, file, k, callers: [[file, k, name, line]] } or null
  select(d) { this.sel = d && { name: d.name, k: d.k, file: this.files[d.file], from: [...new Set(d.callers.map(c => c[0]))].filter(i => i !== d.file).map(i => this.files[i]) }; this.draw(); }
  to([s, tx, ty], now) {
    cancelAnimationFrame(this.anim); this.fitted = false; if (now || still.matches || document.hidden) { Object.assign(this, { s, tx, ty }); return this.draw(); }
    const a = { s: this.s, x: (this.w / 2 - this.tx) / this.s, y: (this.h / 2 - this.ty) / this.s }, b = { s, x: (this.w / 2 - tx) / s, y: (this.h / 2 - ty) / s }, t0 = performance.now();
    const step = t => { const p = Math.min((t - t0) / 480, 1), e = 1 - (1 - p) ** 3; this.s = a.s * (b.s / a.s) ** e; const m = Math.abs(b.s / a.s - 1) < .01 ? e : (1 / a.s - 1 / this.s) / (1 / a.s - 1 / b.s), cx = a.x + (b.x - a.x) * m, cy = a.y + (b.y - a.y) * m; this.tx = this.w / 2 - cx * this.s; this.ty = this.h / 2 - cy * this.s; this.paint(); if (p < 1) this.anim = requestAnimationFrame(step); };
    this.anim = requestAnimationFrame(step);
  }
  zoom(k, x = this.w / 2, y = this.h / 2) { cancelAnimationFrame(this.anim); this.fitted = false; const s = Math.min(Math.max(this.s * k, .3), 90); this.tx = x - (x - this.tx) * s / this.s; this.ty = y - (y - this.ty) * s / this.s; this.s = s; this.draw(); }
  draw() { if (!this.due) this.due = requestAnimationFrame(() => { this.due = 0; this.paint(); }); }
  load(f) { if (this.rows.has(f.path)) return this.rows.get(f.path); this.rows.set(f.path, null); this.on.rows(f.path).then(r => { this.rows.set(f.path, r || []); this.draw(); }, () => this.rows.delete(f.path)); return null; }
  paint() {
    if (!this.w) return; const { x, s, tx, ty, w, h, k, d, lens } = this, X = a => a * s + tx, Y = a => a * s + ty, seen = o => X(o.x + o.r) > 0 && X(o.x - o.r) < w && Y(o.y + o.r) > 0 && Y(o.y - o.r) < h;
    x.setTransform(d, 0, 0, d, 0, 0); x.fillStyle = k.bg; x.fillRect(0, 0, w, h); x.lineWidth = 1;
    const focus = this.hover?.sub ?? null, wire = (a, b, bend = .12) => { const ax = X(a.x), ay = Y(a.y), bx = X(b.x), by = Y(b.y); x.moveTo(ax, ay); x.quadraticCurveTo((ax + bx) / 2 - (by - ay) * bend, (ay + by) / 2 + (bx - ax) * bend, bx, by); };
    if (s < 4) { x.strokeStyle = k.line; x.beginPath(); for (const e of this.edges.slice(0, 140)) wire(this.subs[e[0]], this.subs[e[1]]); x.stroke(); }
    const near = this.files.filter(seen), arc = (o, r) => { x.moveTo(X(o.x) + r, Y(o.y)); x.arc(X(o.x), Y(o.y), r, 0, TAU); };
    x.fillStyle = k.bg; x.strokeStyle = k.dot; x.beginPath(); for (const f of near) arc(f, Math.max(f.r * s - .5, .6)); x.fill(); x.stroke();
    if (focus != null && s < 8) { x.strokeStyle = k.ink; x.beginPath(); for (const e of this.edges.filter(e => e[0] === focus || e[1] === focus).slice(0, 40)) wire(this.subs[e[0]], this.subs[e[1]]); x.stroke(); }
    const deep = s > 6;
    if (this.tinted()) { x.fillStyle = k.brand; x.strokeStyle = k.deep; x.beginPath(); for (const f of near) if (f.hit && !deep) arc(f, Math.max(Math.min(1, Math.sqrt(f.hit / f.n)) * f.r * s - 1, Math.min(2.8, s * 4))); x.fill(); if (!deep) x.stroke(); }
    const words = [];
    if (deep) {
      const ci = this.classes.indexOf(lens.cls), dot = Math.min(.36 * s, 9); let asked = 0; const plain = [], bad = [], hot = [];
      for (const f of near) {
        const rows = this.rows.get(f.path) ?? (asked++ < 24 ? this.load(f) : null); if (!rows) continue;
        rows.forEach((r, i) => { const [dx, dy] = spot(i), px = X(f.x + dx), py = Y(f.y + dy); if (px < -20 || py < -20 || px > w + 20 || py > h + 20) return; const on = this.tinted() ? (ci < 0 ? r[2].length > 0 : r[2].includes(ci)) : this.marked.has(`${f.i}:${i}`); (on ? hot : r[2].length ? bad : plain).push([px, py]); if (s > 15) words.push([on ? 3 : r[2].length ? 2 : 1, r[0], px, py + dot + 11]); });
      }
      const dots = (a, fill, stroke, r) => { x.beginPath(); for (const [px, py] of a) { x.moveTo(px + r, py); x.arc(px, py, r, 0, TAU); } if (fill) { x.fillStyle = fill; x.fill(); } x.strokeStyle = stroke; x.stroke(); };
      dots(plain, k.bg, k.dot, dot * .8); dots(bad, k.mute, k.mute, dot * .8); dots(hot, k.brand, k.deep, dot * 1.15);
    }
    if (!deep) { x.beginPath(); const r = Math.max(Math.min(3.5, s * 5), 2, s * .5); for (const m of this.marks) { x.moveTo(X(m.x) + r, Y(m.y)); x.arc(X(m.x), Y(m.y), r, 0, TAU); } x.fillStyle = k.brand; x.fill(); x.strokeStyle = k.deep; x.stroke(); }
    const sel = this.sel; let me = null;
    if (sel?.file) { const f = sel.file, [dx, dy] = spot(sel.k); me = { x: f.x + dx, y: f.y + dy }; x.strokeStyle = k.ink; x.beginPath(); for (const c of sel.from) wire(c, me); x.stroke(); x.beginPath(); for (const c of sel.from) arc(c, c.r * s + 1); const r = Math.max(8, s * .55); arc(me, r); x.stroke(); }
    if (this.hover?.file && this.hover.file !== sel?.file) { x.strokeStyle = k.ink; x.beginPath(); arc(this.hover.file, this.hover.file.r * s); x.stroke(); }
    this.labels(words, me, X, Y, near);
  }
  labels(words, me, X, Y, near) {
    const { x, s, w, h, k } = this, used = [[0, 0, 0, 0]]; x.textAlign = "center"; x.textBaseline = "middle"; x.lineJoin = "round";
    const put = (t, px, py, size, font, color, halo = 4) => { x.font = font; const m = x.measureText(t).width / 2 + 3, b = [px - m, py - size * .55, px + m, py + size * .55]; if (b[0] < 2 || b[2] > w - 2 || b[1] < 36 || b[3] > h - 34 || used.some(u => b[0] < u[2] && b[2] > u[0] && b[1] < u[3] && b[3] > u[1])) return; used.push(b); x.strokeStyle = k.bg; x.lineWidth = halo; x.strokeText(t, px, py); x.lineWidth = 1; x.fillStyle = color; x.fillText(t, px, py); };
    if (me) put(this.sel.name, X(me.x), Y(me.y) - Math.max(18, s * .55 + 12), 14, `600 14px ${k.mono}`, k.ink);
    const hot = this.hover?.sub; if (hot != null) this.sublabel(this.subs[hot], put, X, Y, true);
    for (const o of this.subs) if (o.i !== hot) this.sublabel(o, put, X, Y);
    if (s > 3) for (const f of near) { const r = f.r * s; if (r > 24 && r < 700) put(f.base, X(f.x), Math.max(48, Y(f.y) - r - 9), 13, `500 13px ${k.mono}`, k.ink); }
    for (const [rank, t, px, py] of words.sort((a, b) => b[0] - a[0])) { if (t !== this.sel?.name && t.length * 7.2 <= s * (rank === 3 ? 7 : 2.3)) put(t, px, py, 12, `400 12px ${k.mono}`, k.mute, 3); }
  }
  sublabel(o, put, X, Y, force) { const r = o.r * this.s, z = Math.round(Math.min(56, Math.max(13, r * .36))); if ((r < 17 && !force) || r > Math.max(this.w, this.h) * .42) return; put(o.name.toUpperCase(), X(o.x), r > 170 ? Y(o.y) - r - 14 : Y(o.y), z, `800 ${z}px ${this.k.display}`, this.k.ink, z > 24 ? 6 : 4); }
  hit(px, py) {
    const wx = (px - this.tx) / this.s, wy = (py - this.ty) / this.s, near = (o, r) => Math.hypot(o.x - wx, o.y - wy) <= r;
    if (this.s <= 6) { let best = null, bd = 9 / this.s; for (const m of this.marks) { const q = Math.hypot(m.x - wx, m.y - wy); if (q < bd) { bd = q; best = m; } } if (best) { const f = this.files[best.file]; return { fn: [best.name, f.path, best.line], title: best.name, note: best.note, sub: f.s, file: f }; } }
    const sub = this.subs.find(o => near(o, o.r)); if (!sub) return null; const f = sub.files.find(o => near(o, o.r));
    if (f && this.s > 6) { const rows = this.rows.get(f.path); if (rows) { let bi = -1, bd = .62; rows.forEach((_, i) => { const [dx, dy] = spot(i), q = Math.hypot(f.x + dx - wx, f.y + dy - wy); if (q < bd) { bd = q; bi = i; } }); if (bi >= 0) { const r = rows[bi]; return { fn: [r[0], f.path, r[1]], title: r[0], note: [r[4] && "resembles a past bug", r[2].length > 0 && `${r[2].length} dangerous call${r[2].length === 1 ? "" : "s"}`, r[3] > 0 && `called by ${num(r[3])}`, `line ${r[1]}`].filter(Boolean).join(", "), sub: sub.i, file: f }; } } }
    if (f && (this.s > 2.2 || f.r * this.s > 9)) return { title: f.base, note: `${sub.name}, ${num(f.n)} function${f.n === 1 ? "" : "s"}${this.tinted() && f.hit ? `, ${num(f.hit)} make a dangerous call` : ""}`, sub: sub.i, file: f };
    return { title: sub.name, note: `${num(sub.n)} functions, ${num(sub.files.length)} file${sub.files.length === 1 ? "" : "s"}`, sub: sub.i };
  }
  input() {
    const c = this.c, P = new Map(); let moved = 0, gap = 0; const at = e => { const b = c.getBoundingClientRect(); return [e.clientX - b.left, e.clientY - b.top]; };
    const over = t => { const a = this.hover; this.hover = t; c.classList.toggle("hit", !!t); if (a?.sub !== t?.sub || a?.file !== t?.file) this.draw(); };
    c.addEventListener("wheel", e => { e.preventDefault(); this.on.tip(null); this.zoom(Math.exp(-e.deltaY * (e.deltaMode ? .05 : e.ctrlKey ? .01 : .0016)), ...at(e)); }, { passive: false });
    c.addEventListener("pointerdown", e => { cancelAnimationFrame(this.anim); c.setPointerCapture(e.pointerId); P.set(e.pointerId, at(e)); if (P.size === 1) moved = 0; gap = 0; });
    c.addEventListener("pointermove", e => {
      const p = at(e), o = P.get(e.pointerId); if (!o) { if (e.pointerType === "mouse") { const t = this.hit(...p); over(t); this.on.tip(t, ...p); } return; }
      P.set(e.pointerId, p); moved += Math.hypot(p[0] - o[0], p[1] - o[1]); if (moved < 5) return; this.on.tip(null); c.classList.add("drag"); this.fitted = false;
      if (P.size === 1) { this.tx += p[0] - o[0]; this.ty += p[1] - o[1]; this.draw(); } else { const [a, b] = [...P.values()], g = Math.hypot(a[0] - b[0], a[1] - b[1]); if (gap) this.zoom(g / gap, (a[0] + b[0]) / 2, (a[1] + b[1]) / 2); gap = g; }
    });
    const up = e => { if (!P.delete(e.pointerId)) return; gap = 0; c.classList.remove("drag"); if (e.type === "pointerup" && moved < 5 && !P.size) { const t = this.hit(...at(e)); this.on.tip(null); if (t) this.on.pick(t.fn ? { fn: t.fn } : t.file ? { file: t.file.path } : { dir: this.subs[t.sub].name }); } };
    c.addEventListener("pointerup", up); c.addEventListener("pointercancel", up); c.addEventListener("pointerleave", () => { if (!P.size) { over(null); this.on.tip(null); } });
    c.addEventListener("keydown", e => { const m = { ArrowLeft: [60, 0], ArrowRight: [-60, 0], ArrowUp: [0, 60], ArrowDown: [0, -60] }[e.key]; if (m) { this.fitted = false; this.tx += m[0]; this.ty += m[1]; this.draw(); } else if (e.key === "+" || e.key === "=") this.zoom(1.4); else if (e.key === "-") this.zoom(1 / 1.4); else if (e.key === "0") this.fit(); else return; e.preventDefault(); });
  }
}
