#!/usr/bin/env python3
"""Match-set parity: `xerj rg --raw` / `xerj grep --raw` against the real tools.

For each case, both commands run in the corpus root; the sets of (path, line)
pairs (or paths for -l, path:count for -c) are compared. `xerj` must print a
superset-or-equal of what rg/grep print; the report counts exact equality and
lists every difference.

Usage: rg_parity.py --bin PATH [--root DIR] [--bench DIR] [--out FILE]
Cases: hand-written flag coverage plus the first distinct Grep-tool patterns
mined from the benchmark transcripts, 50+ in total.
"""
import argparse
import glob
import json
import os
import re
import subprocess

HAND = [
    # (flavor, args)
    ("rg", ["-n", "HNSW_EF_FLOOR"]),
    ("rg", ["-n", "-i", "hnsw_ef_floor"]),
    ("rg", ["-n", "-w", "ef"]),
    ("rg", ["-n", "-F", "a.b("]),
    ("rg", ["-n", r"fn\s+search_bounded"]),
    ("rg", ["-n", "-t", "rust", "max_minutes"]),
    ("rg", ["-n", "-g", "*.md", "beam"]),
    ("rg", ["-n", "-g", "!**/tests/**", "flush_interval_secs", "engine"]),
    ("rg", ["-n", "-S", "exit code"]),
    ("rg", ["-n", "-S", "Exit code"]),
    ("rg", ["-n", "-x", "}"]),
    ("rg", ["-l", "EXIT_NEEDS_DECISION"]),
    ("rg", ["-c", "unwrap\\(\\)", "engine/crates/xerj-autoindex/src"]),
    ("rg", ["-n", "-e", "DEFAULT_MAX_MINUTES", "-e", "EXIT_NEEDS_DECISION"]),
    ("rg", ["-n", "-m", "2", "TODO"]),
    ("rg", ["-n", "-w", "-i", "wal"]),
    ("rg", ["-n", "^use std::(io|fs)", "engine/crates/xerj-storage"]),
    ("rg", ["-n", "[0-9]{4,}_000", "engine/crates/xerj-common/src/config.rs"]),
    ("rg", ["-n", "-T", "rust", "-T", "md", "9330"]),
    ("rg", ["-n", "--hidden", "timeout-minutes"]),
    ("rg", ["-n", "-w", "-F", "$name"]),
    ("rg", ["-n", "-v", "x", "engine/crates/xerj-autoindex/Cargo.toml"]),
    ("grep", ["-rn", "HNSW_EF_FLOOR", "engine"]),
    ("grep", ["-rn", "fn search_bounded\\|fn commit_planned", "engine/crates/xerj-vector"]),
    ("grep", ["-rnE", "max_(minutes|redirects)", "engine/crates/xerj-autoindex/src"]),
    ("grep", ["-rni", "retention", "--include=*.rs", "engine/crates/xerj-logs"]),
    ("grep", ["-rnw", "ef", "engine/crates/xerj-vector/src"]),
    ("grep", ["-rnF", "a.b(", "engine/crates/xerj-common"]),
    ("grep", ["-rn", "--exclude-dir=tests", "TODO", "engine/crates/xerj-hub"]),
    ("grep", ["-n", "HNSW", "engine/crates/xerj-engine/src/index.rs"]),
    ("grep", ["-rl", "EXIT_NEEDS_DECISION", "engine"]),
    ("grep", ["-rc", "pub fn", "engine/crates/xerj-mcp/src"]),
    ("grep", ["-rnE", "\\[[0-9]+\\]", "docs/recipes"]),
    ("grep", ["-rn", "x*y", "engine/crates/xerj-mcp/src"]),
]


RG_BIN = None  # set from --rg-bin: Claude Code's bundled ripgrep runs as argv[0] "rg"


def run(cmd, cwd):
    exe = RG_BIN if cmd[0] == "rg" and RG_BIN else None
    p = subprocess.run(cmd, cwd=cwd, capture_output=True, timeout=120, executable=exe, stdin=subprocess.DEVNULL)
    return p.stdout.decode("utf-8", "replace"), p.returncode


