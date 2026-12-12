"""A YAML subset parser for the Mathlib lists and the 1000-plus frontmatter.

The files this corpus reads are block mappings, block sequences (including a
sequence whose ``-`` sits at the same column as its key), nested mappings,
single- and double-quoted scalars, and one-line flow sequences. They do not
use anchors, tags, block scalars, or flow mappings. Anything else raises
``YamlError`` so a new upstream shape fails the refresh instead of being
skipped.
"""

from __future__ import annotations

_NEST = object()


class _Block:
    def __init__(self, style: str):
        self.style = style


class YamlError(ValueError):
    pass


def parse(text: str):
    return _Parser(text).parse()


def _unquote(raw: str, line_no: int):
    """Return (value, rest). ``value`` is ``_NEST`` when ``raw`` is empty."""
    s = raw.strip()
    if s == "":
        return _NEST, ""
    if s[0] == "'":
        out = []
        i = 1
        while i < len(s):
            if s[i] == "'":
                if i + 1 < len(s) and s[i + 1] == "'":
                    out.append("'")
                    i += 2
                    continue
                return "".join(out), s[i + 1:]
            out.append(s[i])
            i += 1
        raise YamlError(f"line {line_no}: unclosed single quote")
    if s[0] == '"':
        out = []
        i = 1
        while i < len(s):
            if s[i] == "\\":
                if i + 1 >= len(s):
                    raise YamlError(f"line {line_no}: dangling escape")
                esc = s[i + 1]
                out.append({"n": "\n", "t": "\t", "\\": "\\", '"': '"'}.get(esc, esc))
                i += 2
                continue
            if s[i] == '"':
                return "".join(out), s[i + 1:]
            out.append(s[i])
            i += 1
        raise YamlError(f"line {line_no}: unclosed double quote")
    if s[0] == "[":
        return _flow_seq(s, line_no)
    if s[0] in ">|":
        # ``>-`` / ``|-`` and the same without a chomp marker. The body is the
        # following indented lines; ``_Parser._block_scalar`` reads them.
        marker = s[1:].strip()
        if marker not in ("", "-", "+"):
            raise YamlError(f"line {line_no}: unsupported block scalar {s!r}")
        return _Block(s[0]), ""
    if s[0] == "{":
        raise YamlError(f"line {line_no}: flow mappings are not supported")
    # A trailing `` # comment`` only applies when the value was quoted.
    return s, ""


def _flow_seq(s: str, line_no: int):
    if not s.endswith("]") or "[" in s[1:-1]:
        # One-line only. A ``]`` inside a quote is not expected in these files.
        if s.count("[") != 1 or not s.endswith("]"):
            raise YamlError(f"line {line_no}: only one-line flow sequences are supported")
    body = s[1:-1].strip()
    if body == "":
        return [], ""
    items = []
    cur = []
    in_q = None
    for ch in body:
        if in_q:
            cur.append(ch)
            if ch == in_q:
                in_q = None
            continue
        if ch in "'\"":
            in_q = ch
            cur.append(ch)
            continue
        if ch == ",":
            items.append("".join(cur).strip())
            cur = []
            continue
        cur.append(ch)
    if in_q:
        raise YamlError(f"line {line_no}: unclosed quote in flow sequence")
    items.append("".join(cur).strip())
    values = []
    for item in items:
        if item == "":
            raise YamlError(f"line {line_no}: empty flow-sequence item")
        val, rest = _unquote(item, line_no)
        if rest.strip():
            raise YamlError(f"line {line_no}: trailing {rest!r} in flow sequence")
        if val is _NEST:
            raise YamlError(f"line {line_no}: empty flow-sequence item")
        values.append(val)
    return values, ""


def _split_key(stripped: str, line_no: int):
    """Split ``key: value`` or a quoted key. Value ``_NEST`` means nested."""
    if stripped.startswith('"') or stripped.startswith("'"):
        key, rest = _unquote(stripped, line_no)
        rest = rest.lstrip()
        if not rest.startswith(":"):
            raise YamlError(f"line {line_no}: expected ':' after quoted key")
        val, trailing = _unquote(rest[1:], line_no)
    else:
        if ":" not in stripped:
            raise YamlError(f"line {line_no}: expected key: value, got {stripped!r}")
        key, raw_val = stripped.split(":", 1)
        key = key.strip()
        if key == "":
            raise YamlError(f"line {line_no}: empty key")
        val, trailing = _unquote(raw_val, line_no)
    trailing = trailing.strip()
    if trailing.startswith("#"):
        trailing = ""
    if trailing:
        raise YamlError(f"line {line_no}: trailing {trailing!r}")
    return key, val


