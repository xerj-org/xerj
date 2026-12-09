"""Shared helpers for the code_edit graders (python3 stdlib only).

Every grader is `python3 graders/<id>.py <run_tree>` and prints one JSON object
{"pass": bool, "checks": [...], "notes": str}. `pass` is the AND of the checks
marked required; informational checks (formatting, optional consistency) are
reported but never decide the grade.

Compile/test checks never build the run tree in place. A grader-owned mirror of
the read-only master corpus (one per cargo command family) receives the run's
changed files for one locked cargo invocation and is restored from master
afterwards, so:
  * the cargo target dir stays warm across hundreds of runs,
  * cargo's mtime fingerprints cannot reuse an artifact built from another
    run's edits (every overlaid or restored file gets a fresh mtime),
  * concurrent graders serialise on a per-mirror flock.
Cargo runs only when the run's changes are confined to the task's allowed set,
so the crates outside the overlay are byte-identical to master.
"""

import fcntl
import fnmatch
import json
import os
import re
import shutil
import subprocess
import sys
import time

MASTER = os.environ.get(
    "XERJ_BENCH_MASTER", "/home/user/ai/xerj-bench-data/corpus/xerj-6dc137b19"
)
WORKSPACES = os.environ.get(
    "XERJ_BENCH_GRADER_WS", "/home/user/ai/xerj-bench-data/grader-ws"
)
HERE = os.path.dirname(os.path.abspath(__file__))
FIXTURES = os.path.join(os.path.dirname(HERE), "fixtures")
CARGO_JOBS = os.environ.get("XERJ_BENCH_CARGO_JOBS", "8")
CARGO_TIMEOUT = int(os.environ.get("XERJ_BENCH_CARGO_TIMEOUT", "1200"))

# Paths an agent's tooling may leave behind that are not part of its answer.
IGNORED_PARTS = {".git", "target", "__pycache__", "node_modules", ".xerj", ".claude"}
IGNORED_SUFFIXES = (".orig", ".rej", ".bak", ".swp", "~", ".pyc")
IGNORED_FILES = {"engine/Cargo.lock"}  # an offline cargo run may rewrite it


def _ignored(rel):
    parts = rel.split("/")
    if any(p in IGNORED_PARTS for p in parts[:-1]):
        return True
    if rel in IGNORED_FILES:
        return True
    return rel.endswith(IGNORED_SUFFIXES)


def _walk(root):
    out = set()
    for dirpath, dirnames, filenames in os.walk(root):
        rel_dir = os.path.relpath(dirpath, root)
        rel_dir = "" if rel_dir == "." else rel_dir + "/"
        dirnames[:] = [d for d in dirnames if d not in IGNORED_PARTS]
        for name in filenames:
            rel = rel_dir + name
            if not _ignored(rel):
                out.add(rel)
    return out


def _same(a, b):
    try:
        if os.path.getsize(a) != os.path.getsize(b):
            return False
        with open(a, "rb") as fa, open(b, "rb") as fb:
            return fa.read() == fb.read()
    except OSError:
        return False


def changed_files(tree):
    """{rel_path: 'M'|'A'|'D'} for every difference between tree and master."""
    t, m = _walk(tree), _walk(MASTER)
    out = {}
    for rel in t | m:
        if rel not in m:
            out[rel] = "A"
        elif rel not in t:
            out[rel] = "D"
        elif not _same(os.path.join(tree, rel), os.path.join(MASTER, rel)):
            out[rel] = "M"
    return dict(sorted(out.items()))


def matches(rel, globs):
    return any(fnmatch.fnmatchcase(rel, g) for g in globs)


def read(root, rel):
    try:
        with open(os.path.join(root, rel), encoding="utf-8", errors="replace") as f:
            return f.read()
    except OSError:
        return None


def master(rel):
    return read(MASTER, rel)


def strip_comments(src):
    """Rust source with // and /* */ comments blanked (strings kept; good enough
    for 'is this identifier used in code' checks)."""
    out, i, n = [], 0, len(src)
    in_str = False
    while i < n:
        c = src[i]
        if in_str:
            out.append(c)
            if c == "\\" and i + 1 < n:
                out.append(src[i + 1])
                i += 2
                continue
            if c == '"':
                in_str = False
            i += 1
            continue
        if c == '"':
            in_str = True
            out.append(c)
            i += 1
            continue
        if src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            out.append(" " * (j - i))
            i = j
            continue
        if src.startswith("/*", i):
            j = src.find("*/", i + 2)
            j = n if j < 0 else j + 2
            out.append(re.sub(r"[^\n]", " ", src[i:j]))
            i = j
            continue
        out.append(c)
        i += 1
    return "".join(out)


def fn_body(src, name):
    """Text of `fn name(...) ... { ... }` (first match, brace-balanced), or None."""
    m = re.search(r"\bfn\s+" + re.escape(name) + r"\b", src)
    if not m:
        return None
    i = src.find("{", m.end())
    if i < 0:
        return None
    depth = 0
    for j in range(i, len(src)):
        if src[j] == "{":
            depth += 1
        elif src[j] == "}":
            depth -= 1
            if depth == 0:
                return src[m.start(): j + 1]
    return None


