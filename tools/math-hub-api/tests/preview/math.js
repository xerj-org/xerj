(function () {
  "use strict";
  var canvas = document.getElementById("mh-graph");
  var panel = document.getElementById("mh-panel");
  var hitsEl = document.getElementById("mh-hits");
  var scriptSrc = document.currentScript && document.currentScript.src;
  function asset(name) {
    return scriptSrc ? new URL(name, scriptSrc).href : name;
  }
  var concepts = [];
  var byId = {};
  var envById = {};
  var gl = null;
  var frames = 0;
  var state = { axioms: null, labels: null };

  function el(tag, text) {
    var node = document.createElement(tag);
    if (text != null) node.textContent = text;
    return node;
  }

  function draw() {
    var rect = canvas.getBoundingClientRect();
    var width = Math.max(2, Math.floor(rect.width || canvas.clientWidth || 640));
    var height = Math.max(2, Math.floor(rect.height || canvas.clientHeight || 480));
    canvas.width = width;
    canvas.height = height;
    if (!gl) {
      gl = canvas.getContext("webgl", { alpha: false, antialias: false, preserveDrawingBuffer: true });
      if (!gl) throw new Error("WebGL context missing");
    }
    gl.viewport(0, 0, canvas.width, canvas.height);
    gl.disable(gl.SCISSOR_TEST);
    gl.clearColor(0.043, 0.043, 0.051, 1);
    gl.clear(gl.COLOR_BUFFER_BIT);
    gl.enable(gl.SCISSOR_TEST);
    gl.scissor(0, 0, Math.max(8, Math.floor(canvas.width / 3)), Math.max(8, Math.floor(canvas.height / 2)));
    gl.clearColor(1, 0.769, 0, 1);
    gl.clear(gl.COLOR_BUFFER_BIT);
    gl.disable(gl.SCISSOR_TEST);
    frames += 1;
  }

  function show(id) {
    var concept = byId[id];
    var env = envById[id];
    if (!concept) return;
    panel.hidden = false;
    panel.textContent = "";
    panel.appendChild(el("p", concept.id));
    panel.appendChild(el("h2", concept.title));
    if (env) {
      panel.appendChild(el("h3", "Elaborated by Lean"));
      var axioms = (env.axioms || []).join(", ");
      panel.appendChild(el("p", "Axiom closure of " + env.decl + " (" + env.kind + "): " + axioms + ". Read from the olean with collectAxioms. Not a name match."));
      state.axioms = (env.axioms || []).slice();
      state.labels = (env.axioms || []).map(function (name) { return "axiom  " + name; }).concat([env.decl]);
    } else {
      state.axioms = null;
      state.labels = (concept.spine || []).map(function (step) { return step.name; });
    }
    panel.appendChild(el("h3", env ? "Name match, not the elaborated proof" : "Path down to an axiom"));
    var list = el("ol");
    (concept.spine || []).forEach(function (step) { list.appendChild(el("li", step.name)); });
    panel.appendChild(list);
  }

  function search(raw) {
    hitsEl.textContent = "";
    var query = raw.trim().toLowerCase();
    if (!query) {
      hitsEl.hidden = true;
      return;
    }
    var found = [];
    for (var i = 0; i < concepts.length && found.length < 8; i++) {
      var concept = concepts[i];
      var blob = (concept.title + "\n" + concept.id).toLowerCase();
      if (blob.indexOf(query) !== -1) found.push(concept);
    }
    hitsEl.hidden = false;
    if (!found.length) {
      hitsEl.appendChild(el("li", "No concept matches."));
      return;
    }
    found.forEach(function (concept) {
      var button = el("button", concept.title + "  ·  " + concept.status);
      button.type = "button";
      button.addEventListener("click", function () {
        hitsEl.hidden = true;
        show(concept.id);
      });
      var item = el("li");
      item.appendChild(button);
      hitsEl.appendChild(item);
    });
  }

  function bind() {
    document.getElementById("mh-q").addEventListener("input", function (event) {
      search(event.target.value);
    });
    ["mh-status", "mh-msc"].forEach(function (id) {
      document.getElementById(id).addEventListener("input", function () { draw(); });
      document.getElementById(id).addEventListener("change", function () { draw(); });
    });
    var seen = {};
    concepts.forEach(function (concept) { if (concept.msc) seen[concept.msc] = true; });
    var select = document.getElementById("mh-msc");
    Object.keys(seen).sort().forEach(function (code) {
      var option = document.createElement("option");
      option.value = code;
      option.textContent = code;
      select.appendChild(option);
    });
  }

  function fail(error) {
    console.error(error && error.message ? error.message : error);
  }

  Promise.all([
    fetch(asset("graph.json")).then(function (response) {
      if (!response.ok) throw new Error("graph " + response.status);
      return response.json();
    }),
    fetch(asset("data.json")).then(function (response) {
      if (!response.ok) throw new Error("data " + response.status);
      return response.json();
    }),
    fetch(asset("environment.json")).then(function (response) {
      if (!response.ok) throw new Error("environment " + response.status);
      return response.json();
    }),
    fetch(asset("snippets.json")).then(function (response) {
      if (!response.ok) throw new Error("snippets " + response.status);
      return response.json();
    })
  ]).then(function (parts) {
    concepts = parts[0].concepts || [];
    concepts.forEach(function (concept) { byId[concept.id] = concept; });
    envById = (parts[2] && parts[2].concepts) || {};
    bind();
    draw();
    requestAnimationFrame(draw);
    window.__mh = {
      ready: true,
      get frames() { return frames; },
      elaborated: function () { return state.axioms; },
      spine: function () { return state.labels; }
    };
  }).catch(fail);
})();
