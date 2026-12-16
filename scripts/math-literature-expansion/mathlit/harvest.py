"""Network and archive harvests.

Raw responses stay in the cache directory. This module returns structured
rows; it does not write the git pack.
"""

from __future__ import annotations

import json
import re
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

from .labels import parse_fem_readme
from .proofwiki import harvest_zim
from .years import extract_years, years_from_properties

UA = "xerj-math-literature-expansion/1.0 (+https://github.com/xerj-org/xerj; math literature catalog)"

ARXIV_POLICY = "https://info.arxiv.org/help/oa/metadataPolicy.html"
OPENALEX_ROOT = "https://api.openalex.org/"
ZIM_URL = "https://download.kiwix.org/zim/other/proofwiki_en_all_nopic_2026-01.zim"
FEM_README = "https://raw.githubusercontent.com/planetmath/fem2016/master/README.md"
FEM_LICENSE = "https://raw.githubusercontent.com/planetmath/fem2016/master/LICENSE"


class Fetch:
    def __init__(self, url, status, final_url, headers, body, error):
        self.url = url
        self.status = status
        self.final_url = final_url
        self.headers = headers or {}
        self.body = body or b""
        self.error = error

    def text(self, limit: int | None = None) -> str:
        raw = self.body if limit is None else self.body[:limit]
        return raw.decode("utf-8", "replace")


def fetch(url: str, *, timeout: int = 40, data: bytes | None = None, headers: dict | None = None, max_bytes: int | None = None) -> Fetch:
    hdrs = {"User-Agent": UA, "Accept": "*/*"}
    if headers:
        hdrs.update(headers)
    request = urllib.request.Request(url, data=data, headers=hdrs)
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            body = response.read() if max_bytes is None else response.read(max_bytes)
            return Fetch(url, response.status, response.geturl(), dict(response.headers), body, None)
    except urllib.error.HTTPError as exc:
        body = exc.read(max_bytes or 4000) if exc.fp else b""
        return Fetch(url, exc.code, url, dict(exc.headers or {}), body, str(exc))
    except Exception as exc:  # network failure, not a fabricated status
        return Fetch(url, None, url, {}, b"", f"{type(exc).__name__}: {exc}")


def _json(fetch_result: Fetch):
    if fetch_result.status != 200 or not fetch_result.body:
        return None
    try:
        return json.loads(fetch_result.body.decode("utf-8"))
    except json.JSONDecodeError:
        return None


def strip_html(html: str) -> str:
    text = re.sub(r"(?is)<script[\s\S]*?</script>", " ", html)
    text = re.sub(r"(?is)<style[\s\S]*?</style>", " ", text)
    text = re.sub(r"(?s)<[^>]+>", " ", text)
    return re.sub(r"\s+", " ", text).strip()


def decide_eom(observations: dict) -> dict:
    """Encyclopedia of Mathematics is not ingested from a mixed-copyright dump."""
    reasons = []
    api = observations.get("api_status")
    main = observations.get("main_status")
    if api != 200:
        reasons.append(f"encyclopediaofmath.org api status {api}")
    if main != 200:
        reasons.append(f"encyclopediaofmath.org main status {main}")
    if not observations.get("kiwix_zim"):
        reasons.append("no Encyclopedia of Mathematics ZIM in the Kiwix /zim/other listing that was fetched")
    ia_subject = observations.get("ia_subject") or ""
    if "unknowncopyright" in ia_subject:
        reasons.append(
            "Internet Archive item "
            f"{observations.get('ia_identifier')} subject includes unknowncopyright"
        )
    if observations.get("springer_notice"):
        reasons.append("wayback copy of the site distinguishes Springer-copyrighted original articles from later CC BY-SA edits")
    reasons.append("article text was not stored")
    return {
        "ingested_records": 0,
        "article_text_stored": False,
        "reasons": reasons,
    }


