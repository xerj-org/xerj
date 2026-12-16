#!/usr/bin/env python3
"""Build the math literature bridge: Stacks, Wikidata, and the 100 theorems.

Every record is copied from a source file or a query response. A Lean link is
recorded only when a Mathlib attribute or an official list names that exact
id. Titles are the source's own titles. Nothing is filled in by similarity.

Inputs (all pinned):
  Stacks Project checkout (tags/tags + chapter .tex)
  Mathlib at 02a839bc624a28155c9f37ede1e7945c955633f4
    docs/100.yaml, docs/1000.yaml, and @[stacks]/@[wikidata] in Mathlib/**/*.lean
  Wikidata SPARQL: instance of theorem (Q65943) or conjecture (Q319141)

Stacks statement excerpts are the Stacks Project's text (GFDL-1.2). They are
capped and attributed; they are not relicensed. Wikidata labels and
descriptions are CC0. The 100 / 1000 lists are Mathlib's Apache-2.0 files.
"""

from __future__ import annotations

import argparse
import json
import re
import shutil
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import defaultdict
from pathlib import Path

import yaml

MATHLIB_COMMIT = "02a839bc624a28155c9f37ede1e7945c955633f4"
USER_AGENT = (
    "XerjLiteratureBridge/1.0 "
    "(https://github.com/xerj-org/xerj; one-shot catalog join)"
)
TARGET_KINDS = ("theorem", "lemma", "proposition", "definition")
EXCERPT_CHARS = 480
STACKS_BUCKETS = 4
WIKIDATA_BUCKETS = 8
HUNDRED_PER_SHARD = 25
WD_THEOREM = "Q65943"
WD_CONJECTURE = "Q319141"

# Populated by scan_mathlib and checked before any shard is written.
SANITY_STACKS = {
    "08YG": "SpectralSpace",
    "001B": "CategoryTheory.Functor",
    "00DV": "Submodule.eq_smul_of_le_smul_of_le_jacobson",
}


def http_json(url: str, timeout: int = 180, attempts: int = 3) -> dict:
    last = None
    for n in range(attempts):
        req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT, "Accept": "application/json"})
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                return json.loads(resp.read().decode("utf-8"))
        except urllib.error.HTTPError as e:
            last = e
            if e.code == 429 or e.code >= 500:
                time.sleep(15 * (n + 1))
                continue
            raise
        except (urllib.error.URLError, TimeoutError) as e:
            last = e
            time.sleep(10 * (n + 1))
    raise RuntimeError(f"GET {url} failed: {last}")


def sparql(query: str) -> dict:
    url = "https://query.wikidata.org/sparql?" + urllib.parse.urlencode({"query": query})
    req = urllib.request.Request(
        url,
        headers={"User-Agent": USER_AGENT, "Accept": "application/sparql-results+json"},
    )
    last = None
    for n in range(3):
        try:
            with urllib.request.urlopen(req, timeout=180) as resp:
                return json.loads(resp.read().decode("utf-8"))
        except urllib.error.HTTPError as e:
            last = e
            if e.code == 429 or e.code >= 500:
                time.sleep(20 * (n + 1))
                continue
            raise
        except (urllib.error.URLError, TimeoutError) as e:
            last = e
            time.sleep(15 * (n + 1))
    raise RuntimeError(f"SPARQL failed: {last}")


def probe(url: str) -> dict:
    """One request. The status is recorded; a refusal is not retried into a crawl."""
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT}, method="GET")
    try:
        with urllib.request.urlopen(req, timeout=25) as resp:
            return {"url": url, "http_status": resp.status, "content_type": resp.headers.get("Content-Type", "")}
    except urllib.error.HTTPError as e:
        return {"url": url, "http_status": e.code, "error": str(e.reason)}
    except Exception as e:  # noqa: BLE001 — the probe must record whatever the network did
        return {"url": url, "http_status": None, "error": f"{type(e).__name__}: {e}"}


# ── Mathlib attributes ──────────────────────────────────────────────────────

_MODIFIERS = (
    r"(?:public|private|protected|noncomputable|unsafe|partial|meta|scoped|nonrec)"
)
_MODIFIER_ONLY_RE = re.compile(rf"^(?:{_MODIFIERS})(?:\s+{_MODIFIERS})*\s*$")
_NS_RE = re.compile(r"^namespace\s+(\S+)\s*$")
_SECTION_RE = re.compile(
    r"^(?:(?:public|private|protected|noncomputable|meta)\s+)*section(?:\s+(\S+))?\s*$"
)
_END_RE = re.compile(r"^end(?:\s+(\S+))?\s*$")
_STACKS_RE = re.compile(r"stacks\s+([0-9A-Z]{4})\b")
_WD_RE = re.compile(r"wikidata\s+(Q\d+)\b")


def mask_lean_comments(text: str) -> str:
    out: list[str] = []
    i = 0
    n = len(text)
    while i < n:
        c = text[i]
        if c == '"':
            out.append(c)
            i += 1
            while i < n:
                out.append(text[i])
                if text[i] == "\\" and i + 1 < n:
                    out.append(text[i + 1])
                    i += 2
                    continue
                if text[i] == '"':
                    i += 1
                    break
                i += 1
            continue
        if c == "-" and i + 1 < n and text[i + 1] == "-":
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
            continue
        if c == "/" and i + 1 < n and text[i + 1] == "-":
            depth = 1
            out.append("  ")
            i += 2
            while i < n and depth:
                if text[i] == "\n":
                    out.append("\n")
                    i += 1
                    continue
                if text.startswith("/-", i):
                    depth += 1
                    out.append("  ")
                    i += 2
                    continue
                if text.startswith("-/", i):
                    depth -= 1
                    out.append("  ")
                    i += 2
                    continue
                out.append(" ")
                i += 1
            continue
        out.append(c)
        i += 1
    return "".join(out)


def qualify(stack: list[tuple[str, str]], local: str) -> str:
    parts = [name for kind, name in stack if kind == "ns" and name]
    if not parts:
        return local
    prefix = ".".join(parts)
    if local == prefix or local.startswith(prefix + "."):
        return local
    return prefix + "." + local


def _pop_end(stack: list[tuple[str, str]], name: str | None) -> None:
    if not stack:
        return
    if name is None:
        stack.pop()
        return
    if stack[-1][0] == "section" and stack[-1][1] in (name, ""):
        stack.pop()
        return
    if stack[-1][0] == "ns" and (stack[-1][1] == name or stack[-1][1].endswith("." + name)):
        stack.pop()
        return
    # A named `end` closes that namespace even if a section was left open.
    for i in range(len(stack) - 1, -1, -1):
        kind, nm = stack[i]
        if kind == "ns" and (nm == name or nm.endswith("." + name)):
            del stack[i:]
            return


