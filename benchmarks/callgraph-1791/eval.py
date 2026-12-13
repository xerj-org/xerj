#!/usr/bin/env python3
"""Measured precision & recall benchmark for XERJ AST call-graph queries (#1791).

Runs a real local XERJ node, indexes two real codebases on disk with
`xerj autoindex` (Rust: `engine/crates/xerj-common/src`; Python: `scripts/seo`),
queries the live node via `xerj callees`, `xerj callers`, and `xerj impact`,
and compares every returned edge against independent ground truth (Python `ast`
for Python; a comment/string-aware syntactic Rust call scanner for Rust).

Also audits indirect/dynamic-dispatch sites (callbacks passed as values like
`.map(fn)` / `key=fn`, `getattr(...)`, and `dyn Trait` dispatch) and records
every false positive and false negative explicitly in `results.json`.

Usage:
    XERJ_BIN=/path/to/xerj python3 benchmarks/callgraph-1791/eval.py
"""

from __future__ import annotations

import ast
import json
import os
import pathlib
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
from collections import defaultdict

ROOT = pathlib.Path(__file__).resolve().parents[2]
OUT_JSON = pathlib.Path(__file__).resolve().parent / "results.json"

RUST_CORPUS = ROOT / "engine/crates/xerj-common/src"
PY_CORPUS = ROOT / "scripts/perf"

# Rust keywords that can precede `(` without being function calls.
RUST_KEYWORDS = {
    "if", "else", "while", "for", "loop", "match", "return", "let", "mut",
    "pub", "fn", "struct", "enum", "trait", "impl", "mod", "use", "type",
    "const", "static", "where", "as", "in", "ref", "move", "async", "await",
    "unsafe", "extern", "crate", "super", "self", "Self", "Some", "None",
    "Ok", "Err", "true", "false", "break", "continue", "yield", "dyn",
}
# Python builtins/keywords not treated as user-defined targets when sampling targets.
PY_SKIP_TARGETS = {
    "len", "str", "int", "float", "bool", "list", "dict", "set", "tuple",
    "range", "enumerate", "zip", "sorted", "min", "max", "sum", "any", "all",
    "print", "open", "isinstance", "hasattr", "getattr", "setattr", "super",
    "type", "repr", "ord", "chr", "abs", "round", "format", "ValueError",
    "TypeError", "RuntimeError", "KeyError", "IndexError", "OSError", "Exception",
    "Path", "get", "items", "keys", "values", "append", "extend", "join",
    "split", "strip", "lstrip", "rstrip", "replace", "lower", "upper",
    "startswith", "endswith", "read_text", "write_text", "exists", "mkdir",
    "add", "update", "pop", "sort", "group", "search", "match", "sub", "findall",
    "compile", "loads", "dumps", "load", "dump",
}


def find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def find_xerj_bin() -> pathlib.Path:
    env = os.environ.get("XERJ_BIN")
    if env and pathlib.Path(env).is_file():
        return pathlib.Path(env)
    candidates = [
        pathlib.Path(os.environ.get("CARGO_TARGET_DIR", "")) / "debug/xerj",
        pathlib.Path(os.environ.get("CARGO_TARGET_DIR", "")) / "release/xerj",
        ROOT / "engine/target/debug/xerj",
        ROOT / "engine/target/release/xerj",
    ]
    for c in candidates:
        if c.is_file() and os.access(c, os.X_OK):
            return c
    raise FileNotFoundError(
        "Could not find `xerj` binary; set XERJ_BIN=/path/to/xerj"
    )


def wait_for_node(base_url: str, timeout: float = 30.0) -> None:
    deadline = time.time() + timeout
    last_err = None
    while time.time() < deadline:
        try:
            with urllib.request.urlopen(f"{base_url}/", timeout=2) as r:
                if r.status == 200:
                    return
        except Exception as exc:
            last_err = exc
        time.sleep(0.2)
    raise RuntimeError(f"XERJ node at {base_url} did not become ready: {last_err}")


