"""Deterministic informal-statement to Lean declaration matcher.

Scoring uses normalized names, docstring aliases, token overlap, and SQLite
FTS5 BM25. Citation overlap is a separate signal and is off during the
ground-truth benchmark so an exact Wikidata or Stacks attribute cannot
mark itself correct.

Nothing in this module writes ``status: formalized``. Candidate rows are
built only by ``candidate_record``.
"""

from __future__ import annotations

import hashlib
import json
import re
import sqlite3
from collections import defaultdict
from dataclasses import dataclass, field
from pathlib import Path
from urllib.parse import unquote

STOP = {
    "a", "an", "the", "of", "to", "and", "or", "in", "on", "for", "with",
    "by", "from", "is", "are", "was", "that", "this", "into", "over", "as",
    "at", "its", "it", "be", "if", "not", "no", "we", "our", "their",
}
KIND_WORDS = {"theorem", "lemma", "proposition", "corollary", "conjecture", "definition"}
MODIFIERS = {"public", "private", "protected", "noncomputable", "unsafe", "partial", "scoped", "local"}
DECL_KINDS = {"theorem", "lemma", "def", "abbrev", "structure", "class", "inductive", "axiom"}

WEIGHTS = {
    "alias_exact": 80.0,
    "bm25_doc": 8.0,
    "bm25_name": 8.0,
    "citation": 30.0,
    "doc_coverage": 12.0,
    "name_coverage": 25.0,
    "name_exact": 100.0,
    "title_phrase": 40.0,
}
CANDIDATE_THRESHOLD = 22.0
BM25_CAP = 15.0

_NAME_RE = re.compile(r"«[^»]+»|[A-Za-z_][\w']*(?:\.[A-Za-z_][\w']*)*")
_BOLD_RE = re.compile(r"\*\*([^*\n]{4,120})\*\*")
_NLAB_URL_RE = re.compile(r"https?://ncatlab\.org/nlab/show/([^\s)#>\]]+)", re.IGNORECASE)
_QID_RE = re.compile(r"\bQ\d+\b")
_STACKS_RE = re.compile(r"\bstacks\s+([0-9A-Z]{4})\b", re.IGNORECASE)
_WIKIDATA_ATTR_RE = re.compile(r"wikidata\s+(Q\d+)", re.IGNORECASE)
_CAMEL_RE = re.compile(r"[A-Z]+(?![a-z])|[A-Z]?[a-z]+|\d+")


@dataclass
class Decl:
    full_name: str
    kind: str
    file: str
    line: int
    doc: str
    name_tokens: list[str]
    aliases: list[str] = field(default_factory=list)
    nlab_slugs: set[str] = field(default_factory=set)
    qids: set[str] = field(default_factory=set)
    stacks: set[str] = field(default_factory=set)


def tokenize(text: str) -> list[str]:
    raw = (text or "").lower().replace("\u2019", "'").replace("\u2018", "'")
    raw = re.sub(r"'s\b", " ", raw)
    parts = re.findall(r"[a-z0-9]+", raw)
    out = []
    for part in parts:
        if part in STOP:
            continue
        if len(part) == 1 and not part.isdigit():
            continue
        out.append(part)
    return out


def token_key(text: str) -> str:
    return " ".join(tokenize(text))


def alnum_key(text: str) -> str:
    return re.sub(r"[^a-z0-9]+", "", (text or "").lower())


def split_lean_name(name: str) -> list[str]:
    tokens: list[str] = []
    for part in re.split(r"[._]+", name):
        if not part:
            continue
        pieces = _CAMEL_RE.findall(part)
        if not pieces:
            pieces = [part]
        for piece in pieces:
            lower = piece.lower()
            if lower and lower not in STOP:
                tokens.append(lower)
    return tokens


