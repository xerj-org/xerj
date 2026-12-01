#!/usr/bin/env python3
"""Write landing/math/dates.json from Wikidata mainsnak years.

Only P575 (discovery), P571 (inception), and P577 (publication) on the
mainsnak are read. Precision 9 or finer is a year. Precision 8 is a decade
and only chooses a century. Reference dates, qualifiers, and the Mathlib
list `date` field are ignored. An item with none of those claims stays out
of the file, and the map puts that concept in the Undated lane.

    python3 scripts/math-corpus/wikidata_dates.py
"""

from __future__ import annotations

import json
import time
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DATA = ROOT / "landing" / "math" / "data.json"
OUT = ROOT / "landing" / "math" / "dates.json"
PROPS = ("P575", "P571", "P577")
UA = {"User-Agent": "XerjMathDateAudit/1.0 (corpus date enrichment)"}


def qid_of(entry: dict) -> str:
    q = entry.get("wikidata") or ""
    if q.startswith("Q") and q[1:].isdigit():
        return q
    ident = str(entry.get("id") or "")
    if ident.startswith("Q") and ident[1:].isdigit():
        return ident
    return ""


def year_of(value: dict):
    text = value.get("time") or ""
    prec = value.get("precision")
    if not isinstance(prec, int) or prec < 8 or len(text) < 6:
        return None
    sign = -1 if text[0] == "-" else 1
    digits = text[1:5] if text[0] in "+-" else text[:4]
    if not digits.isdigit():
        return None
    year = sign * int(digits)
    if year > 2026 or year < -4000:
        return None
    return year, prec


def choose(claims: dict):
    for prop in PROPS:
        years = []
        for claim in claims.get(prop) or []:
            snak = claim.get("mainsnak") or {}
            if snak.get("snaktype") != "value":
                continue
            val = (snak.get("datavalue") or {}).get("value")
            if isinstance(val, dict):
                parsed = year_of(val)
                if parsed:
                    years.append(parsed)
        if not years:
            continue
        precise = [item for item in years if item[1] >= 9]
        year, prec = min(precise or years)
        return {"year": year, "precision": prec, "property": prop}
    return None


def fetch(qids: list[str]) -> dict:
    found = {}
    for start in range(0, len(qids), 50):
        batch = qids[start:start + 50]
        url = "https://www.wikidata.org/w/api.php?" + urllib.parse.urlencode({
            "action": "wbgetentities", "ids": "|".join(batch),
            "props": "claims", "format": "json",
        })
        payload = None
        for attempt in range(4):
            try:
                req = urllib.request.Request(url, headers=UA)
                with urllib.request.urlopen(req, timeout=60) as response:
                    payload = json.load(response)
                break
            except Exception:
                time.sleep(2 * (attempt + 1))
        if payload is None:
            raise SystemExit(f"wikidata failed at offset {start}")
        entities = payload.get("entities") or {}
        for qid in batch:
            picked = choose((entities.get(qid) or {}).get("claims") or {})
            if picked:
                picked["qid"] = qid
                found[qid] = picked
        time.sleep(0.2)
    return found


def main() -> int:
    document = json.loads(DATA.read_text(encoding="utf-8"))
    by_q: dict[str, list[str]] = {}
    for entry in document["entries"]:
        qid = qid_of(entry)
        if qid:
            by_q.setdefault(qid, []).append(entry["id"])
    remote = fetch(sorted(by_q))
    entries = {}
    for qid, picked in remote.items():
        for ident in by_q[qid]:
            entries[ident] = picked
    OUT.write_text(json.dumps({
        "retrieved": "2026-12-01",
        "source": "Wikidata wbgetentities mainsnak",
        "properties": list(PROPS),
        "rule": (
            "Earliest mainsnak year on P575, else P571, else P577. "
            "Precision 9 or finer is a year. Precision 8 is a decade and only "
            "chooses the century. Reference dates, qualifiers, and the Mathlib "
            "list date are not used."
        ),
        "dated": len(entries),
        "entries_total": len(document["entries"]),
        "entries": entries,
    }, indent=1) + "\n", encoding="utf-8")
    print(f"dated {len(entries)} of {len(document['entries'])} -> {OUT}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
