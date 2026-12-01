"""Pull theorem-like environments out of LaTeX source and ar5iv HTML.

The text that comes back is the source span (comments removed, ``\\label``
lifted into its own field). Environments whose name is not one of the six
schema types, and is not a ``\\newtheorem`` alias of one, are ignored.
"""

from __future__ import annotations

import re
from html.parser import HTMLParser

from arxiv_theorems.schema import (
    ENV_TYPE_SET,
    MIN_STATEMENT_CHARS,
    env_from_heading,
    normalize_space,
    parse_msc_codes,
)

_NEWTHEOREM = re.compile(
    r"\\newtheorem\*?\s*\{([^}]+)\}\s*(?:\[[^\]]*\]\s*)?\{([^}]+)\}",
    re.IGNORECASE,
)
_SUBJCLASS = re.compile(
    r"\\(?:subjclass|MSC|msc)\s*(?:\[[^\]]*\]\s*)?\{([^}]*)\}",
    re.IGNORECASE,
)
_ENV_TOKEN = re.compile(r"\\(begin|end)\{([^}]+)\}")
_LABEL = re.compile(r"\\label\{([^}]*)\}")

# LateXML / ar5iv class tokens observed on real HTML, plus the unabbreviated
# forms the same converter emits for other environments.
_CLASS_TO_ENV = {
    "ltx_theorem_theorem": "theorem",
    "ltx_theorem_lemma": "lemma",
    "ltx_theorem_proposition": "proposition",
    "ltx_theorem_prop": "proposition",
    "ltx_theorem_corollary": "corollary",
    "ltx_theorem_cor": "corollary",
    "ltx_theorem_conjecture": "conjecture",
    "ltx_theorem_conj": "conjecture",
    "ltx_theorem_definition": "definition",
    "ltx_theorem_defn": "definition",
}


def strip_latex_comments(source: str) -> str:
    """Drop ``%`` comments. A backslash escapes the next character, including ``\\%``."""
    out: list[str] = []
    index = 0
    length = len(source)
    while index < length:
        char = source[index]
        if char == "\\" and index + 1 < length:
            out.append(source[index : index + 2])
            index += 2
            continue
        if char == "%":
            while index < length and source[index] != "\n":
                index += 1
            continue
        out.append(char)
        index += 1
    return "".join(out)


def theorem_aliases(source: str) -> dict[str, str]:
    """Map ``\\newtheorem{thm}{Theorem}`` environment names onto schema types."""
    aliases: dict[str, str] = {}
    for env_name, printed in _NEWTHEOREM.findall(source):
        printed_word = printed.strip().split(" ", 1)[0].strip("*.,:").lower() if printed.strip() else ""
        if printed_word in ENV_TYPE_SET:
            aliases[env_name.strip().lower()] = printed_word
    return aliases


def subject_classes(source: str) -> list[str]:
    codes: list[str] = []
    seen: set[str] = set()
    for block in _SUBJCLASS.findall(source):
        for code in parse_msc_codes(block):
            if code not in seen:
                seen.add(code)
                codes.append(code)
    return codes


def _optional_argument(source: str, start: int) -> tuple[str, int]:
    index = start
    length = len(source)
    while index < length and source[index] in " \t\r\n":
        index += 1
    if index >= length or source[index] != "[":
        return "", index if index <= length else start
    depth = 0
    body_at = index + 1
    while index < length:
        if source[index] == "[":
            depth += 1
        elif source[index] == "]":
            depth -= 1
            if depth == 0:
                return source[body_at:index].strip(), index + 1
        index += 1
    return "", start


def _env_type_for(name: str, aliases: dict[str, str]) -> str | None:
    base = name[:-1] if name.endswith("*") else name
    key = base.strip().lower()
    if key in aliases:
        return aliases[key]
    if key in ENV_TYPE_SET:
        return key
    return None


def extract_latex_environments(
    source: str,
    *,
    aliases: dict[str, str] | None = None,
) -> list[dict[str, str]]:
    """Return statement dicts with keys env_type, name, label, statement_text.

    ``msc_codes`` is attached as a list on each dict when the same source
    contains ``\\subjclass``. Callers that scan several files should pass the
    combined alias map and overwrite ``msc_codes`` with the union.
    """
    cleaned = strip_latex_comments(source)
    alias_map = theorem_aliases(cleaned)
    if aliases:
        alias_map = {**alias_map, **aliases}
    msc_codes = subject_classes(cleaned)
    found: list[dict[str, str]] = []
    frames: list[dict] = []
    for token in _ENV_TOKEN.finditer(cleaned):
        kind = token.group(1)
        raw_name = token.group(2).strip()
        env_type = _env_type_for(raw_name, alias_map)
        base = raw_name[:-1] if raw_name.endswith("*") else raw_name
        if kind == "begin" and env_type:
            option, body_start = _optional_argument(cleaned, token.end())
            frames.append(
                {
                    "name": base,
                    "env_type": env_type,
                    "option": option,
                    "body_start": body_start,
                }
            )
            continue
        if kind == "end" and frames and frames[-1]["name"] == base and env_type:
            frame = frames.pop()
            body = cleaned[frame["body_start"] : token.start()]
            label_match = _LABEL.search(body)
            label = label_match.group(1).strip() if label_match else ""
            body = _LABEL.sub("", body)
            text = body.strip()
            if len(text) < MIN_STATEMENT_CHARS or not re.search(r"[A-Za-z0-9]", text):
                continue
            found.append(
                {
                    "env_type": frame["env_type"],
                    "name": frame["option"],
                    "label": label,
                    "statement_text": text,
                    "msc_codes": list(msc_codes),
                }
            )
    return found


