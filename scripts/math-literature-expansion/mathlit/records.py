"""Flat corpus records. Abstracts are never copied onto a record."""

from __future__ import annotations

import hashlib
import re

from .labels import branch_from_msc_code, match_code

_ABSTRACT_KEYS = {"abstract", "abstract_inverted_index", "summary"}


def norm_doi(value: str | None) -> str:
    if not value:
        return ""
    text = value.strip()
    text = re.sub(r"^https?://(?:dx\.)?doi\.org/", "", text, flags=re.IGNORECASE)
    text = text.strip().lower()
    if not text or text in {"none", "null"}:
        return ""
    return "doi:" + text


def norm_arxiv(value: str | None) -> str:
    if not value:
        return ""
    text = value.strip()
    text = re.sub(r"^https?://arxiv\.org/(?:abs|pdf)/", "", text, flags=re.IGNORECASE)
    text = re.sub(r"\.pdf$", "", text, flags=re.IGNORECASE)
    text = re.sub(r"v\d+$", "", text)
    text = text.strip()
    if not text:
        return ""
    return "arxiv:" + text


def assign_msc(
    branches: list[dict],
    *,
    title: str = "",
    names: list[str] | None = None,
    msc_codes: list[str] | None = None,
) -> tuple[str, str]:
    """Pick a branch code without guessing when several codes disagree."""
    found = []
    for code in msc_codes or []:
        branch = branch_from_msc_code(str(code), branches)
        if branch:
            found.append(branch)
    unique = sorted(set(found))
    if len(unique) == 1:
        return unique[0], "wikidata-P3285"
    if len(unique) > 1:
        return "unclassified", "wikidata-P3285-conflict"
    for name in names or []:
        code = match_code(name, branches)
        if code:
            return code, "label-match"
    code = match_code(title, branches) if title else None
    if code:
        return code, "label-match-title"
    return "unclassified", "unclassified"


def _base(**fields) -> dict:
    row = {
        "id": "",
        "title": "",
        "body": "",
        "kind": "",
        "msc": "unclassified",
        "msc_method": "unclassified",
        "origin_names": [],
        "source_urls": [],
        "record_licence": "",
        "attribution": "",
        "provenance": "",
        "publication_year": None,
        "doi": "",
        "arxiv_id": "",
        "wikidata_qid": "",
        "openalex_id": "",
        "cited_by_count": None,
        "concepts": "",
        "aliases": [],
    }
    row.update(fields)
    if not row["record_licence"]:
        raise ValueError("record is missing a licence")
    if not row["id"] or not row["title"] or not row["body"]:
        raise ValueError("record is missing id, title, or body")
    return row


def proofwiki_record(page: dict, branches: list[dict], provenance: str) -> dict:
    statement = (page.get("statement") or "").strip()
    truncated = bool(page.get("statement_truncated"))
    url = page["url"]
    change = "HTML removed"
    if truncated:
        change += ", statement truncated to 480 characters"
    change += ", proofs omitted"
    attribution = (
        "ProofWiki contributors, "
        f"{url}. Licence: CC BY-SA 3.0 "
        "(https://creativecommons.org/licenses/by-sa/3.0/) and the GFDL, "
        "as stated on ProofWiki:Copyrights. "
        f"Changes: {change}. Mirror: {provenance}"
    )
    parts = [page["title"] + "."]
    if statement:
        parts.append(statement)
    parts.append(attribution)
    msc, method = assign_msc(branches, title=page["title"])
    return _base(
        id="proofwiki:" + page["path"],
        title=page["title"],
        body=" ".join(parts),
        kind=page["kind"],
        msc=msc,
        msc_method=method,
        origin_names=["proofwiki"],
        source_urls=[url],
        record_licence="CC-BY-SA-3.0",
        attribution=attribution,
        provenance=provenance,
        aliases=[page["title"]],
    )


def _year_or_none(value) -> int | None:
    if value is None or value is False:
        return None
    try:
        year = int(value)
    except (TypeError, ValueError):
        return None
    if year < -2000 or year > 2100:
        return None
    return year


