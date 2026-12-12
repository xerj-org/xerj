"""Pull theorem attributes out of a formal-conjectures Lean file.

Status comes only from the attribute the file writes on the declaration.
``@[category test]`` and ``@[category API]`` are skipped: the repository
defines those as sanity checks and API lemmas, not as conjectures or
problems. A docstring is kept only when it sits immediately above that
attribute. Names inside comments are ignored.
"""

from __future__ import annotations

import re

# Lean names in this corpus include dots (`erdos_1141.variants.pollack`),
# primes, and subscripts (`not_lt₂`). Stop at the first character that cannot
# be part of a name.
_THEOREM = re.compile(
    r"^(?:(?:private|protected|public|noncomputable|nonrec|unsafe|scoped)\s+)*"
    r"(theorem|lemma)\s+(«[^»]+»|[^\s(:{]+)"
)
_CATEGORY = re.compile(
    r"\bcategory\s+(textbook|research(?:\s+open|\s+solved)?|test|API)\b"
)
_AMS = re.compile(r"\bAMS\s+(\d+[A-Z]?\d*)")
_PROOF = re.compile(
    r"(conditional\s+)?formal_proof\s+using\s+"
    r"(formal_conjectures|lean4|other_system)\s+at\s+\"([^\"]*)\""
    r"(?:\s+assuming\s+([^,\]]+))?"
)
_MD_LINK = re.compile(r"\[([^\]]+)\]\((https?://[^)\s]+)\)")
_NAMESPACE = re.compile(r"^namespace\s+([A-Za-z0-9_'.]+)\s*$")
_SECTION = re.compile(r"^(?:(?:public|private|protected)\s+)?section\b")
_END = re.compile(r"^end(?:\s+\S+)?\s*$")


def _blank_comments(text: str) -> tuple[str, list[tuple[int, str]]]:
    """Replace comments with spaces, keeping newlines.

    ``/-- ... -/`` docstrings are returned as ``(line_of_closing, text)``
    and blanked like any other comment. Block comments nest.
    """
    out = list(text)
    docs: list[tuple[int, str]] = []
    i = 0
    n = len(text)
    line = 1
    while i < n:
        if text[i] == "\n":
            line += 1
            i += 1
            continue
        if text.startswith("/--", i):
            start = i
            start_line = line
            depth = 1
            i += 3
            while i < n and depth:
                if text[i] == "\n":
                    line += 1
                elif text.startswith("/-", i):
                    depth += 1
                    i += 2
                    continue
                elif text.startswith("-/", i):
                    depth -= 1
                    if depth == 0:
                        docs.append((line, text[start + 3:i]))
                        i += 2
                        break
                    i += 2
                    continue
                i += 1
            for j in range(start, min(i, n)):
                if out[j] != "\n":
                    out[j] = " "
            continue
        if text.startswith("/-", i):
            depth = 1
            out[i] = out[i + 1] = " "
            i += 2
            while i < n and depth:
                if text[i] == "\n":
                    line += 1
                    i += 1
                    continue
                if text.startswith("/-", i):
                    depth += 1
                    out[i] = out[i + 1] = " "
                    i += 2
                    continue
                if text.startswith("-/", i):
                    depth -= 1
                    out[i] = out[i + 1] = " "
                    i += 2
                    continue
                out[i] = " "
                i += 1
            continue
        if text.startswith("--", i):
            while i < n and text[i] != "\n":
                out[i] = " "
                i += 1
            continue
        i += 1
    return "".join(out), docs


def _doc_title(doc: str) -> str:
    """A title the file itself put in ``**bold**`` at the start of the docstring."""
    for line in doc.splitlines():
        text = line.strip()
        if not text:
            continue
        match = re.match(r"^\*\*(.+?)\*\*", text)
        if match:
            title = match.group(1).strip()
            if title and len(title) <= 160:
                return title
        return ""
    return ""


