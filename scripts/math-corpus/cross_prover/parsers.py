"""Parsers for fetched proof-assistant sources.

Every record is a syntactic extract. Nothing in this module invents a
theorem name, a file path, or a cross-prover link.
"""

from __future__ import annotations

import hashlib
import html
import re
from collections import Counter
from html.parser import HTMLParser
from pathlib import Path

# System labels printed by Wiedijk's matrix. "Rocq" is the label on the
# page (the linked Rocq 100 page says Rocq was formerly Coq). "Lean" is
# the label on the page; it is not rewritten to "Lean 4".
LEAN_LABEL = "Lean"
ELSEWHERE_LABELS = ("HOL Light", "Isabelle", "Metamath", "Mizar", "Rocq")

_HOL_BINDER_EXACT = {"theorem", "THEOREM", "thm", "THM", "TAC_PROOF"}
_ISABELLE_KINDS = ("theorem", "lemma", "corollary", "proposition", "definition")
_ISABELLE_STOP = {
    "fixes",
    "assumes",
    "shows",
    "obtains",
    "and",
    "if",
    "for",
    "when",
    "where",
    "begin",
}
_COQ_DECL = re.compile(
    r"^(?:#\[[^\]]*\]\s*)*"
    r"(?:(?:Local|Global|Private|Program)\s+)*"
    r"(Theorem|Lemma|Corollary|Proposition|Definition)\s+"
    r"([A-Za-z_][A-Za-z0-9_']*)"
)
_HOL_LET = re.compile(
    r"^let\s+(?:rec\s+)?([A-Za-z_][A-Za-z0-9_']*)\s*=\s*(.*)$"
)
_IDENT = re.compile(r"[A-Za-z_][A-Za-z0-9_']*")
_MIZAR_TITLE = re.compile(r"^::\s*(.+?)\s*$")
_MIZAR_BY = re.compile(r"^::\s*by\s+(.+?)\s*$")
_MIZAR_RECEIVED = re.compile(r"^::\s*Received\s+(.+?)\s*$")
_MIZAR_THEOREM = re.compile(
    r"^theorem\b(?:\s*::\s*([A-Za-z0-9_]+)\s*:\s*(\d+)\b)?(?:\s*::\s*(.*))?$"
)
_MIZAR_SCHEME = re.compile(
    r"^scheme\b(?:\s*::\s*([A-Za-z0-9_]+)\s*:\s*sch\s*(\d+)\b)?(?:\s*::\s*(.*))?$"
)
_MIZAR_DEF_LABEL = re.compile(
    r"^::\s*([A-Za-z0-9_]+)\s*:\s*def\s*(\d+)\b(?:\s*::\s*(.*))?$"
)
_MIZAR_SCH_LABEL = re.compile(
    r"^::\s*([A-Za-z0-9_]+)\s*:\s*sch\s*(\d+)\b(?:\s*::\s*(.*))?$"
)


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def read_declared_html(path: Path) -> str:
    """Decode an HTML file using the encoding declared in its header."""
    raw = path.read_bytes()
    head = raw[:400].decode("ascii", "replace")
    match = re.search(r'encoding=["\']([^"\']+)["\']', head)
    if not match:
        match = re.search(r'charset=["\']?([^"\'>\s]+)', head, re.I)
    encoding = match.group(1).strip() if match else "utf-8"
    return raw.decode(encoding)


def is_theorem_binder(token: str) -> bool:
    """HOL Light binders asked for: prove-family and theorem bindings."""
    if token in _HOL_BINDER_EXACT:
        return True
    return "prove" in token.lower()


def gap_from_theorems(theorems: list[dict]) -> list[dict]:
    """Theorems formalized elsewhere on the Wiedijk list and not in Lean.

    ``elsewhere`` is an exact system label from ELSEWHERE_LABELS. A
    constructive (italic) formalization still counts as a formalization.
    """
    missing = []
    elsewhere = set(ELSEWHERE_LABELS)
    for theorem in theorems:
        systems = {item["system"] for item in theorem["formalizations"]}
        if LEAN_LABEL in systems:
            continue
        if not (systems & elsewhere):
            continue
        missing.append(
            {
                "id": theorem["id"],
                "title": theorem["title"],
                "formalizations": theorem["formalizations"],
            }
        )
    return missing


