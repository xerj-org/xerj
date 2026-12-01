"""Render landing/math/index.html. The graph is the page; the copy above it is short."""

from __future__ import annotations

import html
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "seo"))

import fix_heads  # noqa: E402
import fix_links  # noqa: E402
import set_nav  # noqa: E402

REL = "math/index.html"

MISSION = (
    "Unify formulated mathematics with mathematics that a machine can verify, "
    "so every result exists in one place in both forms: as it is written, "
    "and as Lean checks it."
)
VISION = (
    "Make the boundary between the two visible. What is proved, what is only "
    "stated, and what is missing becomes the map of where new mathematics "
    "can be found, and why it is within reach."
)
DIFFERENTIATOR = (
    "TheoremSearch, LeanSearch, and Mathlib’s checklists each see one side. "
    "Here a result is both."
)

STATUS_LABEL = {
    "formalized": "Formalized",
    "partly": "Partly formalized",
    "statement-only": "Statement only",
    "missing": "Missing",
}
KIND_LABEL = {
    "theorem": "Theorems",
    "conjecture": "Conjectures",
    "problem": "Textbook problems",
    "topic": "Topics",
}


def _e(text) -> str:
    return html.escape(str(text), quote=True)


def _census(doc: dict) -> str:
    counts = doc["counts"]
    statuses = ["formalized", "partly", "statement-only", "missing"]
    head = "".join(f"<th>{_e(STATUS_LABEL[s])}</th>" for s in statuses)
    body = []
    for kind in ("theorem", "conjecture", "problem", "topic"):
        cells = "".join(
            f'<td class="n">{counts["by_kind_status"][kind][s]}</td>' for s in statuses
        )
        body.append(
            f'<tr><th scope="row">{_e(KIND_LABEL[kind])}</th>{cells}'
            f'<td class="n">{counts["by_kind"][kind]}</td></tr>'
        )
    totals = "".join(f'<td class="n">{counts["by_status"][s]}</td>' for s in statuses)
    body.append(
        f'<tr><th scope="row">All entries</th>{totals}'
        f'<td class="n">{counts["entries"]}</td></tr>'
    )
    return (
        '<table class="mh-census"><thead><tr><th scope="col">In this build</th>'
        f"{head}<th>Entries</th></tr></thead><tbody>{''.join(body)}</tbody></table>"
    )


def _rules(text: str) -> str:
    return "".join(f"<p>{_e(line)}</p>" for line in text.strip().splitlines() if line.strip())