def run_cli_json(xerj_bin: pathlib.Path, subcmd: str, args: list[str], url: str) -> tuple[dict, float]:
    cmd = [str(xerj_bin), subcmd, *args, "--json", "--url", url, "--disable-feedback"]
    t0 = time.perf_counter()
    proc = subprocess.run(
        cmd,
        capture_output=True,
        text=True,
        env={**os.environ, "XERJ_NO_AUTOSTART": "1", "XERJ_DISABLE_FEEDBACK": "true"},
        timeout=30,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    if proc.returncode != 0:
        raise RuntimeError(
            f"Command failed ({proc.returncode}): {' '.join(cmd)}\n"
            f"stdout: {proc.stdout}\nstderr: {proc.stderr}"
        )
    return json.loads(proc.stdout), elapsed_ms


# ── Ground truth: Python (`ast` compiler module) ─────────────────────────────

def python_ground_truth(corpus_dir: pathlib.Path) -> dict:
    """Parse every .py file with Python's stdlib `ast` module.

    Returns:
      defs: {(rel_path, fn_name): {"line": int, "callees": set[str], "indirect": list[dict]}}
      direct_callers: {callee_name: set[(rel_path, caller_name)]}
      indirect_sites: {fn_name: list[dict]}  # callbacks/getattr/dict-dispatch misses
    """
    defs = {}
    direct_callers: dict[str, set[tuple[str, str]]] = defaultdict(set)
    indirect_sites: dict[str, list[dict]] = defaultdict(list)

    py_files = sorted(corpus_dir.rglob("*.py"))
    # Collect all defined function names in corpus first for callback detection.
    all_defined_names: set[str] = set()
    parsed_files: list[tuple[str, ast.Module]] = []
    for f in py_files:
        rel = f.relative_to(corpus_dir).as_posix()
        try:
            tree = ast.parse(f.read_text(encoding="utf-8"), filename=rel)
        except SyntaxError:
            continue
        parsed_files.append((rel, tree))
        for node in ast.walk(tree):
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                all_defined_names.add(node.name)

    def walk_body(fn_node: ast.AST, rel: str, fn_name: str) -> tuple[set[str], list[dict]]:
        callees: set[str] = set()
        indirect: list[dict] = []

        def visit(n: ast.AST) -> None:
            if n is not fn_node and isinstance(
                n, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)
            ):
                return
            if isinstance(n, ast.Call):
                func = n.func
                if isinstance(func, ast.Name):
                    if func.id not in ("super", "self", "cls", "True", "False", "None"):
                        callees.add(func.id)
                    # Dynamic dispatch via getattr(obj, name)(...)
                    if func.id == "getattr":
                        indirect.append({
                            "kind": "getattr_dynamic_dispatch",
                            "path": rel,
                            "caller": fn_name,
                            "line": getattr(n, "lineno", 0),
                        })
                elif isinstance(func, ast.Attribute):
                    if func.attr not in ("super", "self", "cls"):
                        callees.add(func.attr)
                # Detect callbacks passed as value arguments (e.g. map(fn, xs), key=fn).
                for arg in list(n.args) + [kw.value for kw in n.keywords]:
                    if isinstance(arg, ast.Name) and arg.id in all_defined_names and arg.id != fn_name:
                        indirect.append({
                            "kind": "callback_passed_as_value",
                            "target": arg.id,
                            "path": rel,
                            "caller": fn_name,
                            "line": getattr(arg, "lineno", 0),
                        })
            for child in ast.iter_child_nodes(n):
                visit(child)

        for stmt in getattr(fn_node, "body", []):
            visit(stmt)
        return callees, indirect

    for rel, tree in parsed_files:
        for node in ast.walk(tree):
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                callees, indirect = walk_body(node, rel, node.name)
                key = (rel, node.name)
                # If duplicate name in same file (e.g. two methods), union callees.
                if key in defs:
                    defs[key]["callees"] |= callees
                    defs[key]["indirect"].extend(indirect)
                else:
                    defs[key] = {
                        "line": node.lineno,
                        "callees": callees,
                        "indirect": indirect,
                    }
                for c in callees:
                    direct_callers[c].add((rel, node.name))
                for ind in indirect:
                    if "target" in ind:
                        indirect_sites[ind["target"]].append(ind)

    return {
        "files": len(parsed_files),
        "defs": defs,
        "direct_callers": direct_callers,
        "indirect_sites": indirect_sites,
    }


