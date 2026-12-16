#!/usr/bin/env python3
"""Ingest the ncatlab/nlab-content mirror into gzipped JSONL shards.

The source checkout is read-only. Shards are written under a temporary
directory and renamed into place only after the manifest reconciles with
the records. A missing source exits 2 and creates no output directory.

Example:
  python3 scripts/math-corpus/ingest_nlab.py \\
    --source /path/to/nlab-content \\
    --msc-csv /path/to/MSC_2020.csv \\
    --out data/math-corpus/nlab-full
"""

from __future__ import annotations

import argparse
import gzip
import io
import json
import shutil
import subprocess
import sys
from pathlib import Path

from nlab_lib import (
    EXCERPT_CHARS,
    LINK_CAP,
    dumps_record,
    iter_pages,
    load_msc_index,
    norm_phrase,
    parse_page,
    shard_digest,
)

SOURCE_REPO = "https://github.com/ncatlab/nlab-content"
SHARD_SIZE = 2000


def git_head(source: Path) -> tuple[str, str, str]:
    """Return ``(sha, iso date, message body)`` from the checkout. No fallback."""
    rev = subprocess.run(
        ["git", "-C", str(source), "rev-parse", "HEAD"],
        check=False,
        capture_output=True,
        text=True,
    )
    if rev.returncode != 0 or not rev.stdout.strip():
        raise SystemExit(
            f"error: {source} has no git HEAD ({rev.stderr.strip() or rev.returncode})"
        )
    log = subprocess.run(
        ["git", "-C", str(source), "log", "-1", "--format=%cI%n%B"],
        check=False,
        capture_output=True,
        text=True,
    )
    if log.returncode != 0:
        raise SystemExit(f"error: git log failed in {source}: {log.stderr.strip()}")
    lines = log.stdout.splitlines()
    date = lines[0].strip() if lines else ""
    message = "\n".join(lines[1:]).strip()
    return rev.stdout.strip(), date, message


def write_gz(path: Path, records: list[dict]) -> tuple[int, str]:
    buffer = io.BytesIO()
    with gzip.GzipFile(fileobj=buffer, mode="wb", mtime=0, compresslevel=9) as handle:
        for record in records:
            handle.write(dumps_record(record).encode("utf-8") + b"\n")
    payload = buffer.getvalue()
    path.write_bytes(payload)
    return len(payload), shard_digest(payload)


