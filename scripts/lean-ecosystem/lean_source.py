"""Source extraction of user-facing Lean 4 declarations.

This is the ``extraction_method: "source"`` path. It never reads ``.olean``
files and never reports ``sorryAx``. ``has_sorry`` is the identifier ``sorry``
or ``sorryAx`` in the declaration body (after ``:=`` or ``where``), outside
comments and strings.

A project is extracted entirely with this module or entirely from oleans.
The two are not combined in one project's records.
"""

from __future__ import annotations

import re
import unicodedata
from dataclasses import dataclass, field

DECL_KEYWORDS = (
    "theorem",
    "lemma",
    "def",
    "structure",
    "class",
    "inductive",
    "abbrev",
)
MODIFIERS = {
    "private",
    "protected",
    "public",
    "noncomputable",
    "unsafe",
    "partial",
    "local",
    "scoped",
}
SKIP_KEYWORDS = {
    "namespace",
    "section",
    "end",
    "mutual",
    "import",
    "export",
    "open",
    "variable",
    "variables",
    "universe",
    "universes",
    "set_option",
    "attribute",
    "instance",
    "axiom",
    "opaque",
    "example",
    "syntax",
    "macro",
    "elab",
    "macro_rules",
    "notation",
    "infix",
    "infixl",
    "infixr",
    "prefix",
    "postfix",
    "module",
    "initialize",
    "derive",
    "deriving",
    "declare_syntax_cat",
    "add_decl_doc",
    "include",
    "omit",
    "run_cmd",
    "run_elab",
    "run_meta",
}

_IDENT_RE = re.compile(r"«[^»]+»|[^\W\d][\w']*[!?']*", re.UNICODE)
_SORRY_RE = re.compile(r"\b(?:sorryAx|sorry)\b")
_DOC_RE = re.compile(r"/--(?P<body>.*?)-\/", re.DOTALL)


@dataclass
class Decl:
    name: str
    kind: str
    line: int
    docstring: str
    signature: str
    has_sorry: bool
    module: str = ""
    file_path: str = ""
    extraction_method: str = "source"

    def as_dict(self) -> dict:
        return {
            "name": self.name,
            "kind": self.kind,
            "module": self.module,
            "file_path": self.file_path,
            "line": self.line,
            "docstring": self.docstring,
            "signature": self.signature,
            "has_sorry": self.has_sorry,
            "extraction_method": self.extraction_method,
        }


@dataclass
class _Frame:
    kind: str  # ns | section | mutual
    name: str = ""


def mask_comments_and_strings(text: str) -> str:
    """Replace comments and string literals with spaces, keeping newlines."""
    out = list(text)
    n = len(text)
    i = 0

    def blank(a: int, b: int) -> None:
        for k in range(a, min(b, n)):
            if out[k] != "\n":
                out[k] = " "

    while i < n:
        c = text[i]
        if c == "-" and i + 1 < n and text[i + 1] == "-":
            j = text.find("\n", i)
            if j < 0:
                j = n
            blank(i, j)
            i = j
            continue
        if c == "/" and i + 1 < n and text[i + 1] == "-":
            j = i + 2
            depth = 1
            while j < n and depth:
                if text.startswith("/-", j):
                    depth += 1
                    j += 2
                elif text.startswith("-/", j):
                    depth -= 1
                    j += 2
                else:
                    j += 1
            blank(i, j)
            i = j
            continue
        if c == '"':
            interp = i >= 2 and text[i - 1] == "!" and text[i - 2].isalpha()
            j = i + 1
            brace = 0
            while j < n:
                ch = text[j]
                if ch == "\\" and j + 1 < n:
                    j += 2
                    continue
                if interp and ch == "{" and (j == 0 or text[j - 1] != "\\"):
                    brace += 1
                    j += 1
                    continue
                if interp and ch == "}" and brace:
                    brace -= 1
                    j += 1
                    continue
                if ch == '"' and brace == 0:
                    j += 1
                    break
                if ch == "\n" and brace == 0 and not interp:
                    break
                j += 1
            blank(i, j)
            i = j
            continue
        i += 1
    return "".join(out)