# ── Ground truth: Rust (comment/string-stripped syntactic scanner) ───────────

def strip_rust_comments_and_strings(src: str) -> str:
    """Replace comments, string literals, raw strings, and char literals with spaces
    while preserving newlines so line numbers stay exact."""
    out = []
    i = 0
    n = len(src)
    while i < n:
        c = src[i]
        # Line comment
        if c == "/" and i + 1 < n and src[i + 1] == "/":
            while i < n and src[i] != "\n":
                out.append(" ")
                i += 1
            continue
        # Block comment (nested in Rust)
        if c == "/" and i + 1 < n and src[i + 1] == "*":
            depth = 1
            out.extend("  ")
            i += 2
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    out.extend("  ")
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    out.extend("  ")
                    i += 2
                else:
                    out.append("\n" if src[i] == "\n" else " ")
                    i += 1
            continue
        # Raw string r#"..."# or br#"..."#
        if (c == "r" or (c == "b" and i + 1 < n and src[i + 1] == "r")) and (
            i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")
        ):
            j = i + (2 if c == "b" else 1)
            hashes = 0
            while j < n and src[j] == "#":
                hashes += 1
                j += 1
            if j < n and src[j] == '"':
                out.extend(" " * (j - i + 1))
                i = j + 1
                end_seq = '"' + ("#" * hashes)
                while i < n:
                    if src.startswith(end_seq, i):
                        out.extend(" " * len(end_seq))
                        i += len(end_seq)
                        break
                    out.append("\n" if src[i] == "\n" else " ")
                    i += 1
                continue
        # Byte or normal string "..."
        if c == '"':
            out.append(" ")
            i += 1
            while i < n:
                if src[i] == "\\" and i + 1 < n:
                    out.append("\n" if src[i + 1] == "\n" else " ")
                    out.append(" ")
                    i += 2
                elif src[i] == '"':
                    out.append(" ")
                    i += 1
                    break
                else:
                    out.append("\n" if src[i] == "\n" else " ")
                    i += 1
            continue
        # Char literal 'x' or '\n' (avoid lifetimes like 'a)
        if c == "'":
            if i + 2 < n and src[i + 1] == "\\":
                k = i + 2
                while k < n and src[k] not in ("'", "\n"):
                    k += 1
                if k < n and src[k] == "'":
                    out.extend(" " * (k - i + 1))
                    i = k + 1
                    continue
            elif i + 2 < n and src[i + 2] == "'" and src[i + 1] != "\n":
                out.extend("   ")
                i += 3
                continue
        out.append(c)
        i += 1
    return "".join(out)


FN_HEAD_RE = re.compile(
    r"\b(?:pub(?:\s*\([^)]*\))?\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)\b"
)
# Matches `foo(`, `foo::<...>(`, `foo!(`, `foo![`, `foo!{`
RUST_CALL_RE = re.compile(
    r"(?<![A-Za-z0-9_])([A-Za-z_][A-Za-z0-9_]*)(?:\s*::\s*<[^>]*>)?\s*(?:!\s*[\(\[\{]|\()"
)
# Matches `.map(fn_name)` / `.and_then(fn_name)` / `.filter(fn_name)` style fn-ptr callbacks
RUST_CALLBACK_RE = re.compile(
    r"\.(?:map|and_then|or_else|filter|filter_map|map_err|ok_or_else|unwrap_or_else|for_each|any|all|find|inspect)\s*\(\s*(?:[A-Za-z_][A-Za-z0-9_]*::)*([A-Za-z_][A-Za-z0-9_]*)\s*\)"
)