def openalex_record(work: dict, branches: list[dict], *, api_root: str) -> dict:
    """CC0 metadata only. Abstract fields are dropped if a caller passed them."""
    work = {key: value for key, value in work.items() if key not in _ABSTRACT_KEYS}
    title = re.sub(r"\s+", " ", work.get("display_name") or "").strip()
    openalex = work.get("id") or ""
    match = re.search(r"(W\d+)", openalex)
    wid = match.group(1) if match else ""
    if not wid or not title:
        raise ValueError("openalex work missing id or title")
    doi = norm_doi(work.get("doi") or (work.get("ids") or {}).get("doi"))
    arxiv = norm_arxiv((work.get("ids") or {}).get("arxiv") or "")
    year = _year_or_none(work.get("publication_year"))
    topic = work.get("primary_topic") or {}
    topic_name = topic.get("display_name") or ""
    subfield = ((topic.get("subfield") or {}).get("display_name")) or ""
    field = ((topic.get("field") or {}).get("display_name")) or ""
    concept_bits = []
    for concept in (work.get("concepts") or [])[:8]:
        name = concept.get("display_name") or ""
        if not name:
            continue
        qid = ""
        found = re.search(r"Q\d+", concept.get("wikidata") or "")
        if found:
            qid = found.group(0)
        concept_bits.append(f"{name} ({qid})" if qid else name)
    cited = work.get("cited_by_count")
    try:
        cited = int(cited) if cited is not None else None
    except (TypeError, ValueError):
        cited = None
    msc, method = assign_msc(branches, names=[topic_name, subfield])
    url = openalex if openalex.startswith("http") else f"https://openalex.org/{wid}"
    bits = [title + "."]
    if year is not None:
        bits.append(f"Publication year: {year}.")
    if doi:
        bits.append(f"DOI: {doi}.")
    if arxiv:
        bits.append(f"arXiv: {arxiv}.")
    bits.append(f"OpenAlex: {url}.")
    if cited is not None:
        bits.append(f"Cited by count: {cited}.")
    if topic_name:
        bits.append(f"Primary topic: {topic_name}.")
    if subfield:
        bits.append(f"Subfield: {subfield}.")
    if field:
        bits.append(f"Field: {field}.")
    if concept_bits:
        bits.append("Concepts: " + "; ".join(concept_bits) + ".")
    bits.append(
        "Metadata only (no abstract). OpenAlex describes this API data as CC0 "
        f"({api_root})."
    )
    return _base(
        id="openalex:" + wid,
        title=title,
        body=" ".join(bits),
        kind=work.get("type") or "work",
        msc=msc,
        msc_method=method,
        origin_names=["openalex"],
        source_urls=[url],
        record_licence="CC0-1.0",
        attribution=f"OpenAlex {url}, CC0 metadata, no abstract stored.",
        provenance=api_root,
        publication_year=year,
        doi=doi,
        arxiv_id=arxiv,
        openalex_id=wid,
        cited_by_count=cited,
        concepts="; ".join(concept_bits),
        aliases=[title],
    )


