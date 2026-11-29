"""Render landing/math/index.html from the corpus document.

The mission, the vision, and the differentiator are the first text on the
page. Counts are printed from the document. Nothing in the template is a
status or a total of its own.
"""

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
    "Connect mathematics as written with mathematics as formalized. "
    "For every theorem and definition, show its names in the literature, "
    "its Lean and Mathlib declarations, and whether it is formalized, "
    "partly formalized, or missing."
)
VISION = (
    "A global map of mathematics where a person or an agent can see what "
    "exists in Lean, what is new, and where the gaps are, plus a "
    "dependency-ordered list of the missing pieces to build next so AI "
    "provers can go further."
)
DIFFERENTIATOR = (
    "TheoremSearch searches arXiv papers. LeanSearch, LeanExplore and Loogle "
    "search Lean code. Palomar is a small registry of verified results. "
    "Mathlib keeps its own checklists. Each of those sees one world. XERJ is "
    "the connection layer between them: one concept per result, linking "
    "literature names, Lean declarations, and a status with the evidence "
    "behind it, organized over the Mathematics Subject Classification and "
    "queryable by agents."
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
            f"<tr><th scope=\"row\">{_e(KIND_LABEL[kind])}</th>{cells}"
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


def _areas(doc: dict) -> str:
    buttons = []
    for row in doc["msc"]:
        zero = " is-zero" if row["count"] == 0 else ""
        name = row["name"] or "Recorded code, not in the MSC 2020 top-level list shipped with 1000-plus"
        buttons.append(
            f'<button type="button" class="mh-area{zero}" data-msc="{_e(row["code"])}">'
            f'<span class="mh-code">{_e(row["code"])}</span>'
            f'<span class="mh-name">{_e(name)}</span>'
            f'<span class="mh-count">{row["count"]}</span></button>'
        )
    buttons.append(
        '<button type="button" class="mh-area" data-msc="">'
        '<span class="mh-code">—</span>'
        '<span class="mh-name">No MSC code on the entry</span>'
        f'<span class="mh-count">{doc["unclassified"]}</span></button>'
    )
    return "".join(buttons)


def _sections(doc: dict) -> str:
    groups = {"overview": [], "undergrad": []}
    for row in doc["sections"]:
        groups.setdefault(row["source"], []).append(row)
    labels = {
        "overview": "Mathlib docs/overview.yaml",
        "undergrad": "Mathlib docs/undergrad.yaml",
    }
    html_groups = []
    for source in ("overview", "undergrad"):
        buttons = []
        for row in groups.get(source, []):
            buttons.append(
                f'<button type="button" class="mh-area" data-section="{_e(source)}" '
                f'data-section-name="{_e(row["section"])}">'
                f'<span class="mh-name">{_e(row["section"])}</span>'
                f'<span class="mh-count">{row["count"]}</span></button>'
            )
        html_groups.append(
            f'<h3>{_e(labels.get(source, source))}</h3>'
            f'<div class="mh-areas">{"".join(buttons)}</div>'
        )
    return "".join(html_groups)


def _rules(text: str) -> str:
    return "".join(f"<p>{_e(line)}</p>" for line in text.strip().splitlines() if line.strip())


def render(doc: dict) -> str:
    prov = doc["provenance"]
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
    return f"""<!DOCTYPE html>
<html lang="en" data-theme="day">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Mathematics Corpus Hub</title>
<meta name="description" content="Mathematics map.">
<link rel="preconnect" href="https://fonts.googleapis.com">
<link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>
<link href="https://fonts.googleapis.com/css2?family=Big+Shoulders+Display:wght@400;700;800;900&family=Inter:wght@400;500;600;700&family=IBM+Plex+Sans:wght@400;500;600;700&family=JetBrains+Mono:wght@400;500;700&display=swap" rel="stylesheet">
<link rel="icon" href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 100'><rect width='100' height='100' fill='%230b0b0d'/><text x='50' y='68' font-size='60' font-family='Big Shoulders Display,sans-serif' font-weight='900' fill='%23ffc400' text-anchor='middle'>X</text></svg>">
<script src="/theme.js"></script>
<link rel="stylesheet" href="/style.css">
<style>
  .mh {{ margin-top: calc(var(--sp-16) * -1 + 28px); }}
  .mh h1 {{
    font-family: var(--font-display); font-weight: 800;
    font-size: clamp(40px, 5vw, 68px); line-height: 0.92;
    letter-spacing: -0.02em; text-transform: uppercase; margin: 0 0 var(--sp-6);
    max-width: 18ch;
  }}
  .mh-statements {{
    display: grid; grid-template-columns: repeat(3, minmax(0, 1fr));
    border-top: 1px solid var(--z-line); border-bottom: 1px solid var(--z-line);
    margin: 0 0 var(--sp-8);
  }}
  .mh-statements section {{ padding: var(--sp-5) var(--sp-5) var(--sp-5) 0; }}
  .mh-statements section + section {{ border-left: 1px solid var(--z-line); padding-left: var(--sp-5); }}
  .mh-statements h2 {{
    font-family: var(--font-data); font-size: var(--fs-11); font-weight: 600;
    letter-spacing: var(--track-ui); text-transform: uppercase; color: var(--z-accent);
    margin: 0 0 var(--sp-3);
  }}
  .mh-statements p {{ margin: 0; max-width: 62ch; }}
  .mh-mapnote {{ max-width: 78ch; color: var(--z-mute); }}
  .mh h2.scene {{ font-size: clamp(32px, 4vw, 56px); text-transform: uppercase; }}
  .mh-census {{ width: 100%; border-collapse: collapse; font-family: var(--font-data); font-size: 14px; margin: var(--sp-4) 0 var(--sp-8); }}
  .mh-census th, .mh-census td {{ text-align: left; padding: 8px 12px 8px 0; border-bottom: 1px solid var(--z-line); vertical-align: top; }}
  .mh-census th {{ font-size: 12px; letter-spacing: .06em; text-transform: uppercase; color: var(--z-mute); font-weight: 600; }}
  .mh-census td.n, .mh-count {{ font-variant-numeric: tabular-nums; font-family: var(--font-mono); }}
  .mh-areas {{ display: grid; grid-template-columns: repeat(auto-fill, minmax(210px, 1fr)); gap: 0; border-top: 1px solid var(--z-line); border-left: 1px solid var(--z-line); margin: var(--sp-4) 0 var(--sp-8); }}
  .mh-area {{
    display: flex; flex-direction: column; gap: 4px; text-align: left;
    background: transparent; color: var(--z-ink); border: 0;
    border-right: 1px solid var(--z-line); border-bottom: 1px solid var(--z-line);
    padding: 12px 14px; cursor: pointer; font: inherit; min-height: 96px;
  }}
  .mh-area:hover, .mh-area[aria-pressed="true"] {{ background: var(--z-highlight); }}
  .mh-area.is-zero .mh-count, .mh-area.is-zero .mh-name {{ color: var(--z-mute); }}
  .mh-code {{ font-family: var(--font-mono); font-size: 12px; letter-spacing: .08em; color: var(--z-accent); }}
  .mh-name {{ font-size: 14px; line-height: 1.35; }}
  .mh-count {{ font-size: 18px; }}
  .mh-filters {{ display: flex; flex-wrap: wrap; gap: 8px; margin: var(--sp-4) 0; }}
  .mh-filters button, .mh-more {{
    background: transparent; color: var(--z-ink); border: 1px solid var(--z-line);
    padding: 6px 10px; font: inherit; font-size: 14px; cursor: pointer;
  }}
  .mh-filters button[aria-pressed="true"] {{ border-color: var(--z-accent); color: var(--z-accent); }}
  .mh-search {{
    width: 100%; max-width: 720px; box-sizing: border-box;
    background: transparent; color: var(--z-ink); border: 0; border-bottom: 1px solid var(--z-ink);
    padding: 10px 0; font: inherit; font-size: 20px;
  }}
  .mh-search:focus {{ outline: 2px solid var(--z-focus); outline-offset: 4px; }}
  .mh-hit {{
    display: grid; grid-template-columns: minmax(0, 1fr) auto auto; gap: 12px 18px;
    width: 100%; text-align: left; background: transparent; color: inherit;
    border: 0; border-bottom: 1px solid var(--z-line); padding: 12px 0; cursor: pointer; font: inherit;
  }}
  .mh-hit:hover b, .mh-hit[aria-current="true"] b {{ color: var(--z-accent); }}
  .mh-hit b {{ font-weight: 600; }}
  .mh-meta {{ font-family: var(--font-data); font-size: 13px; color: var(--z-mute); }}
  .mh-detail {{ border-top: 1px solid var(--z-line); padding-top: var(--sp-5); margin-top: var(--sp-5); }}
  .mh-detail h3 {{ font-family: var(--font-display); font-weight: 800; font-size: clamp(28px, 3vw, 40px); text-transform: uppercase; margin: 0 0 var(--sp-3); }}
  .mh-detail dt {{ font-family: var(--font-data); font-size: 12px; letter-spacing: .06em; text-transform: uppercase; color: var(--z-mute); margin-top: 14px; }}
  .mh-detail dd {{ margin: 4px 0 0; }}
  .mh-detail ul {{ margin: 4px 0 0; padding-left: 1.1em; }}
  .mh code.inline {{ font-family: var(--font-mono); font-size: 0.92em; }}
  .mh pre.code {{ overflow-x: auto; border: 1px solid var(--z-line); padding: 12px 14px; font-family: var(--font-mono); font-size: 13px; }}
  @media (max-width: 900px) {{
    .mh-statements, .mh-hit {{ grid-template-columns: 1fr; }}
    .mh-statements section + section {{ border-left: 0; border-top: 1px solid var(--z-line); padding-left: 0; }}
  }}
</style>
</head>
<body>
<nav class="nav" aria-label="Primary"></nav>
<main class="mh" id="top">
  <p class="kicker">Mathematics Corpus Hub</p>
  <h1>{_e(MISSION.split(". ")[0])}.</h1>
  <div class="mh-statements">
    <section id="mission">
      <h2>Mission</h2>
      <p>{_e(MISSION)}</p>
    </section>
    <section id="vision">
      <h2>Vision</h2>
      <p>{_e(VISION)}</p>
    </section>
    <section id="different">
      <h2>What is different</h2>
      <p>{_e(DIFFERENTIATOR)}</p>
    </section>
  </div>
  <p class="mh-mapnote">This is a map, not a leaderboard. The figures are how many entries in this build carry each label. They are not a score for a person, a project, or a proof assistant. The dependency-ordered list in the vision is not in this version: no ingested source ranks the definitions that block a result.</p>

  <h2 class="scene" id="census">Census of this build</h2>
  <p>{doc["counts"]["entries"]} entries, from the pinned files named at the bottom of this page. A row is one kind of record. A column is the status those records carry.</p>
  {_census(doc)}

  <h2 class="scene" id="map">Mathematics Subject Classification</h2>
  <p>Top-level MSC 2020 areas, named from <code class="inline">_data/msc.yml</code> in 1000-plus. An entry is counted in every area its sources record. A zero means no ingested entry carries that code. It is not a claim that the area is empty in mathematics. {doc["unclassified"]} entries have no MSC code. Mathlib’s overview and undergraduate lists do not record MSC codes; their own headings are the next map.</p>
  <div class="mh-areas" id="msc-map">{_areas(doc)}</div>

  <h2 class="scene" id="outlines">Mathlib’s own outlines</h2>
  <p>These headings are the top level of <code class="inline">docs/overview.yaml</code> and <code class="inline">docs/undergrad.yaml</code>. They are Mathlib’s grouping, not MSC codes. An entry named in two sections is counted in each.</p>
  {_sections(doc)}

  <h2 class="scene" id="list">Entries</h2>
  <p>Search a literature name, a Lean declaration, or a Wikidata id. Filters use the same records as the census.</p>
  <label class="kicker" for="mh-q">Search</label>
  <input id="mh-q" class="mh-search" type="search" autocomplete="off" placeholder="Pythagorean theorem, or irrational_sqrt_two, or Q11518">
  <div class="mh-filters" id="mh-status" role="group" aria-label="Status"></div>
  <div class="mh-filters" id="mh-kind" role="group" aria-label="Kind"></div>
  <p class="mh-meta" id="mh-range"></p>
  <div id="mh-hits"></div>
  <button type="button" class="mh-more" id="mh-more" hidden>Show more</button>
  <article id="mh-detail" class="mh-detail" hidden></article>
  <noscript><p>The entry list needs JavaScript. The records are in <a href="/math/data.json">/math/data.json</a>.</p></noscript>

  <h2 class="scene" id="status-rules">How a status is assigned</h2>
  {_rules(prov["status_rules"])}
  <p>Two entries from the 1000+ list are never merged with each other. An entry from Freek’s list or from a Mathlib outline joins a concept only when its title matches exactly one concept already built. A formal-conjectures declaration joins a concept only when its Lean name matches exactly one declaration already on a concept. Otherwise it stays its own entry.</p>

  <h2 class="scene" id="agents">Asking an agent</h2>
  <p>There is no new MCP tool. The records are a corpus pack in this repository, and the same JSON this page loads. The field <code class="inline">formalization_status</code> is one of <code class="inline">formalized</code>, <code class="inline">partly</code>, <code class="inline">statement-only</code>, <code class="inline">missing</code>. Declaration names are <code class="inline">lean_declarations</code> and <code class="inline">statement_declarations</code>.</p>
  <p>Offline, from a checkout:</p>
  <pre class="code">python3 scripts/math-corpus/lookup.py "Pythagorean theorem"</pre>
  <p>On a node, the pack recipe is <code class="inline">tools/packs/math-formalization/recipe.toml</code>. After <code class="inline">xerj corpus build</code> and <code class="inline">xerj corpus index</code>, <code class="inline">xerj code math-formalization --def</code> matches the declaration names, and a search of <code class="inline">formalization_status</code> is the status. The deployed copy of the same file is <a href="/math/data.json">/math/data.json</a>. Regenerating both is <code class="inline">python3 scripts/math-corpus/refresh.py</code>.</p>

  <h2 class="scene" id="later">Not in this version</h2>
  <ul>
    <li>Paper-level linking. An arXiv or other URL that an ingested file already cites is kept on that entry. There is no paper record, and no join to zbMATH.</li>
    <li>Blocking-definition ranking. Nothing ingested here lists the definitions a result is waiting on, so there is no order of what to formalize next.</li>
    <li>Community corrections. The status is the pinned file’s status. This page has no edit path.</li>
  </ul>

  <h2 class="scene" id="provenance">Sources and licences</h2>
  <ul>
    {''.join(sources)}
  </ul>
  <p>The 1000-plus files also carry a Lean status. This build does not use it. Mathlib’s yaml is the later pin, and it is the status source for those entries. 1000-plus contributes <code class="inline">msc_classification</code> and <code class="inline">wikipedia_links</code>, joined on the Wikidata key.</p>
  <p>The Corpus Hub at <a href="https://hub.xerj.org" rel="external">hub.xerj.org</a> catalogues pinned source corpora. This map is a different object: concept records, rendered here and packed as <code class="inline">math-formalization</code>. The pack’s licence is Apache-2.0 because the Mathlib lists and formal-conjectures are Apache-2.0. The MSC names and Wikipedia titles come from the Unlicense 1000-plus repository and stay marked with that licence on the entries that use them.</p>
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