def norm_nlab_slug(slug: str) -> str:
    text = unquote(slug or "")
    text = text.split("#", 1)[0]
    text = text.replace("+", " ").replace("_", " ")
    text = text.replace("%27", "'")
    return re.sub(r"\s+", " ", text).strip().lower()


def _skip_string(text: str, i: int) -> int:
    n = len(text)
    quote = text[i]
    i += 1
    while i < n:
        if text[i] == "\\":
            i += 2
            continue
        if text[i] == quote:
            return i + 1
        i += 1
    return n


def _skip_block(text: str, i: int) -> int:
    """Skip a ``/-`` comment starting at ``i``. Comments nest."""
    n = len(text)
    depth = 0
    while i < n:
        if text.startswith("/-", i):
            depth += 1
            i += 2
            continue
        if text.startswith("-/", i):
            depth -= 1
            i += 2
            if depth == 0:
                return i
            continue
        i += 1
    return n


def _skip_attr(text: str, i: int) -> int:
    """``i`` points at ``[`` of ``@[``."""
    n = len(text)
    depth = 0
    while i < n:
        char = text[i]
        if char == "[":
            depth += 1
        elif char == "]":
            depth -= 1
            i += 1
            if depth == 0:
                return i
            continue
        elif char == '"':
            i = _skip_string(text, i)
            continue
        i += 1
    return n


def _line_of(text: str, index: int) -> int:
    return text.count("\n", 0, index) + 1


def _column_zero(text: str, index: int) -> bool:
    return index == 0 or text[index - 1] == "\n"


def _read_keyword(text: str, i: int) -> tuple[str, int] | None:
    n = len(text)
    if i >= n or not (text[i].isalpha() or text[i] == "_"):
        return None
    j = i + 1
    while j < n and (text[j].isalnum() or text[j] == "_"):
        j += 1
    return text[i:j], j


def _read_name(text: str, i: int) -> tuple[str, int] | None:
    n = len(text)
    while i < n and text[i] in " \t":
        i += 1
    if i >= n:
        return None
    if text[i] == "«":
        end = text.find("»", i + 1)
        if end < 0:
            return None
        return text[i : end + 1], end + 1
    match = _NAME_RE.match(text, i)
    if not match:
        return None
    return match.group(0), match.end()


def _full_name(stack: list[tuple[str, str]], name: str) -> str:
    """Lean ``_root_.Foo.bar`` is absolute and is not prefixed by the open namespace."""
    if name.startswith("_root_."):
        return name[len("_root_.") :]
    return _qualify(stack, name)


def _qualify(stack: list[tuple[str, str]], name: str) -> str:
    parts = [frame_name for kind, frame_name in stack if kind == "namespace" and frame_name]
    if not parts:
        return name
    prefix = ".".join(parts)
    if name == prefix or name.startswith(prefix + "."):
        return name
    return prefix + "." + name


def _pop_end(stack: list[tuple[str, str]], name: str) -> None:
    if not stack:
        return
    if not name:
        stack.pop()
        return
    if stack[-1][1] == name:
        stack.pop()
        return
    # `end Foo.Bar` closes one frame opened as `namespace Foo.Bar`,
    # or several frames whose join is Foo.Bar.
    joined: list[str] = []
    for index in range(len(stack) - 1, -1, -1):
        frame_name = stack[index][1]
        if not frame_name:
            break
        joined.append(frame_name)
        if ".".join(reversed(joined)) == name:
            del stack[index:]
            return


