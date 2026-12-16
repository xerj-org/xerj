"""MSC 2020 branch catalog and classification.

Branch labels in ``msc2020-branches.json`` are the top-level ``-XX`` rows of
the MSC 2020 CSV, which msc2020.org publishes under CC BY-NC-SA 4.0. This
module does not vendor the rest of the schedule.

An explicit code from a source or from Wikidata is never replaced by a
keyword guess. Keyword rules fire only when no explicit code is present, and
the method string says so.
"""

from __future__ import annotations

import json
import re
from dataclasses import dataclass
from pathlib import Path

_CODE = re.compile(r"^(\d{2})(?:[-A-Z].*)?$")

# Editorial rules. The id is stored on the record so a hit can be traced to
# the rule rather than presented as an official MSC assignment.
KEYWORD_RULES: list[tuple[str, re.Pattern[str], str]] = [
    ("yoneda", re.compile(r"\byoneda\b", re.I), "18"),
    ("adjoint-functor", re.compile(r"\badjoint functor\b", re.I), "18"),
    ("category", re.compile(r"\bcategor(?:y|ies|ical)\b", re.I), "18"),
    ("number-theory", re.compile(r"\b(?:prime number|number theory|modular arithmetic|diophantine)\b", re.I), "11"),
    ("group-theory", re.compile(r"\b(?:group theory|finite groups?|sylow|abelian group)\b", re.I), "20"),
    ("topology", re.compile(r"\b(?:topology|homotopy|homology|cohomology)\b", re.I), "55"),
    ("manifold", re.compile(r"\bmanifolds?\b", re.I), "57"),
    ("stokes", re.compile(r"\bstokes\b", re.I), "53"),
    ("geometry", re.compile(r"\b(?:geometry|pythagorean|euclidean)\b", re.I), "51"),
    ("probability", re.compile(r"\b(?:probability|stochastic|random variables?)\b", re.I), "60"),
    ("statistics", re.compile(r"\b(?:statistic|bayesian|hypothesis test)\b", re.I), "62"),
    ("combinatorics", re.compile(r"\b(?:graph theory|combinatorics)\b", re.I), "05"),
    ("pde", re.compile(r"\bpartial differential\b", re.I), "35"),
    ("ode", re.compile(r"\bordinary differential\b", re.I), "34"),
    ("complex-analysis", re.compile(r"\bcomplex analysis\b", re.I), "30"),
    ("real-analysis", re.compile(r"\breal analysis\b", re.I), "26"),
    ("linear-algebra", re.compile(r"\b(?:linear algebra|matrix theory|eigenvalues?)\b", re.I), "15"),
    ("logic", re.compile(r"\b(?:mathematical logic|set theory|model theory)\b", re.I), "03"),
    ("numerical", re.compile(r"\bnumerical analysis\b", re.I), "65"),
]


@dataclass(frozen=True)
class Catalog:
    branches: dict[str, str]  # "11" -> short text
    licence: str
    source_url: str
    source_sha256: str

    def branch_of(self, code: str) -> str | None:
        match = _CODE.match(code.strip().upper())
        if not match:
            return None
        branch = match.group(1)
        if branch not in self.branches:
            return None
        return branch

    def keyword_branch(self, title: str) -> tuple[str, str] | None:
        for rule_id, pattern, branch in KEYWORD_RULES:
            if branch not in self.branches:
                continue
            if pattern.search(title):
                return branch, f"keyword:{rule_id}"
        return None


def load_catalog(path: Path) -> Catalog:
    payload = json.loads(path.read_text(encoding="utf-8"))
    branches: dict[str, str] = {}
    for row in payload["branches"]:
        branch = row["branch"]
        if branch in branches:
            raise ValueError(f"duplicate MSC branch {branch}")
        branches[branch] = row["text"]
    return Catalog(
        branches=branches,
        licence=payload.get("licence", ""),
        source_url=payload.get("source_url", ""),
        source_sha256=payload.get("source_sha256", ""),
    )
