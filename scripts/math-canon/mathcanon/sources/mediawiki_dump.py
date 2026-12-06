"""Parsers for a MediaWiki categorymembers JSON payload and an export XML dump.

ProofWiki and the Encyclopedia of Mathematics both speak MediaWiki. The live
adapters try the official API and dump URLs. These parsers run only on a
response that actually came back as JSON or XML. A 403 or 502 produces no
entries.
"""

from __future__ import annotations

import re
import xml.etree.ElementTree as ET
from urllib.parse import urlsplit

from ..http import Client, Response
from ..records import Entry
from .nlab import kind_from_title
from .wikipedia import kind_for, parse_categorymembers


def parse_export_xml(xml_text: str) -> list[dict]:
    """Main-namespace pages from a MediaWiki export. Titles only, no revision text."""
    # Drop the default namespace so tags are ``page`` rather than ``{ns}page``.
    cleaned = re.sub(r"\sxmlns(:\w+)?=\"[^\"]+\"", "", xml_text, count=1)
    try:
        root = ET.fromstring(cleaned)
    except ET.ParseError:
        return []
    pages: list[dict] = []
    for page in root.iter("page"):
        title = (page.findtext("title") or "").strip()
        ns_text = (page.findtext("ns") or "0").strip()
        try:
            ns = int(ns_text)
        except ValueError:
            ns = 0
        if ns != 0 or not title:
            continue
        pages.append({"title": title})
    return pages


def entries_from_titles(source: str, titles: list[str], licence: str, url_prefix: str) -> list[Entry]:
    entries: list[Entry] = []
    for title in titles:
        kind = kind_from_title(title) or kind_for(title, {source})
        if kind is None:
            continue
        url = url_prefix + title.replace(" ", "_")
        entries.append(
            Entry(
                source=source,
                source_id=title,
                title=title,
                kind=kind,
                urls=[url],
                body=(
                    f"{source} {kind}. Title: {title}. URL: {url}. "
                    f"Licence: {licence}."
                ),
                body_policy="locator-only",
                record_licence=licence,
                attribution=f"{source} contributors",
            )
        )
    return entries


def probe(client: Client, attempts_spec: list[tuple[str, str]]) -> tuple[list[Response], dict | None, str | None]:
    """GET each URL. Return responses, the first JSON object, and the first XML body.

    Stops early once a usable JSON categorymembers payload or an XML export is
    in hand. Every request already made is returned so the manifest can quote
    its status.
    """
    responses: list[Response] = []
    payload: dict | None = None
    xml_text: str | None = None
    extra: list[str] = []
    for url, _name in attempts_spec:
        response = client.get(
            url, cache=False, accept="application/json, application/xml, text/xml, */*"
        )
        responses.append(response)
        if response.status != 200:
            continue
        parsed = response.json()
        if isinstance(parsed, dict) and "query" in parsed:
            payload = parsed
            break
        text = response.text()
        head = text.lstrip()[:240].lower()
        if head.startswith("<?xml") or "<mediawiki" in head:
            xml_text = text
            break
        # A rendered wiki page is not a dump. If it names the official API,
        # try that URL once; do not scrape article prose out of the HTML.
        found = re.search(r'href="([^"]*api\.php[^"]*)"', text)
        if found and len(extra) < 2:
            href = found.group(1)
            if href.startswith("//"):
                href = "https:" + href
            elif href.startswith("/"):
                parts = urlsplit(url)
                href = f"{parts.scheme}://{parts.netloc}{href}"
            if "action=" not in href:
                join = "&" if "?" in href else "?"
                href = href + join + "action=query&meta=siteinfo&siprop=general&format=json"
            extra.append(href)
    if payload is None and xml_text is None:
        for url in extra:
            response = client.get(
                url, cache=False, accept="application/json, application/xml, text/xml, */*"
            )
            responses.append(response)
            if response.status != 200:
                continue
            parsed = response.json()
            if isinstance(parsed, dict) and "query" in parsed:
                payload = parsed
                break
    return responses, payload, xml_text


