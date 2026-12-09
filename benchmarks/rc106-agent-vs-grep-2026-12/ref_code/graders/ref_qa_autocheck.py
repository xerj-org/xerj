#!/usr/bin/env python3
"""Advisory substring check for a ref_qa answer (the binding grade is the blind judge,
judge_instructions.txt, using truth_fact / grader_note from tasks.jsonl).

Usage: python3 ref_qa_autocheck.py <task_id> <answer.txt|->
Prints {"pass": bool, "advisory": true, "missing": [...], "forbidden_hit": [...]}.
pass = every must_match substring present (case-insensitive; '_' and ',' ignored in numbers)
and no must_not_match substring present."""
import json, os, re, sys

def norm(s):
    return re.sub(r"(?<=\d)[_,](?=\d)", "", s.lower())

def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    tid, src = sys.argv[1], sys.argv[2]
    tasks = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "tasks.jsonl")
    t = next((json.loads(l) for l in open(tasks) if json.loads(l)["id"] == tid), None)
    if not t or t["kind"] != "ref_qa":
        sys.exit(f"no ref_qa task {tid}")
    ans = norm(sys.stdin.read() if src == "-" else open(src).read())
    missing = [m for m in t["must_match"] if norm(m) not in ans]
    hit = [m for m in t["must_not_match"] if norm(m) in ans]
    print(json.dumps({"pass": not missing and not hit, "advisory": True, "missing": missing, "forbidden_hit": hit}))

main()