def rust_ground_truth(corpus_dir: pathlib.Path) -> dict:
    """Extract ground-truth function bodies, direct calls, and fn-ptr callback sites."""
    defs = {}
    direct_callers: dict[str, set[tuple[str, str]]] = defaultdict(set)
    indirect_sites: dict[str, list[dict]] = defaultdict(list)

    rs_files = sorted(corpus_dir.rglob("*.rs"))
    cleaned_files: list[tuple[str, str]] = []
    all_fn_names: set[str] = set()

    for f in rs_files:
        rel = f.relative_to(corpus_dir).as_posix()
        clean = strip_rust_comments_and_strings(f.read_text(encoding="utf-8"))
        cleaned_files.append((rel, clean))
        for m in FN_HEAD_RE.finditer(clean):
            all_fn_names.add(m.group(1))

    for rel, clean in cleaned_files:
        # Find each `fn name(...) { ... }` body via balanced braces.
        # Record byte spans so nested `fn` bodies can be masked out of outer fns.
        fns: list[tuple[str, int, int, int]] = []  # (name, line, body_start, body_end)
        for m in FN_HEAD_RE.finditer(clean):
            name = m.group(1)
            line = clean.count("\n", 0, m.start(1)) + 1
            # Advance to opening `{` or `;`
            pos = m.end()
            paren = 0
            body_start = -1
            while pos < len(clean):
                ch = clean[pos]
                if ch == "(":
                    paren += 1
                elif ch == ")":
                    paren = max(0, paren - 1)
                elif paren == 0 and ch == ";":
                    break
                elif paren == 0 and ch == "{":
                    body_start = pos
                    break
                pos += 1
            if body_start < 0:
                continue
            depth = 1
            pos = body_start + 1
            while pos < len(clean) and depth > 0:
                if clean[pos] == "{":
                    depth += 1
                elif clean[pos] == "}":
                    depth -= 1
                pos += 1
            fns.append((name, line, body_start, pos))

        for idx, (name, line, bstart, bend) in enumerate(fns):
            # Mask out any strictly nested `fn` bodies inside this function.
            body_chars = list(clean[bstart:bend])
            for jdx, (_, _, nbstart, nbend) in enumerate(fns):
                if jdx != idx and nbstart > bstart and nbend <= bend:
                    for k in range(nbstart - bstart, nbend - bstart):
                        if body_chars[k] != "\n":
                            body_chars[k] = " "
            body = "".join(body_chars)

            callees: set[str] = set()
            for cm in RUST_CALL_RE.finditer(body):
                ident = cm.group(1)
                if ident in RUST_KEYWORDS:
                    continue
                # Skip `fn foo(` declarations or `pub(crate)` / `derive(...)` attributes
                prefix = body[max(0, cm.start() - 16):cm.start()]
                if re.search(r"#\s*\[[^\]]*$", prefix) or re.search(r"\bfn\s+$", prefix):
                    continue
                callees.add(ident)

            indirect = []
            for cbm in RUST_CALLBACK_RE.finditer(body):
                target = cbm.group(1)
                if target in all_fn_names and target != name and target not in callees:
                    cb_line = clean.count("\n", 0, bstart + cbm.start()) + 1
                    entry = {
                        "kind": "fn_pointer_callback",
                        "target": target,
                        "path": rel,
                        "caller": name,
                        "line": cb_line,
                    }
                    indirect.append(entry)
                    indirect_sites[target].append(entry)

            key = (rel, name)
            if key in defs:
                defs[key]["callees"] |= callees
                defs[key]["indirect"].extend(indirect)
            else:
                defs[key] = {"line": line, "callees": callees, "indirect": indirect}
            for c in callees:
                direct_callers[c].add((rel, name))

    return {
        "files": len(cleaned_files),
        "defs": defs,
        "direct_callers": direct_callers,
        "indirect_sites": indirect_sites,
    }


def prf(tp: int, fp: int, fn: int) -> dict:
    p = tp / (tp + fp) if (tp + fp) else 1.0
    r = tp / (tp + fn) if (tp + fn) else 1.0
    f1 = (2 * p * r / (p + r)) if (p + r) else 0.0
    return {
        "tp": tp,
        "fp": fp,
        "fn": fn,
        "precision": round(p, 4),
        "recall": round(r, 4),
        "f1": round(f1, 4),
    }