def probe_sources() -> dict:
    """Record HTTP status for the mirrors this run actually requested."""
    observations: dict = {"checked": []}

    def note(name: str, result: Fetch, keep: int = 0):
        entry = {
            "name": name,
            "url": result.url,
            "status": result.status,
            "final_url": result.final_url,
            "error": result.error,
            "content_type": result.headers.get("Content-Type") or result.headers.get("content-type"),
        }
        if keep and result.body:
            entry["body_prefix"] = result.text(keep)
        observations["checked"].append(entry)
        return result

    api = note("proofwiki-api", fetch(
        "https://proofwiki.org/w/api.php?action=query&meta=siteinfo&siprop=general|rightsinfo&format=json",
        timeout=25,
    ))
    observations["proofwiki_api_status"] = api.status
    page = note("proofwiki-copyrights", fetch("https://proofwiki.org/wiki/ProofWiki:Copyrights", timeout=25, max_bytes=20000))
    observations["proofwiki_copyrights_status"] = page.status
    if page.status == 200:
        text = strip_html(page.text())
        match = re.search(r".{0,80}CC-by-SA 3\.0.{0,120}", text)
        observations["proofwiki_copyrights_excerpt"] = match.group(0) if match else ""

    eom_api = note("eom-api", fetch(
        "https://encyclopediaofmath.org/api.php?action=query&meta=siteinfo&siprop=general&format=json",
        timeout=25,
    ))
    eom_main = note("eom-main", fetch("https://encyclopediaofmath.org/wiki/Main_Page", timeout=25))
    observations["api_status"] = eom_api.status
    observations["main_status"] = eom_main.status

    listing = note("kiwix-zim-other", fetch("https://download.kiwix.org/zim/other/", timeout=40))
    names = []
    if listing.status == 200:
        names = re.findall(r'href="([^"]*proofwiki[^"]*\.zim)"', listing.text(), flags=re.I)
        eom_zims = re.findall(r'href="([^"]*(?:encyclopediaofmath|encyclopedia-of-math)[^"]*\.zim)"', listing.text(), flags=re.I)
        observations["kiwix_proofwiki_zims"] = names
        observations["kiwix_zim"] = eom_zims
    else:
        observations["kiwix_proofwiki_zims"] = []
        observations["kiwix_zim"] = []

    hf = note("hf-proofwiki", fetch("https://huggingface.co/api/datasets/vilm/MathPile-ProofWiki", timeout=25))
    payload = _json(hf)
    observations["hf_mathpile"] = {
        "status": hf.status,
        "gated": None if not payload else payload.get("gated"),
        "license": None if not payload else payload.get("license"),
        "id": None if not payload else payload.get("id"),
    }
    hf_search = note("hf-eom-search", fetch(
        "https://huggingface.co/api/datasets?search=encyclopedia%20of%20mathematics&limit=5",
        timeout=25,
    ))
    observations["hf_eom_search_status"] = hf_search.status
    observations["hf_eom_search_count"] = len(_json(hf_search) or []) if hf_search.status == 200 else None

    gh = note("github-proofwiki-repos", fetch(
        "https://api.github.com/search/repositories?q=proofwiki+in:name&per_page=5",
        timeout=25,
    ))
    gh_json = _json(gh) or {}
    observations["github_proofwiki_repos"] = [
        {"full_name": item.get("full_name"), "license": (item.get("license") or {}).get("spdx_id")}
        for item in gh_json.get("items") or []
    ]

    ia = note("ia-eom", fetch("https://archive.org/metadata/wiki-encyclopediaofmath.org-20240113", timeout=40))
    ia_json = _json(ia) or {}
    meta = ia_json.get("metadata") or {}
    observations["ia_status"] = ia.status
    observations["ia_identifier"] = meta.get("identifier")
    subject = meta.get("subject")
    if isinstance(subject, list):
        subject = "; ".join(subject)
    observations["ia_subject"] = subject or ""
    observations["ia_files"] = [
        {"name": item.get("name"), "size": item.get("size"), "format": item.get("format")}
        for item in (ia_json.get("files") or [])
    ]

    cdx_url = (
        "https://web.archive.org/cdx/search/cdx?url=encyclopediaofmath.org/wiki/"
        "Encyclopedia_of_Mathematics:License_Notice&output=json&fl=timestamp,statuscode,original"
        "&filter=statuscode:200&limit=1"
    )
    cdx = note("wayback-cdx-eom-license", fetch(cdx_url, timeout=40))
    observations["wayback_license_url"] = None
    observations["wayback_license_excerpt"] = ""
    rows = _json(cdx)
    if cdx.status == 200 and isinstance(rows, list) and len(rows) > 1:
        timestamp, _status, original = rows[1][:3]
        snap = f"https://web.archive.org/web/{timestamp}id_/{original}"
        page = note("wayback-eom-license", fetch(snap, timeout=40, max_bytes=80000))
        observations["wayback_license_url"] = page.final_url if page.status == 200 else snap
        if page.status == 200:
            text = strip_html(page.text())
            match = re.search(r".{0,160}(?:Springer|CC-BY-SA|Creative Commons).{0,220}", text)
            observations["wayback_license_excerpt"] = match.group(0) if match else ""

    main_cdx = (
        "https://web.archive.org/cdx/search/cdx?url=encyclopediaofmath.org/wiki/Main_Page"
        "&output=json&fl=timestamp,statuscode,original&filter=statuscode:200&limit=1"
    )
    main_rows = _json(note("wayback-cdx-eom-main", fetch(main_cdx, timeout=40)))
    observations["springer_notice"] = ""
    if isinstance(main_rows, list) and len(main_rows) > 1:
        timestamp, _status, original = main_rows[1][:3]
        snap = f"https://web.archive.org/web/{timestamp}id_/{original}"
        page = note("wayback-eom-main", fetch(snap, timeout=40, max_bytes=80000))
        if page.status == 200:
            text = strip_html(page.text())
            match = re.search(r".{0,80}remain copyrighted.{0,220}", text, flags=re.I)
            if not match:
                match = re.search(r".{0,80}Springer.{0,180}", text)
            observations["springer_notice"] = match.group(0) if match else ""
            observations["wayback_main_url"] = page.final_url

    issue = note("openzim-eom-issue", fetch(
        "https://api.github.com/repos/openzim/zim-requests/issues/964/comments?per_page=100",
        timeout=25,
    ))
    observations["openzim_no_archive_quote"] = ""
    comments = _json(issue)
    if isinstance(comments, list):
        for comment in comments:
            body = comment.get("body") or ""
            if "no archive of the encyclopedia" in body.lower():
                observations["openzim_no_archive_quote"] = body.strip().split("\n")[0][:400]
                observations["openzim_comment_url"] = comment.get("html_url")
                break

    alex = note("openalex-root", fetch(OPENALEX_ROOT, timeout=25))
    observations["openalex_root_status"] = alex.status
    observations["openalex_cc0_sentence"] = ""
    if alex.status == 200:
        match = re.search(r".{0,160}\(CC0\)\.", alex.text())
        observations["openalex_cc0_sentence"] = match.group(0) if match else ""

    policy = note("arxiv-metadata-policy", fetch(ARXIV_POLICY, timeout=25))
    observations["arxiv_policy_status"] = policy.status
    observations["arxiv_policy_text"] = ""
    if policy.status == 200:
        text = strip_html(policy.text())
        match = re.search(r"Metadata harvesting from arXiv\.org is permitted.{0,220}", text)
        observations["arxiv_policy_text"] = match.group(0) if match else ""

    observations["eom_decision"] = decide_eom(observations)
    return observations


