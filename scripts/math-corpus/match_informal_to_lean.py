#!/usr/bin/env python3
"""Score candidate Lean declarations for unlinked informal statements.

Verified exact-ID rows (Mathlib 100 theorems, Wikidata, Stacks attributes)
are copied aside with ``status: formalized`` and never receive
``candidate_matches``. The benchmark ranks the same informal title and
excerpt against the declaration index with citation features turned off.

Example:
  python3 scripts/math-corpus/match_informal_to_lean.py \\
    --mathlib /path/to/mathlib4 \\
    --nlab data/math-corpus/nlab-full \\
    --literature /path/to/literature-shards \\
    --out data/math-corpus/candidate-matches \\
    --verified data/math-corpus/verified-formalizations
"""

from __future__ import annotations

import argparse
import gzip
import json
import re
import shutil
import sqlite3
import subprocess
import sys
from pathlib import Path

from lean_lib import (
    CANDIDATE_THRESHOLD,
    WEIGHTS,
    Index,
    candidate_record,
    held_out,
    load_mathlib_index,
    norm_nlab_slug,
    query_from_literature,
    retrieval_metrics,
    verified_record,
)
from nlab_lib import dumps_record, shard_digest

PRIMARY_CATALOGS = ("100-theorems", "wikidata")
_TITLE_KIND_RE = re.compile(
    r"\b(?:theorems?|propositions?|lemmas?|corollaries|conjectures?)\b",
    re.IGNORECASE,
)
_STATEMENT_KINDS = {"theorem", "proposition", "lemma", "corollary", "conjecture"}


def read_jsonl(path: Path) -> list[dict]:
    if path.suffix == ".gz":
        with gzip.open(path, "rt", encoding="utf-8") as handle:
            return [json.loads(line) for line in handle if line.strip()]
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]


def write_gz(path: Path, records: list[dict]) -> dict:
    import io

    buffer = io.BytesIO()
    with gzip.GzipFile(fileobj=buffer, mode="wb", mtime=0, compresslevel=9) as handle:
        for record in records:
            handle.write(dumps_record(record).encode("utf-8") + b"\n")
    payload = buffer.getvalue()
    path.write_bytes(payload)
    return {
        "bytes": len(payload),
        "file": path.name,
        "records": len(records),
        "sha256": shard_digest(payload),
    }


def iter_jsonl_tree(root: Path):
    if root is None or not root.exists():
        return
    paths = sorted(root.rglob("*.jsonl")) + sorted(root.rglob("*.jsonl.gz"))
    for path in paths:
        yield from read_jsonl(path)


def nlab_statement(record: dict) -> bool:
    if record.get("has_theorem_or_prop"):
        return True
    if _TITLE_KIND_RE.search(record.get("title") or ""):
        return True
    for item in record.get("extracted_named_results") or []:
        if item.get("kind") in _STATEMENT_KINDS:
            return True
    return False


def evaluate(index: Index, formalized: list[dict]) -> dict:
    grouped: dict[str, list[tuple[list[str], list[str]]]] = {
        "held_out_primary": [],
        "full_primary": [],
        "held_out_stacks": [],
        "full_stacks": [],
    }
    missing_names = 0
    relevant_names = 0
    for row in formalized:
        catalog = row.get("catalog") or ""
        title, excerpt, _aliases, qids, stacks = query_from_literature(row)
        # Citation features stay off. qids and stacks are not passed in.
        del qids, stacks
        ranked = index.rank(title, excerpt, use_citation=False, limit=5)
        names = [item["lean_name"] for item in ranked]
        relevant = [name for name in row.get("lean_declarations") or [] if name]
        relevant_names += len(set(relevant))
        for name in set(relevant):
            if name not in index.by_name:
                missing_names += 1
        pair = (names, relevant)
        if catalog in PRIMARY_CATALOGS:
            grouped["full_primary"].append(pair)
            if held_out(row.get("literature_id") or row.get("informal_id") or ""):
                grouped["held_out_primary"].append(pair)
        elif catalog == "stacks":
            grouped["full_stacks"].append(pair)
            if held_out(row.get("literature_id") or ""):
                grouped["held_out_stacks"].append(pair)
    metrics = {name: retrieval_metrics(rows) for name, rows in grouped.items()}
    primary = metrics["held_out_primary"]
    return {
        "citation_features": "off",
        "decl_count": len(index),
        "ground_truth_names_missing_from_index": missing_names,
        "ground_truth_relevant_names": relevant_names,
        "mathlib_indexed": True,
        "metrics": metrics,
        "precision_at_1": primary["precision_at_1"],
        "precision_at_5": primary["precision_at_5"],
        "primary_catalogs": list(PRIMARY_CATALOGS),
        "primary_definition": (
            "Held-out half of formalized 100-theorems and Wikidata exact-ID "
            "pairs. Held out when sha256(literature_id)[0] is odd. "
            "Precision@k = |relevant ∩ top k| / k. Recall@5 = |relevant ∩ top 5| / |relevant|. "
            "Macro-averaged. Citation and exact-id attributes are not features."
        ),
        "recall_at_5": primary["recall_at_5"],
        "sqlite": sqlite3.sqlite_version,
        "threshold": CANDIDATE_THRESHOLD,
        "weights": WEIGHTS,
    }