def parsed_system_counts(theorems: list[dict]) -> dict[str, int]:
    """How many list items carry each system label at least once."""
    counts: Counter[str] = Counter()
    for theorem in theorems:
        for system in {item["system"] for item in theorem["formalizations"]}:
            counts[system] += 1
    return dict(sorted(counts.items()))


class _WiedijkParser(HTMLParser):
    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.theorems: list[dict] = []
        self.summary: list[dict] = []
        self._seen_ol = False
        self._in_first_table = False
        self._table_done = False
        self._in_tr = False
        self._in_td = False
        self._cell_text: list[str] = []
        self._cell_href: str | None = None
        self._row: list[dict] = []
        self._ol_depth = 0
        self._theorem: dict | None = None
        self._in_title = False
        self._form: dict | None = None
        self._in_form_anchor = False
        self._li_stack: list[str] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        attr = {key: value for key, value in attrs}
        if tag == "table" and not self._seen_ol and not self._table_done:
            self._in_first_table = True
            return
        if tag == "tr" and self._in_first_table:
            self._in_tr = True
            self._row = []
            return
        if tag == "td" and self._in_tr:
            self._in_td = True
            self._cell_text = []
            self._cell_href = None
            return
        if tag == "a" and self._in_td:
            self._cell_href = attr.get("href")
            return
        if tag == "ol" and not self._seen_ol:
            self._seen_ol = True
            self._in_first_table = False
            self._table_done = True
            self._ol_depth = 1
            return
        if tag == "ol" and self._seen_ol and self._ol_depth:
            self._ol_depth += 1
            return
        if tag == "li" and self._ol_depth == 1 and self._theorem is None and attr.get("id"):
            try:
                theorem_id = int(attr["id"])
            except (TypeError, ValueError):
                self._li_stack.append("other")
                return
            self._theorem = {
                "id": theorem_id,
                "title": "",
                "difficult": False,
                "title_italic": False,
                "formalizations": [],
            }
            self._li_stack.append("theorem")
            return
        if tag == "li" and self._theorem is not None:
            self._form = {
                "text": [],
                "href": None,
                "href_text": [],
                "constructive": False,
            }
            self._li_stack.append("form")
            return
        if tag == "b" and self._theorem is not None and self._form is None:
            self._in_title = True
            return
        if tag == "u" and self._in_title and self._theorem is not None:
            self._theorem["difficult"] = True
            return
        if tag in {"em", "i"} and self._in_title and self._theorem is not None:
            self._theorem["title_italic"] = True
            return
        if tag == "em" and self._form is not None and not self._in_form_anchor:
            self._form["constructive"] = True
            return
        if tag == "a" and self._form is not None and self._form["href"] is None:
            self._form["href"] = attr.get("href")
            self._in_form_anchor = True
            return

    def handle_endtag(self, tag: str) -> None:
        if tag == "td" and self._in_td:
            self._row.append(
                {"text": "".join(self._cell_text).strip(), "href": self._cell_href}
            )
            self._in_td = False
            return
        if tag == "tr" and self._in_tr:
            if len(self._row) >= 2 and self._row[1]["text"].isdigit():
                self.summary.append(
                    {
                        "system": re.sub(r"\s+", " ", self._row[0]["text"]).strip(),
                        "count": int(self._row[1]["text"]),
                        "href": self._row[0]["href"],
                    }
                )
            self._in_tr = False
            return
        if tag == "table" and self._in_first_table:
            self._in_first_table = False
            self._table_done = True
            return
        if tag == "b" and self._in_title:
            self._in_title = False
            return
        if tag == "a" and self._in_form_anchor:
            self._in_form_anchor = False
            return
        if tag == "ol" and self._ol_depth:
            self._ol_depth -= 1
            return
        if tag == "li" and self._li_stack:
            kind = self._li_stack.pop()
            if kind == "form" and self._form is not None and self._theorem is not None:
                detail = re.sub(r"\s+", " ", "".join(self._form["text"])).strip()
                system = _system_label(detail)
                if system:
                    href = self._form["href"]
                    href_text = re.sub(r"\s+", " ", "".join(self._form["href_text"])).strip()
                    item = {
                        "system": system,
                        "detail": detail,
                        "constructive": self._form["constructive"],
                        "href": href,
                    }
                    if href_text:
                        item["href_text"] = href_text
                    self._theorem["formalizations"].append(item)
                self._form = None
            elif kind == "theorem" and self._theorem is not None:
                self._theorem["title"] = re.sub(
                    r"\s+", " ", self._theorem["title"]
                ).strip()
                self.theorems.append(self._theorem)
                self._theorem = None
                self._in_title = False

    def handle_data(self, data: str) -> None:
        if self._in_td:
            self._cell_text.append(data)
            return
        if self._in_title and self._theorem is not None:
            self._theorem["title"] += data
            return
        if self._form is not None:
            if self._in_form_anchor:
                self._form["href_text"].append(data)
            else:
                self._form["text"].append(data)