def _drop_paren(text: str) -> str:
    if not text.startswith("("):
        return text
    depth = 0
    for i, ch in enumerate(text):
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth == 0:
                return text[i + 1 :].strip()
    return ""


def parse_decl(raw: str, stack: list[tuple[str, str]]) -> str | None:
    """Source declaration the attribute sits on.

    A named declaration is the qualified name. `instance : Ty` and
    `instance (binders) : Ty` have no source name; the recorded spelling is
    the instance head, not an invented internal identifier.
    """
    s = re.sub(rf"^(?:{_MODIFIERS}\s+)+", "", raw.strip())
    named = re.match(
        r"(?:theorem|lemma|def|abbrev|class|structure|inductive|axiom|opaque)\s+(\S+)",
        s,
    )
    if named:
        local = named.group(1).rstrip(":")
        if local.startswith("_root_."):
            return local[len("_root_.") :]
        return qualify(stack, local)
    if not s.startswith("instance"):
        return None
    s = s[len("instance") :].strip()
    if s.startswith("(priority"):
        s = _drop_paren(s)
    if re.match(r"[A-Za-z_]", s):
        local = s.split()[0].rstrip(":")
        if local.startswith("_root_."):
            return local[len("_root_.") :]
        return qualify(stack, local)
    if ":" not in s:
        return None
    head = s.split(":", 1)[1]
    head = re.split(r"\s+(?::=|where)(?=\s|$)", head, maxsplit=1)[0].strip()
    if not head:
        return None
    return "instance : " + re.sub(r"\s+", " ", head)[:180]


def consume_attrs(lines: list[str], start: int) -> tuple[list[str], list[str], str, int]:
    """Read an attribute block starting at `lines[start]`.

    A `@[` block may run over several lines (`to_dual` docstrings, a
    `noncomputable` is not part of this — only the brackets). Returns the
    stacks tags, wikidata ids, the code that follows the closing bracket on
    the last line, and that line's index.
    """
    tags: list[str] = []
    wids: list[str] = []
    depth = 0
    span: list[str] = []
    rest: list[str] = []
    j = start
    while j < len(lines):
        piece = lines[j]
        k = 0
        if j == start:
            at = piece.find("@[")
            if at < 0:
                return [], [], piece.strip(), start
            rest.append(piece[:at])
            k = at
        while k < len(piece):
            if depth == 0:
                if piece.startswith("@[", k):
                    depth = 1
                    span = ["@["]
                    k += 2
                    continue
                rest.append(piece[k])
                k += 1
                continue
            ch = piece[k]
            span.append(ch)
            if ch == "[":
                depth += 1
            elif ch == "]":
                depth -= 1
                if depth == 0:
                    blob = "".join(span)
                    tags.extend(_STACKS_RE.findall(blob))
                    wids.extend(_WD_RE.findall(blob))
                    span = []
            k += 1
        if depth == 0:
            return tags, wids, "".join(rest).strip(), j
        j += 1
        rest = []
    return tags, wids, "", max(start, j - 1)


def scan_mathlib(mathlib: Path) -> dict:
    """Exact @[stacks] / @[wikidata] links, plus a name → location index."""
    stacks: dict[str, list[dict]] = defaultdict(list)
    wikidata: dict[str, list[dict]] = defaultdict(list)
    decls: dict[str, list[dict]] = defaultdict(list)
    attr_lines = 0
    orphans = 0
    orphan_notes: list[str] = []

    def note(where: str) -> None:
        nonlocal orphans
        orphans += 1
        if len(orphan_notes) < 30:
            orphan_notes.append(where)
    held_s: list[str] = []
    held_w: list[str] = []
    files = sorted((mathlib / "Mathlib").rglob("*.lean"))
    for path in files:
        rel = path.relative_to(mathlib).as_posix()
        masked = mask_lean_comments(path.read_text(encoding="utf-8", errors="replace"))
        stack: list[tuple[str, str]] = []
        held_s = []
        held_w = []
        lines = masked.splitlines()
        idx = 0
        while idx < len(lines):
            lineno = idx + 1
            raw = lines[idx].strip()
            if not raw:
                idx += 1
                continue
            if "@[" not in raw and _NS_RE.match(raw):
                if held_s or held_w:
                    note(f"{rel}:{lineno} before namespace {raw} S{held_s} W{held_w}")
                    held_s, held_w = [], []
                stack.append(("ns", _NS_RE.match(raw).group(1)))
                idx += 1
                continue
            if "@[" not in raw and _END_RE.match(raw):
                if held_s or held_w:
                    note(f"{rel}:{lineno} before end {raw} S{held_s} W{held_w}")
                    held_s, held_w = [], []
                _pop_end(stack, _END_RE.match(raw).group(1))
                idx += 1
                continue
            attr_cmd = re.match(r"^attribute\s+\[([^\]]*)\]\s+(\S+)", raw)
            if attr_cmd and "@[" not in raw:
                tags = _STACKS_RE.findall(attr_cmd.group(1))
                wids = _WD_RE.findall(attr_cmd.group(1))
                local = attr_cmd.group(2)
                if tags or wids:
                    attr_lines += 1
                    full = qualify(stack, local)
                    loc = {"name": full, "file": rel, "line": lineno}
                    decls[full].append({"file": rel, "line": lineno})
                    for tag in tags:
                        stacks[tag].append(loc)
                    for qid in wids:
                        wikidata[qid].append(loc)
                idx += 1
                continue
            if "@[" in raw:
                tags, wids, rest, last = consume_attrs(lines, idx)
                idx = last + 1
                lineno = last + 1
                if tags or wids:
                    attr_lines += 1
                if not rest:
                    held_s.extend(tags)
                    held_w.extend(wids)
                    continue
                raw = rest
            else:
                tags, wids = [], []
                idx += 1
            if _SECTION_RE.match(raw):
                if held_s or held_w or tags or wids:
                    note(f"{rel}:{lineno} before section {raw[:80]} S{held_s + tags} W{held_w + wids}")
                    held_s, held_w = [], []
                m = _SECTION_RE.match(raw)
                stack.append(("section", m.group(1) or ""))
                continue
            full = parse_decl(raw, stack)
            if (
                full is None
                and (held_s or held_w or tags)
                and raw.rstrip().endswith(":")
                and re.match(rf"^(?:{_MODIFIERS}\s+)*instance\b", raw)
                and idx < len(lines)
            ):
                # `instance [binders] :` with the type on the following line.
                full = parse_decl(raw + " " + lines[idx].strip(), stack)
                if full:
                    idx += 1
            if full:
                loc = {"name": full, "file": rel, "line": lineno}
                if not full.startswith("instance : "):
                    decls[full].append({"file": rel, "line": lineno})
                for tag in held_s + tags:
                    stacks[tag].append(loc)
                for qid in held_w + wids:
                    wikidata[qid].append(loc)
                held_s, held_w = [], []
                continue
            if tags or wids:
                held_s.extend(tags)
                held_w.extend(wids)
                continue
            if (held_s or held_w) and _MODIFIER_ONLY_RE.match(raw):
                continue
            if held_s or held_w:
                note(f"{rel}:{lineno} {raw[:140]} S{held_s} W{held_w}")
                held_s, held_w = [], []
        if held_s or held_w:
            note(f"{rel}:eof S{held_s} W{held_w}")
    def _uniq(groups: dict[str, list[dict]]) -> dict[str, list[dict]]:
        out = {}
        for key in sorted(groups):
            seen = set()
            rows = []
            for row in groups[key]:
                ident = (row["name"], row["file"], row["line"])
                if ident in seen:
                    continue
                seen.add(ident)
                rows.append(row)
            rows.sort(key=lambda r: (r["file"], r["line"], r["name"]))
            out[key] = rows
        return out

    return {
        "stacks": _uniq(stacks),
        "wikidata": _uniq(wikidata),
        "decls": {k: v for k, v in decls.items()},
        "attr_lines": attr_lines,
        "orphans": orphans,
        "orphan_notes": orphan_notes,
        "lean_files": len(files),
    }