def load_branches(cache: Path) -> tuple[list[dict], dict]:
    readme = fetch(FEM_README, timeout=30)
    licence = fetch(FEM_LICENSE, timeout=30, max_bytes=600)
    info = {
        "readme_status": readme.status,
        "readme_url": FEM_README,
        "license_status": licence.status,
        "license_url": FEM_LICENSE,
        "license_prefix": licence.text(180) if licence.status == 200 else "",
        "cc_by_sa_3": licence.status == 200 and "Attribution-ShareAlike 3.0" in licence.text(400),
    }
    branches = parse_fem_readme(readme.text()) if readme.status == 200 else []
    info["branches"] = len(branches)
    (cache / "fem2016-branches.json").write_text(
        json.dumps({"info": info, "branches": branches}, indent=2),
        encoding="utf-8",
    )
    return branches, info


def harvest_proofwiki(cache: Path) -> dict:
    path = cache / "proofwiki_en_all_nopic_2026-01.zim"
    if not path.exists():
        result = fetch(ZIM_URL, timeout=180)
        if result.status != 200 or not result.body:
            return {"error": f"zim download status {result.status}", "records": []}
        path.write_bytes(result.body)
    harvested = harvest_zim(path, zim_url=ZIM_URL)
    # Drop the page bodies from the summary that gets returned; records stay.
    return harvested