def _is_ident_char(c: str) -> bool:
    if c in {"_", "'", "!", "?"}:
        return True
    cat = unicodedata.category(c)
    return cat.startswith("L") or cat.startswith("N")


def _line_kind(masked_line: str) -> str:
    if not masked_line.strip():
        return "blank"
    if masked_line[0] not in " \t":
        return "code"
    return "cont"


def _split_groups(original: str, masked: str) -> list[tuple[int, str]]:
    o_lines = original.splitlines()
    m_lines = masked.splitlines()
    if len(m_lines) < len(o_lines):
        m_lines += [""] * (len(o_lines) - len(m_lines))
    groups: list[tuple[int, list[str]]] = []
    cur: list[tuple[int, str, str]] = []
    seen_code = False

    def flush_before_code() -> None:
        nonlocal cur, seen_code
        preamble: list[tuple[int, str, str]] = []
        while cur and cur[-1][2] != "code" and cur[-1][2] != "cont":
            preamble.append(cur.pop())
        preamble.reverse()
        if cur:
            start = cur[0][0]
            text = "\n".join(item[1] for item in cur)
            groups.append((start, text))
        cur = preamble
        seen_code = False

    for idx, o_line in enumerate(o_lines):
        m_line = m_lines[idx]
        kind = _line_kind(m_line)
        line_no = idx + 1
        if kind == "code" and seen_code:
            flush_before_code()
            cur.append((line_no, o_line, kind))
            seen_code = True
        else:
            if kind == "blank" and not cur:
                continue
            cur.append((line_no, o_line, kind))
            if kind == "code":
                seen_code = True
    if cur and seen_code:
        start = cur[0][0]
        # drop a pure trailing preamble with no code — already required seen_code
        text = "\n".join(item[1] for item in cur)
        groups.append((start, text))
    return [(start, text) for start, text in groups]


def _skip_ws(s: str, i: int) -> int:
    while i < len(s) and s[i].isspace():
        i += 1
    return i


def _skip_attrs(s: str, i: int) -> int:
    i = _skip_ws(s, i)
    while i < len(s) and s[i] == "@":
        if i + 1 < len(s) and s[i + 1] == "[":
            depth = 0
            while i < len(s):
                if s[i] == "[":
                    depth += 1
                elif s[i] == "]":
                    depth -= 1
                    if depth == 0:
                        i += 1
                        break
                i += 1
        else:
            break
        i = _skip_ws(s, i)
    return i


def _read_ident(s: str, i: int) -> tuple[str, int] | None:
    m = _IDENT_RE.match(s, i)
    if not m:
        return None
    return m.group(0).strip("«»"), m.end()


def _read_dotted_name(s: str, i: int) -> tuple[str, bool, int] | None:
    i = _skip_ws(s, i)
    absolute = False
    if s.startswith("_root_.", i):
        absolute = True
        i += len("_root_.")
    parts: list[str] = []
    while True:
        got = _read_ident(s, i)
        if not got:
            break
        parts.append(got[0])
        i = got[1]
        if i < len(s) and s[i] == "." and not s.startswith(".{", i) and not s.startswith("..", i):
            nxt = i + 1
            if nxt < len(s) and (_IDENT_RE.match(s, nxt) or s.startswith("_root_", nxt)):
                i = nxt
                continue
        break
    if not parts:
        return None
    # universe levels .{u, v}
    if s.startswith(".{", i):
        depth = 0
        j = i
        while j < len(s):
            if s[j] == "{":
                depth += 1
            elif s[j] == "}":
                depth -= 1
                if depth == 0:
                    j += 1
                    break
            j += 1
        i = j
    return ".".join(parts), absolute, i


def _first_keyword(masked: str) -> tuple[str, int] | None:
    i = _skip_attrs(masked, 0)
    while True:
        i = _skip_ws(masked, i)
        got = _read_ident(masked, i)
        if not got:
            return None
        word, j = got
        if word in MODIFIERS:
            i = j
            continue
        return word, i


def _depth_delta(ch: str) -> int:
    if ch in "([{⟨":
        return 1
    if ch in ")]}⟩":
        return -1
    return 0