def _system_label(detail: str) -> str:
    text = re.sub(r"\s+", " ", detail).strip()
    if not text:
        return ""
    if "," in text:
        return text.split(",", 1)[0].strip()
    if ":" in text:
        return text.split(":", 1)[0].strip()
    return text


def parse_wiedijk(html_text: str) -> dict:
    parser = _WiedijkParser()
    parser.feed(html_text)
    parser.close()
    theorems = sorted(parser.theorems, key=lambda item: item["id"])
    return {
        "summary": parser.summary,
        "theorems": theorems,
        "parsed_counts": parsed_system_counts(theorems),
    }


def parse_hol_page(html_text: str) -> list[dict]:
    """Parse Wiedijk's HOL Light 100 page into numbered name lists.

    Names are the all-caps identifiers and theorem-name anchors that the
    page prints under each numbered heading. Statements are the ``<pre>``
    blocks in that same region. They are paired only when the two lists
    have equal length, in document order.
    """
    pattern = re.compile(
        r'(\d+)\.\s*<a name="(\d+)">([^<]*)</a>',
        re.I,
    )
    matches = list(pattern.finditer(html_text))
    records = []
    for index, match in enumerate(matches):
        end = matches[index + 1].start() if index + 1 < len(matches) else len(html_text)
        body = html_text[match.end() : end]
        title = html.unescape(match.group(3)).strip()
        printed = int(match.group(1))
        anchored = int(match.group(2))
        pres = [
            re.sub(r"\s+", " ", html.unescape(block)).strip()
            for block in re.findall(r"<pre>(.*?)</pre>", body, flags=re.S)
        ]
        body_wo_pre = re.sub(r"<pre>.*?</pre>", " ", body, flags=re.S)
        names = _hol_names(body_wo_pre)
        # The visible list number is the join key. A few headings on this
        # page repeat an earlier anchor name; that disagreement is kept
        # rather than used as the id.
        record = {
            "id": printed,
            "anchor_name": str(anchored),
            "anchor_matches_printed_number": printed == anchored,
            "title": re.sub(r"\s+", " ", title),
            "names": names,
            "statements": pres,
            "paired": len(names) == len(pres),
        }
        records.append(record)
    return records


def _hol_names(fragment: str) -> list[dict]:
    names: list[dict] = []
    pieces = re.split(r'(<a href="[^"]*">.*?</a>|<[^>]+>)', fragment, flags=re.S)
    pending: list[str] = []

    def flush() -> None:
        text = html.unescape("".join(pending))
        pending.clear()
        for token in re.findall(r"\b[A-Z][A-Z0-9_']+\b", text):
            names.append({"name": token, "href": None})

    for piece in pieces:
        anchor = re.match(r'<a href="([^"]*)">\s*([^<]*?)\s*</a>', piece, flags=re.S)
        if anchor:
            flush()
            name = html.unescape(anchor.group(2)).strip()
            if re.fullmatch(r"[A-Za-z_][A-Za-z0-9_']+", name):
                names.append({"name": name, "href": html.unescape(anchor.group(1))})
            continue
        if piece.startswith("<"):
            continue
        pending.append(piece)
    flush()
    return names


