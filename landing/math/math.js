/* 3D import graph for the Mathematics Corpus Hub.
   Nodes and edges come from /math/graph.json. Nothing is laid out as a force blob. */
(function () {
  "use strict";

  var canvas = document.getElementById("mh-graph");
  var labelLayer = document.getElementById("mh-labels");
  var panel = document.getElementById("mh-panel");
  var hitsEl = document.getElementById("mh-hits");
  var fallback = document.getElementById("mh-fallback");
  var flatList = document.getElementById("mh-flat");
  if (!canvas) return;

  var graph = null;
  var entries = {};
  var snippets = {};
  var gl = null;
  var nodes = [];
  var modules = [];
  var concepts = [];
  var byId = {};
  var importers = [];
  var maxDepth = 0;
  var homeCam = null;
  var cam = { yaw: 0.7, pitch: 0.42, dist: 40, tx: 0, ty: 6, tz: 0 };
  var targetCam = null;
  var plain = null;
  var plainT = 0;
  var wantPlain = 0;
  var zoomDetail = false;
  var frames = 0;
  var dirty = true;
  var reduced = false;
  try {
    reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  } catch (err) { /* ignore */ }

  var prog, posBuf, styleBuf, edgeBuf, ringBuf;
  var aPos, aStyle, aEPos, aECol, aEDash;
  var uMVP, uInk, uGap, uSel, uScale, uMVPE, uEdgeScale;

  function cssColor(name, fallbackHex) {
    var raw = getComputedStyle(document.documentElement).getPropertyValue(name).trim();
    var m = /^#([0-9a-f]{6})$/i.exec(raw);
    if (!m) return hex(fallbackHex);
    return hex("#" + m[1]);
  }
  function hex(h) {
    return [
      parseInt(h.slice(1, 3), 16) / 255,
      parseInt(h.slice(3, 5), 16) / 255,
      parseInt(h.slice(5, 7), 16) / 255
    ];
  }
  function palette() {
    var night = document.documentElement.getAttribute("data-theme") !== "day";
    return {
      bg: cssColor("--z-bg", night ? "#0B0B0D" : "#FAFAF7"),
      ink: cssColor("--z-ink", night ? "#F4F2EC" : "#1A1A1A"),
      mute: cssColor("--z-mute", night ? "#A8A49D" : "#4A4843"),
      faint: cssColor("--z-faint", night ? "#2B2A28" : "#D4D1C7"),
      accent: cssColor("--z-accent", night ? "#FFC400" : "#6B4400")
    };
  }

  function mul(a, b) {
    var o = new Float32Array(16);
    for (var c = 0; c < 4; c++) {
      for (var r = 0; r < 4; r++) {
        o[c * 4 + r] = a[r] * b[c * 4] + a[4 + r] * b[c * 4 + 1] +
          a[8 + r] * b[c * 4 + 2] + a[12 + r] * b[c * 4 + 3];
      }
    }
    return o;
  }
  function perspective(fovy, aspect, near, far) {
    var f = 1 / Math.tan(fovy / 2);
    var nf = 1 / (near - far);
    return new Float32Array([
      f / aspect, 0, 0, 0,
      0, f, 0, 0,
      0, 0, (far + near) * nf, -1,
      0, 0, 2 * far * near * nf, 0
    ]);
  }
  function lookAt(eye, center, up) {
    var zx = eye[0] - center[0], zy = eye[1] - center[1], zz = eye[2] - center[2];
    var zl = Math.hypot(zx, zy, zz) || 1;
    zx /= zl; zy /= zl; zz /= zl;
    var xx = up[1] * zz - up[2] * zy;
    var xy = up[2] * zx - up[0] * zz;
    var xz = up[0] * zy - up[1] * zx;
    var xl = Math.hypot(xx, xy, xz) || 1;
    xx /= xl; xy /= xl; xz /= xl;
    var yx = zy * xz - zz * xy;
    var yy = zz * xx - zx * xz;
    var yz = zx * xy - zy * xx;
    return new Float32Array([
      xx, yx, zx, 0,
      xy, yy, zy, 0,
      xz, yz, zz, 0,
      -(xx * eye[0] + xy * eye[1] + xz * eye[2]),
      -(yx * eye[0] + yy * eye[1] + yz * eye[2]),
      -(zx * eye[0] + zy * eye[1] + zz * eye[2]),
      1
    ]);
  }
  function invert4(m) {
    var a = m, o = new Float32Array(16);
    var a00 = a[0], a01 = a[1], a02 = a[2], a03 = a[3];
    var a10 = a[4], a11 = a[5], a12 = a[6], a13 = a[7];
    var a20 = a[8], a21 = a[9], a22 = a[10], a23 = a[11];
    var a30 = a[12], a31 = a[13], a32 = a[14], a33 = a[15];
    var b00 = a00 * a11 - a01 * a10, b01 = a00 * a12 - a02 * a10;
    var b02 = a00 * a13 - a03 * a10, b03 = a01 * a12 - a02 * a11;
    var b04 = a01 * a13 - a03 * a11, b05 = a02 * a13 - a03 * a12;
    var b06 = a20 * a31 - a21 * a30, b07 = a20 * a32 - a22 * a30;
    var b08 = a20 * a33 - a23 * a30, b09 = a21 * a32 - a22 * a31;
    var b10 = a21 * a33 - a23 * a31, b11 = a22 * a33 - a23 * a32;
    var det = b00 * b11 - b01 * b10 + b02 * b09 + b03 * b08 - b04 * b07 + b05 * b06;
    if (!det) return m;
    det = 1 / det;
    o[0] = (a11 * b11 - a12 * b10 + a13 * b09) * det;
    o[1] = (a02 * b10 - a01 * b11 - a03 * b09) * det;
    o[2] = (a31 * b05 - a32 * b04 + a33 * b03) * det;
    o[3] = (a22 * b04 - a21 * b05 - a23 * b03) * det;
    o[4] = (a12 * b08 - a10 * b11 - a13 * b07) * det;
    o[5] = (a00 * b11 - a02 * b08 + a03 * b07) * det;
    o[6] = (a32 * b02 - a30 * b05 - a33 * b01) * det;
    o[7] = (a20 * b05 - a22 * b02 + a23 * b01) * det;
    o[8] = (a10 * b10 - a11 * b08 + a13 * b06) * det;
    o[9] = (a01 * b08 - a00 * b10 - a03 * b06) * det;
    o[10] = (a30 * b04 - a31 * b02 + a33 * b00) * det;
    o[11] = (a21 * b02 - a20 * b04 - a23 * b00) * det;
    o[12] = (a11 * b07 - a10 * b09 - a12 * b06) * det;
    o[13] = (a00 * b09 - a01 * b07 + a02 * b06) * det;
    o[14] = (a31 * b01 - a30 * b03 - a32 * b00) * det;
    o[15] = (a20 * b03 - a21 * b01 + a22 * b00) * det;
    return o;
  }

  function eye() {
    var cp = Math.cos(cam.pitch), sp = Math.sin(cam.pitch);
    return [
      cam.tx + cam.dist * cp * Math.sin(cam.yaw),
      cam.ty + cam.dist * sp,
      cam.tz + cam.dist * cp * Math.cos(cam.yaw)
    ];
  }
  function viewProj() {
    var e = eye();
    var view = lookAt(e, [cam.tx, cam.ty, cam.tz], [0, 1, 0]);
    var aspect = canvas.width / Math.max(1, canvas.height);
    return { mvp: mul(perspective(0.7, aspect, 0.08, 400), view), eye: e };
  }

  function isGap(node) {
    return node.concept && node.status !== "formalized";
  }
  function passes(node) {
    var st = document.getElementById("mh-status").value;
    var kind = document.getElementById("mh-kind").value;
    var msc = document.getElementById("mh-msc").value;
    var d0 = +document.getElementById("mh-d0").value;
    var d1 = +document.getElementById("mh-d1").value;
    if (d0 > d1) { var t = d0; d0 = d1; d1 = t; }
    if (node.concept) {
      if (st === "gap" && node.status === "formalized") return false;
      if (st && st !== "gap" && node.status !== st) return false;
      if (kind && node.kind !== kind) return false;
      if (msc && node.msc !== msc) return false;
      if (node.placed && (node.depth < d0 || node.depth > d1)) return false;
      return true;
    }
    if (!node.placed) return false;
    if (node.depth < d0 || node.depth > d1) return false;
    return true;
  }

  function chainOf(moduleIndex) {
    var path = [];
    var guard = 0;
    var i = moduleIndex;
    while (i != null && guard < 64) {
      path.push(i);
      i = modules[i].parent;
      guard++;
    }
    path.reverse();
    return path;
  }

  function inChain(node) {
    if (!plain) return false;
    if (node.concept) return node.id === plain.id;
    return !!plain.set[node.moduleIndex];
  }

  function layoutNode(node) {
    if (!plain || plainT <= 0) return node.home;
    var flat = null;
    if (node.concept && node.id === plain.id) flat = plain.conceptAt;
    else if (!node.concept && plain.flat[node.moduleIndex]) flat = plain.flat[node.moduleIndex];
    if (!flat) return node.home;
    var t = plainT;
    return [
      node.home[0] + (flat[0] - node.home[0]) * t,
      node.home[1] + (flat[1] - node.home[1]) * t,
      node.home[2] + (flat[2] - node.home[2]) * t
    ];
  }

  function buildPlain(concept) {
    var path = concept.moduleIndex == null ? [] : chainOf(concept.moduleIndex);
    var set = {};
    var flat = {};
    path.forEach(function (idx, n) { set[idx] = true; flat[idx] = [0, n * 1.55, 0]; });
    var mod = concept.moduleIndex == null ? null : modules[concept.moduleIndex];
    var side = 1;
    if (mod) {
      mod.imports.forEach(function (j) {
        if (set[j]) return;
        set[j] = true;
        flat[j] = [3.2, (side % 8) * 1.2, 0.6];
        side++;
      });
      (importers[concept.moduleIndex] || []).forEach(function (j) {
        if (set[j]) return;
        set[j] = true;
        flat[j] = [-3.2, (side % 8) * 1.2, 0.6];
        side++;
      });
    }
    var top = path.length * 1.55;
    return {
      id: concept.id,
      path: path,
      set: set,
      flat: flat,
      conceptAt: [0.9, top + 0.4, 0],
      focus: [0, Math.max(0, top * 0.55), 0]
    };
  }

  function selectConcept(id, fly) {
    var concept = byId[id];
    if (!concept) return;
    plain = buildPlain(concept);
    wantPlain = 1;
    if (reduced) plainT = 1;
    dirty = true;
    var dest = plain.focus;
    targetCam = {
      yaw: cam.yaw,
      pitch: 0.15,
      dist: 16,
      tx: dest[0],
      ty: dest[1],
      tz: dest[2]
    };
    if (!fly || reduced) {
      cam.tx = dest[0]; cam.ty = dest[1]; cam.tz = dest[2];
      cam.dist = 16; cam.pitch = 0.15;
      targetCam = null;
    }
    showPanel(concept);
    showFlat(concept);
    location.hash = encodeURIComponent(id);
    schedule();
  }

  function clearSelection() {
    plain = null;
    wantPlain = 0;
    if (reduced) plainT = 0;
    targetCam = {
      yaw: homeCam.yaw, pitch: homeCam.pitch, dist: homeCam.dist,
      tx: homeCam.tx, ty: homeCam.ty, tz: homeCam.tz
    };
    panel.hidden = true;
    panel.textContent = "";
    if (location.hash) history.replaceState(null, "", location.pathname + location.search);
    dirty = true;
    schedule();
  }

  function el(tag, cls, text) {
    var n = document.createElement(tag);
    if (cls) n.className = cls;
    if (text != null) n.textContent = text;
    return n;
  }
  function safeUrl(value) {
    try {
      var url = new URL(value, location.origin);
      if (url.protocol === "https:" || url.protocol === "http:") return url.href;
    } catch (err) { /* ignore */ }
    return "";
  }

  function showFlat(concept) {
    if (!flatList) return;
    flatList.textContent = "";
    if (!plain) return;
    plain.path.forEach(function (idx) {
      var m = modules[idx];
      var li = el("li", "", "depth " + m.depth + "  " + m.name);
      flatList.appendChild(li);
    });
    var self = el("li", "", concept.title + "  ·  " + concept.status);
    flatList.appendChild(self);
  }

  function showPanel(concept) {
    var entry = entries[concept.id] || {};
    var snip = snippets[concept.id];
    panel.hidden = false;
    panel.textContent = "";
    panel.appendChild(el("p", "kicker", concept.id));
    panel.appendChild(el("h2", "", concept.title || entry.title || concept.id));
    var status = (entry.formalization_status || concept.status || "").replace("statement-only", "statement only");
    panel.appendChild(el("p", "", status + (concept.kind ? " · " + concept.kind : "")));
    if (!concept.placed) {
      panel.appendChild(el("p", "", "Unplaced gap. The declaration was not found in the pinned checkouts, so this node has no import edge and no depth."));
    }
    panel.appendChild(el("h3", "", "Lean"));
    if (snip && snip.code) {
      panel.appendChild(el("p", "", snip.origin + "  " + snip.path + ":" + snip.line));
      panel.appendChild(el("pre", "", snip.code));
    } else {
      panel.appendChild(el("p", "", "Source was not found for this entry at the pinned commits."));
    }
    var mod = concept.moduleIndex == null ? null : modules[concept.moduleIndex];
    if (mod) {
      panel.appendChild(el("h3", "", "Depends on (imports)"));
      var down = document.createElement("ul");
      if (!mod.imports.length) down.appendChild(el("li", "", "No in-repo import. This module is a root: it depends on Lean core, which is not drawn."));
      mod.imports.forEach(function (j) {
        var b = document.createElement("button");
        b.type = "button";
        b.textContent = modules[j].name;
        b.addEventListener("click", function () { selectModule(j); });
        var li = document.createElement("li");
        li.appendChild(b);
        down.appendChild(li);
      });
      panel.appendChild(down);
      panel.appendChild(el("h3", "", "Used by (imported by)"));
      var up = document.createElement("ul");
      var users = importers[concept.moduleIndex] || [];
      if (!users.length) up.appendChild(el("li", "", "Nothing in this checkout imports it."));
      users.slice(0, 24).forEach(function (j) {
        var b = document.createElement("button");
        b.type = "button";
        b.textContent = modules[j].name;
        b.addEventListener("click", function () { selectModule(j); });
        var li = document.createElement("li");
        li.appendChild(b);
        up.appendChild(li);
      });
      if (users.length > 24) up.appendChild(el("li", "", (users.length - 24) + " more"));
      panel.appendChild(up);
      panel.appendChild(el("h3", "", "Shortest path from a root"));
      var ol = document.createElement("ol");
      plain.path.forEach(function (idx) {
        ol.appendChild(el("li", "", modules[idx].name));
      });
      panel.appendChild(ol);
    }
    var links = entry.links || [];
    if (links.length) {
      panel.appendChild(el("h3", "", "Literature and evidence links"));
      var ul = document.createElement("ul");
      links.forEach(function (link) {
        var href = safeUrl(link.url);
        if (!href) return;
        var a = document.createElement("a");
        a.href = href;
        a.rel = "external";
        a.textContent = link.label || href;
        var li = document.createElement("li");
        li.appendChild(a);
        ul.appendChild(li);
      });
      panel.appendChild(ul);
    }
    if (entry.authors && entry.authors.length) {
      panel.appendChild(el("h3", "", "Authors, as the source wrote them"));
      panel.appendChild(el("p", "", entry.authors.join("; ")));
    }
    var close = el("button", "", "Show the whole map");
    close.type = "button";
    close.id = "p-close";
    close.addEventListener("click", clearSelection);
    panel.appendChild(close);
    if (fallback) fallback.hidden = !!gl;
  }

  function selectModule(index) {
    var hosted = concepts.filter(function (c) { return c.moduleIndex === index; })[0];
    if (hosted) selectConcept(hosted.id, true);
  }

  function search(q) {
    q = q.trim().toLowerCase();
    hitsEl.textContent = "";
    if (!q) { hitsEl.hidden = true; return; }
    var found = [];
    for (var i = 0; i < concepts.length && found.length < 8; i++) {
      var c = concepts[i];
      var blob = ((c.title || "") + "\n" + (c.decl || "") + "\n" + c.id).toLowerCase();
      if (blob.indexOf(q) !== -1) found.push(c);
    }
    if (!found.length) {
      hitsEl.hidden = false;
      hitsEl.appendChild(el("li", "", "No concept matches."));
      return;
    }
    hitsEl.hidden = false;
    found.forEach(function (c) {
      var b = document.createElement("button");
      b.type = "button";
      b.textContent = c.title + "  ·  " + c.status;
      b.addEventListener("click", function () {
        hitsEl.hidden = true;
        selectConcept(c.id, true);
      });
      var li = document.createElement("li");
      li.appendChild(b);
      hitsEl.appendChild(li);
    });
  }

  function compile(type, src) {
    var sh = gl.createShader(type);
    gl.shaderSource(sh, src);
    gl.compileShader(sh);
    if (!gl.getShaderParameter(sh, gl.COMPILE_STATUS)) {
      throw new Error(gl.getShaderInfoLog(sh));
    }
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

  var POINT_VS = [
    "attribute vec3 aPos;",
    "attribute vec3 aStyle;",
    "uniform mat4 uMVP;",
    "uniform float uScale;",
    "varying vec3 vStyle;",
    "void main(){",
    "  gl_Position = uMVP * vec4(aPos, 1.0);",
    "  float kind = aStyle.z;",
    "  float gap = aStyle.x;",
    "  float sel = aStyle.y;",
    "  float size = kind < 0.5 ? 3.2 : (gap > 0.5 ? 8.0 : 5.5);",
    "  if (sel > 0.5) size = 16.0;",
    "  gl_PointSize = size * uScale;",
    "  vStyle = aStyle;",
    "}"
  ].join("\n");
  var POINT_FS = [
    "precision mediump float;",
    "varying vec3 vStyle;",
    "uniform vec3 uInk;",
    "uniform vec3 uGap;",
    "uniform vec3 uSel;",
    "uniform vec3 uMute;",
    "void main(){",
    "  if (vStyle.y < -0.5) discard;",
    "  vec2 p = gl_PointCoord * 2.0 - 1.0;",
    "  float r = dot(p, p);",
    "  if (r > 1.0) discard;",
    "  float gap = vStyle.x;",
    "  float sel = vStyle.y;",
    "  float kind = vStyle.z;",
    "  if (gap > 0.5 && r < 0.42) discard;",
    "  vec3 col = sel > 0.5 ? uSel : (gap > 0.5 ? uGap : (kind < 0.5 ? uMute : uInk));",
    "  float alpha = sel > 0.5 ? 1.0 : (sel < 0.15 ? 0.07 : (gap > 0.5 ? 0.92 : 0.8));",
    "  gl_FragColor = vec4(col, alpha);",
    "}"
  ].join("\n");
  var LINE_VS = [
    "attribute vec3 aPos;",
    "attribute vec4 aCol;",
    "attribute float aDash;",
    "uniform mat4 uMVP;",
    "varying vec4 vCol;",
    "varying float vDash;",
    "void main(){",
    "  gl_Position = uMVP * vec4(aPos, 1.0);",
    "  vCol = aCol;",
    "  vDash = aDash;",
    "}"
  ].join("\n");
  var LINE_FS = [
    "precision mediump float;",
    "varying vec4 vCol;",
    "varying float vDash;",
    "void main(){",
    "  if (vDash > 0.5 && mod(gl_FragCoord.x + gl_FragCoord.y, 8.0) < 4.0) discard;",
    "  gl_FragColor = vCol;",
    "}"
  ].join("\n");

  function initGL() {
    gl = canvas.getContext("webgl", { antialias: false, alpha: false, premultipliedAlpha: false });
    if (!gl) return false;
    var p = program(POINT_VS, POINT_FS);
    prog = { point: p, line: program(LINE_VS, LINE_FS) };
    aPos = gl.getAttribLocation(p, "aPos");
    aStyle = gl.getAttribLocation(p, "aStyle");
    uMVP = gl.getUniformLocation(p, "uMVP");
    uInk = gl.getUniformLocation(p, "uInk");
    uGap = gl.getUniformLocation(p, "uGap");
    uSel = gl.getUniformLocation(p, "uSel");
    prog.uMute = gl.getUniformLocation(p, "uMute");
    uScale = gl.getUniformLocation(p, "uScale");
    uMVPE = gl.getUniformLocation(prog.line, "uMVP");
    aEPos = gl.getAttribLocation(prog.line, "aPos");
    aECol = gl.getAttribLocation(prog.line, "aCol");
    aEDash = gl.getAttribLocation(prog.line, "aDash");
    posBuf = gl.createBuffer();
    styleBuf = gl.createBuffer();
    edgeBuf = gl.createBuffer();
    ringBuf = gl.createBuffer();
    gl.enable(gl.BLEND);
    gl.blendFunc(gl.SRC_ALPHA, gl.ONE_MINUS_SRC_ALPHA);
    return true;
  }

  function uploadPoints() {
    var pos = new Float32Array(nodes.length * 3);
    var style = new Float32Array(nodes.length * 3);
    for (var i = 0; i < nodes.length; i++) {
      var n = nodes[i];
      var p = layoutNode(n);
      n.x = p[0]; n.y = p[1]; n.z = p[2];
      pos[i * 3] = p[0]; pos[i * 3 + 1] = p[1]; pos[i * 3 + 2] = p[2];
      var hidden = !passes(n);
      var sel = hidden ? -1 : (plain && plainT > 0.02 ? (inChain(n) ? 1 : 0.05) : 0.5);
      style[i * 3] = isGap(n) ? 1 : 0;
      style[i * 3 + 1] = sel;
      style[i * 3 + 2] = n.concept ? 1 : 0;
    }
    gl.bindBuffer(gl.ARRAY_BUFFER, posBuf);
    gl.bufferData(gl.ARRAY_BUFFER, pos, gl.DYNAMIC_DRAW);
    gl.bindBuffer(gl.ARRAY_BUFFER, styleBuf);
    gl.bufferData(gl.ARRAY_BUFFER, style, gl.DYNAMIC_DRAW);
  }

  function pushEdge(arr, a, b, col, dash) {
    arr.push(a.x, a.y, a.z, col[0], col[1], col[2], col[3], dash);
    arr.push(b.x, b.y, b.z, col[0], col[1], col[2], col[3], dash);
  }

  function uploadEdges(colors) {
    var data = [];
    var accent = [colors.accent[0], colors.accent[1], colors.accent[2], 0.95];
    var faint = [colors.faint[0], colors.faint[1], colors.faint[2], 0.55];
    var detail = cam.dist < (homeCam ? homeCam.dist * 0.72 : 30);
    if (plain && plainT > 0.05) {
      for (var i = 1; i < plain.path.length; i++) {
        pushEdge(data, nodes[plain.path[i - 1]], nodes[plain.path[i]], accent, 0);
      }
      if (plain.path.length) {
        var host = nodes[plain.path[plain.path.length - 1]];
        var concept = byId[plain.id];
        if (concept) pushEdge(data, host, concept, isGap(concept) ? accent : accent, isGap(concept) ? 1 : 0);
      }
    } else {
      for (var m = 0; m < modules.length; m++) {
        var mod = modules[m];
        if (!passes(mod)) continue;
        var targets = detail ? mod.imports : (mod.parent == null ? [] : [mod.parent]);
        for (var k = 0; k < targets.length; k++) {
          var other = modules[targets[k]];
          if (!passes(other)) continue;
          pushEdge(data, mod, other, faint, 0);
        }
      }
      for (var c = 0; c < concepts.length; c++) {
        var concept = concepts[c];
        if (!passes(concept) || concept.moduleIndex == null) continue;
        var hostNode = modules[concept.moduleIndex];
        if (!passes(hostNode)) continue;
        pushEdge(data, hostNode, concept, isGap(concept) ? accent : faint, isGap(concept) ? 1 : 0);
      }
    }
    edgeBuf.count = data.length / 8;
    gl.bindBuffer(gl.ARRAY_BUFFER, edgeBuf);
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(data), gl.DYNAMIC_DRAW);
  }

  function uploadRings(colors) {
    var data = [];
    var seen = {};
    var col = [colors.faint[0], colors.faint[1], colors.faint[2], 0.9];
    modules.forEach(function (m) {
      if (!m.placed || seen[m.depth]) return;
      seen[m.depth] = m;
    });
    Object.keys(seen).forEach(function (d) {
      var m = seen[d];
      var rad = 0, n = 0;
      modules.forEach(function (o) {
        if (o.depth === m.depth && o.placed) {
          rad += Math.hypot(o.home[0], o.home[2]);
          n++;
        }
      });
      rad = n ? rad / n : 8;
      var y = m.home[1];
      var steps = 72;
      for (var s = 0; s < steps; s++) {
        var a0 = (s / steps) * Math.PI * 2;
        var a1 = ((s + 1) / steps) * Math.PI * 2;
        data.push(Math.cos(a0) * rad, y, Math.sin(a0) * rad, col[0], col[1], col[2], col[3], 0);
        data.push(Math.cos(a1) * rad, y, Math.sin(a1) * rad, col[0], col[1], col[2], col[3], 0);
      }
    });
    ringBuf.count = data.length / 8;
    gl.bindBuffer(gl.ARRAY_BUFFER, ringBuf);
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(data), gl.STATIC_DRAW);
  }

  function drawEdges(buf, count, mvp, colors) {
    if (!count) return;
    gl.useProgram(prog.line);
    gl.uniformMatrix4fv(uMVPE, false, mvp);
    gl.bindBuffer(gl.ARRAY_BUFFER, buf);
    gl.enableVertexAttribArray(aEPos);
    gl.vertexAttribPointer(aEPos, 3, gl.FLOAT, false, 32, 0);
    gl.enableVertexAttribArray(aECol);
    gl.vertexAttribPointer(aECol, 4, gl.FLOAT, false, 32, 12);
    gl.enableVertexAttribArray(aEDash);
    gl.vertexAttribPointer(aEDash, 1, gl.FLOAT, false, 32, 28);
    var col = gl.getUniformLocation(prog.line, "uTint");
    if (col) gl.uniform3fv(col, colors.faint);
    gl.drawArrays(gl.LINES, 0, count);
  }

  var geomKey = "";
  function draw() {
    frames++;
    var colors = palette();
    resize();
    gl.viewport(0, 0, canvas.width, canvas.height);
    gl.clearColor(colors.bg[0], colors.bg[1], colors.bg[2], 1);
    gl.clear(gl.COLOR_BUFFER_BIT);
    var movingPlain = plain && Math.abs(plainT - wantPlain) > 0.01;
    var detail = cam.dist < (homeCam ? homeCam.dist * 0.72 : 30);
    var key = [
      document.getElementById("mh-status").value,
      document.getElementById("mh-kind").value,
      document.getElementById("mh-msc").value,
      document.getElementById("mh-d0").value,
      document.getElementById("mh-d1").value,
      detail ? "near" : "far",
      plain ? plain.id : "",
      movingPlain ? "move" : "still",
      document.documentElement.getAttribute("data-theme") || ""
    ].join("|");
    if (key !== geomKey || movingPlain) {
      uploadPoints();
      uploadEdges(colors);
      if (!(plain && plainT > 0.05)) uploadRings(colors);
      geomKey = movingPlain ? "" : key;
    }
    var vp = viewProj();
    if (!(plain && plainT > 0.05)) drawEdges(ringBuf, ringBuf.count, vp.mvp, colors);
    drawEdges(edgeBuf, edgeBuf.count, vp.mvp, colors);
    gl.useProgram(prog.point);
    gl.uniformMatrix4fv(uMVP, false, vp.mvp);
    gl.uniform3fv(uInk, colors.ink);
    gl.uniform3fv(uGap, colors.accent);
    gl.uniform3fv(uSel, colors.accent);
    gl.uniform3fv(prog.uMute, colors.mute);
    var scale = Math.min(canvas.width, canvas.height) / 900;
    var px = Math.max(0.7, scale) * (window.devicePixelRatio || 1);
    var maxPoint = gl.getParameter(gl.ALIASED_POINT_SIZE_RANGE)[1] || 64;
    if (16 * px > maxPoint) px = maxPoint / 16;
    gl.uniform1f(uScale, px);
    gl.bindBuffer(gl.ARRAY_BUFFER, posBuf);
    gl.enableVertexAttribArray(aPos);
    gl.vertexAttribPointer(aPos, 3, gl.FLOAT, false, 12, 0);
    gl.bindBuffer(gl.ARRAY_BUFFER, styleBuf);
    gl.enableVertexAttribArray(aStyle);
    gl.vertexAttribPointer(aStyle, 3, gl.FLOAT, false, 12, 0);
    gl.drawArrays(gl.POINTS, 0, nodes.length);
    placeLabels(vp.mvp);
  }

  function placeLabels(mvp) {
    labelLayer.textContent = "";
    if (!plain || plainT < 0.45) {
      var seen = {};
      modules.forEach(function (m) {
        if (!m.placed || seen[m.depth] || !passes(m)) return;
        seen[m.depth] = m;
      });
      Object.keys(seen).forEach(function (d) {
        var m = seen[d];
        var s = project(mvp, m.home[0] - Math.hypot(m.home[0], m.home[2]), m.home[1], 0);
        if (!s) return;
        var span = document.createElement("span");
        span.textContent = "depth " + d;
        span.style.left = s[0] + "px";
        span.style.top = s[1] + "px";
        span.style.color = "var(--z-mute)";
        labelLayer.appendChild(span);
      });
      return;
    }
    plain.path.forEach(function (idx) {
      var n = nodes[idx];
      var s = project(mvp, n.x, n.y, n.z);
      if (!s) return;
      var span = document.createElement("span");
      span.textContent = modules[idx].name.replace(/^Mathlib\./, "").replace(/^FormalConjectures\./, "");
      span.style.left = s[0] + "px";
      span.style.top = s[1] + "px";
      labelLayer.appendChild(span);
    });
    var concept = byId[plain.id];
    if (concept) {
      var s2 = project(mvp, concept.x, concept.y, concept.z);
      if (s2) {
        var span2 = document.createElement("span");
        span2.textContent = concept.title;
        span2.style.left = s2[0] + "px";
        span2.style.top = s2[1] + "px";
        labelLayer.appendChild(span2);
      }
    }
  }
  function project(mvp, x, y, z) {
    var cx = mvp[0] * x + mvp[4] * y + mvp[8] * z + mvp[12];
    var cy = mvp[1] * x + mvp[5] * y + mvp[9] * z + mvp[13];
    var cw = mvp[3] * x + mvp[7] * y + mvp[11] * z + mvp[15];
    if (cw <= 0.05) return null;
    var nx = cx / cw, ny = cy / cw;
    var rect = canvas.getBoundingClientRect();
    return [(nx * 0.5 + 0.5) * rect.width, (1 - (ny * 0.5 + 0.5)) * rect.height];
  }

  function resize() {
    var rect = canvas.getBoundingClientRect();
    var dpr = Math.min(window.devicePixelRatio || 1, 2);
    var w = Math.max(2, Math.floor(rect.width * dpr));
    var h = Math.max(2, Math.floor(rect.height * dpr));
    if (canvas.width !== w || canvas.height !== h) {
      canvas.width = w;
      canvas.height = h;
    }
  }

  function pick(ev) {
    var rect = canvas.getBoundingClientRect();
    var ndx = ((ev.clientX - rect.left) / rect.width) * 2 - 1;
    var ndy = 1 - ((ev.clientY - rect.top) / rect.height) * 2;
    var vp = viewProj();
    var inv = invert4(vp.mvp);
    function unproj(x, y, z) {
      var w = inv[3] * x + inv[7] * y + inv[11] * z + inv[15];
      return [
        (inv[0] * x + inv[4] * y + inv[8] * z + inv[12]) / w,
        (inv[1] * x + inv[5] * y + inv[9] * z + inv[13]) / w,
        (inv[2] * x + inv[6] * y + inv[10] * z + inv[14]) / w
      ];
    }
    var a = unproj(ndx, ndy, -1);
    var b = unproj(ndx, ndy, 1);
    var dir = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    var dl = Math.hypot(dir[0], dir[1], dir[2]) || 1;
    dir = [dir[0] / dl, dir[1] / dl, dir[2] / dl];
    var best = null;
    var bestD = 0.55;
    concepts.forEach(function (n) {
      if (!passes(n)) return;
      if (plain && plainT > 0.5 && !inChain(n)) return;
      var ox = a[0] - n.x, oy = a[1] - n.y, oz = a[2] - n.z;
      var t = -(ox * dir[0] + oy * dir[1] + oz * dir[2]);
      var dx = ox + dir[0] * t, dy = oy + dir[1] * t, dz = oz + dir[2] * t;
      var dist = Math.hypot(dx, dy, dz);
      if (dist < bestD) { bestD = dist; best = n; }
    });
    if (best) selectConcept(best.id, true);
  }

  function tick() {
    var moving = false;
    if (targetCam) {
      ["yaw", "pitch", "dist", "tx", "ty", "tz"].forEach(function (k) {
        cam[k] += (targetCam[k] - cam[k]) * (reduced ? 1 : 0.12);
        if (Math.abs(targetCam[k] - cam[k]) > 0.01) moving = true;
      });
      if (!moving) targetCam = null;
    }
    if (Math.abs(plainT - wantPlain) > 0.01) {
      plainT += (wantPlain - plainT) * (reduced ? 1 : 0.14);
      moving = true;
    } else plainT = wantPlain;
    if (gl && (dirty || moving)) {
      draw();
      dirty = false;
    }
    if (moving || dirty) requestAnimationFrame(tick);
    else raf = 0;
  }
  var raf = 0;
  function schedule() {
    if (!raf) raf = requestAnimationFrame(tick);
  }

  function bind() {
    var drag = null;
    canvas.addEventListener("pointerdown", function (ev) {
      drag = { x: ev.clientX, y: ev.clientY, yaw: cam.yaw, pitch: cam.pitch, tx: cam.tx, ty: cam.ty, moved: false };
      canvas.setPointerCapture(ev.pointerId);
    });
    canvas.addEventListener("pointermove", function (ev) {
      if (!drag) return;
      var dx = ev.clientX - drag.x, dy = ev.clientY - drag.y;
      if (Math.hypot(dx, dy) > 3) drag.moved = true;
      if (ev.shiftKey || ev.buttons === 2) {
        cam.tx = drag.tx - dx * 0.02;
        cam.ty = drag.ty + dy * 0.02;
      } else {
        cam.yaw = drag.yaw - dx * 0.005;
        cam.pitch = Math.max(-1.2, Math.min(1.2, drag.pitch + dy * 0.005));
      }
      targetCam = null;
      dirty = true;
      schedule();
    });
    canvas.addEventListener("pointerup", function (ev) {
      if (drag && !drag.moved) pick(ev);
      drag = null;
    });
    canvas.addEventListener("contextmenu", function (ev) { ev.preventDefault(); });
    canvas.addEventListener("wheel", function (ev) {
      ev.preventDefault();
      cam.dist = Math.max(4, Math.min(160, cam.dist * (ev.deltaY > 0 ? 1.08 : 0.92)));
      targetCam = null;
      dirty = true;
      schedule();
    }, { passive: false });
    canvas.addEventListener("keydown", function (ev) {
      if (ev.key === "ArrowLeft") cam.yaw -= 0.08;
      else if (ev.key === "ArrowRight") cam.yaw += 0.08;
      else if (ev.key === "ArrowUp") cam.pitch = Math.min(1.2, cam.pitch + 0.06);
      else if (ev.key === "ArrowDown") cam.pitch = Math.max(-1.2, cam.pitch - 0.06);
      else if (ev.key === "+" || ev.key === "=") cam.dist = Math.max(4, cam.dist * 0.9);
      else if (ev.key === "-" || ev.key === "_") cam.dist = Math.min(160, cam.dist * 1.1);
      else if (ev.key === "Escape") { clearSelection(); return; }
      else return;
      ev.preventDefault();
      targetCam = null;
      dirty = true;
      schedule();
    });
    var q = document.getElementById("mh-q");
    q.addEventListener("input", function () { search(q.value); });
    q.addEventListener("keydown", function (ev) {
      if (ev.key === "Enter") {
        var first = hitsEl.querySelector("button");
        if (first) first.click();
      } else if (ev.key === "Escape") {
        q.value = "";
        hitsEl.hidden = true;
      }
    });
    document.addEventListener("keydown", function (ev) {
      if (ev.key === "/" && document.activeElement !== q) {
        ev.preventDefault();
        q.focus();
      }
    });
    ["mh-status", "mh-kind", "mh-msc", "mh-d0", "mh-d1"].forEach(function (id) {
      document.getElementById(id).addEventListener("input", function () {
        document.getElementById("mh-d0v").textContent = document.getElementById("mh-d0").value;
        document.getElementById("mh-d1v").textContent = document.getElementById("mh-d1").value;
        dirty = true;
        schedule();
      });
    });
    document.getElementById("mh-reset").addEventListener("click", function () {
      document.getElementById("mh-status").value = "";
      document.getElementById("mh-kind").value = "";
      document.getElementById("mh-msc").value = "";
      document.getElementById("mh-d0").value = "0";
      document.getElementById("mh-d1").value = String(maxDepth);
      document.getElementById("mh-d0v").textContent = "0";
      document.getElementById("mh-d1v").textContent = String(maxDepth);
      clearSelection();
    });
    new MutationObserver(function () { dirty = true; schedule(); })
      .observe(document.documentElement, { attributes: true, attributeFilter: ["data-theme"] });
    window.addEventListener("resize", function () { dirty = true; schedule(); });
  }

  function boot(g) {
    graph = g;
    modules = g.modules.map(function (m, i) {
      return {
        home: [m.x, m.y, m.z], x: m.x, y: m.y, z: m.z,
        concept: false, placed: m.placed, depth: m.depth, status: "module",
        name: m.name, parent: m.parent, imports: m.imports || [],
        moduleIndex: i, id: null, kind: "", msc: "", title: m.name
      };
    });
    concepts = g.concepts.map(function (c) {
      return {
        home: [c.x, c.y, c.z], x: c.x, y: c.y, z: c.z,
        concept: true, placed: c.placed, depth: c.depth, status: c.status,
        kind: c.kind, msc: c.msc || "", id: c.id, title: c.title,
        moduleIndex: c.module,
        decl: (snippets[c.id] && snippets[c.id].decl) || ""
      };
    });
    nodes = modules.concat(concepts);
    concepts.forEach(function (c) { byId[c.id] = c; });
    importers = modules.map(function () { return []; });
    modules.forEach(function (m, i) {
      m.imports.forEach(function (j) { if (importers[j]) importers[j].push(i); });
    });
    maxDepth = g.max_depth || 0;
    var d0 = document.getElementById("mh-d0");
    var d1 = document.getElementById("mh-d1");
    d0.max = d1.max = String(maxDepth);
    d1.value = String(maxDepth);
    document.getElementById("mh-d1v").textContent = String(maxDepth);
    var msc = {};
    concepts.forEach(function (c) { if (c.msc) msc[c.msc] = true; });
    var sel = document.getElementById("mh-msc");
    Object.keys(msc).sort().forEach(function (code) {
      var opt = document.createElement("option");
      opt.value = code;
      opt.textContent = code;
      sel.appendChild(opt);
    });
    var ys = modules.filter(function (m) { return m.placed; }).map(function (m) { return m.y; });
    var mid = ys.length ? ys.reduce(function (a, b) { return a + b; }, 0) / ys.length : 4;
    homeCam = { yaw: 0.65, pitch: 0.38, dist: 48, tx: 0, ty: mid, tz: 0 };
    cam = { yaw: homeCam.yaw, pitch: homeCam.pitch, dist: homeCam.dist, tx: 0, ty: mid, tz: 0 };
    if (!initGL()) {
      if (fallback) fallback.hidden = false;
      var hash = decodeURIComponent((location.hash || "").replace(/^#/, ""));
      if (byId[hash]) selectConcept(hash, false);
      return;
    }
    bind();
    var hash2 = decodeURIComponent((location.hash || "").replace(/^#/, ""));
    if (byId[hash2]) selectConcept(hash2, false);
    dirty = true;
    schedule();
    window.__mh = {
      get frames() { return frames; },
      ready: true,
      concepts: concepts.length,
      modules: modules.length,
      select: function (id) { selectConcept(id, false); },
      sliceDepth: function (a, b) {
        document.getElementById("mh-d0").value = String(a);
        document.getElementById("mh-d1").value = String(b);
        document.getElementById("mh-d0").dispatchEvent(new Event("input"));
      },
      sliceStatus: function (value) {
        document.getElementById("mh-status").value = value;
        document.getElementById("mh-status").dispatchEvent(new Event("input"));
      },
      orbit: function (dyaw) { cam.yaw += dyaw; dirty = true; schedule(); },
      plain: function () { return plain && plain.id; },
      cam: function () { return { yaw: cam.yaw, dist: cam.dist }; }
    };
  }

  Promise.all([
    fetch("/math/graph.json").then(function (r) { if (!r.ok) throw new Error("graph " + r.status); return r.json(); }),
    fetch("/math/data.json").then(function (r) { return r.ok ? r.json() : { entries: [] }; }),
    fetch("/math/snippets.json").then(function (r) { return r.ok ? r.json() : {}; })
  ]).then(function (parts) {
    (parts[1].entries || []).forEach(function (entry) { entries[entry.id] = entry; });
    snippets = parts[2] || {};
    boot(parts[0]);
  }).catch(function (err) {
    if (fallback) {
      fallback.hidden = false;
      fallback.appendChild(el("p", "", "The graph did not load (" + err.message + ")."));
    }
  });
})();
