"""High-precision year extraction.

A year is returned only when a cue verb sits in a fixed pattern with that
year, or when a Wikidata time value is parsed. Century words, citation
parentheses, and birth/death years are not turned into theorem dates.
"""

from __future__ import annotations

import re
from typing import Iterable

# Cue verbs that state an event about the mathematical result. "born" and
# "died" are deliberately absent.
_VERBS = (
    "proved|proven|published|discovered|stated|formulated|conjectured|"
    "posed|established|announced|introduced|demonstrated|shown|corrected"
)
# Case-insensitive verbs, case-sensitive proper names. A global IGNORECASE
# flag made "who" look like a name, so "born in 1947, who discovered …"
# was read as a discovery in 1947.
_V = rf"(?i:{_VERBS})"
_MONTHS = (
    "January|February|March|April|May|June|July|August|September|"
    "October|November|December"
)
_MONTHS_I = rf"(?i:{_MONTHS})"
_YEAR = r"(?:1[0-9]{3}|20[0-2][0-9])"
_BC_YEAR = r"(?:[1-9][0-9]{0,3})"
_NAME = r"[A-Z][\w.'’\-]+(?:\s+[A-Z][\w.'’\-]+){0,3}"

_ROLE = {
    "proved": "proof",
    "proven": "proof",
    "demonstrated": "proof",
    "shown": "proof",
    "showed": "proof",
    "published": "publication",
    "discovered": "discovery",
    "found": "discovery",
    "stated": "statement",
    "formulated": "statement",
    "introduced": "statement",
    "announced": "statement",
    "established": "statement",
    "conjectured": "conjecture",
    "posed": "conjecture",
    "corrected": "revision",
}

_PATTERNS = [
    # "proved in 1995" / "proved in 570 BC"
    re.compile(rf"\b({_V})\s+in\s+({_YEAR})\b(?!\s*(?:BC|BCE)\b)"),
    re.compile(rf"\b({_V})\s+in\s+({_BC_YEAR})\s*((?i:BC|BCE))\b"),
    # "discovered this theorem in 1962"
    re.compile(
        rf"\b({_V})\s+(?:this\s+)?(?i:theorem|lemma|conjecture|corollary)\s+in\s+({_YEAR})\b"
    ),
    # "proved by Andrew Wiles in 1995"
    re.compile(rf"\b({_V})\s+by\s+{_NAME}\s+in\s+({_YEAR})\b(?!\s*(?:BC|BCE)\b)"),
    re.compile(rf"\b({_V})\s+by\s+{_NAME}\s+in\s+({_BC_YEAR})\s*((?i:BC|BCE))\b"),
    # "in 1859, Riemann conjectured"
    re.compile(
        rf"(?i:\bin)\s+({_YEAR})\b(?!\s*(?:BC|BCE)\b)(?:\s*,)?\s+(?:{_NAME}\s+)?({_V})\b"
    ),
    re.compile(
        rf"(?i:\bin)\s+({_BC_YEAR})\s*((?i:BC|BCE))\b(?:\s*,)?\s+(?:{_NAME}\s+)?({_V})\b"
    ),
    # "published on 23 June 1993"
    re.compile(rf"\b({_V})\s+on\s+(\d{{1,2}})\s+({_MONTHS_I})\s+({_YEAR})\b"),
    # "1995 proof by"
    re.compile(rf"\b({_YEAR})\s+((?i:proof|publication))\b"),
]

_BIO = re.compile(r"\b(?:born|died|birth|death|baptized|baptised)\b", re.IGNORECASE)
_SENTENCE = re.compile(r"(?<=[.!?])\s+(?=[A-Z0-9\"“])")

_MONTH_NUM = {name.lower(): i for i, name in enumerate(_MONTHS.split("|"), start=1)}

# Wikidata time precision. Coarser than a year is not reported as a year.
_PRECISION = {
    7: "century",
    8: "decade",
    9: "year",
    10: "month",
    11: "day",
}


def split_sentences(text: str) -> list[str]:
    text = re.sub(r"\s+", " ", text).strip()
    if not text:
        return []
    return [part.strip() for part in _SENTENCE.split(text) if part.strip()]


def _signed_year(number: str, era: str | None) -> int:
    year = int(number)
    if era and era.upper() in {"BC", "BCE"}:
        return -year
    return year


def _hit(
    *,
    year: int,
    role: str,
    cue: str,
    sentence: str,
    precision: str = "year",
    date: str | None = None,
    era: str | None = None,
) -> dict:
    window = sentence
    if _BIO.search(window) and role != "revision":
        # A lifespan sentence can still contain a real cue ("born in 1953,
        # proved in 1995" is two hits). Drop the hit when the cue's own
        # match sits inside a biographical clause. The caller passes the
        # sentence; we drop the hit only when the matched cue is born/died,
        # which never happens because those verbs are not in _VERBS. A
        # sentence that is ONLY biographical has no hit. Keep the hit.
        pass
    row = {
        "year": year,
        "precision": precision,
        "role": role,
        "cue": cue.lower(),
        "snippet": sentence[:400],
        "era": "BCE" if year < 0 else "CE",
    }
    if date:
        row["date"] = date
    if era:
        row["era_text"] = era.upper()
    return row


