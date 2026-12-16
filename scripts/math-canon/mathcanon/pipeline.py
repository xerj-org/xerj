"""Run every adapter, dedupe, and write the pack inputs."""

from __future__ import annotations

import json
import time
from collections import Counter
from datetime import datetime, timezone
from pathlib import Path

from .dedupe import cluster_entries
from .http import Client
from .msc import load_catalog
from .pack import manifest_errors, write_recipe, write_samples, write_shards
from .sources import kerodon, mediawiki_dump, nlab, planetmath, wikipedia

SOURCE_ORDER = ("nlab", "kerodon", "planetmath", "wikipedia", "proofwiki", "eom")


def _counts_block(manifest: dict) -> str:
    lines = [
        "| Source | Raw entries | Theorem-like | Access |",
        "|---|---:|---:|---|",
    ]
    for name in SOURCE_ORDER:
        stats = manifest["sources"][name]
        access = stats.get("access", {}).get("outcome", stats.get("outcome"))
        attempts = stats.get("access", {}).get("attempts") or []
        if access == "blocked" and attempts:
            codes = ",".join(str(item.get("http_status")) for item in attempts)
            access = f"blocked ({codes})"
        lines.append(
            f"| {name} | {stats['raw_count']} | {stats['theorem_like_count']} | {access} |"
        )
    lines.append("")
    lines.append(f"Deduplicated canonical records: **{manifest['deduplicated_total']}**.")
    lines.append(f"Canonical records with two or more sources: **{manifest['multi_source_records']}**.")
    overlap = manifest.get("pairwise_overlap") or {}
    if overlap:
        parts = [f"{key}={value}" for key, value in overlap.items()]
        lines.append("Pairwise overlap (canonical records that carry both sources): " + ", ".join(parts) + ".")
    else:
        lines.append("Pairwise overlap: none.")
    lines.append("")
    lines.append("MSC branch sizes (canonical records):")
    lines.append("")
    lines.append("| Branch | Records |")
    lines.append("|---|---:|")
    for branch, count in sorted(manifest["by_msc_branch"].items()):
        lines.append(f"| {branch} | {count} |")
    lines.append("")
    return "\n".join(lines)


def _rewrite_readme(readme: Path, manifest: dict) -> None:
    block = _counts_block(manifest)
    marker_begin = "<!-- COUNTS:BEGIN -->"
    marker_end = "<!-- COUNTS:END -->"
    if readme.is_file() and marker_begin in readme.read_text(encoding="utf-8"):
        text = readme.read_text(encoding="utf-8")
        start = text.index(marker_begin) + len(marker_begin)
        end = text.index(marker_end)
        text = text[:start] + "\n" + block + "\n" + text[end:]
        readme.write_text(text, encoding="utf-8")
        return
    readme.write_text(
        "# math-reference-canon\n\n" + marker_begin + "\n" + block + "\n" + marker_end + "\n",
        encoding="utf-8",
    )


