"""Shared grader for the ref_code ref_port tasks (python3 stdlib only).

Usage (per task): python3 graders/<task>.py <run_tree>
<run_tree> is the agent's copy of ref_code/scaffold (a Cargo crate named refport).
Prints one JSON object {"pass": bool, "checks": [...], "notes": str}.

The run's src/ is copied into a grader-owned crate (the scaffold's own Cargo.toml,
so an agent cannot add dependencies or build scripts), the held-out test
graders/hidden/<task>.rs is dropped in as tests/hidden_<task>.rs, and
`cargo test --offline --test hidden_<task>` runs under a per-task flock.
pass = that cargo invocation succeeds (every hidden test passes).
"""

import fcntl
import json
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
SUITE = os.path.dirname(HERE)
SCAFFOLD = os.path.join(SUITE, "scaffold")
WS_ROOT = os.environ.get(
    "XERJ_BENCH_REF_GRADER_WS", "/home/user/ai/xerj-bench-data/grader-ws/ref_code"
)
TIMEOUT = int(os.environ.get("XERJ_BENCH_CARGO_TIMEOUT", "600"))

MODULE_OF = {
    "p1_lsm_blob_gc": "blob_gc",
    "p2_instant_distance_heuristic": "hnsw_select",
    "p3_fjall_backpressure": "backpressure",
    "p4_redb_god_byte": "god_byte",
}


def grade(task, tree):
    checks = []
    tree = os.path.abspath(tree)
    src = os.path.join(tree, "src")
    if not os.path.isdir(src):
        return {"pass": False, "checks": [{"name": "tree_has_src", "ok": False, "required": True}],
                "notes": f"{src} missing"}
    module = MODULE_OF[task]
    mod_path = os.path.join(src, module + ".rs")
    edited = os.path.isfile(mod_path) and open(mod_path, "rb").read() != open(
        os.path.join(SCAFFOLD, "src", module + ".rs"), "rb").read()
    checks.append({"name": f"src/{module}.rs changed", "ok": edited, "required": False})

    os.makedirs(WS_ROOT, exist_ok=True)
    ws = os.path.join(WS_ROOT, task)
    lock = open(os.path.join(WS_ROOT, task + ".lock"), "w")
    fcntl.flock(lock, fcntl.LOCK_EX)
    try:
        for sub in ("src", "tests"):
            shutil.rmtree(os.path.join(ws, sub), ignore_errors=True)
        os.makedirs(ws, exist_ok=True)
        shutil.copy(os.path.join(SCAFFOLD, "Cargo.toml"), os.path.join(ws, "Cargo.toml"))
        shutil.copytree(src, os.path.join(ws, "src"),
                        ignore=shutil.ignore_patterns("target", "*.orig", "*.rej", "*~"))
        os.makedirs(os.path.join(ws, "tests"))
        test_name = "hidden_" + task
        shutil.copy(os.path.join(HERE, "hidden", task + ".rs"),
                    os.path.join(ws, "tests", test_name + ".rs"))
        # fresh mtimes so cargo never reuses an artifact built from another run
        for d, _, fs in os.walk(ws):
            if "/target" in d:
                continue
            for f in fs:
                os.utime(os.path.join(d, f))
        env = dict(os.environ, CARGO_TARGET_DIR=os.path.join(ws, "target"), CARGO_TERM_COLOR="never")
        try:
            p = subprocess.run(["cargo", "test", "--offline", "--test", test_name, "--",
                                "--test-threads", "1"],
                               cwd=ws, env=env, capture_output=True, text=True, timeout=TIMEOUT)
            rc, out = p.returncode, p.stdout + p.stderr
        except subprocess.TimeoutExpired:
            rc, out = 124, "cargo test timed out"
    finally:
        fcntl.flock(lock, fcntl.LOCK_UN)
        lock.close()
    compiled = "error[" not in out and "could not compile" not in out
    checks.append({"name": "compiles", "ok": compiled, "required": True})
    passed = re.findall(r"^test (\S+) \.\.\. ok$", out, re.M)
    failed = re.findall(r"^test (\S+) \.\.\. FAILED$", out, re.M)
    m = re.search(r"test result: \w+\. (\d+) passed; (\d+) failed", out)
    checks.append({"name": "hidden_tests", "ok": rc == 0, "required": True,
                   "passed": m and int(m.group(1)), "failed": m and int(m.group(2)),
                   "failed_tests": failed})
    ok = all(c["ok"] for c in checks if c["required"])
    tail = "\n".join(out.strip().splitlines()[-25:])
    return {"pass": ok, "checks": checks, "notes": "" if ok else tail[-3000:]}


def main(task):
    if len(sys.argv) != 2:
        sys.exit(f"usage: {sys.argv[0]} <run_tree>")
    print(json.dumps(grade(task, sys.argv[1])))