def _openalex_pages(cache: Path, query_name: str, filter_expr: str, max_pages: int) -> dict:
    """Top-cited works until the free budget is low or the filter is exhausted.

    Cursor pagination answered HTTP 401 on the second page with no API key
    (verified 2026-12-01). Numbered pages answered 200, so this uses `page`.
    """
    out_path = cache / f"openalex-{query_name}.jsonl"
    page_no = 1
    pages = 0
    count = None
    works = []
    costs = []
    stopped = None
    relaxed = False
    while pages < max_pages:
        url = (
            "https://api.openalex.org/works?filter="
            + urllib.parse.quote(filter_expr, safe=":,/|")
            + "&sort=cited_by_count:desc&per_page=100&page="
            + str(page_no)
            + "&select=id,display_name,publication_year,doi,ids,primary_topic,concepts,cited_by_count,type"
            + "&mailto=math-literature-expansion@users.noreply.github.com"
        )
        result = fetch(url, timeout=40)
        remaining = result.headers.get("X-RateLimit-Remaining-USD") or result.headers.get("x-ratelimit-remaining-usd")
        cost = result.headers.get("X-RateLimit-Cost-USD") or result.headers.get("x-ratelimit-cost-usd")
        if cost:
            costs.append(cost)
        if result.status != 200:
            if result.status == 400 and not relaxed and ",type:" in filter_expr:
                filter_expr = filter_expr.split(",type:")[0]
                relaxed = True
                stopped = "retried without type filter after HTTP 400"
                continue
            stopped = f"status {result.status} {result.error}"
            break
        payload = _json(result) or {}
        meta = payload.get("meta") or {}
        if count is None:
            count = meta.get("count")
        batch = payload.get("results") or []
        for work in batch:
            work.pop("abstract", None)
            work.pop("abstract_inverted_index", None)
            works.append(work)
        pages += 1
        page_no += 1
        if not batch or len(batch) < 100:
            stopped = "exhausted"
            break
        try:
            if remaining is not None and float(remaining) < 0.004:
                stopped = f"budget remaining USD {remaining}"
                break
        except ValueError:
            pass
    with out_path.open("w", encoding="utf-8") as handle:
        for work in works:
            handle.write(json.dumps(work, ensure_ascii=False))
            handle.write("\n")
    return {
        "query": query_name,
        "filter": filter_expr,
        "reported_count": count,
        "fetched": len(works),
        "pages": pages,
        "costs": costs,
        "stopped": stopped,
        "pagination": "page",
        "type_filter_relaxed": relaxed,
        "works": works,
    }


def harvest_openalex(cache: Path, cc0_sentence: str) -> dict:
    if "CC0" not in (cc0_sentence or ""):
        return {
            "skipped": True,
            "reason": "OpenAlex root response did not contain a CC0 sentence; no works stored",
            "works": [],
        }
    # Article and preprint only. The free keyless budget is about $0.10/day
    # on this IP and each page costs about $0.001, so the slice is the
    # top-cited part of each filter, not the whole result set.
    jobs = [
        ("theorem", "primary_topic.field.id:fields/26,display_name.search:theorem,type:article|preprint", 55),
        ("conjecture", "primary_topic.field.id:fields/26,display_name.search:conjecture,type:article|preprint", 15),
        ("lemma", "primary_topic.field.id:fields/26,display_name.search:lemma,type:article|preprint", 12),
    ]
    parts = []
    works = []
    seen = set()
    for name, filt, pages in jobs:
        part = _openalex_pages(cache, name, filt, pages)
        slim = {key: part[key] for key in part if key != "works"}
        parts.append(slim)
        for work in part["works"]:
            wid = work.get("id")
            if wid in seen:
                continue
            seen.add(wid)
            works.append(work)
        # Stop spending the shared budget once a call says it is gone.
        if part.get("stopped") and "budget" in (part.get("stopped") or ""):
            break
    return {"skipped": False, "queries": parts, "works": works, "unique": len(works)}


def parse_category_taxonomy(html: str) -> list[dict]:
    rows = []
    for code, name in re.findall(r"<h4>\s*(math\.[A-Z]{2})\s*<span>\(([^<]+)\)</span>", html):
        rows.append({"code": code, "name": name.strip()})
    return rows