def parse_mm100(html_text: str) -> dict:
    """Parse Metamath's mm_100.html proved, supplementary, and todo lists."""
    todo_at = html_text.find('id="todo"')
    if todo_at < 0:
        done_html = html_text
        todo_html = ""
    else:
        done_html = html_text[:todo_at]
        todo_html = html_text[todo_at:]
    stated = re.search(
        r"Currently there are <b>(\d+)</b> proofs proven by Metamath",
        html_text,
    )
    done = []
    supplementary = []
    for block in re.findall(r"<li>(.*?)</li>", done_html, flags=re.S):
        name_match = re.search(r'<a name="([^"]+)">', block)
        if not name_match:
            continue
        anchor_name = name_match.group(1)
        links = _mm_links(block)
        if anchor_name.isdigit():
            done.append({"id": int(anchor_name), "links": links})
        else:
            title = re.sub(r"<[^>]+>", " ", block)
            title = re.sub(r"\s+", " ", html.unescape(title)).strip()
            supplementary.append(
                {"anchor": anchor_name, "text": title, "links": links}
            )
    todo = []
    for block in re.findall(r"<li>(.*?)</li>", todo_html, flags=re.S):
        name_match = re.search(r'<a name="(\d+)">', block)
        if not name_match:
            continue
        title = re.sub(r"<[^>]+>", " ", block)
        title = re.sub(r"\s+", " ", html.unescape(title)).strip()
        todo.append({"id": int(name_match.group(1)), "text": title})
    return {
        "page_stated_proved_count": int(stated.group(1)) if stated else None,
        "proved": done,
        "supplementary": supplementary,
        "not_formalized": todo,
    }


def _mm_links(block: str) -> list[dict]:
    links = []
    for attrs, text in re.findall(r"<a\s+([^>]*)>(.*?)</a>", block, flags=re.S):
        href_match = re.search(r'href="([^"]*)"', attrs)
        if not href_match:
            continue
        if re.search(r'\bname="', attrs) and "href" not in attrs:
            continue
        href = html.unescape(href_match.group(1))
        label = re.sub(r"\s+", " ", html.unescape(text)).strip()
        if not href.endswith(".html"):
            continue
        if not re.fullmatch(r"[A-Za-z0-9_'.+-]+", label):
            continue
        if "ileuni/" in href or href.startswith("ileuni/"):
            database = "iset.mm"
        elif "mpeuni/" in href or href.startswith("mpeuni/"):
            database = "set.mm"
        else:
            database = "unspecified"
        links.append({"label": label, "href": href, "database": database})
    return links


def parse_set_mm(text: str, *, comment_cap: int = 500, statement_cap: int = 400) -> list[dict]:
    """Parse proved assertions (``$p``) from a Metamath database."""
    records = []
    n = len(text)
    i = 0
    line = 1
    pending_comment: str | None = None
    comment_used = False
    previous: tuple[str, int, str | None] | None = None

    def take_token(start: int) -> tuple[str, int, int]:
        end = start
        token_line = line
        while end < n and not text[end].isspace():
            end += 1
        return text[start:end], token_line, end

    while i < n:
        if text.startswith("$(", i):
            close = text.find("$)", i + 2)
            if close < 0:
                break
            body = " ".join(text[i + 2 : close].split())
            newlines = text.count("\n", i, close + 2)
            i = close + 2
            line += newlines
            pending_comment = body
            comment_used = False
            continue
        char = text[i]
        if char == "\n":
            line += 1
            i += 1
            continue
        if char.isspace():
            i += 1
            continue
        token, token_line, i = take_token(i)
        attached = pending_comment if pending_comment is not None and not comment_used else None
        comment_used = True
        if token == "$p" and previous is not None:
            label, label_line, label_comment = previous
            statement: list[str] = []
            while i < n:
                while i < n and text[i].isspace():
                    if text[i] == "\n":
                        line += 1
                    i += 1
                if i >= n:
                    break
                if text.startswith("$(", i):
                    break
                math, _, i = take_token(i)
                if math == "$=":
                    break
                statement.append(math)
            while i < n:
                if text.startswith("$(", i):
                    break
                if text.startswith("$.", i):
                    i += 2
                    break
                if text[i] == "\n":
                    line += 1
                i += 1
            joined = " ".join(statement)
            comment = label_comment or ""
            records.append(
                {
                    "kind": "$p",
                    "name": label,
                    "line": label_line,
                    "comment": comment[:comment_cap],
                    "comment_truncated": len(comment) > comment_cap,
                    "statement": joined[:statement_cap],
                    "statement_truncated": len(joined) > statement_cap,
                }
            )
            previous = None
            continue
        previous = (token, token_line, attached)
    return records


