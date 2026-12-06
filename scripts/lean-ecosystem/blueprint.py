"""LeanBlueprint ``\\lean`` / ``\\leanok`` / ``\\uses`` tags.

Tags are read from ``blueprint/**/*.tex`` and from ``*.lean`` sources. Prime
Number Theorem+ keeps the blueprint commands in the Lean files that
``\\inputleanmodule`` pulls in; the other projects keep them in ``blueprint/``.
"""

from __future__ import annotations

import re
from dataclasses import dataclass, field
from pathlib import Path

_LEAN_RE = re.compile(r"\\lean\{([^{}]*)\}")
_USES_RE = re.compile(r"\\uses\{([^{}]*)\}", re.DOTALL)
_LEANOK_RE = re.compile(r"\\leanok\b")
_CMD_RE = re.compile(
    r"\\(?:lean\{[^{}]*\}|uses\{[^{}]*\}|leanok|label\{[^{}]*\}|[A-Za-z]+)"
)


@dataclass
class BlueprintNode:
    lean_names: list[str]
    uses: list[str] = field(default_factory=list)
    leanok: bool = False
    source: str = ""
    line: int = 0
    text: str = ""


def _split_names(raw: str) -> list[str]:
    parts = []
    for piece in raw.replace("\n", " ").split(","):
        name = piece.strip().strip("{}").strip()
        if name and not name.startswith("\\"):
            parts.append(name)
    return parts


def _excerpt(raw: str, start: int, end: int) -> str:
    window = raw[end : end + 700]
    window = _CMD_RE.sub(" ", window)
    window = window.replace("{", " ").replace("}", " ")
    window = re.sub(r"\s+", " ", window).strip()
    return window[:500]


def parse_blueprint_text(text: str, source: str) -> list[BlueprintNode]:
    matches = list(_LEAN_RE.finditer(text))
    nodes: list[BlueprintNode] = []
    for i, m in enumerate(matches):
        nxt = matches[i + 1].start() if i + 1 < len(matches) else len(text)
        # uses/leanok between this \\lean and the next one belong to this node.
        # Also accept a \\uses that sits in the 200 characters before \\lean
        # when it is not already claimed by the previous node.
        region = text[m.end() : nxt]
        pre = text[max(0, m.start() - 250) : m.start()]
        uses = _split_names(" ".join(_USES_RE.findall(region)))
        if not uses:
            uses = _split_names(" ".join(_USES_RE.findall(pre)))
        leanok = _LEANOK_RE.search(region) is not None or _LEANOK_RE.search(pre) is not None
        line = text[: m.start()].count("\n") + 1
        nodes.append(
            BlueprintNode(
                lean_names=_split_names(m.group(1)),
                uses=uses,
                leanok=leanok,
                source=source,
                line=line,
                text=_excerpt(text, m.start(), m.end()),
            )
        )
    return nodes


def count_commands(root: Path) -> dict[str, int]:
    """Raw occurrences, including tags the node parser could not close."""
    lean = uses = leanok = 0
    for path in root.rglob("*"):
        if not path.is_file() or path.suffix not in {".tex", ".lean"}:
            continue
        if any(part in {".git", ".lake", "blueprint-verso"} for part in path.parts):
            continue
        text = path.read_text(encoding="utf-8", errors="replace")
        lean += text.count("\\lean{")
        uses += text.count("\\uses{")
        leanok += text.count("\\leanok")
    return {"lean": lean, "leanok": leanok, "uses": uses}


def collect_blueprint(root: Path) -> list[BlueprintNode]:
    nodes: list[BlueprintNode] = []
    files: list[Path] = []
    bp = root / "blueprint"
    if bp.is_dir():
        files.extend(p for p in bp.rglob("*.tex") if ".git" not in p.parts)
    for p in root.rglob("*.lean"):
        if any(part in {".git", ".lake", "blueprint-verso"} for part in p.parts):
            continue
        files.append(p)
    for path in files:
        try:
            text = path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        if "\\lean{" not in text and "\\uses{" not in text and "\\leanok" not in text:
            continue
        rel = path.relative_to(root).as_posix()
        nodes.extend(parse_blueprint_text(text, rel))
    return nodes


def index_nodes(nodes: list[BlueprintNode]) -> dict[str, dict]:
    """Map a Lean name mentioned in ``\\lean{...}`` to merged link data."""
    acc: dict[str, dict] = {}
    for node in nodes:
        for name in node.lean_names:
            slot = acc.setdefault(
                name,
                {"leanok": False, "uses": [], "text": [], "sources": []},
            )
            slot["leanok"] = slot["leanok"] or node.leanok
            for u in node.uses:
                if u not in slot["uses"]:
                    slot["uses"].append(u)
            if node.text and node.text not in slot["text"]:
                slot["text"].append(node.text)
            ref = f"{node.source}:{node.line}"
            if ref not in slot["sources"]:
                slot["sources"].append(ref)
    return acc


def link_declaration(name: str, index: dict[str, dict]) -> dict | None:
    if name in index:
        return index[name]
    short = name.rsplit(".", 1)[-1]
    if short in index and short != name:
        return index[short]
    # unique suffix: the blueprint name is a suffix of exactly one decl, handled
    # by the caller when it builds the reverse map. Here only exact / short.
    return None
