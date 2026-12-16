"""Parse the official MSC 2020 CSV from msc2020.org.

The file is tab-separated and Windows-1252. Codes have four shapes, all
five characters:

- ``NN-XX`` top-level branch
- ``NNXxx`` three-digit branch
- ``NNXdd`` five-digit class
- ``NN-dd`` hyphen class (``-00``, ``-01``, ``-08``, …)
"""

from __future__ import annotations

import csv
import hashlib
import re
from pathlib import Path

CODE_RE = re.compile(r"\b\d{2}(?:-\d{2}|-[A-Z]{2}|[A-Z]\d{2}|[A-Z]xx)\b")


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def classify(code: str) -> tuple[str, str | None]:
    """Return ``(level, parent_code)``. Parent is None for a top-level branch."""
    if re.fullmatch(r"\d{2}-XX", code):
        return "top", None
    if re.fullmatch(r"\d{2}-\d{2}", code):
        return "hyphen", code[:2] + "-XX"
    if re.fullmatch(r"\d{2}[A-Z]xx", code):
        return "three", code[:2] + "-XX"
    if re.fullmatch(r"\d{2}[A-Z]\d{2}", code):
        return "five", code[:3] + "xx"
    raise ValueError(f"unrecognised MSC code {code!r}")


def load_csv(path: Path) -> tuple[list[dict], dict]:
    raw = path.read_bytes()
    text = raw.decode("cp1252")
    rows = list(csv.DictReader(text.splitlines(), delimiter="\t"))
    if not rows:
        raise SystemExit(f"{path}: no MSC rows")
    missing = [name for name in ("code", "text", "description") if name not in rows[0]]
    if missing:
        raise SystemExit(f"{path}: missing columns {missing}")
    records = []
    seen: set[str] = set()
    for row in rows:
        code = row["code"].strip()
        level, parent = classify(code)
        if code in seen:
            raise SystemExit(f"{path}: duplicate code {code}")
        seen.add(code)
        records.append(
            {
                "code": code,
                "level": level,
                "parent": parent,
                "top": code[:2],
                "text": row["text"],
                "description": row["description"],
            }
        )
    records.sort(key=lambda rec: rec["code"])
    by_level: dict[str, int] = {}
    for rec in records:
        by_level[rec["level"]] = by_level.get(rec["level"], 0) + 1
    parents = {rec["code"] for rec in records}
    missing_parents = sorted(
        {rec["parent"] for rec in records if rec["parent"] and rec["parent"] not in parents}
    )
    provenance = {
        "source_url": "https://msc2020.org/MSC_2020.csv",
        "licence": "CC-BY-NC-SA-4.0",
        "encoding": "cp1252",
        "sha256": hashlib.sha256(raw).hexdigest(),
        "bytes": len(raw),
        "rows": len(records),
        "by_level": by_level,
        "top_level": by_level.get("top", 0),
        "missing_parents": missing_parents,
    }
    return records, provenance


def tex_codes(path: Path) -> set[str]:
    text = path.read_text(encoding="utf-8")
    return set(CODE_RE.findall(text))
