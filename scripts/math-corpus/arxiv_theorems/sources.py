"""Fetched sources: arXiv API, OAI-PMH, ar5iv, e-print, OpenAlex, Hugging Face.

Network calls go through :class:`PoliteClient`. A non-200 response is raised
and left for the caller to log. Nothing in this module fabricates a record
when a source is missing.
"""

from __future__ import annotations

import gzip
import json
import re
import tarfile
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from collections import Counter
from io import BytesIO
from pathlib import Path
from typing import Any, Iterator
from xml.etree import ElementTree as ET

from arxiv_theorems.extract import (
    extract_ar5iv_html,
    extract_latex_environments,
    strip_latex_comments,
    subject_classes,
    theorem_aliases,
)
from arxiv_theorems.schema import (
    canonical_arxiv_id,
    license_allowed,
    make_statement,
    math_categories,
    normalize_license,
    ordered_categories,
    parse_categories,
    parse_msc_codes,
    statement_hash,
    version_number,
    year_from_arxiv_id,
)

USER_AGENT = "xerj-math-corpus/0.1 (https://github.com/xerj-org/xerj; theorem-statement research)"
ARXIV_API = "https://export.arxiv.org/api/query"
ARXIV_OAI = "https://oaipmh.arxiv.org/oai"
OAI_NS = "{http://www.openarchives.org/OAI/2.0/}"
AX_NS = "{http://arxiv.org/OAI/arXiv/}"

HF_DATASET = "uw-math-ai/theorem-search-dataset-permissive"
HF_DATASET_URL = "https://huggingface.co/datasets/uw-math-ai/theorem-search-dataset-permissive"
HF_LICENSE = "cc-by-4.0"
HF_PAPER = "https://arxiv.org/abs/2602.05216"


class SourceError(Exception):
    def __init__(self, url: str, status: int, detail: str) -> None:
        super().__init__(f"HTTP {status} for {url}: {detail[:240]}")
        self.url = url
        self.status = status
        self.detail = detail


class PoliteClient:
    def __init__(self, min_interval: float) -> None:
        self.min_interval = min_interval
        self._last = 0.0

    def get(self, url: str, *, timeout: float = 90.0) -> tuple[int, bytes, str]:
        if self._last:
            remaining = self.min_interval - (time.monotonic() - self._last)
            if remaining > 0:
                time.sleep(remaining)
        request = urllib.request.Request(
            url,
            headers={"User-Agent": USER_AGENT, "Accept": "*/*"},
        )
        try:
            with urllib.request.urlopen(request, timeout=timeout) as response:
                body = response.read()
                status = getattr(response, "status", 200)
                final = response.geturl()
        except urllib.error.HTTPError as exc:
            detail = exc.read(400).decode("utf-8", "replace")
            self._last = time.monotonic()
            raise SourceError(url, exc.code, detail) from exc
        self._last = time.monotonic()
        return status, body, final


def fetch_universe(client: PoliteClient | None = None) -> dict[str, Any]:
    """Live ``opensearch:totalResults`` for the math.* universe and the wider wildcard.

    ``cat:math.*`` is the denominator used for coverage. ``cat:math*`` is
    recorded beside it because it is a different, larger query.
    """
    http = client or PoliteClient(3.0)
    queries = {
        "math_dot_star": "cat:math.*",
        "math_star": "cat:math*",
    }
    out: dict[str, Any] = {}
    for key, query in queries.items():
        url = ARXIV_API + "?" + urllib.parse.urlencode(
            {"search_query": query, "start": 0, "max_results": 1}
        )
        _status, body, _final = http.get(url, timeout=60)
        text = body.decode("utf-8", "replace")
        total = re.search(r"<opensearch:totalResults>(\d+)</opensearch:totalResults>", text)
        updated = re.search(r"<updated>([^<]+)</updated>", text)
        if not total:
            raise SourceError(url, 200, "response had no opensearch:totalResults")
        out[key] = {
            "query": query,
            "url": url,
            "total_results": int(total.group(1)),
            "feed_updated": updated.group(1) if updated else None,
            "bytes": len(body),
        }
    return out