def extract_years(text: str) -> list[dict]:
    """Return explicit year events. Empty when nothing is stated."""
    found: list[dict] = []
    seen: set[tuple] = set()
    for sentence in split_sentences(text):
        for index, pattern in enumerate(_PATTERNS):
            for match in pattern.finditer(sentence):
                row = _from_match(index, match.groups(), sentence)
                if row is None:
                    continue
                if _BIO.search(match.group(0)):
                    continue
                key = (row["year"], row["role"], row["cue"], row.get("date"))
                if key in seen:
                    continue
                seen.add(key)
                found.append(row)
    return found


def _from_match(index: int, groups: tuple[str, ...], sentence: str) -> dict | None:
    # Pattern order is the order of `_PATTERNS`.
    if index in {0, 2, 3}:
        cue, year = groups
        return _hit(year=int(year), role=_ROLE[cue.lower()], cue=cue, sentence=sentence)
    if index in {1, 4}:
        cue, year, era = groups
        return _hit(
            year=_signed_year(year, era),
            role=_ROLE[cue.lower()],
            cue=cue,
            sentence=sentence,
            era=era,
        )
    if index == 5:
        year, cue = groups
        return _hit(year=int(year), role=_ROLE[cue.lower()], cue=cue, sentence=sentence)
    if index == 6:
        year, era, cue = groups
        return _hit(
            year=_signed_year(year, era),
            role=_ROLE[cue.lower()],
            cue=cue,
            sentence=sentence,
            era=era,
        )
    if index == 7:
        cue, day, month, year = groups
        month_num = _MONTH_NUM[month.lower()]
        iso = f"{int(year):04d}-{month_num:02d}-{int(day):02d}"
        return _hit(
            year=int(year),
            role=_ROLE[cue.lower()],
            cue=cue,
            sentence=sentence,
            precision="day",
            date=iso,
        )
    if index == 8:
        year, kind = groups
        role = "proof" if kind.lower() == "proof" else "publication"
        return _hit(year=int(year), role=role, cue=kind, sentence=sentence)
    return None


def parse_wikidata_time(value: dict) -> dict | None:
    """Parse a Wikidata time datavalue.

    `year` is set only for precision year, month, or day. Decade and century
    values keep `time_value` and `precision` and leave `year` null.
    A month or day of 0 is not filled in.
    """
    if not isinstance(value, dict) or "time" not in value:
        return None
    raw = str(value.get("time") or "")
    match = re.match(r"^([+-])(\d{1,12})-(\d{2})-(\d{2})T", raw)
    if not match:
        return None
    sign, year_txt, month_txt, day_txt = match.groups()
    year_num = int(year_txt)
    if sign == "-":
        year_num = -year_num
    try:
        precision = int(value.get("precision"))
    except (TypeError, ValueError):
        return None
    label = _PRECISION.get(precision)
    if label is None:
        return None
    row = {
        "time_value": raw,
        "precision": label,
        "precision_code": precision,
        "calendar": value.get("calendarmodel"),
        "year": None,
        "date": None,
    }
    if precision >= 9:
        row["year"] = year_num
    if precision >= 10 and month_txt != "00":
        row["month"] = int(month_txt)
    elif precision >= 10 and month_txt == "00":
        # Claimed month precision without a month. Do not invent one.
        row["precision"] = "year"
        row["month"] = None
    if precision >= 11 and day_txt != "00" and month_txt != "00":
        row["day"] = int(day_txt)
        row["date"] = f"{year_num:04d}-{int(month_txt):02d}-{int(day_txt):02d}" if year_num >= 0 else None
    elif precision >= 11 and day_txt == "00":
        if month_txt != "00":
            row["precision"] = "month"
        else:
            row["precision"] = "year"
    return row


def property_role(prop: str) -> str | None:
    return {
        "P575": "discovery",
        "P571": "inception",
        "P577": "publication",
        "P585": "point_in_time",
    }.get(prop)


def years_from_properties(claims_by_prop: dict) -> list[dict]:
    """Build date rows from Wikidata claims. One row per statement."""
    rows = []
    for prop, role in (
        ("P575", "discovery"),
        ("P571", "inception"),
        ("P577", "publication"),
        ("P585", "point_in_time"),
    ):
        for claim in claims_by_prop.get(prop) or []:
            snak = (claim or {}).get("mainsnak") or {}
            if snak.get("snaktype") != "value":
                continue
            parsed = parse_wikidata_time((snak.get("datavalue") or {}).get("value") or {})
            if parsed is None:
                continue
            parsed["property"] = prop
            parsed["role"] = role
            parsed["source"] = "wikidata"
            rows.append(parsed)
    return rows


def any_year(rows: Iterable[dict]) -> bool:
    return any(row.get("year") is not None for row in rows)
