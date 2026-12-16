"""Build the lean-structural-index pack inputs and query the inverted index.

    python3 -m lean_ast_index assemble \\
        --csv MSC_2020.csv --tex MSC_2020.tex \\
        --manifest manifest.json \\
        --decls /tmp/mathlib-decls.jsonl \\
        --pack-dir ../../tools/packs/lean-structural-index
"""

from __future__ import annotations

import argparse
import json
import shutil
import sys
from datetime import datetime, timezone
from pathlib import Path

from .msc_taxonomy import load_csv, tex_codes
from .pack import PYTHAGORAS, assemble
from .reservoir import load_manifest
from .signatures import lookup


def _now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _load_decls(paths: list[Path]) -> tuple[list[dict], dict]:
    rows = []
    files = []
    for path in paths:
        count = 0
        with path.open(encoding="utf-8") as handle:
            for line in handle:
                line = line.strip()
                if not line:
                    continue
                rows.append(json.loads(line))
                count += 1
        files.append({"path": str(path), "lines": count, "bytes": path.stat().st_size})
    modules = sorted({row.get("module") or "" for row in rows})
    return rows, {
        "files": files,
        "declarations": len(rows),
        "modules": modules,
        "measured_at": _now(),
    }


def cmd_assemble(args: argparse.Namespace) -> int:
    msc_rows, msc_prov = load_csv(args.csv)
    msc_prov["measured_at"] = _now()
    if args.tex:
        found = tex_codes(args.tex)
        csv_codes = {row["code"] for row in msc_rows}
        msc_prov["tex_sha256"] = __import__("hashlib").sha256(args.tex.read_bytes()).hexdigest()
        msc_prov["tex_bytes"] = args.tex.stat().st_size
        msc_prov["tex_unique_codes"] = len(found)
        msc_prov["tex_csv_equal"] = found == csv_codes
        if found != csv_codes:
            only_tex = sorted(found - csv_codes)[:20]
            only_csv = sorted(csv_codes - found)[:20]
            print(
                f"MSC TeX and CSV disagree: tex-only {len(found - csv_codes)} "
                f"csv-only {len(csv_codes - found)}",
                file=sys.stderr,
            )
            print(f"  tex-only sample {only_tex}", file=sys.stderr)
            print(f"  csv-only sample {only_csv}", file=sys.stderr)
            return 1
    reservoir_rows, reservoir_prov = load_manifest(args.manifest)
    reservoir_prov["measured_at"] = _now()
    decl_rows, decl_prov = _load_decls(args.decls)
    if args.toolchain:
        decl_prov["toolchain"] = args.toolchain
    if args.mathlib_rev:
        decl_prov["mathlib_rev"] = args.mathlib_rev
    pack_dir = args.pack_dir
    pack_dir.mkdir(parents=True, exist_ok=True)
    summary = assemble(
        pack_dir,
        msc_rows,
        msc_prov,
        reservoir_rows,
        reservoir_prov,
        decl_rows,
        decl_prov,
    )
    shutil.copyfile(args.csv, pack_dir / "provenance" / "MSC_2020.csv")
    print(
        json.dumps(
            {
                "declarations": summary["declarations"],
                "msc": summary["msc"],
                "reservoir": summary["reservoir"],
                "sources": summary["sources"],
                "pythagoras": summary["pythagoras"]["id"] if summary["pythagoras"] else None,
                "pythagoras_msc": summary["pythagoras"]["msc"] if summary["pythagoras"] else None,
                "pythagoras_head": summary["pythagoras"]["conclusion_head"]
                if summary["pythagoras"]
                else None,
            }
        )
    )
    if summary["pythagoras"] is None:
        print(f"missing {PYTHAGORAS}", file=sys.stderr)
        return 1
    return 0


def cmd_query(args: argparse.Namespace) -> int:
    index = json.loads(args.index.read_text(encoding="utf-8"))
    typeclasses = args.typeclass or []
    hits = lookup(
        index,
        head=args.head,
        typeclasses=typeclasses,
        const_pair_fp=args.const_pair,
    )
    print(json.dumps({"hits": hits, "count": len(hits)}))
    return 0 if hits else 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="lean_ast_index")
    sub = parser.add_subparsers(dest="cmd", required=True)

    assemble_p = sub.add_parser("assemble")
    assemble_p.add_argument("--csv", type=Path, required=True)
    assemble_p.add_argument("--tex", type=Path)
    assemble_p.add_argument("--manifest", type=Path, required=True)
    assemble_p.add_argument("--decls", type=Path, action="append", required=True)
    assemble_p.add_argument("--pack-dir", type=Path, required=True)
    assemble_p.add_argument("--toolchain")
    assemble_p.add_argument("--mathlib-rev")
    assemble_p.set_defaults(func=cmd_assemble)

    query_p = sub.add_parser("query")
    query_p.add_argument("--index", type=Path, required=True)
    query_p.add_argument("--head")
    query_p.add_argument("--typeclass", action="append")
    query_p.add_argument("--const-pair")
    query_p.set_defaults(func=cmd_query)

    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