def parse_oai_list(xml_bytes: bytes) -> tuple[list[dict[str, Any]], str]:
    """Parse one OAI-PMH ListRecords page. The second value is the resumption token."""
    try:
        root = ET.fromstring(xml_bytes)
    except ET.ParseError as exc:
        raise SourceError("oai", 200, f"XML parse error: {exc}") from exc
    error = root.find(f"{OAI_NS}error")
    if error is not None:
        code = error.attrib.get("code", "")
        if code == "noRecordsMatch":
            return [], ""
        raise SourceError("oai", 200, f"{code} {(error.text or '').strip()}")
    records: list[dict[str, Any]] = []
    for record in root.iter(f"{OAI_NS}record"):
        header = record.find(f"{OAI_NS}header")
        if header is not None and header.attrib.get("status") == "deleted":
            continue
        arxiv = record.find(f".//{AX_NS}arXiv")
        if arxiv is None:
            continue
        def text_of(tag: str) -> str:
            element = arxiv.find(f"{AX_NS}{tag}")
            return (element.text or "").strip() if element is not None and element.text else ""

        arxiv_id = canonical_arxiv_id(text_of("id"))
        if not arxiv_id:
            continue
        categories = parse_categories(text_of("categories"))
        records.append(
            {
                "arxiv_id": arxiv_id,
                "created": text_of("created"),
                "updated": text_of("updated"),
                "title": " ".join(text_of("title").split()),
                "categories": categories,
                "msc_codes": parse_msc_codes(text_of("msc-class")),
                "license": text_of("license"),
            }
        )
    token_el = root.find(f".//{OAI_NS}resumptionToken")
    token = (token_el.text or "").strip() if token_el is not None and token_el.text else ""
    return records, token


def harvest_oai(
    dest: Path,
    *,
    from_date: str | None,
    max_pages: int,
    min_interval: float = 3.0,
    client: PoliteClient | None = None,
) -> dict[str, Any]:
    """Append OAI pages under ``dest``. Safe to resume from ``checkpoint.json`` there.

    Each completed page is its own gzip file, so a killed request does not
    tear a multi-page archive. The resumption token is written only after the
    page file is in place.
    """
    dest.mkdir(parents=True, exist_ok=True)
    checkpoint_path = dest / "checkpoint.json"
    checkpoint: dict[str, Any] = {}
    if checkpoint_path.exists():
        checkpoint = json.loads(checkpoint_path.read_text(encoding="utf-8"))
    if checkpoint.get("complete"):
        return checkpoint
    http = client or PoliteClient(min_interval)
    token = checkpoint.get("resumption_token") or ""
    pages_done = int(checkpoint.get("pages") or 0)
    records_done = int(checkpoint.get("records") or 0)
    while pages_done < max_pages:
        if token:
            params = {"verb": "ListRecords", "resumptionToken": token}
        else:
            params = {"verb": "ListRecords", "metadataPrefix": "arXiv", "set": "math"}
            if from_date:
                params["from"] = from_date
        url = ARXIV_OAI + "?" + urllib.parse.urlencode(params)
        _status, body, _final = http.get(url, timeout=180)
        page_records, next_token = parse_oai_list(body)
        page_path = dest / f"page-{pages_done + 1:05d}.jsonl.gz"
        _write_jsonl_gz(page_path, page_records)
        pages_done += 1
        records_done += len(page_records)
        token = next_token
        checkpoint = {
            "from_date": from_date,
            "pages": pages_done,
            "records": records_done,
            "resumption_token": token,
            "complete": not token,
            "last_page_bytes": len(body),
        }
        _atomic_json(checkpoint_path, checkpoint)
        if not token:
            break
    return checkpoint


def load_oai_index(dest: Path) -> dict[str, dict[str, Any]]:
    """Index harvested pages by arXiv id. A later page wins on ``updated``, then on MSC count."""
    index: dict[str, dict[str, Any]] = {}
    if not dest.exists():
        return index
    for path in sorted(dest.glob("page-*.jsonl.gz")):
        for record in read_jsonl_gz(path):
            arxiv_id = record.get("arxiv_id")
            if not isinstance(arxiv_id, str):
                continue
            current = index.get(arxiv_id)
            if current is None:
                index[arxiv_id] = record
                continue
            current_updated = str(current.get("updated") or "")
            new_updated = str(record.get("updated") or "")
            current_msc = len(current.get("msc_codes") or [])
            new_msc = len(record.get("msc_codes") or [])
            if new_updated > current_updated or (new_updated == current_updated and new_msc > current_msc):
                index[arxiv_id] = record
    return index


def fetch_openalex(arxiv_id: str, client: PoliteClient) -> dict[str, Any]:
    url = "https://api.openalex.org/works/https://arxiv.org/abs/" + urllib.parse.quote(arxiv_id, safe="/")
    _status, body, final = client.get(url, timeout=60)
    payload = json.loads(body.decode("utf-8"))
    ids = payload.get("ids") or {}
    return {
        "arxiv_id": arxiv_id,
        "openalex_id": payload.get("id"),
        "display_name": payload.get("display_name"),
        "publication_year": payload.get("publication_year"),
        "ids_arxiv": ids.get("arxiv") if isinstance(ids, dict) else None,
        "source_url": final,
        "http_status": 200,
    }


