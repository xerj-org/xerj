#!/usr/bin/env python3
"""Validate every code_edit2 grader: (a) untouched copy (plant applied if any) ->
fail, (b) plant + reference -> pass, (b') plant + each alt/<id>*.patch (an alternative correct
solution) -> pass, (c) plant + each wrong/<id>*.patch -> fail.
Copies live under SCRATCH and are deleted after each case. Prints one JSON line
per case and a markdown table at the end.  Usage: validate.py [task_id ...]"""
import glob, json, os, shutil, subprocess, sys, time

BENCH = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CE = os.path.join(BENCH, "code_edit2")
MASTER = "/home/user/ai/xerj-bench-data/corpus/xerj-6dc137b19"
SCRATCH = "/home/user/ai/xerj-bench-data/scratch-code-edit2"

def patch(tree, p):
    subprocess.run(["patch", "-s", "-p1", "--no-backup-if-mismatch", "-d", tree, "-i", p], check=True)

def case(task, label, patches, expect):
    tree = os.path.join(SCRATCH, f"v-{task['id']}-{label}")
    shutil.rmtree(tree, ignore_errors=True)
    shutil.copytree(MASTER, tree, symlinks=True)
    try:
        if task["plant"]:
            patch(tree, os.path.join(BENCH, task["plant"]))
        for p in patches:
            patch(tree, p)
        t0 = time.time()
        r = subprocess.run([sys.executable, os.path.join(BENCH, task["grader"]), tree],
                           capture_output=True, text=True)
        secs = time.time() - t0
        try:
            out = json.loads(r.stdout)
        except Exception:
            out = {"pass": None, "checks": [], "notes": "BAD OUTPUT: " + r.stdout[-500:] + r.stderr[-800:]}
    finally:
        shutil.rmtree(tree, ignore_errors=True)
    failed = [c["name"] for c in out.get("checks", []) if c["required"] and not c["ok"]]
    row = {"id": task["id"], "case": label, "expect": expect, "pass": out.get("pass"),
           "ok": out.get("pass") == expect, "seconds": round(secs, 1), "failed_required": failed,
           "checks": out.get("checks"), "notes": out.get("notes")}
    print(json.dumps(row), flush=True)
    return row

def main():
    tasks = [json.loads(l) for l in open(os.path.join(CE, "tasks.jsonl"))]
    want = set(sys.argv[1:])
    rows = []
    for t in tasks:
        if want and t["id"] not in want:
            continue
        rows.append(case(t, "a-untouched", [], False))
        rows.append(case(t, "b-reference", [os.path.join(BENCH, t["reference"])], True))
        for a in sorted(glob.glob(os.path.join(CE, "alt", t["id"] + "*.patch"))):
            rows.append(case(t, "b-alt" + os.path.basename(a)[len(t["id"]):-6], [a], True))
        for w in sorted(glob.glob(os.path.join(CE, "wrong", t["id"] + "*.patch"))):
            label = "c-" + os.path.basename(w)[len(t["id"]):-6].strip("_") or "c-wrong"
            rows.append(case(t, label if label != "c-" else "c-wrong", [w], False))
    print("\n| task | case | expected | got | ok | grader s | first failed required check |")
    print("|---|---|---|---|---|---|---|")
    for r in rows:
        print(f"| {r['id']} | {r['case']} | {r['expect']} | {r['pass']} | {'yes' if r['ok'] else 'NO'} | "
              f"{r['seconds']} | {(r['failed_required'] or ['-'])[0]} |")
    sys.exit(0 if all(r["ok"] for r in rows) else 1)

main()