def build(source: Path, out: Path, msc_csv: Path | None, shard_size: int) -> dict:
    pages_dir = source / "pages"
    if not pages_dir.is_dir():
        raise SystemExit(f"error: {pages_dir} is not a directory; no shards written")
    commit, commit_date, commit_subject = git_head(source)
    msc_index: dict = {}
    msc_sha = None
    if msc_csv is not None:
        if not msc_csv.is_file():
            raise SystemExit(f"error: MSC csv {msc_csv} is not a file; no shards written")
        msc_index, msc_sha = load_msc_index(msc_csv)

    records: list[dict] = []
    skipped: list[str] = []
    seen_ids: set[str] = set()
    duplicate_ids = 0
    for page_id, title, text, _name_path in iter_pages(source):
        if not title.strip():
            skipped.append(str(page_id))
            continue
        record = parse_page(
            title,
            text,
            page_id,
            msc_index=msc_index,
            source_repo=SOURCE_REPO,
            source_commit=commit,
        )
        if record["id"] in seen_ids:
            duplicate_ids += 1
            record["id"] = f"{record['id']}~{page_id}"
        seen_ids.add(record["id"])
        records.append(record)
    records.sort(key=lambda item: (item["id"], item["page_id"]))

    page_count = len(records)
    result_count = sum(len(item["extracted_named_results"]) for item in records)
    link_count = sum(len(item["links"]) for item in records)
    link_count_before = sum(item["links_before_cap"] for item in records)
    theorem_pages = sum(1 for item in records if item["has_theorem_or_prop"])
    msc_count = sum(1 for item in records if item["msc_guess"])

    if out.exists():
        raise SystemExit(f"error: {out} already exists; refusing to replace it")
    partial = out.parent / (out.name + ".partial")
    if partial.exists():
        shutil.rmtree(partial)
    shard_dir = partial / "shards"
    shard_dir.mkdir(parents=True)
    shards = []
    for index in range(0, page_count, shard_size):
        chunk = records[index : index + shard_size]
        name = f"nlab-{index // shard_size:03d}.jsonl.gz"
        nbytes, digest = write_gz(shard_dir / name, chunk)
        shards.append(
            {
                "bytes": nbytes,
                "cross_links": sum(len(item["links"]) for item in chunk),
                "file": f"shards/{name}",
                "named_results": sum(len(item["extracted_named_results"]) for item in chunk),
                "pages": len(chunk),
                "sha256": digest,
            }
        )

    used_tags: dict[str, dict] = {}
    for record in records:
        for tag in record["msc_from_tags"]:
            entry = msc_index.get(norm_phrase(tag))
            if entry and tag not in used_tags:
                used_tags[tag] = {
                    "candidate_codes": entry["candidate_codes"],
                    "code": entry["code"],
                    "msc_text": entry["msc_text"],
                    "tag": tag,
                }
    tag_map = [used_tags[key] for key in sorted(used_tags)]
    (partial / "msc-tag-map.json").write_text(
        json.dumps(
            {
                "matches": tag_map,
                "rule": (
                    "A category tag is mapped only when its normalized text equals "
                    "an MSC 2020 text or description. Branch codes (-XX) win over a "
                    "general class (xx). Two specific codes with no general class "
                    "map to null. Tags on one page that resolve to different codes "
                    "leave msc_guess null."
                ),
                "source_sha256": msc_sha,
                "source_url": "https://msc2020.org/MSC_2020.csv" if msc_csv else None,
            },
            indent=2,
            sort_keys=True,
        )
        + "\n",
        encoding="utf-8",
    )
    manifest = {
        "cross_link_count": link_count,
        "cross_link_count_before_cap": link_count_before,
        "duplicate_ids_disambiguated": duplicate_ids,
        "excerpt_chars": EXCERPT_CHARS,
        "extracted_named_result_count": result_count,
        "files_seen": page_count + len(skipped),
        "licence": "none-stated",
        "licence_note": (
            "ncatlab/nlab-content publishes no LICENSE file (GitHub license field "
            "is null). The nLab home page says there is no consensus on a formal "
            "licence. Each record stores a capped plain-text lead from that mirror, "
            "not the full page."
        ),
        "link_cap_per_page": LINK_CAP,
        "msc_catalog_sha256": msc_sha,
        "msc_catalog_url": "https://msc2020.org/MSC_2020.csv" if msc_csv else None,
        "msc_guess_count": msc_count,
        "page_count": page_count,
        "pages_with_theorem_or_prop": theorem_pages,
        "shards": shards,
        "skipped_empty_title": skipped,
        "source_commit": commit,
        "source_commit_date": commit_date,
        "source_commit_message": commit_subject,
        "source_repo": SOURCE_REPO,
    }
    # Reconcile before the directory becomes the published output.
    if sum(item["pages"] for item in shards) != page_count:
        shutil.rmtree(partial)
        raise SystemExit("error: shard page counts do not add up; partial output removed")
    if sum(item["named_results"] for item in shards) != result_count:
        shutil.rmtree(partial)
        raise SystemExit("error: named-result counts do not add up; partial output removed")
    if sum(item["cross_links"] for item in shards) != link_count:
        shutil.rmtree(partial)
        raise SystemExit("error: cross-link counts do not add up; partial output removed")
    (partial / "manifest.json").write_text(
        json.dumps(manifest, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    partial.rename(out)
    return manifest


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--msc-csv", type=Path, default=None)
    parser.add_argument("--shard-size", type=int, default=SHARD_SIZE)
    args = parser.parse_args(argv)
    if args.shard_size < 1:
        print("error: --shard-size must be positive", file=sys.stderr)
        return 2
    source = args.source
    if not source.is_dir():
        print(f"error: source {source} is not a directory; no shards written", file=sys.stderr)
        return 2
    args.out.parent.mkdir(parents=True, exist_ok=True)
    manifest = build(source, args.out, args.msc_csv, args.shard_size)
    print(
        "nlab-done pages={page_count} named_results={extracted_named_result_count} "
        "cross_links={cross_link_count} commit={source_commit}".format(**manifest)
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