def _summary(doc: str) -> str:
    parts = []
    for line in doc.splitlines():
        s = line.strip()
        if s.startswith("*") and "http" in s:
            continue
        parts.append(s)
    text = " ".join(p for p in parts if p)
    text = re.sub(r"\s+", " ", text).strip()
    if len(text) > 480:
        text = text[:480].rstrip() + "…"
    return text


def count_categories(text: str) -> int:
    blanked, _docs = _blank_comments(text)
    return len(_CATEGORY.findall(blanked))


def parse_file(text: str, path: str) -> list[dict]:
    blanked, docs = _blank_comments(text)
    lines = blanked.splitlines()
    # Docstrings keyed by the line they ended on (1-based).
    doc_at = {ln: body for ln, body in docs}
    stack: list[tuple[str, str]] = []
    found: list[dict] = []
    i = 0
    while i < len(lines):
        raw = lines[i]
        stripped = raw.strip()
        if not stripped:
            i += 1
            continue
        if _NAMESPACE.match(stripped):
            stack.append(("ns", _NAMESPACE.match(stripped).group(1)))
            i += 1
            continue
        if _SECTION.match(stripped):
            stack.append(("section", ""))
            i += 1
            continue
        if _END.match(stripped):
            if stack:
                stack.pop()
            i += 1
            continue
        if stripped.startswith("@["):
            attr, end = _read_attr(lines, i)
            cat = _CATEGORY.search(attr)
            if cat:
                thm = _next_theorem(lines, end)
                if thm is not None:
                    tline, kind, name = thm
                    doc = _doc_before(doc_at, lines, i)
                    qname = _qualify(stack, name)
                    proofs = [
                        {
                            "conditional": bool(m.group(1)),
                            "system": m.group(2),
                            "url": m.group(3),
                            "assuming": (m.group(4) or "").strip(),
                        }
                        for m in _PROOF.finditer(attr)
                    ]
                    found.append({
                        "path": path,
                        "line": tline,
                        "kind_keyword": kind,
                        "name": name,
                        "qualified": qname,
                        "category": cat.group(1),
                        "ams": _AMS.findall(attr),
                        "proofs": proofs,
                        "doc_title": _doc_title(doc) if doc else "",
                        "summary": _summary(doc) if doc else "",
                        "links": [
                            {"label": a, "url": b} for a, b in _MD_LINK.findall(doc or "")
                        ],
                        "attribute": " ".join(attr.split()),
                    })
            i = end
            continue
        i += 1
    return found


def _qualify(stack: list[tuple[str, str]], name: str) -> str:
    # A name that already contains a dot was written qualified.
    if "." in name or name.startswith("«"):
        return name
    prefix = [n for kind, n in stack if kind == "ns"]
    if not prefix:
        return name
    return ".".join(prefix + [name])


def _read_attr(lines: list[str], start: int) -> tuple[str, int]:
    buf = []
    depth = 0
    i = start
    while i < len(lines):
        buf.append(lines[i])
        for ch in lines[i]:
            if ch == "[":
                depth += 1
            elif ch == "]":
                depth -= 1
                if depth == 0:
                    return "\n".join(buf), i + 1
        i += 1
    return "\n".join(buf), len(lines)


def _next_theorem(lines: list[str], start: int):
    i = start
    while i < len(lines):
        stripped = lines[i].strip()
        if not stripped:
            i += 1
            continue
        m = _THEOREM.match(stripped)
        if m:
            return i + 1, m.group(1), m.group(2)
        # Allow a wrapped attribute's following modifiers-only gap, nothing else.
        return None
    return None


def _doc_before(doc_at: dict[int, str], lines: list[str], attr_line_idx: int) -> str:
    """The docstring that ended immediately above this attribute.

    The closing line is blank in the comment-stripped text, so a docstring
    that is separated from the attribute only by its own closing line still
    counts. A real declaration in between does not.
    """
    j = attr_line_idx - 1
    while j >= 0 and not lines[j].strip():
        if (j + 1) in doc_at:
            return doc_at[j + 1]
        j -= 1
    if j >= 0 and (j + 1) in doc_at:
        return doc_at[j + 1]
    return ""
