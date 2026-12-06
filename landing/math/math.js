/* Declaration graph. Layer 0 is Quot.sound, propext, Classical.choice.
   Columns are subjects. The selected branch is one path of named declarations. */
(function () {
  "use strict";
  var canvas = document.getElementById("mh-graph");
  var labelLayer = document.getElementById("mh-labels");
  var panel = document.getElementById("mh-panel");
  var hitsEl = document.getElementById("mh-hits");
  var fallback = document.getElementById("mh-fallback");
  var flatList = document.getElementById("mh-flat");
  if (!canvas) return;

  var scriptSrc = document.currentScript && document.currentScript.src;
  function asset(name) { return scriptSrc ? new URL(name, scriptSrc).href : name; }
  var graph, entries = {}, snippets = {}, envById = {}, concepts = [], byId = {}, axioms = [];
  var entryList = [], mscNames = {}, auditDoc = null, dateDoc = null, canonDoc = null, literatureDoc = null, ground = null;
  var SEGMENTS = [
    { id: "ant", label: "Antiquity", y0: -800, y1: 500 },
    { id: "mr", label: "500–1600", y0: 500, y1: 1600, gap: 10 },
    { id: "e17", label: "1600–1750", y0: 1600, y1: 1750 },
    { id: "e18", label: "1750–1850", y0: 1750, y1: 1850 },
    { id: "e19a", label: "1850–1900", y0: 1850, y1: 1900 },
    { id: "d1900", label: "1900–1930", y0: 1900, y1: 1930 },
    { id: "d1930", label: "1930–1960", y0: 1930, y1: 1960 },
    { id: "d1960", label: "1960–1980", y0: 1960, y1: 1980 },
    { id: "d1980", label: "1980–2000", y0: 1980, y1: 2000 },
    { id: "y2000", label: "2000–2015", y0: 2000, y1: 2015 },
    { id: "y2015", label: "2015–2026", y0: 2015, y1: 2026 },
    { id: "undated", label: "Undated", gap: 22 }
  ];
  function segmentFor(year) {
    if (year == null || year > 2026) return SEGMENTS[SEGMENTS.length - 1];
    for (var i = 0; i < SEGMENTS.length - 1; i++) {
      if (year <= SEGMENTS[i].y1) return SEGMENTS[i];
    }
    return SEGMENTS[SEGMENTS.length - 1];
  }
  function xInSegment(seg, year) {
    if (!seg || seg.gap || year == null) return (seg.x0 + seg.x1) / 2;
    var a = seg.id === "ant" ? -800 : seg.y0;
    var span = seg.y1 - a || 1;
    var t = (year - a) / span;
    if (t < 0) t = 0;
    if (t > 1) t = 1;
    return seg.x0 + t * (seg.x1 - seg.x0);
  }
  function jitter(id) {
    var h = 2166136261;
    for (var i = 0; i < id.length; i++) h = Math.imul(h ^ id.charCodeAt(i), 16777619);
    h = h >>> 0;
    return [(h % 100) / 100 - 0.5, ((h >>> 8) % 100) / 100 - 0.5];
  }
  var viewMode = "landscape", historyOnly = false;
  var DOMAINS = [
    { id: "logic", label: "Logic" },
    { id: "alg", label: "Algebra" },
    { id: "nt", label: "Number theory" },
    { id: "geom", label: "Geometry" },
    { id: "top", label: "Topology" },
    { id: "an", label: "Analysis" },
    { id: "comb", label: "Combinatorics" },
    { id: "app", label: "Applied" },
    { id: "none", label: "Unclassified" }
  ];
  var KIND_LANES = [
    { id: "theorem", label: "Theorem" },
    { id: "conjecture", label: "Conjecture" },
    { id: "problem", label: "Problem" },
    { id: "topic", label: "Topic" }
  ];
  function domainIndex(msc) {
    if (!msc) return 8;
    var n = parseInt(msc2(msc), 10);
    if (isNaN(n)) return 8;
    if (n <= 3) return 0;
    if (n >= 6 && n <= 22 && n !== 11 && n !== 14) return 1;
    if (n === 11) return 2;
    if (n === 14 || (n >= 51 && n <= 53)) return 3;
    if (n >= 54 && n <= 58) return 4;
    if (n >= 26 && n <= 49) return 5;
    if (n === 5 || n === 60 || n === 62) return 6;
    if (n >= 65) return 7;
    return 8;
  }
  function kindIndex(kind) {
    for (var i = 0; i < KIND_LANES.length; i++) if (KIND_LANES[i].id === kind) return i;
    return 3;
  }
  function viewFromUrl() {
    var v = (new URLSearchParams(location.search).get("view") || "").toLowerCase();
    if (v === "radial" || v === "2") return "radial";
    if (v === "history") return "history";
    return "landscape";
  }
  function activeViewName() {
    if (viewMode === "radial") return "radial";
    if (historyOnly) return "history";
    return "landscape";
  }
  function inView(c) {
    if (viewMode === "landscape" && historyOnly && c.year == null) return false;
    return true;
  }
  var gl, prog, posBuf, rgbBuf, metaBuf, edgeBuf;
  var hoverId = null;
  var cam = { yaw: 0.15, pitch: 0.45, dist: 42, tx: 20, ty: 6, tz: 0 };
  var homeCam = null, targetCam = null;
  var plain = null, plainT = 0, wantPlain = 0, walkOn = false, frames = 0, dirty = true, raf = 0, lastAudit = [];
  var reduced = false;
  try { reduced = matchMedia("(prefers-reduced-motion: reduce)").matches; } catch (e) {}
  var PAPER = "#EDE9DF";
  function paintPaper() {
    var root = document.documentElement;
    if (root.getAttribute("data-theme") === "night") {
      if (document.body) document.body.style.backgroundColor = "";
      return;
    }
    root.style.setProperty("--paper-bg", PAPER);
    root.style.setProperty("--z-bg", PAPER);
    if (document.body) document.body.style.backgroundColor = PAPER;
  }
  var paperRaf = 0;
  window.addEventListener("scroll", function () {
    if (paperRaf) return;
    paperRaf = requestAnimationFrame(function () { paperRaf = 0; paintPaper(); });
  }, { passive: true });
  paintPaper();
  new MutationObserver(paintPaper).observe(document.documentElement, { attributes: true, attributeFilter: ["data-theme"] });

  function hex(h) {
    return [parseInt(h.slice(1, 3), 16) / 255, parseInt(h.slice(3, 5), 16) / 255, parseInt(h.slice(5, 7), 16) / 255];
  }
  function css(name, night, day) {
    var raw = getComputedStyle(document.documentElement).getPropertyValue(name).trim();
    var m = /^#([0-9a-f]{6})$/i.exec(raw);
    return hex(m ? "#" + m[1] : (document.documentElement.getAttribute("data-theme") === "day" ? day : night));
  }
  function nightTheme() { return document.documentElement.getAttribute("data-theme") !== "day"; }
  function palette() {
    if (nightTheme()) return {
      bg: hex("#070A12"), ink: hex("#E8EEF7"), mute: hex("#94A3B8"), faint: hex("#334155"),
      proved: hex("#2DD4BF"), core: hex("#0B5B55"), sorry: hex("#F59E0B"), gap: hex("#F43F5E"), axiom: hex("#FDE68A"), paper: hex("#FFFFFF"), stone: hex("#8C867C")
    };
    return {
      bg: hex(PAPER), ink: hex("#141413"), mute: hex("#4A4843"), faint: hex("#D4D1C7"),
      proved: hex("#0F766E"), core: hex("#0B5B55"), sorry: hex("#B45309"), gap: hex("#991B1B"), axiom: hex("#6B4400"), paper: hex(PAPER), stone: hex("#8C867C")
    };
  }
  function statusPhrase(c) {
    if (!c) return "";
    if (c.status === "missing") return "Missing gap";
    if (c.status === "partly") return "Partly formalized";
    if (c.status === "statement-only") return c.sorry ? "Statement only, uses sorryAx" : "Statement only";
    if (c.status === "formalized" && c.sorry) return "Formalized, uses sorryAx";
    if (c.status === "formalized") return "Proved in Lean";
    return c.status || "";
  }
  function statusClass(c) {
    if (c.status === "missing") return "gap";
    if (c.status === "formalized" && !c.sorry) return "proved";
    return "sorry";
  }
  function nodeRgb(c, colors) {
    if (c.status === "missing") return colors.gap;
    if (c.status === "statement-only" || c.status === "partly") return colors.sorry;
    if (c.status === "formalized" && !c.sorry) return colors.core || colors.proved;
    if (c.status === "formalized") return colors.proved;
    return colors.mute;
  }
  function ruinScale(c) {
    if (!c || c.axiom) return 1;
    if (c.status === "missing") return 0.04;
    if (c.status === "statement-only" || c.status === "partly") return 0.42;
    return 1;
  }
  function mul(a, b) {
    var o = new Float32Array(16);
    for (var c = 0; c < 4; c++) for (var r = 0; r < 4; r++)
      o[c * 4 + r] = a[r] * b[c * 4] + a[4 + r] * b[c * 4 + 1] + a[8 + r] * b[c * 4 + 2] + a[12 + r] * b[c * 4 + 3];
    return o;
  }
  function perspective(fovy, aspect, near, far) {
    var f = 1 / Math.tan(fovy / 2), nf = 1 / (near - far);
    return new Float32Array([f / aspect, 0, 0, 0, 0, f, 0, 0, 0, 0, (far + near) * nf, -1, 0, 0, 2 * far * near * nf, 0]);
  }
  function lookAt(eye, center, up) {
    var zx = eye[0] - center[0], zy = eye[1] - center[1], zz = eye[2] - center[2];
    var zl = Math.hypot(zx, zy, zz) || 1; zx /= zl; zy /= zl; zz /= zl;
    var xx = up[1] * zz - up[2] * zy, xy = up[2] * zx - up[0] * zz, xz = up[0] * zy - up[1] * zx;
    var xl = Math.hypot(xx, xy, xz) || 1; xx /= xl; xy /= xl; xz /= xl;
    var yx = zy * xz - zz * xy, yy = zz * xx - zx * xz, yz = zx * xy - zy * xx;
    return new Float32Array([
      xx, yx, zx, 0, xy, yy, zy, 0, xz, yz, zz, 0,
      -(xx * eye[0] + xy * eye[1] + xz * eye[2]),
      -(yx * eye[0] + yy * eye[1] + yz * eye[2]),
      -(zx * eye[0] + zy * eye[1] + zz * eye[2]), 1
    ]);
  }
  function invert4(a) {
    var o = new Float32Array(16);
    var a00 = a[0], a01 = a[1], a02 = a[2], a03 = a[3], a10 = a[4], a11 = a[5], a12 = a[6], a13 = a[7];
    var a20 = a[8], a21 = a[9], a22 = a[10], a23 = a[11], a30 = a[12], a31 = a[13], a32 = a[14], a33 = a[15];
    var b00 = a00 * a11 - a01 * a10, b01 = a00 * a12 - a02 * a10, b02 = a00 * a13 - a03 * a10;
    var b03 = a01 * a12 - a02 * a11, b04 = a01 * a13 - a03 * a11, b05 = a02 * a13 - a03 * a12;
    var b06 = a20 * a31 - a21 * a30, b07 = a20 * a32 - a22 * a30, b08 = a20 * a33 - a23 * a30;
    var b09 = a21 * a32 - a22 * a31, b10 = a21 * a33 - a23 * a31, b11 = a22 * a33 - a23 * a32;
    var det = b00 * b11 - b01 * b10 + b02 * b09 + b03 * b08 - b04 * b07 + b05 * b06;
    if (!det) return a;
    det = 1 / det;
    o[0] = (a11 * b11 - a12 * b10 + a13 * b09) * det; o[1] = (a02 * b10 - a01 * b11 - a03 * b09) * det;
    o[2] = (a31 * b05 - a32 * b04 + a33 * b03) * det; o[3] = (a22 * b04 - a21 * b05 - a23 * b03) * det;
    o[4] = (a12 * b08 - a10 * b11 - a13 * b07) * det; o[5] = (a00 * b11 - a02 * b08 + a03 * b07) * det;
    o[6] = (a32 * b02 - a30 * b05 - a33 * b01) * det; o[7] = (a20 * b05 - a22 * b02 + a23 * b01) * det;
    o[8] = (a10 * b10 - a11 * b08 + a13 * b06) * det; o[9] = (a01 * b08 - a00 * b10 - a03 * b06) * det;
    o[10] = (a30 * b04 - a31 * b02 + a33 * b00) * det; o[11] = (a21 * b02 - a20 * b04 - a23 * b00) * det;
    o[12] = (a11 * b07 - a10 * b09 - a12 * b06) * det; o[13] = (a00 * b09 - a01 * b07 + a02 * b06) * det;
    o[14] = (a31 * b01 - a30 * b03 - a32 * b00) * det; o[15] = (a20 * b03 - a21 * b01 + a22 * b00) * det;
    return o;
  }
  function eye() {
    var cp = Math.cos(cam.pitch), sp = Math.sin(cam.pitch);
    return [cam.tx + cam.dist * cp * Math.sin(cam.yaw), cam.ty + cam.dist * sp, cam.tz + cam.dist * cp * Math.cos(cam.yaw)];
  }
  function mvpOf() {
    var e = eye();
    var aspect = canvas.width / Math.max(1, canvas.height);
    return mul(perspective(0.75, aspect, 0.05, 500), lookAt(e, [cam.tx, cam.ty, cam.tz], [0, 1, 0]));
  }

  function filters() {
    var st = document.getElementById("mh-status").value;
    var kind = document.getElementById("mh-kind").value;
    var msc = document.getElementById("mh-msc").value;
    var d0 = +document.getElementById("mh-d0").value;
    var d1 = +document.getElementById("mh-d1").value;
    if (d0 > d1) { var t = d0; d0 = d1; d1 = t; }
    return { st: st, kind: kind, msc: msc, d0: d0, d1: d1, full: d0 === 0 && d1 === +document.getElementById("mh-d1").max };
  }
  function passes(c, f) {
    if (c.axiom) return true;
    if (f.st === "gap" && c.status === "formalized") return false;
    if (f.st && f.st !== "gap" && c.status !== f.st) return false;
    if (f.kind && c.kind !== f.kind) return false;
    if (f.msc && msc2(c.msc) !== msc2(f.msc)) return false;
    if (c.unknown) return f.full;
    return c.depth >= f.d0 && c.depth <= f.d1;
  }
  function isGap(c) { return !c.axiom && c.status !== "formalized"; }
  function msc2(code) {
    code = String(code || "");
    if (code.length === 1) code = "0" + code;
    return code.slice(0, 2);
  }
  function goStage() { /* Stat filters stay put. Search results call frameStage. */ }
  function frameStage() {
    var stage = document.getElementById("stage");
    if (!stage) return;
    var rect = stage.getBoundingClientRect();
    if (rect.top < 4 || rect.bottom > window.innerHeight - 4) {
      window.scrollTo({ top: Math.max(0, window.scrollY + rect.top - 8), behavior: "smooth" });
    }
  }
  function setStatus(v) {
    var st = document.getElementById("mh-status");
    var ms = document.getElementById("mh-msc");
    st.value = v || "";
    ms.value = "";
    st.dispatchEvent(new Event("input"));
    syncFilterBadge();
    var q = document.getElementById("mh-q");
    if (q) search(q.value);
  }
  function syncFilterBadge() {
    var el = document.getElementById("mh-filter");
    if (!el) return;
    var v = document.getElementById("mh-status") ? document.getElementById("mh-status").value : "";
    var names = {
      formalized: "Formalized",
      "statement-only": "Statement only",
      missing: "Missing",
      partly: "Partly formalized",
      gap: "Gaps"
    };
    el.textContent = "";
    if (!v || !names[v]) { el.hidden = true; return; }
    el.hidden = false;
    el.appendChild(document.createTextNode("Filtered: " + names[v] + " "));
    var x = document.createElement("button");
    x.type = "button";
    x.setAttribute("aria-label", "Clear filter");
    x.textContent = "×";
    x.addEventListener("click", function () { setStatus(""); });
    el.appendChild(x);
  }
  function setMsc(code) {
    var st = document.getElementById("mh-status");
    var ms = document.getElementById("mh-msc");
    st.value = "";
    ms.value = code;
    st.dispatchEvent(new Event("input"));
    goStage();
  }

  function el(tag, text) {
    var n = document.createElement(tag);
    if (text != null) n.textContent = text;
    return n;
  }
  function safeUrl(value) {
    try { var u = new URL(value, location.origin); if (u.protocol === "https:" || u.protocol === "http:") return u.href; }
    catch (e) {}
    return "";
  }

  function fillPrompt(c) {
    var pre = document.getElementById("xm-prompt");
    var lab = document.getElementById("xm-prompt-for");
    if (!pre || !c) return;
    var msc = c.msc ? msc2(c.msc) : "";
    if (lab) lab.textContent = "Prompt for: " + c.title;
    var head = "Name: " + c.title + "\nId: " + c.id + "\nMSC: " + (msc || "none recorded") + "\nStatus: " + statusPhrase(c) + "\n\n";
    if (c.status === "missing" || c.status === "statement-only" || c.status === "partly") {
      pre.textContent = "Help formalize this Xerj Math gap (math.xerj.org).\n\n" + head
        + "1. Write a Lean 4 statement and proof of this result against current Mathlib, using definitions Mathlib already has. Do not use sorry. Do not add axioms beyond the standard Lean kernel axioms.\n"
        + "2. Check it with lake build.\n"
        + "3. Bring back the statement, the proof, the declaration name, and the check. Do not open a pull request to Mathlib.";
    } else {
      pre.textContent = "Explore or extend this proved Xerj Math concept (math.xerj.org).\n\n" + head
        + "This concept is already proved in Lean. Do not treat it as an open gap.\n"
        + "1. Read the declaration and the constants it depends on.\n"
        + "2. Suggest one neighboring statement that is still missing or only stated.\n"
        + "3. If you draft Lean, do not use sorry and do not add axioms beyond the standard Lean kernel axioms.";
    }
  }

  function highlight(code) {
    var pre = document.createElement("pre");
    pre.className = "xm-code";
    var re = /(--[^\n]*)|(\/-(?:[\s\S]*?)-\/)|(@[A-Za-z0-9_.]+)|(\b(?:theorem|lemma|def|abbrev|instance|axiom|structure|class|inductive|where|by|have|let|fun|forall|noncomputable|sorryAx|sorry)\b)|([^]+?)/g;
    var m, last = 0, s = code || "";
    re.lastIndex = 0;
    while ((m = re.exec(s))) {
      if (m.index > last) pre.appendChild(document.createTextNode(s.slice(last, m.index)));
      var span = document.createElement("span");
      var bit = m[0];
      if (m[1] || m[2]) span.className = "xm-cmt";
      else if (m[3]) span.className = "xm-attr";
      else if (m[4]) span.className = (bit === "sorry" || bit === "sorryAx") ? "xm-sorry" : "xm-kw";
      span.textContent = bit;
      if (span.className) pre.appendChild(span);
      else pre.appendChild(document.createTextNode(bit));
      last = m.index + bit.length;
      if (m[0].length === 0) break;
    }
    if (last < s.length) pre.appendChild(document.createTextNode(s.slice(last)));
    return pre;
  }
  function hideTip() {
    hoverId = null;
    var tip = document.getElementById("mh-tip");
    if (tip) tip.hidden = true;
  }
  function showBranch(pillar) {
    plain = null; wantPlain = 0; walkOn = false; hideTip();
    panel.hidden = false;
    panel.textContent = "";
    var head = document.createElement("div");
    head.className = "xm-panel-head";
    var close = el("button", "×");
    close.type = "button";
    close.className = "xm-close";
    close.setAttribute("aria-label", "Close");
    close.addEventListener("click", function () { hideTip(); clearSelection(); });
    head.appendChild(close);
    panel.appendChild(head);
    panel.appendChild(el("h2", pillar.code + " " + pillar.name));
    panel.appendChild(el("p", (pillar.documents || 0).toLocaleString("en-US") + " zbMATH Open documents. A paper can carry more than one MSC code, so this count is not a share of the catalog total."));
    var counts = { formalized: 0, "statement-only": 0, missing: 0, partly: 0 };
    var list = [];
    concepts.forEach(function (c) {
      if (msc2(c.msc) !== pillar.code) return;
      if (counts[c.status] != null) counts[c.status]++;
      list.push(c);
    });
    var tracked = list.length;
    panel.appendChild(el("p", tracked
      ? tracked.toLocaleString("en-US") + " tracked. Formalized " + counts.formalized.toLocaleString("en-US")
        + ". Statement only " + counts["statement-only"].toLocaleString("en-US")
        + ". Missing " + counts.missing.toLocaleString("en-US") + "."
      : "0 tracked in Lean."));
    list.sort(function (a, b) { return String(a.title).localeCompare(String(b.title)); });
    if (list.length) {
      var ul = el("ul");
      list.forEach(function (c) {
        var b = el("button", c.title + " · " + statusPhrase(c));
        b.type = "button";
        b.addEventListener("click", function () { select(c.id, false); });
        var li = el("li"); li.appendChild(b); ul.appendChild(li);
      });
      panel.appendChild(ul);
    }
    dirty = true; schedule();
  }
  function showPanel(c) {
    var entry = entries[c.id] || {};
    var snip = snippets[c.id];
    panel.hidden = false;
    var stage = document.getElementById("stage");
    if (stage) stage.classList.add("has-panel");
    panel.textContent = "";
    var head = document.createElement("div");
    head.className = "xm-panel-head";
    var close = el("button", "×");
    close.type = "button";
    close.className = "xm-close";
    close.setAttribute("aria-label", "Close");
    close.addEventListener("click", function () { hideTip(); clearSelection(); });
    head.appendChild(close);
    panel.appendChild(head);
    var idLine = el("p", c.id + (c.msc ? "  ·  MSC " + msc2(c.msc) : "") + (c.area ? "  ·  " + c.area : ""));
    idLine.className = "xm-id";
    panel.appendChild(idLine);
    panel.appendChild(el("h2", c.title));
    var pills = document.createElement("div");
    pills.className = "xm-pills";
    var pill = el("span", statusPhrase(c));
    pill.className = "xm-pill " + statusClass(c);
    pills.appendChild(pill);
    if (c.kind) pills.appendChild(Object.assign(el("span", c.kind), { className: "xm-pill" }));
    pills.appendChild(Object.assign(el("span", "depth " + c.depth), { className: "xm-pill" }));
    panel.appendChild(pills);
    panel.appendChild(el("p", c.year != null ? (c.year < 0 ? Math.abs(c.year) + " BCE" : String(c.year)) : "Undated"));
    if (c.unknown) panel.appendChild(el("p", "Dependency unknown. No located declaration reaches propext, Classical.choice, or Quot.sound. The point stays in its branch lane."));
    var kernels = (c.axioms && c.axioms.length) ? c.axioms : (c.spine || []).filter(function (s) { return s.axiom; }).map(function (s) { return s.name; });
    if (kernels.length) {
      panel.appendChild(el("h3", "Kernel axioms"));
      var kp = document.createElement("div");
      kp.className = "xm-pills";
      kernels.forEach(function (name) {
        var b = el("span", name);
        b.className = "xm-pill axiom";
        kp.appendChild(b);
      });
      panel.appendChild(kp);
    }
    if (c.elaborated && c.spine && c.spine.length) {
      panel.appendChild(el("h3", "Kernel walk"));
      if (walkOn) {
        var back = el("button", "← Back to landscape");
        back.type = "button";
        back.className = "xm-walk";
        back.addEventListener("click", exitWalk);
        panel.appendChild(back);
      } else {
        var walk = el("button", "View proof walk in 3D");
        walk.type = "button";
        walk.className = "xm-walk";
        walk.addEventListener("click", enterWalk);
        panel.appendChild(walk);
      }
      var det = document.createElement("details");
      if (walkOn) det.open = true;
      var sum = document.createElement("summary");
      sum.textContent = "Proof walk";
      det.appendChild(sum);
      var ol = el("ol");
      displayRungs(c).forEach(function (s) {
        var li = el("li", s.label);
        if (s.axiom) li.className = "axiom";
        ol.appendChild(li);
      });
      det.appendChild(ol);
      panel.appendChild(det);
      if (c.typeSignature) {
        panel.appendChild(el("h3", "Type"));
        panel.appendChild(highlight(c.typeSignature));
      }
    } else {
      panel.appendChild(el("p", "No olean record for this concept. It is not on the elaborated graph."));
    }
    panel.appendChild(el("h3", "Declaration"));
    if (snip && snip.code) {
      panel.appendChild(el("p", snip.origin + "  " + snip.path + ":" + snip.line));
      panel.appendChild(highlight(snip.code));
    } else panel.appendChild(el("p", "Source was not found for this entry at the pinned commits."));
    panel.appendChild(el("h3", "Direct dependencies"));
    var down = el("ul");
    (c.dependsOn || []).forEach(function (d) {
      down.appendChild(el("li", (d.kind ? d.kind + "  " : "") + d.name));
    });
    if (!c.dependsOn || !c.dependsOn.length) down.appendChild(el("li", "No direct dependency was recorded for this declaration."));
    panel.appendChild(down);
    panel.appendChild(el("h3", "What depends on it"));
    var up = el("ul");
    (c.usedBy || []).forEach(function (u) {
      if (u.id && byId[u.id]) {
        var b = el("button", byId[u.id].title);
        b.type = "button";
        b.addEventListener("click", function () { select(u.id, true); });
        var li = el("li"); li.appendChild(b); up.appendChild(li);
      } else if (u.name) up.appendChild(el("li", u.name));
    });
    if (!up.childNodes.length) up.appendChild(el("li", "No other indexed declaration names this one."));
    panel.appendChild(up);
    if (entry.links && entry.links.length) {
      panel.appendChild(el("h3", "Literature"));
      var ul = el("ul");
      entry.links.forEach(function (link) {
        var href = safeUrl(link.url); if (!href) return;
        var a = el("a", link.label || href); a.href = href; a.rel = "external";
        var li = el("li"); li.appendChild(a); ul.appendChild(li);
      });
      panel.appendChild(ul);
    }
    if (entry.authors && entry.authors.length) {
      panel.appendChild(el("h3", "Authors, as the source wrote them"));
      panel.appendChild(el("p", entry.authors.join("; ")));
    }
    fillPrompt(c);
    if (flatList) {
      flatList.textContent = "";
      displayRungs(c).forEach(function (s) { flatList.appendChild(el("li", s.label)); });
    }
    if (fallback) fallback.hidden = !!gl;
  }

  function enterWalk() {
    if (!plain || !(plain.spine && plain.spine.length)) return;
    walkOn = true;
    wantPlain = 1;
    if (reduced) plainT = 1;
    var top = (displayRungs(plain).length || 1) * 1.55;
    targetCam = { yaw: 0.05, pitch: 0.05, dist: Math.max(16, top * 1.15), tx: -2.2, ty: top * 0.46, tz: 0 };
    showPanel(plain);
    dirty = true; schedule();
  }
  function exitWalk() {
    walkOn = false;
    wantPlain = 0;
    if (reduced) plainT = 0;
    if (homeCam) targetCam = { yaw: homeCam.yaw, pitch: homeCam.pitch, dist: homeCam.dist, tx: homeCam.tx, ty: homeCam.ty, tz: homeCam.tz };
    if (plain) showPanel(plain);
    dirty = true; schedule();
  }
  function select(id, fly) {
    var c = byId[id]; if (!c) return;
    walkOn = false;
    plain = c; wantPlain = 0;
    if (reduced) plainT = 0;
    hideTip();
    showPanel(c);
    fillPrompt(c);
    location.hash = encodeURIComponent(id);
    dirty = true; schedule();
    if (fly) frameStage();
  }
  function clearSelection() {
    plain = null; wantPlain = 0; walkOn = false;
    if (reduced) plainT = 0;
    hideTip();
    if (homeCam) targetCam = { yaw: homeCam.yaw, pitch: homeCam.pitch, dist: homeCam.dist, tx: homeCam.tx, ty: homeCam.ty, tz: homeCam.tz };
    panel.hidden = true; panel.textContent = "";
    var stage = document.getElementById("stage");
    if (stage) stage.classList.remove("has-panel");
    if (location.hash) history.replaceState(null, "", location.pathname + location.search);
    dirty = true; schedule();
  }

  var bm25Docs = null;
  function tokensOf(s) {
    return (s || "").toLowerCase().split(/[^a-z0-9]+/).filter(function (t) { return t.length > 1; });
  }
  function buildIndex() {
    var df = {};
    var docs = concepts.map(function (c) {
      var e = entries[c.id] || {};
      var blob = [
        c.title, c.id, c.status, c.kind, c.area, c.msc,
        (e.names || []).join(" "),
        (e.lean_declarations || []).join(" "),
        (e.statement_declarations || []).join(" "),
        (e.msc || []).join(" "),
        e.summary || "", e.type_signature || c.typeSignature || "",
        e.lean_module || "", (e.kernel_axioms || c.axioms || []).join(" ")
      ].join("\n");
      var tf = {};
      var toks = tokensOf(blob);
      toks.forEach(function (t) { tf[t] = (tf[t] || 0) + 1; });
      Object.keys(tf).forEach(function (t) { df[t] = (df[t] || 0) + 1; });
      return { id: c.id, tf: tf, len: toks.length || 1 };
    });
    var avg = 0;
    docs.forEach(function (d) { avg += d.len; });
    avg = avg / (docs.length || 1);
    bm25Docs = { docs: docs, df: df, avg: avg, n: docs.length };
  }
  function statusFilterValue() {
    var st = document.getElementById("mh-status");
    return st ? st.value : "";
  }
  function matchesStatus(c) {
    var st = statusFilterValue();
    if (!st) return true;
    if (st === "gap") return c.status !== "formalized";
    return c.status === st;
  }
  function humanTitle(title) {
    return /\s/.test(title || "") || (title || "").indexOf("'") >= 0 || (title || "").indexOf("’") >= 0;
  }
  function noteEmpty(becauseFilter) {
    hitsEl.hidden = false;
    var li = el("li");
    if (becauseFilter) {
      var b = el("button", "No concepts match that filter — Clear filter");
      b.type = "button";
      b.addEventListener("click", function () { setStatus(""); });
      li.appendChild(b);
    } else li.textContent = "No concept matches.";
    hitsEl.appendChild(li);
  }
  function hitButton(c) {
    var b3 = document.createElement("button");
    b3.type = "button";
    var name = document.createElement("b");
    name.textContent = c.title;
    var meta = document.createElement("span");
    meta.textContent = statusPhrase(c);
    b3.appendChild(name);
    b3.appendChild(meta);
    b3.addEventListener("click", function () { select(c.id, true); });
    return b3;
  }
  function showDefaultGaps() {
    if (!hitsEl) return;
    hitsEl.textContent = "";
    hitsEl.hidden = false;
    var gaps = [];
    concepts.forEach(function (c) {
      if (c.kind === "theorem" && c.status === "missing" && matchesStatus(c)) gaps.push(c);
    });
    if (!gaps.length) { noteEmpty(!!statusFilterValue()); return; }
    gaps.sort(function (a, b) {
      var aw = (entries[a.id] || {}).wikidata ? 1 : 0;
      var bw = (entries[b.id] || {}).wikidata ? 1 : 0;
      if (aw !== bw) return bw - aw;
      return String(a.title || "").localeCompare(String(b.title || ""));
    });
    gaps.slice(0, 6).forEach(function (c) {
      var li = el("li"); li.appendChild(hitButton(c)); hitsEl.appendChild(li);
    });
  }
  function search(q) {
    hitsEl.textContent = "";
    q = (q || "").trim().toLowerCase();
    if (!q) { showDefaultGaps(); return; }
    if (!bm25Docs) buildIndex();
    var qs = tokensOf(q);
    if (!qs.length) { showDefaultGaps(); return; }
    var k1 = 1.2, b = 0.75, n = bm25Docs.n, avg = bm25Docs.avg;
    var scored = [];
    bm25Docs.docs.forEach(function (d) {
      var score = 0;
      for (var qi = 0; qi < qs.length; qi++) {
        if (!d.tf[qs[qi]]) return;
      }
      qs.forEach(function (t) {
        var f = d.tf[t] || 0;
        var df = bm25Docs.df[t] || 0;
        var idf = Math.log(1 + (n - df + 0.5) / (df + 0.5));
        score += idf * (f * (k1 + 1)) / (f + k1 * (1 - b + b * d.len / avg));
      });
      var concept = byId[d.id];
      if (!concept || !matchesStatus(concept)) return;
      var title = (concept.title || "").toLowerCase();
      if (title.indexOf(q) !== -1) score += humanTitle(concept.title) ? 28 : 4;
      if (score > 0) scored.push({ id: d.id, score: score });
    });
    scored.sort(function (a, b2) { return b2.score - a.score; });
    hitsEl.hidden = false;
    if (!scored.length) { noteEmpty(!!statusFilterValue()); return; }
    scored.slice(0, 8).forEach(function (hit) {
      var c = byId[hit.id];
      var li = el("li"); li.appendChild(hitButton(c)); hitsEl.appendChild(li);
    });
  }

  function compile(type, src) {
    var sh = gl.createShader(type);
    gl.shaderSource(sh, src); gl.compileShader(sh);
    if (!gl.getShaderParameter(sh, gl.COMPILE_STATUS)) throw new Error(gl.getShaderInfoLog(sh));
    return sh;
  }
  function program(vs, fs) {
    var p = gl.createProgram();
    gl.attachShader(p, compile(gl.VERTEX_SHADER, vs));
    gl.attachShader(p, compile(gl.FRAGMENT_SHADER, fs));
    gl.linkProgram(p);
    if (!gl.getProgramParameter(p, gl.LINK_STATUS)) throw new Error(gl.getProgramInfoLog(p));
    return p;
  }
  var PVS = "attribute vec3 aPos;attribute vec3 aRgb;attribute vec3 aMeta;uniform mat4 uMVP;uniform float uScale;varying vec3 vRgb;varying vec3 vMeta;void main(){gl_Position=uMVP*vec4(aPos,1.0);float size=8.0;if(aMeta.x>2.5)size=6.5;else if(aMeta.x>1.5)size=14.0;else if(aMeta.x>0.5)size=10.0;if(aMeta.z>0.5)size=size+7.0;gl_PointSize=size*uScale;vRgb=aRgb;vMeta=aMeta;}";
  var PFS = "precision mediump float;varying vec3 vRgb;varying vec3 vMeta;void main(){if(vMeta.y<0.0)discard;vec2 p=gl_PointCoord*2.0-1.0;float r=dot(p,p);float k=vMeta.x;if(k>0.5&&k<1.5){if(r>1.0||r<0.34)discard;}else if(k>2.5){if(r>1.0||r<0.46)discard;}else if(r>1.0)discard;float a=vMeta.y*smoothstep(1.0,0.55,r);vec3 col=vRgb;if(k>1.5&&k<2.5&&r<0.22)col=vec3(1.0);gl_FragColor=vec4(col,a);}";
  var LVS = "attribute vec3 aPos;attribute vec4 aCol;uniform mat4 uMVP;varying vec4 vCol;void main(){gl_Position=uMVP*vec4(aPos,1.0);vCol=aCol;}";
  var LFS = "precision mediump float;varying vec4 vCol;void main(){gl_FragColor=vCol;}";

  function initGL() {
    gl = canvas.getContext("webgl", { antialias: false, alpha: false });
    if (!gl) return false;
    prog = { p: program(PVS, PFS), l: program(LVS, LFS) };
    posBuf = gl.createBuffer(); rgbBuf = gl.createBuffer(); metaBuf = gl.createBuffer(); edgeBuf = gl.createBuffer();
    gl.enable(gl.BLEND); gl.blendFunc(gl.SRC_ALPHA, gl.ONE_MINUS_SRC_ALPHA);
    return true;
  }

  function plainRungs(spine) {
    var rungs = [], buf = [];
    function flush() {
      if (!buf.length) return;
      var extra = buf.filter(function (s) { return s.tier !== "init"; }).map(function (s) { return s.name; });
      rungs.push({
        label: extra.length ? "Init · " + extra.join(", ") : "Init",
        title: buf.map(function (s) { return s.name; }).join(", "),
        axiom: false,
        tier: "init"
      });
      buf = [];
    }
    (spine || []).forEach(function (s, i) {
      var bridge = !s.axiom && i !== (spine || []).length - 1 &&
        (s.tier === "init" || (s.tier === "subject" && s.name.indexOf(".") < 0 && s.name.length < 16));
      if (bridge) buf.push(s);
      else {
        flush();
        var short = s.name;
        if (short.length > 42) short = short.slice(0, 40) + "…";
        rungs.push({ label: (s.axiom ? "axiom  " : "") + short, title: s.name, axiom: !!s.axiom, tier: s.tier || "" });
      }
    });
    flush();
    return rungs;
  }
  function displayRungs(c) {
    if (!(c && c.elaborated && c.spine && c.spine.length)) {
      return [{ label: "no olean record", axiom: false, tier: "init" }];
    }
    return c.spine.map(function (s) {
      var short = s.name || "";
      if (short.indexOf("_private.") === 0) short = "private definition";
      if (short.length > 52) short = short.slice(0, 50) + "…";
      var kind = s.axiom ? "axiom" : (s.kind || "");
      return { label: kind ? kind + "  " + short : short, axiom: !!s.axiom, tier: s.axiom ? "axiom" : "subject" };
    });
  }
  var Y = 3.6;
  function nodePos(c) {
    var hy = (c.h != null ? c.h : c.y * Y);
    if (!c.overlay) hy *= ruinScale(c);
    if (!(plain && plainT > 0 && plain.id === c.id && displayRungs(c).length)) return [c.x, hy, c.z];
    var top = (displayRungs(c).length - 1) * 1.55;
    var t = plainT;
    return [c.x * (1 - t), hy * (1 - t) + top * t, c.z * (1 - t)];
  }

  function draw() {
    frames++;
    resize();
    var colors = palette();
    var f = filters();
    var pos = [], rgb = [], meta = [], edges = [], audit = [];
    function pushPoint(x, y, z, col, alpha, kind, emph) {
      pos.push(x, y, z);
      rgb.push(col[0], col[1], col[2]);
      meta.push(kind, alpha, emph ? 1 : 0);
    }
    function line(x1, y1, z1, x2, y2, z2, col, a) {
      edges.push(x1, y1, z1, col[0], col[1], col[2], a, x2, y2, z2, col[0], col[1], col[2], a);
    }
    var stone = colors.stone || colors.mute;
    (ground && ground.pillars || []).forEach(function (p) {
      line(p.x, 0, p.z, p.x, p.h, p.z, stone, 0.9);
      line(p.x + 0.28, 0, p.z + 0.28, p.x + 0.28, p.h, p.z + 0.28, stone, 0.45);
    });
    if (ground && ground.ribbon) {
      var rb = ground.ribbon;
      line(rb.x0, rb.y, rb.z, rb.x1, rb.y, rb.z, colors.axiom, 0.7);
      (ground.ticks || []).forEach(function (tk) {
        line(tk.x, rb.y, rb.z, tk.x, rb.y + 1.1, rb.z, colors.axiom, 0.55);
      });
    }
    if (viewMode === "landscape" && !historyOnly && ground && ground.ribbon) {
      var buckets = {};
      concepts.forEach(function (c) {
        if (c.year == null || c.sx == null || !passes(c, f) || !inView(c)) return;
        var di = domainIndex(c.msc);
        var bag = buckets[di] || (buckets[di] = []);
        bag.push(c);
      });
      Object.keys(buckets).forEach(function (di) {
        var list = buckets[di];
        list.sort(function (a, b) { return a.year - b.year; });
        var c = list[Math.floor(list.length / 2)];
        line(c.x, (c.h || 0) * ruinScale(c), c.z, c.sx, c.sy, c.sz, colors.axiom, 0.16);
        audit.push({ kind: "arc", id: c.id, ok: passes(c, f) && inView(c) && c.sx != null });
      });
    }
    if (!f.st) axioms.forEach(function (a) {
      var on = plain && plain.spine && plain.spine[0] && plain.spine[0].name === a.name;
      var x = a.x, y = a.y || 0, z = a.z;
      if (on && plainT > 0) { x = a.x * (1 - plainT); y = (a.y || 0) * (1 - plainT); z = a.z * (1 - plainT); }
      var alpha = plain && plainT > 0.02 ? (on ? 1 : 0.12) : 0.95;
      pushPoint(x, y, z, colors.axiom, alpha, 2, on);
    });
    var shown = 0;
    concepts.forEach(function (c) { if (passes(c, f) && inView(c)) shown++; });
    var perPoint = shown < 900 && !(plain && plainT > 0.35);
    var columns = {};
    concepts.forEach(function (c) {
      var show = passes(c, f) && inView(c);
      var p = nodePos(c);
      if (!show) {
        return;
      }
      var alpha = plain && plainT > 0.02 ? (plain.id === c.id ? 1 : 0.045) : (hoverId === c.id ? 1 : 0.9);
      if (plain && plainT < 0.2 && plain.id !== c.id) alpha = Math.min(alpha, 0.18);
      if (plain && plain.id === c.id) alpha = 1;
      if (!c.overlay && c.status === "missing" && f.st !== "missing" && !(plain && plain.id === c.id)) alpha = Math.min(alpha, 0.22);
      if (!c.overlay && (c.status === "statement-only" || c.status === "partly") && !f.st && !(plain && plain.id === c.id)) alpha = Math.min(alpha, 0.72);
      var kind = c.status === "missing" ? 3 : ((c.status === "statement-only" || c.status === "partly") ? 1 : 0);
      pushPoint(p[0], p[1], p[2], nodeRgb(c, colors), alpha, kind, hoverId === c.id || (plain && plain.id === c.id));
      if (viewMode === "landscape" && !historyOnly && c.year != null && c.sx != null && (hoverId === c.id || (plain && plain.id === c.id))) {
        line(c.x, p[1], c.z, c.sx, c.sy, c.sz, colors.axiom, 0.9);
        audit.push({ kind: "link", id: c.id, ok: true });
      }
      if (c.overlay || c.status === "missing" || (plain && plainT > 0.35)) return;
      var base = ground && ground.yFloor != null ? ground.yFloor : 0;
      var top = p[1];
      if (top <= base + 0.35) return;
      var spine = c.status === "formalized" ? 0.42 : 0.2;
      if (hoverId === c.id) spine = 0.85;
      line(c.x, base, c.z, c.x, top, c.z, nodeRgb(c, colors), spine);
    });
    if (!perPoint) {
      Object.keys(columns).forEach(function (key) {
        var colu = columns[key];
        line(colu.x, ground && ground.yFloor != null ? ground.yFloor : 0, colu.z, colu.x, colu.y, colu.z, colu.col, 0.28);
      });
    }
    if (plain && plain.spine && plainT > 0.05) {
      var rungs = displayRungs(plain);
      for (var i = 1; i < rungs.length; i++) line(0, (i - 1) * 1.55, 0, 0, i * 1.55, 0, colors.proved, 0.95);
      rungs.forEach(function (s, i) {
        if (i === rungs.length - 1) return;
        var col = s.axiom ? colors.axiom : colors.proved;
        pushPoint(0, i * 1.55, 0, col, 1, s.axiom ? 2 : 0, 1);
      });
    }
    gl.viewport(0, 0, canvas.width, canvas.height);
    gl.clearColor(colors.bg[0], colors.bg[1], colors.bg[2], 1);
    gl.clear(gl.COLOR_BUFFER_BIT);
    var mvp = mvpOf();
    gl.useProgram(prog.l);
    gl.uniformMatrix4fv(gl.getUniformLocation(prog.l, "uMVP"), false, mvp);
    gl.bindBuffer(gl.ARRAY_BUFFER, edgeBuf);
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(edges), gl.DYNAMIC_DRAW);
    var loc = gl.getAttribLocation(prog.l, "aPos"), col = gl.getAttribLocation(prog.l, "aCol");
    gl.enableVertexAttribArray(loc); gl.vertexAttribPointer(loc, 3, gl.FLOAT, false, 28, 0);
    gl.enableVertexAttribArray(col); gl.vertexAttribPointer(col, 4, gl.FLOAT, false, 28, 12);
    if (edges.length) gl.drawArrays(gl.LINES, 0, edges.length / 7);
    gl.useProgram(prog.p);
    gl.uniformMatrix4fv(gl.getUniformLocation(prog.p, "uMVP"), false, mvp);
    var px = Math.max(0.85, Math.min(canvas.width, canvas.height) / 800) * (window.devicePixelRatio || 1);
    var maxPoint = (gl.getParameter(gl.ALIASED_POINT_SIZE_RANGE) || [1, 64])[1];
    if (18 * px > maxPoint) px = maxPoint / 18;
    gl.uniform1f(gl.getUniformLocation(prog.p, "uScale"), px);
    function attrib(buf, locName, data, size) {
      gl.bindBuffer(gl.ARRAY_BUFFER, buf);
      gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(data), gl.DYNAMIC_DRAW);
      var at = gl.getAttribLocation(prog.p, locName);
      gl.enableVertexAttribArray(at);
      gl.vertexAttribPointer(at, size, gl.FLOAT, false, 0, 0);
    }
    attrib(posBuf, "aPos", pos, 3);
    attrib(rgbBuf, "aRgb", rgb, 3);
    attrib(metaBuf, "aMeta", meta, 3);
    gl.drawArrays(gl.POINTS, 0, pos.length / 3);
    labels(mvp, f);
    lastAudit = audit;
  }

  function project(mvp, x, y, z) {
    var cx = mvp[0] * x + mvp[4] * y + mvp[8] * z + mvp[12];
    var cy = mvp[1] * x + mvp[5] * y + mvp[9] * z + mvp[13];
    var cw = mvp[3] * x + mvp[7] * y + mvp[11] * z + mvp[15];
    if (cw <= 0.05) return null;
    var rect = canvas.getBoundingClientRect();
    return [(cx / cw * 0.5 + 0.5) * rect.width, (1 - (cy / cw * 0.5 + 0.5)) * rect.height];
  }
  function labels(mvp, f) {
    labelLayer.textContent = "";
    var rect = canvas.getBoundingClientRect();
    var W = Math.max(40, rect.width), H = Math.max(40, rect.height);
    var queued = [];
    function queue(text, x, y, z, color) {
      if (!text) return;
      var s = project(mvp, x, y, z);
      if (!s) {
        var e = eye();
        s = project(mvp, e[0] + (x - e[0]) * 0.05, e[1] + (y - e[1]) * 0.05, e[2] + (z - e[2]) * 0.05);
      }
      if (!s) s = [W * 0.5, 18];
      var half = Math.min(W * 0.42, Math.max(24, String(text).length * 3.5));
      s[0] = Math.max(half + 4, Math.min(W - half - 4, s[0]));
      s[1] = Math.max(12, Math.min(H - 12, s[1]));
      queued.push({ text: String(text), s: s, color: color || "" });
    }
    if (plain && plain.spine && plainT > 0.4) {
      displayRungs(plain).forEach(function (s, i) {
        queue(s.label, -0.15, i * 1.55, 0, s.axiom ? "var(--xm-axiom)" : "var(--xm-proved)");
      });
    }
    if (ground && ground.labels) {
      ground.labels.forEach(function (lab) {
        if (historyOnly && lab.subject) {
          var half = Math.min(W * 0.28, Math.max(36, String(lab.text).length * 3.6));
          var step = Math.max(20, (H * 0.62) / DOMAINS.length);
          queued.push({ text: String(lab.text), s: [half + 8, 14 + lab.slot * step], color: lab.color || "" });
          return;
        }
        queue(lab.text, lab.x, lab.y, lab.z, lab.color || "var(--xm-ink)");
        if (historyOnly && lab.tick && queued.length) {
          var last = queued[queued.length - 1];
          last.s[0] = Math.max(210, last.s[0]);
        }
      });
    }
    queued.forEach(function (it) {
      var span = document.createElement("span");
      span.textContent = it.text;
      span.style.left = it.s[0] + "px";
      span.style.top = it.s[1] + "px";
      if (it.color) span.style.color = it.color;
      labelLayer.appendChild(span);
    });
    unstackLabels();
  }
  function unstackLabels() {
    var layer = labelLayer.getBoundingClientRect();
    var spans = [].slice.call(labelLayer.querySelectorAll("span"));
    for (var pass = 0; pass < 40; pass++) {
      var hit = false;
      var boxes = spans.map(function (el) {
        var r = el.getBoundingClientRect();
        return { el: el, l: r.left, t: r.top, r: r.right, b: r.bottom, w: r.width, h: r.height };
      });
      for (var i = 0; i < boxes.length; i++) {
        for (var j = i + 1; j < boxes.length; j++) {
          var A = boxes[i], B = boxes[j];
          var ox = Math.min(A.r, B.r) - Math.max(A.l, B.l);
          var oy = Math.min(A.b, B.b) - Math.max(A.t, B.t);
          if (ox > 0.5 && oy > 0.5) {
            var mover = (A.t + A.b) <= (B.t + B.b) ? B : A;
            var top = parseFloat(mover.el.style.top) || 0;
            var next = top + oy + 3;
            var visibleBottom = Math.min(layer.bottom, window.innerHeight - 6);
            var maxTop = visibleBottom - layer.top - mover.h / 2 - 2;
            if (next > maxTop) {
              var left = parseFloat(mover.el.style.left) || 0;
              mover.el.style.left = Math.min(layer.width - mover.w / 2 - 2, left + ox + 8) + "px";
            } else {
              mover.el.style.top = next + "px";
            }
            hit = true;
          }
        }
      }
      if (!hit) break;
    }
  }

  function resize() {
    var rect = canvas.getBoundingClientRect();
    var dpr = Math.min(window.devicePixelRatio || 1, 2);
    var w = Math.max(2, Math.floor(rect.width * dpr)), h = Math.max(2, Math.floor(rect.height * dpr));
    if (canvas.width !== w || canvas.height !== h) { canvas.width = w; canvas.height = h; }
  }
  function pickNode(ev, limit) {
    var rect = canvas.getBoundingClientRect();
    var ndx = ((ev.clientX - rect.left) / rect.width) * 2 - 1;
    var ndy = 1 - ((ev.clientY - rect.top) / rect.height) * 2;
    var inv = invert4(mvpOf());
    function un(x, y, z) {
      var w = inv[3] * x + inv[7] * y + inv[11] * z + inv[15];
      return [(inv[0] * x + inv[4] * y + inv[8] * z + inv[12]) / w,
        (inv[1] * x + inv[5] * y + inv[9] * z + inv[13]) / w,
        (inv[2] * x + inv[6] * y + inv[10] * z + inv[14]) / w];
    }
    var a = un(ndx, ndy, -1), b = un(ndx, ndy, 1);
    var dir = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    var dl = Math.hypot(dir[0], dir[1], dir[2]) || 1;
    dir = [dir[0] / dl, dir[1] / dl, dir[2] / dl];
    var f = filters(), best = null, bestD = limit;
    concepts.forEach(function (c) {
      if (!passes(c, f)) return;
      var p = nodePos(c);
      var ox = a[0] - p[0], oy = a[1] - p[1], oz = a[2] - p[2];
      var t = -(ox * dir[0] + oy * dir[1] + oz * dir[2]);
      var dist = Math.hypot(ox + dir[0] * t, oy + dir[1] * t, oz + dir[2] * t);
      if (dist < bestD) { bestD = dist; best = c; }
    });
    var pillar = pickPillar(a, dir, best ? bestD : limit);
    if (pillar && (!best || pillar.dist + 0.15 < bestD)) return { pillar: pillar.pillar };
    return best;
  }
  function pickPillar(origin, dir, limit) {
    if (!ground || !ground.pillars) return null;
    var best = null, bestD = limit;
    ground.pillars.forEach(function (p) {
      var ox = origin[0] - p.x, oz = origin[2] - p.z;
      var t = -(ox * dir[0] + (origin[1] - p.h * 0.5) * dir[1] + oz * dir[2]);
      var y = origin[1] + dir[1] * t;
      if (y < -0.4 || y > p.h + 0.6) return;
      var dist = Math.hypot(ox + dir[0] * t, 0, oz + dir[2] * t);
      if (dist < bestD) { bestD = dist; best = { pillar: p, dist: dist }; }
    });
    return best;
  }
  function placeTip(ev, tip) {
    var stage = document.getElementById("stage").getBoundingClientRect();
    var left = ev.clientX - stage.left + 14;
    var top = ev.clientY - stage.top + 14;
    if (left > stage.width - 260) left = ev.clientX - stage.left - 240;
    tip.style.left = Math.max(8, left) + "px";
    tip.style.top = Math.max(8, top) + "px";
  }
  function hoverAt(ev) {
    var tip = document.getElementById("mh-tip");
    var hit = pickNode(ev, 1.35);
    if (hit && hit.pillar) {
      hoverId = null;
      if (!tip) return;
      tip.hidden = false;
      tip.textContent = "";
      tip.appendChild(el("strong", hit.pillar.code + " " + hit.pillar.name));
      tip.appendChild(el("span", (hit.pillar.documents || 0).toLocaleString("en-US") + " zbMATH documents"));
      var tracked = 0;
      concepts.forEach(function (c) { if (msc2(c.msc) === hit.pillar.code) tracked++; });
      tip.appendChild(el("span", tracked ? tracked.toLocaleString("en-US") + " tracked" : "0 tracked in Lean"));
      placeTip(ev, tip);
      dirty = true; schedule();
      return;
    }
    var c = hit;
    if (!c) {
      if (hoverId) { hoverId = null; dirty = true; schedule(); }
      if (tip) tip.hidden = true;
      return;
    }
    if (hoverId !== c.id) { hoverId = c.id; dirty = true; schedule(); }
    if (!tip) return;
    tip.hidden = false;
    tip.textContent = "";
    tip.appendChild(el("strong", c.title));
    tip.appendChild(el("span", statusPhrase(c)));
    tip.appendChild(el("span", (c.year != null ? String(c.year) : "Undated") + (c.msc ? " · MSC " + msc2(c.msc) : "") + " · depth " + c.depth));
    placeTip(ev, tip);
  }
  function tick() {
    var moving = false;
    if (targetCam) {
      ["yaw", "pitch", "dist", "tx", "ty", "tz"].forEach(function (k) {
        cam[k] += (targetCam[k] - cam[k]) * (reduced ? 1 : 0.12);
        if (Math.abs(targetCam[k] - cam[k]) > 0.02) moving = true;
      });
      if (!moving) targetCam = null;
    }
    if (Math.abs(plainT - wantPlain) > 0.015) { plainT += (wantPlain - plainT) * (reduced ? 1 : 0.16); moving = true; }
    else plainT = wantPlain;
    if (gl && (dirty || moving)) { draw(); dirty = false; }
    if (moving || dirty) requestAnimationFrame(tick); else raf = 0;
  }
  function schedule() { if (!raf) raf = requestAnimationFrame(tick); }

  function bind() {
    var drag = null;
    canvas.addEventListener("pointerdown", function (ev) {
      drag = { x: ev.clientX, y: ev.clientY, yaw: cam.yaw, pitch: cam.pitch, moved: false };
      canvas.setPointerCapture(ev.pointerId);
    });
    canvas.addEventListener("pointermove", function (ev) {
      if (!drag) { hoverAt(ev); return; }
      var dx = ev.clientX - drag.x, dy = ev.clientY - drag.y;
      if (Math.hypot(dx, dy) > 3) drag.moved = true;
      cam.yaw = drag.yaw - dx * 0.005;
      cam.pitch = Math.max(-1.1, Math.min(1.2, drag.pitch + dy * 0.004));
      targetCam = null; dirty = true; schedule();
    });
    canvas.addEventListener("pointerleave", function () {
      hoverId = null;
      var tip = document.getElementById("mh-tip");
      if (tip) tip.hidden = true;
      dirty = true; schedule();
    });
    canvas.addEventListener("pointerup", function (ev) {
      if (drag && !drag.moved) {
        var hit = pickNode(ev, 1.15);
        hideTip();
        if (hit && hit.pillar) showBranch(hit.pillar);
        else if (hit) select(hit.id, false);
      }
      drag = null;
    });
    canvas.addEventListener("wheel", function (ev) {
      if (!(ev.ctrlKey || ev.metaKey)) return;
      ev.preventDefault();
      zoomBy(ev.deltaY > 0 ? 1.08 : 0.92);
    }, { passive: false });
    canvas.addEventListener("keydown", function (ev) {
      if (ev.key === "ArrowLeft") cam.yaw -= 0.08;
      else if (ev.key === "ArrowRight") cam.yaw += 0.08;
      else if (ev.key === "ArrowUp") cam.pitch = Math.min(1.2, cam.pitch + 0.06);
      else if (ev.key === "ArrowDown") cam.pitch = Math.max(-1.1, cam.pitch - 0.06);
      else if (ev.key === "+" || ev.key === "=") cam.dist = Math.max(6, cam.dist * 0.9);
      else if (ev.key === "-" || ev.key === "_") cam.dist = Math.min(180, cam.dist * 1.1);
      else if (ev.key === "Escape") { clearSelection(); return; }
      else return;
      ev.preventDefault(); targetCam = null; dirty = true; schedule();
    });
    var q = document.getElementById("mh-q");
    q.addEventListener("input", function () { search(q.value); });
    q.addEventListener("keydown", function (ev) {
      if (ev.key === "Enter") { var b = hitsEl.querySelector("button"); if (b) b.click(); }
      else if (ev.key === "Escape") { q.value = ""; search(""); hideTip(); }
    });
    document.addEventListener("keydown", function (ev) {
      if (ev.key === "/" && document.activeElement !== q) { ev.preventDefault(); q.focus(); }
      else if (ev.key === "Escape") { hideTip(); if (walkOn) exitWalk(); else if (plain) clearSelection(); }
    });
    ["mh-status", "mh-kind", "mh-msc", "mh-d0", "mh-d1"].forEach(function (id) {
      document.getElementById(id).addEventListener("input", function () {
        document.getElementById("mh-d0v").textContent = document.getElementById("mh-d0").value;
        document.getElementById("mh-d1v").textContent = document.getElementById("mh-d1").value;
        dirty = true; schedule();
      });
    });
    var switcher = document.getElementById("mh-switch");
    if (switcher && !switcher.dataset.bound) {
      switcher.dataset.bound = "1";
      switcher.querySelectorAll("[data-view]").forEach(function (btn) {
        btn.addEventListener("click", function () { setView(btn.getAttribute("data-view")); });
      });
    }
    function zoomBy(factor) {
      cam.dist = Math.max(8, Math.min(160, cam.dist * factor));
      targetCam = null; dirty = true; schedule();
    }
    var zin = document.getElementById("mh-zoom-in"), zout = document.getElementById("mh-zoom-out");
    if (zin) zin.addEventListener("click", function () { zoomBy(0.88); });
    if (zout) zout.addEventListener("click", function () { zoomBy(1.12); });
    document.getElementById("mh-reset").addEventListener("click", function () {
      document.getElementById("mh-status").value = "";
      document.getElementById("mh-kind").value = "";
      document.getElementById("mh-msc").value = "";
      document.getElementById("mh-d0").value = "0";
      document.getElementById("mh-d1").value = document.getElementById("mh-d1").max;
      document.getElementById("mh-d0v").textContent = "0";
      document.getElementById("mh-d1v").textContent = document.getElementById("mh-d1").max;
      viewMode = "landscape";
      historyOnly = false;
      var url = new URL(location.href);
      url.searchParams.delete("view");
      url.hash = "";
      history.replaceState(null, "", url.pathname);
      clearSelection();
      syncChips();
      syncFilterBadge();
      var qbox = document.getElementById("mh-q");
      search(qbox ? qbox.value : "");
      layoutActive();
      frameCamera();
      targetCam = null;
      syncSwitch();
      dirty = true; schedule();
    });
    var drawer = document.querySelector(".xm-drawer");
    if (drawer) drawer.addEventListener("toggle", function () {
      if (drawer.open) drawer.scrollIntoView({ behavior: "smooth", block: "start" });
    });
    new MutationObserver(function () { dirty = true; schedule(); })
      .observe(document.documentElement, { attributes: true, attributeFilter: ["data-theme"] });
    function fitStage() {
      var stage = document.getElementById("stage");
      var wrap = stage && stage.querySelector(".xm-canvas-wrap");
      if (!stage || !wrap || window.scrollY > 8) return;
      var top = wrap.getBoundingClientRect().top;
      var avail = Math.round(window.innerHeight - top - 8);
      if (avail < 280) avail = 280;
      if (avail > 680) avail = 680;
      wrap.style.height = avail + "px";
      stage.style.height = "auto";
      frameCamera();
      dirty = true; schedule();
    }
    fitStage();
    if (document.fonts && document.fonts.ready) document.fonts.ready.then(fitStage);
    window.addEventListener("resize", function () { fitStage(); dirty = true; schedule(); });
  }

  function pct(n, d) { return d ? Math.round(1000 * n / d) / 10 : 0; }
  function barButton(status, count, total) {
    var b = document.createElement("button");
    b.type = "button";
    b.className = status;
    b.style.width = (total ? (100 * count / total) : 0) + "%";
    b.textContent = count && (count / total) > 0.12 ? String(count) : "";
    b.title = status + " " + count + " (" + pct(count, total) + "%)";
    b.addEventListener("click", function () { setStatus(status); });
    return b;
  }
  function renderBars(host, rows) {
    host.textContent = "";
    rows.forEach(function (row) {
      var wrap = document.createElement("div");
      wrap.className = "mh-bar-row";
      var lab = document.createElement("span");
      lab.textContent = row.label;
      var bar = document.createElement("div");
      bar.className = "mh-bar";
      ["formalized", "partly", "statement-only", "missing"].forEach(function (st) {
        if (!row.counts[st]) return;
        bar.appendChild(barButton(st, row.counts[st], row.total));
      });
      var n = document.createElement("span");
      n.className = "mh-bar-n";
      n.textContent = String(row.total);
      wrap.appendChild(lab); wrap.appendChild(bar); wrap.appendChild(n);
      host.appendChild(wrap);
    });
  }
  function svgEl(name, attrs) {
    var node = document.createElementNS("http://www.w3.org/2000/svg", name);
    Object.keys(attrs || {}).forEach(function (k) { node.setAttribute(k, attrs[k]); });
    return node;
  }
  function disk(svg, cx, cy, r, fill, title, onClick) {
    var c = svgEl("circle", { cx: cx, cy: cy, r: Math.max(1, r), fill: fill, stroke: "#1A1A1A", "stroke-width": "1" });
    if (title) { var t = svgEl("title"); t.textContent = title; c.appendChild(t); }
    if (onClick) { c.style.cursor = "pointer"; c.addEventListener("click", onClick); }
    svg.appendChild(c);
  }
  function leader(svg, x1, y1, x2, y2, label) {
    svg.appendChild(svgEl("line", { x1: x1, y1: y1, x2: x2, y2: y2, stroke: "#6B4400", "stroke-width": "1" }));
    var t = svgEl("text", { x: x2 + 4, y: y2 + 4, "font-size": "12" });
    t.textContent = label;
    svg.appendChild(t);
  }
  function renderCanon() {
    if (!canonDoc) return;
    var named = canonDoc.named || {};
    var lean = canonDoc.lean || {};
    var st = named.status || {};
    var hero = document.getElementById("xm-hero-union");
    if (hero && named.deduplicated) {
      hero.textContent = named.deduplicated.toLocaleString("en-US") +
        " named records after joining this corpus, the literature bridge, and the encyclopedia canon. " +
        "The same Wikidata id, or the same unique title, is counted once.";
    }
    var cov = document.getElementById("mh-gap-coverage");
    if (cov && st.formalized) {
      var formal = st.formalized;
      var stated = (st["statement-only"] || 0) + (st.partly || 0);
      var outerN = (st.missing || 0) + (st["no-lean-status"] || 0);
      var total = named.deduplicated;
      var th = { formalized: 0, "statement-only": 0, missing: 0, all: 0 };
      entryList.forEach(function (e) {
        if (e.kind !== "theorem") return;
        th.all++;
        th[e.formalization_status] = (th[e.formalization_status] || 0) + 1;
      });
      cov.textContent = "";
      var svg = svgEl("svg", { class: "xm-set", viewBox: "0 0 760 340", role: "img" });
      var R = 128, cx = 150, cy = 176;
      var rForm = R * Math.sqrt(formal / total);
      var rStated = R * Math.sqrt((formal + stated) / total);
      disk(svg, cx, cy, R, "rgba(107,68,0,0.12)", "Missing " + st.missing + ". Encyclopedia only " + st["no-lean-status"] + ".", function () { setStatus("missing"); });
      disk(svg, cx, cy, rStated, "rgba(255,196,0,0.55)", "Statement only " + st["statement-only"] + ". Partly " + st.partly + ".", function () { setStatus("statement-only"); });
      disk(svg, cx, cy, rForm, "#1A1A1A", "Formalized " + formal, function () { setStatus("formalized"); });
      leader(svg, cx + rForm, cy - 8, 300, 78, formal.toLocaleString("en-US") + " formalized");
      leader(svg, cx + rStated, cy - 20, 300, 118, stated.toLocaleString("en-US") + " statement or partly");
      leader(svg, cx + R, cy + 16, 300, 164, outerN.toLocaleString("en-US") + " missing or encyclopedia-only");
      var cap = svgEl("text", { x: 16, y: 24, "font-size": "13" });
      cap.textContent = total.toLocaleString("en-US") + " joined records. The rings partition that total.";
      svg.appendChild(cap);
      var miss = th.missing || 0;
      var inLean = th.all - miss;
      var lensX = 600, lensY = 168, rAll = 72;
      var rIn = th.all ? rAll * Math.sqrt(Math.max(inLean, 1) / th.all) : 8;
      disk(svg, lensX, lensY, rAll, "rgba(143,36,39,0.16)", miss + " of " + th.all + " theorems have no Lean declaration", function () {
        document.getElementById("mh-kind").value = "theorem";
        setStatus("missing");
      });
      disk(svg, lensX, lensY, rIn, "#6B4400", (th.formalized || 0) + " formalized and " + (th["statement-only"] || 0) + " statement only", function () {
        document.getElementById("mh-kind").value = "theorem";
        setStatus("formalized");
      });
      var side = svgEl("text", { x: 500, y: 268, "font-size": "12" });
      side.textContent = miss.toLocaleString("en-US") + " of " + th.all + " theorems missing (" + pct(miss, th.all) + "%)";
      svg.appendChild(side);
      cov.appendChild(svg);
    }
    var note = document.getElementById("mh-gap-union-note");
    if (note && named.clusters_by_family) {
      var fam = named.clusters_by_family;
      var shared = named.deduplicated - fam.literature_only - fam.encyclopedia_only - fam.core_only;
      note.textContent = "Raw records " + named.raw.toLocaleString("en-US") +
        ". After the join: literature only " + fam.literature_only.toLocaleString("en-US") +
        ", encyclopedia only " + fam.encyclopedia_only.toLocaleString("en-US") +
        ", this corpus only " + fam.core_only.toLocaleString("en-US") +
        ", shared " + shared.toLocaleString("en-US") +
        ". Missing means a source recorded no Lean declaration. No Lean status means the record is only in an encyclopedia.";
    }
    var leanHost = document.getElementById("mh-gap-lean");
    if (leanHost && lean.mathlib_surface_declarations) {
      leanHost.textContent = "";
      var svg2 = svgEl("svg", { class: "xm-set", viewBox: "0 0 760 320", role: "img" });
      var base = lean.mathlib_surface_declarations;
      var Rm = 100;
      disk(svg2, 130, 140, Rm, "rgba(26,26,26,0.08)", "Mathlib surface declarations " + base);
      var docN = (auditDoc && auditDoc.with_docstring) || 0;
      var citeN = (auditDoc && auditDoc.with_citation) || 0;
      if (docN) disk(svg2, 130, 140, Rm * Math.sqrt(docN / base), "rgba(107,68,0,0.38)", docN + " with a docstring");
      if (citeN) disk(svg2, 130, 140, Math.max(5, Rm * Math.sqrt(citeN / base)), "#FFC400", citeN + " docstrings cite a URL, DOI, or arXiv");
      leader(svg2, 230, 140, 250, 36, base.toLocaleString("en-US") + " Mathlib surface");
      leader(svg2, 130, 40, 250, 64, docN.toLocaleString("en-US") + " with a docstring");
      leader(svg2, 150, 140, 250, 92, citeN.toLocaleString("en-US") + " with a citation");
      (lean.external_projects || []).forEach(function (proj, i) {
        var ang = -1.1 + i * 0.42;
        var rad = Math.max(8, Rm * Math.sqrt(proj.declarations / base));
        var px = 560 + Math.cos(ang) * 78;
        var py = 130 + Math.sin(ang) * 88;
        disk(svg2, px, py, rad, "rgba(255,196,0,0.5)", proj.id + ": " + proj.declarations + " declarations, " + proj.proved + " proved, " + proj.sorry + " sorry");
        var short = proj.id.replace("mathlib-", "");
        var lab = svgEl("text", { x: px, y: py - rad - 4, "text-anchor": "middle", "font-size": "11" });
        lab.textContent = short + " " + proj.declarations.toLocaleString("en-US");
        svg2.appendChild(lab);
      });
      disk(svg2, 400, 270, Math.max(9, Rm * Math.sqrt(lean.reservoir_packages / base)), "#FFFFFF", lean.reservoir_packages + " Reservoir packages, " + lean.reservoir_math_related + " math-related");
      disk(svg2, 500, 270, Math.max(11, Rm * Math.sqrt(lean.msc_codes / base)), "rgba(107,68,0,0.18)", lean.msc_codes + " MSC 2020 codes");
      var foot = svgEl("text", { x: 16, y: 308, "font-size": "12" });
      foot.textContent = "External projects " + lean.external_declarations.toLocaleString("en-US") +
        ". Reservoir " + lean.reservoir_packages + " (" + lean.reservoir_math_related + " math-related). MSC codes " + lean.msc_codes +
        (lean.kernel_declarations ? ". Kernel signatures " + lean.kernel_declarations.toLocaleString("en-US") + ", a different count from the surface declarations." : "") +
        " These are not subsets of one another.";
      svg2.appendChild(foot);
      leanHost.appendChild(svg2);
    }
  }

  function pctOf(n, d, digits) {
    if (!d) return (0).toFixed(digits);
    var scale = Math.pow(10, digits);
    return (Math.round((n / d) * 100 * scale) / scale).toFixed(digits);
  }
  function commas(n) { return (n || 0).toLocaleString("en-US"); }
  function backlogRow(id) {
    return ((canonDoc && canonDoc.backlog) || []).filter(function (row) { return row.id === id; })[0] || null;
  }
  function renderTrajectory() {
    var svg = document.getElementById("mh-set");
    var dial = document.getElementById("mh-dial");
    var readout = document.getElementById("mh-readout");
    var pills = document.getElementById("mh-pills");
    var snap = document.getElementById("mh-snap");
    if (!svg || !readout || !entryList.length || !canonDoc) return;
    var status = { formalized: 0, partly: 0, "statement-only": 0, missing: 0 };
    var formalClear = 0;
    entryList.forEach(function (e) {
      var st = e.formalization_status || "missing";
      if (status[st] != null) status[st]++;
      if (st === "formalized" && !e.olean_sorry) formalClear++;
    });
    var total = entryList.length;
    var slices = [
      { id: "kernel", n: formalClear, color: "#0B5B55", filter: "formalized", name: "Kernel-verified",
        explain: "Formalized, and the stored olean does not use sorry.",
        pred: function (e) { return e.formalization_status === "formalized" && !e.olean_sorry; } },
      { id: "formal", n: status.formalized - formalClear, color: "#0F766E", filter: "formalized", name: "Formalized, uses sorry",
        explain: "Formalized, and the stored olean still uses sorry.",
        pred: function (e) { return e.formalization_status === "formalized" && !!e.olean_sorry; } },
      { id: "statement", n: status["statement-only"], color: "#B45309", filter: "statement-only", name: "Statement only",
        explain: "A statement is recorded, and it is not a finished proof.",
        pred: function (e) { return e.formalization_status === "statement-only"; } },
      { id: "missing", n: status.missing, color: "#991B1B", filter: "missing", name: "Missing",
        explain: "No Lean declaration is on this concept.",
        pred: function (e) { return e.formalization_status === "missing"; } }
    ];
    function examples(pred) {
      var out = [];
      function take(wantWords) {
        entryList.forEach(function (e) {
          if (out.length >= 2 || !pred(e)) return;
          var title = String(e.title || "").replace(/\$/g, "").replace(/\s+/g, " ").trim();
          var letters = (title.match(/[A-Za-z]/g) || []).length;
          if (letters < 8) return;
          if (wantWords && title.indexOf(" ") < 0) return;
          if (title.length > 36) title = title.slice(0, 34) + "…";
          if (out.indexOf(title) >= 0) return;
          out.push(title);
        });
      }
      take(true);
      if (out.length < 2) take(false);
      return out;
    }
    slices.forEach(function (s) { s.examples = examples(s.pred); s.pct = pctOf(s.n, total, 1); });
    var cx = 220, cy = 220, r = 148;
    svg.textContent = "";
    function add(name, attrs) { var node = svgEl(name, attrs); svg.appendChild(node); return node; }
    function pt(deg) {
      var a = (deg - 90) * Math.PI / 180;
      return [cx + r * Math.cos(a), cy + r * Math.sin(a)];
    }
    function arc(a0, a1) {
      var p0 = pt(a0), p1 = pt(a1);
      var large = (a1 - a0) > 180 ? 1 : 0;
      return "M " + p0[0].toFixed(2) + " " + p0[1].toFixed(2) + " A " + r + " " + r + " 0 " + large + " 1 " + p1[0].toFixed(2) + " " + p1[1].toFixed(2);
    }
    for (var t = 0; t < 100; t += 5) {
      var major = t % 25 === 0;
      var a = (t - 90) * Math.PI / 180;
      var inner = major ? 168 : 174;
      var outer = major ? 190 : 184;
      add("line", {
        x1: (cx + inner * Math.cos(a)).toFixed(2), y1: (cy + inner * Math.sin(a)).toFixed(2),
        x2: (cx + outer * Math.cos(a)).toFixed(2), y2: (cy + outer * Math.sin(a)).toFixed(2),
        stroke: "#1A1A1A", "stroke-width": major ? "1.25" : "0.6"
      });
    }
    function tickLabel(frac, text, anchor) {
      var a = (frac * 360 - 90) * Math.PI / 180;
      var x = cx + 204 * Math.cos(a);
      var y = cy + 204 * Math.sin(a);
      var node = add("text", {
        x: x.toFixed(2), y: (y + 4).toFixed(2), "text-anchor": anchor,
        "font-size": "11", "font-family": "IBM Plex Mono, JetBrains Mono, ui-monospace, monospace"
      });
      node.textContent = text;
    }
    tickLabel(0, "0%  ·  100%", "middle");
    tickLabel(0.25, "25%", "start");
    tickLabel(0.5, "50%", "middle");
    tickLabel(0.75, "75%", "end");
    var cursor = 0;
    slices.forEach(function (s) {
      var sweep = 360 * s.n / total;
      var a0 = cursor, a1 = cursor + sweep;
      cursor = a1;
      if (s.id === "missing") {
        add("path", { d: arc(a0, a1), class: "arc tint", stroke: "#F6E4E1", "pointer-events": "none" });
      }
      var path = add("path", {
        d: arc(a0 + 0.15, a1 - 0.15), class: "arc" + (s.id === "missing" ? " miss" : ""),
        stroke: s.color, "data-slice": s.id
      });
      if (s.id === "missing") path.setAttribute("stroke-dasharray", "7 4");
      path.addEventListener("mouseenter", function () { show(s.id); });
      path.addEventListener("focus", function () { show(s.id); });
      path.addEventListener("click", function () { choose(s); });
    });
    if (pills) {
      pills.textContent = "";
      slices.forEach(function (s) {
        var btn = document.createElement("button");
        btn.type = "button";
        btn.className = "xm-pill";
        btn.setAttribute("data-slice", s.id);
        var swatch = document.createElement("i");
        swatch.style.background = s.id === "missing" ? "transparent" : s.color;
        swatch.style.boxShadow = s.id === "missing" ? "inset 0 0 0 1.5px #991B1B" : "";
        var name = document.createElement("span");
        name.textContent = s.name;
        var num = document.createElement("b");
        num.textContent = commas(s.n) + " · " + s.pct + "%";
        btn.appendChild(swatch); btn.appendChild(name); btn.appendChild(num);
        btn.addEventListener("mouseenter", function () { show(s.id); });
        btn.addEventListener("focus", function () { show(s.id); });
        btn.addEventListener("click", function () { choose(s); });
        pills.appendChild(btn);
      });
      var note = document.createElement("p");
      note.className = "xm-pill-note";
      note.textContent = status.partly + " partly formalized. Too few to draw on the ring.";
      pills.appendChild(note);
    }
    function fillReadout(s) {
      var pct = s ? s.pct + "%" : pctOf(status.formalized, total, 1) + "%";
      var lab = s ? s.name.toUpperCase() : "FORMALIZED";
      var frac = s ? (commas(s.n) + " concepts · " + s.pct + "%") : (commas(status.formalized) + " / " + commas(total) + " concepts");
      var say = s ? s.explain : "Goal: 100% machine-checked";
      var ex = s && s.examples.length ? s.examples[0] : "";
      var hint = s ? "Click to filter observatory" : "";
      readout.innerHTML = "";
      [["pct", pct], ["lab", lab], ["frac", frac], ["say", say], ["ex", ex], ["hint", hint]].forEach(function (pair) {
        if (!pair[1]) return;
        var eln = document.createElement("span");
        eln.className = pair[0];
        eln.textContent = pair[1];
        readout.appendChild(eln);
      });
    }
    function show(id) {
      if (dial) dial.classList.add("is-on");
      Array.prototype.forEach.call(svg.querySelectorAll(".arc"), function (node) {
        node.classList.toggle("hot", node.getAttribute("data-slice") === id);
      });
      Array.prototype.forEach.call(document.querySelectorAll(".xm-pill"), function (node) {
        node.classList.toggle("hot", node.getAttribute("data-slice") === id);
      });
      fillReadout(slices.filter(function (s) { return s.id === id; })[0]);
    }
    function rest() {
      if (dial) dial.classList.remove("is-on");
      Array.prototype.forEach.call(svg.querySelectorAll(".arc"), function (node) { node.classList.remove("hot"); });
      Array.prototype.forEach.call(document.querySelectorAll(".xm-pill"), function (node) { node.classList.remove("hot"); });
      fillReadout(null);
    }
    function choose(s) {
      setStatus(s.filter);
    }
    readout.onclick = function () { setStatus(""); rest(); };
    if (dial) {
      dial.onmouseleave = function () { rest(); };
    }
    fillReadout(null);
    svg.setAttribute("aria-label",
      status.formalized + " formalized of " + total + ", of which " + formalClear + " use no sorry. " +
      status["statement-only"] + " statement-only. " + status.missing + " missing. " + status.partly + " partly.");
    if (!snap) return;
    var dated = dateDoc && dateDoc.dated != null ? dateDoc.dated : 0;
    var committed = backlogRow("arxiv-committed");
    var bulk = backlogRow("arxiv-bulk");
    var kernel = backlogRow("mathlib-kernel");
    var cross = backlogRow("cross-prover");
    var when = "";
    if (dateDoc && dateDoc.retrieved) {
      var parts = String(dateDoc.retrieved).split("-");
      var months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
      if (parts.length === 3) when = parseInt(parts[2], 10) + " " + months[parseInt(parts[1], 10) - 1] + " " + parts[0];
    }
    var bits = [commas(dated) + " sourced years"];
    if (committed) bits.push(commas(committed.done) + " arXiv math.* papers committed");
    if (bulk) bits.push(commas(bulk.done) + " bulk extracted");
    if (kernel) bits.push(commas(kernel.done) + " Mathlib kernel signatures");
    if (cross) bits.push(commas(cross.done) + " cross-prover declarations");
    snap.textContent = "Latest snapshot" + (when ? " · " + when : "") + " · In this corpus, not a one-day count: " + bits.join(" · ");
  }

  function renderBacklog() {
    var host = document.getElementById("mh-backlog");
    if (!host || !canonDoc || !canonDoc.backlog) return;
    host.textContent = "";
    canonDoc.backlog.forEach(function (row) {
      var box = document.createElement("div");
      box.className = "xm-progress";
      var lab = document.createElement("div");
      lab.className = "lab";
      var name = document.createElement("span");
      name.textContent = row.label;
      var frac = document.createElement("span");
      var pctText = "";
      if (row.total) {
        var pct = Math.round(10000 * row.done / row.total) / 100;
        pctText = pct + "%";
        frac.textContent = row.done.toLocaleString("en-US") + " / " + row.total.toLocaleString("en-US") + "  " + pctText;
      } else {
        frac.textContent = row.done.toLocaleString("en-US");
      }
      lab.appendChild(name); lab.appendChild(frac);
      var track = document.createElement("div");
      track.className = "track";
      var fill = document.createElement("div");
      fill.className = "fill";
      fill.style.width = (row.total ? Math.min(100, 100 * row.done / row.total) : 0) + "%";
      track.appendChild(fill);
      var note = document.createElement("p");
      note.className = "xm-note";
      note.textContent = row.note;
      box.appendChild(lab); box.appendChild(track); box.appendChild(note);
      host.appendChild(box);
    });
  }

  function bindCopy() {
    var copy = document.getElementById("xm-copy");
    if (copy && !copy.dataset.bound) {
      copy.dataset.bound = "1";
      copy.addEventListener("click", function () {
        var text = document.getElementById("xm-prompt").textContent;
        var done = function () {
          copy.textContent = "Copied ✓";
          setTimeout(function () { copy.textContent = "Copy the prompt"; }, 2000);
        };
        if (navigator.clipboard && navigator.clipboard.writeText) navigator.clipboard.writeText(text).then(done, done);
        else done();
      });
    }
  }
  function renderScale() {
    var host = document.getElementById("mh-scale");
    var foot = document.getElementById("mh-foot");
    if (!host || !canonDoc) return;
    function row(id) {
      return ((canonDoc.backlog) || []).filter(function (r) { return r.id === id; })[0] || null;
    }
    var kernel = row("mathlib-kernel");
    var bulk = row("arxiv-bulk");
    var committed = row("arxiv-committed");
    var cross = row("cross-prover");
    var dated = dateDoc && dateDoc.dated != null ? dateDoc.dated : 0;
    var years = [];
    if (dateDoc && dateDoc.entries) {
      Object.keys(dateDoc.entries).forEach(function (id) {
        var y = dateDoc.entries[id].year;
        if (typeof y === "number") years.push(y);
      });
    }
    var lo = years.length ? Math.min.apply(null, years) : null;
    var hi = years.length ? Math.max.apply(null, years) : null;
    function era(y) {
      if (y == null) return "";
      if (y < 0) return Math.abs(y) + " BCE";
      return String(y);
    }
    function cell(num, label) {
      var box = document.createElement("div");
      var b = document.createElement("b");
      b.textContent = num;
      var s = document.createElement("span");
      s.textContent = label;
      box.appendChild(b); box.appendChild(s);
      return box;
    }
    host.textContent = "";
    if (kernel) host.appendChild(cell(kernel.done.toLocaleString("en-US"), "Mathlib signatures · " + ((canonDoc.lean && canonDoc.lean.kernel_sorry) || 0) + " sorry"));
    if (bulk && committed) {
      var pctB = (Math.round(1000 * bulk.done / bulk.total) / 10).toFixed(1);
      var pctC = (Math.round(1000 * committed.done / committed.total) / 10).toFixed(1);
      host.appendChild(cell(bulk.done.toLocaleString("en-US") + " / " + bulk.total.toLocaleString("en-US"), "arXiv math.* · " + pctB + "% bulk · " + pctC + "% committed"));
    }
    if (cross) host.appendChild(cell(cross.done.toLocaleString("en-US"), "Cross-prover declarations"));
    host.appendChild(cell(dated.toLocaleString("en-US"), "Dated concepts · " + era(lo) + " – " + era(hi)));
    var eye = document.getElementById("mh-eyebrow");
    if (eye && dateDoc && dateDoc.retrieved) {
      var parts = String(dateDoc.retrieved).split("-");
      var months = ["JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC"];
      if (parts.length === 3) {
        eye.textContent = "UPDATED " + months[parseInt(parts[1], 10) - 1] + " " + parseInt(parts[2], 10) + ", " + parts[0]
          + " · " + concepts.length.toLocaleString("en-US") + " TRACKED CONCEPTS";
      }
    }
    if (foot) foot.textContent = "";
  }
  function renderLiterature() {
    var host = document.getElementById("mh-lit");
    if (!host || !literatureDoc) return;
    host.textContent = "";
    var total = literatureDoc.total_documents || 0;
    var shown = (Math.round(total / 1e4) / 100).toFixed(2) + "M";
    var head = document.createElement("p");
    head.className = "xm-lit";
    var sw = document.createElement("i");
    sw.className = "xm-stone";
    var b = document.createElement("b");
    b.textContent = shown;
    head.appendChild(sw);
    head.appendChild(b);
    head.appendChild(document.createTextNode(" (" + total.toLocaleString("en-US") + ") documents · " + ((literatureDoc.branches || []).length) + " MSC branches"));
    host.appendChild(head);
    var surface = auditDoc && auditDoc.surface ? auditDoc.surface : 0;
    var cite = auditDoc && auditDoc.with_citation ? auditDoc.with_citation : 0;
    var share = total ? (100 * cite / total) : 0;
    var shareText = share < 0.01 ? "<0.01%" : (Math.round(share * 100) / 100) + "%";
    host.appendChild(el("p", surface.toLocaleString("en-US") + " Mathlib declarations. " + cite.toLocaleString("en-US") + " docstrings cite a paper (" + shareText + " of these documents)."));
  }
  function renderChips() {
    var host = document.getElementById("mh-chips");
    var cov = document.getElementById("mh-cov");
    if (!host || !concepts.length) return;
    var counts = { formalized: 0, "statement-only": 0, missing: 0, clear: 0 };
    concepts.forEach(function (c) {
      if (counts[c.status] != null) counts[c.status]++;
      if (c.status === "formalized" && !c.sorry) counts.clear++;
    });
    var total = concepts.length;
    if (cov) cov.textContent = pctOf(counts.formalized, total, 1) + "%";
    var rows = [
      ["formalized", "#0F766E", "Formalized in Lean", counts.formalized],
      ["statement-only", "#B45309", "Statement only", counts["statement-only"]],
      ["missing", "#991B1B", "Missing", counts.missing]
    ];
    host.textContent = "";
    rows.forEach(function (row) {
      var btn = document.createElement("button");
      btn.type = "button";
      btn.className = "xm-metric";
      btn.dataset.st = row[0];
      var sw = document.createElement("i");
      sw.style.background = row[1];
      var b = document.createElement("b");
      b.textContent = pctOf(row[3], total, 1) + "%";
      b.style.color = row[1];
      var s = document.createElement("span");
      s.textContent = row[2];
      var em = document.createElement("em");
      em.textContent = row[3].toLocaleString("en-US");
      btn.appendChild(sw);
      btn.appendChild(b);
      btn.appendChild(s);
      btn.appendChild(em);
      btn.addEventListener("click", function () {
        var cur = document.getElementById("mh-status").value;
        setStatus(cur === row[0] ? "" : row[0]);
        syncChips();
      });
      host.appendChild(btn);
    });
    syncChips();
  }
  function syncChips() {
    var cur = document.getElementById("mh-status") ? document.getElementById("mh-status").value : "";
    Array.prototype.forEach.call(document.querySelectorAll(".xm-metric"), function (btn) {
      btn.setAttribute("aria-pressed", btn.dataset.st === cur ? "true" : "false");
    });
  }
  function renderGaps() {
    var legend = document.getElementById("mh-gap-legend");
    var cov = document.getElementById("mh-gap-coverage");
    var funnel = document.getElementById("mh-gap-funnel");
    var mscHost = document.getElementById("mh-gap-msc");
    if (!cov || !entryList.length) {
      renderBacklog();
      renderScale();
      renderChips();
      renderLiterature();
      bindCopy();
      return;
    }
    var statuses = [
      ["formalized", "Formalized"],
      ["partly", "Partly"],
      ["statement-only", "Statement only"],
      ["missing", "Missing"]
    ];
    if (legend && !legend.childNodes.length) {
      statuses.forEach(function (pair) {
        var s = document.createElement("span");
        var i = document.createElement("i");
        i.className = "mh-sw-" + pair[0];
        s.appendChild(i);
        s.appendChild(document.createTextNode(pair[1]));
        legend.appendChild(s);
      });
    }
    var sorry = 0, stmt = 0, stmtFc = 0;
    concepts.forEach(function (c) {
      if (c.status !== "statement-only") return;
      stmt++;
      var e = entries[c.id] || {};
      var path = (e.lean_module || "");
      if (path.indexOf("FormalConjectures") === 0 || (snippets[c.id] && (snippets[c.id].origin === "formal"))) stmtFc++;
      if (c.sorry) sorry++;
    });
    var thMiss = 0, thAll = 0;
    entryList.forEach(function (e) { if (e.kind === "theorem") { thAll++; if (e.formalization_status === "missing") thMiss++; } });
    var covText = document.getElementById("mh-gap-cov");
    if (covText) {
      covText.textContent = "Of " + thAll + " theorems in this corpus, " + thMiss +
        " (" + pct(thMiss, thAll) + "%) have no Lean declaration. " +
        stmtFc + " formal-conjectures entries are statement-only. " +
        sorry + " of " + stmt + " statement-only records contain sorryAx in the olean value.";
    }
    var hero = document.getElementById("xm-hero-stat");
    if (hero) hero.textContent = thMiss + " of " + thAll + " theorems have no Lean declaration (" + pct(thMiss, thAll) + "%).";
    renderCanon();
    renderTrajectory();
    renderBacklog();
    var copy = document.getElementById("xm-copy");
    if (copy && !copy.dataset.bound) {
      copy.dataset.bound = "1";
      copy.addEventListener("click", function () {
        var text = document.getElementById("xm-prompt").textContent;
        var done = function () {
          copy.textContent = "Copied ✓";
          setTimeout(function () { copy.textContent = "Copy the prompt"; }, 2000);
        };
        if (navigator.clipboard && navigator.clipboard.writeText) navigator.clipboard.writeText(text).then(done, done);
        else done();
      });
    }
    if (funnel) funnel.textContent = "";
    if (auditDoc) {
      var noteF = document.getElementById("mh-gap-funnel-note");
      if (noteF) noteF.textContent = "Mathlib " + auditDoc.commit.slice(0, 12) + ", Lean " + auditDoc.lean +
        ". Disk area follows the count. " + auditDoc.method;
    }
    var py = document.getElementById("mh-pyth");
    if (py && !py.dataset.bound) {
      py.dataset.bound = "1";
      py.addEventListener("click", function () { select("Q11518", true); goStage(); });
    }
    var mode = "gaps";
    function drawMsc() {
      var buckets = {};
      entryList.forEach(function (e) {
        var codes = e.msc || [];
        if (!codes.length) return;
        var code = msc2(codes[0]);
        if (!buckets[code]) buckets[code] = { formalized: 0, partly: 0, "statement-only": 0, missing: 0, total: 0 };
        buckets[code].total++;
        buckets[code][e.formalization_status] = (buckets[code][e.formalization_status] || 0) + 1;
      });
      var rows = Object.keys(buckets).map(function (code) {
        var b = buckets[code];
        var name = mscNames[code] || "";
        return {
          label: code + (name ? " " + name : ""),
          code: code,
          counts: b,
          total: b.total,
          gaps: b.total - b.formalized
        };
      });
      rows.sort(function (a, b) { return mode === "gaps" ? b.gaps - a.gaps : b.total - a.total; });
      var top = rows.slice(0, 12);
      mscHost.textContent = "";
      top.forEach(function (row) {
        var wrap = document.createElement("div");
        wrap.className = "mh-bar-row";
        var lab = document.createElement("button");
        lab.type = "button";
        lab.textContent = row.label;
        lab.style.cssText = "text-align:left;background:transparent;color:inherit;border:0;font:inherit;cursor:pointer;padding:0;";
        lab.addEventListener("click", function () { setMsc(row.code); });
        var bar = document.createElement("div");
        bar.className = "mh-bar";
        ["formalized", "partly", "statement-only", "missing"].forEach(function (st) {
          if (!row.counts[st]) return;
          var b = barButton(st, row.counts[st], row.total);
          var status = st;
          b.addEventListener("click", function (ev) {
            ev.stopPropagation();
            document.getElementById("mh-status").value = status;
            document.getElementById("mh-msc").value = row.code;
            document.getElementById("mh-status").dispatchEvent(new Event("input"));
            goStage();
          });
          bar.appendChild(b);
        });
        var n = document.createElement("span");
        n.className = "mh-bar-n";
        n.textContent = String(row.total);
        wrap.appendChild(lab); wrap.appendChild(bar); wrap.appendChild(n);
        mscHost.appendChild(wrap);
      });
    }
    var gbtn = document.getElementById("mh-msc-gaps");
    var abtn = document.getElementById("mh-msc-all");
    function press(which) {
      mode = which;
      if (gbtn) gbtn.setAttribute("aria-pressed", which === "gaps" ? "true" : "false");
      if (abtn) abtn.setAttribute("aria-pressed", which === "all" ? "true" : "false");
      drawMsc();
    }
    if (gbtn && !gbtn.dataset.bound) {
      gbtn.dataset.bound = "1";
      gbtn.addEventListener("click", function () { press("gaps"); });
      abtn.addEventListener("click", function () { press("all"); });
    }
    press("gaps");
  }

  function fmtYear(y) {
    if (y < 0) return Math.abs(y) + " BCE";
    return String(y);
  }
  function datedSpan() {
    var lo = null, hi = null;
    var src = (dateDoc && dateDoc.entries) || {};
    Object.keys(src).forEach(function (id) {
      var y = src[id] && src[id].year;
      if (typeof y !== "number") return;
      if (lo == null || y < lo) lo = y;
      if (hi == null || y > hi) hi = y;
    });
    return { lo: lo, hi: hi };
  }
  function writeSpanNote() {
    var el = document.getElementById("mh-span");
    if (!el) return;
    var span = datedSpan();
    if (span.lo == null || span.hi == null) return;
    el.textContent = "Drag to orbit. Log-scaled paper bars. Dated theorems span " + fmtYear(span.lo) + "–" + fmtYear(span.hi) + ".";
  }
  function maxDatedYear() {
    var hi = null;
    var src = (dateDoc && dateDoc.entries) || {};
    Object.keys(src).forEach(function (id) {
      var y = src[id] && src[id].year;
      if (typeof y === "number" && (hi == null || y > hi)) hi = y;
    });
    return hi == null ? 0 : hi;
  }
  function buildTimeline() {
    var maxYear = maxDatedYear();
    var marks = [-360, 1600, 1800, 1900, 1950, 2000].filter(function (y) { return y < maxYear; });
    if (maxYear) marks.push(maxYear);
    if (marks.length < 2) marks = [maxYear || 0, maxYear || 0];
    var x = 0, lanes = [], ticks = [];
    ticks.push({ year: marks[0], x: 0, label: fmtYear(marks[0]) });
    for (var i = 0; i < marks.length - 1; i++) {
      var span = marks[i + 1] - marks[i];
      var w = span > 400 ? 28 : 18;
      var x1 = x + w;
      lanes.push({ y0: marks[i], y1: marks[i + 1], x0: x, x1: x1 });
      x = x1;
      ticks.push({ year: marks[i + 1], x: x, label: fmtYear(marks[i + 1]) });
    }
    return { lanes: lanes, ticks: ticks, x0: 0, x1: x, maxYear: maxYear };
  }
  function xOnTimeline(tl, year) {
    if (!tl.lanes.length) return 0;
    if (year == null) return tl.x1;
    if (year <= tl.lanes[0].y0) return tl.lanes[0].x0;
    for (var i = 0; i < tl.lanes.length; i++) {
      var lane = tl.lanes[i];
      if (year <= lane.y1) {
        var t = (year - lane.y0) / ((lane.y1 - lane.y0) || 1);
        if (t < 0) t = 0;
        if (t > 1) t = 1;
        return lane.x0 + t * (lane.x1 - lane.x0);
      }
    }
    return tl.x1;
  }
  function depthHeight(c) {
    if (c.unknown) return -3.4;
    return (c.depth || 0) * 2.6;
  }
  function linkDegree(c) {
    return (c.dependsOn ? c.dependsOn.length : 0) + (c.usedBy ? c.usedBy.length : 0);
  }
  function pushLabel(labels, text, x, y, z, color, tick, subjectSlot) {
    labels.push({
      text: text, x: x, y: y, z: z, color: color || "", tick: !!tick,
      subject: subjectSlot != null, slot: subjectSlot
    });
  }
  function layoutActive() {
    var labels = [];
    var xMarks = [], zMarks = [];
    concepts.forEach(function (c) { c.sx = null; c.laneKey = c.kind + ":" + domainIndex(c.msc); });
    if (viewMode === "radial") {
      var sectors = DOMAINS.map(function (d, i) {
        return { a: ((i + 0.5) / DOMAINS.length) * Math.PI * 2, label: d.label, edge: (i / DOMAINS.length) * Math.PI * 2 };
      });
      var rUnknown = 31;
      concepts.forEach(function (c) {
        var j = jitter(c.id || "");
        var ang = sectors[domainIndex(c.msc)].a + j[0] * 0.28;
        var r = c.unknown ? rUnknown + j[1] * 1.4 : 3.4 + (c.depth || 0) * 1.28;
        c.x = Math.cos(ang) * r;
        c.z = Math.sin(ang) * r;
        c.h = Math.log(linkDegree(c) + 1) * 4.4;
      });
      axioms.forEach(function (a, i) {
        var ang = i * Math.PI * 2 / 3;
        a.x = Math.cos(ang) * 0.9;
        a.z = Math.sin(ang) * 0.9;
        a.y = 0.8;
      });
      sectors.forEach(function (s) {
        pushLabel(labels, s.label, Math.cos(s.a) * (rUnknown + 2.2), 4.5, Math.sin(s.a) * (rUnknown + 2.2));
      });
      pushLabel(labels, "kernel", 0, 6.5, 0, "var(--xm-axiom)");
      ground = { radial: true, rMax: rUnknown + 1.5, sectors: sectors, labels: labels, yFloor: 0 };
    } else {
      concepts.forEach(function (c) { c.overlay = false; c.sx = null; });
      if (historyOnly) {
        var tl = buildTimeline();
        var ribbonY = 0.2, ribbonZ = -4;
        concepts.forEach(function (c) {
          var j = jitter(c.id || "");
          var di = domainIndex(c.msc);
          c.x = xOnTimeline(tl, c.year) + j[0] * 0.4;
          c.z = (di - 4) * 8.5 + j[1] * 1.1;
          c.h = 0.8 + (c.unknown ? 0 : Math.min(c.depth || 0, 8) * 0.45);
        });
        axioms.forEach(function (a, i) { a.x = 6 + i * 3; a.z = -2; a.y = 0.4; });
        tl.ticks.forEach(function (tk, i) {
          pushLabel(labels, tk.label, tk.x, ribbonY + (i % 2 ? 3.8 : 2.1), ribbonZ - 1.2, "", true);
        });
        DOMAINS.forEach(function (d, i) {
          pushLabel(labels, d.label, tl.x0, ribbonY, (i - 4) * 8.5, "", false, i);
        });
        ground = {
          yFloor: 0, labels: labels, ticks: tl.ticks, pillars: [],
          ribbon: { x0: tl.x0, x1: tl.x1, y: ribbonY, z: ribbonZ }
        };
      } else {
        var macros = [
          ["General", ["00", "01", "97"]],
          ["Discrete", ["03", "05", "06", "08"]],
          ["Number theory", ["11"]],
          ["Algebra", ["12", "13", "15", "16", "17", "18", "19", "20", "22"]],
          ["Geometry", ["14", "51", "52", "53", "54", "55", "57", "58"]],
          ["Analysis", ["26", "28", "30", "31", "32", "33", "34", "35", "37", "39", "40", "41", "42", "43", "44", "45", "46", "47", "49"]],
          ["Stochastic", ["60", "62", "65", "68"]],
          ["Applied", ["70", "74", "76", "78", "80", "81", "82", "83", "85", "86", "90", "91", "92", "93", "94"]]
        ];
        var byLit = {};
        ((literatureDoc && literatureDoc.branches) || []).forEach(function (b) { byLit[b.code] = b; });
        var maxDocs = 1;
        Object.keys(byLit).forEach(function (k) { if (byLit[k].documents > maxDocs) maxDocs = byLit[k].documents; });
        var logMax = Math.log10(maxDocs + 1) || 1;
        var grouped = {};
        concepts.forEach(function (c) {
          var code = msc2(c.msc);
          if (!byLit[code]) code = "";
          (grouped[code] = grouped[code] || []).push(c);
        });
        var pillars = [];
        var xGap = 5.4, zGap = 13;
        macros.forEach(function (macro, mi) {
          macro[1].forEach(function (code, bi) {
            var lit = byLit[code] || { documents: 0, name: mscNames[code] || "" };
            var h = 16 * Math.log10((lit.documents || 0) + 1) / logMax;
            if (h < 0.8) h = 0.8;
            var x = bi * xGap, z = mi * zGap;
            pillars.push({ code: code, name: lit.name || mscNames[code] || "", x: x, z: z, h: h, documents: lit.documents || 0 });
            (grouped[code] || []).forEach(function (c) {
              var j = jitter(c.id || "");
              c.overlay = true;
              c.x = x + j[0] * 0.9;
              c.z = z + j[1] * 0.9;
              c.h = h + 1.5;
            });
          });
          pushLabel(labels, macro[0], (macro[1].length - 1) * xGap * 0.5, 2.4, mi * zGap - 5);
        });
        var looseX = 12 * xGap, looseZ = 0;
        (grouped[""] || []).forEach(function (c) {
          var j = jitter(c.id || "");
          c.overlay = true;
          c.x = looseX + j[0] * 2;
          c.z = looseZ + j[1] * 2;
          c.h = 3;
        });
        if ((grouped[""] || []).length) pushLabel(labels, "Unclassified", looseX, 2.4, looseZ - 4);
        axioms.forEach(function (a, i) { a.x = -6; a.z = i * 2; a.y = 0.3; });
        ground = { yFloor: 0, labels: labels, pillars: pillars, ticks: [], arcs: [] };
      }
    }
    var note = document.getElementById("mh-date-note");
    if (note && dateDoc) {
      var byIdDate = dateDoc.entries || {};
      var dated = dateDoc.dated || 0;
      var total = dateDoc.entries_total || concepts.length;
      var py = byIdDate.Q11518;
      note.textContent = dated + " of " + total +
        " concepts have a verified year. " + (total - dated) + " have none. " +
        "The gapped timeline places a dated concept at that year. " +
        (py ? ("The Pythagorean theorem (Q11518) is at year " + py.year + ". ") : "") +
        "A Mathlib list date is a formalization year and is not used. " +
        "Cyan is formalized with no sorryAx. Amber is statement only, partly formalized, or uses sorryAx. " +
        "A coral ring is missing. A hollow ring has no extracted walk. Gold is a kernel axiom.";
    }
    writeSpanNote();
  }
  function frameCamera() {
    var x0 = 1e9, x1 = -1e9, y0 = 1e9, y1 = -1e9, z0 = 1e9, z1 = -1e9;
    function take(x, y, z) {
      if (x < x0) x0 = x; if (x > x1) x1 = x;
      if (y < y0) y0 = y; if (y > y1) y1 = y;
      if (z < z0) z0 = z; if (z > z1) z1 = z;
    }
    concepts.forEach(function (c) {
      if (!inView(c)) return;
      take(c.x, (c.h || 0) * (c.overlay || c.status !== "missing" ? 1 : 0.2), c.z);
    });
    if (ground && ground.pillars) {
      ground.pillars.forEach(function (p) { take(p.x, 0, p.z); take(p.x, p.h + 2, p.z); });
    }
    if (ground && ground.ribbon) {
      take(ground.ribbon.x0, ground.ribbon.y, ground.ribbon.z);
      take(ground.ribbon.x1, ground.ribbon.y + 2, ground.ribbon.z);
    }
    if (ground && ground.labels) ground.labels.forEach(function (lab) { take(lab.x, lab.y, lab.z); });
    axioms.forEach(function (a) { take(a.x, a.y || 0, a.z); });
    if (viewMode === "landscape" && historyOnly) {
      x0 -= 12; x1 += 12;
    }
    var sx = Math.max(12, x1 - x0), sy = Math.max(6, y1 - y0), sz = Math.max(12, z1 - z0);
    var yaw = 0.58, pitch = 0.7;
    if (viewMode === "radial") { yaw = 0.36; pitch = 1.0; }
    if (viewMode === "landscape" && historyOnly) { yaw = 0.28; pitch = 1.05; }
    var fovy = 0.75, tan = Math.tan(fovy / 2);
    var rect = canvas.getBoundingClientRect();
    var aspect = Math.max(0.6, rect.width / Math.max(1, rect.height));
    var pw = Math.abs(sx * Math.cos(yaw)) + Math.abs(sz * Math.sin(yaw));
    var ph = Math.abs((sx * Math.sin(yaw) + sz * Math.cos(yaw)) * Math.sin(pitch)) + Math.abs(sy * Math.cos(pitch));
    var fill = historyOnly ? 0.72 : 0.8;
    var dist = Math.max(pw / (2 * tan * aspect * fill), ph / (2 * tan * fill), 14);
    homeCam = {
      yaw: yaw, pitch: pitch, dist: dist,
      tx: (x0 + x1) / 2, ty: y0 + (y1 - y0) * (historyOnly ? 0.4 : 0.45), tz: (z0 + z1) / 2
    };
    cam = { yaw: homeCam.yaw, pitch: homeCam.pitch, dist: homeCam.dist, tx: homeCam.tx, ty: homeCam.ty, tz: homeCam.tz };
  }
  function syncSwitch() {
    var name = activeViewName();
    document.querySelectorAll("#mh-switch [data-view]").forEach(function (btn) {
      var on = btn.getAttribute("data-view") === name;
      btn.setAttribute("aria-pressed", on ? "true" : "false");
      btn.hidden = false;
    });
  }
  function writeViewUrl() {
    var url = new URL(location.href);
    var name = activeViewName();
    if (name === "landscape") url.searchParams.delete("view");
    else url.searchParams.set("view", name);
    history.replaceState(null, "", url.pathname + url.search + url.hash);
  }
  function setView(name) {
    if (name === "radial") { viewMode = "radial"; historyOnly = false; }
    else if (name === "history") { viewMode = "landscape"; historyOnly = true; }
    else { viewMode = "landscape"; historyOnly = false; }
    writeViewUrl();
    layoutActive();
    frameCamera();
    syncSwitch();
    dirty = true;
    schedule();
  }
  function placeHistory() {
    var name = viewFromUrl();
    if (name === "radial") { viewMode = "radial"; historyOnly = false; }
    else if (name === "history") { viewMode = "landscape"; historyOnly = true; }
    else { viewMode = "landscape"; historyOnly = false; }
    var byIdDate = (dateDoc && dateDoc.entries) || {};
    concepts.forEach(function (c) {
      var rec = byIdDate[c.id];
      c.year = rec ? rec.year : null;
      c.yearProperty = rec ? rec.property : "";
    });
    layoutActive();
    frameCamera();
    syncSwitch();
  }

  function boot(g) {
    graph = g;
    axioms = g.axioms || [];
    concepts = g.concepts || [];
    concepts.forEach(function (c) {
      byId[c.id] = c;
      var sn = snippets[c.id];
      if (sn) c.decl = sn.decl || "";
    });
    var depthMax = g.max_depth || 0;
    var d0 = document.getElementById("mh-d0"), d1 = document.getElementById("mh-d1");
    d0.max = d1.max = String(depthMax);
    d1.value = String(depthMax);
    document.getElementById("mh-d1v").textContent = String(depthMax);
    var seen = {};
    concepts.forEach(function (c) { if (c.msc) seen[msc2(c.msc)] = true; });
    var sel = document.getElementById("mh-msc");
    Object.keys(seen).sort().forEach(function (code) {
      var opt = document.createElement("option");
      opt.value = code; opt.textContent = code; sel.appendChild(opt);
    });
    placeHistory();
    showDefaultGaps();
    window.__mh = {
      get frames() { return frames; }, ready: true,
      concepts: concepts.length, axioms: axioms.map(function (a) { return a.name; }),
      view: function () { return viewMode; },
      lines: function () { return lastAudit; },
      pillars: function () { return (ground && ground.pillars) || []; },
      openBranch: function (code) {
        var p = ((ground && ground.pillars) || []).filter(function (x) { return x.code === code; })[0];
        if (p) showBranch(p);
      },
      select: function (id) { select(id, false); goStage(); },
      filterStatus: setStatus,
      filterMsc: setMsc,
      sliceDepth: function (a, b) {
        d0.value = String(a); d1.value = String(b); d0.dispatchEvent(new Event("input"));
      },
      sliceStatus: function (v) {
        document.getElementById("mh-status").value = v;
        document.getElementById("mh-status").dispatchEvent(new Event("input"));
      },
      orbit: function (dy) { cam.yaw += dy; dirty = true; schedule(); },
      plain: function () { return plain && plain.id; },
      spine: function () { return plain && (plain.spine || []).map(function (s) { return s.name; }); },
      elaborated: function () { return plain && plain.elaborated ? (plain.axioms || []) : null; },
      areas: (g.areas || []).map(function (a) { return { name: a.name, x: a.x, major: a.major }; }),
      look: function (x, y, dist) {
        cam.tx = x; cam.ty = y * 3.6; cam.dist = dist; cam.yaw = 0.35; cam.pitch = 0.22;
        targetCam = null; wantPlain = 0; plain = null; plainT = 0;
        panel.hidden = true; panel.textContent = "";
        dirty = true; schedule();
      }
    };
    if (!initGL()) {
      if (fallback) fallback.hidden = false;
      bind();
      renderGaps();
      var hash = decodeURIComponent((location.hash || "").replace(/^#/, ""));
      if (byId[hash]) select(hash, false);
      return;
    }
    bind();
    renderGaps();
    var hash2 = decodeURIComponent((location.hash || "").replace(/^#/, ""));
    if (byId[hash2]) select(hash2, false);
    dirty = true; schedule();
  }

  Promise.all([
    fetch(asset("graph.json")).then(function (r) { if (!r.ok) throw new Error("graph " + r.status); return r.json(); }),
    fetch(asset("data.json")).then(function (r) { return r.ok ? r.json() : { entries: [] }; }),
    fetch(asset("snippets.json")).then(function (r) { return r.ok ? r.json() : {}; }),
    fetch(asset("environment.json")).then(function (r) { return r.ok ? r.json() : { concepts: {} }; }),
    fetch(asset("audit.json")).then(function (r) { return r.ok ? r.json() : null; }),
    fetch(asset("dates.json")).then(function (r) { return r.ok ? r.json() : null; }),
    fetch(asset("canon.json")).then(function (r) { return r.ok ? r.json() : null; }),
    fetch(asset("literature.json")).then(function (r) { return r.ok ? r.json() : null; })
  ]).then(function (parts) {
    entryList = parts[1].entries || [];
    mscNames = parts[1].msc_names || {};
    entryList.forEach(function (e) { entries[e.id] = e; });
    snippets = parts[2] || {};
    envById = (parts[3] && parts[3].concepts) || {};
    auditDoc = parts[4];
    dateDoc = parts[5];
    canonDoc = parts[6];
    literatureDoc = parts[7];
    boot(parts[0]);
  }).catch(function (err) {
    if (fallback) { fallback.hidden = false; fallback.appendChild(el("p", "The graph did not load (" + err.message + ").")); }
  });
})();