def parse_arxiv_atom(xml_text: str) -> tuple[int | None, list[dict]]:
    import xml.etree.ElementTree as ET

    ns = {
        "a": "http://www.w3.org/2005/Atom",
        "arxiv": "http://arxiv.org/schemas/atom",
        "o": "http://a9.com/-/spec/opensearch/1.1/",
    }
    root = ET.fromstring(xml_text)
    total_text = root.findtext("o:totalResults", default="", namespaces=ns)
    total = int(total_text) if total_text.isdigit() else None
    entries = []
    for entry in root.findall("a:entry", ns):
        arxiv_id = (entry.findtext("a:id", default="", namespaces=ns) or "").strip()
        title = entry.findtext("a:title", default="", namespaces=ns) or ""
        published = entry.findtext("a:published", default="", namespaces=ns) or ""
        updated = entry.findtext("a:updated", default="", namespaces=ns) or ""
        primary = entry.find("arxiv:primary_category", ns)
        primary_term = primary.attrib.get("term") if primary is not None else ""
        categories = [node.attrib.get("term", "") for node in entry.findall("a:category", ns)]
        doi = entry.findtext("arxiv:doi", default="", namespaces=ns) or ""
        year = None
        match = re.match(r"^(\d{4})-", published)
        if match:
            year = int(match.group(1))
        entries.append(
            {
                "arxiv_id": arxiv_id,
                "title": title,
                "published": published,
                "published_year": year,
                "updated": updated,
                "primary_category": primary_term,
                "categories": [item for item in categories if item],
                "doi": doi,
            }
        )
    return total, entries


def harvest_arxiv(cache: Path, policy_text: str) -> dict:
    if "permitted" not in (policy_text or "").lower():
        return {
            "skipped": True,
            "reason": "arXiv metadata policy page did not state that harvesting is permitted",
            "entries": [],
        }
    taxonomy = fetch("https://arxiv.org/category_taxonomy", timeout=40)
    categories = parse_category_taxonomy(taxonomy.text()) if taxonomy.status == 200 else []
    names = {row["code"]: row["name"] for row in categories}
    (cache / "arxiv-categories.json").write_text(
        json.dumps(
            {"status": taxonomy.status, "url": "https://arxiv.org/category_taxonomy", "categories": categories},
            indent=2,
        ),
        encoding="utf-8",
    )
    if not categories:
        return {"skipped": True, "reason": f"category taxonomy status {taxonomy.status}", "entries": []}
    progress_path = cache / "arxiv-progress.json"
    progress = json.loads(progress_path.read_text()) if progress_path.exists() else {"done": []}
    done = set(progress.get("done") or [])
    by_id: dict[str, dict] = {}
    jsonl = cache / "arxiv-entries.jsonl"
    if jsonl.exists():
        for line in jsonl.read_text(encoding="utf-8").splitlines():
            if not line.strip():
                continue
            row = json.loads(line)
            by_id[row["arxiv_id"]] = row
    queries = []
    for row in categories:
        for word in ("theorem", "conjecture"):
            queries.append((row["code"], word))
    errors = []
    for code, word in queries:
        key = f"{code}|{word}"
        if key in done:
            continue
        start = 0
        total = None
        fetched = 0
        while True:
            url = (
                "https://export.arxiv.org/api/query?search_query="
                + urllib.parse.quote(f"ti:{word} AND cat:{code}")
                + f"&start={start}&max_results=200"
            )
            result = fetch(url, timeout=60)
            time.sleep(3)
            if result.status != 200:
                errors.append({"query": key, "start": start, "status": result.status, "error": result.error})
                break
            try:
                page_total, entries = parse_arxiv_atom(result.text())
            except Exception as exc:
                errors.append({"query": key, "start": start, "status": result.status, "error": f"parse {exc}"})
                break
            if total is None:
                total = page_total
            if not entries:
                break
            for entry in entries:
                # The updated timestamp is a later version, not the announcement year.
                entry.pop("updated", None)
                entry["primary_category_name"] = names.get(entry.get("primary_category") or "", "")
                entry["query"] = key
                by_id[entry["arxiv_id"]] = entry
            fetched += len(entries)
            start += len(entries)
            if total is not None and start >= total:
                break
            if len(entries) < 200:
                break
        done.add(key)
        print(f"arxiv {key} fetched_running={len(by_id)} errors={len(errors)}", flush=True)
        progress["done"] = sorted(done)
        progress_path.write_text(json.dumps(progress), encoding="utf-8")
        with jsonl.open("w", encoding="utf-8") as handle:
            for entry in by_id.values():
                handle.write(json.dumps(entry, ensure_ascii=False))
                handle.write("\n")
    return {
        "skipped": False,
        "categories": len(categories),
        "entries": list(by_id.values()),
        "unique": len(by_id),
        "errors": errors,
        "queries_done": len(done),
    }