def parse_decl_line(line: str) -> tuple[str, str | None] | None:
    stripped = line.lstrip()
    match = re.match(r"(theorem|lemma|corollary|proposition|definition)\b", stripped)
    if not match:
        return None
    kind = match.group(1)
    if kind not in _ISABELLE_KINDS:
        return None
    i = match.end()
    n = len(stripped)

    def skip_ws() -> None:
        nonlocal i
        while i < n and stripped[i] in " \t":
            i += 1

    def skip_group(open_ch: str, close_ch: str) -> None:
        nonlocal i
        depth = 0
        while i < n:
            if stripped[i] == open_ch:
                depth += 1
            elif stripped[i] == close_ch:
                depth -= 1
                i += 1
                if depth == 0:
                    return
                continue
            i += 1

    while True:
        skip_ws()
        if i >= n:
            return kind, None
        if stripped[i] == "(":
            skip_group("(", ")")
            continue
        if stripped[i] == "[":
            skip_group("[", "]")
            continue
        if stripped[i] in '":':
            return kind, None
        j = i
        while j < n and stripped[j] not in " \t([:\"":
            j += 1
        token = stripped[i:j]
        if not token or token in _ISABELLE_STOP or token in _ISABELLE_KINDS:
            return kind, None
        return kind, token


def parse_isabelle_thy(text: str) -> list[dict]:
    """Line-initial Isabelle declarations outside comments and quotations."""
    records = []
    in_comment = 0
    in_string = False
    cart = 0
    ml = 0
    for line_no, line in enumerate(text.splitlines(), start=1):
        idle = in_comment == 0 and not in_string and cart == 0 and ml == 0
        if idle:
            parsed = parse_decl_line(line)
            if parsed:
                kind, name = parsed
                records.append({"kind": kind, "name": name, "line": line_no})
        i = 0
        n = len(line)
        while i < n:
            if in_comment:
                if line.startswith("(*", i):
                    in_comment += 1
                    i += 2
                    continue
                if line.startswith("*)", i):
                    in_comment -= 1
                    i += 2
                    continue
                i += 1
                continue
            if in_string:
                if line[i] == "\\" and i + 1 < n:
                    i += 2
                    continue
                if line[i] == '"':
                    in_string = False
                i += 1
                continue
            if cart:
                if line[i] == "‹":
                    cart += 1
                elif line[i] == "›":
                    cart -= 1
                i += 1
                continue
            if ml:
                if line.startswith("{*", i):
                    ml += 1
                    i += 2
                    continue
                if line.startswith("*}", i):
                    ml -= 1
                    i += 2
                    continue
                i += 1
                continue
            if line.startswith("(*", i):
                in_comment = 1
                i += 2
                continue
            if line.startswith("{*", i):
                ml = 1
                i += 2
                continue
            char = line[i]
            if char == "‹":
                cart = 1
                i += 1
                continue
            if char == '"':
                in_string = True
                i += 1
                continue
            i += 1
    return records