def render(doc: dict) -> str:
    prov = doc["provenance"]
    graph = doc.get("graph_summary") or {}
    counts = doc["counts"]
    sources = []
    for src in prov["sources"]:
        paths = ", ".join(src["paths"])
        sources.append(
            "<li><a href=\"https://github.com/{repo}/tree/{commit}\">{repo}</a> "
            "at <code class=\"inline\">{commit}</code>, {licence}. {role} Files: "
            "<code class=\"inline\">{paths}</code>.</li>".format(
                repo=_e(src["repo"]),
                commit=_e(src["commit"]),
                licence=_e(src["licence"]),
                role=_e(src["role"]),
                paths=_e(paths),
            )
        )
    note = _e(graph.get("note") or "")
    gcounts = graph.get("counts") or {}
    line = (
        f'{counts["entries"]} concepts. '
        f'{counts["by_status"]["formalized"]} formalized, '
        f'{counts["by_status"]["partly"]} partly formalized, '
        f'{counts["by_status"]["statement-only"]} statement only, '
        f'{counts["by_status"]["missing"]} missing. '
        f'{gcounts.get("declarations_indexed", "—")} declarations indexed, '
        f'{gcounts.get("with_axiom_path", "—")} with a path to an axiom, '
        f'{gcounts.get("dependency_unknown", "—")} dependency unknown.'
    )
    if graph.get("lean_tag") and graph.get("lean_commit"):
        sources.append(
            "<li><a href=\"https://github.com/leanprover/lean4/tree/{commit}\">"
            "leanprover/lean4</a> at tag <code class=\"inline\">{tag}</code> "
            "(<code class=\"inline\">{commit}</code>), Apache-2.0. Lean Init, "
            "including the kernel axioms. File: <code class=\"inline\">src/Init</code>.</li>".format(
                commit=_e(graph["lean_commit"]),
                tag=_e(graph["lean_tag"]),
            )
        )
    if graph.get("batteries_commit"):
        sources.append(
            "<li><a href=\"https://github.com/leanprover-community/batteries/tree/{commit}\">"
            "leanprover-community/batteries</a> at <code class=\"inline\">{commit}</code>, "
            "Apache-2.0. The Batteries revision in this mathlib’s lake-manifest. "
            "File: <code class=\"inline\">Batteries</code>.</li>".format(
                commit=_e(graph["batteries_commit"]),
            )
        )
    return f"""<!DOCTYPE html>
<html lang="en" data-theme="night">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Mathematics Corpus Hub</title>
<meta name="description" content="Mathematics map.">
<link rel="preconnect" href="https://fonts.googleapis.com">
<link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>
<link href="https://fonts.googleapis.com/css2?family=Big+Shoulders+Display:wght@700;800;900&family=Inter:wght@400;500;600&family=IBM+Plex+Sans:wght@400;500;600&family=JetBrains+Mono:wght@400;500&display=swap" rel="stylesheet">
<link rel="icon" href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 100'><rect width='100' height='100' fill='%230b0b0d'/><text x='50' y='68' font-size='60' font-family='Big Shoulders Display,sans-serif' font-weight='900' fill='%23ffc400' text-anchor='middle'>X</text></svg>">
<script src="/theme.js"></script>
<link rel="stylesheet" href="style.css">
<style>
  .mh {{ margin-top: calc(var(--sp-16) * -1 + 20px); }}
  .mh h1 {{
    font-family: var(--font-display); font-weight: 800; letter-spacing: -0.02em;
    font-size: clamp(32px, 4vw, 48px); line-height: 0.95; text-transform: uppercase;
    margin: 0 0 10px;
  }}
  .mh-lead {{ margin: 0 0 8px; max-width: 78ch; font-size: 16px; line-height: 1.45; }}
  .mh-lead strong {{ font-family: var(--font-data); font-weight: 600; letter-spacing: .08em;
    text-transform: uppercase; font-size: 12px; color: var(--z-accent); margin-right: 8px; }}
  .mh-controls {{
    display: flex; flex-wrap: wrap; gap: 10px 16px; align-items: end;
    margin: 14px 0 8px; font-family: var(--font-data); font-size: 13px;
  }}
  .mh-controls label {{ display: flex; flex-direction: column; gap: 4px; color: var(--z-mute); }}
  .mh-controls select, .mh-controls input[type="search"], .mh-controls input[type="range"] {{
    background: var(--z-bg); color: var(--z-ink); border: 1px solid var(--z-line);
    border-radius: 0; font: inherit; padding: 6px 8px;
  }}
  .mh-controls input[type="search"] {{ min-width: min(320px, 100%); font-size: 16px; }}
  .mh-controls button {{
    background: transparent; color: var(--z-ink); border: 1px solid var(--z-line);
    border-radius: 0; font: inherit; padding: 6px 10px; cursor: pointer;
  }}
  .mh-census-line {{ font-family: var(--font-mono); font-size: 12px; color: var(--z-mute); margin: 0 0 8px; }}
  .mh-stage {{
    position: relative; height: calc(100vh - 250px); min-height: 560px;
    border-top: 1px solid var(--z-line); background: var(--z-bg);
  }}
  #mh-graph {{ width: 100%; height: 100%; display: block; touch-action: none; cursor: grab; }}
  #mh-graph:active {{ cursor: grabbing; }}
  #mh-labels {{ position: absolute; inset: 0; pointer-events: none; overflow: hidden; }}
  #mh-labels span {{
    position: absolute; transform: translate(8px, -50%);
    font-family: var(--font-mono); font-size: 12px; color: var(--z-accent);
    white-space: nowrap; text-shadow: none;
  }}
  #mh-panel {{
    position: absolute; top: 0; right: 0; bottom: 0; width: min(440px, 100%);
    overflow: auto; border-left: 1px solid var(--z-accent); background: var(--z-bg);
    padding: 16px 18px 28px;
  }}
  #mh-panel h2 {{
    font-family: var(--font-display); font-weight: 800; text-transform: uppercase;
    font-size: clamp(26px, 3vw, 36px); line-height: 0.95; margin: 0 0 8px;
  }}
  #mh-panel h3 {{
    font-family: var(--font-data); font-size: 12px; letter-spacing: .08em;
    text-transform: uppercase; color: var(--z-mute); font-weight: 600; margin: 16px 0 4px;
  }}
  #mh-panel pre {{
    font-family: var(--font-mono); font-size: 13px; line-height: 1.45;
    white-space: pre-wrap; border-top: 1px solid var(--z-line); padding-top: 8px; margin: 0;
  }}
  #mh-panel ul {{ margin: 0; padding-left: 1.1em; }}
  #mh-panel li {{ margin: 2px 0; }}
  #mh-hits {{
    position: absolute; z-index: 2; left: 12px; top: 8px; margin: 0; padding: 0; list-style: none;
    background: var(--z-bg); border: 1px solid var(--z-line); max-width: min(420px, calc(100% - 24px));
  }}
  #mh-hits button {{
    display: block; width: 100%; text-align: left; background: transparent; color: var(--z-ink);
    border: 0; border-bottom: 1px solid var(--z-line); border-radius: 0;
    font: inherit; padding: 8px 10px; cursor: pointer;
  }}
  #mh-fallback {{ padding: 12px 0 24px; }}
  .mh-below {{ max-width: 78ch; padding: 28px 0 48px; }}
  .mh-below h2 {{
    font-family: var(--font-display); font-weight: 800; text-transform: uppercase;
    font-size: 28px; margin: 28px 0 8px;
  }}
  .mh-census {{ width: 100%; border-collapse: collapse; font-family: var(--font-data); font-size: 14px; }}
  .mh-census th, .mh-census td {{ text-align: left; padding: 6px 12px 6px 0; border-bottom: 1px solid var(--z-line); }}
  .mh-census td.n {{ font-variant-numeric: tabular-nums; font-family: var(--font-mono); }}
  .mh code.inline {{ font-family: var(--font-mono); font-size: 0.92em; }}
  .mh-gap {{ max-width: 92ch; margin: 18px 0 8px; }}
  .mh-gap h2 {{
    font-family: var(--font-display); font-weight: 800; text-transform: uppercase;
    font-size: clamp(26px, 3vw, 36px); line-height: 0.95; margin: 0 0 8px;
  }}
  .mh-gap h3 {{
    font-family: var(--font-data); font-size: 13px; letter-spacing: .06em;
    text-transform: uppercase; font-weight: 600; margin: 18px 0 6px;
  }}
  .mh-gap p {{ margin: 0 0 8px; font-size: 16px; line-height: 1.45; }}
  .mh-gap ol {{ margin: 0 0 10px; padding-left: 1.2em; }}
  .mh-gap li {{ margin: 4px 0; }}
  .mh-legend {{ display: flex; flex-wrap: wrap; gap: 8px 14px; font-family: var(--font-mono); font-size: 12px; margin: 6px 0; }}
  .mh-legend i {{ display: inline-block; width: 12px; height: 12px; margin-right: 4px; vertical-align: -2px; border: 1px solid var(--z-line); }}
  .mh-sw-formalized {{ background: var(--z-ink); }}
  .mh-sw-partly {{ background: var(--z-mute); }}
  .mh-sw-statement-only {{ background: transparent; border-color: var(--z-ink); }}
  .mh-sw-missing {{ background: var(--z-accent); }}
  .mh-bar-row {{ display: grid; grid-template-columns: minmax(7.5rem, 11rem) 1fr auto; gap: 8px; align-items: center; margin: 6px 0; }}
  .mh-bar-row span {{ font-family: var(--font-data); font-size: 13px; }}
  .mh-bar {{ display: flex; height: 22px; border: 1px solid var(--z-line); background: var(--z-bg); }}
  .mh-bar button {{
    height: 100%; border: 0; border-right: 1px solid var(--z-bg); padding: 0;
    font-family: var(--font-mono); font-size: 11px; color: var(--z-bg); cursor: pointer;
    min-width: 3px; overflow: hidden;
  }}
  .mh-bar button.formalized {{ background: var(--z-ink); color: var(--z-bg); }}
  .mh-bar button.partly {{ background: var(--z-mute); color: var(--z-bg); }}
  .mh-bar button.statement-only {{ background: transparent; color: var(--z-ink); box-shadow: inset 0 0 0 1px var(--z-ink); }}
  .mh-bar button.missing {{ background: var(--z-accent); color: var(--z-bg); }}
  html[data-theme="night"] .mh-bar button.formalized {{ color: var(--z-bg); }}
  html[data-theme="night"] .mh-bar button.missing {{ color: #1a1a1a; }}
  .mh-bar-n {{ font-family: var(--font-mono); font-size: 12px; color: var(--z-mute); }}
  .mh-funnel button {{
    display: block; text-align: left; margin: 4px 0; border: 1px solid var(--z-line);
    background: var(--z-bg); color: var(--z-ink); font: inherit; padding: 4px 8px; cursor: default;
  }}
  .mh-callout {{
    display: grid; grid-template-columns: 1fr 1fr; gap: 0; border: 1px solid var(--z-line); margin-top: 8px;
  }}
  .mh-callout button {{
    grid-column: 1 / -1; text-align: left; background: transparent; color: var(--z-ink);
    border: 0; border-top: 1px solid var(--z-line); font: inherit; padding: 8px 10px; cursor: pointer;
  }}
  .mh-callout div {{ padding: 8px 10px; }}
  .mh-callout strong {{
    display: block; font-family: var(--font-data); font-size: 12px; letter-spacing: .08em;
    text-transform: uppercase; color: var(--z-accent); font-weight: 600;
  }}
  .mh-callout code {{ font-family: var(--font-mono); font-size: 13px; word-break: break-all; }}
  .mh-toggle {{ display: flex; gap: 8px; margin: 4px 0 8px; }}
  .mh-toggle button {{
    background: transparent; color: var(--z-ink); border: 1px solid var(--z-line);
    font: inherit; padding: 4px 8px; cursor: pointer;
  }}
  .mh-toggle button[aria-pressed="true"] {{ border-color: var(--z-accent); color: var(--z-accent); }}
  @media (max-width: 800px) {{
    .mh-stage {{ height: auto; min-height: 0; }}
    #mh-graph {{ height: 72vh; min-height: 420px; }}
    #mh-panel {{ position: static; width: auto; border-left: 0; border-top: 1px solid var(--z-accent); }}
    .mh-bar-row {{ grid-template-columns: 1fr; }}
    .mh-callout {{ grid-template-columns: 1fr; }}
  }}
</style>
</head>
<body>
<nav class="nav" aria-label="Primary"></nav>
<main class="mh" id="top">
  <p class="kicker">Mathematics Corpus Hub</p>
  <h1>Mathematics Corpus Hub</h1>
  <p class="mh-lead"><strong>Mission</strong> {_e(MISSION)}</p>
  <p class="mh-lead"><strong>Vision</strong> {_e(VISION)}</p>
  <p class="mh-lead"><strong>What is different</strong> {_e(DIFFERENTIATOR)}</p>
  <section class="mh-gap" id="gap" aria-labelledby="gap-title">
    <h2 id="gap-title">The gap between paper math and Lean</h2>
    <p>Paper mathematics is a literature of names and sketches. Lean is a library where every step is a declaration. This page is the overlap we can point at, not a scoreboard.</p>
    <ol>
      <li><strong>Coverage.</strong> <span id="mh-gap-cov">Of the theorems gathered here, most still have no Lean declaration. Thousands of formal-conjectures entries are statements whose proofs are not finished.</span></li>
      <li><strong>Names.</strong> A paper says “Pythagorean theorem”. This mathlib states <code class="inline">EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two</code>. Most library declarations have no docstring, and almost none cite a paper, so a search for the English name is not a search for that declaration.</li>
      <li><strong>Compression.</strong> A paper omits the routine steps. The elaborated walk of this theorem still passes through <code class="inline">Rat.linearOrder</code>, <code class="inline">Real.instMul</code>, and <code class="inline">NormedDivisionRing.toNormMulClass</code> on the way to the inner-product lemmas.</li>
      <li><strong>The right statement.</strong> A formalization has to be a theorem about the library’s shared definitions. An isolated encoding of one paper does not connect to the rest of the graph.</li>
    </ol>
    <h3>Coverage and proof, by source</h3>
    <div class="mh-legend" id="mh-gap-legend"></div>
    <div id="mh-gap-coverage"></div>
    <h3>Naming</h3>
    <p id="mh-gap-funnel-note"></p>
    <div id="mh-gap-funnel"></div>
    <div class="mh-callout">
      <div><strong>Paper</strong> Pythagorean theorem</div>
      <div><strong>Lean</strong> <code>EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two</code></div>
      <button type="button" id="mh-pyth">Show this theorem on the map</button>
    </div>
    <h3>MSC sections</h3>
    <div class="mh-toggle">
      <button type="button" id="mh-msc-gaps" aria-pressed="true">Most gaps</button>
      <button type="button" id="mh-msc-all" aria-pressed="false">Most concepts</button>
    </div>
    <div id="mh-gap-msc"></div>
  </section>
  <div class="mh-controls">
    <label>Search
      <input id="mh-q" type="search" autocomplete="off" placeholder="Name, declaration, or Q-id" aria-keyshortcuts="/">
    </label>
    <label>Status
      <select id="mh-status" aria-label="Slice by status">
        <option value="">All</option>
        <option value="formalized">Formalized</option>
        <option value="partly">Partly formalized</option>
        <option value="statement-only">Statement only</option>
        <option value="missing">Missing</option>
        <option value="gap">Gaps (not formalized)</option>
      </select>
    </label>
    <label>Kind
      <select id="mh-kind" aria-label="Slice by kind">
        <option value="">All</option>
        <option value="theorem">Theorem</option>
        <option value="conjecture">Conjecture</option>
        <option value="problem">Textbook problem</option>
        <option value="topic">Topic</option>
      </select>
    </label>
    <label>MSC
      <select id="mh-msc" aria-label="Slice by MSC area"><option value="">All</option></select>
    </label>
    <label>Depth from <output id="mh-d0v">0</output>
      <input id="mh-d0" type="range" min="0" max="13" value="0" aria-label="Minimum declaration distance from an axiom">
    </label>
    <label>to <output id="mh-d1v">13</output>
      <input id="mh-d1" type="range" min="0" max="13" value="13" aria-label="Maximum declaration distance from an axiom">
    </label>
    <button type="button" id="mh-reset">Whole map</button>
  </div>
  <p class="mh-census-line" id="mh-census-line">{_e(line)}</p>
  <div class="mh-stage" id="stage">
    <canvas id="mh-graph" tabindex="0" aria-label="Three-dimensional map. Axioms at the base, subjects as columns, gaps as hollow marks. Arrow keys orbit, plus and minus zoom, escape leaves a branch."></canvas>
    <div id="mh-labels" aria-hidden="true"></div>
    <ul id="mh-hits" hidden></ul>
    <aside id="mh-panel" hidden aria-live="polite"></aside>
  </div>
  <div id="mh-fallback" hidden>
    <p>This browser has no WebGL. Choosing a result still shows the flattened declaration path from an axiom and the declaration source.</p>
    <ol id="mh-flat"></ol>
  </div>
  <div class="mh-below">
    <h2>What the picture is</h2>
    <p>{note}</p>
    <p>Each column is a subject: a Mathematics Subject Classification section when the entry has one, otherwise the Mathlib directory of its declaration, otherwise “Area unknown”. Hollow marks are gaps: statement only, partly formalized, or missing. A concept with no olean record stays in that column above the placed heights. Selecting a placed node lays its walk flat, kernel axiom at the bottom. Proved means the corpus status is formalized and the olean has no sorryAx. Statement only means the statement is in Lean and the proof is open. Missing means there is no Lean declaration.</p>
    <p>The records are <a href="environment.json">environment.json</a>. Mathlib declarations were read from the olean cache of <code class="inline">02a839bc624a28155c9f37ede1e7945c955633f4</code> with Lean <code class="inline">v4.37.0-rc1</code>. formal-conjectures declarations were read from that repository at <code class="inline">7efc6d1bc4e8a3ade51d63269ac108058fd6f3cc</code>, whose own toolchain is Lean <code class="inline">v4.33.1</code> and mathlib tag <code class="inline">v4.33.1</code>.</p>
    <h2>Census</h2>
    {_census(doc)}
    <h2>How a status is assigned</h2>
    {_rules(prov["status_rules"])}
    <p>Two entries from the 1000+ list are never merged. A Freek-list row or a Mathlib outline topic joins a concept only when the title matches exactly one concept. A formal-conjectures declaration joins only when its Lean name matches exactly one declaration already on a concept.</p>
    <h2>Asking an agent</h2>
    <p>There is no new MCP tool. Offline, <code class="inline">python3 scripts/math-corpus/lookup.py "Pythagorean theorem"</code> reads <code class="inline">formalization_status</code>. The pack recipe is <code class="inline">tools/packs/math-formalization/recipe.toml</code>. The same records are <a href="data.json">data.json</a>. The graph is <a href="graph.json">graph.json</a>.</p>
    <h2>Not in this version</h2>
    <ul>
      <li>An olean for a declaration that was not in either cache. Those concepts stay unplaced. Nothing is filled in by matching names in source text.</li>
      <li>Paper-level linking. A URL an ingested file already cites stays on the entry. There is no zbMATH join.</li>
      <li>A ranking of blocking definitions. The plain view is the extracted declaration chain, not an ordered work list.</li>
      <li>Community corrections. Status is the pinned file.</li>
    </ul>
    <h2>Sources and licences</h2>
    <ul>
      {''.join(sources)}
    </ul>
    <p>The 1000-plus files also carry a Lean status. This build does not use it. Mathlib’s yaml is the later pin. 1000-plus contributes <code class="inline">msc_classification</code> and <code class="inline">wikipedia_links</code>, joined on the Wikidata key.</p>
    <p>The Corpus Hub at <a href="https://hub.xerj.org" rel="external">hub.xerj.org</a> catalogues pinned source corpora. This map is the mathematics graph, packed as <code class="inline">math-formalization</code>. The pack licence is Apache-2.0. MSC names and Wikipedia titles from 1000-plus stay marked Unlicense on the entries that use them.</p>
  </div>
</main>
<script src="math.js" defer></script>
</body>
</html>
"""


def finalize(page: str, path: pathlib.Path) -> str:
    """Apply the same nav, head, and footer generators the rest of the site uses.

    Footer and nav links are then absolute ``xerj.org`` URLs so the same file
    works at ``/math/`` and at the root of a preview host. Styles, scripts, and
    JSON stay relative to the page.
    """
    page = set_nav.transform(REL, page)
    page = fix_heads.transform(REL, page, fix_heads.urlmap.DateSource(fix_heads.urlmap.repo_root()), path)
    page = fix_links.transform(REL, page)
    page = page.replace('href="/', 'href="https://xerj.org/')
    return page
