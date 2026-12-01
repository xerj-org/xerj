"""Title normalization used as a dedupe key.

The key is exact after normalization. Near-matches stay separate: "fundamental
theorem of calculus" and "fundamental theorem of algebra" do not collapse.
"""

from __future__ import annotations

import re
import unicodedata

_KIND_ONLY = {
    "theorem",
    "lemma",
    "definition",
    "proposition",
    "corollary",
    "conjecture",
}


def normalize_title(value: str) -> str:
    text = unicodedata.normalize("NFKD", value)
    text = "".join(ch for ch in text if not unicodedata.combining(ch))
    text = text.replace("’", "'").replace("`", "'").replace("–", "-").replace("—", "-")
    text = text.lower()
    text = re.sub(r"'s\b", "", text)
    text = text.replace("'", "")
    text = re.sub(r"[^a-z0-9]+", " ", text)
    text = re.sub(r"\s+", " ", text).strip()
    if text.startswith("the "):
        text = text[4:]
    return text


def usable_title_key(normalized: str) -> bool:
    """Reject keys that would glue unrelated entries together."""
    if len(normalized) < 6:
        return False
    if normalized in _KIND_ONLY:
        return False
    return True


def wiki_title(raw: str) -> str:
    text = raw.replace("_", " ").strip()
    text = re.sub(r"\s+", " ", text)
    return text