def extract_decls(text: str, relpath: str) -> tuple[list[Decl], str]:
    """Column-0 commands only. Returns declarations and the module doc."""
    n = len(text)
    i = 0
    stack: list[tuple[str, str]] = []
    pending_doc: str | None = None
    pending_attrs: list[str] = []
    module_docs: list[str] = []
    decls: list[Decl] = []
    doc_break = False

    def clear_pending() -> None:
        nonlocal pending_doc, doc_break
        pending_doc = None
        pending_attrs.clear()
        doc_break = False

    # `inline` keeps the command parser on the same line after `@[attr]`,
    # where the declaration is not in column 0.
    inline = False
    while i < n:
        if text[i] == "\n":
            inline = False
            i += 1
            continue
        if not _column_zero(text, i) and not inline:
            i += 1
            continue
        if text.startswith("/--", i):
            end = _skip_block(text, i)
            pending_doc = text[i + 3 : end - 2]
            pending_attrs.clear()
            i = end
            continue
        if text.startswith("/-!", i) or text.startswith("/-", i):
            end = _skip_block(text, i)
            if text.startswith("/-!", i):
                module_docs.append(text[i + 3 : max(i + 3, end - 2)])
            clear_pending()
            i = end
            continue
        if text.startswith("--", i):
            nxt = text.find("\n", i)
            i = n if nxt < 0 else nxt + 1
            continue
        if text.startswith("@[", i):
            end = _skip_attr(text, i + 1)
            pending_attrs.append(text[i:end])
            inline = True
            i = end
            continue
        while True:
            keyword = _read_keyword(text, i)
            if keyword is None:
                break
            word, after = keyword
            if word in MODIFIERS and (after >= n or text[after].isspace()):
                i = after
                while i < n and text[i] in " \t":
                    i += 1
                continue
            break
        keyword = _read_keyword(text, i)
        if keyword is None:
            # Blank lines keep a pending docstring. Any other column-0
            # text is a different command, so the docstring does not attach.
            if text[i] in " \t\r\n":
                i += 1
                continue
            clear_pending()
            nxt = text.find("\n", i)
            i = n if nxt < 0 else nxt + 1
            continue
        word, after = keyword
        rest_start = after
        while rest_start < n and text[rest_start] in " \t":
            rest_start += 1
        if word in ("namespace", "section"):
            parsed = _read_name(text, rest_start)
            frame = parsed[0] if parsed else ""
            stack.append((word, frame))
            clear_pending()
        elif word == "mutual":
            stack.append(("mutual", ""))
            clear_pending()
        elif word == "end":
            parsed = _read_name(text, rest_start)
            _pop_end(stack, parsed[0] if parsed else "")
            clear_pending()
        elif word in ("instance", "alias"):
            # Named instances and aliases are declarations. Anonymous
            # `instance :` / `instance [` lines have no lookup name.
            head = text[rest_start : rest_start + 1]
            parsed = None if head in {":", "["} else _read_name(text, rest_start)
            if parsed is not None:
                short, _ = parsed
                full = _full_name(stack, short)
                doc = " ".join((pending_doc or "").split())
                if len(doc) > 800:
                    doc = doc[:800]
                attrs = " ".join(pending_attrs)
                aliases = [item.strip() for item in _BOLD_RE.findall(pending_doc or "")]
                decl = Decl(
                    full_name=full,
                    kind=word,
                    file=relpath.replace("\\", "/"),
                    line=_line_of(text, i),
                    doc=doc,
                    name_tokens=split_lean_name(full),
                    aliases=[alias for alias in aliases if alias],
                )
                blob = attrs + "\n" + doc
                decl.qids.update(_WIKIDATA_ATTR_RE.findall(blob))
                decl.qids.update(item for item in _QID_RE.findall(attrs))
                decl.stacks.update(tag.upper() for tag in _STACKS_RE.findall(blob))
                decl.nlab_slugs.update(norm_nlab_slug(slug) for slug in _NLAB_URL_RE.findall(blob))
                decls.append(decl)
            clear_pending()
        elif word in DECL_KINDS:
            parsed = _read_name(text, rest_start)
            if parsed is not None:
                short, _ = parsed
                full = _full_name(stack, short)
                doc = " ".join((pending_doc or "").split())
                if len(doc) > 800:
                    doc = doc[:800]
                attrs = " ".join(pending_attrs)
                aliases = [item.strip() for item in _BOLD_RE.findall(pending_doc or "")]
                decl = Decl(
                    full_name=full,
                    kind=word,
                    file=relpath.replace("\\", "/"),
                    line=_line_of(text, i),
                    doc=doc,
                    name_tokens=split_lean_name(full),
                    aliases=[alias for alias in aliases if alias],
                )
                blob = attrs + "\n" + doc
                decl.qids.update(_WIKIDATA_ATTR_RE.findall(blob))
                decl.qids.update(item for item in _QID_RE.findall(attrs))
                decl.stacks.update(tag.upper() for tag in _STACKS_RE.findall(blob))
                decl.nlab_slugs.update(norm_nlab_slug(slug) for slug in _NLAB_URL_RE.findall(blob))
                decls.append(decl)
            clear_pending()
        elif word in ("example", "variable", "open", "import", "export", "section"):
            clear_pending()
        else:
            clear_pending()
        nxt = text.find("\n", i)
        i = n if nxt < 0 else nxt + 1

    module = "\n".join(module_docs)
    _assign_module_citations(decls, module)
    return decls, module


