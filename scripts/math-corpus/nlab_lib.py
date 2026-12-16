"""Parse nLab markdown pages from the ncatlab/nlab-content mirror.

Titles, categories, links, and excerpts are taken from the page files.
``msc_guess`` is set only when a category tag's normalized text equals an
MSC 2020 entry's text or description. Anything else stays null.
"""

from __future__ import annotations

import csv
import hashlib
import html
import io
import json
import re
from collections import defaultdict
from pathlib import Path

EXCERPT_CHARS = 420
LINK_CAP = 400
RESULT_CAP = 60
ALIAS_CAP = 40

_KIND_FROM_NUM = {
    "theorem": "theorem",
    "proposition": "proposition",
    "prop": "proposition",
    "lemma": "lemma",
    "lem": "lemma",
    "corollary": "corollary",
    "cor": "corollary",
    "definition": "definition",
    "defn": "definition",
    "conjecture": "conjecture",
}

_ENV_RE = re.compile(
    r"\\begin\{(theorem|proposition|lemma|corollary|definition|conjecture)\*?\}"
    r"(?P<tail>[^\n]{0,240})",
    re.IGNORECASE,
)
_LABEL_RE = re.compile(r"\\label\{([^}\n]{1,120})\}")
_BRACKET_RE = re.compile(r"\[([^\]\n]{1,180})\]")
_NUM_RE = re.compile(
    r"\{\:[^}\n]*\.num_(theorem|prop|proposition|defn|definition|lemma|lem|cor|corollary|conjecture)\b"
    r"[^}\n]*",
    re.IGNORECASE,
)
_NUM_ANCHOR_RE = re.compile(r"#\s*([A-Za-z0-9_.:\-]+)")
_HEADER_RE = re.compile(
    r"^(#{1,6})[ \t]+(Theorem|Proposition|Lemma|Corollary|Definition|Conjecture)\b([^\n]{0,180})",
    re.IGNORECASE | re.MULTILINE,
)
_IDEA_RE = re.compile(r"^#{1,3}[ \t]+Idea\b[^\n]*$", re.IGNORECASE | re.MULTILINE)
_NEXT_HEADER_RE = re.compile(r"^#{1,3}[ \t]+\S", re.MULTILINE)
_TITLE_THEOREM_RE = re.compile(r"\b(?:theorems?|propositions?)\b", re.IGNORECASE)
_CATEGORY_PREFIX = "category:"
_INCLUDE_RE = re.compile(r"\[\[!include\s+([^\]\n]+?)\s*\]\]", re.IGNORECASE)
_REDIRECT_RE = re.compile(r"\[\[!redirects\s+([^\]\n]+?)\s*\]\]", re.IGNORECASE)
_LINK_RE = re.compile(r"\[\[(?!!)([^\]|#]{1,300}?)(?:#[^\]|]{0,80})?(?:\|[^\]|]{0,200})?\]\]")
_DISPLAY_MATH_RE = re.compile(r"(?s)\$\$.*?\$\$|\\\[.*?\\\]|\\\(.*?\\\)")
_INLINE_MATH_RE = re.compile(r"\$([^$\n]{0,200})\$")
_WIKI_LABELED_RE = re.compile(r"\[\[([^\]|#]{1,300}?)(?:#[^\]|]{0,80})?\|([^\]|]{1,200})\]\]")
_WIKI_PLAIN_RE = re.compile(r"\[\[(?!!)([^\]|#]{1,300}?)(?:#[^\]|]{0,80})?\]\]")
_MD_LINK_RE = re.compile(r"\[([^\]\n]+)\]\([^)\n]+\)")


def norm_phrase(value: str) -> str:
    text = (value or "").lower().replace("&", " and ")
    text = text.replace("\u2013", " ").replace("\u2014", " ")
    text = re.sub(r"[^a-z0-9]+", " ", text)
    return re.sub(r"\s+", " ", text).strip()


def choose_msc_code(codes: set[str]) -> str | None:
    """Pick one MSC code when several rows share a description.

    A branch (``-XX``) wins, then a single general class (``xx``). Two
    specific codes and no general class is a conflict, so the result is null.
    """
    cleaned = {code.strip() for code in codes if code and code.strip()}
    if not cleaned:
        return None
    branches = sorted(code for code in cleaned if code.endswith("-XX"))
    if len(branches) == 1:
        return branches[0]
    if len(branches) > 1:
        return None
    general = sorted(code for code in cleaned if code.endswith("xx"))
    if len(general) == 1:
        return general[0]
    if len(general) > 1:
        return None
    if len(cleaned) == 1:
        return next(iter(cleaned))
    return None


