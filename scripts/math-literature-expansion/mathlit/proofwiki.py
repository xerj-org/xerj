"""ProofWiki pages from a Kiwix ZIM.

A page is kept only when its HTML footer links to CC BY-SA 3.0, which is
what mwoffliner writes from the wiki's rights notice. The stored text is
the lead statement, cut off at the first Proof / Historical Note / Sources
heading, and capped. Proof subpages are not separate records.
"""

from __future__ import annotations

import hashlib
import re
from html.parser import HTMLParser
from pathlib import Path

CC_BY_SA_30 = "https://creativecommons.org/licenses/by-sa/3.0/"
STATEMENT_CAP = 480

_SKIP_NS = {
    "Talk",
    "User",
    "User talk",
    "ProofWiki",
    "Help",
    "Category",
    "Template",
    "File",
    "MediaWiki",
    "Special",
    "Module",
    "Book",
    "Definition",
    "Mathematician",
    "Axiom",
    "Symbol",
    "Citation",
    "ProofWiki talk",
}
_SKIP_PARTS = (
    "/Proof",
    "/Historical_Note",
    "/Mistake",
    "/Source_of",
    "/Also_defined",
    "/Also_presented",
    "/Also_see",
    "/Also_known",
    "/Illustration",
    "/Examples",
    "/Linguistic_Note",
)
_KINDS = ("Conjecture", "Corollary", "Lemma", "Theorem", "Proposition")
_STOP_HEADING = re.compile(
    r"^(Proof|Historical Note|Sources|Also see|Also known as)\b",
    re.IGNORECASE,
)


class _StatementParser(HTMLParser):
    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.in_output = False
        self.skip = 0
        self.heading: list[str] | None = None
        self.parts: list[str] = []
        self.stopped = False
        self.div_depth = 0

    def handle_starttag(self, tag, attrs):
        if tag in {"script", "style"}:
            self.skip += 1
            return
        if self.skip or self.stopped:
            return
        ad = {key: value or "" for key, value in attrs}
        if tag == "div" and "mw-parser-output" in ad.get("class", ""):
            self.in_output = True
            self.div_depth = 1
            return
        if self.in_output and tag == "div":
            self.div_depth += 1
        if self.in_output and tag in {"h2", "h3"}:
            self.heading = []

    def handle_endtag(self, tag):
        if tag in {"script", "style"} and self.skip:
            self.skip -= 1
            return
        if self.skip:
            return
        if self.heading is not None and tag in {"h2", "h3"}:
            title = re.sub(r"\s+", " ", "".join(self.heading)).strip()
            self.heading = None
            if _STOP_HEADING.match(title):
                self.stopped = True
            elif title:
                self.parts.append(f" {title} ")
            return
        if self.in_output and tag == "div":
            self.div_depth -= 1
            if self.div_depth <= 0:
                self.in_output = False

    def handle_data(self, data):
        if self.skip or self.stopped:
            return
        if self.heading is not None:
            self.heading.append(data)
            return
        if self.in_output:
            self.parts.append(data)


def licence_ok(html: str) -> bool:
    return CC_BY_SA_30 in html


def statement_from_html(html: str) -> tuple[str, bool]:
    """Return `(statement, truncated)`. Empty statement when the footer licence is absent."""
    if not licence_ok(html):
        return "", False
    parser = _StatementParser()
    parser.feed(html)
    text = re.sub(r"\s+", " ", "".join(parser.parts)).strip()
    if len(text) <= STATEMENT_CAP:
        return text, False
    cut = text[:STATEMENT_CAP]
    space = cut.rfind(" ")
    if space > STATEMENT_CAP - 80:
        cut = cut[:space]
    return cut.rstrip() + "…", True


def classify_path(path: str) -> str | None:
    if not path or path.startswith("_") or "/" in path[:1]:
        return None
    head = path.split("/", 1)[0]
    if ":" in head:
        ns = head.split(":", 1)[0]
        if ns != "Euclid":
            if ns in _SKIP_NS or ns.endswith(" talk"):
                return None
            # Unknown namespace. Do not treat it as an article.
            return None
    if any(part in path for part in _SKIP_PARTS):
        return None
    title = path.replace("_", " ")
    for kind in _KINDS:
        if re.search(rf"\b{kind}\b", title):
            return kind.lower()
    return None


def page_url(path: str) -> str:
    # ZIM paths are already underscore-encoded titles. Percent-encode
    # characters that are not in a MediaWiki title path.
    from urllib.parse import quote

    return "https://proofwiki.org/wiki/" + quote(path, safe="/:$'()_,")


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def iter_zim_entries(zim_path: Path):
    from libzim.reader import Archive

    archive = Archive(str(zim_path))
    for entry in archive.iter_by_path():
        yield entry


def harvest_zim(zim_path: Path, *, zim_url: str) -> dict:
    """Read theorem-like pages. The ZIM file itself is not copied into git."""
    from libzim.reader import Archive

    archive = Archive(str(zim_path))
    meta = {}
    for key in archive.metadata_keys:
        if key.startswith("Illustration"):
            continue
        try:
            value = archive.get_metadata(key)
            if isinstance(value, bytes):
                value = value.decode("utf-8", "replace")
            meta[key] = value
        except Exception as exc:  # metadata key present but unreadable
            meta[key] = f"unreadable: {exc}"
    digest = sha256_file(zim_path)
    records = []
    scanned = 0
    classified = 0
    licence_rejected = 0
    for entry in archive.iter_by_path():
        scanned += 1
        kind = classify_path(entry.path)
        if kind is None:
            continue
        classified += 1
        html = bytes(entry.get_item().content).decode("utf-8", "replace")
        if not licence_ok(html):
            licence_rejected += 1
            continue
        statement, truncated = statement_from_html(html)
        title = entry.path.replace("_", " ")
        records.append(
            {
                "path": entry.path,
                "title": title,
                "kind": kind,
                "statement": statement,
                "statement_truncated": truncated,
                "url": page_url(entry.path),
            }
        )
    return {
        "zim_file": zim_path.name,
        "zim_url": zim_url,
        "sha256": digest,
        "bytes": zim_path.stat().st_size,
        "metadata": meta,
        "entry_count": archive.entry_count,
        "scanned_paths": scanned,
        "classified": classified,
        "licence_rejected": licence_rejected,
        "records": records,
    }