def _assign_module_citations(decls: list[Decl], module: str) -> None:
    slugs = [norm_nlab_slug(slug) for slug in _NLAB_URL_RE.findall(module)]
    for slug in slugs:
        tokens = [token for token in tokenize(slug) if token not in KIND_WORDS]
        if len(tokens) < 2 and not (len(tokens) == 1 and len(tokens[0]) >= 8):
            continue
        scored: list[tuple[float, int]] = []
        for index, decl in enumerate(decls):
            if not tokens:
                continue
            have = set(decl.name_tokens)
            covered = sum(1 for token in tokens if token in have)
            scored.append((covered / len(tokens), index))
        if not scored:
            continue
        scored.sort(key=lambda item: (-item[0], item[1]))
        best, best_index = scored[0]
        second = scored[1][0] if len(scored) > 1 else 0.0
        if best >= 0.67 and best >= second + 0.2:
            decls[best_index].nlab_slugs.add(slug)


def merge_decls(decls: list[Decl]) -> list[Decl]:
    """One row per full name. Docs and citations are unioned. First file wins."""
    order: list[str] = []
    by_name: dict[str, Decl] = {}
    for decl in decls:
        current = by_name.get(decl.full_name)
        if current is None:
            by_name[decl.full_name] = decl
            order.append(decl.full_name)
            continue
        if decl.doc and decl.doc not in current.doc:
            current.doc = (current.doc + "\n" + decl.doc)[:800]
        current.aliases.extend(alias for alias in decl.aliases if alias not in current.aliases)
        current.nlab_slugs |= decl.nlab_slugs
        current.qids |= decl.qids
        current.stacks |= decl.stacks
        for token in decl.name_tokens:
            if token not in current.name_tokens:
                current.name_tokens.append(token)
    return [by_name[name] for name in order]