def load_msc_index(csv_path: Path) -> tuple[dict[str, dict], str]:
    """Map a normalized MSC phrase to the chosen code and the official text.

    The file is the MSC 2020 CSV (Latin-1). The returned sha256 is of the
    raw bytes, so it can be compared with a published digest.
    """
    raw = Path(csv_path).read_bytes()
    digest = hashlib.sha256(raw).hexdigest()
    groups: dict[str, set[str]] = defaultdict(set)
    official: dict[str, str] = {}
    reader = csv.DictReader(io.StringIO(raw.decode("latin-1")), delimiter="\t")
    for row in reader:
        code = (row.get("code") or "").strip().strip('"')
        if not code:
            continue
        for key in ("text", "description"):
            phrase = (row.get(key) or "").strip()
            normalized = norm_phrase(phrase)
            if not normalized:
                continue
            groups[normalized].add(code)
            official.setdefault(normalized, phrase)
    index: dict[str, dict] = {}
    for normalized, codes in groups.items():
        chosen = choose_msc_code(codes)
        if chosen is None:
            continue
        index[normalized] = {
            "code": chosen,
            "msc_text": official[normalized],
            "candidate_codes": sorted(codes),
        }
    return index, digest


def slug_from_title(title: str) -> str:
    """nLab show-slug: percent-encoding with spaces written as ``+``."""
    from urllib.parse import quote

    return quote(title, safe="()").replace("%20", "+")


def show_url(title: str) -> str:
    return "https://ncatlab.org/nlab/show/" + slug_from_title(title)


def _dedupe_keep(items: list[str]) -> list[str]:
    seen: set[str] = set()
    out: list[str] = []
    for item in items:
        if item in seen:
            continue
        seen.add(item)
        out.append(item)
    return out


def parse_categories(text: str) -> list[str]:
    found: list[str] = []
    seen: set[str] = set()
    for line in text.splitlines():
        stripped = line.strip()
        if not stripped.lower().startswith(_CATEGORY_PREFIX):
            continue
        raw = stripped.split(":", 1)[1]
        for part in raw.split(","):
            tag = part.strip()
            key = tag.lower()
            if not tag or key in seen:
                continue
            seen.add(key)
            found.append(tag)
    return found


def _include_tag(raw: str) -> str:
    tag = raw.strip()
    tag = re.sub(r"\s*-\s*contents\s*$", "", tag, flags=re.IGNORECASE)
    tag = re.sub(r"contents\s*$", "", tag, flags=re.IGNORECASE).strip(" -")
    return tag.strip()


def parse_tags(text: str, title: str) -> list[str]:
    title_key = title.strip().lower()
    found: list[str] = []
    seen: set[str] = set()
    for raw in _INCLUDE_RE.findall(text):
        tag = _include_tag(raw)
        key = tag.lower()
        if not tag or key == title_key or key in seen:
            continue
        seen.add(key)
        found.append(tag)
    return found


def parse_aliases(text: str, title: str) -> list[str]:
    title_key = title.strip().lower()
    found: list[str] = []
    seen: set[str] = set()
    for raw in _REDIRECT_RE.findall(text):
        alias = raw.strip()
        key = alias.lower()
        if not alias or key == title_key or key in seen:
            continue
        seen.add(key)
        found.append(alias)
        if len(found) >= ALIAS_CAP:
            break
    return found


def parse_links(text: str, title: str, cap: int = LINK_CAP) -> tuple[list[str], int]:
    title_key = norm_phrase(title)
    found: list[str] = []
    seen: set[str] = set()
    for raw in _LINK_RE.findall(text):
        target = re.sub(r"\s+", " ", raw).strip()
        if not target:
            continue
        lower = target.lower()
        if lower.startswith(("http://", "https://", "file:")):
            continue
        key = norm_phrase(target)
        if not key or key == title_key or key in seen:
            continue
        seen.add(key)
        found.append(target)
    total = len(found)
    if cap >= 0:
        found = found[:cap]
    return found, total