def resolve_decl(decls: dict, name: str) -> list[dict]:
    """File locations for an official declaration name.

    Only an equal qualified name counts. A unique suffix such as
    `Valuation.norm_add_le` for the list's `norm_add_le` is a different
    declaration, so it is not a link. The caller keeps the list's spelling
    either way.
    """
    hits = decls.get(name) or []
    return [{"name": name, "file": h["file"], "line": h["line"]} for h in hits]


# ── Stacks Project ──────────────────────────────────────────────────────────

def mask_tex_comments(text: str) -> str:
    out: list[str] = []
    i = 0
    n = len(text)
    while i < n:
        if text[i] == "\\" and i + 1 < n:
            out.append(text[i : i + 2])
            i += 2
            continue
        if text[i] == "%":
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
            continue
        out.append(text[i])
        i += 1
    return "".join(out)


def _brace(text: str, i: int) -> tuple[str, int]:
    """text[i] is `{`. Return the inside and the index after the close."""
    depth = 0
    j = i
    while j < len(text):
        if text[j] == "\\" and j + 1 < len(text):
            j += 2
            continue
        if text[j] == "{":
            depth += 1
        elif text[j] == "}":
            depth -= 1
            if depth == 0:
                return text[i + 1 : j], j + 1
        j += 1
    return text[i + 1 :], len(text)


def _bracket(text: str, i: int) -> tuple[str, int]:
    """text[i] is `[`. Brace-aware, so a title may contain brackets via braces."""
    depth_brace = 0
    j = i + 1
    while j < len(text):
        if text[j] == "\\" and j + 1 < len(text):
            j += 2
            continue
        if text[j] == "{":
            depth_brace += 1
        elif text[j] == "}":
            depth_brace = max(0, depth_brace - 1)
        elif text[j] == "]" and depth_brace == 0:
            return text[i + 1 : j], j + 1
        j += 1
    return text[i + 1 :], len(text)


def _clean_ws(text: str) -> str:
    return re.sub(r"\s+", " ", text).strip()


def _strip_envs(body: str, names: tuple[str, ...]) -> str:
    for name in names:
        begin = "\\begin{" + name + "}"
        end = "\\end{" + name + "}"
        while True:
            a = body.find(begin)
            if a < 0:
                break
            b = body.find(end, a + len(begin))
            if b < 0:
                body = body[:a]
                break
            body = body[:a] + " " + body[b + len(end) :]
    return body


def _excerpt(body: str) -> str:
    body = _strip_envs(body, ("reference", "history", "proof", "slogan"))
    body = re.sub(r"\\label\{[^}]*\}", " ", body)
    body = _clean_ws(body)
    if len(body) <= EXCERPT_CHARS:
        return body
    cut = body.rfind(" ", 0, EXCERPT_CHARS)
    if cut < EXCERPT_CHARS // 2:
        cut = EXCERPT_CHARS
    return body[:cut].rstrip() + "…"


def extract_tex_envs(text: str) -> dict[str, dict]:
    """label → {env_title, section_title, excerpt, kind} for the four kinds."""
    text = mask_tex_comments(text)
    found: dict[str, dict] = {}
    section = ""
    i = 0
    n = len(text)
    while i < n:
        if text.startswith("\\section", i) or text.startswith("\\subsection", i) or text.startswith("\\subsubsection", i):
            brace = text.find("{", i, i + 40)
            if brace != -1:
                title, i = _brace(text, brace)
                section = _clean_ws(title)
                continue
        if text.startswith("\\begin{", i):
            brace = i + len("\\begin")
            if brace < n and text[brace] == "{":
                kind, after = _brace(text, brace)
                if kind in TARGET_KINDS:
                    env_title = ""
                    j = after
                    while j < n and text[j] in " \t\n":
                        j += 1
                    if j < n and text[j] == "[":
                        env_title, j = _bracket(text, j)
                        env_title = _clean_ws(env_title)
                    end = "\\end{" + kind + "}"
                    begin = "\\begin{" + kind + "}"
                    depth = 1
                    k = j
                    while k < n and depth:
                        bpos = text.find(begin, k)
                        epos = text.find(end, k)
                        if epos < 0:
                            k = n
                            break
                        if bpos != -1 and bpos < epos:
                            depth += 1
                            k = bpos + len(begin)
                            continue
                        depth -= 1
                        if depth == 0:
                            body = text[j:epos]
                            k = epos + len(end)
                            break
                        k = epos + len(end)
                    else:
                        body = text[j:k]
                    labels = re.findall(r"\\label\{([^}]+)\}", body)
                    prefer = [lab for lab in labels if lab.startswith(kind + "-")]
                    label = prefer[0] if prefer else (labels[0] if labels else "")
                    if label and label not in found:
                        found[label] = {
                            "kind": kind,
                            "env_title": env_title,
                            "section_title": section,
                            "excerpt": _excerpt(body),
                        }
                    i = k
                    continue
        i += 1
    return found