def evaluate_corpus(
    xerj_bin: pathlib.Path,
    url: str,
    prefix: str,
    lang: str,
    gt: dict,
    callee_targets: list[str],
    caller_targets: list[str],
    impact_targets: list[str],
) -> dict:
    # 1. Evaluate `xerj callees`
    callees_tp = callees_fp = callees_fn = 0
    callees_latencies: list[float] = []
    callees_details = []
    for sym in callee_targets:
        resp, ms = run_cli_json(xerj_bin, "callees", [sym, "--prefix", prefix, "--size", "50"], url)
        callees_latencies.append(ms)
        pred: set[str] = set()
        for d in resp.get("definitions", []):
            pred.update(d.get("callees", []))
        truth: set[str] = set()
        for (_, fname), info in gt["defs"].items():
            if fname == sym:
                truth.update(info["callees"])
        tp_set = pred & truth
        fp_set = pred - truth
        fn_set = truth - pred
        callees_tp += len(tp_set)
        callees_fp += len(fp_set)
        callees_fn += len(fn_set)
        callees_details.append({
            "symbol": sym,
            "mode": resp.get("mode"),
            "latency_ms": round(ms, 2),
            "tp": len(tp_set),
            "fp": sorted(fp_set),
            "fn": sorted(fn_set),
        })

    # 2. Evaluate `xerj callers`
    callers_tp = callers_fp = callers_fn = 0
    callers_with_indirect_fn = 0
    callers_latencies: list[float] = []
    callers_details = []
    dynamic_misses = []
    for sym in caller_targets:
        resp, ms = run_cli_json(xerj_bin, "callers", [sym, "--prefix", prefix, "--size", "200"], url)
        callers_latencies.append(ms)
        pred = {(c["path"], c["name"]) for c in resp.get("callers", [])}
        truth = set(gt["direct_callers"].get(sym, set()))
        tp_set = pred & truth
        fp_set = pred - truth
        fn_set = truth - pred
        ind_misses = [
            m for m in gt["indirect_sites"].get(sym, [])
            if (m["path"], m["caller"]) not in pred
        ]
        callers_tp += len(tp_set)
        callers_fp += len(fp_set)
        callers_fn += len(fn_set)
        callers_with_indirect_fn += len(fn_set) + len(ind_misses)
        dynamic_misses.extend(ind_misses)
        callers_details.append({
            "symbol": sym,
            "mode": resp.get("mode"),
            "latency_ms": round(ms, 2),
            "tp": len(tp_set),
            "fp": [f"{p}:{n}" for p, n in sorted(fp_set)],
            "fn": [f"{p}:{n}" for p, n in sorted(fn_set)],
            "indirect_fn": ind_misses,
        })

    # 3. Evaluate `xerj impact --depth 2`
    impact_tp = impact_fp = impact_fn = 0
    impact_latencies: list[float] = []
    impact_details = []
    for sym in impact_targets:
        resp, ms = run_cli_json(
            xerj_bin, "impact", [sym, "--depth", "2", "--max-nodes", "500", "--prefix", prefix], url
        )
        impact_latencies.append(ms)
        pred_nodes: set[tuple[str, str]] = set()
        for hop in resp.get("hops", []):
            for c in hop.get("callers", []):
                pred_nodes.add((c["path"], c["name"]))
        # Ground truth 2-hop BFS over direct_callers
        hop1 = set(gt["direct_callers"].get(sym, set()))
        hop2_frontier = {name for _, name in hop1 if name != sym}
        hop2: set[tuple[str, str]] = set()
        for f_name in hop2_frontier:
            for node in gt["direct_callers"].get(f_name, set()):
                if node not in hop1:
                    hop2.add(node)
        truth_nodes = hop1 | hop2
        tp_set = pred_nodes & truth_nodes
        fp_set = pred_nodes - truth_nodes
        fn_set = truth_nodes - pred_nodes
        impact_tp += len(tp_set)
        impact_fp += len(fp_set)
        impact_fn += len(fn_set)
        impact_details.append({
            "symbol": sym,
            "mode": resp.get("mode"),
            "latency_ms": round(ms, 2),
            "pred_total": len(pred_nodes),
            "truth_total": len(truth_nodes),
            "affected_files": len(resp.get("affected_files", [])),
            "tp": len(tp_set),
            "fp": [f"{p}:{n}" for p, n in sorted(fp_set)][:10],
            "fn": [f"{p}:{n}" for p, n in sorted(fn_set)][:10],
        })

    return {
        "language": lang,
        "files_evaluated": gt["files"],
        "callees": {
            "queries": len(callee_targets),
            "metrics": prf(callees_tp, callees_fp, callees_fn),
            "mean_latency_ms": round(sum(callees_latencies) / max(1, len(callees_latencies)), 2),
            "details": callees_details,
        },
        "callers": {
            "queries": len(caller_targets),
            "direct_metrics": prf(callers_tp, callers_fp, callers_fn),
            "including_indirect_callbacks_metrics": prf(
                callers_tp, callers_fp, callers_with_indirect_fn
            ),
            "mean_latency_ms": round(sum(callers_latencies) / max(1, len(callers_latencies)), 2),
            "indirect_callback_misses": dynamic_misses,
            "details": callers_details,
        },
        "impact_depth_2": {
            "queries": len(impact_targets),
            "metrics": prf(impact_tp, impact_fp, impact_fn),
            "mean_latency_ms": round(sum(impact_latencies) / max(1, len(impact_latencies)), 2),
            "details": impact_details,
        },
    }