def _header_name(suffix: str) -> str | None:
    text = suffix.strip()
    text = re.sub(r"^[\s:.\-–—]+", "", text)
    text = text.strip("*_` ")
    text = re.sub(r"\{#[^}]+\}", "", text).strip()
    if not text or len(text) < 2:
        return None
    return text[:180]


def _result(kind: str, anchor: str | None, header: str, name: str | None) -> dict:
    item = {
        "anchor": anchor or None,
        "header": header[:180],
        "kind": kind,
        "name": name or None,
    }
    return item


def parse_named_results(text: str, cap: int = RESULT_CAP) -> list[dict]:
    found: list[dict] = []
    seen: set[tuple[str, str, str]] = set()

    def add(kind: str, anchor: str | None, header: str, name: str | None) -> None:
        if kind not in _KIND_FROM_NUM.values():
            return
        key = (kind, (anchor or "").lower(), norm_phrase(header)[:160])
        if key in seen:
            return
        seen.add(key)
        found.append(_result(kind, anchor, " ".join(header.split()), name))

    for match in _ENV_RE.finditer(text):
        kind = _KIND_FROM_NUM[match.group(1).lower()]
        tail = match.group("tail") or ""
        label = _LABEL_RE.search(tail)
        bracket = _BRACKET_RE.search(tail)
        anchor = label.group(1).strip() if label else None
        name = bracket.group(1).strip() if bracket else None
        header = kind
        if name:
            header = f"{kind}: {name}"
        add(kind, anchor, header, name)

    for match in _NUM_RE.finditer(text):
        raw_kind = match.group(1).lower()
        kind = _KIND_FROM_NUM[raw_kind]
        anchor_match = _NUM_ANCHOR_RE.search(match.group(0))
        anchor = anchor_match.group(1) if anchor_match else None
        window = text[match.end() : match.end() + 500]
        header_match = _HEADER_RE.search(window)
        if header_match:
            header = header_match.group(0).lstrip("#").strip()
            name = _header_name(header_match.group(3))
        else:
            header = kind
            name = anchor
        add(kind, anchor, header, name)

    for match in _HEADER_RE.finditer(text):
        kind = _KIND_FROM_NUM[match.group(2).lower()]
        header = match.group(0).lstrip("#").strip()
        name = _header_name(match.group(3))
        add(kind, None, header, name)

    if cap >= 0:
        return found[:cap]
    return found


def has_theorem_or_proposition(title: str, results: list[dict]) -> bool:
    if _TITLE_THEOREM_RE.search(title or ""):
        return True
    return any(item["kind"] in ("theorem", "proposition") for item in results)


_TEX_SYMBOLS = (
    ("\\leqslant", "≤"),
    ("\\geqslant", "≥"),
    ("\\subseteq", "⊆"),
    ("\\rightarrow", "→"),
    ("\\emptyset", "∅"),
    ("\\forall", "∀"),
    ("\\exists", "∃"),
    ("\\mapsto", "↦"),
    ("\\infty", "∞"),
    ("\\notin", "∉"),
    ("\\times", "×"),
    ("\\cdot", "·"),
    ("\\land", "∧"),
    ("\\neq", "≠"),
    ("\\leq", "≤"),
    ("\\geq", "≥"),
    ("\\lor", "∨"),
    ("\\neg", "¬"),
    ("\\subset", "⊂"),
    ("\\in", "∈"),
    ("\\to", "→"),
    ("\\ne", "≠"),
)