def load_stacks(stacks_root: Path) -> tuple[list[dict], dict]:
    tags_path = stacks_root / "tags" / "tags"
    stems = sorted(
        (p.stem for p in stacks_root.glob("*.tex")),
        key=len,
        reverse=True,
    )
    rows = []
    skipped_comment = 0
    bad = 0
    for line in tags_path.read_text(encoding="utf-8", errors="replace").splitlines():
        raw = line.strip()
        if not raw or raw.startswith("#"):
            if raw.startswith("#") and re.match(r"#[0-9A-Z]{4},", raw):
                skipped_comment += 1
            continue
        if "," not in raw:
            bad += 1
            continue
        tag, full = raw.split(",", 1)
        tag = tag.strip()
        full = full.strip()
        if not re.fullmatch(r"[0-9A-Z]{4}", tag):
            bad += 1
            continue
        stem = kind = name = None
        for candidate in stems:
            pref = candidate + "-"
            if full.startswith(pref):
                rest = full[len(pref) :]
                if "-" in rest:
                    kind, name = rest.split("-", 1)
                else:
                    kind, name = rest, ""
                stem = candidate
                break
        if stem is None or kind not in TARGET_KINDS:
            continue
        rows.append(
            {
                "tag": tag,
                "full_label": full,
                "stem": stem,
                "kind": kind,
                "name": name,
                "label": f"{kind}-{name}" if name else kind,
            }
        )
    envs: dict[tuple[str, str], dict] = {}
    for path in sorted(stacks_root.glob("*.tex")):
        extracted = extract_tex_envs(path.read_text(encoding="utf-8", errors="replace"))
        for label, info in extracted.items():
            envs[(path.stem, label)] = info
    enriched = 0
    for row in rows:
        info = envs.get((row["stem"], row["label"]))
        if not info:
            row["env_title"] = ""
            row["section_title"] = ""
            row["excerpt"] = ""
            continue
        enriched += 1
        row["env_title"] = info["env_title"]
        row["section_title"] = info["section_title"]
        row["excerpt"] = info["excerpt"]
    stats = {
        "tags_file": str(tags_path),
        "target_tags": len(rows),
        "envs_joined": enriched,
        "envs_missing": len(rows) - enriched,
        "deactivated_tag_lines": skipped_comment,
        "unparsed_tag_lines": bad,
        "tex_files": len(list(stacks_root.glob("*.tex"))),
    }
    return rows, stats


def stacks_title(row: dict) -> str:
    if row["env_title"]:
        return row["env_title"]
    human = row["name"].replace("-", " ").strip()
    if row["section_title"] and (human.isupper() or len(human) <= 3):
        return row["section_title"]
    if human:
        return human
    return row["section_title"] or row["tag"]


# ── Wikidata and the official lists ─────────────────────────────────────────

def qid_of(uri: str) -> str:
    return uri.rstrip("/").rsplit("/", 1)[-1]


def fetch_wikidata_theorems() -> tuple[dict[str, dict], dict]:
    query = """
SELECT ?item ?itemLabel ?itemDescription ?cls ?msc ?proofwiki ?eom WHERE {
  VALUES ?cls { wd:Q65943 wd:Q319141 }
  ?item wdt:P31 ?cls .
  OPTIONAL { ?item wdt:P3285 ?msc }
  OPTIONAL { ?item wdt:P6781 ?proofwiki }
  OPTIONAL { ?item wdt:P7554 ?eom }
  SERVICE wikibase:label { bd:serviceParam wikibase:language "en". }
}
"""
    note = {"endpoint": "https://query.wikidata.org/sparql", "classes": [WD_THEOREM, WD_CONJECTURE]}
    try:
        data = sparql(query)
    except Exception as e:  # noqa: BLE001
        note["error"] = str(e)
        note["fallback"] = "1000.yaml Q-IDs and Mathlib @[wikidata] targets that are also in that file"
        return {}, note
    items: dict[str, dict] = {}
    for row in data["results"]["bindings"]:
        qid = qid_of(row["item"]["value"])
        rec = items.setdefault(
            qid,
            {
                "qid": qid,
                "title": row.get("itemLabel", {}).get("value", qid),
                "description": row.get("itemDescription", {}).get("value", ""),
                "kinds": set(),
                "msc": set(),
                "proofwiki": set(),
                "eom": set(),
            },
        )
        cls = qid_of(row["cls"]["value"])
        if cls == WD_THEOREM:
            rec["kinds"].add("theorem")
        elif cls == WD_CONJECTURE:
            rec["kinds"].add("conjecture")
        if "msc" in row:
            rec["msc"].add(row["msc"]["value"])
        if "proofwiki" in row:
            rec["proofwiki"].add(row["proofwiki"]["value"])
        if "eom" in row:
            rec["eom"].add(row["eom"]["value"])
        label = row.get("itemLabel", {}).get("value", "")
        if label and label != qid:
            rec["title"] = label
        desc = row.get("itemDescription", {}).get("value", "")
        if desc and not desc.startswith("Q"):
            rec["description"] = desc
    note["rows"] = len(data["results"]["bindings"])
    note["items"] = len(items)
    return items, note


def _claim_strings(claims: dict, prop: str) -> list[str]:
    out = []
    for row in claims.get(prop, []):
        value = row.get("mainsnak", {}).get("datavalue", {}).get("value")
        if isinstance(value, str):
            out.append(value)
        elif isinstance(value, dict) and "id" in value:
            out.append(value["id"])
    return out