class Index:
    def __init__(self, decls: list[Decl]):
        merged = merge_decls(decls)
        merged.sort(key=lambda item: (item.full_name, item.file, item.line))
        self.decls = merged
        self.by_name = {decl.full_name: decl for decl in merged}
        self.conn = sqlite3.connect(":memory:")
        self.conn.execute(
            "CREATE VIRTUAL TABLE decl_fts USING fts5(name_text, doc, tokenize='unicode61')"
        )
        self.exact: dict[str, list[int]] = defaultdict(list)
        self.aliases: dict[str, list[int]] = defaultdict(list)
        self.by_qid: dict[str, list[int]] = defaultdict(list)
        self.by_stack: dict[str, list[int]] = defaultdict(list)
        self.by_slug: dict[str, list[int]] = defaultdict(list)
        rows = []
        for index, decl in enumerate(merged):
            name_text = " ".join(decl.name_tokens)
            rows.append((index, name_text, decl.doc))
            exact = alnum_key(decl.full_name)
            short = decl.full_name.rsplit(".", 1)[-1]
            for key in {exact, alnum_key(short)}:
                if key:
                    self.exact[key].append(index)
            keys = {token_key(alias) for alias in decl.aliases}
            keys.add(token_key(decl.doc.split(".")[0][:160]) if decl.doc else "")
            for key in keys:
                if key and (len(key.split()) >= 2 or (key and len(key) >= 8)):
                    self.aliases[key].append(index)
            for qid in decl.qids:
                self.by_qid[qid].append(index)
            for tag in decl.stacks:
                self.by_stack[tag].append(index)
            for slug in decl.nlab_slugs:
                self.by_slug[slug].append(index)
        self.conn.executemany("INSERT INTO decl_fts(rowid, name_text, doc) VALUES (?,?,?)", rows)
        self.conn.commit()

    def __len__(self) -> int:
        return len(self.decls)

    def _fts(self, column: str, tokens: list[str], limit: int = 40) -> list[tuple[int, float]]:
        quoted = []
        seen: set[str] = set()
        for token in tokens:
            if token in seen or token in KIND_WORDS or len(token) < 2:
                continue
            seen.add(token)
            quoted.append('"' + token.replace('"', "") + '"')
            if len(quoted) >= 12:
                break
        if not quoted:
            return []
        expr = " OR ".join(quoted)
        # bm25() is negative; a larger positive value is a stronger match.
        query = (
            f"SELECT rowid, -bm25(decl_fts) FROM decl_fts WHERE {column} MATCH ? "
            "ORDER BY bm25(decl_fts) LIMIT ?"
        )
        try:
            return [(int(row[0]), float(row[1])) for row in self.conn.execute(query, (expr, limit))]
        except sqlite3.OperationalError:
            return []

    def rank(
        self,
        title: str,
        excerpt: str = "",
        aliases: list[str] | None = None,
        *,
        nlab_slugs: set[str] | None = None,
        qids: set[str] | None = None,
        stacks: set[str] | None = None,
        use_citation: bool = False,
        limit: int = 5,
    ) -> list[dict]:
        aliases = aliases or []
        title_tokens = tokenize(title)
        for alias in aliases:
            for token in tokenize(alias):
                if token not in title_tokens:
                    title_tokens.append(token)
        sig = title_tokens
        support = min(1.0, len(sig) / 3) if sig else 0.0
        phrase = sig
        candidates: dict[int, dict[str, float]] = {}

        def touch(index: int) -> dict[str, float]:
            slot = candidates.get(index)
            if slot is None:
                slot = {
                    "alias_exact": 0.0,
                    "bm25_doc": 0.0,
                    "bm25_name": 0.0,
                    "citation": 0.0,
                    "doc_coverage": 0.0,
                    "name_coverage": 0.0,
                    "name_exact": 0.0,
                    "title_phrase": 0.0,
                }
                candidates[index] = slot
            return slot

        query_slugs = nlab_slugs or set()
        query_qids = qids or set()
        query_stacks = {tag.upper() for tag in (stacks or set())}
        if use_citation:
            for qid in query_qids:
                for index in self.by_qid.get(qid, ()):
                    touch(index)["citation"] = 1.0
            for tag in query_stacks:
                for index in self.by_stack.get(tag, ()):
                    touch(index)["citation"] = 1.0
            for slug in query_slugs:
                for index in self.by_slug.get(slug, ()):
                    touch(index)["citation"] = 1.0
        title_alnum = alnum_key(title)
        for index in self.exact.get(title_alnum, ()):
            touch(index)["name_exact"] = 1.0
        title_alias = token_key(title)
        if title_alias:
            for index in self.aliases.get(title_alias, ()):
                touch(index)["alias_exact"] = 1.0
            for alias in aliases:
                if token_key(alias) == title_alias:
                    for index in self.aliases.get(title_alias, ()):
                        touch(index)["alias_exact"] = 1.0
        for index, score in self._fts("name_text", sig):
            slot = touch(index)
            slot["bm25_name"] = max(slot["bm25_name"], score)
        doc_tokens = sig + tokenize(excerpt)[:40]
        for index, score in self._fts("doc", doc_tokens):
            slot = touch(index)
            slot["bm25_doc"] = max(slot["bm25_doc"], score)

        ranked: list[tuple[float, str, int, dict[str, float]]] = []
        for index, signals in candidates.items():
            decl = self.decls[index]
            if sig:
                name_have = set(decl.name_tokens)
                doc_have = set(tokenize(decl.doc))
                signals["name_coverage"] = sum(1 for token in sig if token in name_have) / len(sig)
                signals["doc_coverage"] = sum(1 for token in sig if token in doc_have) / len(sig)
                doc_tokens_kept = tokenize(decl.doc)
                if len(phrase) >= 2 or (len(phrase) == 1 and len(phrase[0]) >= 8):
                    if _phrase_in(phrase, doc_tokens_kept) or _phrase_in(phrase, decl.name_tokens):
                        signals["title_phrase"] = 1.0
            if use_citation:
                if query_qids & decl.qids or query_stacks & decl.stacks or query_slugs & decl.nlab_slugs:
                    signals["citation"] = 1.0
            score = (
                WEIGHTS["name_exact"] * signals["name_exact"]
                + WEIGHTS["alias_exact"] * signals["alias_exact"]
                + WEIGHTS["title_phrase"] * signals["title_phrase"]
                + WEIGHTS["name_coverage"] * signals["name_coverage"] * support
                + WEIGHTS["doc_coverage"] * signals["doc_coverage"] * support
                + WEIGHTS["bm25_name"] * min(signals["bm25_name"], BM25_CAP) / BM25_CAP
                + WEIGHTS["bm25_doc"] * min(signals["bm25_doc"], BM25_CAP) / BM25_CAP
                + (WEIGHTS["citation"] * signals["citation"] if use_citation else 0.0)
            )
            ranked.append((score, decl.full_name, index, signals))
        ranked.sort(key=lambda item: (-item[0], item[1]))
        out = []
        for score, _name, index, signals in ranked[:limit]:
            decl = self.decls[index]
            out.append(
                {
                    "kind": decl.kind,
                    "lean_file": decl.file,
                    "lean_line": decl.line,
                    "lean_name": decl.full_name,
                    "score": round(score, 4),
                    "signals": {key: round(value, 4) for key, value in sorted(signals.items())},
                }
            )
        return out


