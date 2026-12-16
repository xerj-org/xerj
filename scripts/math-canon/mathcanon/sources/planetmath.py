"""PlanetMath Free Encyclopedia of Mathematics (GitHub ``planetmath`` org).

The fem2016 collection is one repository per MSC branch. Each article is a
``.tex`` file whose preamble is ``\\pmtype``, ``\\pmtitle``, ``\\pmcanonicalname``,
``\\pmsynonym`` and ``\\pmclassification``. The licence file in each repository
checked out for this pipeline is Creative Commons Attribution-ShareAlike 3.0.

The statement kept on a record is the body of the first theorem-like
environment, not the following remarks. ``\\pmrelated`` is not an identity.
"""

from __future__ import annotations

import re
import subprocess
from pathlib import Path

from ..msc import Catalog
from ..records import Entry

WANTED = {
    "theorem": "theorem",
    "lemma": "lemma",
    "proposition": "proposition",
    "corollary": "corollary",
    "conjecture": "conjecture",
    "definition": "definition",
}

_END_META = re.compile(r"\\endmetadata\b", re.I)
_FIELD = {
    "type": re.compile(r"\\pmtype\{([^}]*)\}"),
    "title": re.compile(r"\\pmtitle\{([^}]*)\}"),
    "canonical": re.compile(r"\\pmcanonicalname\{([^}]*)\}"),
    "author": re.compile(r"\\pmauthor\{([^}]*)\}"),
}
_SYNONYM = re.compile(r"\\pmsynonym\{([^}]*)\}")
_MSC = re.compile(r"\\pmclassification\{msc\}\{([^}]*)\}")
_BEGIN = re.compile(
    r"\\begin\{(thm\*|theorem\*?|lemma\*?|proposition\*?|corollary\*?|conjecture\*?|definition\*?)\}",
    re.I,
)
_CMD = re.compile(r"\\(?:textbf|emph|mathrm|textit|operatorname)\{([^{}]*)\}")
_MATHBB = re.compile(r"\\mathbb\{([^{}]*)\}")
_COMMENT = re.compile(r"(?<!\\)%.*")


def licence_ok(text: str) -> bool:
    return "Attribution-ShareAlike 3.0" in text


def _statement_from_body(body: str) -> str:
    begin = _BEGIN.search(body)
    if not begin:
        return ""
    name = begin.group(1)
    end = re.search(r"\\end\{" + re.escape(name) + r"\}", body[begin.end() :], re.I)
    if not end:
        return ""
    inner = body[begin.end() : begin.end() + end.start()]
    inner = re.sub(r"^\s*\[[^\]]*\]", "", inner)
    return _clean_statement(inner)


def _clean_statement(raw: str) -> str:
    text = _COMMENT.sub("", raw)
    text = _CMD.sub(r"\1", text)
    text = _MATHBB.sub(r"\1", text)
    text = text.replace("\\\\", " ")
    text = re.sub(r"\\[a-zA-Z]+\*?", " ", text)
    text = text.replace("{", " ").replace("}", " ")
    text = re.sub(r"\s+", " ", text).strip()
    if len(text) > 900:
        text = text[:900].rsplit(" ", 1)[0].rstrip() + "…"
    return text


def parse_tex(text: str, relpath: str, repo: str, catalog: Catalog) -> tuple[dict | None, str | None]:
    """Return ``(article, skip_reason)``.

    ``article`` is a small dict. ``theorem_like`` is false when ``\\pmtype``
    is present but not one of the six kinds. ``skip_reason`` is set when the
    file is not a PlanetMath article.
    """
    meta_end = _END_META.search(text)
    meta = text[: meta_end.start()] if meta_end else text[:8000]
    body = text[meta_end.end() :] if meta_end else ""
    pmtype = ""
    type_match = _FIELD["type"].search(meta)
    if type_match:
        pmtype = type_match.group(1).strip()
    title_match = _FIELD["title"].search(meta)
    title = title_match.group(1).strip() if title_match else ""
    if not pmtype and not title:
        return None, "not-article"
    canonical_match = _FIELD["canonical"].search(meta)
    canonical = canonical_match.group(1).strip() if canonical_match else ""
    synonyms = [item.strip() for item in _SYNONYM.findall(meta) if item.strip()]
    codes = [item.strip() for item in _MSC.findall(meta) if item.strip()]
    authors = [item.strip() for item in _FIELD["author"].findall(meta) if item.strip()]
    kind = WANTED.get(pmtype.lower())
    statement = ""
    if kind and body:
        statement = _statement_from_body(body)
    repo_branch = repo[:2] if repo[:2].isdigit() else ""
    method = ""
    kept_codes: list[str] = []
    for code in codes:
        if catalog.branch_of(code):
            kept_codes.append(code)
            if not method:
                method = "source"
    if not kept_codes and repo_branch and catalog.branch_of(repo_branch):
        kept_codes = [f"{repo_branch}-XX"]
        method = "source-repo"
    url = f"https://github.com/planetmath/{repo}/blob/master/{relpath}"
    return {
        "pmtype": pmtype or "unknown",
        "theorem_like": kind is not None,
        "kind": kind or "",
        "title": title or canonical or relpath,
        "canonical": canonical,
        "synonyms": synonyms,
        "msc_codes": kept_codes,
        "msc_method": method,
        "statement": statement,
        "authors": authors,
        "url": url,
        "source_id": canonical or relpath,
        "repo": repo,
    }, None