PROOFWIKI_ATTEMPTS = (
    ("https://proofwiki.org/api.php?action=query&meta=siteinfo&siprop=general&format=json", "siteinfo"),
    ("https://proofwiki.org/wiki/Main_Page", "main-page"),
    ("https://proofwiki.org/xmldumps/", "xmldump-index"),
    ("https://proofwiki.org/wiki/Special:Export", "special-export"),
)

EOM_ATTEMPTS = (
    (
        "https://encyclopediaofmath.org/api.php?action=query&meta=siteinfo&siprop=general&format=json",
        "siteinfo",
    ),
    ("https://encyclopediaofmath.org/wiki/Main_Page", "main-page"),
    ("https://www.encyclopediaofmath.org/wiki/Main_Page", "www-main-page"),
    ("http://encyclopediaofmath.org/wiki/Main_Page", "http-main-page"),
    (
        "https://encyclopediaofmath.org/index.php?title=Special:Export&action=submit",
        "special-export",
    ),
)


def ingest_proofwiki(client: Client) -> tuple[list[Entry], dict]:
    return _ingest_mediawiki(
        client,
        source="proofwiki",
        attempts_spec=list(PROOFWIKI_ATTEMPTS),
        url_prefix="https://proofwiki.org/wiki/",
        blocked_note=(
            "ProofWiki did not return a dump or API payload from this host. "
            "No ProofWiki entries were created."
        ),
    )


def ingest_eom(client: Client) -> tuple[list[Entry], dict]:
    return _ingest_mediawiki(
        client,
        source="eom",
        attempts_spec=list(EOM_ATTEMPTS),
        url_prefix="https://encyclopediaofmath.org/wiki/",
        blocked_note=(
            "encyclopediaofmath.org did not return a dump or API payload from "
            "this host. No Encyclopedia of Mathematics entries were created. "
            "Springer book text is not fetched."
        ),
    )


def _ingest_mediawiki(
    client: Client,
    source: str,
    attempts_spec: list[tuple[str, str]],
    url_prefix: str,
    blocked_note: str,
) -> tuple[list[Entry], dict]:
    responses, payload, xml_text = probe(client, attempts_spec)
    attempts = [response.attempt() for response in responses]
    if payload is None and xml_text is None:
        statuses = [item.get("http_status") for item in attempts]
        return [], {
            "outcome": "blocked",
            "licence": None,
            "licence_note": blocked_note,
            "access": {"outcome": "blocked", "attempts": attempts, "statuses": statuses},
            "raw_count": 0,
            "theorem_like_count": 0,
        }
    titles: list[str] = []
    # Do not assume a licence the payload did not state. A Creative Commons URL
    # inside an export body is recorded; a title list with no grant stays
    # unverified. Revision text is never copied onto the entry.
    licence = "unverified-open-dump"
    if payload is not None:
        pages, _sub, _cont = parse_categorymembers(payload)
        titles.extend(pages)
    if xml_text is not None:
        if "creativecommons.org/licenses/by-sa/3.0" in xml_text:
            licence = "CC-BY-SA-3.0"
        elif "creativecommons.org/licenses/by-sa/4.0" in xml_text:
            licence = "CC-BY-SA-4.0"
        elif "creativecommons.org/licenses/by/4.0" in xml_text:
            licence = "CC-BY-4.0"
        for page in parse_export_xml(xml_text):
            titles.append(page["title"])
    # Titles only. The export parser drops revision text on purpose.
    deduped: list[str] = []
    seen: set[str] = set()
    for title in titles:
        if title not in seen:
            seen.add(title)
            deduped.append(title)
    entries = entries_from_titles(source, deduped, licence, url_prefix)
    return entries, {
        "outcome": "ok",
        "licence": licence,
        "licence_note": (
            "Titles came from a MediaWiki payload this process fetched. "
            "Revision text is not stored. The licence string is taken from a "
            "Creative Commons URL in that payload when one is present, otherwise "
            "unverified-open-dump."
        ),
        "access": {"outcome": "ok", "attempts": attempts},
        "raw_count": len(deduped),
        "theorem_like_count": len(entries),
    }
