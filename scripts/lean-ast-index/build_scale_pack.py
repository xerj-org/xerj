"""Turn per-module olean JSONL into compact Corpus Hub shards.

Full records stay in the JSONL directory (not git). Compact rows keep the
signature key, head, typeclasses, and constant-pair fingerprint.
"""

from __future__ import annotations

import argparse
import json
from collections import defaultdict
from pathlib import Path

from lean_ast_index.scale import compact_decl, iter_jsonl_tree, write_compact_shards
from lean_ast_index.signatures import build_index


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--jsonl", type=Path, required=True)
    parser.add_argument("--shards", type=Path, required=True)
    parser.add_argument("--index", type=Path, required=True)
    parser.add_argument("--summary", type=Path, required=True)
    parser.add_argument("--package", default="mathlib")
    args = parser.parse_args()
    compact = []
    modules = set()
    kinds = defaultdict(int)
    sorry = 0
    attrs = defaultdict(int)
    for raw in iter_jsonl_tree(args.jsonl):
        raw.setdefault("extract_mode", "olean")
        row = compact_decl(raw, args.package)
        compact.append(row)
        modules.add(row["module"])
        kinds[row["decl_kind"]] += 1
        if row["uses_sorry"] == "flag=yes":
            sorry += 1
        for attr in row["attrs"]:
            attrs[attr] += 1
    shard_stats = write_compact_shards(compact, args.shards)
    index = build_index(compact)
    args.index.parent.mkdir(parents=True, exist_ok=True)
    # Postings only. Full skeletons are not repeated here.
    args.index.write_text(json.dumps(index) + "\n", encoding="utf-8")
    summary = {
        "package": args.package,
        "declarations": len(compact),
        "modules": len(modules),
        "sorry": sorry,
        "kinds": dict(sorted(kinds.items())),
        "attrs": dict(sorted(attrs.items(), key=lambda kv: (-kv[1], kv[0]))[:40]),
        "shards": shard_stats,
        "index_heads": len(index["by_head"]),
        "index_typeclasses": len(index["by_typeclass"]),
        "index_pairs": len(index["by_const_pair"]),
    }
    args.summary.parent.mkdir(parents=True, exist_ok=True)
    args.summary.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(summary))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
