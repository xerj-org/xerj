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
    --xm-bg: var(--paper-bg); --xm-panel: #FFFFFF; --xm-ink: #1A1A1A; --xm-mute: #4A4843;
    --xm-line: #D4D1C7; --xm-proved: #0F766E; --xm-sorry: #B45309;
    --xm-gap: #8F2427; --xm-axiom: #6B4400; --xm-on-proved: #fff; --xm-on-sorry: #fff; --xm-on-gap: #fff;
    --z-bg: var(--paper-bg); --z-ink: #1A1A1A; --z-mute: #4A4843; --z-faint: #E7E5DE; --z-line: #D4D1C7;
    --z-accent: #6B4400; --z-link: #6B4400; --z-focus: #8A5A00;
    --z-brand: #FFC400; --z-on-brand: #1A1A1A;
  }}
  html, body {{ background-color: var(--paper-bg, #EDE9DF); background-image: none; color: var(--xm-ink); }}
  html body::before {{ display: none; }}
  html[data-theme="day"] body {{ background-color: var(--paper-bg, #EDE9DF); background-image: none; }}
  html[data-theme="night"], html[data-theme="night"] body {{ background-color: #070A12; background-image: none; }}
  @media (prefers-reduced-motion: reduce) {{
    html[data-theme="day"], html[data-theme="day"] body {{
      background-color: #FFFFFF;
      background-image: linear-gradient(to bottom, #EDE9DF 0, #FFFFFF 72vh);
      background-attachment: fixed;
      background-repeat: no-repeat;
    }}
  }}
  .mh {{
    margin-top: calc(var(--sp-16) * -1 + 12px);
    font-family: Inter, system-ui, sans-serif;
    background: none;
  }}
  .xm-kicker {{
    font-family: "IBM Plex Sans", Inter, sans-serif; letter-spacing: 0.14em;
    text-transform: uppercase; font-size: 12px; font-weight: 500; color: var(--z-mute); margin: 0 0 8px;
  }}
  .xm-kicker b {{ color: var(--z-accent); font-weight: 600; letter-spacing: 0.24em; margin-right: 8px; }}
  .xm-sr {{ position: absolute; width: 1px; height: 1px; padding: 0; margin: -1px; overflow: hidden; clip: rect(0,0,0,0); border: 0; }}
  .mh h1 {{
    font-family: "Big Shoulders Display", Inter, sans-serif; font-weight: 800; letter-spacing: -0.02em;
    font-size: clamp(56px, 7vw, 88px); line-height: 0.88; margin: 0 0 8px; text-transform: none;
  }}
  .xm-dek {{ max-width: 68ch; margin: 0 0 8px; font-size: 16px; line-height: 1.4; color: var(--xm-mute); }}
  .xm-fold {{ display: grid; grid-template-columns: minmax(0, 1.45fr) minmax(260px, 0.8fr); gap: 16px; align-items: start; margin: 8px 0 12px; }}
  .xm-hero-stat {{
    font-family: "Big Shoulders Display", Inter, sans-serif; font-weight: 700;
    font-size: clamp(28px, 3vw, 40px); line-height: 0.95; margin: 12px 0 10px; max-width: 22ch;
  }}
  .xm-prompt-card {{
    background: #FFFFFF; border: 1px solid var(--z-brand-deep, #8A5A00); margin: 0;
  }}
  .xm-prompt-card .bar {{
    display: flex; justify-content: space-between; align-items: center; gap: 12px;
    padding: 10px 14px; border-bottom: 1px solid var(--z-line);
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 12px; font-weight: 600;
    letter-spacing: 0.08em; text-transform: uppercase; color: var(--z-mute);
  }}
  .xm-prompt-card pre {{
    white-space: pre-wrap; overflow-wrap: anywhere; font-family: "JetBrains Mono", ui-monospace, monospace;
    font-size: 13px; line-height: 1.55; margin: 0; padding: 14px; color: var(--z-ink);
    background: none; border: 0; max-height: 280px; overflow: auto;
  }}
  .xm-prompt-card .copy {{
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 14px; font-weight: 600;
    padding: 8px 14px; cursor: pointer; white-space: nowrap;
    background: #FFC400; color: #1A1A1A; border: 1px solid #8A5A00;
  }}
  .xm-progress {{ margin: 14px 0; max-width: 880px; }}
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
  .mh-lead {{ margin: 0 0 4px; max-width: 78ch; font-size: 15px; line-height: 1.4; }}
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
    display: flex; flex-wrap: wrap; gap: 6px; align-items: center;
    margin: 0 0 8px; font-family: "IBM Plex Sans", Inter, sans-serif;
  }}
  .xm-switch button {{
    background: #FFFFFF; color: var(--z-ink); border: 1px solid var(--z-line);
    border-radius: 0; font-family: inherit; font-size: 12px; font-weight: 600;
    letter-spacing: 0.04em; padding: 7px 10px; cursor: pointer;
  }}
  .xm-switch button[aria-pressed="true"] {{ background: #1A1A1A; color: #FFFFFF; border-color: #1A1A1A; }}
  .xm-switch button.xm-pill {{ letter-spacing: 0.02em; }}
  html[data-theme="night"] .xm-switch button {{ background: transparent; color: var(--xm-ink); border-color: var(--xm-line); }}
  html[data-theme="night"] .xm-switch button[aria-pressed="true"] {{ background: var(--xm-axiom); color: #070A12; border-color: var(--xm-axiom); }}
  .mh-census-line {{ font-family: "JetBrains Mono", ui-monospace, monospace; font-size: 12px; color: var(--xm-mute); margin: 0 0 8px; }}
  .xm-obs-title {{
    font-family: "Big Shoulders Display", Inter, sans-serif; font-weight: 800; font-size: 40px;
    line-height: 0.92; margin: 28px 0 8px; text-transform: none;
  }}
  .mh-stage {{
    position: relative; height: 520px; min-height: 480px;
    border: 1px solid var(--z-line); background: #FFFFFF;
  }}
  html[data-theme="night"] .mh-stage {{ background: #070A12; border-color: var(--xm-line); }}
  #mh-graph {{ width: 100%; height: 100%; display: block; touch-action: none; cursor: grab; }}
  #mh-graph:active {{ cursor: grabbing; }}
  #mh-labels {{ position: absolute; inset: 0; pointer-events: none; overflow: hidden; }}
  #mh-labels span {{
    position: absolute; transform: translate(8px, -50%);
    font-family: "JetBrains Mono", ui-monospace, monospace; font-size: 11px; color: var(--xm-axiom);
    white-space: nowrap; text-shadow: none;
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
    background: var(--xm-panel); color: var(--xm-ink); border: 1px solid var(--xm-line); padding: 8px 10px;
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 13px;
  }}
  #mh-tip strong {{ display: block; font-family: "Big Shoulders Display", Inter, sans-serif; font-size: 22px; font-weight: 700; line-height: 0.95; }}
  #mh-tip span {{ display: block; color: var(--xm-mute); }}
  #mh-panel {{
    position: absolute; top: 0; right: 0; bottom: 0; width: min(420px, 100%);
    overflow: auto; border-left: 1px solid var(--xm-line); background: var(--xm-panel);
    padding: 16px 18px 28px; font-family: "IBM Plex Sans", Inter, sans-serif;
  }}
  #mh-panel h2 {{
    font-family: "Big Shoulders Display", Inter, sans-serif; font-weight: 800; text-transform: none;
    font-size: clamp(28px, 3vw, 40px); line-height: 0.92; margin: 4px 0 8px;
  }}
  #mh-panel h3 {{
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 11px; letter-spacing: .14em;
    text-transform: uppercase; color: var(--xm-mute); font-weight: 600; margin: 16px 0 6px;
  }}
  #mh-panel pre, #mh-panel .xm-code {{
    font-family: "JetBrains Mono", ui-monospace, monospace; font-size: 12px; line-height: 1.5;
    white-space: pre-wrap; border: 1px solid var(--xm-line); padding: 8px 10px; margin: 0;
    max-height: 220px; overflow: auto; background: color-mix(in srgb, var(--xm-bg) 70%, transparent);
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
    position: absolute; z-index: 2; left: 12px; top: 8px; margin: 0; padding: 0; list-style: none;
    background: var(--xm-panel); border: 1px solid var(--xm-line); max-width: min(420px, calc(100% - 24px));
  }}
  #mh-hits button {{
    display: block; width: 100%; text-align: left; background: transparent; color: var(--z-ink);
    border: 0; border-bottom: 1px solid var(--z-line); border-radius: 0;
    font-family: Inter, system-ui, sans-serif; padding: 8px 10px; cursor: pointer;
  }}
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
    margin: 14px 0 6px; padding: 12px 16px 10px;
    border: 1px solid var(--z-line); background: transparent;
  }}
  .xm-fig0-cap {{
    display: flex; flex-wrap: wrap; gap: 8px 18px; align-items: baseline;
    margin: 0 0 8px; padding-bottom: 6px; border-bottom: 1px solid #1A1A1A;
  }}
  .xm-fig0-kicker {{
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 12px; font-weight: 600;
    letter-spacing: 0.16em; text-transform: uppercase; color: #6B4400;
  }}
  .xm-fig0-cap h2 {{
    margin: 0; font-family: "Big Shoulders Display", Inter, sans-serif;
    font-weight: 800; font-size: 28px; line-height: 0.95; letter-spacing: 0;
  }}
  .xm-ends {{
    display: grid; grid-template-columns: 1fr auto 1fr; gap: 16px; align-items: end;
    margin: 0 0 8px;
  }}
  .xm-ends p {{ margin: 0; }}
  .xm-ends .where {{
    font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 12px; font-weight: 600;
    letter-spacing: 0.14em; text-transform: uppercase; color: #6B4400;
  }}
  .xm-ends .big {{
    font-family: "Big Shoulders Display", Inter, sans-serif; font-weight: 800;
    font-size: 52px; line-height: 0.86; letter-spacing: -0.02em; font-variant-numeric: tabular-nums;
  }}
  .xm-ends .go {{ text-align: right; }}
  .xm-ends .go .big {{ color: #0F766E; }}
  .xm-ends .sub {{
    font-family: "IBM Plex Mono", "JetBrains Mono", ui-monospace, monospace;
    font-size: 12px; color: #3F3A32; margin-top: 4px;
  }}
  .xm-arrow {{
    font-family: "Big Shoulders Display", Inter, sans-serif; font-size: 28px; font-weight: 700;
    color: #6B4400; padding-bottom: 4px;
  }}
  .xm-pipe {{
    display: grid; grid-template-columns: repeat(4, 1fr); gap: 0;
    list-style: none; padding: 0; margin: 0 0 10px;
  }}
  .xm-pipe li {{
    border-top: 1px solid #1A1A1A; padding: 6px 12px 0 0;
  }}
  .xm-pipe li + li {{ border-left: 1px solid #C8C2B4; padding-left: 12px; }}
  .xm-pipe b {{
    display: block; font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 13px; font-weight: 600;
  }}
  .xm-pipe span {{
    display: block; margin-top: 4px; font-family: "IBM Plex Mono", "JetBrains Mono", ui-monospace, monospace;
    font-size: 12px; line-height: 1.35; color: #3F3A32;
  }}
  .xm-sci {{ margin: 0 0 8px; }}
  @media (min-width: 960px) {{
    #mh-tracks {{ display: grid; grid-template-columns: 1fr 1fr; column-gap: 28px; align-items: start; }}
    #mh-tracks .xm-scale {{ grid-column: 1 / -1; }}
  }}
  .xm-sci-top {{
    display: flex; justify-content: space-between; gap: 16px; align-items: baseline;
  }}
  .xm-sci-name {{
    margin: 0; font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 15px; font-weight: 600;
  }}
  .xm-sci-k {{
    margin: 0; font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 11px; font-weight: 600;
    letter-spacing: 0.12em; text-transform: uppercase; color: #6B4400;
  }}
  .xm-sci-frac {{
    margin: 0; text-align: right; font-family: "IBM Plex Mono", "JetBrains Mono", ui-monospace, monospace;
    font-size: 13px; font-variant-numeric: tabular-nums;
  }}
  .xm-sci-frac b {{
    display: block; font-family: "Big Shoulders Display", Inter, sans-serif;
    font-weight: 800; font-size: 28px; line-height: 0.85; letter-spacing: -0.02em;
  }}
  .xm-rail {{
    position: relative; display: flex; height: 16px; margin: 4px 0 0;
    background: #E7E5DE;
  }}
  .xm-rail i {{ display: block; height: 100%; }}
  .xm-rail i.proved {{ background: #0F766E; }}
  .xm-rail i.partly {{ background: #6B4400; }}
  .xm-rail i.stmt {{ background: #B45309; }}
  .xm-rail i.miss {{ background: #991B1B; }}
  .xm-rail i.bulk {{ background: #B45309; }}
  .xm-rail::after {{
    content: ""; position: absolute; inset: 0; pointer-events: none;
    background: repeating-linear-gradient(90deg, transparent 0, transparent calc(25% - 0.5px), rgba(26,26,26,0.55) calc(25% - 0.5px), rgba(26,26,26,0.55) calc(25% + 0.5px));
  }}
  .xm-ticks {{
    display: flex; justify-content: space-between; margin: 3px 0 0;
    font-family: "IBM Plex Mono", "JetBrains Mono", ui-monospace, monospace;
    font-size: 11px; color: #6B4400; font-variant-numeric: tabular-nums;
  }}
  .xm-legend {{
    margin: 2px 0 0; font-family: "IBM Plex Sans", Inter, sans-serif; font-size: 12px; line-height: 1.35; color: #3F3A32;
  }}
  .xm-legend b {{ font-weight: 600; color: #1A1A1A; font-variant-numeric: tabular-nums; }}
  .xm-scale {{
    display: flex; flex-wrap: wrap; gap: 8px 22px; margin: 2px 0 0;
    font-family: "IBM Plex Mono", "JetBrains Mono", ui-monospace, monospace; font-size: 12px;
  }}
  html[data-theme="night"] .xm-fig0 {{ border-color: var(--xm-line); }}
  html[data-theme="night"] .xm-fig0-cap {{ border-bottom-color: var(--xm-line); }}
  html[data-theme="night"] .xm-pipe li {{ border-top-color: var(--xm-line); }}
  html[data-theme="night"] .xm-rail {{ background: #241c14; }}
  html[data-theme="night"] .xm-legend b {{ color: var(--xm-ink); }}
  @media (max-width: 800px) {{
    .mh-stage {{ height: auto; min-height: 0; }}
    #mh-graph {{ height: 70vh; min-height: 420px; }}
    #mh-panel {{ position: static; width: auto; border-left: 0; border-top: 1px solid var(--xm-line); }}
    .xm-key {{ position: static; margin: 8px; }}
    .mh-bar-row {{ grid-template-columns: 1fr; }}
    .mh-callout {{ grid-template-columns: 1fr; }}
    .xm-fold {{ grid-template-columns: 1fr; }}
    .xm-ends {{ grid-template-columns: 1fr; }}
    .xm-ends .go {{ text-align: left; }}
    .xm-arrow {{ display: none; }}
    .xm-pipe {{ grid-template-columns: 1fr 1fr; }}
    #mh-tracks {{ display: block; }}
    .xm-ends .big {{ font-size: 48px; }}
  }}
</style>
</head>
<body>
<nav class="nav" aria-label="Primary"></nav>
<main class="mh" id="top">
  <p class="xm-kicker"><b>XERJ</b> math.xerj.org</p>
  <h1>Xerj Math</h1>
  <p class="mh-lead"><strong>Mission</strong> {_e(MISSION)}</p>
  <p class="mh-lead"><strong>Vision</strong> {_e(VISION)}</p>
  <figure class="xm-fig0" id="mh-trajectory" aria-labelledby="fig0-title">
    <div class="xm-fig0-cap">
      <p class="xm-fig0-kicker">Fig. 0 · State of the corpus</p>
      <h2 id="fig0-title">Where we are → where we are going</h2>
    </div>
    <div class="xm-ends">
      <div>
        <p class="where">Where we are</p>
        <p class="big" id="mh-now">—</p>
        <p class="sub" id="mh-now-sub">Formalized concepts, counted from data.json</p>
      </div>
      <p class="xm-arrow" aria-hidden="true">→</p>
      <div class="go">
        <p class="where">Where we are going</p>
        <p class="big" id="mh-goal">100%</p>
        <p class="sub" id="mh-goal-sub">Every tracked concept machine-checked</p>
      </div>
    </div>
    <ol class="xm-pipe" id="mh-pipe"></ol>
    <div id="mh-tracks"></div>
  </figure>
  <section id="observatory" aria-labelledby="obs-title">
  <h2 class="xm-obs-title" id="obs-title">Observatory</h2>
  <p class="xm-dek" id="obs-dek">The floor is MSC group by record kind. Ochre arcs lift the dated records onto the timeline.</p>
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
    <button type="button" id="mh-reset">Reset view</button>
  </div>
  <p class="mh-census-line" id="mh-census-line">{_e(line)}</p>
  <div class="xm-switch" id="mh-switch" role="tablist" aria-label="Observatory layout">
    <button type="button" role="tab" data-view="landscape" aria-pressed="true">Landscape + history</button>
    <button type="button" role="tab" data-view="radial" aria-pressed="false">Radial atlas</button>
    <button type="button" class="xm-pill" id="mh-hist" aria-pressed="false">History only</button>
  </div>
  <div class="mh-stage" id="stage">
    <canvas id="mh-graph" tabindex="0" aria-label="Layered observatory. Kernel axioms at the base, centuries across, MSC sections in depth, height as declaration distance. Arrow keys orbit, plus and minus zoom, escape leaves a walk."></canvas>
    <div id="mh-labels" aria-hidden="true"></div>
    <div class="xm-key" aria-hidden="true">
      <span><i class="proved"></i>Proved</span>
      <span><i class="sorry"></i>sorryAx or statement</span>
      <span><i class="gap"></i>Missing</span>
      <span><i class="axiom"></i>Kernel axiom</span>
    </div>
    <div id="mh-tip" hidden></div>
    <ul id="mh-hits" hidden></ul>
    <aside id="mh-panel" hidden aria-live="polite"></aside>
  </div>
  </section>
  <p class="xm-hero-stat" id="xm-hero-stat">The paper-to-Lean gap in this build.</p>
  <p class="xm-dek" id="xm-hero-union"></p>
  <section class="mh-gap" id="gap" aria-labelledby="gap-title">
    <h2 id="gap-title" class="xm-sr">The gap between paper math and Lean</h2>
    <div class="xm-fold">
      <figure class="xm-fig">
        <figcaption><span>Fig. 1</span> The formalization gap as superposed sets</figcaption>
        <div class="mh-legend" id="mh-gap-legend"></div>
        <div id="mh-gap-coverage"></div>
        <p class="xm-note" id="mh-gap-cov">Counts load with the corpus.</p>
        <div id="mh-gap-union"></div>
        <p class="xm-note" id="mh-gap-union-note"></p>
      </figure>
      <div class="xm-prompt-card" id="xm-invite">
        <div class="bar"><span>Give this to your AI agent</span><button type="button" class="copy" id="xm-copy">Copy the prompt</button></div>
        <pre id="xm-prompt">Help formalize one open gap in Xerj Math (math.xerj.org).

1. Pick a missing theorem from the observatory. Prefer one with a Wikidata id or an MSC section.
2. Write a Lean 4 statement and proof of that result against current Mathlib, using definitions Mathlib already has. Do not use sorry. Do not add axioms beyond the standard Lean kernel axioms.
3. Check it with lake build.
4. Bring back the statement, the proof, the declaration name, and the check. Do not open a pull request to Mathlib. There is no bounty and no leaderboard.</pre>
      </div>
    </div>
    <p>{_e(DIFFERENTIATOR)} A paper says “Pythagorean theorem”. This mathlib states <code class="inline">EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two</code>. The elaborated walk still passes through <code class="inline">Rat.linearOrder</code>, <code class="inline">Real.instMul</code>, and <code class="inline">NormedDivisionRing.toNormMulClass</code>.</p>
    <figure class="xm-fig">
      <figcaption><span>Fig. 2</span> Lean declarations as proportioned sets</figcaption>
      <p class="xm-note" id="mh-gap-funnel-note"></p>
      <div id="mh-gap-funnel"></div>
      <div id="mh-gap-lean"></div>
      <div class="mh-callout">
        <div><strong>Paper</strong> Pythagorean theorem</div>
        <div><strong>Lean</strong> <code>EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two</code></div>
        <button type="button" id="mh-pyth">Open this theorem in the observatory</button>
      </div>
    </figure>
    <figure class="xm-fig">
      <figcaption><span>Fig. 3</span> MSC 2020 coverage and gaps</figcaption>
      <div class="mh-toggle">
        <button type="button" id="mh-msc-gaps" aria-pressed="true">Most gaps</button>
        <button type="button" id="mh-msc-all" aria-pressed="false">Most concepts</button>
      </div>
      <div id="mh-gap-msc"></div>
      <p class="xm-note">A one-digit code in the source is read as its two-digit section. A row shows the entries whose first code falls in that section.</p>
    </figure>
  </section>
  <section id="backlog" aria-labelledby="backlog-title">
    <h2 class="xm-obs-title" id="backlog-title">Data ingestion and backlog</h2>
    <div id="mh-backlog"></div>
  </section>
  <div id="mh-fallback" hidden>
    <p>This browser has no WebGL. Choosing a result still shows the flattened declaration path from an axiom and the declaration source.</p>
    <ol id="mh-flat"></ol>
  </div>
  <div class="mh-below">
    <h2>What the picture is</h2>
    <p>{note}</p>
    <p id="mh-date-note">The time axis is gapped: Antiquity, then centuries, then decades and years. A dated concept sits at its verified year inside its segment. Undated is a separate rail. The other axis is the MSC section. Height is declaration distance from a kernel axiom. A Mathlib list date is a formalization year and is not used here. Selecting a node dims the rest and lays its extracted constant walk out as a stack. Cyan is formalized with no sorryAx. Amber is statement only, partly formalized, or a formalized record whose value uses sorryAx. A coral ring is missing. Gold is a kernel axiom.</p>
    <p>The records are <a href="environment.json">environment.json</a>. Mathlib declarations were read from the olean cache of <code class="inline">02a839bc624a28155c9f37ede1e7945c955633f4</code> with Lean <code class="inline">v4.37.0-rc1</code>. formal-conjectures declarations were read from that repository at <code class="inline">7efc6d1bc4e8a3ade51d63269ac108058fd6f3cc</code>, whose own toolchain is Lean <code class="inline">v4.33.1</code> and mathlib tag <code class="inline">v4.33.1</code>.</p>
    <h2>Census</h2>
    {_census(doc)}
    <h2>How a status is assigned</h2>
    {_rules(prov["status_rules"])}
    <p>Two entries from the 1000+ list are never merged. A Freek-list row or a Mathlib outline topic joins a concept only when the title matches exactly one concept. A formal-conjectures declaration joins only when its Lean name matches exactly one declaration already on a concept.</p>
    <h2>Asking an agent</h2>
    <p>There is no new MCP tool. The prompt under the figures is what an agent should receive. The same records are <a href="data.json">data.json</a>. The graph is <a href="graph.json">graph.json</a>. The joined counts are <a href="canon.json">canon.json</a>.</p>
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