def _phrase_in(phrase: list[str], tokens: list[str]) -> bool:
    if not phrase or len(phrase) > len(tokens):
        return False
    width = len(phrase)
    for start in range(0, len(tokens) - width + 1):
        if tokens[start : start + width] == phrase:
            return True
    return False


def candidate_record(
    informal_id: str,
    source: str,
    title: str,
    url: str,
    matches: list[dict],
) -> dict:
    """A candidate row. Status is fixed; this cannot record a formalization."""
    return {
        "candidate_matches": matches,
        "informal_id": informal_id,
        "source": source,
        "status": "candidate",
        "title": title,
        "url": url,
    }


def verified_record(source_row: dict) -> dict:
    """Copy an exact-ID formalization. Refuses anything that is not already formalized."""
    if source_row.get("status") != "formalized":
        raise ValueError("verified records must already be status formalized")
    if "candidate_matches" in source_row:
        raise ValueError("verified records cannot carry candidate_matches")
    decls = [name for name in source_row.get("lean_declarations") or [] if name]
    if not decls and source_row.get("lean_declaration"):
        decls = [source_row["lean_declaration"]]
    if not decls:
        raise ValueError("verified records need a Lean declaration id")
    return {
        "catalog": source_row.get("catalog") or "",
        "informal_id": source_row.get("literature_id") or source_row.get("informal_id"),
        "lean_declaration": decls[0],
        "lean_declarations": decls,
        "lean_file": source_row.get("lean_file") or "",
        "lean_line": source_row.get("lean_line") or 0,
        "literature_id": source_row.get("literature_id") or "",
        "mathlib_commit": source_row.get("mathlib_commit") or "",
        "source": source_row.get("catalog") or source_row.get("source") or "",
        "status": "formalized",
        "title": source_row.get("title") or "",
        "url": source_row.get("page_url") or source_row.get("url") or "",
    }