_DATE_PROPS = ("P575", "P571", "P577", "P585", "P3285", "P31")
_KIND = {
    "Q65943": "theorem",
    "Q319141": "conjecture",
    "Q207505": "lemma",
    "Q1343870": "corollary",
}


def _sparql(query: str) -> Fetch:
    data = urllib.parse.urlencode({"query": query}).encode()
    return fetch(
        "https://query.wikidata.org/sparql",
        data=data,
        timeout=90,
        headers={
            "Accept": "application/sparql-results+json",
            "Content-Type": "application/x-www-form-urlencoded",
        },
    )


def harvest_wikidata_ids(cache: Path) -> dict:
    classes = ["Q65943", "Q319141", "Q207505", "Q1343870"]
    found: dict[str, set[str]] = {}
    errors = []
    for qid in classes:
        offset = 0
        while offset <= 20000:
            query = f"SELECT ?item WHERE {{ ?item wdt:P31 wd:{qid} . }} LIMIT 2000 OFFSET {offset}"
            result = None
            for _attempt in range(3):
                result = _sparql(query)
                if result.status == 200:
                    break
                time.sleep(5)
            if result is None or result.status != 200:
                errors.append({"class": qid, "offset": offset, "status": None if result is None else result.status})
                break
            payload = _json(result) or {}
            bindings = ((payload.get("results") or {}).get("bindings")) or []
            ids = []
            for binding in bindings:
                uri = ((binding.get("item") or {}).get("value")) or ""
                match = re.search(r"(Q\d+)$", uri)
                if match:
                    ids.append(match.group(1))
                    found.setdefault(match.group(1), set()).add(qid)
            if len(bindings) < 2000:
                break
            offset += 2000
    (cache / "wikidata-ids.json").write_text(
        json.dumps({qid: sorted(classes_) for qid, classes_ in found.items()}),
        encoding="utf-8",
    )
    return {"ids": found, "errors": errors, "count": len(found)}


def _entity_batch(ids: list[str]) -> dict:
    url = (
        "https://www.wikidata.org/w/api.php?action=wbgetentities&ids="
        + "|".join(ids)
        + "&props=labels|claims|sitelinks&languages=en&sitefilter=enwiki&format=json"
    )
    result = fetch(url, timeout=60)
    payload = _json(result) if result.status == 200 else None
    return payload or {}


def _string_claims(entity: dict, prop: str) -> list[str]:
    values = []
    for claim in (entity.get("claims") or {}).get(prop) or []:
        snak = claim.get("mainsnak") or {}
        if snak.get("snaktype") != "value":
            continue
        value = (snak.get("datavalue") or {}).get("value")
        if isinstance(value, str) and value.strip():
            values.append(value.strip())
    return values


def harvest_entities(cache: Path, id_map: dict[str, set[str]]) -> dict:
    ids = sorted(id_map)
    errors = []
    rows = []
    for offset in range(0, len(ids), 40):
        batch = ids[offset : offset + 40]
        payload = _entity_batch(batch)
        got = (payload.get("entities") or {}) if payload else {}
        if not got:
            errors.append({"offset": offset, "ids": len(batch)})
            time.sleep(1)
            continue
        for qid, entity in got.items():
            row = _row_from_entity(qid, entity)
            if row is not None:
                rows.append(row)
        time.sleep(0.2)
    (cache / "wikidata-entities.json").write_text(json.dumps({"errors": errors, "count": len(rows)}), encoding="utf-8")
    (cache / "wikidata-entities-rows.json").write_text(json.dumps(rows), encoding="utf-8")
    return {"rows": rows, "errors": errors}