def _strip_markup(text: str) -> str:
    text = re.sub(r"\[\[!(?:redirects|include|redirect)\b[^\]\n]*\]\]", " ", text, flags=re.IGNORECASE)
    for command, symbol in _TEX_SYMBOLS:
        text = text.replace(command, symbol)
    text = re.sub(
        r"\\(?:begin|end|label|ref|eqref|tableofcontents)\b\*?(?:\[[^\]\n]*\])?(?:\{[^{}\n]*\})?",
        " ",
        text,
        flags=re.IGNORECASE,
    )
    text = re.sub(r"\\[A-Za-z]+\*?", " ", text)
    text = _DISPLAY_MATH_RE.sub(" ", text)

    def inline(match: re.Match[str]) -> str:
        inner = match.group(1).strip()
        if not inner or len(inner) > 80:
            return " "
        return " " + inner + " "

    text = _INLINE_MATH_RE.sub(inline, text)
    text = _WIKI_LABELED_RE.sub(lambda match: match.group(2), text)
    text = re.sub(r"\[\[\|([^\]\n]+)\]\]", r"\1", text)
    text = _WIKI_PLAIN_RE.sub(lambda match: match.group(1).strip(), text)
    text = re.sub(r"\[\[[^\]\n]{0,200}\]\]", " ", text)
    text = _MD_LINK_RE.sub(lambda match: match.group(1), text)
    text = re.sub(r"(?m)^#{1,6}[ \t]*", "", text)
    text = re.sub(r"\{#[^}\n]*\}", " ", text)
    text = re.sub(r"\{:[^}\n]*\}", " ", text)
    text = re.sub(r"</?[^>\n]{1,60}>", " ", text)
    text = text.replace("**", "").replace("__", "")
    text = text.replace("''", "")
    text = text.replace("{", " ").replace("}", " ")
    text = html.unescape(text)
    text = text.replace("\xa0", " ").replace("\u200b", "")
    # A broken opener such as `[[arXiv:1234]` is not a page link. Drop the
    # markers so the lead is plain text.
    text = text.replace("[[", " ").replace("]]", " ")
    text = re.sub(r"\s+", " ", text).strip()
    return text


def summary_excerpt(text: str, limit: int = EXCERPT_CHARS) -> str:
    chunk = ""
    idea = _IDEA_RE.search(text)
    if idea:
        rest = text[idea.end() :]
        nxt = _NEXT_HEADER_RE.search(rest)
        chunk = rest[: nxt.start()] if nxt else rest
    plain = _strip_markup(chunk) if chunk else ""
    if len(plain) < 40:
        parts = text.split("=--")
        body = parts[-1] if len(parts) > 1 else text
        plain = _strip_markup(body)
    if len(plain) <= limit:
        return plain
    cut = plain[:limit]
    space = cut.rfind(" ")
    if space > int(limit * 0.6):
        cut = cut[:space]
    return cut.rstrip() + "..."


def guess_msc(categories: list[str], index: dict[str, dict]) -> tuple[str | None, list[str]]:
    """Return ``(code, tags)`` when every matching tag agrees on one code."""
    hits: list[tuple[str, str]] = []
    for tag in categories:
        entry = index.get(norm_phrase(tag))
        if entry is None:
            continue
        hits.append((tag, entry["code"]))
    codes = {code for _, code in hits}
    if len(codes) != 1:
        return None, []
    return next(iter(codes)), [tag for tag, _ in hits]


def parse_page(
    title: str,
    text: str,
    page_id: str,
    *,
    msc_index: dict[str, dict] | None = None,
    source_repo: str,
    source_commit: str,
    excerpt_chars: int = EXCERPT_CHARS,
    link_cap: int = LINK_CAP,
) -> dict:
    title = title.strip()
    categories = parse_categories(text)
    all_results = parse_named_results(text, cap=-1)
    results = all_results[:RESULT_CAP]
    links, link_total = parse_links(text, title, cap=link_cap)
    msc_code, msc_tags = guess_msc(categories, msc_index or {})
    return {
        "aliases": parse_aliases(text, title),
        "categories": categories,
        "extracted_named_results": results,
        "extracted_named_results_truncated": len(all_results) > len(results),
        "has_theorem_or_prop": has_theorem_or_proposition(title, all_results),
        "id": slug_from_title(title),
        "links": links,
        "links_before_cap": link_total,
        "msc_from_tags": msc_tags,
        "msc_guess": msc_code,
        "page_id": str(page_id),
        "source_commit": source_commit,
        "source_repo": source_repo,
        "summary_excerpt": summary_excerpt(text, excerpt_chars),
        "tags": parse_tags(text, title),
        "title": title,
        "url": show_url(title),
    }


def iter_pages(source: Path):
    """Yield ``(page_id, title, text, name_path)`` for every content page."""
    pages = source / "pages"
    for content in pages.rglob("content.md"):
        parent = content.parent
        name_path = parent / "name"
        if not name_path.is_file():
            continue
        title = name_path.read_text(encoding="utf-8", errors="replace")
        text = content.read_text(encoding="utf-8", errors="replace")
        yield parent.name, title, text, name_path


def shard_digest(payload: bytes) -> str:
    return hashlib.sha256(payload).hexdigest()


def dumps_record(record: dict) -> str:
    return json.dumps(record, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
