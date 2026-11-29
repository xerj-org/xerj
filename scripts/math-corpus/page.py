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
<link rel="stylesheet" href="/style.css">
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
  @media (max-width: 800px) {{
    .mh-stage {{ height: auto; min-height: 0; }}
    #mh-graph {{ height: 72vh; min-height: 420px; }}
    #mh-panel {{ position: static; width: auto; border-left: 0; border-top: 1px solid var(--z-accent); }}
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
    <p>Each column is a subject: a Mathematics Subject Classification section when the entry has one, otherwise the Mathlib directory of its declaration, otherwise “Area unknown”. Hollow marks in a column are gaps in that subject (missing, statement only, or partly formalized). A gap with no Lean declaration, or whose extracted names never reach an axiom, stays in that column above the known heights. The panel says the dependency is unknown. There is no separate pile of unplaced gaps. Selecting a node lays its declarations flat: a kernel axiom at the bottom, the Init bridge grouped as one step, then the theorem’s own named declarations. That path is a name match on source text. It is not what Lean elaborated.</p>
    <p>For 866 concepts whose declaration file is in the mathlib olean cache, the panel also shows the constants Lean’s own environment records. Those come from <code class="inline">collectAxioms</code> and <code class="inline">getUsedConstantsAsSet</code> on oleans for mathlib <code class="inline">02a839bc624a28155c9f37ede1e7945c955633f4</code>, read by Lean <code class="inline">v4.37.0-rc1</code>. The file is <a href="/math/environment.json">/math/environment.json</a>. 730 declarations are in it. 585 of them close under <code class="inline">Classical.choice</code>, <code class="inline">Quot.sound</code>, and <code class="inline">propext</code>. 100 record no kernel axiom. Two named declarations were not in the environment. The other concepts on the map are not in that file. A missing entry has no declaration, so the environment has nothing to say about it.</p>
    <h2>Census</h2>
    {_census(doc)}
    <h2>How a status is assigned</h2>
    {_rules(prov["status_rules"])}
    <p>Two entries from the 1000+ list are never merged. A Freek-list row or a Mathlib outline topic joins a concept only when the title matches exactly one concept. A formal-conjectures declaration joins only when its Lean name matches exactly one declaration already on a concept.</p>
    <h2>Asking an agent</h2>
    <p>There is no new MCP tool. Offline, <code class="inline">python3 scripts/math-corpus/lookup.py "Pythagorean theorem"</code> reads <code class="inline">formalization_status</code>. The pack recipe is <code class="inline">tools/packs/math-formalization/recipe.toml</code>. The same records are <a href="/math/data.json">/math/data.json</a>. The graph is <a href="/math/graph.json">/math/graph.json</a>.</p>
    <h2>Not in this version</h2>
    <ul>
      <li>An elaborated edge for every declaration in Mathlib. The environment file covers 730 declarations (866 concepts) whose files were in the mathlib olean cache. Everything else on the map is the name match described above.</li>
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
<script src="/math/math.js" defer></script>
</body>
</html>
"""


def finalize(page: str, path: pathlib.Path) -> str:
    """Apply the same nav, head, and footer generators the rest of the site uses."""
    page = set_nav.transform(REL, page)
    page = fix_heads.transform(REL, page, fix_heads.urlmap.DateSource(fix_heads.urlmap.repo_root()), path)
    page = fix_links.transform(REL, page)
    return page