def _find_sig_end(masked: str, i: int) -> int | None:
    """Index of ':=' or 'where' at delimiter depth 0, or None."""
    depth = 0
    while i < len(masked):
        if depth == 0 and masked.startswith(":=", i):
            return i
        if depth == 0 and masked.startswith("where", i):
            before = i == 0 or not _is_ident_char(masked[i - 1])
            after_i = i + 5
            after = after_i >= len(masked) or not _is_ident_char(masked[after_i])
            if before and after:
                return i
        depth += _depth_delta(masked[i])
        if depth < 0:
            depth = 0
        i += 1
    return None


def _body_has_sorry(masked_body: str) -> bool:
    return _SORRY_RE.search(masked_body) is not None


def _doc_before(original: str, keyword_at: int) -> str:
    best = ""
    for m in _DOC_RE.finditer(original):
        if m.end() <= keyword_at:
            best = m.group("body")
        else:
            break
    text = best.strip()
    # drop a leading space that Lean's doc-comment convention leaves
    lines = text.splitlines()
    return "\n".join(line[1:] if line.startswith(" ") else line for line in lines).strip()


def _collapse(s: str) -> str:
    return re.sub(r"\s+", " ", s).strip()


def _parse_one_decl(
    original: str,
    masked: str,
    keyword: str,
    keyword_at: int,
    ns: list[str],
    line_base: int,
) -> Decl | None:
    name_at = keyword_at + len(keyword)
    parsed = _read_dotted_name(masked, name_at)
    if not parsed:
        return None
    declared, absolute, after_name = parsed
    sig_end = _find_sig_end(masked, after_name)
    if sig_end is None:
        signature_raw = original[after_name:]
        body_masked = ""
    else:
        signature_raw = original[after_name:sig_end]
        # body starts after ':=' (2 chars) or 'where' (5)
        if masked.startswith(":=", sig_end):
            body_from = sig_end + 2
        else:
            body_from = sig_end + 5
        body_masked = masked[body_from:]
    if absolute or declared.startswith("_root_."):
        full = declared[len("_root_.") :] if declared.startswith("_root_.") else declared
    else:
        prefix = ".".join(ns)
        full = f"{prefix}.{declared}" if prefix else declared
    # line of the keyword: line_base is the group's first line (1-based)
    line = line_base + original[:keyword_at].count("\n")
    sig = _collapse(signature_raw)
    if len(sig) > 800:
        sig = sig[:800] + "…"
    doc = _doc_before(original, keyword_at)
    if len(doc) > 2000:
        doc = doc[:2000] + "…"
    return Decl(
        name=full,
        kind=keyword,
        line=line,
        docstring=doc,
        signature=sig,
        has_sorry=_body_has_sorry(body_masked),
    )


def _apply_end(frames: list[_Frame], name: str | None) -> None:
    if not frames:
        return
    if not name:
        if frames[-1].kind in {"section", "mutual"}:
            frames.pop()
        elif frames[-1].kind == "ns":
            frames.pop()
        return
    if frames[-1].kind == "section" and frames[-1].name == name:
        frames.pop()
        return
    parts = name.split(".")
    if (
        len(frames) >= len(parts)
        and all(
            frames[-len(parts) + i].kind == "ns" and frames[-len(parts) + i].name == parts[i]
            for i in range(len(parts))
        )
    ):
        del frames[-len(parts) :]
        return
    frames.pop()


def _ns_names(frames: list[_Frame]) -> list[str]:
    return [f.name for f in frames if f.kind == "ns"]