def held_out(literature_id: str) -> bool:
    digest = hashlib.sha256(literature_id.encode("utf-8")).digest()
    return digest[0] % 2 == 1


def retrieval_metrics(rows: list[tuple[list[str], list[str]]]) -> dict:
    """Each row is ``(ranked lean names, relevant lean names)``.

    Precision@k is ``|relevant ∩ top k| / k``. Recall@k is
    ``|relevant ∩ top k| / |relevant|``. Both are macro-averaged.
    """
    usable: list[tuple[list[str], list[str]]] = []
    for ranked, relevant in rows:
        rel = [name for name in relevant if name]
        if rel:
            usable.append((ranked, rel))
    if not usable:
        return {
            "pairs": 0,
            "precision_at_1": 0.0,
            "precision_at_5": 0.0,
            "recall_at_5": 0.0,
            "relevant_in_top1": 0,
            "relevant_in_top5": 0,
        }
    top1 = 0
    top5 = 0
    recall = 0.0
    for ranked, rel in usable:
        rel_set = set(rel)
        hit1 = len(rel_set & set(ranked[:1]))
        hit5 = len(rel_set & set(ranked[:5]))
        top1 += hit1
        top5 += hit5
        recall += hit5 / len(rel_set)
    n = len(usable)
    return {
        "pairs": n,
        "precision_at_1": top1 / n,
        "precision_at_5": top5 / (5 * n),
        "recall_at_5": recall / n,
        "relevant_in_top1": top1,
        "relevant_in_top5": top5,
    }


def iter_mathlib_files(mathlib: Path):
    root = mathlib / "Mathlib"
    for path in sorted(root.rglob("*.lean")):
        yield path.relative_to(mathlib).as_posix(), path.read_text(encoding="utf-8", errors="replace")


def load_mathlib_index(mathlib: Path) -> Index:
    decls: list[Decl] = []
    for relpath, text in iter_mathlib_files(mathlib):
        found, _module = extract_decls(text, relpath)
        decls.extend(found)
    return Index(decls)


def query_from_literature(row: dict) -> tuple[str, str, list[str], set[str], set[str]]:
    """Text fields only. Lean declaration names are not part of the query."""
    title = row.get("title") or ""
    excerpt = row.get("statement_excerpt") or ""
    section = row.get("section_title") or ""
    if section and section.lower() not in title.lower():
        excerpt = (section + ". " + excerpt).strip()
    decls = [name for name in row.get("lean_declarations") or [] if name]
    if row.get("lean_declaration"):
        decls.append(row["lean_declaration"])
    for name in decls:
        if name and name in excerpt:
            excerpt = excerpt.replace(name, " ")
        if name and name in title:
            title = title.replace(name, " ")
    stacks: set[str] = set()
    literature_id = row.get("literature_id") or ""
    if literature_id.startswith("stacks:"):
        tag = literature_id.split(":", 1)[1]
        if re.fullmatch(r"[0-9A-Z]{4}", tag):
            stacks.add(tag)
    qids: set[str] = set()
    if literature_id.startswith("wikidata:"):
        qid = literature_id.split(":", 1)[1]
        if re.fullmatch(r"Q\d+", qid):
            qids.add(qid)
    label = row.get("label") or ""
    if re.fullmatch(r"Q\d+", label):
        qids.add(label)
    return title, excerpt, [], qids, stacks
