#!/usr/bin/env python3
"""Build the math-literature-expansion pack.

Raw API dumps stay in --cache. The pack directory receives shards, the
recipe, theorem-dates.json, and a measured manifest. A full report is
written to /opt/cursor/artifacts/math-literature-expansion-report.json.
"""

from __future__ import annotations

import argparse
import json
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from mathlit.dateset import assemble
from mathlit.harvest import (
    ARXIV_POLICY,
    OPENALEX_ROOT,
    harvest_arxiv,
    harvest_entities,
    harvest_openalex,
    harvest_planetmath,
    harvest_proofwiki,
    harvest_wikidata_ids,
    harvest_wikipedia,
    probe_sources,
    load_branches,
    _category_pages,
    _list_links,
)
from mathlit.pack import licences_for, shard_records, write_recipe, write_samples, write_shards
from mathlit.records import arxiv_record, dated_theorem_record, openalex_record, proofwiki_record


def _load_openalex_cache(cache: Path):
    files = sorted(cache.glob("openalex-*.jsonl"))
    if not files:
        return None
    works = []
    seen = set()
    counts = {}
    for path in files:
        rows = []
        for line in path.read_text(encoding="utf-8").splitlines():
            if not line.strip():
                continue
            work = json.loads(line)
            rows.append(work)
            wid = work.get("id")
            if wid in seen:
                continue
            seen.add(wid)
            works.append(work)
        counts[path.stem] = len(rows)
    if not works:
        return None
    return {
        "skipped": False,
        "from_cache": True,
        "works": works,
        "unique": len(works),
        "queries": [
            {
                "note": (
                    "Loaded the jsonl written by the fetch in this session. "
                    "Cursor pagination returned HTTP 401 on page 2 with no API key; "
                    "numbered pages were used instead. Each file is the top-cited "
                    "slice (per_page=100) for that filter, capped at 55/15/12 pages."
                ),
                "files": counts,
                "fetched": len(works),
            }
        ],
    }


def _timed(bucket: dict, name: str, fn):
    print(f"start {name}", flush=True)
    started = time.perf_counter()
    value = fn()
    bucket[name] = round(time.perf_counter() - started, 3)
    print(f"done {name} {bucket[name]}s", flush=True)
    return value


def _proofwiki_provenance(summary: dict) -> str:
    meta = summary.get("metadata") or {}
    return (
        f"Kiwix ZIM {summary.get('zim_file')} sha256={summary.get('sha256')} "
        f"url={summary.get('zim_url')} date={meta.get('Date')} "
        f"scraper={meta.get('Scraper')} source={meta.get('Source')}"
    )


