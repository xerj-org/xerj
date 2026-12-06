"""Build one concept record per theorem, topic, or conjecture.

Every status is computed from fields the sources actually carry. Comments are
stored and never read as a status. Two Wikidata entries are never merged with
each other. See ``STATUS_RULES`` for the order.
"""

from __future__ import annotations

import re
from urllib.parse import quote

STATUS_RANK = {"missing": 0, "statement-only": 1, "partly": 2, "formalized": 3}
STATUSES = ("formalized", "partly", "statement-only", "missing")
KINDS = ("theorem", "conjecture", "problem", "topic")

# Shown on the page. Kept here so the HTML and the tests describe one rule.
STATUS_RULES = """\
An entry is formalized when a Mathlib list records a decl or decls name, when a topic list records a Lean name (a value that does not contain "/"), or when a formal-conjectures attribute says formal_proof using lean4 or formal_proof using formal_conjectures and that attribute is not conditional.
An entry is partly formalized when its only Lean proof attribute is conditional formal_proof using lean4 or formal_conjectures, and nothing above marks it formalized. The Mathlib lists have no partial-proof field, so a comment there never produces this status.
An entry is statement only when a Mathlib list records a statement name and no decl, or when a formal-conjectures theorem is tagged category and has no Lean formal_proof. formal_proof using other_system is recorded as a link and does not count as Lean.
An entry is missing when the list names it and none of the above applies. A url or links value is shown and does not change the status.
When sources merge, the stronger status is kept and every source stays in the evidence. Stronger means formalized, then partly formalized, then statement only, then missing.
"""


def norm_title(title: str) -> str:
    text = title.replace("’", "'").replace("‘", "'").replace("–", "-").replace("—", "-")
    text = text.casefold()
    text = re.sub(r"[^a-z0-9]+", " ", text)
    return " ".join(text.split())


def slug(text: str) -> str:
    out = re.sub(r"[^a-z0-9]+", "-", text.casefold()).strip("-")
    return (out[:96] or "entry")


def is_decl(value) -> bool:
    if not isinstance(value, str):
        return False
    text = value.strip()
    return bool(text) and "/" not in text and " " not in text and not text.startswith("http")


def http_url(value) -> str:
    if not isinstance(value, str):
        return ""
    text = value.strip()
    if text.startswith("https://") or text.startswith("http://"):
        return text
    return ""


def wikidata_q(key: str) -> str:
    match = re.fullmatch(r"(Q\d+)[A-Z]*", key or "")
    return match.group(1) if match else ""


def wiki_url(page: str) -> str:
    return "https://en.wikipedia.org/wiki/" + quote(page.replace(" ", "_"), safe="()_/'!:,")


def mathlib_docs_url(decl: str) -> str:
    return (
        "https://leanprover-community.github.io/mathlib4_docs/find/?pattern="
        + quote(decl, safe="")
        + "#doc"
    )


def parse_wikilink(raw: str):
    text = raw.strip()
    if not (text.startswith("[[") and text.endswith("]]")):
        return None
    inner = text[2:-2]
    if "|" in inner:
        page, label = inner.split("|", 1)
    else:
        page = label = inner
    page, label = page.strip(), label.strip()
    if not page:
        return None
    return {"page": page, "label": label or page}


def toplevel_msc(code: str) -> str:
    """MSC 2020 two-digit section. A one-digit code is zero-padded.

    formal-conjectures writes ``AMS 5`` for combinatorics. That is section
    05, not an unknown code.
    """
    match = re.match(r"(\d{1,2})", str(code).strip())
    return match.group(1).zfill(2) if match else ""


def _strings(value) -> list[str]:
    if value is None:
        return []
    if isinstance(value, str):
        text = value.strip()
        return [text] if text else []
    if isinstance(value, list):
        out = []
        for item in value:
            if isinstance(item, str) and item.strip():
                out.append(item.strip())
        return out
    return []