def _row_from_entity(qid: str, entity: dict) -> dict | None:
    if entity.get("missing"):
        return None
    label = ((entity.get("labels") or {}).get("en") or {}).get("value") or ""
    sitelink = ((entity.get("sitelinks") or {}).get("enwiki") or {}).get("title") or ""
    claims = {prop: (entity.get("claims") or {}).get(prop) or [] for prop in _DATE_PROPS}
    dates = years_from_properties(claims)
    classes = []
    for claim in claims.get("P31") or []:
        snak = claim.get("mainsnak") or {}
        value = (snak.get("datavalue") or {}).get("value") or {}
        if isinstance(value, dict) and value.get("id"):
            classes.append(value["id"])
    kinds = [_KIND[item] for item in classes if item in _KIND]
    return {
        "qid": qid,
        "title": label,
        "sitelink": sitelink,
        "classes": classes,
        "kind": kinds[0] if len(kinds) == 1 else ("multiple" if len(kinds) > 1 else ""),
        "msc_codes": _string_claims(entity, "P3285"),
        "dates": dates,
    }


def wikipedia_snippets_allowed(text: str, url: str) -> bool:
    """True when Wikipedia's rightsinfo points at CC BY-SA.

    The live text is "Creative Commons Attribution-Share Alike 4.0" (with a
    space in "Share Alike") and the URL contains ``by-sa/4.0``.
    """
    blob = f"{text} {url}".lower()
    return (
        "by-sa" in blob
        or "share alike" in blob
        or "sharealike" in blob
        or "attribution-sharealike" in blob
    )


def _wiki_api(params: dict) -> Fetch:
    params = {"format": "json", "maxlag": "5", **params}
    url = "https://en.wikipedia.org/w/api.php?" + urllib.parse.urlencode(params)
    return fetch(url, timeout=40)


def harvest_wikipedia(cache: Path, titles: list[str]) -> dict:
    cached = cache / "wikipedia-extracts-full.json"
    if cached.exists():
        return json.loads(cached.read_text(encoding="utf-8"))
    result = _harvest_wikipedia(cache, titles)
    # The extract text is what the dater reads. Keep it so a later assembly
    # does not have to hit the API again.
    cached.write_text(json.dumps(result), encoding="utf-8")
    return result


def _harvest_wikipedia(cache: Path, titles: list[str]) -> dict:
    rights = _wiki_api({"action": "query", "meta": "siteinfo", "siprop": "rightsinfo"})
    rights_json = _json(rights) or {}
    rightsinfo = ((rights_json.get("query") or {}).get("rightsinfo")) or {}
    rights_text = rightsinfo.get("text") or ""
    rights_url = rightsinfo.get("url") or ""
    allow_snippets = wikipedia_snippets_allowed(rights_text, rights_url)
    unique = []
    seen = set()
    for title in titles:
        if title and title not in seen:
            seen.add(title)
            unique.append(title)
    extracts = {}
    errors = []
    for offset in range(0, len(unique), 20):
        batch = unique[offset : offset + 20]
        result = _wiki_api(
            {
                "action": "query",
                "prop": "extracts|pageprops",
                "exintro": "1",
                "explaintext": "1",
                "redirects": "1",
                "ppprop": "wikibase_item",
                "titles": "|".join(batch),
            }
        )
        payload = _json(result) if result.status == 200 else None
        if not payload:
            errors.append({"offset": offset, "status": result.status})
            time.sleep(0.5)
            continue
        pages = ((payload.get("query") or {}).get("pages")) or {}
        for page in pages.values():
            title = page.get("title") or ""
            qid = ((page.get("pageprops") or {}).get("wikibase_item")) or ""
            extract = page.get("extract") or ""
            extracts[title] = {"title": title, "qid": qid, "extract": extract if allow_snippets else ""}
        time.sleep(0.1)
    (cache / "wikipedia-extracts.json").write_text(
        json.dumps(
            {
                "rights": rightsinfo,
                "allow_snippets": allow_snippets,
                "titles": len(unique),
                "extracts": len(extracts),
                "errors": errors,
            }
        ),
        encoding="utf-8",
    )
    return {
        "rightsinfo": rightsinfo,
        "rights_text": rights_text,
        "rights_url": rights_url,
        "allow_snippets": allow_snippets,
        "extracts": extracts,
        "errors": errors,
    }