def render_readme(stats: dict) -> str:
    sources = stats["sources"]
    lines = [
        "# math-literature-expansion",
        "",
        "Open mathematics literature for Xerj Math: ProofWiki statements from the",
        "Kiwix ZIM, OpenAlex and arXiv bibliographic metadata, and a separate",
        "historical dating file. Sharded by MSC branch so `xerj code` does not",
        "collapse the corpus under its two-hits-per-file cap.",
        "",
        "Counts are written by `scripts/math-literature-expansion/build.py` from",
        "the run that produced `pack-stats.json`.",
        "",
        "<!-- COUNTS:BEGIN -->",
        "| Source | Records | What was stored | Licence |",
        "|---|---:|---|---|",
    ]
    for row in sources:
        lines.append(
            f"| {row['source']} | {row['records']} | {row['stored']} | {row['licence']} |"
        )
    lines.extend(
        [
            "",
            f"Corpus records: **{stats['records']}**.",
            f"MSC branches occupied: **{stats['msc_branches']}** (including unclassified).",
            f"Index files (recipe sources): **{stats['shard_files']}**.",
            f"Theorem-date rows: **{stats['theorem_dates']}** "
            f"(examined {stats['dates_examined']}).",
            f"Last assembly seconds: **{stats['seconds']}**.",
            "<!-- COUNTS:END -->",
            "",
            "## Licences",
            "",
            "ProofWiki excerpts are the lead statement only, from the Kiwix ZIM",
            "whose article footer links to CC BY-SA 3.0, and the live",
            "`ProofWiki:Copyrights` page was fetched on this run. Proofs are not",
            "stored. The Encyclopedia of Mathematics is not in the pack: the live",
            "site's status, the missing ZIM, and the Internet Archive item's",
            "`unknowncopyright` subject are in `provenance.json`. Original EoM",
            "articles remain Springer copyright; that text was not copied.",
            "",
            "OpenAlex rows are metadata (title, year, DOI, arXiv id, topics,",
            "concepts, citation count). Abstracts are not stored. arXiv rows are",
            "bibliographic metadata under the OAI metadata policy at",
            f"{ARXIV_POLICY}. Abstracts are not stored.",
            "",
            "MSC branch labels in `msc-branches.json` are the PlanetMath fem2016",
            "repository names (CC BY-SA 3.0). The MSC2020 schedule file at",
            "msc2020.org is CC BY-NC-SA 4.0 and was not copied. A record's `msc`",
            "is a Wikidata P3285 prefix when that property is present and",
            "unambiguous, otherwise a mechanical match of an arXiv category name",
            "or topic name against those labels, otherwise `unclassified`.",
            "",
            "`theorem-dates.json` lists a year only when Wikidata states it",
            "(P575, P571, P577, P585, with the returned precision) or when a",
            "Wikipedia or PlanetMath intro sentence uses an explicit cue such as",
            "\"proved in 1995\". Birth years, bare citations, and centuries are",
            "not converted into years.",
            "",
            "## Build, index, query",
            "",
            "```sh",
            "python3 scripts/math-literature-expansion/build.py --cache /tmp/mathlit-cache",
            "xerj corpus build math-literature-expansion --recipe tools/packs/math-literature-expansion/recipe.toml",
            "xerj corpus add math-literature-expansion --from ~/.xerj-code/builds/math-literature-expansion/pack/math-literature-expansion",
            "xerj corpus index math-literature-expansion",
            "xerj code math-literature-expansion \"Fermat little theorem\" -k 10",
            "```",
            "",
            "Tests, with no network:",
            "",
            "```sh",
            "python3 -m unittest discover -s scripts/math-literature-expansion/tests -q",
            "```",
            "",
        ]
    )
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--cache", type=Path, default=Path("/tmp/mathlit-cache"))
    parser.add_argument(
        "--pack",
        type=Path,
        # ROOT is this script's directory (scripts/math-literature-expansion).
        default=ROOT.parents[1] / "tools" / "packs" / "math-literature-expansion",
    )
    parser.add_argument("--skip-arxiv", action="store_true")
    parser.add_argument("--skip-planetmath", action="store_true")
    args = parser.parse_args()
    cache = args.cache
    cache.mkdir(parents=True, exist_ok=True)
    pack = args.pack
    pack.mkdir(parents=True, exist_ok=True)
    timings: dict[str, float] = {}
    started = time.perf_counter()

    with ThreadPoolExecutor(max_workers=2) as pool:
        arxiv_future = None
        if not args.skip_arxiv:
            # Policy text is fetched inside harvest_arxiv as well; the thread
            # starts after probes so a refused policy does not harvest.
            pass
        probes = _timed(timings, "probes", probe_sources)
        branches, branch_info = _timed(timings, "branches", lambda: load_branches(cache))
        if not args.skip_arxiv:
            arxiv_future = pool.submit(
                harvest_arxiv, cache, probes.get("arxiv_policy_text") or ""
            )
        def openalex_job():
            cached = _load_openalex_cache(cache)
            if cached is not None:
                return cached
            return harvest_openalex(cache, probes.get("openalex_cc0_sentence") or "")

        openalex = _timed(timings, "openalex", openalex_job)
        proofwiki = _timed(timings, "proofwiki", lambda: harvest_proofwiki(cache))
        cached_rows = cache / "wikidata-entities-rows.json"
        if cached_rows.exists():
            rows = json.loads(cached_rows.read_text(encoding="utf-8"))
            wikidata_ids = {"ids": {}, "errors": [], "count": len(rows), "from_cache": True}
            entities = {"rows": rows, "errors": [], "from_cache": True}
            timings["wikidata_ids"] = 0.0
            timings["wikidata_entities"] = 0.0
            print(f"wikidata entities from cache {len(rows)}", flush=True)
        else:
            wikidata_ids = _timed(timings, "wikidata_ids", lambda: harvest_wikidata_ids(cache))
            entities = _timed(
                timings,
                "wikidata_entities",
                lambda: harvest_entities(cache, wikidata_ids["ids"]),
            )
        extra_titles: list[str] = []
        category_notes = []

        def wiki_lists():
            notes = []
            titles = []
            for root in (
                "Category:Mathematical theorems",
                "Category:Lemmas",
                "Category:Mathematical lemmas",
                "Category:Conjectures",
                "Category:Mathematical conjectures",
                "Category:Corollaries",
            ):
                pages, missing = _category_pages(root)
                titles.extend(pages)
                notes.append({"category": root, "pages": len(pages), "missing": missing})
            for title in ("List of theorems", "List of lemmas", "List of conjectures"):
                links, info = _list_links(title)
                titles.extend(links)
                notes.append({"list": info})
            return titles, notes

        extra_titles, category_notes = _timed(timings, "wikipedia_lists", wiki_lists)
        sitelinks = [row.get("sitelink") or row.get("title") for row in entities["rows"]]
        wiki = _timed(
            timings,
            "wikipedia_extracts",
            lambda: harvest_wikipedia(cache, [title for title in sitelinks + extra_titles if title]),
        )
        planet = {"skipped": True, "reason": "--skip-planetmath", "hits": []}
        if not args.skip_planetmath:
            titles = [row.get("title") or row.get("sitelink") or "" for row in entities["rows"]]
            planet = _timed(
                timings,
                "planetmath",
                lambda: harvest_planetmath(cache, titles, bool(branch_info.get("cc_by_sa_3"))),
            )
        arxiv = {"skipped": True, "reason": "--skip-arxiv", "entries": []}
        if arxiv_future is not None:
            arxiv_started = time.perf_counter()
            arxiv = arxiv_future.result()
            timings["arxiv_join"] = round(time.perf_counter() - arxiv_started, 3)

    date_doc = assemble(
        entities["rows"],
        wiki["extracts"],
        planet.get("hits") or [],
        wiki_snippets=bool(wiki.get("allow_snippets")),
    )
    provenance_pw = _proofwiki_provenance(proofwiki) if proofwiki.get("records") else ""
    records = []
    skipped_build = 0
    for page in proofwiki.get("records") or []:
        records.append(proofwiki_record(page, branches, provenance_pw))
    if not openalex.get("skipped"):
        for work in openalex.get("works") or []:
            try:
                records.append(openalex_record(work, branches, api_root=OPENALEX_ROOT))
            except ValueError:
                skipped_build += 1
    if not arxiv.get("skipped"):
        for entry in arxiv.get("entries") or []:
            try:
                records.append(arxiv_record(entry, branches, ARXIV_POLICY))
            except ValueError:
                skipped_build += 1
    theorem_records = []
    for item in date_doc["records"]:
        built = dated_theorem_record(item, branches)
        if built is not None:
            theorem_records.append(built)
    records.extend(theorem_records)

    # One line per id. Identity edges still merge OpenAlex with arXiv later.
    deduped = []
    seen_ids = set()
    for record in records:
        if record["id"] in seen_ids:
            continue
        seen_ids.add(record["id"])
        deduped.append(record)
    records = deduped

    shards = shard_records(records)
    write_shards(pack, shards)
    write_recipe(pack, shards)
    write_samples(pack, records)
    dates_path = pack / "theorem-dates.json"
    dates_payload = {
        "schema": "xerj-math-theorem-dates-v1",
        "rules": (
            "A year is present only when Wikidata returned it on P575, P571, P577, "
            "or P585, or when a Wikipedia or PlanetMath intro sentence matched an "
            "explicit cue (proved in YEAR, published on DATE, and the other patterns "
            "in mathlit/years.py). Decade and century precisions keep time_value and "
            "leave year null. No year is guessed."
        ),
        "examined": date_doc["examined"],
        "records_with_a_stated_date": len(date_doc["records"]),
        "wikipedia_snippets": bool(wiki.get("allow_snippets")),
        "wikipedia_rights": wiki.get("rightsinfo"),
        "records": date_doc["records"],
    }
    dates_path.write_text(json.dumps(dates_payload, ensure_ascii=False, indent=2), encoding="utf-8")
    branches_doc = {
        "licence": "CC-BY-SA-3.0" if branch_info.get("cc_by_sa_3") else "not-confirmed",
        "attribution": (
            "Labels are PlanetMath fem2016 repository names from "
            "https://github.com/planetmath/fem2016/blob/master/README.md . "
            "The MSC2020 schedule at https://msc2020.org/ is CC BY-NC-SA 4.0 "
            "and its description text was not copied."
        ),
        "source_readme_status": branch_info.get("readme_status"),
        "license_file_prefix": branch_info.get("license_prefix"),
        "branches": branches,
    }
    (pack / "msc-branches.json").write_text(json.dumps(branches_doc, indent=2), encoding="utf-8")

    def origin_count(name: str) -> int:
        return sum(1 for record in records if name in (record.get("origin_names") or []))

    msc_counts: dict[str, int] = {}
    for record in records:
        msc_counts[record["msc"]] = msc_counts.get(record["msc"], 0) + 1
    seconds = round(time.perf_counter() - started, 3)
    source_rows = [
        {
            "source": "proofwiki",
            "records": origin_count("proofwiki"),
            "stored": "title, kind, lead statement (capped), URL",
            "licence": "CC-BY-SA-3.0",
        },
        {
            "source": "openalex",
            "records": origin_count("openalex"),
            "stored": "title, year, DOI, arXiv id, topic, concepts, cited_by_count",
            "licence": "CC0-1.0",
        },
        {
            "source": "arxiv",
            "records": origin_count("arxiv"),
            "stored": "title, announced date, categories, DOI, arXiv id",
            "licence": "arxiv-metadata-reuse-permitted",
        },
        {
            "source": "theorem-date",
            "records": origin_count("theorem-date"),
            "stored": "named theorem with at least one sourced date",
            "licence": "CC0-1.0 and CC-BY-SA where a snippet is quoted",
        },
    ]
    stats = {
        "provenance": "measured",
        "seconds": seconds,
        "timings": timings,
        "records": len(records),
        "skipped_build": skipped_build,
        "msc_branches": len(msc_counts),
        "msc_counts": dict(sorted(msc_counts.items())),
        "shard_files": len(shards),
        "max_shard": max((len(rows) for rows in shards.values()), default=0),
        "theorem_dates": len(date_doc["records"]),
        "dates_examined": date_doc["examined"],
        "sources": source_rows,
        "shard_licences": {slug: licences_for(rows) for slug, rows in sorted(shards.items())},
    }
    (pack / "pack-stats.json").write_text(json.dumps(stats, indent=2), encoding="utf-8")
    (pack / "README.md").write_text(render_readme(stats), encoding="utf-8")

    proofwiki_summary = {
        key: proofwiki.get(key)
        for key in (
            "zim_file",
            "zim_url",
            "sha256",
            "bytes",
            "entry_count",
            "scanned_paths",
            "classified",
            "licence_rejected",
        )
    }
    proofwiki_summary["records"] = len(proofwiki.get("records") or [])
    proofwiki_summary["metadata"] = {
        key: proofwiki.get("metadata", {}).get(key)
        for key in ("Title", "Creator", "Date", "Language", "Publisher", "Scraper", "Source", "Name")
    }
    report = {
        "seconds": seconds,
        "timings": timings,
        "stats": stats,
        "probes": probes,
        "branches": branch_info,
        "proofwiki": proofwiki_summary,
        "openalex": {key: openalex[key] for key in openalex if key != "works"},
        "arxiv": {key: arxiv[key] for key in arxiv if key != "entries"},
        "wikidata_ids": {key: wikidata_ids[key] for key in wikidata_ids if key != "ids"},
        "wikidata_entities": len(entities["rows"]),
        "wikidata_entity_errors": entities["errors"],
        "wikipedia_lists": category_notes,
        "wikipedia": {key: wiki[key] for key in wiki if key != "extracts"},
        "planetmath": {key: planet[key] for key in planet if key != "hits"},
        "eom_ingested_records": probes["eom_decision"]["ingested_records"],
    }
    # The id map is large; the count is enough in the report.
    report["wikidata_ids"]["count"] = wikidata_ids.get("count")
    artifact = Path("/opt/cursor/artifacts/math-literature-expansion-report.json")
    artifact.parent.mkdir(parents=True, exist_ok=True)
    artifact.write_text(json.dumps(report, indent=2, default=str), encoding="utf-8")
    provenance = {
        "proofwiki": proofwiki_summary,
        "eom": probes["eom_decision"],
        "eom_observations": {
            "api_status": probes.get("api_status"),
            "main_status": probes.get("main_status"),
            "ia_identifier": probes.get("ia_identifier"),
            "ia_subject": probes.get("ia_subject"),
            "springer_notice": probes.get("springer_notice"),
            "wayback_license_excerpt": probes.get("wayback_license_excerpt"),
            "wayback_license_url": probes.get("wayback_license_url"),
            "openzim_no_archive_quote": probes.get("openzim_no_archive_quote"),
            "kiwix_eom_zims": probes.get("kiwix_zim"),
            "hf_mathpile": probes.get("hf_mathpile"),
        },
        "openalex_cc0_sentence": probes.get("openalex_cc0_sentence"),
        "arxiv_policy_text": probes.get("arxiv_policy_text"),
        "proofwiki_copyrights_excerpt": probes.get("proofwiki_copyrights_excerpt"),
        "proofwiki_api_status": probes.get("proofwiki_api_status"),
        "kiwix_proofwiki_zims_listed": probes.get("kiwix_proofwiki_zims"),
        "github_proofwiki_repos_not_ingested": probes.get("github_proofwiki_repos"),
    }
    (pack / "provenance.json").write_text(json.dumps(provenance, indent=2, default=str), encoding="utf-8")
    print(json.dumps({"records": len(records), "shards": len(shards), "seconds": seconds, "theorem_dates": len(date_doc["records"])}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
