#!/usr/bin/env python3
"""Validate the ref_port graders: for each task, grade (a) the untouched scaffold,
(b) the reference solution, (c) the plausible from-memory/generic solution.
Expected: fail / pass / fail.  Usage: python3 -I validate.py  (needs cargo; offline)"""
import json, os, shutil, subprocess, sys, tempfile
HERE = os.path.dirname(os.path.abspath(__file__))
tasks = [json.loads(l) for l in open(os.path.join(HERE, "tasks.jsonl")) if '"ref_port"' in l]
bad = 0
with tempfile.TemporaryDirectory() as tmp:
    for t in tasks:
        mod = t["allowed_paths"][0]
        for variant, expect in (("scaffold", False), ("reference", True), ("generic", False)):
            d = os.path.join(tmp, f"{t['id']}.{variant}")
            shutil.copytree(os.path.join(HERE, "scaffold"), d, ignore=shutil.ignore_patterns("target"))
            if variant != "scaffold":
                shutil.copy(os.path.join(HERE, variant, os.path.basename(mod)), os.path.join(d, mod))
            r = json.loads(subprocess.run([sys.executable, "-s", os.path.join(HERE, "..", t["grader"]), d],
                                          capture_output=True, text=True).stdout)
            h = [c for c in r["checks"] if c["name"] == "hidden_tests"][0]
            ok = r["pass"] == expect
            bad += not ok
            print(f"{'OK ' if ok else 'BAD'} {t['id']:32} {variant:9} pass={r['pass']} passed={h['passed']} failed={h['failed']} {h['failed_tests']}")
sys.exit(1 if bad else 0)