def enrich_missing_qids(items: dict[str, dict], qids: list[str], titles: dict[str, str]) -> dict:
    missing = [q for q in qids if q not in items]
    fetched = 0
    errors = []
    for i in range(0, len(missing), 20):
        batch = missing[i : i + 20]
        url = (
            "https://www.wikidata.org/w/api.php?action=wbgetentities&format=json"
            "&props=labels|descriptions|claims&languages=en&ids=" + "|".join(batch)
        )
        try:
            data = http_json(url, timeout=60)
        except Exception as e:  # noqa: BLE001
            errors.append(str(e))
            for qid in batch:
                items[qid] = {
                    "qid": qid,
                    "title": titles.get(qid, qid),
                    "description": "",
                    "kinds": set(),
                    "msc": set(),
                    "proofwiki": set(),
                    "eom": set(),
                    "label_source": "1000.yaml" if qid in titles else "id-only",
                }
            continue
        for qid in batch:
            entity = data.get("entities", {}).get(qid, {})
            if entity.get("missing") == "":
                items[qid] = {
                    "qid": qid,
                    "title": titles.get(qid, qid),
                    "description": "",
                    "kinds": set(),
                    "msc": set(),
                    "proofwiki": set(),
                    "eom": set(),
                    "label_source": "1000.yaml" if qid in titles else "missing-entity",
                }
                continue
            label = entity.get("labels", {}).get("en", {}).get("value") or titles.get(qid, qid)
            desc = entity.get("descriptions", {}).get("en", {}).get("value", "")
            claims = entity.get("claims", {})
            kinds = set()
            for cls in _claim_strings(claims, "P31"):
                if cls == WD_THEOREM:
                    kinds.add("theorem")
                elif cls == WD_CONJECTURE:
                    kinds.add("conjecture")
            items[qid] = {
                "qid": qid,
                "title": label,
                "description": desc,
                "kinds": kinds,
                "msc": set(_claim_strings(claims, "P3285")),
                "proofwiki": set(_claim_strings(claims, "P6781")),
                "eom": set(_claim_strings(claims, "P7554")),
                "label_source": "wikidata-api",
            }
            fetched += 1
        time.sleep(0.4)
    return {"api_fetched": fetched, "api_errors": errors, "not_in_sparql": len(missing)}


def load_yaml_lists(mathlib: Path) -> tuple[dict, dict]:
    hundred = yaml.safe_load((mathlib / "docs" / "100.yaml").read_text(encoding="utf-8"))
    plus = yaml.safe_load((mathlib / "docs" / "1000.yaml").read_text(encoding="utf-8"))
    return hundred, plus


def yaml_decls(entry: dict) -> list[str]:
    if not isinstance(entry, dict):
        return []
    out = []
    decl = entry.get("decl")
    if isinstance(decl, str) and decl.strip():
        out.append(decl.strip())
    decls = entry.get("decls")
    if isinstance(decls, str) and decls.strip():
        out.append(decls.strip())
    elif isinstance(decls, list):
        for item in decls:
            if isinstance(item, str) and item.strip():
                out.append(item.strip())
    seen = set()
    uniq = []
    for name in out:
        if name not in seen:
            seen.add(name)
            uniq.append(name)
    return uniq


# ── Records ─────────────────────────────────────────────────────────────────

def _locs_from(rows: list[dict]) -> tuple[str, int, list[str], list[str]]:
    names = []
    paths = []
    for row in rows:
        if row["name"] not in names:
            names.append(row["name"])
        path = f"{row['file']}:{row['line']}" if row.get("file") else ""
        if path and path not in paths:
            paths.append(path)
    primary = names[0] if names else ""
    primary_file = ""
    primary_line = 0
    if rows:
        primary_file = rows[0].get("file") or ""
        primary_line = rows[0].get("line") or 0
    return primary, primary_line if primary_file else 0, names, paths


def blank_record() -> dict:
    return {
        "literature_id": "",
        "title": "",
        "catalog": "",
        "kind": "",
        "status": "missing",
        "lean_declaration": "",
        "lean_declarations": [],
        "lean_file": "",
        "lean_line": 0,
        "lean_paths": [],
        "evidence_type": "",
        "msc": "",
        "chapter": "",
        "section_title": "",
        "label": "",
        "statement_excerpt": "",
        "page_url": "",
        "mathlib_commit": MATHLIB_COMMIT,
        "in_1000_plus": False,
        "proofwiki_id": "",
        "eom_id": "",
        "body_text": "",
    }


def finish(rec: dict) -> dict:
    parts = [
        rec["title"],
        rec["section_title"],
        rec["kind"],
        rec["label"],
        rec["chapter"],
        rec["msc"],
        rec["status"],
        rec["statement_excerpt"],
        " ".join(rec["lean_declarations"]),
    ]
    # Curly apostrophes glue "Sylow's" into one token the query "Sylow" misses.
    # The displayed title keeps the source spelling. The search body splits them.
    folded = "\n".join(p for p in parts if p)
    rec["body_text"] = folded.translate(
        str.maketrans({"\u2019": " ", "\u2018": " ", "\u02bc": " ", "'": " "})
    )
    return rec


def shard_for(rec: dict) -> str:
    # `xerj code` keeps two hits per source file. A section file that holds
    # both statuses lets the two highest missing rows crowd out the formalized
    # one. The status letter gives each side its own file inside the section.
    side = "f" if rec["status"] == "formalized" else "m"
    if rec["catalog"] == "stacks":
        tag = rec["label_id"]
        bucket = int(tag, 36) % STACKS_BUCKETS
        return f"stacks-{tag[:2].lower()}-{bucket}-{side}"
    if rec["catalog"] == "wikidata":
        msc = rec["msc"].split(" ")[0] if rec["msc"] else ""
        m = re.match(r"(\d{2})", msc)
        sec = m.group(1) if m else "na"
        qid = rec["label_id"]
        bucket = int(qid[1:]) % WIKIDATA_BUCKETS
        return f"wikidata-{sec}-{bucket}-{side}"
    number = int(rec["label_id"])
    return f"hundred-{(number - 1) // HUNDRED_PER_SHARD:02d}-{side}"


