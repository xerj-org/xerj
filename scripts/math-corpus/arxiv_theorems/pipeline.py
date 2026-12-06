"""Shard, deduplicate, and check a committed wave.

Existing shard files are the authority. A second pack with the same budget
scans them, finds no room, and does not rewrite them. Manifest counts are
recomputed from those files after a write, not copied from the in-memory
counter that decided to stop.
"""

from __future__ import annotations

import gzip
import hashlib
import json
import os
from collections import Counter
from datetime import datetime, timezone
from decimal import Decimal, ROUND_HALF_UP
from pathlib import Path
from typing import Any, Iterator

from arxiv_theorems.schema import (
    SCHEMA_VERSION,
    diversity_category,
    msc_prefixes,
    msc_primary_prefix,
    statement_hash,
    validate_statement,
)
from arxiv_theorems.sources import load_oai_index, read_jsonl_gz

PART_ROWS = 5000


class UsageError(Exception):
    """Precondition failure. Callers exit 2 and must not have written an artifact."""


def coverage_percent(papers: int, universe: int) -> str:
    if universe <= 0:
        raise UsageError("universe count must be positive")
    quanta = (Decimal(papers) * Decimal(100) / Decimal(universe)).quantize(
        Decimal("0.000001"), rounding=ROUND_HALF_UP
    )
    return format(quanta, "f")


def _skip_bulk(path: Path, root: Path) -> bool:
    try:
        relative = path.relative_to(root)
    except ValueError:
        return False
    return "bulk" in relative.parts


def refuse_symlinks(path: Path) -> None:
    cursor = path
    seen: set[Path] = set()
    while True:
        if cursor in seen:
            break
        seen.add(cursor)
        if cursor.is_symlink():
            raise UsageError(f"refusing symlink: {cursor}")
        if cursor.parent == cursor:
            break
        cursor = cursor.parent
    if path.exists():
        for child in path.rglob("*"):
            if _skip_bulk(child, path):
                continue
            if child.is_symlink():
                raise UsageError(f"refusing precreated symlink: {child}")


def iter_shard_files(data_dir: Path) -> list[Path]:
    root = data_dir / "shards"
    if not root.exists():
        return []
    return sorted(path for path in root.rglob("*.jsonl.gz") if path.is_file() and not path.is_symlink())


def iter_statements(data_dir: Path) -> Iterator[dict[str, Any]]:
    for path in iter_shard_files(data_dir):
        yield from read_jsonl_gz(path)


def directory_bytes(data_dir: Path) -> int:
    total = 0
    if not data_dir.exists():
        return 0
    for path in data_dir.rglob("*"):
        if path.is_file() and not path.is_symlink() and path.name != "SHA256SUMS":
            total += path.stat().st_size
    return total


def apply_oai_msc(record: dict[str, Any], oai: dict[str, dict[str, Any]]) -> dict[str, Any]:
    if record.get("msc_codes"):
        return record
    found = oai.get(record["arxiv_id"])
    if not found:
        return record
    codes = found.get("msc_codes") or []
    if not codes:
        return record
    updated = dict(record)
    updated["msc_codes"] = list(codes)
    return updated