def arxiv_record(entry: dict, branches: list[dict], policy_url: str) -> dict:
    """Bibliographic metadata. The abstract (`summary`) is ignored."""
    entry = {key: value for key, value in entry.items() if key not in _ABSTRACT_KEYS}
    title = re.sub(r"\s+", " ", entry.get("title") or "").strip()
    arxiv = norm_arxiv(entry.get("arxiv_id") or "")
    if not arxiv or not title:
        raise ValueError("arxiv entry missing id or title")
    bare = arxiv.split(":", 1)[1]
    year = _year_or_none(entry.get("published_year"))
    published = entry.get("published") or ""
    categories = entry.get("categories") or []
    primary = entry.get("primary_category") or (categories[0] if categories else "")
    short_name = entry.get("primary_category_name") or ""
    doi = norm_doi(entry.get("doi"))
    msc, method = assign_msc(branches, names=[short_name] if short_name else [])
    url = f"https://arxiv.org/abs/{bare}"
    bits = [title + "."]
    if published:
        bits.append(f"Announced: {published}.")
    if year is not None:
        bits.append(f"Publication year: {year}.")
    if primary:
        named = f"{primary} ({short_name})" if short_name else primary
        bits.append(f"Primary category: {named}.")
    if categories:
        bits.append("Categories: " + ", ".join(categories) + ".")
    if doi:
        bits.append(f"DOI: {doi}.")
    bits.append(f"arXiv: {url}.")
    bits.append(
        "Metadata only (abstract not stored). "
        f"arXiv metadata policy: {policy_url}."
    )
    return _base(
        id=arxiv,
        title=title,
        body=" ".join(bits),
        kind="arxiv-work",
        msc=msc,
        msc_method=method,
        origin_names=["arxiv"],
        source_urls=[url],
        record_licence="arxiv-metadata-reuse-permitted",
        attribution=(
            "arXiv bibliographic metadata. "
            "Metadata harvesting is permitted; full text is not copied. "
            f"{policy_url}"
        ),
        provenance=policy_url,
        publication_year=year,
        doi=doi,
        arxiv_id=arxiv,
        concepts=primary,
        aliases=[title],
    )


def dated_theorem_record(item: dict, branches: list[dict]) -> dict | None:
    """One searchable record for a named theorem that has at least one verified date."""
    dates = [row for row in item.get("dates") or [] if row.get("year") is not None or row.get("time_value")]
    if not dates:
        return None
    title = item["title"]
    qid = item.get("wikidata_qid") or ""
    lines = [title + "."]
    if qid:
        lines.append(f"Wikidata {qid} ({item.get('wikidata_url')}).")
    pub_years = []
    for row in dates:
        bits = [row.get("source") or "", row.get("role") or ""]
        if row.get("year") is not None:
            era = " BCE" if row["year"] < 0 else ""
            bits.append(f"year {abs(row['year'])}{era}")
        bits.append(f"precision {row.get('precision')}")
        if row.get("property"):
            bits.append(row["property"])
        if row.get("date"):
            bits.append(row["date"])
        if row.get("url"):
            bits.append(row["url"])
        lines.append(" ".join(bit for bit in bits if bit) + ".")
        if row.get("source") == "wikidata" and row.get("role") == "publication" and row.get("precision") == "year" and row.get("year") is not None:
            pub_years.append(row["year"])
        if row.get("snippet"):
            licence = row.get("snippet_licence") or ""
            lines.append(f"Snippet ({licence}): {row['snippet']}")
    publication_year = pub_years[0] if len(set(pub_years)) == 1 else None
    msc, method = assign_msc(
        branches,
        title=title,
        msc_codes=item.get("msc_codes") or [],
    )
    urls = []
    if item.get("wikidata_url"):
        urls.append(item["wikidata_url"])
    for row in dates:
        if row.get("url") and row["url"] not in urls:
            urls.append(row["url"])
    # The record mixes CC0 Wikidata facts with CC-BY-SA snippets when those
    # snippets are present. The stricter licence wins on the record.
    licences = {row.get("snippet_licence") for row in dates if row.get("snippet")}
    if "CC-BY-SA-3.0" in licences and "CC-BY-SA-4.0" in licences:
        licence = "CC-BY-SA-3.0"
    elif licences:
        licence = sorted(licences)[0]
    else:
        licence = "CC0-1.0"
    return _base(
        id=(
            "wikidata:" + qid
            if qid
            else "title:" + hashlib.sha256(title.encode("utf-8")).hexdigest()[:16]
        ),
        title=title,
        body=" ".join(lines),
        kind=item.get("kind") or "theorem",
        msc=msc,
        msc_method=method,
        origin_names=["theorem-date"],
        source_urls=urls,
        record_licence=licence,
        attribution=item.get("attribution") or "Dates are copied from the cited source fields or sentences.",
        provenance="theorem-dates",
        publication_year=publication_year,
        wikidata_qid=qid,
        aliases=[title],
    )
