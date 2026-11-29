/* Entry list for the Mathematics Corpus Hub. Reads /math/data.json.
   The census and the maps are already in the HTML; this file only filters. */
(function () {
  "use strict";

  var STATUS = ["formalized", "partly", "statement-only", "missing"];
  var STATUS_LABEL = {
    formalized: "Formalized",
    partly: "Partly formalized",
    "statement-only": "Statement only",
    missing: "Missing"
  };
  var KIND = ["theorem", "conjecture", "problem", "topic"];
  var KIND_LABEL = {
    theorem: "Theorems",
    conjecture: "Conjectures",
    problem: "Textbook problems",
    topic: "Topics"
  };

  var state = { q: "", status: "", kind: "", msc: "", section: "", sectionName: "", shown: 40, id: "" };
  var entries = [];
  var byId = {};

  function $(id) { return document.getElementById(id); }

  function safeUrl(value) {
    try {
      var url = new URL(value);
      if (url.protocol === "https:" || url.protocol === "http:") return url.href;
    } catch (err) { /* not a URL */ }
    return "";
  }

  function text(el, value) {
    el.textContent = value == null ? "" : String(value);
    return el;
  }

  function el(tag, className, value) {
    var node = document.createElement(tag);
    if (className) node.className = className;
    if (value != null) node.textContent = value;
    return node;
  }

  function haystack(entry) {
    var parts = [entry.title, entry.kind, entry.formalization_status, entry.wikidata,
      entry.wikidata_key, entry.fc_category, entry.summary, entry.freek_number];
    (entry.names || []).forEach(function (name) { parts.push(name); });
    (entry.lean_declarations || []).forEach(function (name) { parts.push(name); });
    (entry.statement_declarations || []).forEach(function (name) { parts.push(name); });
    (entry.msc || []).forEach(function (code) { parts.push(code); });
    (entry.wikipedia || []).forEach(function (wiki) { parts.push(wiki.page, wiki.label); });
    (entry.mathlib_sections || []).forEach(function (section) {
      parts.push((section.path || []).join(" "));
    });
    return parts.filter(Boolean).join("\n").toLowerCase();
  }

  function mscTops(entry) {
    var tops = [];
    (entry.msc || []).forEach(function (code) {
      var top = String(code).slice(0, 2);
      if (/^\d\d$/.test(top) && tops.indexOf(top) === -1) tops.push(top);
    });
    return tops;
  }

  function matches(entry) {
    if (state.status && entry.formalization_status !== state.status) return false;
    if (state.kind && entry.kind !== state.kind) return false;
    if (state.msc) {
      if (mscTops(entry).indexOf(state.msc) === -1) return false;
    } else if (state.msc === "" && state._unclassified) {
      if (mscTops(entry).length) return false;
    }
    if (state.section) {
      var hit = (entry.mathlib_sections || []).some(function (section) {
        return section.source === state.section && section.path && section.path[0] === state.sectionName;
      });
      if (!hit) return false;
    }
    if (state.q && haystack(entry).indexOf(state.q) === -1) return false;
    return true;
  }

  function readHash() {
    var id = decodeURIComponent((location.hash || "").replace(/^#/, ""));
    state.id = byId[id] ? id : "";
  }

  function renderFilters() {
    var statusHost = $("mh-status");
    var kindHost = $("mh-kind");
    statusHost.textContent = "";
    kindHost.textContent = "";
    function add(host, label, pressed, onClick) {
      var button = el("button", "", label);
      button.type = "button";
      button.setAttribute("aria-pressed", pressed ? "true" : "false");
      button.addEventListener("click", onClick);
      host.appendChild(button);
    }
    add(statusHost, "Any status", !state.status, function () { state.status = ""; state.shown = 40; draw(); });
    STATUS.forEach(function (status) {
      add(statusHost, STATUS_LABEL[status], state.status === status, function () {
        state.status = state.status === status ? "" : status;
        state.shown = 40;
        draw();
      });
    });
    add(kindHost, "Any kind", !state.kind, function () { state.kind = ""; state.shown = 40; draw(); });
    KIND.forEach(function (kind) {
      add(kindHost, KIND_LABEL[kind], state.kind === kind, function () {
        state.kind = state.kind === kind ? "" : kind;
        state.shown = 40;
        draw();
      });
    });
  }

  function renderHits(rows) {
    var host = $("mh-hits");
    host.textContent = "";
    var slice = rows.slice(0, state.shown);
    if (!slice.length) {
      host.appendChild(el("p", "mh-meta", "No entry matches."));
    }
    slice.forEach(function (entry) {
      var button = document.createElement("button");
      button.type = "button";
      button.className = "mh-hit";
      if (entry.id === state.id) button.setAttribute("aria-current", "true");
      var title = el("b", "", entry.title);
      var meta = el("span", "mh-meta", STATUS_LABEL[entry.formalization_status] + " · " +
        (KIND_LABEL[entry.kind] || entry.kind).replace(/s$/, ""));
      var code = el("span", "mh-meta", (entry.msc && entry.msc.length) ? entry.msc.join(", ") : "");
      button.appendChild(title);
      button.appendChild(meta);
      button.appendChild(code);
      button.addEventListener("click", function () {
        state.id = entry.id;
        history.replaceState(null, "", "#" + encodeURIComponent(entry.id));
        draw();
        var detail = $("mh-detail");
        if (detail) detail.scrollIntoView({ block: "nearest" });
      });
      host.appendChild(button);
    });
    var more = $("mh-more");
    if (rows.length > slice.length) {
      more.hidden = false;
      more.textContent = "Show more (" + slice.length + " of " + rows.length + ")";
    } else {
      more.hidden = true;
    }
    $("mh-range").textContent = rows.length + (rows.length === 1 ? " entry" : " entries");
  }

  function linkList(items) {
    var ul = document.createElement("ul");
    items.forEach(function (item) {
      var href = safeUrl(item.url);
      if (!href) return;
      var li = document.createElement("li");
      var a = document.createElement("a");
      a.href = href;
      a.rel = "external";
      a.textContent = item.label || href;
      li.appendChild(a);
      ul.appendChild(li);
    });
    return ul.childNodes.length ? ul : null;
  }

  function addRow(dl, label, node) {
    if (!node) return;
    dl.appendChild(el("dt", "", label));
    var dd = document.createElement("dd");
    if (typeof node === "string") dd.textContent = node;
    else dd.appendChild(node);
    dl.appendChild(dd);
  }

  function renderDetail() {
    var host = $("mh-detail");
    var entry = state.id ? byId[state.id] : null;
    if (!entry) {
      host.hidden = true;
      host.textContent = "";
      return;
    }
    host.hidden = false;
    host.textContent = "";
    host.appendChild(el("p", "kicker", entry.id));
    host.appendChild(el("h3", "", entry.title));
    host.appendChild(el("p", "", STATUS_LABEL[entry.formalization_status] + ". " +
      (KIND_LABEL[entry.kind] || entry.kind).replace(/s$/, "") + "."));
    var dl = document.createElement("dl");
    if (entry.names && entry.names.length) addRow(dl, "Other names", entry.names.join("; "));
    if (entry.authors && entry.authors.length) addRow(dl, "Authors, as the source wrote them", entry.authors.join("; "));
    if (entry.dates && entry.dates.length) addRow(dl, "Date in the source", entry.dates.join("; "));
    if (entry.wikidata) addRow(dl, "Wikidata", entry.wikidata_key && entry.wikidata_key !== entry.wikidata
      ? entry.wikidata_key + " (Wikidata " + entry.wikidata + ")" : entry.wikidata);
    if (entry.msc && entry.msc.length) addRow(dl, "MSC codes from the sources", entry.msc.join(", "));
    if (entry.fc_category) addRow(dl, "formal-conjectures category", entry.fc_category);
    if (entry.freek_number) addRow(dl, "Number on Freek’s list", entry.freek_number);
    if (entry.lean_declarations && entry.lean_declarations.length) {
      addRow(dl, "Lean declarations", entry.lean_declarations.join(", "));
    }
    if (entry.statement_declarations && entry.statement_declarations.length) {
      addRow(dl, "Statement names", entry.statement_declarations.join(", "));
    }
    if (entry.mathlib_sections && entry.mathlib_sections.length) {
      addRow(dl, "Mathlib outline", entry.mathlib_sections.map(function (section) {
        return section.source + ": " + section.path.join(" / ");
      }).join("; "));
    }
    if (entry.summary) addRow(dl, "From the file docstring", entry.summary);
    if (entry.notes && entry.notes.length) addRow(dl, "Note in the source", entry.notes.join("\n\n"));
    var links = linkList(entry.links || []);
    if (links) addRow(dl, "Links", links);
    if (entry.evidence && entry.evidence.length) {
      var ul = document.createElement("ul");
      entry.evidence.forEach(function (item) {
        ul.appendChild(el("li", "", item.repo + " " + item.commit.slice(0, 12) + " " + item.path + " — " + item.detail));
      });
      addRow(dl, "Evidence", ul);
    }
    host.appendChild(dl);
  }

  function draw() {
    renderFilters();
    var rows = entries.filter(matches);
    if (state.id && !rows.some(function (entry) { return entry.id === state.id; })) {
      /* Keep the open concept visible even when a filter would hide it. */
    }
    renderHits(rows);
    renderDetail();
    document.querySelectorAll(".mh-area").forEach(function (button) {
      var on = false;
      if (button.hasAttribute("data-section")) {
        on = state.section === button.getAttribute("data-section") &&
          state.sectionName === button.getAttribute("data-section-name");
      } else if (state._unclassified) {
        on = button.getAttribute("data-msc") === "";
      } else {
        on = state.msc && button.getAttribute("data-msc") === state.msc;
      }
      button.setAttribute("aria-pressed", on ? "true" : "false");
    });
  }

  function bindMaps() {
    document.querySelectorAll(".mh-area").forEach(function (button) {
      button.addEventListener("click", function () {
        state.shown = 40;
        if (button.hasAttribute("data-section")) {
          var source = button.getAttribute("data-section");
          var name = button.getAttribute("data-section-name");
          if (state.section === source && state.sectionName === name) {
            state.section = "";
            state.sectionName = "";
          } else {
            state.section = source;
            state.sectionName = name;
            state.msc = "";
            state._unclassified = false;
          }
        } else {
          var code = button.getAttribute("data-msc");
          if (code === "") {
            state._unclassified = !state._unclassified;
            state.msc = "";
          } else if (state.msc === code) {
            state.msc = "";
          } else {
            state.msc = code;
            state._unclassified = false;
          }
          state.section = "";
          state.sectionName = "";
        }
        draw();
        var list = $("list");
        if (list) list.scrollIntoView({ block: "start" });
      });
    });
  }

  function boot(documentData) {
    entries = documentData.entries || [];
    entries.forEach(function (entry) { byId[entry.id] = entry; });
    readHash();
    $("mh-q").addEventListener("input", function () {
      state.q = $("mh-q").value.trim().toLowerCase();
      state.shown = 40;
      draw();
    });
    $("mh-more").addEventListener("click", function () {
      state.shown += 40;
      draw();
    });
    window.addEventListener("hashchange", function () {
      readHash();
      draw();
    });
    bindMaps();
    draw();
  }

  fetch("/math/data.json").then(function (response) {
    if (!response.ok) throw new Error("HTTP " + response.status);
    return response.json();
  }).then(boot).catch(function (err) {
    var host = $("mh-hits");
    if (host) host.appendChild(el("p", "mh-meta", "Could not load /math/data.json (" + err.message + ")."));
  });
})();
