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

MISSION = "See what is proved, only stated, and still missing."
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
<html lang="en" data-theme="day">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Xerj Math</title>
<meta name="description" content="Xerj Math is an observatory of paper mathematics against Lean.">
<link rel="preconnect" href="https://fonts.googleapis.com">
<link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>
<link href="https://fonts.googleapis.com/css2?family=Big+Shoulders+Display:wght@700;800&family=IBM+Plex+Sans:wght@400;500;600&family=IBM+Plex+Mono:wght@400;500&family=JetBrains+Mono:wght@400;500&family=Source+Serif+4:opsz,wght@8..60,400;8..60,600;8..60,700&display=swap" rel="stylesheet">
<link rel="icon" href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 100'><rect width='100' height='100' fill='%230b0b0d'/><text x='50' y='68' font-size='60' font-family='Big Shoulders Display,sans-serif' font-weight='900' fill='%23ffc400' text-anchor='middle'>X</text></svg>">
<script src="/theme.js"></script>
<link rel="stylesheet" href="style.css">
<style>
  html[data-theme="night"] {{
    --xm-bg: #070A12; --xm-panel: #0E1320; --xm-ink: #E8EEF7; --xm-mute: #94A3B8;
    --xm-line: rgba(148,163,184,0.16); --xm-proved: #2DD4BF; --xm-sorry: #F59E0B;
    --xm-gap: #F43F5E; --xm-axiom: #FDE68A; --xm-on-proved: #042f2e; --xm-on-sorry: #1c1404; --xm-on-gap: #fff;
    --z-bg: #070A12; --z-ink: #E8EEF7; --z-mute: #94A3B8; --z-faint: #162033; --z-line: #243044;
    --z-accent: #2DD4BF; --z-link: #5EEAD4; --z-focus: #2DD4BF;
  }}
  html[data-theme="day"] {{
    --paper-bg: #EDE9DF;
    --xm-bg: var(--paper-bg); --xm-panel: #EDE9DF; --xm-ink: #141413; --xm-mute: #4A4843;
    --xm-line: #D4D1C7; --xm-proved: #0F766E; --xm-sorry: #B45309;
    --xm-gap: #8F2427; --xm-axiom: #6B4400; --xm-on-proved: #fff; --xm-on-sorry: #fff; --xm-on-gap: #fff;
    --z-bg: var(--paper-bg); --z-ink: #1A1A1A; --z-mute: #4A4843; --z-faint: #E7E5DE; --z-line: #D4D1C7;
    --z-accent: #6B4400; --z-link: #6B4400; --z-focus: #8A5A00;
    --z-brand: #FFC400; --z-on-brand: #1A1A1A;
  }}
  html, body {{ background-color: var(--paper-bg, #EDE9DF); background-image: none; color: var(--xm-ink); }}
  html body::before {{ display: none; }}
  html[data-theme="day"], html[data-theme="day"] body {{ background-color: #EDE9DF; background-image: none; padding-top: 4px; }}
  .nav {{ margin-bottom: 0; padding-bottom: 4px; }}
  html[data-theme="night"], html[data-theme="night"] body {{ background-color: #070A12; background-image: none; }}
  .mh {{
    margin-top: 0;
    font-family: Inter, system-ui, sans-serif;
    background: none;
  }}
  .nav {{ margin-bottom: 8px; padding-bottom: 6px; }}
  .xm-eyebrow {{
    font-family: "IBM Plex Sans", Inter, sans-serif; letter-spacing: 0.14em;
    text-transform: uppercase; font-size: 11px; font-weight: 500; color: var(--z-mute); margin: 0 0 2px;
  }}
  .xm-sr {{ position: absolute; width: 1px; height: 1px; padding: 0; margin: -1px; overflow: hidden; clip: rect(0,0,0,0); border: 0; }}
  .mh h1 {{
    font-family: "Big Shoulders Display", Inter, sans-serif; font-weight: 800; letter-spacing: -0.02em;
    font-size: clamp(34px, 3.4vw, 46px); line-height: 0.86; margin: 0 0 8px; text-transform: none;
  }}
  .xm-dek {{ max-width: 68ch; margin: 0 0 8px; font-size: 16px; line-height: 1.4; color: var(--xm-mute); }}
  .xm-fold {{ display: grid; grid-template-columns: minmax(0, 1.45fr) minmax(260px, 0.8fr); gap: 16px; align-items: start; margin: 8px 0 12px; }}
  .xm-hero-stat {{
    font-family: "Big Shoulders Display", Inter, sans-serif; font-weight: 700;
    font-size: clamp(28px, 3vw, 40px); line-height: 0.95; margin: 12px 0 10px; max-width: 22ch;
  }}
  .xm-prompt-card {{
    background: rgba(20, 20, 19, 0.03); border: 0; margin: 0; padding: 4px 0 8px;
  }}
  .xm-prompt-card .bar {{
    display: flex; justify-content: space-between; align-items: center; gap: 12px;
    padding: 0 0 10px; border-bottom: 0;
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 12px; font-weight: 600;
    letter-spacing: 0.08em; text-transform: uppercase; color: var(--z-mute);
  }}
  #xm-prompt-for {{
    flex: 1; font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 12px; font-weight: 500;
    letter-spacing: 0; text-transform: none; color: #3f3a32;
  }}
  .xm-prompt-card pre {{
    white-space: pre-wrap; overflow-wrap: anywhere; font-family: "IBM Plex Mono", ui-monospace, monospace;
    font-size: 13px; line-height: 1.55; margin: 0; padding: 4px 0 0; color: var(--z-ink);
    background: none; border: 0; max-height: none; overflow: visible;
  }}
  .xm-prompt-card .copy {{
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 14px; font-weight: 600;
    padding: 8px 16px; cursor: pointer; white-space: nowrap; border-radius: 999px;
    background: #FFC400; color: #141413; border: 0;
  }}
  .xm-drawer[open] {{ width: 100%; }}
  #mh-backlog {{
    display: grid; grid-template-columns: 1fr 1fr; gap: 4px 36px; width: 100%;
  }}
  .xm-drawer ul {{ columns: 2; column-gap: 36px; }}
  .xm-progress {{ margin: 8px 0; max-width: none; }}
  .xm-progress .lab {{
    display: flex; justify-content: space-between; gap: 12px;
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 14px; color: var(--z-ink);
  }}
  .xm-progress .lab span:last-child {{ font-family: "JetBrains Mono", ui-monospace, monospace; font-size: 12px; color: #6B4400; }}
  .xm-progress .track {{ height: 3px; background: #E7E5DE; margin: 6px 0 4px; }}
  .xm-progress .fill {{ height: 3px; background: #6B4400; }}
  .xm-set {{ width: 100%; height: auto; display: block; }}
  .xm-set text {{ font-family: "IBM Plex Sans", Inter, sans-serif; fill: #1A1A1A; }}
  html[data-theme="night"] .xm-set text {{ fill: var(--xm-ink); }}
  .mh-lead {{ margin: 0 0 4px; max-width: 42ch; font-size: 15px; line-height: 1.25; color: #141413; }}
  .mh-lead strong {{ font-family: "IBM Plex Sans", Inter, sans-serif; font-weight: 600; letter-spacing: 0.14em;
    text-transform: uppercase; font-size: 12px; color: var(--z-accent); margin-right: 8px; }}
  .mh-controls {{
    display: flex; flex-wrap: wrap; gap: 10px 16px; align-items: end;
    margin: 14px 0 8px; font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 13px;
  }}
  .mh-controls label {{ display: flex; flex-direction: column; gap: 4px; color: var(--xm-mute); }}
  .mh-controls select, .mh-controls input[type="search"], .mh-controls input[type="range"] {{
    background: var(--xm-panel); color: var(--xm-ink); border: 1px solid var(--xm-line);
    border-radius: 0; font: inherit; padding: 6px 8px;
  }}
  .mh-controls input[type="search"] {{ min-width: min(320px, 100%); font-size: 16px; }}
  .mh-controls button {{
    background: transparent; color: var(--z-ink); border: 1px solid var(--z-line);
    border-radius: 0; font-family: "IBM Plex Sans", Inter, sans-serif;
    letter-spacing: 0.08em; text-transform: uppercase; font-size: 12px; font-weight: 600;
    padding: 6px 10px; cursor: pointer;
  }}
  .xm-switch {{
    display: flex; flex-wrap: wrap; gap: 8px; align-items: center; justify-content: center;
    margin: 0; font-family: "IBM Plex Sans", Inter, sans-serif;
  }}
  .xm-switch button, #mh-reset, #mh-zoom-in, #mh-zoom-out {{
    background: transparent; color: #141413; border: 1px solid rgba(20, 20, 19, 0.16);
    border-radius: 999px; font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 13px; font-weight: 500;
    letter-spacing: 0; padding: 7px 14px; cursor: pointer;
  }}
  .xm-switch button[aria-pressed="true"] {{ background: #141413; color: #EDE9DF; border-color: #141413; }}
  .xm-switch button.xm-pill {{ letter-spacing: 0.02em; }}
  html[data-theme="night"] .xm-switch button {{ background: transparent; color: var(--xm-ink); border-color: var(--xm-line); }}
  html[data-theme="night"] .xm-switch button[aria-pressed="true"] {{ background: var(--xm-axiom); color: #070A12; border-color: var(--xm-axiom); }}
  .mh-census-line {{ font-family: "JetBrains Mono", ui-monospace, monospace; font-size: 12px; color: var(--xm-mute); margin: 0 0 8px; }}
  .xm-obs-title {{
    font-family: "Big Shoulders Display", Inter, sans-serif; font-weight: 800; font-size: 40px;
    line-height: 0.92; margin: 28px 0 8px; text-transform: none;
  }}
  .xm-hero {{
    display: flex; justify-content: space-between; align-items: flex-end; gap: 16px;
    margin: 0 0 8px;
  }}
  .xm-hero-copy {{ min-width: 0; }}
  .xm-hero-tools {{
    display: flex; flex-direction: column; align-items: flex-end; gap: 6px; flex: 0 0 auto;
  }}
  .xm-work {{
    display: grid; grid-template-columns: 240px minmax(0, 1fr); gap: 8px 16px; align-items: stretch;
  }}
  .xm-side {{
    border-right: 1px solid rgba(20, 20, 19, 0.12); padding: 2px 12px 0 0; background: transparent;
  }}
  .xm-metrics {{
    display: flex; flex-direction: column; gap: 0; margin: 0;
  }}
  .xm-metric {{
    display: grid; grid-template-columns: 12px 1fr auto; grid-template-rows: auto auto;
    column-gap: 8px; row-gap: 0; width: 100%; text-align: left;
    background: transparent; color: #141413; border: 0;
    border-bottom: 1px solid rgba(20, 20, 19, 0.12); border-radius: 0;
    padding: 8px 0; cursor: pointer;
  }}
  .xm-metric i {{
    grid-row: 1 / span 2; align-self: center; width: 10px; height: 10px; border-radius: 50%;
  }}
  .xm-metric b {{
    grid-column: 2; font-family: "Big Shoulders Display", Inter, sans-serif;
    font-weight: 800; font-size: 28px; line-height: 0.86; letter-spacing: -0.03em;
  }}
  .xm-metric span {{
    grid-column: 2; font-family: "IBM Plex Sans", Inter, sans-serif;
    font-size: 13px; font-weight: 500;
  }}
  .xm-metric em {{
    grid-column: 3; grid-row: 1 / span 2; align-self: center; font-style: normal;
    font-family: "IBM Plex Mono", ui-monospace, monospace; font-size: 12px; color: #5c574e;
  }}
  .xm-metric[aria-pressed="true"] {{ background: rgba(20, 20, 19, 0.045); }}
  .xm-k {{
    margin: 8px 0 4px; font-family: "IBM Plex Sans", Inter, sans-serif;
    font-size: 11px; font-weight: 600; letter-spacing: 0.12em; text-transform: uppercase; color: #6B4400;
  }}
  .xm-lit {{ margin: 0; font-size: 13px; line-height: 1.35; }}
  .xm-lit b {{ font-family: "Big Shoulders Display", Inter, sans-serif; font-size: 28px; font-weight: 800; letter-spacing: -0.03em; }}
  .xm-stone {{ display: inline-block; width: 10px; height: 10px; border-radius: 50%; background: #8C867C; margin-right: 6px; }}
  .xm-side .xm-span {{
    display: block; text-align: left; margin: 8px 0 0; font-size: 12px; color: #6d675c; line-height: 1.35;
  }}
  .mh-stage {{
    position: relative; display: flex; align-items: stretch; gap: 0;
    height: calc(100vh - 210px); min-height: 300px; max-height: none;
    border: 0; background: transparent;
  }}
  .xm-canvas-wrap {{ position: relative; flex: 1 1 auto; min-width: 0; height: 100%; }}
  .xm-stage-tools {{
    position: relative; display: flex; justify-content: center; align-items: center;
    min-height: 30px; margin: 0 0 2px;
  }}
  .xm-tool-extra {{
    position: static; display: flex; gap: 6px; align-items: center;
  }}
  .xm-meta {{
    display: flex; flex-wrap: wrap; justify-content: center; align-items: baseline; gap: 2px 14px;
    margin: 0 0 2px; max-width: 100%;
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 12px; color: #3f3a32;
  }}
  .xm-legend {{
    margin: 0; text-align: center;
    font-family: inherit; font-size: 12px; color: #3f3a32;
  }}
  .xm-legend i {{
    display: inline-block; width: 8px; height: 8px; border-radius: 50%; margin: 0 5px 0 12px; vertical-align: 0;
  }}
  .xm-legend i:first-child {{ margin-left: 0; }}
  .xm-hint, .xm-span {{
    margin: 0; text-align: center;
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 12px; color: #6d675c;
  }}
  .xm-filter[hidden] {{ display: none; }}
  .xm-filter {{
    display: inline-flex; align-items: center; gap: 6px;
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 12px; font-weight: 600;
    border: 1px solid rgba(20, 20, 19, 0.16); border-radius: 999px; padding: 4px 8px 4px 10px;
    background: transparent;
  }}
  .xm-filter button {{
    border: 0; background: transparent; cursor: pointer; font-size: 14px; line-height: 1; padding: 0 2px;
  }}
  .xm-band {{
    display: grid; grid-template-columns: 1fr 1fr; gap: 48px; align-items: start;
    margin: 8px 0 0; padding: 28px 0 8px;
    border-top: 1px solid rgba(20, 20, 19, 0.12);
  }}
  .xm-search label {{
    display: block; font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 12px;
    letter-spacing: 0.12em; text-transform: uppercase; color: #6B4400; margin-bottom: 8px;
  }}
  .xm-search input {{
    width: 100%; box-sizing: border-box; background: transparent; color: #141413;
    border: 0; border-bottom: 1px solid rgba(20, 20, 19, 0.2); border-radius: 0;
    font: 16px Inter, system-ui, sans-serif; padding: 8px 0;
  }}
  #mh-hits {{
    position: static; max-width: none; margin-top: 6px; max-height: none; overflow: visible;
  }}
  .xm-scale-row {{
    display: grid; grid-template-columns: repeat(4, 1fr); gap: 24px; margin: 8px 0 16px;
    border-top: 1px solid rgba(20, 20, 19, 0.12); padding-top: 22px;
  }}
  .xm-scale-row b {{
    display: block; font-family: "Big Shoulders Display", Inter, sans-serif;
    font-weight: 800; font-size: clamp(28px, 3vw, 40px); line-height: 0.9; letter-spacing: -0.02em;
  }}
  .xm-scale-row span {{
    display: block; margin-top: 2px; font-family: "IBM Plex Mono", "JetBrains Mono", ui-monospace, monospace;
    font-size: 12px; color: #3F3A32;
  }}
  .xm-drawer {{ margin: 4px 0 18px; }}
  .xm-drawer summary {{
    cursor: pointer; font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 13px;
    letter-spacing: 0.08em; text-transform: uppercase; color: #6B4400;
  }}
  .xm-foot {{
    margin: 0; font-family: "IBM Plex Mono", "JetBrains Mono", ui-monospace, monospace;
    font-size: 12px; color: #6B4400;
  }}
  .xm-off {{
    position: absolute; width: 1px; height: 1px; overflow: hidden; clip: rect(0, 0, 0, 0);
  }}
  html[data-theme="night"] .mh-stage {{ background: transparent; border: 0; }}
  #mh-graph {{ width: 100%; height: 100%; display: block; touch-action: none; cursor: grab; background: transparent; }}
  #mh-graph:active {{ cursor: grabbing; }}
  #mh-labels {{ position: absolute; inset: 0; pointer-events: none; overflow: hidden; }}
  #mh-labels span {{
    position: absolute; transform: translate(-50%, -50%);
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 12px; line-height: 1.2; color: #141413;
    white-space: nowrap; background: rgba(237, 233, 223, 0.92); border-radius: 999px; padding: 1px 5px;
  }}
  .xm-key {{
    position: absolute; left: 12px; bottom: 12px; z-index: 2; display: flex; flex-wrap: wrap; gap: 8px 12px;
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 12px; color: var(--xm-mute);
    background: color-mix(in srgb, var(--xm-panel) 88%, transparent); border: 1px solid var(--xm-line); padding: 6px 8px;
  }}
  .xm-key i {{ display: inline-block; width: 9px; height: 9px; margin-right: 4px; vertical-align: -1px; border-radius: 50%; }}
  .xm-key i.proved {{ background: var(--xm-proved); }}
  .xm-key i.sorry {{ background: var(--xm-sorry); }}
  .xm-key i.gap {{ background: transparent; box-shadow: inset 0 0 0 1.5px var(--xm-gap); }}
  .xm-key i.axiom {{ background: var(--xm-axiom); }}
  #mh-tip {{
    position: absolute; z-index: 3; max-width: 280px; pointer-events: none;
    background: #EDE9DF; color: var(--xm-ink); border: 0;
    box-shadow: inset 0 -1px 0 rgba(20, 20, 19, 0.12); padding: 8px 10px;
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 13px;
  }}
  #mh-tip strong {{ display: block; font-family: "Big Shoulders Display", Inter, sans-serif; font-size: 22px; font-weight: 700; line-height: 0.95; }}
  #mh-tip span {{ display: block; color: var(--xm-mute); }}
  #mh-panel {{
    position: relative; flex: 0 0 340px; width: 340px; max-width: 100%;
    overflow: visible; height: auto; max-height: none; align-self: flex-start;
    border-left: 1px solid rgba(20, 20, 19, 0.12);
    background: transparent; padding: 4px 12px 16px; font-family: "IBM Plex Sans", Inter, sans-serif;
  }}
  #mh-panel[hidden] {{ display: none; }}
  .xm-panel-head {{ display: flex; justify-content: flex-end; position: sticky; top: 0; background: #EDE9DF; z-index: 2; }}
  .xm-close {{
    width: 32px; height: 32px; border-radius: 999px; border: 1px solid rgba(20, 20, 19, 0.16);
    background: transparent; color: #141413; font-size: 18px; line-height: 1; cursor: pointer;
  }}
  .xm-walk {{
    display: inline-block; margin: 8px 0; border-radius: 999px; border: 1px solid rgba(20, 20, 19, 0.16);
    background: transparent; color: #141413; font-family: "IBM Plex Sans", Inter, sans-serif;
    font-size: 13px; padding: 6px 12px; cursor: pointer;
  }}
  #mh-panel h2 {{
    font-family: "Big Shoulders Display", Inter, sans-serif; font-weight: 800; text-transform: none;
    font-size: 24px; line-height: 1.05; margin: 0 0 8px; overflow-wrap: anywhere;
  }}
  #mh-panel pre, #mh-panel .xm-code, #mh-panel p, #mh-panel li {{ overflow-wrap: anywhere; max-width: 100%; }}
  #mh-panel h3 {{
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 11px; letter-spacing: .14em;
    text-transform: uppercase; color: var(--xm-mute); font-weight: 600; margin: 16px 0 6px;
  }}
  #mh-panel pre, #mh-panel .xm-code {{
    font-family: "JetBrains Mono", ui-monospace, monospace; font-size: 12px; line-height: 1.5;
    white-space: pre-wrap; border: 0; padding: 8px 0; margin: 0;
    max-height: none; overflow: visible; background: rgba(20, 20, 19, 0.035);
  }}
  .xm-id {{ font-family: "JetBrains Mono", ui-monospace, monospace; font-size: 12px; color: var(--xm-mute); }}
  .xm-pills {{ display: flex; flex-wrap: wrap; gap: 6px; margin: 8px 0; }}
  .xm-pill {{
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 12px; letter-spacing: .04em;
    border: 1px solid var(--xm-line); padding: 2px 8px; border-radius: 99px;
  }}
  .xm-pill.proved {{ color: var(--xm-on-proved); background: var(--xm-proved); border-color: var(--xm-proved); }}
  .xm-pill.sorry {{ color: var(--xm-on-sorry); background: var(--xm-sorry); border-color: var(--xm-sorry); }}
  .xm-pill.gap {{ color: var(--xm-on-gap); background: var(--xm-gap); border-color: var(--xm-gap); }}
  .xm-pill.axiom {{ color: #1c1404; background: var(--xm-axiom); border-color: var(--xm-axiom); font-family: "JetBrains Mono", ui-monospace, monospace; }}
  html[data-theme="day"] .xm-pill.axiom {{ color: #fff; }}
  .xm-kw {{ color: var(--xm-proved); }}
  .xm-cmt {{ color: var(--xm-mute); }}
  .xm-sorry {{ color: var(--xm-sorry); }}
  .xm-attr {{ color: var(--xm-axiom); }}
  #mh-panel button.xm-link, #mh-panel li button {{
    background: transparent; color: var(--xm-proved); border: 0; padding: 0; font: inherit; cursor: pointer; text-align: left;
  }}
  #mh-panel ol {{ font-family: "JetBrains Mono", ui-monospace, monospace; font-size: 12px; padding-left: 1.3em; }}
  #mh-panel ol li.axiom {{ color: var(--xm-axiom); }}
  #mh-panel ul {{ margin: 0; padding-left: 1.1em; }}
  #mh-panel li {{ margin: 2px 0; }}
  #mh-hits {{
    position: static; z-index: 2; margin: 10px 0 0; padding: 0; list-style: none;
    background: transparent; border: 0; max-height: none; overflow: visible;
  }}
  #mh-hits button {{
    display: flex; justify-content: space-between; align-items: baseline; gap: 12px;
    width: 100%; text-align: left; background: transparent; color: #141413;
    border: 0; border-bottom: 1px solid rgba(20, 20, 19, 0.12); border-radius: 0;
    font-family: Inter, system-ui, sans-serif; padding: 10px 2px; cursor: pointer;
  }}
  #mh-hits button b {{ font-weight: 550; overflow-wrap: anywhere; }}
  #mh-hits button span {{ flex: none; color: #6d675c; font-size: 12px; }}
  #mh-hits button:hover {{ background: rgba(20, 20, 19, 0.035); }}
  #mh-fallback {{ padding: 12px 0 24px; }}
  .mh-below {{ max-width: 78ch; padding: 28px 0 48px; }}
  .mh-below h2 {{
    font-family: "Big Shoulders Display", Inter, sans-serif; font-weight: 800; text-transform: none;
    font-size: 36px; line-height: 0.95; margin: 28px 0 8px;
  }}
  .mh-census {{ width: 100%; border-collapse: collapse; font-family: var(--font-data); font-size: 14px; }}
  .mh-census th, .mh-census td {{ text-align: left; padding: 6px 12px 6px 0; border-bottom: 1px solid var(--z-line); }}
  .mh-census td.n {{ font-variant-numeric: tabular-nums; font-family: var(--font-mono); }}
  .mh code.inline {{ font-family: var(--font-mono); font-size: 0.92em; }}
  .mh-gap {{ max-width: none; margin: 8px 0 12px; }}
  .mh-gap > p {{ max-width: 68ch; }}
  .mh-gap h2 {{
    font-family: "Big Shoulders Display", Inter, sans-serif; font-weight: 800; text-transform: none;
    font-size: clamp(28px, 3vw, 40px); line-height: 0.95; margin: 8px 0 8px;
  }}
  .xm-fig {{
    margin: 0; padding: 14px 16px 12px; background: #FFFFFF;
    border: 1px solid var(--z-line); border-radius: 0; max-width: none;
  }}
  html[data-theme="night"] .xm-fig, html[data-theme="night"] .xm-prompt-card {{
    background: var(--xm-panel); border-color: var(--xm-line);
  }}
  .xm-fig figcaption {{
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 12px; font-weight: 600;
    letter-spacing: 0.14em; text-transform: uppercase; margin: 0 0 8px; color: var(--z-ink);
  }}
  .xm-fig figcaption span {{
    font-family: "IBM Plex Sans", Inter, sans-serif; color: var(--z-accent); margin-right: 8px;
  }}
  .xm-note {{ font-size: 14px; color: var(--xm-mute); margin: 8px 0 0; }}
  .mh-gap p {{ margin: 0 0 8px; font-size: 16px; line-height: 1.45; }}
  .mh-gap ol {{ margin: 0 0 10px; padding-left: 1.2em; }}
  .mh-gap li {{ margin: 4px 0; }}
  .mh-legend {{ display: flex; flex-wrap: wrap; gap: 8px 14px; font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 12px; margin: 6px 0; }}
  .mh-legend i {{ display: inline-block; width: 12px; height: 12px; margin-right: 4px; vertical-align: -2px; }}
  .mh-sw-formalized {{ background: var(--xm-proved); }}
  .mh-sw-partly {{ background: transparent; box-shadow: inset 0 0 0 1.5px var(--xm-sorry); }}
  .mh-sw-statement-only {{ background: var(--xm-sorry); }}
  .mh-sw-missing {{ background: var(--xm-gap); }}
  .mh-sw-no-lean-status {{ background: transparent; box-shadow: inset 0 0 0 1.5px var(--z-line); }}
  .mh-bar-row {{ display: grid; grid-template-columns: minmax(8rem, 16rem) 1fr auto; gap: 8px; align-items: center; margin: 5px 0; }}
  .mh-bar-row span, .mh-bar-row > button {{ font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 13px; color: var(--xm-ink); }}
  .mh-bar {{ display: flex; height: 18px; background: color-mix(in srgb, var(--xm-ink) 6%, transparent); }}
  .mh-bar button {{
    height: 100%; border: 0; padding: 0; font-family: "JetBrains Mono", ui-monospace, monospace;
    font-size: 11px; cursor: pointer; min-width: 3px; overflow: hidden;
  }}
  .mh-bar button.formalized {{ background: var(--xm-proved); color: var(--xm-on-proved); }}
  .mh-bar button.partly {{ background: transparent; color: var(--xm-sorry); box-shadow: inset 0 0 0 1px var(--xm-sorry); }}
  .mh-bar button.statement-only {{ background: var(--xm-sorry); color: var(--xm-on-sorry); }}
  .mh-bar button.missing {{ background: var(--xm-gap); color: var(--xm-on-gap); }}
  .mh-bar button.no-lean-status {{ background: transparent; color: var(--z-ink); box-shadow: inset 0 0 0 1px var(--z-line); }}
  .mh-bar-n {{ font-family: "JetBrains Mono", ui-monospace, monospace; font-size: 12px; color: var(--xm-mute); font-variant-numeric: tabular-nums; }}
  .mh-funnel button {{
    display: block; text-align: left; margin: 5px 0; border: 0; border-left: 3px solid var(--xm-proved);
    background: color-mix(in srgb, var(--xm-proved) 16%, var(--xm-panel)); color: var(--xm-ink);
    font-family: "JetBrains Mono", ui-monospace, monospace; font-size: 12px; padding: 6px 8px; cursor: default;
  }}
  .mh-callout {{
    display: grid; grid-template-columns: 1fr 1fr; gap: 0; border: 1px solid var(--xm-line); margin-top: 8px;
  }}
  .mh-callout button {{
    grid-column: 1 / -1; text-align: left; background: transparent; color: var(--xm-proved);
    border: 0; border-top: 1px solid var(--xm-line); font-family: "IBM Plex Sans", Inter, sans-serif;
    font-size: 13px; padding: 8px 10px; cursor: pointer;
  }}
  .mh-callout div {{ padding: 8px 10px; }}
  .mh-callout strong {{
    display: block; font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 11px; letter-spacing: .12em;
    text-transform: uppercase; color: var(--xm-mute); font-weight: 600;
  }}
  .mh-callout code {{ font-family: "JetBrains Mono", ui-monospace, monospace; font-size: 12px; word-break: break-all; }}
  .mh-toggle {{ display: flex; gap: 8px; margin: 4px 0 8px; }}
  .mh-toggle button {{
    background: transparent; color: var(--xm-ink); border: 1px solid var(--xm-line);
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 13px; padding: 4px 8px; cursor: pointer;
  }}
  .mh-toggle button[aria-pressed="true"] {{ border-color: var(--xm-proved); color: var(--xm-proved); }}
  .xm-fig0 {{
    margin: 8px 0 6px; padding: 8px 14px 8px;
    border: 1px solid var(--z-line); background: transparent;
  }}
  .xm-fig0-kicker {{
    margin: 0; font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 12px; font-weight: 600;
    letter-spacing: 0.16em; text-transform: uppercase; color: #6B4400;
  }}
  .xm-fig0 h2 {{
    margin: 0 0 4px; font-family: "Big Shoulders Display", Inter, sans-serif;
    font-weight: 800; font-size: 26px; line-height: 0.95;
  }}
  .xm-dial {{
    display: grid; grid-template-columns: minmax(260px, 380px) minmax(220px, 1fr);
    gap: 4px 28px; align-items: center;
  }}
  .xm-ring {{ position: relative; }}
  .xm-set0 {{ width: 100%; height: auto; display: block; }}
  .xm-set0 text {{ font-family: "IBM Plex Sans", Inter, sans-serif; fill: currentColor; }}
  .xm-set0 .arc {{ fill: none; stroke-width: 34; cursor: pointer; transition: stroke-width .18s ease, opacity .18s ease; }}
  .xm-dial.is-on .arc {{ opacity: 0.38; }}
  .xm-dial.is-on .arc.hot {{ opacity: 1; stroke-width: 46; }}
  .xm-readout {{
    position: absolute; left: 50%; top: 50%; transform: translate(-50%, -50%);
    width: 42%; margin: 0; padding: 0; border: 0; background: transparent; color: inherit;
    text-align: center; cursor: pointer;
  }}
  .xm-readout .pct {{
    display: block; font-family: "Big Shoulders Display", Inter, sans-serif;
    font-weight: 800; font-size: 58px; line-height: 0.84; letter-spacing: -0.03em;
  }}
  .xm-readout .lab {{
    display: block; margin-top: 2px; font-family: "IBM Plex Sans", Inter, sans-serif;
    font-size: 12px; font-weight: 600; letter-spacing: 0.14em;
  }}
  .xm-readout .frac, .xm-readout .say, .xm-readout .ex, .xm-readout .hint {{
    display: block; font-family: "IBM Plex Mono", "JetBrains Mono", ui-monospace, monospace;
    font-size: 11px; line-height: 1.35; color: #3F3A32;
  }}
  .xm-readout .hint {{ color: #6B4400; margin-top: 2px; }}
  .xm-chips {{ display: flex; flex-wrap: wrap; gap: 6px; margin-top: 8px; }}
  .xm-chip {{
    display: inline-flex; align-items: center; gap: 6px;
    background: rgba(255,255,255,0.86); color: #1A1A1A; border: 1px solid #D4D1C7;
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 13px; font-weight: 600;
    padding: 5px 8px; cursor: pointer;
  }}
  .xm-chip[aria-pressed="true"] {{ background: #1A1A1A; color: #fff; border-color: #1A1A1A; }}
  .xm-chip i {{ width: 9px; height: 9px; display: inline-block; border-radius: 50%; }}
  .xm-snap {{
    margin: 6px 0 0; padding-top: 6px; border-top: 1px solid #C8C2B4;
    font-family: "IBM Plex Mono", "JetBrains Mono", ui-monospace, monospace;
    font-size: 12px; line-height: 1.4; color: #3F3A32;
  }}
  html[data-theme="night"] .xm-fig0 {{ border-color: var(--xm-line); }}
  html[data-theme="night"] .xm-snap, html[data-theme="night"] .xm-readout .frac {{ color: var(--xm-mute); }}
  html[data-theme="night"] .xm-pill {{ border-bottom-color: var(--xm-line); }}
  @media (max-width: 960px) {{
    .xm-hero {{ flex-direction: column; align-items: flex-start; }}
    .xm-hero-tools {{ align-items: flex-start; }}
    .xm-work {{ grid-template-columns: 1fr; }}
    .xm-side {{ border-right: 0; border-bottom: 1px solid rgba(20, 20, 19, 0.12); padding: 0 0 8px; }}
  }}
  @media (max-width: 800px) {{
    .mh-stage {{ height: 68vh; min-height: 360px; max-height: none; flex-direction: column; }}
    #mh-graph {{ height: 100%; min-height: 320px; }}
    #mh-panel {{ position: relative; flex: none; width: auto; height: auto; max-height: none; overflow: visible; border-left: 0; border-top: 1px solid rgba(20, 20, 19, 0.12); }}
    #mh-backlog, .xm-drawer ul {{ display: block; columns: 1; }}
    .xm-key {{ position: static; margin: 8px; }}
    .mh-bar-row {{ grid-template-columns: 1fr; }}
    .mh-callout {{ grid-template-columns: 1fr; }}
    .xm-fold {{ grid-template-columns: 1fr; }}
    .xm-fig0 h2 {{ font-size: 22px; }}
    .xm-band, .xm-scale-row {{ grid-template-columns: 1fr; }}
    .xm-hero {{ flex-direction: column; align-items: flex-start; }}
    .xm-hero-tools, .xm-stage-tools {{ align-items: flex-start; }}
    .xm-work {{ grid-template-columns: 1fr; }}
    .xm-side {{ border-right: 0; border-bottom: 1px solid rgba(20, 20, 19, 0.12); padding: 0 0 8px; }}
  }}
</style>
</head>
<body>
<nav class="nav" aria-label="Primary"></nav>
<main class="mh" id="top">
  <header class="xm-hero">
    <div class="xm-hero-copy">
      <p class="xm-eyebrow" id="mh-eyebrow">Updated</p>
      <h1>Xerj Math</h1>
      <p class="mh-lead">{_e(MISSION)}</p>
    </div>
    <div class="xm-hero-tools">
      <div class="xm-switch" id="mh-switch" role="tablist" aria-label="Observatory layout">
        <button type="button" role="tab" data-view="landscape" aria-pressed="true">Landscape + history</button>
        <button type="button" role="tab" data-view="history" aria-pressed="false">History only</button>
        <button type="button" role="tab" data-view="radial" aria-pressed="false">Radial atlas</button>
      </div>
      <div class="xm-tool-extra">
        <button type="button" id="mh-zoom-out" aria-label="Zoom out">−</button>
        <button type="button" id="mh-zoom-in" aria-label="Zoom in">+</button>
        <button type="button" id="mh-reset">Reset</button>
      </div>
    </div>
  </header>
  <section id="observatory" aria-labelledby="obs-title">
  <h2 class="xm-sr" id="obs-title">Observatory</h2>
  <p class="xm-sr" id="obs-dek"></p>
  <div class="xm-off">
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
      <input id="mh-d0" type="range" min="0" max="19" value="0" aria-label="Minimum declaration distance from an axiom">
    </label>
    <label>to <output id="mh-d1v">19</output>
      <input id="mh-d1" type="range" min="0" max="19" value="19" aria-label="Maximum declaration distance from an axiom">
    </label>
  </div>
  <div class="xm-work">
    <aside class="xm-side">
      <p class="xm-k">Published math</p>
      <div id="mh-lit"></div>
      <p class="xm-k">Tracked named list</p>
      <div class="xm-metrics" id="mh-chips" role="group" aria-label="Coverage"></div>
      <p class="xm-filter" id="mh-filter" hidden></p>
      <p class="xm-span" id="mh-span"></p>
    </aside>
    <div class="mh-stage" id="stage">
      <div class="xm-canvas-wrap">
        <canvas id="mh-graph" tabindex="0" aria-label="Three-dimensional map. Solid teal is formalized. Ochre frames are statement only. Faint marks are missing. Drag to orbit. Plus and minus zoom. Escape closes the detail."></canvas>
        <div id="mh-labels" aria-hidden="true"></div>
        <div id="mh-tip" hidden></div>
      </div>
    </div>
  </div>
  <aside id="mh-panel" hidden aria-live="polite"></aside>
  </section>
  <div class="xm-band">
    <div class="xm-search">
      <label for="mh-q">Search</label>
      <input id="mh-q" type="search" autocomplete="off" placeholder="Search {doc['counts']['entries']:,} concepts" aria-keyshortcuts="/">
      <ul id="mh-hits"></ul>
    </div>
    <div class="xm-prompt-card" id="xm-invite">
      <div class="bar"><span>Give this to your AI agent</span><span id="xm-prompt-for"></span><button type="button" class="copy" id="xm-copy">Copy the prompt</button></div>
      <pre id="xm-prompt">Help formalize one open gap in Xerj Math (math.xerj.org).

1. Pick a missing theorem from the observatory.
2. Write a Lean 4 statement and proof against current Mathlib. Do not use sorry. Do not add axioms beyond the standard Lean kernel axioms.
3. Check it with lake build.
4. Bring back the statement, the proof, the declaration name, and the check. Do not open a pull request to Mathlib.</pre>
    </div>
  </div>
  <div class="xm-scale-row" id="mh-scale"></div>
  <details class="xm-drawer">
    <summary>Sources, methodology and full backlog</summary>
    <div id="mh-backlog"></div>
    <p>{note}</p>
    <p id="mh-date-note"></p>
    <p>Records: <a href="data.json">data.json</a>, <a href="graph.json">graph.json</a>, <a href="canon.json">canon.json</a>, <a href="dates.json">dates.json</a>, <a href="audit.json">audit.json</a>.</p>
    <ul>{''.join(sources)}</ul>
  </details>
  <div id="mh-fallback" hidden>
    <p>This browser has no WebGL.</p>
    <ol id="mh-flat"></ol>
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
