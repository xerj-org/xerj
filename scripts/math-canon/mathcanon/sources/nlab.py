"""nLab entries whose titles name a theorem, lemma, proposition, corollary,
conjecture, or definition.

The nLab home page says there is currently no consensus on a formal licence.
This adapter stores the page title, the stable URL, the kind implied by the
title, and at most one subject cross-link. It does not store page prose.

``all_pages`` is allowed by nLab's robots.txt (``/nlab/list`` is disallowed;
``/nlab/all_pages`` is not). Show pages are fetched only for the title-matched
subset, and only to read outbound links.
"""

from __future__ import annotations

import html
import re
from concurrent.futures import ThreadPoolExecutor
from urllib.parse import unquote

from ..http import Client
from ..normalize import normalize_title, wiki_title
from ..records import Entry

ALL_PAGES = "https://ncatlab.org/nlab/all_pages"
SHOW = "https://ncatlab.org/nlab/show/"

_HREF = re.compile(r'href="(/nlab/show/[^"]+)"')
_KIND_WORDS = ("corollary", "conjecture", "proposition", "lemma", "theorem", "definition")
_WIKI = re.compile(r"(?:https?:)?//en\.wikipedia\.org/wiki/([^\"#?\s<]+)", re.I)
_QID = re.compile(r"(?:https?:)?//(?:www\.)?wikidata\.org/(?:wiki|entity)/(Q\d+)\b", re.I)


def kind_from_title(title: str) -> str | None:
    low = title.lower()
    found = [(low.rfind(word), word) for word in _KIND_WORDS if word in low]
    found = [(pos, word) for pos, word in found if pos >= 0]
    if not found:
        return None
    return max(found)[1]


def parse_all_pages(page_html: str) -> list[tuple[str, str]]:
    """Return ``(title, show_url)`` for every show-link, de-duplicated."""
    seen: set[str] = set()
    out: list[tuple[str, str]] = []
    for href in _HREF.findall(page_html):
        slug = href.split("/show/", 1)[-1]
        title = unquote(slug.replace("+", " ")).strip()
        if not title or title in seen or title == "HomePage":
            continue
        seen.add(title)
        out.append((title, "https://ncatlab.org" + href))
    return out


def _one_subject(values: list[str]) -> str | None:
    cleaned: list[str] = []
    seen: set[str] = set()
    for value in values:
        text = value.strip()
        if not text or text in seen:
            continue
        seen.add(text)
        cleaned.append(text)
    if len(cleaned) == 1:
        return cleaned[0]
    return None


def cross_links(page_html: str) -> tuple[str, str]:
    """Return ``(wikipedia_title, qid)`` only when the page has exactly one of each.

    A page that links several Wikipedia articles is not claiming each of them
    is the same entry. Those links are ignored rather than used as identity.
    """
    wiki_titles: list[str] = []
    for raw in _WIKI.findall(page_html):
        name = wiki_title(unquote(raw))
        if name and not name.lower().startswith("special:"):
            wiki_titles.append(name)
    qids = [item.upper() for item in _QID.findall(page_html)]
    wiki = _one_subject(wiki_titles) or ""
    qid = _one_subject(qids) or ""
    return wiki, qid


def entry_for(title: str, url: str, wiki: str = "", qid: str = "") -> Entry | None:
    kind = kind_from_title(title)
    if kind is None:
        return None
    # Drop a self-link so the extra title is only useful when it differs.
    extra: list[str] = []
    if wiki and normalize_title(wiki) != normalize_title(title):
        extra.append(wiki)
    show = url
    body = f"nLab {kind}. Title: {title}. URL: {show}"
    return Entry(
        source="nlab",
        source_id=title,
        title=html.unescape(title),
        kind=kind,
        urls=[show],
        wikidata_qid=qid,
        body=body,
        body_policy="locator-only",
        record_licence="nlab-no-formal-licence",
        attribution="nLab contributors; no formal licence stated on the nLab home page",
        extra_titles=extra,
    )


def ingest(client: Client, jobs: int = 4) -> tuple[list[Entry], dict]:
    listing = client.get(ALL_PAGES, cache=True)
    attempts = [listing.attempt()]
    if listing.status != 200:
        return [], {
            "outcome": "blocked",
            "licence": None,
            "licence_note": (
                "nLab's home page says there is no consensus on a formal licence. "
                "No page list was retrieved, so no entries were created."
            ),
            "access": {"outcome": "blocked", "attempts": attempts},
            "raw_count": 0,
            "theorem_like_count": 0,
        }
    pages = parse_all_pages(listing.text())
    matched = [(title, url) for title, url in pages if kind_from_title(title)]
    entries: list[Entry] = []
    fetch_errors = 0
    error_samples: list[str] = []

    def fetch(item: tuple[str, str]) -> Entry | None:
        title, url = item
        response = client.get(url, cache=True)
        wiki, qid = ("", "")
        if response.status == 200:
            wiki, qid = cross_links(response.text())
        else:
            return entry_for(title, url), response
        return entry_for(title, url, wiki, qid), response

    # The list itself is the entry set. Show-page failures still keep the
    # title entry; they are counted, and no prose is substituted.
    workers = max(1, jobs)
    with ThreadPoolExecutor(max_workers=workers) as pool:
        for result in pool.map(fetch, matched):
            entry, response = result
            if entry is None:
                continue
            if response.status != 200:
                fetch_errors += 1
                if len(error_samples) < 8:
                    error_samples.append(
                        f"{response.status} {response.error or ''} {response.url}"
                    )
            entries.append(entry)
    entries.sort(key=lambda entry: entry.title.lower())
    return entries, {
        "outcome": "ok",
        "licence": "nlab-no-formal-licence",
        "licence_note": (
            "The nLab home page says there is currently no consensus on a formal "
            "licence. Entries are titles, stable URLs, and a kind taken from the "
            "title. Page prose is not stored. A show page is read only to notice "
            "a single Wikipedia or Wikidata subject link."
        ),
        "access": {"outcome": "ok", "attempts": attempts},
        "raw_count": len(pages),
        "theorem_like_count": len(entries),
        "show_pages_fetched": len(matched),
        "show_page_errors": fetch_errors,
        "show_page_error_samples": error_samples,
        "robots": "https://ncatlab.org/robots.txt allows /nlab/all_pages and /nlab/show/",
    }

