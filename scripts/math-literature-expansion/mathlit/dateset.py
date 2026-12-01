"""Assemble theorem-dates rows from already-parsed source pieces."""

from __future__ import annotations

import re
from urllib.parse import quote

from .years import extract_years

_RESULT_WORD = re.compile(
    r"\b(?:theorems?|lemmas?|conjectures?|corollar(?:y|ies)|propositions?)\b",
    re.IGNORECASE,
)
_IT_DISCOVERED = re.compile(
    r"\b(?:it|this)\s+(?:was\s+)?discovered\b",
    re.IGNORECASE,
)
_TITLE_STOP = {
    "theorem",
    "theorems",
    "lemma",
    "lemmas",
    "conjecture",
    "conjectures",
    "corollary",
    "corollaries",
    "proposition",
    "propositions",
}


def about_the_result(title: str, snippet: str, role: str) -> bool:
    """Discovery years must be about this result, not a nearby object.

    "proved in 1995" is already a result cue. "discovered in 1992" inside a
    sentence about a prime gap is not a date for the conjecture.
    """
    if role != "discovery":
        return True
    text = snippet or ""
    if _RESULT_WORD.search(text) or _IT_DISCOVERED.search(text):
        return True
    for token in re.findall(r"[A-Za-z][A-Za-z'’-]{4,}", title or ""):
        if token.lower() in _TITLE_STOP:
            continue
        if token.lower() in text.lower():
            return True
    return False


def _wiki_url(title: str) -> str:
    return "https://en.wikipedia.org/wiki/" + quote(title.replace(" ", "_"), safe="()_$,:;'")


def _item(title: str, qid: str = "", kind: str = "") -> dict:
    return {
        "title": title,
        "wikidata_qid": qid,
        "wikidata_url": f"https://www.wikidata.org/wiki/{qid}" if qid else "",
        "kind": kind or "theorem",
        "msc_codes": [],
        "dates": [],
        "attribution": (
            "Each date is a Wikidata time statement or a sentence that states the year. "
            "No year was inferred from a century, a citation, or a biography."
        ),
    }


def assemble(entities: list[dict], extracts: dict, planet_hits: list[dict], *, wiki_snippets: bool) -> dict:
    by_qid: dict[str, dict] = {}
    by_title: dict[str, dict] = {}

    def register(item: dict) -> dict:
        qid = item.get("wikidata_qid") or ""
        if qid:
            current = by_qid.get(qid)
            if current is None:
                by_qid[qid] = item
                current = item
            if item.get("title") and not current.get("title"):
                current["title"] = item["title"]
            item = current
        title_key = (item.get("title") or "").casefold()
        if title_key:
            by_title.setdefault(title_key, item)
        return item

    examined = 0
    for row in entities:
        examined += 1
        title = row.get("title") or row.get("sitelink") or ""
        if not title:
            continue
        item = register(_item(title, row.get("qid") or "", row.get("kind") or ""))
        item["msc_codes"] = list(row.get("msc_codes") or [])
        if row.get("kind"):
            item["kind"] = row["kind"]
        for date in row.get("dates") or []:
            copied = dict(date)
            copied["source"] = "wikidata"
            copied["url"] = item["wikidata_url"]
            copied["snippet"] = None
            item["dates"].append(copied)

    for title, info in extracts.items():
        examined += 1
        qid = info.get("qid") or ""
        item = by_qid.get(qid) if qid else None
        if item is None:
            item = by_title.get(title.casefold())
        if item is None:
            item = register(_item(title, qid, ""))
        elif qid and not item.get("wikidata_qid"):
            item["wikidata_qid"] = qid
            item["wikidata_url"] = f"https://www.wikidata.org/wiki/{qid}"
        if not wiki_snippets:
            continue
        for year in extract_years(info.get("extract") or ""):
            if not about_the_result(item.get("title") or title, year.get("snippet") or "", year.get("role") or ""):
                continue
            copied = dict(year)
            copied["source"] = "wikipedia"
            copied["url"] = _wiki_url(title)
            copied["snippet_licence"] = "CC-BY-SA-4.0"
            item["dates"].append(copied)

    for hit in planet_hits:
        title = hit.get("title") or ""
        item = by_title.get(title.casefold())
        if item is None:
            item = register(_item(title, "", ""))
        if not about_the_result(title, hit.get("snippet") or "", hit.get("role") or ""):
            continue
        copied = dict(hit)
        copied["source"] = "planetmath"
        copied["snippet_licence"] = "CC-BY-SA-3.0"
        item["dates"].append(copied)

    records = []
    for item in by_qid.values():
        if _keep(item):
            records.append(_dedupe(item))
    for item in by_title.values():
        if item in by_qid.values():
            continue
        if _keep(item):
            records.append(_dedupe(item))
    records.sort(key=lambda row: (row.get("title") or "", row.get("wikidata_qid") or ""))
    return {"examined": examined, "records": records}


def _keep(item: dict) -> bool:
    return any(row.get("year") is not None or row.get("time_value") for row in item.get("dates") or [])


def _dedupe(item: dict) -> dict:
    seen = set()
    kept = []
    for row in item.get("dates") or []:
        key = (
            row.get("source"),
            row.get("property"),
            row.get("year"),
            row.get("role"),
            row.get("precision"),
            row.get("url"),
            row.get("snippet"),
        )
        if key in seen:
            continue
        seen.add(key)
        kept.append(row)
    item = dict(item)
    item["dates"] = kept
    return item
