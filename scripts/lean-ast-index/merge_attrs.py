"""Fill `attrs` on olean records from a source-header scan.

Used after `--no-syntax` so `@[stacks]` / `@[wikidata]` / `@[simp]` still
land on the declaration the kernel named. Does not change kernel fields.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path

from lean_ast_index.scale import scan_lean_file


def index_source(root: Path) -> dict[tuple[str, str], list[str]]:
    found: dict[tuple[str, str], list[str]] = {}
    for path in root.rglob("*.lean"):
        # Skip dependency checkouts, but allow a root that itself lives under
        # a package `.lake` (Mathlib's source is checked out that way).
        rel_parts = path.relative_to(root).parts
        if ".lake" in rel_parts or ".git" in rel_parts:
            continue
        for row in scan_lean_file(path, root):
            if not row["attrs"]:
                continue
            found[(row["module"], row["name"])] = row["attrs"]
    return found


def apply_attrs(jsonl_root: Path, attrs: dict[tuple[str, str], list[str]]) -> dict:
    by_module: dict[str, dict[str, list[str]]] = {}
    for (module, name), names in attrs.items():
        by_module.setdefault(module, {})[name] = names
    updated = 0
    records = 0
    files = 0
    for path in jsonl_root.rglob("*.jsonl"):
        module = ".".join(path.relative_to(jsonl_root).with_suffix("").parts)
        wanted = by_module.get(module)
        if not wanted:
            continue
        files += 1
        lines = path.read_text(encoding="utf-8").splitlines()
        changed = False
        out = []
        for line in lines:
            if not line.strip():
                continue
            rec = json.loads(line)
            records += 1
            found = wanted.get(rec.get("name") or "")
            if found and found != rec.get("attrs"):
                rec["attrs"] = found
                updated += 1
                changed = True
            out.append(json.dumps(rec, ensure_ascii=False))
        if changed:
            path.write_text("\n".join(out) + "\n", encoding="utf-8")
    return {
        "files_touched": files,
        "records_in_those_files": records,
        "attrs_filled": updated,
        "source_attr_decls": len(attrs),
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--jsonl", type=Path, required=True)
    args = parser.parse_args()
    # Index only the Mathlib library tree when the checkout root is passed,
    # so module names keep the `Mathlib.` prefix the kernel uses.
    src = args.source / "Mathlib" if (args.source / "Mathlib").is_dir() else args.source
    attrs = {}
    for path in src.rglob("*.lean"):
        rel_parts = path.relative_to(src).parts
        if ".lake" in rel_parts or ".git" in rel_parts:
            continue
        for row in scan_lean_file(path, args.source if (args.source / "Mathlib").is_dir() else src):
            if row["attrs"]:
                attrs[(row["module"], row["name"])] = row["attrs"]
    stats = apply_attrs(args.jsonl, attrs)
    print(json.dumps(stats))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