class Entry:
    def __init__(self, entry_id: str, kind: str):
        self.id = entry_id
        self.kind = kind
        self.status = "missing"
        self.titles: list[tuple[int, str]] = []
        self.names: list[str] = []
        self.lean: list[str] = []
        self.statements: list[str] = []
        self.wikidata = ""
        self.wikidata_key = ""
        self.wikipedia: list[dict] = []
        self.msc: list[str] = []
        self.sections: list[dict] = []
        self.authors: list[str] = []
        self.dates: list[str] = []
        self.notes: list[str] = []
        self.links: list[dict] = []
        self.evidence: list[dict] = []
        self.sources: list[dict] = []
        self.fc_category = ""
        self.freek_number = ""
        self.merged_from: list[str] = []
        self.summary = ""

    def add_title(self, priority: int, title: str):
        title = (title or "").strip()
        if not title:
            return
        self.titles.append((priority, title))
        if title not in self.names:
            self.names.append(title)

    def add_name(self, name: str):
        name = (name or "").strip()
        if name and name not in self.names:
            self.names.append(name)

    def bump(self, status: str):
        if STATUS_RANK[status] > STATUS_RANK[self.status]:
            self.status = status

    def add_decl(self, name: str, proved: bool):
        name = (name or "").strip()
        if not name:
            return
        target = self.lean if proved else self.statements
        if name not in target and name not in (self.statements if proved else self.lean):
            target.append(name)
        elif proved and name in self.statements and name not in self.lean:
            self.lean.append(name)

    def add_authors(self, text: str):
        text = (text or "").strip()
        if text and text not in self.authors:
            self.authors.append(text)

    def add_note(self, text: str):
        text = (text or "").strip()
        if text and text not in self.notes:
            self.notes.append(text)

    def add_date(self, text: str):
        text = (text or "").strip()
        if text and text not in self.dates:
            self.dates.append(text)

    def add_link(self, label: str, url: str, kind: str):
        url = http_url(url)
        if not url:
            return
        if any(item["url"] == url for item in self.links):
            return
        self.links.append({"label": label or url, "url": url, "kind": kind})

    def add_wiki(self, page: str, label: str):
        if any(item["page"] == page for item in self.wikipedia):
            return
        self.wikipedia.append({"page": page, "label": label or page})
        self.add_name(label or page)
        self.add_link(label or page, wiki_url(page), "wikipedia")

    def add_msc(self, code: str):
        raw = str(code).strip()
        if re.fullmatch(r"\d", raw):
            raw = raw.zfill(2)
        if raw and raw not in self.msc:
            self.msc.append(raw)

    def add_section(self, source: str, path: list[str]):
        row = {"source": source, "path": list(path)}
        if row not in self.sections:
            self.sections.append(row)

    def add_source(self, source: dict):
        key = (source["repo"], source["commit"], source["path"])
        if any((s["repo"], s["commit"], s["path"]) == key for s in self.sources):
            return
        self.sources.append(source)

    def add_evidence(self, source: dict, detail: str):
        self.add_source(source)
        self.evidence.append({
            "repo": source["repo"],
            "commit": source["commit"],
            "path": source["path"],
            "licence": source["licence"],
            "detail": detail,
        })

    def public(self) -> dict:
        titles = sorted(self.titles, key=lambda item: (item[0], item[1]))
        title = titles[0][1] if titles else self.id
        # The display title is a name. Other names stay in `names`, without
        # repeating the title.
        names = [name for name in self.names if name != title]
        return {
            "id": self.id,
            "title": title,
            "names": names,
            "kind": self.kind,
            "formalization_status": self.status,
            "lean_declarations": list(self.lean),
            "statement_declarations": list(self.statements),
            "wikidata": self.wikidata,
            "wikidata_key": self.wikidata_key,
            "wikipedia": list(self.wikipedia),
            "msc": list(self.msc),
            "mathlib_sections": list(self.sections),
            "authors": list(self.authors),
            "dates": list(self.dates),
            "notes": list(self.notes),
            "links": list(self.links),
            "summary": self.summary,
            "fc_category": self.fc_category,
            "freek_number": self.freek_number,
            "merged_from": list(self.merged_from),
            "evidence": list(self.evidence),
            "sources": list(self.sources),
        }


def _source(pin: dict, path: str) -> dict:
    return {
        "repo": pin["repo"],
        "commit": pin["commit"],
        "path": path,
        "licence": pin["licence"],
    }