def build_records(stacks_rows, stacks_links, wd_items, wd_links, hundred, plus, decls) -> tuple[list[dict], dict]:
    records = []
    # Stacks. A tag is formalized exactly when Mathlib's attribute names it.
    for row in stacks_rows:
        links = stacks_links.get(row["tag"], [])
        primary, line, names, paths = _locs_from(links)
        rec = blank_record()
        rec.update(
            {
                "literature_id": f"stacks:{row['tag']}",
                "title": stacks_title(row),
                "catalog": "stacks",
                "kind": row["kind"],
                "status": "formalized" if links else "missing",
                "lean_declaration": primary,
                "lean_declarations": names,
                "lean_file": links[0]["file"] if links else "",
                "lean_line": line,
                "lean_paths": paths,
                "evidence_type": "stacks_attribute" if links else "",
                "chapter": row["stem"],
                "section_title": row["section_title"],
                "label": row["label"],
                "statement_excerpt": row["excerpt"],
                "page_url": f"https://stacks.math.columbia.edu/tag/{row['tag']}",
                "label_id": row["tag"],
            }
        )
        records.append(finish(rec))

    plus_titles = {}
    plus_decls = {}
    for key, entry in plus.items():
        if not isinstance(key, str) or not re.fullmatch(r"Q\d+", key):
            continue
        plus_titles[key] = entry.get("title") if isinstance(entry, dict) else ""
        plus_decls[key] = yaml_decls(entry if isinstance(entry, dict) else {})

    # Wikidata theorems/conjectures, plus every 1000-plus Q-ID (the official
    # list), joined only on the Q-ID.
    qids = set(wd_items) | set(plus_decls)
    outside = sorted(set(wd_links) - qids)
    for qid in sorted(qids, key=lambda q: int(q[1:])):
        item = wd_items.get(qid) or {
            "title": plus_titles.get(qid) or qid,
            "description": "",
            "kinds": set(),
            "msc": set(),
            "proofwiki": set(),
            "eom": set(),
        }
        attr = wd_links.get(qid, [])
        extra = []
        for name in plus_decls.get(qid, []):
            located = resolve_decl(decls, name)
            if located:
                extra.extend(located)
            else:
                extra.append({"name": name, "file": "", "line": 0})
        # Attribute names win; a 1000-plus name is added only when it is not
        # already one of those attribute declarations.
        attr_names = {row["name"] for row in attr}
        merged = list(attr)
        for row in extra:
            if row["name"] not in attr_names and row["name"] not in {r["name"] for r in merged}:
                merged.append(row)
        primary, line, names, paths = _locs_from([r for r in merged if r.get("file")] or merged)
        # _locs_from on rows that lack a file still returns the name. Rebuild
        # explicitly so a name with no file is kept and the primary file is
        # the first located declaration.
        names = []
        paths = []
        primary_file = ""
        primary_line = 0
        for row in merged:
            if row["name"] not in names:
                names.append(row["name"])
            if row.get("file"):
                path = f"{row['file']}:{row['line']}"
                if path not in paths:
                    paths.append(path)
                if not primary_file:
                    primary_file = row["file"]
                    primary_line = row["line"]
        if attr:
            evidence = "wikidata_attribute"
        elif plus_decls.get(qid):
            evidence = "curated_1000"
        else:
            evidence = ""
        kinds = sorted(item["kinds"])
        kind = "+".join(kinds) if kinds else ("listed" if qid in plus_decls else "")
        title = item.get("title") or plus_titles.get(qid) or qid
        if title == qid and plus_titles.get(qid):
            title = plus_titles[qid]
        msc = " ".join(sorted(item.get("msc") or []))
        rec = blank_record()
        rec.update(
            {
                "literature_id": f"wikidata:{qid}",
                "title": title,
                "catalog": "wikidata",
                "kind": kind,
                "status": "formalized" if names else "missing",
                "lean_declaration": names[0] if names else "",
                "lean_declarations": names,
                "lean_file": primary_file,
                "lean_line": primary_line,
                "lean_paths": paths,
                "evidence_type": evidence if names else "",
                "msc": msc,
                "chapter": (re.match(r"(\d{2})", msc).group(1) if re.match(r"(\d{2})", msc) else ""),
                "section_title": "",
                "label": qid,
                "statement_excerpt": _clean_ws(item.get("description") or "")[:EXCERPT_CHARS],
                "page_url": f"https://www.wikidata.org/wiki/{qid}",
                "in_1000_plus": qid in plus_decls,
                "proofwiki_id": " ".join(sorted(item.get("proofwiki") or [])),
                "eom_id": " ".join(sorted(item.get("eom") or [])),
                "label_id": qid,
            }
        )
        records.append(finish(rec))

    hundred_out = {}
    for key, entry in sorted(hundred.items(), key=lambda kv: int(kv[0])):
        number = int(key)
        names_raw = yaml_decls(entry if isinstance(entry, dict) else {})
        located_rows = []
        for name in names_raw:
            located = resolve_decl(decls, name)
            if located:
                located_rows.extend(located)
            else:
                located_rows.append({"name": name, "file": "", "line": 0})
        names, paths = [], []
        primary_file, primary_line = "", 0
        for row in located_rows:
            if row["name"] not in names:
                names.append(row["name"])
            if row.get("file"):
                path = f"{row['file']}:{row['line']}"
                if path not in paths:
                    paths.append(path)
                if not primary_file:
                    primary_file = row["file"]
                    primary_line = row["line"]
        title = entry.get("title", "") if isinstance(entry, dict) else ""
        rec = blank_record()
        rec.update(
            {
                "literature_id": f"100:{number}",
                "title": title,
                "catalog": "100-theorems",
                "kind": "theorem",
                "status": "formalized" if names else "missing",
                "lean_declaration": names[0] if names else "",
                "lean_declarations": names,
                "lean_file": primary_file,
                "lean_line": primary_line,
                "lean_paths": paths,
                "evidence_type": "curated_100" if names else "",
                "chapter": "100-theorems",
                "label": str(number),
                "page_url": (
                    "https://github.com/leanprover-community/mathlib4/blob/"
                    f"{MATHLIB_COMMIT}/docs/100.yaml"
                ),
                "label_id": str(number),
            }
        )
        records.append(finish(rec))
        hundred_out[str(number)] = {"title": title, "decls": names_raw}

    stats = {
        "stacks_attributes_not_in_catalog": sorted(set(stacks_links) - {r["tag"] for r in stacks_rows}),
        "wikidata_attributes_not_in_catalog": outside,
        "plus_decls": {k: v for k, v in sorted(plus_decls.items())},
        "plus_titles": {k: v for k, v in sorted(plus_titles.items()) if isinstance(v, str)},
        "hundred": hundred_out,
    }
    return records, stats


def write_shards(records: list[dict], pack: Path) -> dict[str, int]:
    shards: dict[str, list[dict]] = defaultdict(list)
    for rec in records:
        shard = shard_for(rec)
        body = {k: v for k, v in rec.items() if k != "label_id"}
        shards[shard].append(body)
    shard_dir = pack / "shards"
    if shard_dir.exists():
        shutil.rmtree(shard_dir)
    shard_dir.mkdir(parents=True)
    counts = {}
    for name in sorted(shards):
        rows = sorted(shards[name], key=lambda r: r["literature_id"])
        path = shard_dir / f"{name}.jsonl"
        with path.open("w", encoding="utf-8") as fh:
            for row in rows:
                fh.write(json.dumps(row, ensure_ascii=False, sort_keys=True))
                fh.write("\n")
        counts[name] = len(rows)
    return counts