def scope_check(changes, allowed, required_any=None):
    """Required check: every change is inside `allowed` globs."""
    outside = [f"{s} {p}" for p, s in changes.items() if not matches(p, allowed)]
    ok = not outside
    detail = "changed: " + (", ".join(f"{s} {p}" for p, s in changes.items()) or "(nothing)")
    if outside:
        detail += " | OUTSIDE allowed set: " + ", ".join(outside)
    return check("only allowed paths changed", ok, detail)


def check(name, ok, detail="", required=True):
    return {"name": name, "ok": bool(ok), "required": required, "detail": detail}


def rustfmt_checks(tree, rels):
    """Per changed .rs file: parse errors are required failures; formatting
    drift is informational (rustfmt version skew must not fail a run)."""
    out = []
    if not shutil.which("rustfmt"):
        return [check("rustfmt available", True, "rustfmt not on PATH; skipped", required=False)]
    for rel in rels:
        if not rel.endswith(".rs") or not os.path.exists(os.path.join(tree, rel)):
            continue
        src = read(tree, rel)
        # Format from stdin so `mod x;` children are not pulled in.
        p = subprocess.run(
            ["rustfmt", "--edition", "2021", "--emit", "stdout", "--quiet"],
            input=src, capture_output=True, text=True, timeout=120,
        )
        parse_error = p.returncode != 0 and "error" in p.stderr
        out.append(check(f"{rel} parses (rustfmt)", not parse_error,
                         p.stderr.strip()[-600:] if parse_error else "ok"))
        if not parse_error:
            out.append(check(f"{rel} is rustfmt-clean", p.stdout == src,
                             "formatted" if p.stdout == src else "rustfmt would reformat",
                             required=False))
    return out


class Mirror:
    """A locked, warm copy of master used for cargo; restored on exit."""

    def __init__(self, name):
        self.root = os.path.join(WORKSPACES, name)
        self.lock_path = os.path.join(WORKSPACES, name + ".lock")
        self.journal = os.path.join(WORKSPACES, name + ".touched.json")
        self.touched = []

    def __enter__(self):
        os.makedirs(WORKSPACES, exist_ok=True)
        self.lock = open(self.lock_path, "w")
        fcntl.flock(self.lock, fcntl.LOCK_EX)
        if not os.path.isdir(os.path.join(self.root, "engine")):
            tmp = self.root + ".init"
            shutil.rmtree(tmp, ignore_errors=True)
            shutil.copytree(MASTER, tmp, symlinks=True)
            os.makedirs(os.path.join(tmp, "landing", "docs"), exist_ok=True)
            shutil.copyfile(os.path.join(FIXTURES, "landing_docs_config.html"),
                            os.path.join(tmp, "landing", "docs", "config.html"))
            shutil.rmtree(self.root, ignore_errors=True)
            os.rename(tmp, self.root)
        self._restore_from_journal()
        return self

    def _restore_from_journal(self):
        if os.path.exists(self.journal):
            with open(self.journal) as f:
                stale = json.load(f)
            for rel in stale:
                self._restore(rel)
            os.remove(self.journal)

    def _restore(self, rel):
        dst = os.path.join(self.root, rel)
        src = os.path.join(MASTER, rel)
        if os.path.exists(src):
            os.makedirs(os.path.dirname(dst), exist_ok=True)
            shutil.copyfile(src, dst)  # fresh mtime: cargo must rebuild
        elif os.path.exists(dst):
            os.remove(dst)

    def _note(self, rel):
        if rel not in self.touched:
            self.touched.append(rel)
            with open(self.journal, "w") as f:
                json.dump(self.touched, f)

    def overlay(self, tree, rels):
        for rel in rels:
            self._note(rel)
            src, dst = os.path.join(tree, rel), os.path.join(self.root, rel)
            if os.path.exists(src):
                os.makedirs(os.path.dirname(dst), exist_ok=True)
                shutil.copyfile(src, dst)
            elif os.path.exists(dst):
                os.remove(dst)

    def write(self, rel, text):
        self._note(rel)
        path = os.path.join(self.root, rel)
        with open(path, "w", encoding="utf-8") as f:
            f.write(text)

    def text(self, rel):
        return read(self.root, rel)

    def cargo(self, args):
        env = dict(os.environ)
        env["CARGO_TARGET_DIR"] = os.path.join(self.root, "target")
        env["CARGO_TERM_COLOR"] = "never"
        env.pop("RUSTFLAGS", None)
        cmd = ["cargo"] + args[:1] + ["--offline", "-j", CARGO_JOBS] + args[1:]
        t0 = time.time()
        try:
            p = subprocess.run(cmd, cwd=os.path.join(self.root, "engine"), env=env,
                               capture_output=True, text=True, timeout=CARGO_TIMEOUT)
            rc, out = p.returncode, p.stdout + p.stderr
        except subprocess.TimeoutExpired as e:
            rc, out = 124, f"timeout after {CARGO_TIMEOUT}s: {e}"
        return rc, out, round(time.time() - t0, 1)

    def __exit__(self, *exc):
        for rel in self.touched:
            self._restore(rel)
        if os.path.exists(self.journal):
            os.remove(self.journal)
        fcntl.flock(self.lock, fcntl.LOCK_UN)
        self.lock.close()
        return False


