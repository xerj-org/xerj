"""Schema, identifier rules, and record checks.

``year`` is the announcement year encoded by the arXiv identifier. It is
not a journal year and not the OAI ``created`` date (that date tracks the
latest metadata edit and can disagree with the identifier).
"""

from __future__ import annotations

import ast
import hashlib
import re
from typing import Any

SCHEMA_VERSION = 1

ENV_TYPES = (
    "theorem",
    "lemma",
    "proposition",
    "corollary",
    "conjecture",
    "definition",
)
ENV_TYPE_SET = frozenset(ENV_TYPES)

STATEMENT_FIELDS = (
    "id",
    "arxiv_id",
    "paper_title",
    "year",
    "arxiv_categories",
    "msc_codes",
    "env_type",
    "label",
    "name",
    "statement_text",
    "source_method",
    "source_url",
)

SOURCE_METHODS = frozenset(
    {
        "hf-permissive:plastex",
        "hf-permissive:tex",
        "hf-permissive:regex",
        "ar5iv-html",
        "arxiv-eprint-latex",
    }
)

# CC BY 2.0/3.0/4.0, CC0, and the CC public-domain mark. ShareAlike and the
# arXiv non-exclusive distribution license are intentionally absent: this
# corpus is redistributed inside the repository.
ALLOWED_LICENSE_URLS = frozenset(
    {
        "http://creativecommons.org/licenses/by/4.0/",
        "https://creativecommons.org/licenses/by/4.0/",
        "http://creativecommons.org/licenses/by/3.0/",
        "https://creativecommons.org/licenses/by/3.0/",
        "http://creativecommons.org/licenses/by/2.0/",
        "https://creativecommons.org/licenses/by/2.0/",
        "http://creativecommons.org/publicdomain/zero/1.0/",
        "https://creativecommons.org/publicdomain/zero/1.0/",
        "http://creativecommons.org/licenses/publicdomain/",
        "https://creativecommons.org/licenses/publicdomain/",
    }
)

MIN_STATEMENT_CHARS = 8
MAX_STATEMENT_CHARS = 100_000
MIN_YEAR = 1991
# Last calendar year the identifier rule in this module was checked against.
DEFAULT_MAX_YEAR = 2026

_NEW_ID = re.compile(r"^(\d{2})(\d{2})\.(\d{4,5})$")
_OLD_ID = re.compile(r"^([a-zA-Z][a-zA-Z0-9.-]*[a-zA-Z0-9])/(\d{2})(\d{2})(\d{3})$")
_VERSION_SUFFIX = re.compile(r"v\d+$")
_MATH_CAT = re.compile(r"^math\.[A-Z]{2}$")
_MSC = re.compile(r"\b(\d{2}[A-Z]\d{2})\b")
_MSC_EXACT = re.compile(r"^\d{2}[A-Z]\d{2}$")
_ENV_HEAD = re.compile(
    r"^(theorem|lemma|proposition|corollary|conjecture|definition)\b\s*(.*)$",
    re.IGNORECASE | re.DOTALL,
)
_TRAILING_NAME = re.compile(r"\(([^()]{1,200})\)\s*$")


def normalize_license(url: str | None) -> str | None:
    if not isinstance(url, str):
        return None
    text = url.strip()
    if not text:
        return None
    if not text.endswith("/"):
        text += "/"
    return text


def license_allowed(url: str | None) -> bool:
    return normalize_license(url) in ALLOWED_LICENSE_URLS


def canonical_arxiv_id(raw: str | None) -> str | None:
    """Return the versionless arXiv id, or None when ``raw`` is not one."""
    if not isinstance(raw, str):
        return None
    text = raw.strip()
    text = re.sub(r"(?i)^arxiv:", "", text).strip()
    matched = re.search(r"arxiv\.org/(?:abs|pdf|src|html)/([^?#\s]+)", text, re.I)
    if matched:
        text = matched.group(1)
    text = text.strip().strip("/")
    if _VERSION_SUFFIX.search(text):
        text = _VERSION_SUFFIX.sub("", text)
    if _NEW_ID.match(text) or _OLD_ID.match(text):
        return text
    return None