def keyset(text, args):
    out = set()
    lst = any(a in ("-l", "--files-with-matches") or (a.startswith("-") and not a.startswith("--") and "l" in a and len(a) <= 5 and a not in ("-tl",)) for a in args if a.startswith("-") and not a.startswith("--glob"))
    cnt = any(a == "-c" or a == "--count" or (re.fullmatch(r"-[a-zA-Z]+", a) and "c" in a) for a in args)
    for line in text.splitlines():
        if not line:
            continue
        # grep -c also lists every file with zero matches; xerj prints matching files only.
        if cnt and re.search(r"(^|:)0$", line):
            continue
        line = line[2:] if line.startswith("./") else line
        out.add(line if lst else ":".join(line.split(":", 2)[:2]) if re.match(r"^[^:]+:\d+:", line) else line)
    return out


def mined(bench, n):
    seen, cases = set(), []
    for tp in sorted(glob.glob(os.path.join(bench, "runs", "*.jsonl"))):
        for line in open(tp):
            try:
                o = json.loads(line)
            except ValueError:
                continue
            for c in (o.get("message") or {}).get("content") or []:
                if isinstance(c, dict) and c.get("type") == "tool_use" and c.get("name") == "Grep":
                    i = c["input"]
                    if i.get("multiline") or not i.get("pattern") or i["pattern"] in seen:
                        continue
                    path = (i.get("path") or "").replace("/home/make/ai/xerj-bench-data/corpus/xerj-6dc137b19", "").lstrip("/")
                    if "corp-brain" in path:
                        continue
                    seen.add(i["pattern"])
                    a = ["-n"] + (["-i"] if i.get("-i") else []) + (["-g", i["glob"]] if i.get("glob") else []) + \
                        (["-t", i["type"]] if i.get("type") else []) + ["-e", i["pattern"]] + ([path] if path else [])
                    cases.append(("rg", a))
                    if len(cases) >= n:
                        return cases
    return cases


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--root", default="/home/make/ai/xerj-bench-data/corpus/xerj-6dc137b19")
    ap.add_argument("--bench", default="/home/make/ai/xerj/benchmarks/rc106-agent-vs-grep-2026-12")
    ap.add_argument("--mined", type=int, default=30)
    ap.add_argument("--rg-bin", default=None, help="ripgrep executable (run with argv[0]=rg)")
    ap.add_argument("--out", default="/home/make/ai/xerj-bench-data/token-cli/parity.json")
    a = ap.parse_args()
    global RG_BIN
    RG_BIN = a.rg_bin
    if RG_BIN:
        print(subprocess.run(["rg", "--version"], capture_output=True, executable=RG_BIN).stdout.decode().splitlines()[0])
    cases = HAND + mined(a.bench, a.mined)
    res, equal, superset, fail = [], 0, 0, 0
    for flavor, args in cases:
        real = [flavor] + (["--no-heading", "--color", "never"] if flavor == "rg" else []) + args
        if flavor == "grep" and not any(x.startswith("-") and "r" in x for x in args) and False:
            pass
        rout, rcode = run(real, a.root)
        xout, xcode = run([a.bin, flavor, "--raw", "--no-index"] + args, a.root)
        rs, xs = keyset(rout, args), keyset(xout, args)
        missing, extra = sorted(rs - xs), sorted(xs - rs)
        status = "equal" if not missing and not extra else ("superset" if not missing else "MISSING")
        equal += status == "equal"
        superset += status == "superset"
        fail += status == "MISSING"
        res.append({"flavor": flavor, "args": args, "status": status, "real": len(rs), "xerj": len(xs),
                    "real_exit": rcode, "xerj_exit": xcode, "missing": missing[:10], "extra": extra[:10]})
        print(f"{status:9} {len(rs):6} {len(xs):6}  {flavor} {' '.join(args)}"[:160])
    os.makedirs(os.path.dirname(a.out), exist_ok=True)
    with open(a.out, "w") as f:
        json.dump({"cases": len(cases), "equal": equal, "superset": superset, "missing": fail, "results": res}, f, indent=1)
    print(f"\n{len(cases)} cases: {equal} equal, {superset} superset-only, {fail} with missing matches")
    return 1 if fail else 0


if __name__ == "__main__":
    raise SystemExit(main())