def _mathlib_status(fields: dict) -> tuple[str, list[str], list[str]]:
    proved = []
    for name in _strings(fields.get("decl")) + _strings(fields.get("decls")):
        if is_decl(name) and name not in proved:
            proved.append(name)
    statements = []
    for name in _strings(fields.get("statement")):
        if is_decl(name) and name not in proved and name not in statements:
            statements.append(name)
    if proved:
        return "formalized", proved, statements
    if statements:
        return "statement-only", proved, statements
    return "missing", proved, statements


def _add_mathlib_fields(entry: Entry, fields: dict, pin: dict, path: str, where: str):
    status, proved, statements = _mathlib_status(fields)
    for name in proved:
        entry.add_decl(name, True)
    for name in statements:
        entry.add_decl(name, False)
    entry.bump(status)
    entry.add_authors(fields.get("authors") if isinstance(fields.get("authors"), str) else "")
    entry.add_date(fields.get("date") if isinstance(fields.get("date"), str) else "")
    entry.add_note(fields.get("comment") if isinstance(fields.get("comment"), str) else "")
    entry.add_note(fields.get("note") if isinstance(fields.get("note"), str) else "")
    url = http_url(fields.get("url") if isinstance(fields.get("url"), str) else "")
    if url:
        entry.add_link("url in the list", url, "external")
    links = fields.get("links")
    if isinstance(links, dict):
        for label, target in links.items():
            if isinstance(target, str) and http_url(target):
                entry.add_link(str(label), target, "external")
    detail_names = proved or statements
    if detail_names:
        detail = f"{where}: {status}; " + ", ".join(detail_names)
    else:
        detail = f"{where}: {status}; no decl, decls, or statement field"
    entry.add_evidence(_source(pin, path), detail)


def _flatten_topics(node, path: list[str], out: list[tuple[list[str], str]]):
    if isinstance(node, dict):
        for key, value in node.items():
            _flatten_topics(value, path + [str(key)], out)
        return
    if isinstance(node, str) or node is None:
        out.append((path, "" if node is None else node))
        return
    raise ValueError(f"unexpected topic value at {' / '.join(path)}: {type(node).__name__}")


def _fc_status(proofs: list[dict]) -> str:
    lean = [p for p in proofs if p["system"] in ("lean4", "formal_conjectures")]
    if any(not p["conditional"] for p in lean):
        return "formalized"
    if any(p["conditional"] for p in lean):
        return "partly"
    return "statement-only"


def _only(index: dict[str, list], key: str):
    rows = index.get(key) or []
    if len(rows) == 1:
        return rows[0]
    return None