def _decls_in_group(
    original: str,
    masked: str,
    line_base: int,
    frames: list[_Frame],
) -> list[Decl]:
    kw = _first_keyword(masked)
    if kw is None:
        return []
    word, at = kw
    if word == "namespace":
        parsed = _read_dotted_name(masked, at + len(word))
        if parsed:
            for part in parsed[0].split("."):
                if part:
                    frames.append(_Frame("ns", part))
        return []
    if word == "section":
        parsed = _read_dotted_name(masked, at + len(word))
        frames.append(_Frame("section", parsed[0] if parsed else ""))
        return []
    if word == "end":
        parsed = _read_dotted_name(masked, at + len(word))
        _apply_end(frames, parsed[0] if parsed else None)
        return []
    if word == "mutual":
        frames.append(_Frame("mutual"))
        decls: list[Decl] = []
        # declarations inside the mutual block sit at depth 0 after `mutual`
        rest_from = at + len(word)
        decls.extend(_scan_decls(original[rest_from:], masked[rest_from:], line_base + original[:rest_from].count("\n"), frames))
        # the matching `end` may be inside this group
        if frames and frames[-1].kind == "mutual":
            frames.pop()
        return decls
    if word in DECL_KEYWORDS:
        if re.search(r"\bprivate\b", masked[:at]):
            # `private` declarations are not part of the module's public surface.
            return []
        decl = _parse_one_decl(original, masked, word, at, _ns_names(frames), line_base)
        return [decl] if decl else []
    return []


def _scan_decls(original: str, masked: str, line_base: int, frames: list[_Frame]) -> list[Decl]:
    """Find declaration keywords at depth 0 inside an already-open mutual block."""
    decls: list[Decl] = []
    i = 0
    depth = 0
    n = len(masked)
    while i < n:
        ch = masked[i]
        if depth == 0 and (_IDENT_RE.match(masked, i) or masked.startswith("_", i)):
            got = _read_ident(masked, i)
            if got:
                word, j = got
                prev_ok = i == 0 or not _is_ident_char(masked[i - 1])
                if prev_ok and word in DECL_KEYWORDS:
                    if re.search(r"\bprivate\b", masked[max(0, i - 80) : i]):
                        i = _skip_until_sibling(masked, j)
                        continue
                    decl = _parse_one_decl(original, masked, word, i, _ns_names(frames), line_base)
                    if decl:
                        decls.append(decl)
                    # skip this declaration's body so its tactics are not re-parsed
                    sig_end = _find_sig_end(masked, j)
                    if sig_end is None:
                        i = n
                        break
                    i = sig_end
                    # consume until depth returns to 0 AND we would be at a
                    # sibling; the caller group ends at `end`, so just continue
                    # scanning at depth 0 after the header. Body tokens can
                    # contain `:=` but not sibling decls at depth 0 if we
                    # raise depth... tactics are not bracketed. Stop the body
                    # at the next depth-0 decl keyword or `end`.
                    i = _skip_until_sibling(masked, sig_end)
                    continue
                if prev_ok and word == "end":
                    parsed = _read_dotted_name(masked, j)
                    _apply_end(frames, parsed[0] if parsed else None)
                    return decls
        depth += _depth_delta(ch)
        if depth < 0:
            depth = 0
        i += 1
    return decls


def _skip_until_sibling(masked: str, i: int) -> int:
    depth = 0
    if masked.startswith(":=", i):
        i += 2
    elif masked.startswith("where", i):
        i += 5
    n = len(masked)
    while i < n:
        if depth == 0:
            got = _read_ident(masked, i) if not masked[i].isspace() else None
            if got:
                word, _j = got
                prev_ok = i == 0 or not _is_ident_char(masked[i - 1])
                if prev_ok and (word in DECL_KEYWORDS or word == "end"):
                    return i
        depth += _depth_delta(masked[i])
        if depth < 0:
            depth = 0
        i += 1
    return i


def parse_lean(text: str, *, file_path: str = "", module: str = "") -> list[Decl]:
    """Extract user-facing declarations from one Lean source file."""
    if text.startswith("\ufeff"):
        text = text[1:]
    masked = mask_comments_and_strings(text)
    frames: list[_Frame] = []
    decls: list[Decl] = []
    for line_base, group in _split_groups(text, masked):
        # Re-mask the group so offsets match the group string. The group is a
        # slice of the file; masking again is cheap and keeps indexes aligned.
        gmask = mask_comments_and_strings(group)
        decls.extend(_decls_in_group(group, gmask, line_base, frames))
    for d in decls:
        d.file_path = file_path
        d.module = module
    return decls


def module_name_from_path(rel_posix: str) -> str:
    path = rel_posix[:-5] if rel_posix.endswith(".lean") else rel_posix
    return path.replace("/", ".")