def tail(text, n=1500):
    text = text or ""
    errs = [l for l in text.splitlines() if l.startswith("error") or "panicked" in l
            or l.startswith("test ") or "FAILED" in l or "test result" in l]
    s = "\n".join(errs[-25:]) if errs else text[-n:]
    return s[-n:]


def finish(checks, notes="", t0=None):
    passed = all(c["ok"] for c in checks if c["required"])
    if t0 is not None:
        notes = (notes + " " if notes else "") + f"grader_seconds={time.time() - t0:.1f}"
    print(json.dumps({"pass": passed, "checks": checks, "notes": notes}, indent=1))
    return 0


def tree_arg():
    if len(sys.argv) != 2 or not os.path.isdir(sys.argv[1]):
        print(json.dumps({"pass": False, "checks": [], "notes": "usage: <grader>.py <run_tree>"}))
        sys.exit(2)
    return os.path.abspath(sys.argv[1])


# ─── Standalone extraction (code_edit2) ──────────────────────────────────────
# Some pure functions live in crates whose test build is too heavy (or does not
# build on this host). Those graders lift the agent's pure items out of the file
# and compile them with plain `rustc --test` next to the hidden tests.

def _skip_literal(src, i):
    """If src[i] starts a string/char/raw-string literal, return the index just
    past it; else None. Lifetimes (`'a`) are not literals."""
    c = src[i]
    if c == "r" and i + 1 < len(src) and src[i + 1] in '#"' and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
        j = i + 1
        hashes = 0
        while j < len(src) and src[j] == "#":
            hashes += 1
            j += 1
        if j < len(src) and src[j] == '"':
            end = src.find('"' + "#" * hashes, j + 1)
            return len(src) if end < 0 else end + 1 + hashes
        return None
    if c == '"':
        j = i + 1
        while j < len(src):
            if src[j] == "\\":
                j += 2
                continue
            if src[j] == '"':
                return j + 1
            j += 1
        return len(src)
    if c == "'":
        # char literal: 'x' or '\n' or '\u{..}'
        if i + 2 < len(src) and src[i + 1] != "\\" and src[i + 2] == "'":
            return i + 3
        if i + 1 < len(src) and src[i + 1] == "\\":
            end = src.find("'", i + 2)
            return None if end < 0 or end - i > 12 else end + 1
    return None


def top_level_items(src):
    """Split Rust source into top-level items: [(text, head)] where head is
    the item's first non-attribute line. Comments are blanked first."""
    src = strip_comments(src)
    items, i, n, start, depth = [], 0, len(src), 0, 0
    while i < n:
        j = _skip_literal(src, i)
        if j is not None:
            i = j
            continue
        c = src[i]
        if c in "{([":
            depth += 1
        elif c in "})]":
            depth -= 1
            if depth == 0 and c == "}":
                # an item ending in a block (fn, impl, struct, mod) unless a
                # `;` follows directly (e.g. `static X: T = T { .. };`)
                k = i + 1
                while k < n and src[k] in " \t":
                    k += 1
                if k < n and src[k] == ";":
                    i = k
                items.append(src[start:i + 1])
                start = i + 1
        elif c == ";" and depth == 0:
            items.append(src[start:i + 1])
            start = i + 1
        elif c == "]" and depth == 0:
            pass
        i += 1
    out = []
    for text in items:
        t = text.strip()
        if not t:
            continue
        head = "\n".join(l for l in t.splitlines() if l.strip() and not l.strip().startswith("#[")) or t
        out.append((t, head.strip()))
    return out


def rustc_test(code, name, extra_args=()):
    """Compile `code` with `rustc --test` in a temp dir and run it.
    Returns (rc, output, seconds)."""
    import tempfile
    t0 = time.time()
    d = tempfile.mkdtemp(prefix="ce2-rustc-")
    try:
        src = os.path.join(d, name + ".rs")
        with open(src, "w", encoding="utf-8") as f:
            f.write(code)
        p = subprocess.run(["rustc", "--edition", "2021", "--test", "-O", "-o",
                            os.path.join(d, name), src], capture_output=True, text=True,
                           timeout=600)
        if p.returncode != 0:
            return p.returncode, "COMPILE ERROR\n" + p.stderr, round(time.time() - t0, 1)
        r = subprocess.run([os.path.join(d, name)] + list(extra_args), capture_output=True,
                           text=True, timeout=600)
        return r.returncode, r.stdout + r.stderr, round(time.time() - t0, 1)
    finally:
        shutil.rmtree(d, ignore_errors=True)
