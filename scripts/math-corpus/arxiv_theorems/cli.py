"""Command line for the arXiv math.* theorem wave.

Exit codes: 0 packed or verified, 2 usage or missing input (no artifact
written by the failing command), 1 a source error or a verification mismatch.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import sys
import traceback
from datetime import datetime, timezone
from pathlib import Path
from typing import Any
from xml.etree import ElementTree as ET

from arxiv_theorems import __version__
from arxiv_theorems.pipeline import UsageError, pack_wave, verify_wave
from arxiv_theorems.schema import diversity_category, normalize_space, statement_hash
from arxiv_theorems.sources import (
    HF_DATASET,
    HF_DATASET_URL,
    HF_LICENSE,
    HF_PAPER,
    PoliteClient,
    SourceError,
    fetch_ar5iv_statements,
    fetch_eprint_statements,
    fetch_openalex,
    fetch_universe,
    harvest_oai,
    ingest_hf_permissive,
    load_paper_index,
    select_live_ids,
)

ATOM = "http://www.w3.org/2005/Atom"
DEFAULT_OUT = Path("data/math-corpus/arxiv-theorems")


def _utc() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _log(message: str) -> None:
    print(f"arxiv-theorems {message}", file=sys.stderr)


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _read_json(path: Path) -> dict[str, Any]:
    if not path.exists():
        return {}
    return json.loads(path.read_text(encoding="utf-8"))


def _write_json(path: Path, payload: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_suffix(path.suffix + ".tmp")
    temporary.write_text(json.dumps(payload, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    temporary.replace(path)


def cmd_universe(args: argparse.Namespace) -> int:
    payload = fetch_universe(PoliteClient(3.0))
    payload["fetched_at"] = _utc()
    if args.out:
        _write_json(Path(args.out), payload)
    json.dump(payload, sys.stdout, indent=2)
    sys.stdout.write("\n")
    return 0


def cmd_harvest_oai(args: argparse.Namespace) -> int:
    dest = Path(args.dest)
    try:
        checkpoint = harvest_oai(
            dest,
            from_date=args.from_date,
            max_pages=args.max_pages,
            min_interval=args.min_interval,
        )
    except SourceError as exc:
        _log(f"oai stopped: {exc}")
        print(json.dumps({"status": "error", "error": str(exc)}, indent=2))
        return 1
    print(json.dumps(checkpoint, indent=2))
    return 0


def cmd_ingest_hf(args: argparse.Namespace) -> int:
    paper = Path(args.paper)
    theorem = Path(args.theorem)
    if not paper.is_file() or not theorem.is_file():
        _log("HF parquet inputs are missing")
        return 2
    stats = ingest_hf_permissive(paper, theorem, Path(args.dest))
    stats["paper_sha256"] = _sha256(paper)
    stats["theorem_sha256"] = _sha256(theorem)
    stats["ingested_at"] = _utc()
    _write_json(Path(args.dest) / "stats.json", stats)
    print(json.dumps({k: stats[k] for k in ("statements", "papers_with_statements", "papers_kept", "skipped")}, indent=2))
    return 0 if stats["statements"] else 1


def _paper_rows(hf_dir: Path) -> dict[str, dict[str, Any]]:
    index = hf_dir / "papers.jsonl.gz"
    if not index.is_file():
        raise UsageError(f"missing {index}; run ingest-hf first")
    return load_paper_index(index)


def cmd_fetch_live(args: argparse.Namespace) -> int:
    hf_dir = Path(args.hf_dir)
    try:
        papers = _paper_rows(hf_dir)
    except UsageError as exc:
        _log(str(exc))
        return 2
    spread = select_live_ids(papers, max(args.ar5iv_per_category, args.eprint_per_category))
    ar5iv_ids: list[str] = []
    eprint_ids: list[str] = []
    for category in sorted(spread):
        ids = spread[category]
        ar5iv_ids.extend(ids[: args.ar5iv_per_category])
        eprint_ids.extend(ids[: args.eprint_per_category])
    work = Path(args.dest)
    ar5iv_dir = work / "ar5iv"
    eprint_dir = work / "eprint"
    ar5iv_dir.mkdir(parents=True, exist_ok=True)
    eprint_dir.mkdir(parents=True, exist_ok=True)
    state_path = work / "checkpoint.json"
    state = _read_json(state_path)
    done_ar5iv = set(state.get("ar5iv_done") or [])
    done_eprint = set(state.get("eprint_done") or [])
    errors: list[dict[str, Any]] = list(state.get("errors") or [])
    ar5iv_client = PoliteClient(args.ar5iv_interval)
    eprint_client = PoliteClient(args.eprint_interval)
    ar5iv_ok = 0
    eprint_ok = 0
    for arxiv_id in ar5iv_ids:
        if arxiv_id in done_ar5iv:
            continue
        paper = papers[arxiv_id]
        try:
            records = fetch_ar5iv_statements(
                arxiv_id,
                paper_title=paper["paper_title"],
                year=paper["year"],
                categories=paper["arxiv_categories"],
                msc_codes=[],
                client=ar5iv_client,
            )
        except (SourceError, OSError, ValueError) as exc:
            errors.append({"source": "ar5iv-html", "arxiv_id": arxiv_id, "error": str(exc)})
            _log(f"ar5iv {arxiv_id} failed: {exc}")
        else:
            _write_records(ar5iv_dir / f"{arxiv_id.replace('/', '_')}.jsonl.gz", records)
            ar5iv_ok += len(records)
        done_ar5iv.add(arxiv_id)
        state = {"ar5iv_done": sorted(done_ar5iv), "eprint_done": sorted(done_eprint), "errors": errors}
        _write_json(state_path, state)
    for arxiv_id in eprint_ids:
        if arxiv_id in done_eprint:
            continue
        paper = papers[arxiv_id]
        try:
            records = fetch_eprint_statements(
                arxiv_id,
                paper_title=paper["paper_title"],
                year=paper["year"],
                categories=paper["arxiv_categories"],
                client=eprint_client,
            )
        except (SourceError, OSError, ValueError) as exc:
            errors.append({"source": "arxiv-eprint-latex", "arxiv_id": arxiv_id, "error": str(exc)})
            _log(f"eprint {arxiv_id} failed: {exc}")
        else:
            _write_records(eprint_dir / f"{arxiv_id.replace('/', '_')}.jsonl.gz", records)
            eprint_ok += len(records)
        done_eprint.add(arxiv_id)
        state = {"ar5iv_done": sorted(done_ar5iv), "eprint_done": sorted(done_eprint), "errors": errors}
        _write_json(state_path, state)
    summary = {
        "ar5iv_ids": len(ar5iv_ids),
        "eprint_ids": len(eprint_ids),
        "ar5iv_statements_this_process": ar5iv_ok,
        "eprint_statements_this_process": eprint_ok,
        "errors": len(errors),
    }
    print(json.dumps(summary, indent=2))
    return 0


def _write_records(path: Path, records: list[dict[str, Any]]) -> None:
    import gzip

    path.parent.mkdir(parents=True, exist_ok=True)
    with gzip.open(path, "wt", encoding="utf-8") as handle:
        for record in records:
            handle.write(json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n")


def _universe_block(payload: dict[str, Any]) -> dict[str, Any]:
    primary = payload["math_dot_star"]
    alternate = payload["math_star"]
    return {
        "query": primary["query"],
        "endpoint": "https://export.arxiv.org/api/query",
        "url": primary["url"],
        "fetched_at": payload["fetched_at"],
        "feed_updated": primary["feed_updated"],
        "total_results": primary["total_results"],
        "alternate_query": {
            "query": alternate["query"],
            "total_results": alternate["total_results"],
            "feed_updated": alternate["feed_updated"],
            "note": "cat:math* is a different query from cat:math.* and is not the coverage denominator",
        },
    }


def _source_blocks(args: argparse.Namespace, hf_stats: dict[str, Any], live_state: dict[str, Any], oai_notes: list[dict[str, Any]]) -> list[dict[str, Any]]:
    return [
        {
            "name": HF_DATASET,
            "url": HF_DATASET_URL,
            "license": HF_LICENSE,
            "paper": HF_PAPER,
            "status": "ok" if hf_stats.get("statements") else "empty",
            "detail": {
                "paper_rows": hf_stats.get("paper_rows"),
                "statements": hf_stats.get("statements"),
                "papers_with_statements": hf_stats.get("papers_with_statements"),
                "paper_sha256": hf_stats.get("paper_sha256"),
                "theorem_sha256": hf_stats.get("theorem_sha256"),
                "ingested_at": hf_stats.get("ingested_at"),
                "slogans": "not read",
            },
        },
        {
            "name": "ar5iv-html",
            "url": "https://ar5iv.labs.arxiv.org/html/<arxiv_id>",
            "license": "same as the source paper; only allowed-license ids are fetched",
            "status": "ok" if live_state.get("ar5iv_done") else "not-run",
            "detail": {
                "ids": len(live_state.get("ar5iv_done") or []),
                "errors": [item for item in live_state.get("errors") or [] if item.get("source") == "ar5iv-html"],
            },
        },
        {
            "name": "arxiv-eprint-latex",
            "url": "https://arxiv.org/src/<arxiv_id>",
            "license": "same as the source paper; only allowed-license ids are fetched",
            "status": "ok" if live_state.get("eprint_done") else "not-run",
            "detail": {
                "ids": len(live_state.get("eprint_done") or []),
                "errors": [item for item in live_state.get("errors") or [] if item.get("source") == "arxiv-eprint-latex"],
            },
        },
        {
            "name": "arxiv-oai-pmh",
            "url": "https://oaipmh.arxiv.org/oai",
            "license": "metadata",
            "status": "partial" if oai_notes else "not-run",
            "detail": {"harvests": oai_notes},
        },
    ]


def cmd_pack(args: argparse.Namespace) -> int:
    try:
        universe_payload = json.loads(Path(args.universe).read_text(encoding="utf-8"))
        hf_stats = _read_json(Path(args.hf_dir) / "stats.json")
        live_state = _read_json(Path(args.live_dir) / "checkpoint.json") if args.live_dir else {}
        oai_notes = []
        oai_dirs = []
        for raw in args.oai_dir or []:
            path = Path(raw)
            oai_dirs.append(path)
            if (path / "checkpoint.json").exists():
                oai_notes.append(json.loads((path / "checkpoint.json").read_text(encoding="utf-8")))
        result = pack_wave(
            hf_dir=Path(args.hf_dir),
            live_paths=[Path(args.live_dir) / "ar5iv", Path(args.live_dir) / "eprint"] if args.live_dir else [],
            oai_dirs=oai_dirs,
            out_dir=Path(args.out),
            max_bytes=args.max_bytes,
            universe=_universe_block(universe_payload),
            sources=_source_blocks(args, hf_stats, live_state, oai_notes),
            skipped=hf_stats.get("skipped") or {},
            bulk=_read_json(Path(args.bulk_summary)) if args.bulk_summary else None,
        )
    except UsageError as exc:
        _log(str(exc))
        return 2
    except FileNotFoundError as exc:
        _log(f"missing input: {exc}")
        return 2
    print(json.dumps(result, indent=2))
    return 0


def cmd_verify(args: argparse.Namespace) -> int:
    data_dir = Path(args.data_dir)
    problems = verify_wave(data_dir)
    if not problems:
        print(json.dumps({"status": "ok", "data_dir": str(data_dir)}))
        return 0
    print(json.dumps({"status": "fail", "problems": problems}, indent=2))
    missing = problems and (
        not data_dir.exists()
        or any(item.startswith("missing") or item.startswith("manifest.json") for item in problems)
    )
    return 2 if missing else 1


def _title_key(value: str) -> str:
    collapsed = normalize_space(value).lower()
    return collapsed.replace("$", "").replace("{", "").replace("}", "")


def _api_entries(arxiv_ids: list[str], client: PoliteClient) -> dict[str, dict[str, str]]:
    from arxiv_theorems.sources import ARXIV_API
    import urllib.parse

    url = ARXIV_API + "?" + urllib.parse.urlencode(
        {"id_list": ",".join(arxiv_ids), "max_results": len(arxiv_ids)}
    )
    _status, body, _final = client.get(url, timeout=60)
    root = ET.fromstring(body)
    found: dict[str, dict[str, str]] = {}
    for entry in root.findall(f"{{{ATOM}}}entry"):
        raw_id = entry.findtext(f"{{{ATOM}}}id") or ""
        title = normalize_space(entry.findtext(f"{{{ATOM}}}title") or "")
        published = entry.findtext(f"{{{ATOM}}}published") or ""
        from arxiv_theorems.schema import canonical_arxiv_id

        arxiv_id = canonical_arxiv_id(raw_id)
        if arxiv_id:
            found[arxiv_id] = {"title": title, "published": published, "raw_id": raw_id}
    return found


def cmd_spot_check(args: argparse.Namespace) -> int:
    """Compare a deterministic sample of stored titles to a fresh arXiv API response."""
    from arxiv_theorems.pipeline import iter_statements, write_checksums

    data_dir = Path(args.data_dir)
    manifest_path = data_dir / "manifest.json"
    if not manifest_path.is_file():
        _log("manifest.json is missing")
        return 2
    by_category: dict[str, dict[str, Any]] = {}
    for record in iter_statements(data_dir):
        category = diversity_category(record["arxiv_categories"])
        by_category.setdefault(category, record)
        if len(by_category) >= args.n:
            break
    sample = list(by_category.values())[: args.n]
    if not sample:
        _log("no statements to spot-check")
        return 1
    try:
        entries = _api_entries([record["arxiv_id"] for record in sample], PoliteClient(3.0))
    except SourceError as exc:
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        manifest["spot_checks"] = [{"status": "unavailable", "error": str(exc), "fetched_at": _utc()}]
        _write_json(manifest_path, manifest)
        write_checksums(data_dir)
        _log(f"spot-check source unavailable: {exc}")
        return 1
    checks = []
    for record in sample:
        remote = entries.get(record["arxiv_id"])
        if remote is None:
            checks.append(
                {
                    "arxiv_id": record["arxiv_id"],
                    "status": "missing-from-api",
                    "stored_title": record["paper_title"],
                    "match": False,
                    "fetched_at": _utc(),
                }
            )
            continue
        match = _title_key(remote["title"]) == _title_key(record["paper_title"])
        checks.append(
            {
                "arxiv_id": record["arxiv_id"],
                "status": "ok",
                "stored_title": record["paper_title"],
                "api_title": remote["title"],
                "api_published": remote["published"],
                "match": match,
                "fetched_at": _utc(),
            }
        )
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    manifest["spot_checks"] = checks
    _write_json(manifest_path, manifest)
    write_checksums(data_dir)
    mismatches = [item["arxiv_id"] for item in checks if not item.get("match")]
    print(json.dumps({"checked": len(checks), "mismatches": mismatches}, indent=2))
    return 1 if mismatches else 0


def cmd_openalex(args: argparse.Namespace) -> int:
    ids = [item.strip() for item in args.ids.split(",") if item.strip()]
    if not ids:
        _log("no ids")
        return 2
    client = PoliteClient(args.min_interval)
    rows = []
    for arxiv_id in ids:
        try:
            row = fetch_openalex(arxiv_id, client)
            row["status"] = "ok"
        except (SourceError, OSError, json.JSONDecodeError) as exc:
            row = {"arxiv_id": arxiv_id, "status": "error", "error": str(exc)}
            _log(f"openalex {arxiv_id} failed: {exc}")
        rows.append(row)
    if args.out:
        _write_json(Path(args.out), {"fetched_at": _utc(), "rows": rows})
    print(json.dumps(rows, indent=2))
    return 0 if any(row.get("status") == "ok" for row in rows) else 1


def cmd_export_bulk(args: argparse.Namespace) -> int:
    """Write the full normalized statement set as JSONL and, when pyarrow imports, Parquet."""
    import gzip

    from arxiv_theorems.pipeline import apply_oai_msc, iter_candidates
    from arxiv_theorems.schema import validate_statement
    from arxiv_theorems.sources import load_oai_index

    hf_dir = Path(args.hf_dir)
    live_dir = Path(args.live_dir) if args.live_dir else None
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    oai: dict[str, dict[str, Any]] = {}
    for raw in args.oai_dir or []:
        oai.update(load_oai_index(Path(raw)))
    live_paths = [live_dir / "ar5iv", live_dir / "eprint"] if live_dir else []
    jsonl_path = out / "statements.jsonl.gz"
    count = 0
    papers: set[str] = set()
    seen: set[str] = set()
    batch: list[dict[str, Any]] = []
    parquet_paths: list[str] = []
    try:
        import pyarrow as pa
        import pyarrow.parquet as pq

        parquet_ok = True
    except ImportError:
        pa = None
        pq = None
        parquet_ok = False
    writer = None
    part = 0

    def flush_parquet() -> None:
        nonlocal writer, part, batch
        if not parquet_ok or not batch:
            batch = []
            return
        table = pa.Table.from_pylist(batch)
        path = out / f"statements-{part:05d}.parquet"
        pq.write_table(table, path, compression="zstd")
        parquet_paths.append(path.name)
        part += 1
        batch = []

    with gzip.open(jsonl_path, "wt", encoding="utf-8") as handle:
        for record in iter_candidates(live_paths, hf_dir):
            record = apply_oai_msc(record, oai)
            if validate_statement(record):
                continue
            digest = statement_hash(record["arxiv_id"], record["env_type"], record["statement_text"])
            if digest in seen:
                continue
            seen.add(digest)
            handle.write(json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n")
            batch.append(record)
            count += 1
            papers.add(record["arxiv_id"])
            if len(batch) >= 50_000:
                flush_parquet()
        flush_parquet()
    summary = {
        "statements": count,
        "unique_papers": len(papers),
        "jsonl": jsonl_path.name,
        "parquet": parquet_paths if parquet_ok else None,
        "parquet_status": "written" if parquet_ok else "pyarrow-missing",
        "oai_ids_loaded": len(oai),
        "exported_at": _utc(),
    }
    _write_json(out / "summary.json", summary)
    print(json.dumps(summary, indent=2))
    return 0 if count else 1


def cmd_wave(args: argparse.Namespace) -> int:
    """Run ingest, live fetch, pack, and verify. OAI harvest is a separate resumable command."""
    work = Path(args.work_dir)
    hf_dir = work / "hf"
    if not (hf_dir / "stats.json").exists():
        code = cmd_ingest_hf(
            argparse.Namespace(paper=args.paper, theorem=args.theorem, dest=str(hf_dir))
        )
        if code != 0:
            return code
    universe_path = work / "universe.json"
    if args.refresh_universe or not universe_path.exists():
        code = cmd_universe(argparse.Namespace(out=str(universe_path)))
        if code != 0:
            return code
    live_dir = work / "live"
    code = cmd_fetch_live(
        argparse.Namespace(
            hf_dir=str(hf_dir),
            dest=str(live_dir),
            ar5iv_per_category=args.ar5iv_per_category,
            eprint_per_category=args.eprint_per_category,
            ar5iv_interval=args.ar5iv_interval,
            eprint_interval=args.eprint_interval,
        )
    )
    if code != 0:
        return code
    code = cmd_pack(
        argparse.Namespace(
            universe=str(universe_path),
            hf_dir=str(hf_dir),
            live_dir=str(live_dir),
            oai_dir=args.oai_dir,
            out=args.out,
            max_bytes=args.max_bytes,
            bulk_summary=args.bulk_summary,
        )
    )
    if code != 0:
        return code
    return cmd_verify(argparse.Namespace(data_dir=args.out))


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="arxiv_theorems", description=__doc__)
    parser.add_argument("--version", action="version", version=__version__)
    sub = parser.add_subparsers(dest="command", required=True)

    universe = sub.add_parser("universe", help="fetch the live arXiv math.* result count")
    universe.add_argument("--out")
    universe.set_defaults(func=cmd_universe)

    oai = sub.add_parser("harvest-oai", help="resume an arXiv OAI-PMH metadata harvest")
    oai.add_argument("--dest", required=True)
    oai.add_argument("--from-date", default=None)
    oai.add_argument("--max-pages", type=int, required=True)
    oai.add_argument("--min-interval", type=float, default=3.0)
    oai.set_defaults(func=cmd_harvest_oai)

    ingest = sub.add_parser("ingest-hf", help="normalize the permissive Hugging Face parquet release")
    ingest.add_argument("--paper", required=True)
    ingest.add_argument("--theorem", required=True)
    ingest.add_argument("--dest", required=True)
    ingest.set_defaults(func=cmd_ingest_hf)

    live = sub.add_parser("fetch-live", help="parse ar5iv HTML and arXiv e-print sources")
    live.add_argument("--hf-dir", required=True)
    live.add_argument("--dest", required=True)
    live.add_argument("--ar5iv-per-category", type=int, default=2)
    live.add_argument("--eprint-per-category", type=int, default=1)
    live.add_argument("--ar5iv-interval", type=float, default=1.0)
    live.add_argument("--eprint-interval", type=float, default=3.0)
    live.set_defaults(func=cmd_fetch_live)

    pack = sub.add_parser("pack", help="dedupe, MSC-shard, and write a size-capped wave")
    pack.add_argument("--universe", required=True)
    pack.add_argument("--hf-dir", required=True)
    pack.add_argument("--live-dir")
    pack.add_argument("--oai-dir", action="append")
    pack.add_argument("--out", required=True)
    pack.add_argument("--max-bytes", type=int, required=True)
    pack.add_argument("--bulk-summary")
    pack.set_defaults(func=cmd_pack)

    verify = sub.add_parser("verify", help="recompute manifest counts from shard bytes")
    verify.add_argument("--data-dir", required=True)
    verify.set_defaults(func=cmd_verify)

    spot = sub.add_parser("spot-check", help="compare stored titles with a fresh arXiv API fetch")
    spot.add_argument("--data-dir", required=True)
    spot.add_argument("--n", type=int, default=8)
    spot.set_defaults(func=cmd_spot_check)

    alex = sub.add_parser("openalex", help="fetch OpenAlex metadata for explicit arXiv ids")
    alex.add_argument("--ids", required=True)
    alex.add_argument("--out")
    alex.add_argument("--min-interval", type=float, default=0.2)
    alex.set_defaults(func=cmd_openalex)

    bulk = sub.add_parser("export-bulk", help="write full JSONL and Parquet shards for an R2 upload")
    bulk.add_argument("--hf-dir", required=True)
    bulk.add_argument("--live-dir")
    bulk.add_argument("--oai-dir", action="append")
    bulk.add_argument("--out", required=True)
    bulk.set_defaults(func=cmd_export_bulk)

    wave = sub.add_parser("wave", help="ingest, fetch live sources, pack, and verify")
    wave.add_argument("--paper", required=True)
    wave.add_argument("--theorem", required=True)
    wave.add_argument("--work-dir", required=True)
    wave.add_argument("--out", required=True)
    wave.add_argument("--max-bytes", type=int, required=True)
    wave.add_argument("--oai-dir", action="append")
    wave.add_argument("--bulk-summary")
    wave.add_argument("--ar5iv-per-category", type=int, default=2)
    wave.add_argument("--eprint-per-category", type=int, default=1)
    wave.add_argument("--ar5iv-interval", type=float, default=1.0)
    wave.add_argument("--eprint-interval", type=float, default=3.0)
    wave.add_argument("--refresh-universe", action="store_true")
    wave.set_defaults(func=cmd_wave)
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        return args.func(args)
    except UsageError as exc:
        _log(str(exc))
        return 2
    except SourceError as exc:
        _log(str(exc))
        return 1
    except KeyboardInterrupt:
        _log("interrupted")
        return 1
    except Exception:
        traceback.print_exc()
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