class Builder:
    def __init__(self, pins: dict):
        self.pins = pins
        self.entries: list[Entry] = []
        self.by_title: dict[str, list[Entry]] = {}
        self.by_id: dict[str, Entry] = {}

    def _claim_id(self, entry_id: str) -> str:
        if entry_id not in self.by_id:
            return entry_id
        n = 2
        while f"{entry_id}-{n}" in self.by_id:
            n += 1
        return f"{entry_id}-{n}"

    def _add(self, entry: Entry):
        entry.id = self._claim_id(entry.id)
        self.by_id[entry.id] = entry
        self.entries.append(entry)
        if entry.titles:
            key = norm_title(min(entry.titles, key=lambda item: item[0])[1])
            self.by_title.setdefault(key, []).append(entry)

    def _merge_title(self, title: str) -> Entry | None:
        return _only(self.by_title, norm_title(title))

    def add_thousand(self, key: str, fields: dict):
        if not isinstance(fields, dict) or not isinstance(fields.get("title"), str):
            raise ValueError(f"docs/1000.yaml entry {key} has no title")
        entry = Entry(key, "theorem")
        entry.wikidata_key = key
        entry.wikidata = wikidata_q(key)
        entry.add_title(0, fields["title"])
        if entry.wikidata:
            entry.add_link("Wikidata " + entry.wikidata,
                           f"https://www.wikidata.org/wiki/{entry.wikidata}", "wikidata")
        entry.add_link(
            "Mathlib 1000+ list",
            f"https://leanprover-community.github.io/1000.html#{quote(key, safe='')}",
            "list",
        )
        _add_mathlib_fields(entry, fields, self.pins["mathlib"], "docs/1000.yaml", f"1000.yaml {key}")
        self._add(entry)

    def add_hundred(self, number: str, fields: dict):
        if not isinstance(fields, dict) or not isinstance(fields.get("title"), str):
            raise ValueError(f"docs/100.yaml entry {number} has no title")
        title = fields["title"]
        host = self._merge_title(title)
        fresh = host is None
        entry = host or Entry(f"freek-{number}", "theorem")
        if fresh:
            entry.freek_number = str(number)
            entry.add_title(1, title)
        else:
            entry.merged_from.append(f"freek-{number}")
            entry.add_title(1, title)
            if not entry.freek_number:
                entry.freek_number = str(number)
        entry.kind = "theorem"
        entry.add_link("Freek Wiedijk's 100 theorems", "https://www.cs.ru.nl/~freek/100/", "list")
        _add_mathlib_fields(entry, fields, self.pins["mathlib"], "docs/100.yaml",
                           f"100.yaml {number} {title}")
        if fresh:
            self._add(entry)

    def add_topics(self, source_name: str, tree: dict, path: str):
        rows: list[tuple[list[str], str]] = []
        _flatten_topics(tree, [], rows)
        pin = self.pins["mathlib"]
        for topic_path, value in rows:
            if not topic_path:
                continue
            title = topic_path[-1]
            host = self._merge_title(title)
            fresh = host is None
            entry_id = "topic-" + source_name + "-" + slug(" ".join(topic_path))
            entry = host or Entry(entry_id, "topic")
            if fresh:
                entry.add_title(2, title)
            else:
                entry.merged_from.append(entry_id)
                entry.add_title(2, title)
            entry.add_section(source_name, topic_path)
            text = value.strip() if isinstance(value, str) else ""
            if is_decl(text):
                entry.add_decl(text, True)
                entry.bump("formalized")
                detail = f"{source_name} {' / '.join(topic_path)}: formalized; {text}"
            else:
                url = http_url(text)
                if url:
                    entry.add_link(title, url, "external")
                    detail = f"{source_name} {' / '.join(topic_path)}: missing; pointer is a URL"
                elif text:
                    entry.add_note(f"{source_name} pointer: {text}")
                    detail = f"{source_name} {' / '.join(topic_path)}: missing; value is not a Lean name"
                else:
                    detail = f"{source_name} {' / '.join(topic_path)}: missing; empty value"
                entry.bump("missing")
            entry.add_evidence(_source(pin, path), detail)
            if fresh:
                self._add(entry)

    def add_conjectures(self, items: list[dict]):
        # Freeze the declaration index before any conjecture is added, so two
        # conjectures cannot merge with each other on a shared short name.
        self._frozen_decls = self._decl_index()
        for item in items:
            self.add_conjecture(item)

    def add_conjecture(self, item: dict):
        status = _fc_status(item["proofs"])
        names = [item["qualified"]]
        if item["name"] != item["qualified"]:
            names.append(item["name"])
        index = getattr(self, "_frozen_decls", None) or self._decl_index()
        host = None
        for name in names:
            host = _only(index, name)
            if host:
                break
        fresh = host is None
        entry = host or Entry("fc-" + slug(item["qualified"]),
                              "problem" if item["category"] == "textbook" else "conjecture")
        if not fresh:
            entry.merged_from.append("fc-" + slug(item["qualified"]))
        proved = status == "formalized"
        entry.add_decl(item["qualified"], proved)
        if item["category"] == "textbook" and fresh:
            entry.kind = "problem"
        elif fresh:
            entry.kind = "conjecture"
        if item["doc_title"]:
            entry.add_title(3, item["doc_title"])
        elif fresh:
            entry.add_title(4, item["qualified"])
        if item["summary"] and not entry.summary:
            entry.summary = item["summary"]
        if not entry.fc_category:
            entry.fc_category = item["category"]
        for code in item["ams"]:
            entry.add_msc(code)
        entry.bump(status)
        pin = self.pins["formal"]
        for link in item["links"]:
            entry.add_link(link["label"], link["url"], "literature")
        for proof in item["proofs"]:
            label = ("conditional " if proof["conditional"] else "") + f"formal_proof using {proof['system']}"
            entry.add_link(label, proof["url"], "formal-proof")
        detail = (
            f"{item['path']}:{item['line']} {item['qualified']}: {status}; "
            f"category {item['category']}; {item['attribute']}"
        )
        entry.add_evidence(_source(pin, item["path"]), detail)
        blob = (
            f"https://github.com/{pin['repo']}/blob/{pin['commit']}/"
            f"{item['path']}#L{item['line']}"
        )
        entry.add_link(f"{item['path']}:{item['line']}", blob, "source")
        if fresh:
            self._add(entry)

    def _decl_index(self) -> dict[str, list[Entry]]:
        index: dict[str, list[Entry]] = {}
        for entry in self.entries:
            seen = set()
            for name in entry.lean + entry.statements:
                if name in seen:
                    continue
                seen.add(name)
                index.setdefault(name, []).append(entry)
        return index

    def attach_plus(self, indexed: dict[str, dict]):
        """MSC codes and Wikipedia links, joined on the Mathlib Wikidata key.

        1000-plus also records a Lean status. This build does not use it:
        Mathlib's own yaml is the later pin and is the status source for
        those entries.
        """
        pin = self.pins["plus"]
        for entry in self.entries:
            if not entry.wikidata_key:
                continue
            row = indexed.get(entry.wikidata_key)
            if not row:
                continue
            for code in row["msc"]:
                entry.add_msc(code)
            for wiki in row["wikipedia"]:
                entry.add_wiki(wiki["page"], wiki["label"])
            codes = ", ".join(row["msc"]) if row["msc"] else "no msc_classification"
            pages = ", ".join(w["page"] for w in row["wikipedia"]) or "no wikipedia_links"
            entry.add_evidence(
                _source(pin, row["file"]),
                f"msc_classification {codes}; wikipedia {pages}",
            )

    def finish(self) -> list[dict]:
        for entry in self.entries:
            for name in entry.lean + entry.statements:
                if is_decl(name):
                    entry.add_link(name, mathlib_docs_url(name), "mathlib-docs")
        rows = [entry.public() for entry in self.entries]
        rows.sort(key=lambda row: (row["title"].casefold(), row["id"]))
        ids = [row["id"] for row in rows]
        if len(ids) != len(set(ids)):
            raise RuntimeError("duplicate concept ids")
        return rows