def env_from_ar5iv_class(class_attr: str) -> str | None:
    for token in class_attr.split():
        env_type = _CLASS_TO_ENV.get(token)
        if env_type:
            return env_type
    return None


class _Ar5ivParser(HTMLParser):
    """Collect ``ltx_theorem_*`` blocks, preferring the TeX annotation."""

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.stack: list[dict] = []
        self.frames: list[dict] = []
        self.results: list[dict] = []
        self.skip_until = 0

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        self._push(tag, attrs, startend=False)

    def handle_startendtag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        self._push(tag, attrs, startend=True)

    def _push(self, tag: str, attrs: list[tuple[str, str | None]], *, startend: bool) -> None:
        attr = {key: value or "" for key, value in attrs}
        classes = attr.get("class", "")
        class_tokens = classes.split()
        tag_name = tag.lower()
        entry = {
            "tag": tag_name,
            "title": "ltx_title" in class_tokens,
            "tagspan": any(token.startswith("ltx_tag") for token in class_tokens),
            "math": tag_name == "math" or "ltx_Math" in class_tokens or "ltx_math" in class_tokens,
            "annotation": tag_name == "annotation" and "x-tex" in attr.get("encoding", ""),
            "break": tag_name == "br",
        }
        self.stack.append(entry)
        if tag_name in ("script", "style") and not self.skip_until:
            self.skip_until = len(self.stack)
        env_type = env_from_ar5iv_class(classes) if tag_name in ("div", "section", "article") else None
        if env_type and not self.skip_until:
            self.frames.append(
                {
                    "env": env_type,
                    "depth": len(self.stack),
                    "html_id": attr.get("id", ""),
                    "chunks": [],
                    "title_chunks": [],
                    "in_title": 0,
                    "in_tag": 0,
                    "math": 0,
                    "annotation": False,
                }
            )
        elif self.frames and not self.skip_until:
            frame = self.frames[-1]
            if entry["title"]:
                frame["in_title"] += 1
            if entry["tagspan"]:
                frame["in_tag"] += 1
            if entry["math"]:
                frame["math"] += 1
            if entry["annotation"]:
                frame["annotation"] = True
            if entry["break"]:
                self._append_text(frame, " ")
        if startend:
            self.handle_endtag(tag)

    def handle_endtag(self, tag: str) -> None:
        tag_name = tag.lower()
        if not self.stack:
            return
        if self.stack[-1]["tag"] != tag_name:
            # LateXML is usually well nested. A mismatch drops the stack down
            # to the matching open tag when one exists, and otherwise ignores
            # the stray closer so a theorem frame cannot swallow the page.
            for index in range(len(self.stack) - 1, -1, -1):
                if self.stack[index]["tag"] == tag_name:
                    while len(self.stack) > index + 1:
                        self._pop()
                    break
            else:
                return
        self._pop()

    def _pop(self) -> None:
        if self.frames and self.frames[-1]["depth"] == len(self.stack):
            self._finish()
        if not self.stack:
            return
        closed = self.stack.pop()
        if self.skip_until and len(self.stack) < self.skip_until:
            self.skip_until = 0
        if self.frames:
            frame = self.frames[-1]
            if closed["title"]:
                frame["in_title"] = max(0, frame["in_title"] - 1)
            if closed["tagspan"]:
                frame["in_tag"] = max(0, frame["in_tag"] - 1)
            if closed["math"]:
                frame["math"] = max(0, frame["math"] - 1)
            if closed["annotation"]:
                frame["annotation"] = False

    def handle_data(self, data: str) -> None:
        if not self.frames or self.skip_until:
            return
        frame = self.frames[-1]
        if frame["annotation"]:
            tex = data.strip()
            if not tex:
                return
            if not (tex.startswith("$") or tex.startswith("\\(") or tex.startswith("\\[")):
                tex = f"${tex}$"
            self._append_text(frame, tex)
            return
        if frame["math"] or frame["in_tag"]:
            return
        self._append_text(frame, data)

    def _append_text(self, frame: dict, text: str) -> None:
        if frame["in_title"] and not frame["in_tag"]:
            frame["title_chunks"].append(text)
        elif not frame["in_title"]:
            frame["chunks"].append(text)

    def _finish(self) -> None:
        frame = self.frames.pop()
        text = normalize_space("".join(frame["chunks"]))
        title = normalize_space("".join(frame["title_chunks"])).strip(" .:")
        if title.startswith("(") and title.endswith(")"):
            title = title[1:-1].strip()
        name = ""
        if title:
            parsed_env, parsed_name = env_from_heading(title)
            if parsed_env == frame["env"]:
                name = parsed_name
            elif parsed_env is None:
                name = title
        if len(text) < MIN_STATEMENT_CHARS or not re.search(r"[A-Za-z0-9]", text):
            return
        self.results.append(
            {
                "env_type": frame["env"],
                "name": name,
                "label": "",
                "statement_text": text,
                "html_id": frame["html_id"],
            }
        )


def extract_ar5iv_html(html: str) -> list[dict[str, str]]:
    parser = _Ar5ivParser()
    parser.feed(html)
    parser.close()
    return parser.results