def write_recipe(pack: Path, counts: dict[str, int]) -> None:
    licences = []
    lines = [
        "# math-literature-bridge — human mathematics catalogs joined to Mathlib.",
        "#",
        "# Each shard file is its own source. `xerj corpus add` writes one",
        "# records.jsonl per source slug, and `xerj code` keeps at most two hits",
        "# from one source file. One file for the whole catalog would cap every",
        "# query at two passages. Shards follow the catalog section (Stacks tag",
        "# prefix, MSC section, or the 100-theorems block), a small bucket, and a",
        "# status letter (`f` formalized, `m` missing) so neighbouring entries, and a",
        "# formalized row sitting next to missing ones, are not forced into one file.",
        "#",
        "# Stacks excerpts are GFDL-1.2 (see STACKS-GFDL-1.2.txt). Wikidata text",
        "# is CC0-1.0. The 100 theorems list is Mathlib's Apache-2.0 docs/100.yaml.",
        "",
        "[recipe]",
        "format = 1",
        'name = "math-literature-bridge"',
        'description = "Stacks Project tags, Wikidata theorems and conjectures, and the Mathlib 100 theorems, each marked formalized or missing against Mathlib 02a839bc"',
        "",
    ]
    for name, n in sorted(counts.items()):
        if name.startswith("stacks-"):
            licence = "GFDL-1.2"
        elif name.startswith("wikidata-"):
            licence = "CC0-1.0"
        else:
            licence = "Apache-2.0"
        licences.append(licence)
        lines += [
            "[[sources]]",
            f'slug = "{name}"',
            'kind = "dir"',
            'path = "shards"',
            f'glob = "{name}.jsonl"',
            'format = "flat"',
            f'licence = "{licence}"',
            "",
        ]
    order = ", ".join(f'"{name}"' for name in sorted(counts))
    lines += [
        "[envelope]",
        'id_from = ["literature_id"]',
        'title_from = ["title"]',
        'body_join = ["body_text"]',
        'defs_from = ["lean_declarations"]',
        "",
        "[identity]",
        'edges = [{ field = "literature_id" }]',
        f"canonical_source_order = [{order}]",
        "",
        "[merge]",
        f"precedence = [{order}]",
        "",
        "[emit]",
        "shards = 8",
        "",
    ]
    (pack / "recipe.toml").write_text("\n".join(lines), encoding="utf-8")