def index_plus(files: dict[str, dict]) -> dict[str, dict]:
    out = {}
    for stem, data in files.items():
        if not isinstance(data, dict):
            raise ValueError(f"_thm/{stem}.md did not parse as a mapping")
        codes = _strings(data.get("msc_classification"))
        wikis = []
        for item in _strings(data.get("wikipedia_links")):
            parsed = parse_wikilink(item)
            if parsed:
                wikis.append(parsed)
        out[stem] = {"msc": codes, "wikipedia": wikis, "file": f"_thm/{stem}.md"}
    return out


def build(pins: dict, hundred: dict, thousand: dict, undergrad: dict, overview: dict,
          conjectures: list[dict], plus: dict[str, dict]) -> list[dict]:
    builder = Builder(pins)
    for key, fields in thousand.items():
        builder.add_thousand(str(key), fields)
    # Freek's list is numbered. Sort numerically so ids stay stable.
    def _num(key: str) -> tuple:
        return (0, int(key)) if str(key).isdigit() else (1, str(key))
    for key in sorted(hundred, key=_num):
        builder.add_hundred(str(key), hundred[key])
    builder.add_topics("overview", overview, "docs/overview.yaml")
    builder.add_topics("undergrad", undergrad, "docs/undergrad.yaml")
    builder.add_conjectures(conjectures)
    builder.attach_plus(plus)
    return builder.finish()


