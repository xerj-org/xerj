"""Wikipedia mathematics theorems via the MediaWiki API and Wikidata.

Sources, all CC BY-SA 4.0:

* bullet entries on ``List of theorems``, ``List of lemmas``, and
  ``List of conjectures``
* pages in the subcategory tree of ``Category:Mathematical theorems`` whose
  category name or title is one of the six kinds

The intro extract is stored with the page URL and an attribution line.
Wikidata property P3285 (Mathematics Subject Classification ID) is read when
the page has a QID. MathWorld is not fetched.
"""

from __future__ import annotations

import re
import time
from urllib.parse import quote

from ..http import Client, Response
from ..msc import Catalog
from ..records import Entry
from .nlab import kind_from_title

API = "https://en.wikipedia.org/w/api.php"
WIKIDATA = "https://www.wikidata.org/w/api.php"
LISTS = (
    ("list-of-theorems", "List of theorems"),
    ("list-of-lemmas", "List of lemmas"),
    ("list-of-conjectures", "List of conjectures"),
)
ROOT_CATEGORY = "Category:Mathematical theorems"
MSC_PROPERTY = "P3285"

_BULLET = re.compile(r"^\*+\s*(?:'''\s*)?\[\[([^\]|#]+)(?:\|[^\]]*)?\]\]", re.M)


def parse_list_wikitext(wikitext: str) -> list[str]:
    titles: list[str] = []
    seen: set[str] = set()
    for match in _BULLET.finditer(wikitext):
        title = re.sub(r"\s+", " ", match.group(1).replace("_", " ")).strip()
        lowered = title.lower()
        if not title or lowered.startswith("list of ") or lowered.startswith("lists of "):
            continue
        if ":" in title.split(" ", 1)[0]:
            # File:, Category:, Wikipedia:, and other namespace prefixes.
            continue
        if title not in seen:
            seen.add(title)
            titles.append(title)
    return titles


def kind_for(title: str, via: set[str]) -> str | None:
    from_title = kind_from_title(title)
    if from_title:
        return from_title
    if "list-of-lemmas" in via or any("lemma" in item.lower() for item in via):
        return "lemma"
    if "list-of-conjectures" in via or any("conjecture" in item.lower() for item in via):
        return "conjecture"
    if "list-of-theorems" in via or any("theorem" in item.lower() for item in via):
        return "theorem"
    if any("definition" in item.lower() for item in via):
        return "definition"
    if any("corollary" in item.lower() for item in via):
        return "corollary"
    if any("proposition" in item.lower() for item in via):
        return "proposition"
    return None


def parse_categorymembers(payload: dict) -> tuple[list[str], list[str], str | None]:
    members = payload.get("query", {}).get("categorymembers", [])
    pages: list[str] = []
    subcats: list[str] = []
    for member in members:
        title = member.get("title") or ""
        ns = member.get("ns")
        if ns == 14 or title.startswith("Category:"):
            subcats.append(title)
        elif ns in (None, 0) and title and not title.startswith("Category:"):
            pages.append(title)
    cont = payload.get("continue", {}).get("cmcontinue")
    return pages, subcats, cont


def parse_page_props(payload: dict) -> dict[str, dict]:
    """Map canonical title to ``{qid, extract, missing}``."""
    pages = payload.get("query", {}).get("pages", {})
    out: dict[str, dict] = {}
    if isinstance(pages, list):
        values = pages
    else:
        values = list(pages.values())
    for page in values:
        title = page.get("title") or ""
        if not title:
            continue
        qid = ""
        props = page.get("pageprops") or {}
        if isinstance(props, dict):
            qid = props.get("wikibase_item") or ""
        out[title] = {
            "qid": qid if isinstance(qid, str) else "",
            "extract": (page.get("extract") or "").strip(),
            "missing": "missing" in page,
        }
    return out


def msc_codes_from_entity(entity: dict) -> list[str]:
    codes: list[str] = []
    for claim in entity.get("claims", {}).get(MSC_PROPERTY, []):
        value = claim.get("mainsnak", {}).get("datavalue", {}).get("value")
        if isinstance(value, str) and value.strip():
            codes.append(value.strip())
    return codes


def _get_json(client: Client, url: str) -> tuple[Response, dict | None]:
    response = client.get(url, cache=True, accept="application/json")
    # One retry when the API asks us to slow down. The first status is kept
    # on the response the caller records if the retry also fails.
    if response.status in (429, 503) or (
        response.status == 200
        and isinstance(response.json(), dict)
        and response.json().get("error", {}).get("code") == "maxlag"
    ):
        time.sleep(2)
        response = client.get(url, cache=False, accept="application/json")
    payload = response.json()
    if not isinstance(payload, dict):
        payload = None
    return response, payload


def _api_url(base: str, params: dict[str, str]) -> str:
    query = "&".join(f"{key}={quote(value, safe='')}" for key, value in params.items())
    return f"{base}?{query}"


def _chunks(items: list[str], size: int) -> list[list[str]]:
    return [items[i : i + size] for i in range(0, len(items), size)]