def parse_coq_v(text: str) -> list[dict]:
    """Line-initial Coq/Rocq declarations outside comments and strings."""
    records = []
    in_comment = 0
    in_string = False
    for line_no, line in enumerate(text.splitlines(), start=1):
        idle = in_comment == 0 and not in_string
        if idle:
            match = _COQ_DECL.match(line.lstrip())
            if match:
                records.append(
                    {"kind": match.group(1), "name": match.group(2), "line": line_no}
                )
        i = 0
        n = len(line)
        while i < n:
            if in_comment:
                if line.startswith("(*", i):
                    in_comment += 1
                    i += 2
                    continue
                if line.startswith("*)", i):
                    in_comment -= 1
                    i += 2
                    continue
                i += 1
                continue
            if in_string:
                if line[i] == "\\" and i + 1 < n:
                    i += 2
                    continue
                if line[i] == '"':
                    in_string = False
                i += 1
                continue
            if line.startswith("(*", i):
                in_comment = 1
                i += 2
                continue
            if line[i] == '"':
                in_string = True
                i += 1
                continue
            i += 1
    return records


def logical_module(prefix: str, relative_v: str) -> str:
    """Coq ``-R`` logical name: prefix plus the path under that directory."""
    stem = relative_v[:-2] if relative_v.endswith(".v") else relative_v
    return prefix + "." + stem.replace("/", ".")


def parse_make_modules(root: Path) -> dict[str, dict]:
    """Map a ``.v`` path relative to ``root`` to the Make file's ``-R`` name.

    The deepest Make file that lists the path wins. ``test_suite`` Makes
    are ignored. This is the mapping printed by the repository, not a guess.
    """
    best: dict[str, tuple[int, str, str]] = {}
    for make in root.rglob("Make"):
        if "test_suite" in make.parts or ".git" in make.parts:
            continue
        text = make.read_text(encoding="utf-8", errors="replace")
        prefix = None
        base_rel = None
        for raw in text.splitlines():
            stripped = raw.strip()
            if not stripped.startswith("-R "):
                continue
            parts = stripped.split()
            if len(parts) >= 3:
                base_rel = parts[1]
                prefix = parts[2]
        if not prefix or base_rel is None:
            continue
        base = (make.parent / base_rel).resolve()
        for raw in text.splitlines():
            stripped = raw.strip()
            if not stripped.endswith(".v") or stripped.startswith(("#", "-")):
                continue
            listed = stripped.split()[0]
            absolute = (make.parent / listed).resolve()
            try:
                repo_rel = absolute.relative_to(root.resolve()).as_posix()
                inside = absolute.relative_to(base).as_posix()
            except ValueError:
                continue
            module = logical_module(prefix, inside)
            specificity = len(make.parent.parts)
            current = best.get(repo_rel)
            if current is None or specificity >= current[0]:
                best[repo_rel] = (specificity, module, make.relative_to(root).as_posix())
    return {
        path: {"module": module, "make": make}
        for path, (_, module, make) in best.items()
    }


def parse_hollight_ml(text: str) -> list[dict]:
    lines = text.splitlines()
    records = []
    for index, line in enumerate(lines):
        match = _HOL_LET.match(line)
        if not match:
            continue
        name = match.group(1)
        rest = match.group(2).strip()
        if not rest and index + 1 < len(lines):
            rest = lines[index + 1].strip()
        binder_match = _IDENT.match(rest)
        if not binder_match:
            continue
        binder = binder_match.group(0)
        if not is_theorem_binder(binder):
            continue
        records.append(
            {"name": name, "binder": binder, "line": index + 1}
        )
    return records