def _above(matches: list[dict], threshold: float) -> list[dict]:
    kept = [item for item in matches if item["score"] >= threshold]
    for item in kept:
        if item.get("status"):
            raise ValueError("match objects must not carry a status")
    return kept


def collect_candidates(
    index: Index,
    *,
    nlab_records: list[dict],
    literature_rows: list[dict],
    canon_rows: list[dict],
    verified_ids: set[str],
    threshold: float,
    top_k: int,
) -> list[dict]:
    out: list[dict] = []
    seen = 0

    def add(informal_id: str, source: str, title: str, url: str, excerpt: str, aliases: list[str], slugs: set[str]) -> None:
        nonlocal seen
        seen += 1
        if seen % 2000 == 0:
            print(f"ranked {seen} kept {len(out)}", flush=True)
        if not title or informal_id in verified_ids:
            return
        matches = index.rank(
            title,
            excerpt,
            aliases,
            nlab_slugs=slugs,
            use_citation=True,
            limit=top_k,
        )
        kept = _above(matches, threshold)
        if not kept:
            return
        out.append(candidate_record(informal_id, source, title, url, kept))

    for record in nlab_records:
        if not nlab_statement(record):
            continue
        slug = norm_nlab_slug(record.get("id") or "")
        aliases = list(record.get("aliases") or [])
        for item in record.get("extracted_named_results") or []:
            if item.get("name"):
                aliases.append(item["name"])
        add(
            "nlab:" + record["id"],
            "nlab",
            record.get("title") or "",
            record.get("url") or "",
            record.get("summary_excerpt") or "",
            aliases[:8],
            {slug} if slug else set(),
        )
    for row in literature_rows:
        if row.get("status") == "formalized":
            continue
        informal_id = row.get("literature_id") or ""
        title, excerpt, _aliases, _qids, stacks = query_from_literature(row)
        add(
            informal_id,
            row.get("catalog") or "literature",
            title,
            row.get("page_url") or "",
            excerpt,
            [],
            set(),
        )
        # stacks tags are exact ids only when Mathlib already attributes them.
        # They are not citation features for missing rows: query_from_literature
        # exposes them, and rank() is called without stacks so a tag cannot
        # invent a formalization. ``stacks`` is intentionally unused here.
        del stacks
    for row in canon_rows:
        sources = row.get("origin_sources") or []
        if sources == ["nlab"]:
            continue
        kind = (row.get("kind") or "").lower()
        if kind not in _STATEMENT_KINDS:
            continue
        body = row.get("body") or ""
        if len(body) > 500:
            body = body[:500]
        add(
            "canon:" + str(row.get("id") or row.get("title")),
            "+".join(sources) or "canon",
            row.get("title") or "",
            (row.get("urls") or [""])[0],
            body,
            list(row.get("aliases") or [])[:6],
            set(),
        )
    out.sort(key=lambda item: item["informal_id"])
    return out