def ingest(client: Client, catalog: Catalog, page_cap: int = 20000) -> tuple[list[Entry], dict]:
    attempts: list[dict] = []
    via: dict[str, set[str]] = {}
    list_counts: dict[str, int] = {}
    for list_id, title in LISTS:
        url = _api_url(
            API,
            {
                "action": "parse",
                "page": title,
                "prop": "wikitext",
                "format": "json",
                "formatversion": "2",
            },
        )
        response, payload = _get_json(client, url)
        attempts.append(response.attempt())
        if response.status != 200 or not payload or "parse" not in payload:
            list_counts[list_id] = 0
            continue
        wikitext = payload["parse"].get("wikitext") or ""
        titles = parse_list_wikitext(wikitext)
        list_counts[list_id] = len(titles)
        for item in titles:
            via.setdefault(item, set()).add(list_id)

    category_pages = 0
    subcats_seen = 0
    queue = [ROOT_CATEGORY]
    seen_cats: set[str] = set()
    capped = False
    while queue and len(via) < page_cap:
        category = queue.pop(0)
        if category in seen_cats:
            continue
        seen_cats.add(category)
        subcats_seen += 1
        cont: str | None = None
        while True:
            params = {
                "action": "query",
                "list": "categorymembers",
                "cmtitle": category,
                "cmlimit": "500",
                "cmtype": "page|subcat",
                "format": "json",
                "formatversion": "2",
            }
            if cont:
                params["cmcontinue"] = cont
            response, payload = _get_json(client, _api_url(API, params))
            if len(attempts) < 8:
                attempts.append(response.attempt())
            if response.status != 200 or not payload:
                break
            pages, subcats, cont = parse_categorymembers(payload)
            for page in pages:
                if len(via) >= page_cap:
                    capped = True
                    break
                via.setdefault(page, set()).add(category)
                category_pages += 1
            for sub in subcats:
                if sub not in seen_cats:
                    queue.append(sub)
            if not cont or capped:
                break

    raw_titles = sorted(via)
    selected: list[str] = []
    skipped_kind = 0
    for title in raw_titles:
        if kind_for(title, via[title]) is None:
            skipped_kind += 1
            continue
        selected.append(title)

    props: dict[str, dict] = {}
    prop_errors = 0
    for batch in _chunks(selected, 20):
        params = {
            "action": "query",
            "prop": "extracts|pageprops",
            "ppprop": "wikibase_item",
            "exintro": "1",
            "explaintext": "1",
            "exchars": "480",
            "redirects": "1",
            "titles": "|".join(batch),
            "format": "json",
            "formatversion": "2",
        }
        response, payload = _get_json(client, _api_url(API, params))
        if response.status != 200 or not payload:
            prop_errors += len(batch)
            continue
        props.update(parse_page_props(payload))

    qids = sorted({row["qid"] for row in props.values() if row.get("qid")})
    msc_by_qid: dict[str, list[str]] = {}
    for batch in _chunks(qids, 40):
        params = {
            "action": "wbgetentities",
            "ids": "|".join(batch),
            "props": "claims",
            "format": "json",
        }
        response, payload = _get_json(client, _api_url(WIKIDATA, params))
        if response.status != 200 or not payload:
            continue
        for qid, entity in (payload.get("entities") or {}).items():
            if not isinstance(entity, dict):
                continue
            codes = [code for code in msc_codes_from_entity(entity) if catalog.branch_of(code)]
            if codes:
                msc_by_qid[qid] = codes

    entries: list[Entry] = []
    disambiguation = 0
    missing = 0
    for title in selected:
        row = props.get(title, {})
        if row.get("missing"):
            missing += 1
            continue
        extract = row.get("extract") or ""
        if "may refer to:" in extract.lower():
            disambiguation += 1
            continue
        kind = kind_for(title, via.get(title, set()))
        if kind is None:
            continue
        qid = row.get("qid") or ""
        codes = msc_by_qid.get(qid, [])
        url = "https://en.wikipedia.org/wiki/" + quote(title.replace(" ", "_"), safe="()_,:$&'+@")
        if extract:
            text = extract
            if len(text) > 480:
                text = text[:480].rsplit(" ", 1)[0].rstrip() + "…"
            body = (
                f"{text}\n\n"
                f"Source: {url}\n"
                "Licence: CC-BY-SA-4.0\n"
                "Attribution: Wikipedia contributors"
            )
            policy = "licensed-excerpt"
        else:
            body = (
                f"Wikipedia {kind}. Title: {title}. URL: {url}. "
                "Licence: CC-BY-SA-4.0. Attribution: Wikipedia contributors."
            )
            policy = "locator-only"
        entries.append(
            Entry(
                source="wikipedia",
                source_id=title,
                title=title,
                kind=kind,
                urls=[url],
                wikidata_qid=qid,
                msc_codes=codes,
                msc_method="wikidata" if codes else "",
                body=body,
                body_policy=policy,
                record_licence="CC-BY-SA-4.0",
                attribution="Wikipedia contributors, CC BY-SA 4.0",
            )
        )
    access_outcome = "ok"
    if attempts and all(item.get("http_status") != 200 for item in attempts):
        access_outcome = "blocked"
    return entries, {
        "outcome": access_outcome if not capped else "partial",
        "complete": not capped and access_outcome == "ok",
        "licence": "CC-BY-SA-4.0",
        "licence_note": (
            "Wikipedia text is Creative Commons Attribution-ShareAlike 4.0. "
            "Each licensed excerpt carries the article URL and a Wikipedia "
            "contributors attribution. Wikidata P3285 supplies MSC codes when "
            "present. MathWorld is not requested."
        ),
        "access": {"outcome": access_outcome, "attempts": attempts[:8]},
        "raw_count": len(raw_titles),
        "theorem_like_count": len(entries),
        "list_counts": list_counts,
        "category_root": ROOT_CATEGORY,
        "category_pages_seen": category_pages,
        "categories_visited": len(seen_cats),
        "skipped_not_theorem_like": skipped_kind,
        "skipped_disambiguation": disambiguation,
        "missing_pages": missing,
        "pageprop_errors": prop_errors,
        "qids": len(qids),
        "qids_with_msc": len(msc_by_qid),
        "page_cap_hit": capped,
    }
