"""MSC branch labels taken from the PlanetMath fem2016 README.

That README is CC BY-SA 3.0 and names one repository per top-level MSC
class (`11_Number_theory`). The MSC2020 schedule file at msc2020.org is
CC BY-NC-SA 4.0; its description text is not copied. A match is exact
equality, or the source name contained in exactly one label. A broad
source name that merely contains a label is not assigned a code.
"""

from __future__ import annotations

import re

_REPO_LINE = re.compile(r"^-\s+(\d{2})\\?_([A-Za-z0-9_\\]+)\s*$", re.MULTILINE)


def norm(text: str) -> str:
    text = text.replace("_", " ").lower()
    text = text.replace("’", "'")
    text = re.sub(r"[^a-z0-9]+", " ", text)
    return re.sub(r"\s+", " ", text).strip()


def parse_fem_readme(text: str) -> list[dict]:
    """Return `{code, repo, label}` rows in file order. Labels are the repo names."""
    rows = []
    seen = set()
    for code, name in _REPO_LINE.findall(text):
        if code in seen:
            continue
        seen.add(code)
        # The README escapes markdown underscores as `\_`.
        clean = name.replace("\\_", "_").replace("\\", "")
        label = clean.replace("_", " ").strip()
        rows.append({"code": code, "repo": f"{code}_{clean}", "label": label})
    return rows


def match_code(name: str, branches: list[dict]) -> str | None:
    """Return one MSC code, or None when the name does not single out a label."""
    needle = norm(name)
    if len(needle) < 4:
        return None
    exact = [row["code"] for row in branches if norm(row["label"]) == needle]
    if len(exact) == 1:
        return exact[0]
    if len(exact) > 1:
        return None
    if len(needle) < 6:
        return None
    contained = [row["code"] for row in branches if needle in norm(row["label"])]
    if len(contained) == 1:
        return contained[0]
    return None


def branch_from_msc_code(code: str, branches: list[dict]) -> str | None:
    """First two digits of an MSC id, when that branch was listed."""
    match = re.match(r"^(\d{2})", code.strip())
    if not match:
        return None
    code2 = match.group(1)
    known = {row["code"] for row in branches}
    if code2 not in known:
        return None
    return code2