def year_from_arxiv_id(arxiv_id: str, *, max_year: int = DEFAULT_MAX_YEAR) -> int | None:
    """Announcement year encoded by a canonical arXiv id.

    New-style ids start at 0704 (April 2007). Old-style archive/YYMMNNN ids
    run from 1991 through March 2007. Years outside that encoding return
    None rather than being guessed.
    """
    matched = _NEW_ID.match(arxiv_id)
    if matched:
        year = 2000 + int(matched.group(1))
        month = int(matched.group(2))
        if not 1 <= month <= 12:
            return None
        if year < 2007 or year > max_year:
            return None
        if year == 2007 and month < 4:
            return None
        return year
    matched = _OLD_ID.match(arxiv_id)
    if matched:
        yy = int(matched.group(2))
        month = int(matched.group(3))
        if not 1 <= month <= 12:
            return None
        year = 1900 + yy if yy >= 91 else 2000 + yy
        if year < MIN_YEAR or year > 2007:
            return None
        if year == 2007 and month > 3:
            return None
        return year
    return None


def parse_categories(value: Any) -> list[str]:
    if value is None:
        return []
    if isinstance(value, (list, tuple)):
        items = list(value)
    elif isinstance(value, str):
        text = value.strip()
        if not text:
            return []
        if text.startswith("["):
            try:
                parsed = ast.literal_eval(text)
            except (ValueError, SyntaxError):
                return []
            if not isinstance(parsed, (list, tuple)):
                return []
            items = list(parsed)
        else:
            items = [part for part in re.split(r"[\s,]+", text) if part]
    else:
        return []
    out: list[str] = []
    seen: set[str] = set()
    for item in items:
        if not isinstance(item, str):
            continue
        category = item.strip()
        if category and category not in seen:
            seen.add(category)
            out.append(category)
    return out


def math_categories(categories: list[str]) -> list[str]:
    return [category for category in categories if _MATH_CAT.match(category)]


def ordered_categories(primary: str | None, categories: list[str]) -> list[str]:
    """Put the source primary category first, then the remaining categories."""
    ordered: list[str] = []
    if isinstance(primary, str) and primary.strip():
        ordered.append(primary.strip())
    for category in categories:
        if category not in ordered:
            ordered.append(category)
    return ordered


def diversity_category(categories: list[str]) -> str:
    """Folder key: the primary category when it is math.*, else the first math.* category."""
    if categories and _MATH_CAT.match(categories[0]):
        return categories[0]
    maths = math_categories(categories)
    if not maths:
        raise ValueError("no math category")
    return maths[0]


def parse_msc_codes(value: str | None) -> list[str]:
    """Pull exact MSC codes (``14J32``) out of an OAI or ``\\subjclass`` string.

    Wildcard classes such as ``05Axx`` are not stored: the missing digits are
    not in the source.
    """
    if not isinstance(value, str) or not value.strip():
        return []
    out: list[str] = []
    seen: set[str] = set()
    for code in _MSC.findall(value.upper()):
        if code not in seen:
            seen.add(code)
            out.append(code)
    return out


def msc_prefixes(codes: list[str]) -> list[str]:
    prefixes: list[str] = []
    seen: set[str] = set()
    for code in codes:
        prefix = code[:2]
        if prefix not in seen:
            seen.add(prefix)
            prefixes.append(prefix)
    return prefixes


def msc_primary_prefix(codes: list[str]) -> str:
    prefixes = msc_prefixes(codes)
    return prefixes[0] if prefixes else "unknown"


def env_from_heading(heading: str | None) -> tuple[str | None, str]:
    """Split a display heading into ``(env_type, proper name)``.

    ``Proposition 2.1 (Ruelle inequality)`` yields
    ``("proposition", "Ruelle inequality")``. A heading that is only the
    environment and its number yields an empty name. Anything else yields
    ``(None, "")`` and must be dropped, not guessed.
    """
    if not isinstance(heading, str):
        return None, ""
    text = " ".join(heading.split())
    matched = _ENV_HEAD.match(text)
    if not matched:
        return None, ""
    # Upstream headings sometimes look like ``Theorem 3.{1}`` or
    # ``Proposition \c@propositionA (Title)``. The environment word is enough
    # to classify. A short trailing parenthetical is the proper name.
    trailing = _TRAILING_NAME.search(matched.group(2) or "")
    name = trailing.group(1).strip() if trailing else ""
    return matched.group(1).lower(), name