def pick_targets(gt: dict, skip: set[str], n_callees: int = 15, n_callers: int = 15, n_impact: int = 6):
    # Pick unique-name functions with >= 3 direct callees for callees eval.
    name_counts: dict[str, int] = defaultdict(int)
    for _, fname in gt["defs"]:
        name_counts[fname] += 1

    callee_candidates = [
        (len(info["callees"]), fname)
        for (_, fname), info in gt["defs"].items()
        if name_counts[fname] == 1
        and len(info["callees"]) >= 3
        and not fname.startswith("test_")
    ]
    callee_candidates.sort(key=lambda x: (-x[0], x[1]))
    callee_targets = [name for _, name in callee_candidates[:n_callees]]

    # Pick real user-defined symbols with >= 2 direct callers (prioritizing those that also have indirect callbacks to expose real misses!).
    caller_candidates = []
    for fname in sorted(name_counts):
        if fname in skip or fname.startswith("test_") or len(fname) < 4:
            continue
        n_direct = len(gt["direct_callers"].get(fname, set()))
        n_ind = len(gt["indirect_sites"].get(fname, []))
        if n_direct >= 2 or (n_direct >= 1 and n_ind >= 1):
            caller_candidates.append((1 if n_ind > 0 else 0, n_direct, fname))
    caller_candidates.sort(key=lambda x: (-x[0], -x[1], x[2]))
    caller_targets = [name for _, _, name in caller_candidates[:n_callers]]

    # Pick targets for depth-2 impact with >= 2 direct callers.
    impact_candidates = [
        (len(gt["direct_callers"].get(fname, set())), fname)
        for fname in caller_targets
        if len(gt["direct_callers"].get(fname, set())) >= 2
    ]
    impact_candidates.sort(key=lambda x: (-x[0], x[1]))
    impact_targets = [name for _, name in impact_candidates[:n_impact]]
    return callee_targets, caller_targets, impact_targets


