#!/usr/bin/env python3
"""Answer "is X in Lean, under what name?" from the committed records.

    python3 scripts/math-corpus/lookup.py "Pythagorean theorem"
    python3 scripts/math-corpus/lookup.py Q11518
    python3 scripts/math-corpus/lookup.py irrational_sqrt_two
    python3 scripts/math-corpus/lookup.py --gaps

Prints matching concepts and their formalization_status. No network, no node.
The same records are landing/math/data.json and the math-formalization pack.
"""

from __future__ import annotations

import json
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
DATA = ROOT / "landing" / "math" / "data.json"


def haystack(entry: dict) -> str:
    parts = [
        entry.get("title") or "",
        entry.get("wikidata") or "",
        entry.get("wikidata_key") or "",
        entry.get("id") or "",
        entry.get("summary") or "",
    ]
    parts.extend(entry.get("names") or [])
    parts.extend(entry.get("lean_declarations") or [])
    parts.extend(entry.get("statement_declarations") or [])
    parts.extend(item.get("page") or "" for item in entry.get("wikipedia") or [])
    return "\n".join(parts).casefold()


def search(entries: list[dict], query: str, limit: int = 20) -> list[dict]:
    needle = " ".join(query.split()).casefold()
    if not needle:
        return []
    return [entry for entry in entries if needle in haystack(entry)][:limit]


def format_entry(entry: dict) -> str:
    decls = entry.get("lean_declarations") or []
    statements = entry.get("statement_declarations") or []
    lines = [
        f"{entry['title']}",
        f"  id: {entry['id']}",
        f"  formalization_status: {entry['formalization_status']}",
        f"  kind: {entry['kind']}",
    ]
    if entry.get("wikidata"):
        lines.append(f"  wikidata: {entry['wikidata']}")
    if decls:
        lines.append("  lean_declarations: " + ", ".join(decls))
    if statements:
        lines.append("  statement_declarations: " + ", ".join(statements))
    if entry.get("msc"):
        lines.append("  msc: " + ", ".join(entry["msc"]))
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    if not argv or argv[0] in ("-h", "--help"):
        print(__doc__.strip())
        return 2 if not argv else 0
    if not DATA.is_file():
        print("error: landing/math/data.json is missing; run scripts/math-corpus/refresh.py",
              file=sys.stderr)
        return 1
    document = json.loads(DATA.read_text(encoding="utf-8"))
    if argv == ["--gaps"]:
        gaps = [
            entry for entry in document["entries"]
            if entry.get("formalization_status") in ("missing", "statement-only")
        ]
        gaps.sort(key=lambda entry: (entry.get("formalization_status") or "", entry.get("title") or "", entry.get("id") or ""))
        print(f"{len(gaps)} open (missing or statement-only)")
        for entry in gaps:
            print(f"{entry.get('formalization_status')}\t{entry.get('id')}\t{entry.get('title')}")
        return 0
    found = search(document["entries"], " ".join(argv))
    if not found:
        print("no matching entry")
        return 0
    print(f"{len(found)} match(es)")
    print("\n".join(format_entry(entry) for entry in found))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