def normalize_space(text: str) -> str:
    return re.sub(r"\s+", " ", text).strip()


def statement_hash(arxiv_id: str, env_type: str, statement_text: str) -> str:
    payload = f"{arxiv_id}\n{env_type}\n{normalize_space(statement_text)}".encode("utf-8")
    return hashlib.sha256(payload).hexdigest()


def version_number(raw: str | None) -> int:
    if not isinstance(raw, str):
        return 0
    matched = re.search(r"v(\d+)$", raw.strip())
    return int(matched.group(1)) if matched else 0


def validate_statement(record: Any) -> str | None:
    if not isinstance(record, dict):
        return "record is not an object"
    missing = [key for key in STATEMENT_FIELDS if key not in record]
    if missing:
        return "missing " + ",".join(missing)
    extra = sorted(set(record) - set(STATEMENT_FIELDS))
    if extra:
        return "unexpected fields: " + ",".join(extra)
    if not isinstance(record["id"], str) or not record["id"].strip():
        return "id empty"
    arxiv_id = record["arxiv_id"]
    if not isinstance(arxiv_id, str) or canonical_arxiv_id(arxiv_id) != arxiv_id:
        return "arxiv_id is not canonical"
    title = record["paper_title"]
    if not isinstance(title, str) or not title.strip():
        return "paper_title empty"
    year = record["year"]
    if isinstance(year, bool) or not isinstance(year, int):
        return "year not int"
    encoded = year_from_arxiv_id(arxiv_id, max_year=max(DEFAULT_MAX_YEAR, year))
    if encoded is None or encoded != year:
        return "year does not match arxiv_id"
    categories = record["arxiv_categories"]
    if (
        not isinstance(categories, list)
        or not categories
        or not all(isinstance(item, str) and item.strip() for item in categories)
    ):
        return "arxiv_categories invalid"
    if not math_categories(categories):
        return "no math.* category"
    codes = record["msc_codes"]
    if not isinstance(codes, list) or not all(isinstance(item, str) and _MSC_EXACT.match(item) for item in codes):
        return "msc_codes invalid"
    if record["env_type"] not in ENV_TYPE_SET:
        return "env_type invalid"
    if not isinstance(record["label"], str) or not isinstance(record["name"], str):
        return "label or name not str"
    text = record["statement_text"]
    if not isinstance(text, str):
        return "statement_text not str"
    if text != text.strip():
        return "statement_text not stripped"
    if len(text) < MIN_STATEMENT_CHARS:
        return "statement_text too short"
    if len(text) > MAX_STATEMENT_CHARS:
        return "statement_text too long"
    if not re.search(r"[A-Za-z0-9]", text):
        return "statement_text has no alphanumeric"
    if record["source_method"] not in SOURCE_METHODS:
        return "source_method invalid"
    url = record["source_url"]
    if not isinstance(url, str) or not url.startswith(("http://", "https://")):
        return "source_url invalid"
    if arxiv_id not in url:
        return "source_url does not contain arxiv_id"
    return None


def make_statement(
    *,
    statement_id: str,
    arxiv_id: str,
    paper_title: str,
    year: int,
    arxiv_categories: list[str],
    msc_codes: list[str],
    env_type: str,
    label: str,
    name: str,
    statement_text: str,
    source_method: str,
    source_url: str,
) -> dict[str, Any]:
    record = {
        "id": statement_id,
        "arxiv_id": arxiv_id,
        "paper_title": normalize_space(paper_title),
        "year": year,
        "arxiv_categories": list(arxiv_categories),
        "msc_codes": list(msc_codes),
        "env_type": env_type,
        "label": label or "",
        "name": normalize_space(name) if name else "",
        "statement_text": statement_text.strip(),
        "source_method": source_method,
        "source_url": source_url,
    }
    error = validate_statement(record)
    if error:
        raise ValueError(error)
    return record