def parse_mizar_abs(text: str) -> dict:
    """Article title plus theorem, definition, and scheme labels."""
    lines = text.splitlines()
    title = None
    authors = None
    received = None
    items = []
    for line_no, raw in enumerate(lines, start=1):
        line = raw.rstrip()
        if title is None:
            titled = _MIZAR_TITLE.match(line)
            if titled and titled.group(1) and not titled.group(1).lower().startswith("by "):
                title = titled.group(1).strip()
        if authors is None:
            by = _MIZAR_BY.match(line)
            if by:
                authors = by.group(1).strip()
        if received is None:
            got = _MIZAR_RECEIVED.match(line)
            if got:
                received = got.group(1).strip()
        theorem = _MIZAR_THEOREM.match(line.strip())
        if theorem and line.strip().startswith("theorem"):
            label = None
            if theorem.group(1) and theorem.group(2):
                label = f"{theorem.group(1)}:{theorem.group(2)}"
            items.append(
                {
                    "kind": "theorem",
                    "label": label,
                    "line": line_no,
                    "gloss": (theorem.group(3) or "").strip() or None,
                }
            )
            continue
        scheme = _MIZAR_SCHEME.match(line.strip())
        if scheme and line.strip().startswith("scheme"):
            label = None
            if scheme.group(1) and scheme.group(2):
                label = f"{scheme.group(1)}:sch {scheme.group(2)}"
            items.append(
                {
                    "kind": "scheme",
                    "label": label,
                    "line": line_no,
                    "gloss": (scheme.group(3) or "").strip() or None,
                }
            )
            continue
        definition = _MIZAR_DEF_LABEL.match(line.strip())
        if definition:
            items.append(
                {
                    "kind": "definition",
                    "label": f"{definition.group(1)}:def {definition.group(2)}",
                    "line": line_no,
                    "gloss": (definition.group(3) or "").strip() or None,
                }
            )
            continue
        scheme_label = _MIZAR_SCH_LABEL.match(line.strip())
        if scheme_label and not line.strip().startswith("scheme"):
            # A scheme label on its own comment line, already counted when
            # the scheme keyword carried the same label, is skipped. A
            # comment-only scheme label with no scheme keyword is kept.
            label = f"{scheme_label.group(1)}:sch {scheme_label.group(2)}"
            if not any(item["label"] == label for item in items):
                items.append(
                    {
                        "kind": "scheme",
                        "label": label,
                        "line": line_no,
                        "gloss": (scheme_label.group(3) or "").strip() or None,
                    }
                )
    counts = Counter(item["kind"] for item in items)
    return {
        "title": title,
        "authors": authors,
        "received": received,
        "theorems": counts["theorem"],
        "definitions": counts["definition"],
        "schemes": counts["scheme"],
        "items": items,
    }


def parse_statements_yml(text: str) -> list[dict]:
    """Parse coq-100-theorems ``statements.yml`` records.

    The file is a list of mappings. Only the keys that file uses are kept,
    and ``statement: |`` blocks stay literal.
    """
    records: list[dict] = []
    current: dict | None = None
    mode: str | None = None
    buffer: list[str] = []

    def close_statement() -> None:
        nonlocal mode, buffer
        if current is not None and mode == "statement":
            while buffer and buffer[-1] == "":
                buffer.pop()
            current["statement"] = "\n".join(buffer)
        mode = None
        buffer = []

    for raw in text.splitlines():
        if raw.startswith("- theorem:"):
            close_statement()
            if current is not None:
                records.append(current)
            current = {"theorem": int(raw.split(":", 1)[1].strip())}
            continue
        if current is None:
            continue
        key_match = re.match(r"^  ([A-Za-z_]+):\s*(.*)$", raw)
        if key_match and not raw.startswith("    "):
            close_statement()
            key, value = key_match.group(1), key_match.group(2)
            if key == "statement" and value == "|":
                mode = "statement"
                buffer = []
            else:
                current[key] = value
            continue
        if mode == "statement":
            if raw.startswith("    "):
                buffer.append(raw[4:])
            elif raw.strip() == "":
                buffer.append("")
    close_statement()
    if current is not None:
        records.append(current)
    return records


def mizar_license_notice(text: str) -> str | None:
    """The license paragraph printed at the top of an abstract, verbatim."""
    lines = []
    capture = False
    for raw in text.splitlines():
        line = raw.strip()
        if line.startswith(":: This code can be distributed"):
            capture = True
        if not capture:
            continue
        if not line.startswith("::"):
            break
        lines.append(line[2:].strip())
        if "creativecommons.org/licenses" in line:
            break
    if not lines:
        return None
    return " ".join(part for part in lines if part)