class _Parser:
    def __init__(self, text: str):
        self.lines: list[tuple[int, str]] = []
        for n, raw in enumerate(text.splitlines(), 1):
            if not raw.strip() or raw.lstrip().startswith("#") or raw.strip() == "---":
                continue
            self.lines.append((n, raw.replace("\t", "    ")))
        self.i = 0

    def parse(self):
        if not self.lines:
            return None
        return self._block(self._indent(self.lines[0][1]))

    def _indent(self, line: str) -> int:
        return len(line) - len(line.lstrip(" "))

    def _block(self, ind: int):
        if self.i >= len(self.lines):
            return None
        if self.lines[self.i][1].lstrip().startswith("- "):
            return self._list(ind)
        return self._dict(ind)

    def _dict(self, ind: int):
        out: dict = {}
        while self.i < len(self.lines):
            n, line = self.lines[self.i]
            cur = self._indent(line)
            if cur < ind:
                break
            stripped = line.strip()
            if cur == ind and stripped.startswith("- "):
                break
            if cur != ind:
                raise YamlError(f"line {n}: expected indent {ind}, got {cur}")
            key, val = _split_key(stripped, n)
            self.i += 1
            out[key] = self._nested(val, cur)
        return out

    def _list(self, ind: int):
        out = []
        while self.i < len(self.lines):
            n, line = self.lines[self.i]
            cur = self._indent(line)
            stripped = line.strip()
            if cur < ind or not stripped.startswith("- "):
                break
            if cur != ind:
                raise YamlError(f"line {n}: expected list indent {ind}, got {cur}")
            rest = stripped[2:]
            self.i += 1
            if rest.strip() == "":
                if self.i < len(self.lines) and self._indent(self.lines[self.i][1]) > cur:
                    out.append(self._block(self._indent(self.lines[self.i][1])))
                else:
                    out.append(None)
                continue
            # A mapping item (``- key: value``) or a scalar item.
            try:
                key, val = _split_key(rest, n)
            except YamlError:
                key = None
                val = None
            if key is None:
                scalar, trailing = _unquote(rest, n)
                if trailing.strip():
                    raise YamlError(f"line {n}: trailing {trailing!r}")
                out.append(None if scalar is _NEST else scalar)
                continue
            item: dict = {}
            item[key] = self._nested(val, cur)
            while self.i < len(self.lines):
                n2, line2 = self.lines[self.i]
                ind2 = self._indent(line2)
                if ind2 <= cur or line2.lstrip().startswith("- "):
                    break
                key2, val2 = _split_key(line2.strip(), n2)
                self.i += 1
                item[key2] = self._nested(val2, ind2)
            out.append(item)
        return out

    def _block_scalar(self, style: str, key_indent: int) -> str:
        chunks = []
        while self.i < len(self.lines):
            _n, line = self.lines[self.i]
            if self._indent(line) <= key_indent:
                break
            chunks.append(line.strip())
            self.i += 1
        if style == ">":
            return " ".join(chunks)
        return "\n".join(chunks)

    def _nested(self, val, key_indent: int):
        if isinstance(val, _Block):
            return self._block_scalar(val.style, key_indent)
        if val is not _NEST:
            return val
        if self.i >= len(self.lines):
            return None
        _n, nxt = self.lines[self.i]
        ind = self._indent(nxt)
        if ind < key_indent:
            return None
        if nxt.lstrip().startswith("- "):
            return self._list(ind)
        if ind == key_indent:
            return None
        # A quoted scalar on the next line is the value of a long key
        # (``some key:\n  'Decl.name'``), not a nested mapping whose key is quoted.
        stripped = nxt.strip()
        if stripped.startswith(("'", '"')):
            n, _line = self.lines[self.i]
            scalar, rest = _unquote(stripped, n)
            rest = rest.strip()
            if rest.startswith("#"):
                rest = ""
            if rest == "":
                self.i += 1
                return None if scalar is _NEST else scalar
        return self._dict(ind)