def publish(directory: Path, records: list[dict], manifest: dict, shard_size: int) -> None:
    if directory.exists():
        raise SystemExit(f"error: {directory} already exists; refusing to replace it")
    partial = directory.parent / (directory.name + ".partial")
    if partial.exists():
        shutil.rmtree(partial)
    shard_dir = partial / "shards"
    shard_dir.mkdir(parents=True)
    shards = []
    for index in range(0, len(records), shard_size):
        chunk = records[index : index + shard_size]
        meta = write_gz(shard_dir / f"part-{index // shard_size:03d}.jsonl.gz", chunk)
        meta["file"] = f"shards/{meta['file']}"
        shards.append(meta)
    manifest = dict(manifest)
    manifest["records"] = len(records)
    manifest["shards"] = shards
    if sum(item["records"] for item in shards) != len(records):
        shutil.rmtree(partial)
        raise SystemExit("error: shard reconciliation failed; partial output removed")
    (partial / "manifest.json").write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    partial.rename(directory)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mathlib", type=Path, required=True)
    parser.add_argument("--nlab", type=Path, required=True)
    parser.add_argument("--literature", type=Path, required=True)
    parser.add_argument("--canon", type=Path, default=None)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--verified", type=Path, required=True)
    parser.add_argument("--threshold", type=float, default=CANDIDATE_THRESHOLD)
    parser.add_argument("--top-k", type=int, default=5)
    parser.add_argument("--shard-size", type=int, default=2000)
    parser.add_argument("--mathlib-commit", default="02a839bc624a28155c9f37ede1e7945c955633f4")
    args = parser.parse_args(argv)
    mathlib_dir = args.mathlib / "Mathlib"
    if not mathlib_dir.is_dir():
        print(f"error: {mathlib_dir} is not a directory; nothing written", file=sys.stderr)
        return 2
    rev = subprocess.run(
        ["git", "-C", str(args.mathlib), "rev-parse", "HEAD"],
        check=False,
        capture_output=True,
        text=True,
    )
    head = rev.stdout.strip()
    if rev.returncode != 0 or head != args.mathlib_commit:
        print(
            f"error: mathlib HEAD {head or rev.stderr.strip()} != {args.mathlib_commit}; nothing written",
            file=sys.stderr,
        )
        return 2
    if not (args.nlab / "manifest.json").is_file():
        print(f"error: {args.nlab} has no manifest.json; nothing written", file=sys.stderr)
        return 2
    if not args.literature.is_dir():
        print(f"error: {args.literature} is not a directory; nothing written", file=sys.stderr)
        return 2

    print("indexing mathlib declarations", flush=True)
    index = load_mathlib_index(args.mathlib)
    print(f"decls {len(index)}", flush=True)

    literature = list(iter_jsonl_tree(args.literature))
    formalized_src = [
        row
        for row in literature
        if row.get("status") == "formalized" and (row.get("lean_declarations") or row.get("lean_declaration"))
    ]
    verified = [verified_record(row) for row in formalized_src]
    verified_ids = {row["informal_id"] for row in verified}
    report = evaluate(index, formalized_src)
    report["mathlib_commit"] = args.mathlib_commit
    report["formalized_records"] = len(verified)

    nlab_records: list[dict] = []
    for shard in json.loads((args.nlab / "manifest.json").read_text(encoding="utf-8"))["shards"]:
        nlab_records.extend(read_jsonl(args.nlab / shard["file"]))
    canon_rows = list(iter_jsonl_tree(args.canon)) if args.canon else []
    print(
        f"queries nlab_pages={len(nlab_records)} literature={len(literature)} canon={len(canon_rows)}",
        flush=True,
    )
    candidates = collect_candidates(
        index,
        nlab_records=nlab_records,
        literature_rows=literature,
        canon_rows=canon_rows,
        verified_ids=verified_ids,
        threshold=args.threshold,
        top_k=args.top_k,
    )
    link_count = sum(len(row["candidate_matches"]) for row in candidates)
    for row in candidates:
        if row["status"] != "candidate" or "lean_declaration" in row:
            raise SystemExit("error: candidate row was marked formalized; nothing published")
    for row in verified:
        if row["status"] != "formalized" or "candidate_matches" in row:
            raise SystemExit("error: verified row carried candidates; nothing published")
    overlap = verified_ids & {row["informal_id"] for row in candidates}
    if overlap:
        raise SystemExit(f"error: {len(overlap)} ids are both verified and candidate; nothing published")

    report["candidate_links"] = link_count
    report["candidate_records"] = len(candidates)
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.verified.parent.mkdir(parents=True, exist_ok=True)
    publish(
        args.out,
        candidates,
        {
            "candidate_links": link_count,
            "kind": "candidate-matches",
            "mathlib_commit": args.mathlib_commit,
            "status": "candidate",
            "threshold": args.threshold,
            "top_k": args.top_k,
        },
        args.shard_size,
    )
    (args.out / "benchmark.json").write_text(
        json.dumps(report, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    publish(
        args.verified,
        verified,
        {
            "kind": "verified-formalizations",
            "mathlib_commit": args.mathlib_commit,
            "status": "formalized",
        },
        max(args.shard_size, 5000),
    )
    primary = report["metrics"]["held_out_primary"]
    print(
        "match-done "
        f"P@1={primary['precision_at_1']:.6f} "
        f"P@5={primary['precision_at_5']:.6f} "
        f"R@5={primary['recall_at_5']:.6f} "
        f"candidates={len(candidates)} links={link_count} decls={len(index)}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