def recount(entries: list[dict]) -> dict:
    by_status = {name: 0 for name in STATUSES}
    by_kind = {name: 0 for name in KINDS}
    by_kind_status = {kind: {name: 0 for name in STATUSES} for kind in KINDS}
    for entry in entries:
        status = entry["formalization_status"]
        kind = entry["kind"]
        if status not in by_status or kind not in by_kind:
            raise ValueError(f"bad entry {entry.get('id')}: {kind} {status}")
        by_status[status] += 1
        by_kind[kind] += 1
        by_kind_status[kind][status] += 1
    return {
        "entries": len(entries),
        "by_status": by_status,
        "by_kind": by_kind,
        "by_kind_status": by_kind_status,
    }


def msc_rows(entries: list[dict], names: dict[str, str]) -> tuple[list[dict], int]:
    """One row per MSC code the name table lists, including zeros.

    An entry with two codes is counted in each. Entries with no code that
    appears in the name table are unclassified. A code on an entry that is
    not in the name table is returned as its own row, with an empty name.
    """
    counts = {code: 0 for code in names}
    extra: dict[str, int] = {}
    unclassified = 0
    for entry in entries:
        tops = []
        for code in entry["msc"]:
            top = toplevel_msc(code)
            if top and top not in tops:
                tops.append(top)
        known = [top for top in tops if top in names]
        if not known:
            unclassified += 1
        for top in known:
            counts[top] += 1
        for top in tops:
            if top not in names:
                extra[top] = extra.get(top, 0) + 1
    rows = [
        {"code": code, "name": names[code], "count": counts[code]}
        for code in sorted(names)
    ]
    for code in sorted(extra):
        rows.append({"code": code, "name": "", "count": extra[code]})
    return rows, unclassified


def section_rows(entries: list[dict]) -> list[dict]:
    counts: dict[tuple[str, str], int] = {}
    for entry in entries:
        seen = set()
        for section in entry["mathlib_sections"]:
            if not section["path"]:
                continue
            key = (section["source"], section["path"][0])
            if key in seen:
                continue
            seen.add(key)
            counts[key] = counts.get(key, 0) + 1
    return [
        {"source": source, "section": name, "count": counts[(source, name)]}
        for source, name in sorted(counts)
    ]


def search_text(entry: dict) -> str:
    parts = [
        entry["title"], entry["kind"], entry["formalization_status"],
        entry.get("wikidata") or "", entry.get("fc_category") or "",
        entry.get("summary") or "",
    ]
    parts.extend(entry["names"])
    parts.extend(entry["lean_declarations"])
    parts.extend(entry["statement_declarations"])
    parts.extend(entry["msc"])
    parts.append(entry.get("type_signature") or "")
    parts.append(entry.get("lean_module") or "")
    parts.extend(entry.get("kernel_axioms") or [])
    parts.extend(entry.get("direct_dependencies") or [])
    parts.extend(item["page"] for item in entry["wikipedia"])
    parts.extend(
        " / ".join(section["path"]) for section in entry["mathlib_sections"]
    )
    return "\n".join(part for part in parts if part)


def pack_record(entry: dict) -> dict:
    decls = list(entry["lean_declarations"])
    for name in entry["statement_declarations"]:
        if name not in decls:
            decls.append(name)
    return {
        "id": entry["id"],
        "title": entry["title"],
        "formalization_status": entry["formalization_status"],
        "kind": entry["kind"],
        "wikidata": entry["wikidata"],
        "msc": entry["msc"],
        "lean_declarations": decls,
        "proved_declarations": entry["lean_declarations"],
        "statement_declarations": entry["statement_declarations"],
        "names_text": "\n".join([entry["title"], *entry["names"]]),
        "search_text": search_text(entry),
        "summary": entry["summary"],
        "type_signature": entry.get("type_signature") or "",
        "lean_module": entry.get("lean_module") or "",
        "kernel_axioms": entry.get("kernel_axioms") or [],
        "dependency_depth": entry.get("dependency_depth"),
        "direct_dependencies": entry.get("direct_dependencies") or [],
        "reverse_dependencies": entry.get("reverse_dependencies") or [],
        "environment": entry.get("environment") or "none",
        "olean_sorry": bool(entry.get("olean_sorry")),
    }