def ar5iv_url(arxiv_id: str) -> str:
    return "https://ar5iv.labs.arxiv.org/html/" + urllib.parse.quote(arxiv_id, safe="/")


def eprint_url(arxiv_id: str) -> str:
    return "https://arxiv.org/src/" + urllib.parse.quote(arxiv_id, safe="/")


def abs_url(arxiv_id: str) -> str:
    return "https://arxiv.org/abs/" + urllib.parse.quote(arxiv_id, safe="/")


def fetch_ar5iv_statements(
    arxiv_id: str,
    *,
    paper_title: str,
    year: int,
    categories: list[str],
    msc_codes: list[str],
    client: PoliteClient,
) -> list[dict[str, Any]]:
    url = ar5iv_url(arxiv_id)
    _status, body, final = client.get(url, timeout=90)
    html = body.decode("utf-8", "replace")
    statements = []
    for extracted in extract_ar5iv_html(html):
        digest = statement_hash(arxiv_id, extracted["env_type"], extracted["statement_text"])[:16]
        source_url = final
        html_id = extracted.get("html_id") or ""
        if html_id and "#" not in source_url:
            source_url = f"{source_url}#{html_id}"
        if arxiv_id not in source_url:
            source_url = url if not html_id else f"{url}#{html_id}"
        try:
            statements.append(
                make_statement(
                    statement_id=f"ar5iv:{arxiv_id}:{digest}",
                    arxiv_id=arxiv_id,
                    paper_title=paper_title,
                    year=year,
                    arxiv_categories=categories,
                    msc_codes=msc_codes,
                    env_type=extracted["env_type"],
                    label=extracted.get("label") or "",
                    name=extracted.get("name") or "",
                    statement_text=extracted["statement_text"],
                    source_method="ar5iv-html",
                    source_url=source_url,
                )
            )
        except ValueError:
            continue
    return statements


def iter_tex_members(blob: bytes) -> Iterator[tuple[str, str]]:
    """Yield ``(name, text)`` for TeX members of an arXiv e-print blob."""
    data = blob
    if data[:2] == b"\x1f\x8b":
        data = gzip.decompress(data)
    if len(data) > 80_000_000:
        raise ValueError("e-print decompressed above 80MB")
    if data[:4] == b"PK\x03\x04":
        with zipfile.ZipFile(BytesIO(data)) as archive:
            for info in archive.infolist():
                lower = info.filename.lower()
                if info.is_dir() or not lower.endswith((".tex", ".ltx")):
                    continue
                if info.file_size > 5_000_000:
                    continue
                yield info.filename, archive.read(info).decode("utf-8", "replace")
        return
    buffer = BytesIO(data)
    if tarfile.is_tarfile(buffer):
        buffer.seek(0)
        with tarfile.open(fileobj=buffer, mode="r:*") as archive:
            for member in archive.getmembers():
                lower = member.name.lower()
                if not member.isfile() or not lower.endswith((".tex", ".ltx")):
                    continue
                if member.size > 5_000_000:
                    continue
                extracted = archive.extractfile(member)
                if extracted is None:
                    continue
                yield member.name, extracted.read().decode("utf-8", "replace")
        return
    text = data.decode("utf-8", "replace")
    if "\\begin" in text or "\\documentclass" in text:
        yield "source.tex", text


def fetch_eprint_statements(
    arxiv_id: str,
    *,
    paper_title: str,
    year: int,
    categories: list[str],
    client: PoliteClient,
) -> list[dict[str, Any]]:
    url = eprint_url(arxiv_id)
    _status, body, final = client.get(url, timeout=120)
    members = list(iter_tex_members(body))
    aliases: dict[str, str] = {}
    msc: list[str] = []
    seen_msc: set[str] = set()
    prepared: list[tuple[str, str]] = []
    for name, text in members:
        cleaned = strip_latex_comments(text)
        aliases.update(theorem_aliases(cleaned))
        prepared.append((name, text))
    for _name, text in prepared:
        for code in subject_classes(strip_latex_comments(text)):
            if code not in seen_msc:
                seen_msc.add(code)
                msc.append(code)
    statements: list[dict[str, Any]] = []
    for _name, text in prepared:
        for extracted in extract_latex_environments(text, aliases=aliases):
            digest = statement_hash(arxiv_id, extracted["env_type"], extracted["statement_text"])[:16]
            source_url = final if arxiv_id in final else url
            try:
                statements.append(
                    make_statement(
                        statement_id=f"eprint:{arxiv_id}:{digest}",
                        arxiv_id=arxiv_id,
                        paper_title=paper_title,
                        year=year,
                        arxiv_categories=categories,
                        msc_codes=list(msc),
                        env_type=extracted["env_type"],
                        label=extracted.get("label") or "",
                        name=extracted.get("name") or "",
                        statement_text=extracted["statement_text"],
                        source_method="arxiv-eprint-latex",
                        source_url=source_url,
                    )
                )
            except ValueError:
                continue
    return statements