def article_to_entry(article: dict) -> Entry:
    statement = article["statement"]
    authors = ", ".join(article["authors"])
    attribution = f"PlanetMath contributors ({authors})" if authors else "PlanetMath contributors"
    if statement:
        body = (
            f"{statement}\n\n"
            f"Source: {article['url']}\n"
            "Licence: CC-BY-SA-3.0\n"
            f"Attribution: {attribution}"
        )
        policy = "licensed-excerpt"
    else:
        body = (
            f"PlanetMath {article['kind']} “{article['title']}”. "
            f"Source: {article['url']}. Licence: CC-BY-SA-3.0."
        )
        policy = "locator-only"
    strong = [f"pm:{article['canonical']}"] if article["canonical"] else []
    return Entry(
        source="planetmath",
        source_id=article["source_id"],
        title=article["title"],
        kind=article["kind"],
        aliases=list(article["synonyms"]),
        urls=[article["url"]],
        msc_codes=list(article["msc_codes"]),
        msc_method=article["msc_method"],
        body=body,
        body_policy=policy,
        record_licence="CC-BY-SA-3.0",
        attribution=attribution,
        strong_ids=strong,
    )


def _git_sha(repo_dir: Path) -> str | None:
    try:
        out = subprocess.check_output(
            ["git", "-C", str(repo_dir), "rev-parse", "HEAD"],
            stderr=subprocess.DEVNULL,
            text=True,
        )
    except (subprocess.CalledProcessError, OSError):
        return None
    sha = out.strip()
    return sha or None


def ingest(root: Path, catalog: Catalog) -> tuple[list[Entry], dict]:
    """Walk a directory of already-cloned ``planetmath`` MSC repositories."""
    entries: list[Entry] = []
    type_counts: dict[str, int] = {}
    repos: list[dict] = []
    files_seen = 0
    not_article = 0
    parse_errors = 0
    licence_rejected = 0
    statement_missing = 0
    error_samples: list[str] = []
    if not root.is_dir():
        return [], {
            "outcome": "missing-cache",
            "error": f"planetmath cache directory does not exist: {root}",
            "raw_count": 0,
            "theorem_like_count": 0,
            "files_seen": 0,
            "repos": [],
        }
    children = sorted(path for path in root.iterdir() if path.is_dir() and not path.name.startswith("."))
    for repo_dir in children:
        licence_path = repo_dir / "LICENSE"
        licence_text = ""
        if licence_path.is_file():
            licence_text = licence_path.read_text(encoding="utf-8", errors="replace")
        ok = licence_ok(licence_text)
        sha = _git_sha(repo_dir)
        repo_stat = {
            "repo": repo_dir.name,
            "sha": sha,
            "licence_file": licence_path.is_file(),
            "licence_cc_by_sa_3": ok,
            "files": 0,
        }
        repos.append(repo_stat)
        if not ok:
            licence_rejected += 1
            continue
        for path in sorted(repo_dir.rglob("*.tex")):
            if ".git" in path.parts:
                continue
            files_seen += 1
            repo_stat["files"] += 1
            rel = path.relative_to(repo_dir).as_posix()
            try:
                if path.stat().st_size > 1_000_000:
                    parse_errors += 1
                    if len(error_samples) < 10:
                        error_samples.append(f"{repo_dir.name}/{rel}: oversize")
                    continue
                text = path.read_text(encoding="utf-8", errors="replace")
                article, reason = parse_tex(text, rel, repo_dir.name, catalog)
            except OSError as exc:
                parse_errors += 1
                if len(error_samples) < 10:
                    error_samples.append(f"{repo_dir.name}/{rel}: {exc}")
                continue
            if article is None:
                not_article += 1
                continue
            type_counts[article["pmtype"]] = type_counts.get(article["pmtype"], 0) + 1
            if not article["theorem_like"]:
                continue
            if not article["statement"]:
                statement_missing += 1
            entries.append(article_to_entry(article))
    raw = sum(type_counts.values())
    stats = {
        "outcome": "ok" if repos else "empty",
        "licence": "CC-BY-SA-3.0",
        "licence_note": (
            "Each cloned planetmath MSC repository ships Creative Commons "
            "Attribution-ShareAlike 3.0 Unported as LICENSE. Repositories whose "
            "LICENSE file does not contain that grant are not ingested."
        ),
        "collection_url": "https://github.com/planetmath/fem2016",
        "raw_count": raw,
        "theorem_like_count": len(entries),
        "files_seen": files_seen,
        "skipped_not_article": not_article,
        "parse_errors": parse_errors,
        "parse_error_samples": error_samples,
        "repos_licence_rejected": licence_rejected,
        "statement_missing": statement_missing,
        "type_counts": dict(sorted(type_counts.items(), key=lambda item: (-item[1], item[0]))),
        "repos": repos,
    }
    return entries, stats