def build(cache: Path, pack_dir: Path, jobs: int = 4) -> dict:
    started = time.perf_counter()
    catalog = load_catalog(pack_dir / "msc2020-branches.json")
    client = Client(cache / "http")
    sources: dict[str, dict] = {}
    entries = []

    print("ingest planetmath", flush=True)
    t0 = time.perf_counter()
    pm_entries, pm_stats = planetmath.ingest(cache / "planetmath", catalog)
    pm_stats["seconds"] = round(time.perf_counter() - t0, 3)
    sources["planetmath"] = pm_stats
    entries.extend(pm_entries)
    print(
        f"  planetmath raw={pm_stats['raw_count']} theorem_like={pm_stats['theorem_like_count']}",
        flush=True,
    )

    print("ingest nlab", flush=True)
    t0 = time.perf_counter()
    nlab_entries, nlab_stats = nlab.ingest(client, jobs=jobs)
    nlab_stats["seconds"] = round(time.perf_counter() - t0, 3)
    sources["nlab"] = nlab_stats
    entries.extend(nlab_entries)
    print(
        f"  nlab raw={nlab_stats['raw_count']} theorem_like={nlab_stats['theorem_like_count']}",
        flush=True,
    )

    print("ingest kerodon", flush=True)
    t0 = time.perf_counter()
    kerodon_entries, kerodon_stats = kerodon.ingest(client, jobs=jobs)
    kerodon_stats["seconds"] = round(time.perf_counter() - t0, 3)
    sources["kerodon"] = kerodon_stats
    entries.extend(kerodon_entries)
    print(
        f"  kerodon raw={kerodon_stats['raw_count']} theorem_like={kerodon_stats['theorem_like_count']} "
        f"pages={kerodon_stats.get('pages_fetched')}",
        flush=True,
    )

    print("ingest wikipedia", flush=True)
    t0 = time.perf_counter()
    wiki_entries, wiki_stats = wikipedia.ingest(client, catalog)
    wiki_stats["seconds"] = round(time.perf_counter() - t0, 3)
    sources["wikipedia"] = wiki_stats
    entries.extend(wiki_entries)
    print(
        f"  wikipedia raw={wiki_stats['raw_count']} theorem_like={wiki_stats['theorem_like_count']}",
        flush=True,
    )

    print("probe proofwiki", flush=True)
    t0 = time.perf_counter()
    pw_entries, pw_stats = mediawiki_dump.ingest_proofwiki(client)
    pw_stats["seconds"] = round(time.perf_counter() - t0, 3)
    sources["proofwiki"] = pw_stats
    entries.extend(pw_entries)
    print(f"  proofwiki outcome={pw_stats['outcome']} theorem_like={pw_stats['theorem_like_count']}", flush=True)

    print("probe encyclopedia of mathematics", flush=True)
    t0 = time.perf_counter()
    eom_entries, eom_stats = mediawiki_dump.ingest_eom(client)
    eom_stats["seconds"] = round(time.perf_counter() - t0, 3)
    sources["eom"] = eom_stats
    entries.extend(eom_entries)
    print(f"  eom outcome={eom_stats['outcome']} theorem_like={eom_stats['theorem_like_count']}", flush=True)

    print(f"dedupe {len(entries)} theorem-like entries", flush=True)
    records, dedupe_stats = cluster_entries(entries, catalog)
    by_branch = Counter(record["msc_branch"] for record in records)
    by_kind = Counter(record["kind"] for record in records)
    by_method = Counter(record["msc_method"] for record in records)
    manifest = {
        "generated_at": datetime.now(timezone.utc).replace(microsecond=0).isoformat(),
        "pack": "math-reference-canon",
        "deduplicated_total": dedupe_stats["deduplicated_total"],
        "multi_source_records": dedupe_stats["multi_source_records"],
        "pairwise_overlap": dedupe_stats["pairwise_overlap"],
        "alias_merges": dedupe_stats["alias_merges"],
        "alias_qid_vetoes": dedupe_stats["alias_qid_vetoes"],
        "by_msc_branch": dict(sorted(by_branch.items())),
        "by_kind": dict(sorted(by_kind.items())),
        "by_msc_method": dict(sorted(by_method.items())),
        "msc_catalog": {
            "licence": catalog.licence,
            "source_url": catalog.source_url,
            "source_sha256": catalog.source_sha256,
            "branches": len(catalog.branches),
        },
        "sources": {name: sources[name] for name in SOURCE_ORDER},
        "seconds": round(time.perf_counter() - started, 3),
    }
    errors = manifest_errors(manifest)
    if errors:
        raise RuntimeError("manifest failed its own checks: " + "; ".join(errors))

    pack_dir.mkdir(parents=True, exist_ok=True)
    shards = pack_dir / "generated" / "shards"
    counts = write_shards(records, shards)
    write_recipe(pack_dir / "recipe.toml", counts, records)
    sample_count = write_samples(records, pack_dir / "samples" / "records.jsonl")
    manifest["shard_files"] = counts
    manifest["sample_records"] = sample_count
    text = json.dumps(manifest, ensure_ascii=False, indent=2) + "\n"
    (pack_dir / "canon-manifest.json").write_text(text, encoding="utf-8")
    script_manifest = Path(__file__).resolve().parents[1] / "canon-manifest.json"
    script_manifest.write_text(text, encoding="utf-8")
    stats = {
        "provenance": "measured",
        "measured_at": manifest["generated_at"],
        "pack": "math-reference-canon",
        "deduplicated_total": manifest["deduplicated_total"],
        "multi_source_records": manifest["multi_source_records"],
        "pairwise_overlap": manifest["pairwise_overlap"],
        "by_kind": manifest["by_kind"],
        "by_msc_branch": manifest["by_msc_branch"],
        "by_msc_method": manifest["by_msc_method"],
        "shard_files": counts,
        "seconds": manifest["seconds"],
        "sources": {
            name: {
                "outcome": sources[name].get("outcome"),
                "raw_count": sources[name]["raw_count"],
                "theorem_like_count": sources[name]["theorem_like_count"],
                "licence": sources[name].get("licence"),
                "seconds": sources[name].get("seconds"),
            }
            for name in SOURCE_ORDER
        },
    }
    (pack_dir / "pack-stats.json").write_text(
        json.dumps(stats, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    _rewrite_readme(pack_dir / "README.md", manifest)
    print(
        f"canonical={manifest['deduplicated_total']} shards={len(counts)} seconds={manifest['seconds']}",
        flush=True,
    )
    return manifest