def main() -> int:
    xerj_bin = find_xerj_bin()
    print(f"Using xerj binary: {xerj_bin}")

    port = find_free_port()
    base_url = f"http://127.0.0.1:{port}"
    tmp_dir = pathlib.Path(tempfile.mkdtemp(prefix="xerj-cg-bench-"))
    data_dir = tmp_dir / "data"
    state_rust = tmp_dir / "state-rust"
    state_py = tmp_dir / "state-py"
    server = None
    try:
        server = subprocess.Popen(
            [
                str(xerj_bin),
                "--insecure",
                "--data-dir",
                str(data_dir),
                "--port",
                str(port),
                "--embed-mode",
                "lexical",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            env={**os.environ, "XERJ_AUTO_NEURAL": "0"},
        )
        wait_for_node(base_url)
        print(f"Ephemeral XERJ node ready on {base_url}")

        for label, folder, prefix, state_dir in [
            ("Rust", RUST_CORPUS, "cg-rust", state_rust),
            ("Python", PY_CORPUS, "cg-py", state_py),
        ]:
            t0 = time.perf_counter()
            res = subprocess.run(
                [
                    str(xerj_bin),
                    "autoindex",
                    str(folder),
                    "--prefix",
                    prefix,
                    "--url",
                    base_url,
                    "--state-dir",
                    str(state_dir),
                    "--no-graph",
                    "--yes",
                    "--progress",
                    "none",
                    "--disable-feedback",
                ],
                capture_output=True,
                text=True,
                env={**os.environ, "XERJ_AUTO_NEURAL": "0", "XERJ_DISABLE_FEEDBACK": "true"},
                timeout=120,
            )
            dt = time.perf_counter() - t0
            if res.returncode not in (0, 3):
                raise RuntimeError(
                    f"autoindex failed for {label} ({res.returncode}):\n{res.stdout}\n{res.stderr}"
                )
            print(f"Indexed {label} ({folder.relative_to(ROOT)}) as {prefix} in {dt:.2f}s (exit {res.returncode})")

        rust_gt = rust_ground_truth(RUST_CORPUS)
        py_gt = python_ground_truth(PY_CORPUS)

        rust_callees, rust_callers, rust_impact = pick_targets(
            rust_gt, RUST_KEYWORDS | {"new", "default", "from", "fmt", "clone", "eq", "build"}
        )
        py_callees, py_callers, py_impact = pick_targets(py_gt, PY_SKIP_TARGETS)

        rust_eval = evaluate_corpus(
            xerj_bin, base_url, "cg-rust", "rust", rust_gt, rust_callees, rust_callers, rust_impact
        )
        py_eval = evaluate_corpus(
            xerj_bin, base_url, "cg-py", "python", py_gt, py_callees, py_callers, py_impact
        )

        # Also measure known dynamic-dispatch / indirect limitations explicitly
        # across the entire Rust & Python corpora.
        all_rust_indirect = [
            m for ms in rust_gt["indirect_sites"].values() for m in ms
        ]
        all_py_indirect = [
            m for ms in py_gt["indirect_sites"].values() for m in ms
        ]

        results = {
            "issue": "#1791",
            "date": time.strftime("%Y-%m-%d"),
            "corpora": {
                "rust_xerj_common": {
                    "path": str(RUST_CORPUS.relative_to(ROOT)),
                    **rust_eval,
                    "corpus_wide_fn_pointer_callback_sites": len(all_rust_indirect),
                    "sample_fn_pointer_callbacks": all_rust_indirect[:10],
                },
                "python_scripts_seo": {
                    "path": str(PY_CORPUS.relative_to(ROOT)),
                    **py_eval,
                    "corpus_wide_indirect_callback_sites": len(all_py_indirect),
                    "sample_indirect_callbacks": all_py_indirect[:10],
                },
            },
        }
        OUT_JSON.write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")
        print(f"\nWrote {OUT_JSON.relative_to(ROOT)}")

        for cname, data in results["corpora"].items():
            print(f"\n=== {cname} ({data['language']}, {data['files_evaluated']} files) ===")
            print(f"  callees        : {data['callees']['metrics']} (mean {data['callees']['mean_latency_ms']} ms)")
            print(f"  callers direct : {data['callers']['direct_metrics']} (mean {data['callers']['mean_latency_ms']} ms)")
            print(f"  callers +indir : {data['callers']['including_indirect_callbacks_metrics']}")
            print(f"  impact depth=2 : {data['impact_depth_2']['metrics']} (mean {data['impact_depth_2']['mean_latency_ms']} ms)")
        return 0
    finally:
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
        shutil.rmtree(tmp_dir, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