def _line(record: dict[str, Any]) -> bytes:
    return (json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n").encode("utf-8")


def _gzip_size(lines: list[bytes]) -> int:
    hasher = gzip.compress(b"".join(lines), compresslevel=9, mtime=0)
    return len(hasher)


def iter_candidates(live_paths: list[Path], hf_dir: Path) -> Iterator[dict[str, Any]]:
    for path in live_paths:
        if path.is_dir():
            for child in sorted(path.glob("*.jsonl.gz")):
                yield from read_jsonl_gz(child)
        elif path.exists():
            yield from read_jsonl_gz(path)
    if not hf_dir.exists():
        return
    files = sorted(path for path in hf_dir.glob("*.jsonl.gz") if path.name != "papers.jsonl.gz")
    iterators = [read_jsonl_gz(path) for path in files]
    heads: list[dict[str, Any] | None] = [next(iterator, None) for iterator in iterators]
    while any(head is not None for head in heads):
        for index, head in enumerate(heads):
            if head is not None:
                yield head
                heads[index] = next(iterators[index], None)


def select_for_budget(
    candidates: Iterator[dict[str, Any]],
    *,
    seen_ids: set[str],
    seen_hashes: set[str],
    budget: int,
) -> list[dict[str, Any]]:
    """Take new statements until a single gzip of them reaches ``budget``.

    This is an upper bound on what will fit. Sharding writes several gzip
    members, so :func:`pack_wave` measures the real shard bytes afterwards
    and drops a suffix when that sum is over ``budget``.
    """
    chosen: list[dict[str, Any]] = []
    lines: list[bytes] = []
    raw = 0
    ratio: float | None = None
    for record in candidates:
        digest = statement_hash(record["arxiv_id"], record["env_type"], record["statement_text"])
        if record["id"] in seen_ids or digest in seen_hashes:
            continue
        line = _line(record)
        chosen.append(record)
        lines.append(line)
        raw += len(line)
        seen_ids.add(record["id"])
        seen_hashes.add(digest)
        if ratio is None and len(chosen) == 200:
            ratio = _gzip_size(lines) / raw
        if ratio is not None and raw * ratio >= budget:
            break
    if not chosen:
        return []
    if _gzip_size(lines) <= budget:
        return chosen
    low = 0
    high = len(chosen)
    best = 0
    while low <= high:
        mid = (low + high) // 2
        size = 0 if mid == 0 else _gzip_size(lines[:mid])
        if size <= budget:
            best = mid
            low = mid + 1
        else:
            high = mid - 1
    return chosen[:best]


def _scan_existing(data_dir: Path) -> tuple[set[str], set[str], int]:
    seen_ids: set[str] = set()
    seen_hashes: set[str] = set()
    for record in iter_statements(data_dir):
        seen_ids.add(record["id"])
        seen_hashes.add(statement_hash(record["arxiv_id"], record["env_type"], record["statement_text"]))
    shard_bytes = sum(path.stat().st_size for path in iter_shard_files(data_dir))
    return seen_ids, seen_hashes, shard_bytes


def _trim_to_shard_budget(
    out_dir: Path,
    selected: list[dict[str, Any]],
    *,
    max_bytes: int,
    already: int,
    full_total: int,
) -> list[dict[str, Any]]:
    """Return a prefix of ``selected`` whose shard gzip bytes fit in ``max_bytes``.

    ``full_total`` is the shard-byte sum measured after writing every selected
    record. Those files have already been removed by the caller.
    """
    new_bytes = full_total - already
    room = max_bytes - already
    if new_bytes <= 0 or room <= 0 or not selected:
        return []
    keep = min(len(selected), max(1, int(len(selected) * room / new_bytes) - 1))
    while keep > 0:
        paths = write_new_shards(out_dir, selected[:keep])
        total = sum(path.stat().st_size for path in iter_shard_files(out_dir))
        if total <= max_bytes:
            for path in paths:
                path.unlink()
            return selected[:keep]
        for path in paths:
            path.unlink()
        keep = int(keep * 0.9)
    return []


def write_new_shards(data_dir: Path, records: list[dict[str, Any]]) -> list[Path]:
    grouped: dict[tuple[str, str | None], list[dict[str, Any]]] = {}
    for record in records:
        prefix = msc_primary_prefix(record["msc_codes"])
        if prefix == "unknown":
            key: tuple[str, str | None] = ("msc-unknown", diversity_category(record["arxiv_categories"]))
        else:
            key = (f"msc-{prefix}", None)
        grouped.setdefault(key, []).append(record)
    written: list[Path] = []
    for (bucket, sub), rows in sorted(grouped.items()):
        rows.sort(key=lambda record: (record["arxiv_id"], record["id"]))
        directory = data_dir / "shards" / bucket
        if sub:
            directory = directory / sub
        refuse_symlinks(directory)
        directory.mkdir(parents=True, exist_ok=True)
        existing = sorted(directory.glob("part-*.jsonl.gz"))
        next_index = 0
        if existing:
            next_index = int(existing[-1].name.removeprefix("part-").split(".", 1)[0]) + 1
        for offset in range(0, len(rows), PART_ROWS):
            chunk = rows[offset : offset + PART_ROWS]
            path = directory / f"part-{next_index:05d}.jsonl.gz"
            temporary = path.with_suffix(".jsonl.gz.tmp")
            with gzip.open(temporary, "wt", encoding="utf-8", compresslevel=9) as handle:
                for record in chunk:
                    handle.write(json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n")
            os.replace(temporary, path)
            written.append(path)
            next_index += 1
    return written


def summarize(records: Iterator[dict[str, Any]]) -> dict[str, Any]:
    statements = 0
    papers: set[str] = set()
    hashes: set[str] = set()
    by_env: Counter[str] = Counter()
    by_source: Counter[str] = Counter()
    by_year: Counter[str] = Counter()
    by_primary: Counter[str] = Counter()
    by_math: Counter[str] = Counter()
    by_msc_primary: Counter[str] = Counter()
    by_msc_any: Counter[str] = Counter()
    errors: list[str] = []
    for record in records:
        error = validate_statement(record)
        if error:
            errors.append(f"{record.get('id')}: {error}")
            if len(errors) >= 20:
                break
            continue
        statements += 1
        papers.add(record["arxiv_id"])
        hashes.add(statement_hash(record["arxiv_id"], record["env_type"], record["statement_text"]))
        by_env[record["env_type"]] += 1
        by_source[record["source_method"]] += 1
        by_year[str(record["year"])] += 1
        by_primary[record["arxiv_categories"][0]] += 1
        for category in record["arxiv_categories"]:
            if category.startswith("math."):
                by_math[category] += 1
        by_msc_primary[msc_primary_prefix(record["msc_codes"])] += 1
        prefixes = msc_prefixes(record["msc_codes"])
        if not prefixes:
            by_msc_any["unknown"] += 1
        else:
            for prefix in prefixes:
                by_msc_any[prefix] += 1
    return {
        "statements": statements,
        "unique_papers": len(papers),
        "unique_hashes": len(hashes),
        "by_env_type": dict(sorted(by_env.items())),
        "by_source_method": dict(sorted(by_source.items())),
        "by_year": dict(sorted(by_year.items())),
        "by_primary_arxiv_category": dict(sorted(by_primary.items())),
        "by_math_category_multilabel": dict(sorted(by_math.items())),
        "by_msc_2digit_primary": dict(sorted(by_msc_primary.items())),
        "by_msc_2digit_multilabel": dict(sorted(by_msc_any.items())),
        "errors": errors,
    }


def _units() -> dict[str, str]:
    return {
        "by_env_type": "statements; partition; sums to statements",
        "by_source_method": "statements; partition; sums to statements",
        "by_year": "statements; partition; sums to statements",
        "by_primary_arxiv_category": "statements; partition by arxiv_categories[0]; sums to statements",
        "by_math_category_multilabel": "statements; one count per math.* category on the paper; sum can exceed statements",
        "by_msc_2digit_primary": "statements; partition by the first exact MSC code's two digits, else unknown",
        "by_msc_2digit_multilabel": "statements; one count per distinct MSC two-digit prefix; unknown when no exact code",
    }


def build_manifest(
    data_dir: Path,
    *,
    universe: dict[str, Any],
    sources: list[dict[str, Any]],
    skipped: dict[str, Any],
    generated_at: str,
    bulk: dict[str, Any] | None = None,
    spot_checks: list[dict[str, Any]] | None = None,
    openalex_crosscheck: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    summary = summarize(iter_statements(data_dir))
    if summary["errors"]:
        raise UsageError("shard records failed validation: " + "; ".join(summary["errors"][:5]))
    universe_total = int(universe["total_results"])
    committed = {
        "statements": summary["statements"],
        "unique_papers": summary["unique_papers"],
        "unique_hashes": summary["unique_hashes"],
        "coverage_percent": coverage_percent(summary["unique_papers"], universe_total),
        "shard_bytes": sum(path.stat().st_size for path in iter_shard_files(data_dir)),
        "by_env_type": summary["by_env_type"],
        "by_source_method": summary["by_source_method"],
        "by_year": summary["by_year"],
        "by_primary_arxiv_category": summary["by_primary_arxiv_category"],
        "by_math_category_multilabel": summary["by_math_category_multilabel"],
        "by_msc_2digit_primary": summary["by_msc_2digit_primary"],
        "by_msc_2digit_multilabel": summary["by_msc_2digit_multilabel"],
    }
    return {
        "schema_version": SCHEMA_VERSION,
        "generated_at": generated_at,
        "year_rule": (
            "year is the announcement year encoded by the arXiv identifier "
            "(new-style YYMM from 2007-04, old-style archive/YYMMNNN from 1991 through 2007-03). "
            "It is not the journal year and not the OAI created date."
        ),
        "inclusion_rule": (
            "A statement is kept only when its paper license URL is CC BY 2.0, 3.0, or 4.0, "
            "CC0, or the CC public-domain mark, and the paper has at least one math.[A-Z]{2} category. "
            "arxiv_categories[0] is the source primary category when that source provided one."
        ),
        "units": _units(),
        "universe": universe,
        "committed": committed,
        "sources": sources,
        "skipped": skipped,
        "bulk": bulk or {"statements": None, "note": "no bulk export recorded"},
        "spot_checks": spot_checks or [],
        "openalex_crosscheck": openalex_crosscheck or [],
    }


def write_papers_index(data_dir: Path) -> None:
    papers: dict[str, dict[str, Any]] = {}
    for record in iter_statements(data_dir):
        entry = papers.setdefault(
            record["arxiv_id"],
            {
                "arxiv_id": record["arxiv_id"],
                "paper_title": record["paper_title"],
                "year": record["year"],
                "arxiv_categories": record["arxiv_categories"],
                "msc_codes": list(record["msc_codes"]),
                "n_statements": 0,
            },
        )
        entry["n_statements"] += 1
        if record["msc_codes"] and not entry["msc_codes"]:
            entry["msc_codes"] = list(record["msc_codes"])
    path = data_dir / "papers.jsonl.gz"
    temporary = path.with_suffix(".jsonl.gz.tmp")
    with gzip.open(temporary, "wt", encoding="utf-8", compresslevel=9) as handle:
        for arxiv_id in sorted(papers):
            handle.write(json.dumps(papers[arxiv_id], ensure_ascii=False, separators=(",", ":")) + "\n")
    os.replace(temporary, path)


def write_checksums(data_dir: Path) -> None:
    """Hash committed wave files. ``bulk/`` is local working state and is not hashed."""
    lines: list[str] = []
    for path in sorted(data_dir.rglob("*")):
        if not path.is_file() or path.is_symlink() or path.name == "SHA256SUMS":
            continue
        if _skip_bulk(path, data_dir):
            continue
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        lines.append(f"{digest}  {path.relative_to(data_dir).as_posix()}")
    (data_dir / "SHA256SUMS").write_text("\n".join(lines) + ("\n" if lines else ""), encoding="utf-8")


def pack_wave(
    *,
    hf_dir: Path,
    live_paths: list[Path],
    oai_dirs: list[Path],
    out_dir: Path,
    max_bytes: int,
    universe: dict[str, Any],
    sources: list[dict[str, Any]],
    skipped: dict[str, Any],
    bulk: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Add statements under ``out_dir`` until shard gzip bytes reach ``max_bytes``.

    ``max_bytes`` below 1 is a usage error and creates nothing. Symlinks in the
    output tree are refused before any shard is replaced.
    """
    if max_bytes < 1:
        raise UsageError("max_bytes must be >= 1")
    if "total_results" not in universe:
        raise UsageError("universe.total_results is required")
    refuse_symlinks(out_dir)
    if not hf_dir.exists() and not any(path.exists() for path in live_paths):
        raise UsageError("no HF directory and no live statement files")
    out_dir.mkdir(parents=True, exist_ok=True)
    refuse_symlinks(out_dir)
    seen_ids, seen_hashes, shard_bytes = _scan_existing(out_dir)
    remaining = max_bytes - shard_bytes
    if remaining <= 0:
        return {"added": 0, "reason": "budget-already-met", "shard_bytes": shard_bytes}
    oai: dict[str, dict[str, Any]] = {}
    for directory in oai_dirs:
        oai.update(load_oai_index(directory))

    def enriched() -> Iterator[dict[str, Any]]:
        for record in iter_candidates(live_paths, hf_dir):
            error = validate_statement(record)
            if error:
                continue
            yield apply_oai_msc(record, oai)

    selected = select_for_budget(
        enriched(),
        seen_ids=set(seen_ids),
        seen_hashes=set(seen_hashes),
        budget=remaining,
    )
    if not selected:
        return {"added": 0, "reason": "no-new-statements", "shard_bytes": shard_bytes}
    written_paths = write_new_shards(out_dir, selected)
    shard_total = sum(path.stat().st_size for path in iter_shard_files(out_dir))
    if shard_total > max_bytes:
        for path in written_paths:
            path.unlink()
        selected = _trim_to_shard_budget(
            out_dir,
            selected,
            max_bytes=max_bytes,
            already=shard_bytes,
            full_total=shard_total,
        )
        if not selected:
            return {"added": 0, "reason": "next-record-exceeds-budget", "shard_bytes": shard_bytes}
        write_new_shards(out_dir, selected)
    write_papers_index(out_dir)
    manifest = build_manifest(
        out_dir,
        universe=universe,
        sources=sources,
        skipped=skipped,
        generated_at=datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        bulk=bulk,
    )
    _atomic_write_json(out_dir / "manifest.json", manifest)
    checkpoint = {
        "schema_version": SCHEMA_VERSION,
        "packed_statements": manifest["committed"]["statements"],
        "packed_papers": manifest["committed"]["unique_papers"],
        "max_bytes": max_bytes,
        "last_invocation_added": len(selected),
        "oai_ids_loaded": len(oai),
        "fingerprint": _fingerprint(out_dir),
    }
    _atomic_write_json(out_dir / "checkpoint.json", checkpoint)
    write_checksums(out_dir)
    return {
        "added": len(selected),
        "reason": "packed",
        "shard_bytes": sum(path.stat().st_size for path in iter_shard_files(out_dir)),
        "statements": manifest["committed"]["statements"],
        "papers": manifest["committed"]["unique_papers"],
    }


def verify_wave(data_dir: Path) -> list[str]:
    """Return a list of problems. An empty list means the wave reconciles."""
    problems: list[str] = []
    if not data_dir.exists():
        return [f"missing data dir: {data_dir}"]
    if data_dir.is_symlink():
        return [f"data dir is a symlink: {data_dir}"]
    manifest_path = data_dir / "manifest.json"
    checksum_path = data_dir / "SHA256SUMS"
    if not manifest_path.exists():
        return ["manifest.json is missing"]
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    if not checksum_path.exists():
        problems.append("SHA256SUMS is missing")
    else:
        for line in checksum_path.read_text(encoding="utf-8").splitlines():
            if not line.strip():
                continue
            digest, relative = line.split("  ", 1)
            path = data_dir / relative
            if not path.is_file() or path.is_symlink():
                problems.append(f"checksum path missing: {relative}")
                continue
            actual = hashlib.sha256(path.read_bytes()).hexdigest()
            if actual != digest:
                problems.append(f"checksum mismatch: {relative}")
        listed = {line.split("  ", 1)[1] for line in checksum_path.read_text(encoding="utf-8").splitlines() if line.strip()}
        for path in data_dir.rglob("*"):
            if not path.is_file() or path.is_symlink() or path.name == "SHA256SUMS":
                continue
            if _skip_bulk(path, data_dir):
                continue
            relative = path.relative_to(data_dir).as_posix()
            if relative not in listed:
                problems.append(f"file not in SHA256SUMS: {relative}")
    summary = summarize(iter_statements(data_dir))
    problems.extend(summary["errors"])
    committed = manifest.get("committed") or {}
    for key in (
        "statements",
        "unique_papers",
        "unique_hashes",
        "by_env_type",
        "by_source_method",
        "by_year",
        "by_primary_arxiv_category",
        "by_math_category_multilabel",
        "by_msc_2digit_primary",
        "by_msc_2digit_multilabel",
    ):
        if committed.get(key) != summary[key]:
            problems.append(f"manifest committed.{key} does not match shards")
    universe = (manifest.get("universe") or {}).get("total_results")
    if not isinstance(universe, int) or universe <= 0:
        problems.append("manifest universe.total_results missing")
    else:
        expected = coverage_percent(summary["unique_papers"], universe)
        if committed.get("coverage_percent") != expected:
            problems.append(
                f"coverage_percent {committed.get('coverage_percent')} != {expected}"
            )
    if summary["statements"] != summary["unique_hashes"]:
        problems.append("duplicate statement hashes inside shards")
    ids: set[str] = set()
    for record in iter_statements(data_dir):
        if record["id"] in ids:
            problems.append(f"duplicate id {record['id']}")
            break
        ids.add(record["id"])
    return problems


def _fingerprint(data_dir: Path) -> str:
    digest = hashlib.sha256()
    for record in iter_statements(data_dir):
        digest.update(record["id"].encode("utf-8"))
        digest.update(b"\n")
    return digest.hexdigest()


def _atomic_write_json(path: Path, payload: dict[str, Any]) -> None:
    temporary = path.with_suffix(path.suffix + ".tmp")
    temporary.write_text(json.dumps(payload, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    os.replace(temporary, path)