def ingest_hf_permissive(
    paper_path: Path,
    theorem_path: Path,
    dest_dir: Path,
) -> dict[str, Any]:
    """Normalize the permissive theorem-search parquet into per-category JSONL.

    Requires ``pyarrow``. Papers outside ``math.*`` or outside the allowed
    license set are counted and dropped. Slogan rows are never read.
    """
    import pyarrow.parquet as pq

    dest_dir.mkdir(parents=True, exist_ok=True)
    skipped: Counter[str] = Counter()
    papers: dict[str, dict[str, Any]] = {}
    raw_kept: dict[str, str] = {}
    paper_table = pq.read_table(
        paper_path,
        columns=[
            "paper_id",
            "title",
            "link",
            "primary_category",
            "categories",
            "source",
            "license",
        ],
    )
    for row in paper_table.to_pylist():
        raw_id = row.get("paper_id")
        arxiv_id = canonical_arxiv_id(raw_id if isinstance(raw_id, str) else None)
        if not arxiv_id:
            skipped["not_arxiv_id"] += 1
            continue
        if row.get("source") not in (None, "arXiv"):
            skipped["not_arxiv_source"] += 1
            continue
        if not license_allowed(row.get("license")):
            skipped["license_not_allowed"] += 1
            continue
        categories = ordered_categories(row.get("primary_category"), parse_categories(row.get("categories")))
        if not math_categories(categories):
            skipped["not_math"] += 1
            continue
        year = year_from_arxiv_id(arxiv_id)
        if year is None:
            skipped["year_not_in_id"] += 1
            continue
        title = row.get("title")
        if not isinstance(title, str) or not title.strip():
            skipped["empty_title"] += 1
            continue
        link = row.get("link")
        source_url = link.strip() if isinstance(link, str) and link.strip().startswith(("http://", "https://")) else abs_url(arxiv_id)
        if arxiv_id not in source_url:
            source_url = abs_url(arxiv_id)
        incoming = {
            "arxiv_id": arxiv_id,
            "raw_id": raw_id,
            "paper_title": title,
            "year": year,
            "arxiv_categories": categories,
            "license": normalize_license(row.get("license")),
            "source_url": source_url,
            "version": version_number(raw_id if isinstance(raw_id, str) else None),
        }
        current = papers.get(arxiv_id)
        if current is None or incoming["version"] >= current["version"]:
            if current is not None:
                skipped["older_version_replaced"] += 1
                raw_kept.pop(current["raw_id"], None)
            papers[arxiv_id] = incoming
            raw_kept[str(raw_id)] = arxiv_id
        else:
            skipped["older_version_replaced"] += 1

    handles: dict[str, gzip.GzipFile] = {}
    seen_hash: set[str] = set()
    seen_ids: set[str] = set()
    written = 0
    papers_used: set[str] = set()
    by_method: Counter[str] = Counter()
    try:
        theorem_file = pq.ParquetFile(theorem_path)
        for batch in theorem_file.iter_batches(
            batch_size=50_000,
            columns=["theorem_id", "paper_id", "name", "body", "label", "parsing_method"],
        ):
            columns = batch.to_pydict()
            rows = zip(
                columns["theorem_id"],
                columns["paper_id"],
                columns["name"],
                columns["body"],
                columns["label"],
                columns["parsing_method"],
            )
            for theorem_id, paper_id, name, body, label, method in rows:
                arxiv_id = raw_kept.get(paper_id) if isinstance(paper_id, str) else None
                if not arxiv_id:
                    skipped["theorem_without_kept_paper"] += 1
                    continue
                if method == "manual":
                    skipped["manual_parsing"] += 1
                    continue
                if method not in ("plastex", "tex", "regex"):
                    skipped["unknown_parsing_method"] += 1
                    continue
                from arxiv_theorems.schema import env_from_heading

                env_type, proper_name = env_from_heading(name if isinstance(name, str) else "")
                if env_type is None:
                    skipped["unmapped_env"] += 1
                    continue
                if not isinstance(body, str) or len(body.strip()) < 8:
                    skipped["short_or_empty_body"] += 1
                    continue
                if len(body.strip()) > 100_000:
                    skipped["oversized_body"] += 1
                    continue
                paper = papers[arxiv_id]
                digest = statement_hash(arxiv_id, env_type, body)
                if digest in seen_hash:
                    skipped["duplicate_statement"] += 1
                    continue
                statement_id = f"hf-permissive:{theorem_id}"
                if statement_id in seen_ids:
                    skipped["duplicate_theorem_id"] += 1
                    continue
                try:
                    record = make_statement(
                        statement_id=statement_id,
                        arxiv_id=arxiv_id,
                        paper_title=paper["paper_title"],
                        year=paper["year"],
                        arxiv_categories=paper["arxiv_categories"],
                        msc_codes=[],
                        env_type=env_type,
                        label=label if isinstance(label, str) else "",
                        name=proper_name,
                        statement_text=body,
                        source_method=f"hf-permissive:{method}",
                        source_url=paper["source_url"],
                    )
                except ValueError:
                    skipped["schema_rejected"] += 1
                    continue
                seen_hash.add(digest)
                seen_ids.add(statement_id)
                from arxiv_theorems.schema import diversity_category

                category = diversity_category(record["arxiv_categories"])
                handle = handles.get(category)
                if handle is None:
                    path = dest_dir / f"{category}.jsonl.gz"
                    handle = gzip.open(path, "wt", encoding="utf-8")
                    handles[category] = handle
                handle.write(json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n")
                written += 1
                papers_used.add(arxiv_id)
                by_method[record["source_method"]] += 1
    finally:
        for handle in handles.values():
            handle.close()

    paper_index = dest_dir / "papers.jsonl.gz"
    with gzip.open(paper_index, "wt", encoding="utf-8") as handle:
        for arxiv_id in sorted(papers):
            if arxiv_id not in papers_used:
                continue
            paper = papers[arxiv_id]
            handle.write(
                json.dumps(
                    {
                        "arxiv_id": arxiv_id,
                        "paper_title": " ".join(paper["paper_title"].split()),
                        "year": paper["year"],
                        "arxiv_categories": paper["arxiv_categories"],
                        "license": paper["license"],
                        "source_url": paper["source_url"],
                    },
                    ensure_ascii=False,
                    separators=(",", ":"),
                )
                + "\n"
            )
    stats = {
        "dataset": HF_DATASET,
        "dataset_url": HF_DATASET_URL,
        "dataset_license": HF_LICENSE,
        "paper_url": HF_PAPER,
        "paper_rows": paper_table.num_rows,
        "papers_kept": len(papers),
        "papers_with_statements": len(papers_used),
        "statements": written,
        "by_source_method": dict(by_method),
        "skipped": dict(skipped),
        "slogans": "not read",
    }
    _atomic_json(dest_dir / "stats.json", stats)
    return stats


def load_paper_index(path: Path) -> dict[str, dict[str, Any]]:
    return {row["arxiv_id"]: row for row in read_jsonl_gz(path)}


def select_live_ids(papers: dict[str, dict[str, Any]], per_category: int) -> dict[str, list[str]]:
    """Pick a deterministic spread of ids (first, middle, last, ...) per diversity category."""
    grouped: dict[str, list[str]] = {}
    for arxiv_id, paper in papers.items():
        from arxiv_theorems.schema import diversity_category

        category = diversity_category(paper["arxiv_categories"])
        grouped.setdefault(category, []).append(arxiv_id)
    chosen: dict[str, list[str]] = {}
    for category, ids in grouped.items():
        ordered = sorted(set(ids))
        if not ordered or per_category <= 0:
            continue
        if len(ordered) <= per_category:
            picked = ordered
        else:
            picked = []
            for slot in range(per_category):
                index = round(slot * (len(ordered) - 1) / (per_category - 1)) if per_category > 1 else 0
                candidate = ordered[index]
                if candidate not in picked:
                    picked.append(candidate)
        chosen[category] = picked
    return chosen


def read_jsonl_gz(path: Path) -> Iterator[dict[str, Any]]:
    with gzip.open(path, "rt", encoding="utf-8") as handle:
        for line in handle:
            line = line.strip()
            if line:
                yield json.loads(line)


def _write_jsonl_gz(path: Path, records: list[dict[str, Any]]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_suffix(path.suffix + ".tmp")
    with gzip.open(temporary, "wt", encoding="utf-8") as handle:
        for record in records:
            handle.write(json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n")
    temporary.replace(path)


def _atomic_json(path: Path, payload: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_suffix(path.suffix + ".tmp")
    temporary.write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    temporary.replace(path)