def _category_pages(root: str, depth: int = 2) -> tuple[list[str], list[str]]:
    pages: list[str] = []
    seen_cats = set()
    missing = []

    def walk(title: str, level: int):
        if title in seen_cats or level > depth:
            return
        seen_cats.add(title)
        cont = {}
        found_any = False
        while True:
            params = {
                "action": "query",
                "list": "categorymembers",
                "cmtitle": title,
                "cmlimit": "500",
                "cmtype": "page|subcat",
                **cont,
            }
            result = _wiki_api(params)
            payload = _json(result) if result.status == 200 else None
            if not payload:
                missing.append({"category": title, "status": result.status})
                return
            members = ((payload.get("query") or {}).get("categorymembers")) or []
            if members:
                found_any = True
            for member in members:
                name = member.get("title") or ""
                if name.startswith("Category:"):
                    if re.search(r"theorem|lemma|conjecture|corollary", name, re.I):
                        walk(name, level + 1)
                else:
                    pages.append(name)
            token = ((payload.get("continue") or {}).get("cmcontinue"))
            if not token:
                break
            cont = {"cmcontinue": token}
            time.sleep(0.05)
        if not found_any and level == 0:
            missing.append({"category": title, "status": "empty"})

    walk(root, 0)
    return pages, missing


def _list_links(title: str) -> tuple[list[str], dict]:
    pages = []
    cont = {}
    info = {"title": title, "status": None}
    while True:
        result = _wiki_api(
            {
                "action": "query",
                "prop": "links",
                "titles": title,
                "plnamespace": "0",
                "pllimit": "500",
                **cont,
            }
        )
        info["status"] = result.status
        payload = _json(result) if result.status == 200 else None
        if not payload:
            info["error"] = result.error
            break
        pages_obj = ((payload.get("query") or {}).get("pages")) or {}
        for page in pages_obj.values():
            if page.get("missing") is not None:
                info["missing"] = True
            for link in page.get("links") or []:
                name = link.get("title") or ""
                if name and not name.startswith("List of"):
                    pages.append(name)
        token = ((payload.get("continue") or {}).get("plcontinue"))
        if not token:
            break
        cont = {"plcontinue": token}
        time.sleep(0.05)
    info["links"] = len(pages)
    return pages, info


def planetmath_slug(title: str) -> str:
    text = title.lower().replace("’", "").replace("'", "")
    return re.sub(r"[^a-z0-9]+", "", text)


def harvest_planetmath(cache: Path, titles: list[str], licence_ok: bool) -> dict:
    cached = cache / "planetmath-hits.json"
    if cached.exists():
        return json.loads(cached.read_text(encoding="utf-8"))
    result = _harvest_planetmath(cache, titles, licence_ok)
    cached.write_text(json.dumps(result), encoding="utf-8")
    return result


def _harvest_planetmath(cache: Path, titles: list[str], licence_ok: bool) -> dict:
    if not licence_ok:
        return {
            "skipped": True,
            "reason": "planetmath/fem2016 LICENSE did not read as CC BY-SA 3.0",
            "hits": [],
        }
    hits = []
    checked = 0
    http_200 = 0
    refused = 0
    errors = 0
    seen = set()
    for title in titles:
        slug = planetmath_slug(title)
        if len(slug) < 8 or slug in seen:
            continue
        seen.add(slug)
        if checked >= 2500:
            break
        checked += 1
        result = fetch(f"https://planetmath.org/{slug}", timeout=20, max_bytes=60000)
        if result.status != 200:
            if result.status is None:
                errors += 1
                if errors >= 12:
                    break
            continue
        html = result.text()
        if re.search(r"all rights reserved", html, re.I) and "creativecommons.org" not in html.lower():
            refused += 1
            continue
        http_200 += 1
        lead = strip_html(html)[:1800]
        for row in extract_years(lead):
            row = dict(row)
            row["source"] = "planetmath"
            row["url"] = result.final_url
            row["snippet_licence"] = "CC-BY-SA-3.0"
            row["title"] = title
            hits.append(row)
        time.sleep(0.05)
    return {
        "skipped": False,
        "checked": checked,
        "http_200": http_200,
        "refused_rights": refused,
        "errors": errors,
        "dated_sentences": len(hits),
        "hits": hits,
        "truncated": checked >= 2500,
    }