def write_readme(pack: Path, provenance: dict) -> None:
    s = provenance["counts"]
    text = f"""# math-literature-bridge

Human mathematics catalogs joined to Mathlib `{MATHLIB_COMMIT}` by exact identifier. A record is `formalized` only when a Mathlib source attribute or an official list names that identifier. Title similarity is not a link.

Regenerate with the checkouts this machine used:

```sh
python3 scripts/literature-bridge/ingest.py \\
  --stacks /path/to/stacks-project \\
  --mathlib /path/to/mathlib4
```

Mathlib must be commit `{MATHLIB_COMMIT}`. The Stacks checkout recorded here is `{provenance["stacks_commit"]}`.

## What was ingested

| Catalog | Records | Formalized | Missing | Evidence |
|---|---:|---:|---:|---|
| Stacks Project tags (theorem, lemma, proposition, definition) | {s["stacks"]} | {s["stacks_formalized"]} | {s["stacks_missing"]} | `@[stacks TAG]` |
| Wikidata theorems and conjectures, plus the 1000-plus Q-IDs | {s["wikidata"]} | {s["wikidata_formalized"]} | {s["wikidata_missing"]} | `@[wikidata Q]` or `docs/1000.yaml` |
| Mathlib 100 theorems (`docs/100.yaml`) | {s["hundred"]} | {s["hundred_formalized"]} | {s["hundred_missing"]} | `decl` / `decls` in that file |

Stacks tags joined to a TeX environment: {provenance["stacks"]["envs_joined"]}. Tags with no environment text located: {provenance["stacks"]["envs_missing"]}. Those still ship, with an empty excerpt.

Wikidata SPARQL returned {provenance["wikidata_fetch"].get("items", 0)} items (`wdt:P31` theorem Q65943 or conjecture Q319141). MSC 2020 is Wikidata property P3285 when the item has one. {s["wikidata_with_msc"]} records have an MSC code.

Shard files: {s["shard_files"]} under `shards/`. The largest shard holds {s["largest_shard"]} records. `xerj code` keeps two hits per source file, so each section bucket is also split by status (`-f` formalized, `-m` missing) instead of one `records.jsonl`.

## Licences

- Stacks Project statement excerpts are **GFDL-1.2**, capped at {EXCERPT_CHARS} characters, with the tag URL on every record. The licence text is `STACKS-GFDL-1.2.txt`. They are not Apache-2.0.
- Wikidata labels and descriptions are **CC0-1.0**.
- `docs/100.yaml` and `docs/1000.yaml` are Mathlib, **Apache-2.0**.

## Not ingested

{provenance["not_ingested"]}

## Build

```sh
xerj corpus build math-literature-bridge --recipe tools/packs/math-literature-bridge/recipe.toml
xerj corpus add math-literature-bridge --from "$XERJ_CODE_HOME/builds/math-literature-bridge/pack/math-literature-bridge"
xerj corpus index math-literature-bridge
xerj code math-literature-bridge "Yoneda lemma" -k 40 --json
```

This pack is not published to `hub.xerj.org` and is not linked from `xerj.org`.
"""
    (pack / "README.md").write_text(text, encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stacks", type=Path, required=True)
    parser.add_argument("--mathlib", type=Path, required=True)
    parser.add_argument(
        "--out",
        type=Path,
        default=Path("tools/packs/math-literature-bridge"),
    )
    parser.add_argument(
        "--fixtures",
        type=Path,
        default=Path("scripts/literature-bridge/fixtures"),
    )
    args = parser.parse_args()
    mathlib_head = (args.mathlib / ".git").exists()
    # Detached sparse checkout: HEAD is the pin.
    got = __import__("subprocess").check_output(
        ["git", "-C", str(args.mathlib), "rev-parse", "HEAD"], text=True
    ).strip()
    if got != MATHLIB_COMMIT:
        print(f"mathlib HEAD {got} is not {MATHLIB_COMMIT}", file=sys.stderr)
        return 2
    stacks_commit = __import__("subprocess").check_output(
        ["git", "-C", str(args.stacks), "rev-parse", "HEAD"], text=True
    ).strip()

    print("scanning mathlib attributes", flush=True)
    scanned = scan_mathlib(args.mathlib)
    print(
        f"  lean files {scanned['lean_files']} attr lines {scanned['attr_lines']} "
        f"stacks tags {len(scanned['stacks'])} wikidata ids {len(scanned['wikidata'])} "
        f"orphans {scanned['orphans']}",
        flush=True,
    )
    for tag, needle in SANITY_STACKS.items():
        names = [row["name"] for row in scanned["stacks"].get(tag, [])]
        if needle not in names:
            print(f"SANITY FAIL {tag}: expected {needle} in {names[:8]}", file=sys.stderr)
            return 2
    print("stacks scan ok", flush=True)

    print("reading stacks tags and tex", flush=True)
    stacks_rows, stacks_stats = load_stacks(args.stacks)
    print(
        f"  target tags {stacks_stats['target_tags']} envs {stacks_stats['envs_joined']}",
        flush=True,
    )
    nakayama = next(r for r in stacks_rows if r["tag"] == "00DV")
    if "nakayama" not in stacks_title(nakayama).lower() and "nakayama" not in nakayama["section_title"].lower():
        print("SANITY FAIL 00DV title", stacks_title(nakayama), nakayama["section_title"], file=sys.stderr)
        return 2

    print("loading 100.yaml and 1000.yaml", flush=True)
    hundred, plus = load_yaml_lists(args.mathlib)
    print("querying wikidata", flush=True)
    wd_items, wd_note = fetch_wikidata_theorems()
    print(f"  sparql items {wd_note.get('items', 0)}", flush=True)
    plus_qids = [k for k in plus if isinstance(k, str) and re.fullmatch(r"Q\d+", k)]
    plus_titles = {
        k: plus[k].get("title", "")
        for k in plus_qids
        if isinstance(plus[k], dict) and isinstance(plus[k].get("title"), str)
    }
    enrich_note = enrich_missing_qids(wd_items, plus_qids, plus_titles)
    print(f"  1000-plus enrich {enrich_note}", flush=True)

    print("checking proofwiki and encyclopedia of mathematics once", flush=True)
    probes = [
        probe("https://proofwiki.org/w/api.php?action=query&meta=siteinfo&siprop=general&format=json"),
        probe("https://encyclopediaofmath.org/api.php?action=query&meta=siteinfo&siprop=general&format=json"),
    ]

    records, built = build_records(
        stacks_rows,
        scanned["stacks"],
        wd_items,
        scanned["wikidata"],
        hundred,
        plus,
        scanned["decls"],
    )
    # Drop the helper key from anything that reaches disk except via shard_for.
    by_cat = defaultdict(lambda: {"formalized": 0, "missing": 0})
    msc_n = 0
    for rec in records:
        by_cat[rec["catalog"]][rec["status"]] += 1
        if rec["catalog"] == "wikidata" and rec["msc"]:
            msc_n += 1
    counts_files = write_shards(records, args.out)
    write_recipe(args.out, counts_files)
    shutil.copyfile(args.stacks / "COPYING", args.out / "STACKS-GFDL-1.2.txt")

    def cat_count(cat, status):
        return by_cat[cat][status]

    counts = {
        "records": len(records),
        "stacks": cat_count("stacks", "formalized") + cat_count("stacks", "missing"),
        "stacks_formalized": cat_count("stacks", "formalized"),
        "stacks_missing": cat_count("stacks", "missing"),
        "wikidata": cat_count("wikidata", "formalized") + cat_count("wikidata", "missing"),
        "wikidata_formalized": cat_count("wikidata", "formalized"),
        "wikidata_missing": cat_count("wikidata", "missing"),
        "wikidata_with_msc": msc_n,
        "hundred": cat_count("100-theorems", "formalized") + cat_count("100-theorems", "missing"),
        "hundred_formalized": cat_count("100-theorems", "formalized"),
        "hundred_missing": cat_count("100-theorems", "missing"),
        "shard_files": len(counts_files),
        "largest_shard": max(counts_files.values()),
        "shard_counts": counts_files,
    }
    not_ingested = (
        f"ProofWiki: one request to the MediaWiki API returned HTTP {probes[0].get('http_status')} "
        f"({probes[0].get('error', 'ok')}). No pages were fetched and no ProofWiki text is in the pack. "
        f"Encyclopedia of Mathematics: one request to its API returned HTTP {probes[1].get('http_status')} "
        f"({probes[1].get('error', 'ok')}). No EoM pages were fetched. "
        "Where a Wikidata item already carries ProofWiki ID (P6781) or Encyclopedia of Mathematics "
        "article ID (P7554), that identifier is stored from Wikidata. "
        f"Mathlib @[stacks] tags absent from this Stacks tag list: "
        f"{len(built['stacks_attributes_not_in_catalog'])}. "
        f"Mathlib @[wikidata] Q-IDs that are not a theorem, a conjecture, or a 1000-plus entry: "
        f"{len(built['wikidata_attributes_not_in_catalog'])}. "
        "Those identifiers are listed in provenance and are not turned into catalog rows."
    )
    provenance = {
        "mathlib_commit": MATHLIB_COMMIT,
        "stacks_commit": stacks_commit,
        "stacks": stacks_stats,
        "mathlib_scan": {
            "lean_files": scanned["lean_files"],
            "attribute_lines": scanned["attr_lines"],
            "stacks_tags": len(scanned["stacks"]),
            "wikidata_ids": len(scanned["wikidata"]),
            "orphan_attributes": scanned["orphans"],
            "orphan_notes": scanned["orphan_notes"],
        },
        "wikidata_fetch": wd_note,
        "wikidata_enrich": enrich_note,
        "probes": probes,
        "not_ingested": not_ingested,
        "counts": counts,
        "stacks_attributes_not_in_catalog": built["stacks_attributes_not_in_catalog"],
        "wikidata_attributes_not_in_catalog": built["wikidata_attributes_not_in_catalog"],
        "excerpt_chars": EXCERPT_CHARS,
        "shard_buckets": {"stacks": STACKS_BUCKETS, "wikidata": WIKIDATA_BUCKETS, "hundred": HUNDRED_PER_SHARD},
    }
    (args.out / "provenance.json").write_text(
        json.dumps(provenance, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    write_readme(args.out, provenance)

    args.fixtures.mkdir(parents=True, exist_ok=True)
    fixture = {
        "mathlib_commit": MATHLIB_COMMIT,
        "stacks_commit": stacks_commit,
        "stacks": scanned["stacks"],
        "wikidata": scanned["wikidata"],
        "hundred": built["hundred"],
        "plus_decls": built["plus_decls"],
    }
    (args.fixtures / "links.json").write_text(
        json.dumps(fixture, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    print(json.dumps({k: v for k, v in counts.items() if k != "shard_counts"}, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
