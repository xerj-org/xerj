#!/usr/bin/env python3
"""Build the security-review database for a source stack, the same one everybody else gets.

  sast.py build [--stack freebsd] [--work DIR]    fetch the pinned source and advisories, extract, match, verify hashes
  sast.py load  [--stack freebsd] [--work DIR]    load it into a running XERJ node ($XERJ_URL, default localhost:9200)
  sast.py site  [--stack freebsd] [--work DIR]    build the static site shards
  sast.py accept [--stack freebsd] [--work DIR]   after changing rules or the pinned commit: record the new hashes

A stack is data: rules/<stack>.json (source repository and commit, dangerous functions, features, entry points),
rules/<stack>-bug-classes.json and rules/<stack>-advisories.lock.json (every advisory and patch pinned by hash)."""
import argparse, hashlib, json, os, subprocess, sys, venv
from concurrent.futures import ThreadPoolExecutor
HERE = os.path.dirname(os.path.abspath(__file__)); RULES = f"{HERE}/rules"

def run(*c, **k): print("+", " ".join(os.path.relpath(x, HERE) if x.startswith(HERE) else x for x in c), flush=True); subprocess.run(c, check=True, **k)
def sha(p):
    with open(p, "rb") as f: return hashlib.file_digest(f, "sha256").hexdigest()

def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("cmd", choices=["build", "load", "site", "accept"]); p.add_argument("--stack", default="freebsd"); p.add_argument("--work", default=os.path.expanduser("~/.xerj-sast"))
    a = p.parse_args(); W = f"{os.path.abspath(a.work)}/{a.stack}"; data = f"{W}/data"; rules = f"{RULES}/{a.stack}.json"
    R = json.load(open(rules)); src, commit, sub = f"{W}/src", R["source"]["commit"], R["source"]["root"]; pre = R["index_prefix"]
    names = [f"{pre}-{n}.ndjson" for n in ("func", "sink", "ast", "advisory", "vuln", "lookalike")]; hashes = f"{RULES}/{a.stack}-expected.json"
    if a.cmd == "load": return run(sys.executable, f"{HERE}/load.py", data)
    if a.cmd == "site": return run(sys.executable, f"{HERE}/site/build.py", "--data", data, "--out", f"{HERE}/site/public", "--prefix", pre, "--rules", rules)
    if a.cmd == "build":
        os.makedirs(data, exist_ok=True); py = f"{W}/venv/bin/python"; git = ("git", "-C", src)
        if not os.path.exists(py): venv.create(f"{W}/venv", with_pip=True)
        run(py, "-m", "pip", "install", "-q", "-r", f"{RULES}/requirements.txt")
        if not os.path.exists(f"{src}/.git"): run("git", "clone", "-q", "--filter=blob:none", "--no-checkout", R["source"]["url"], src)
        if subprocess.run([*git, "cat-file", "-e", commit + "^{commit}"], stderr=subprocess.DEVNULL).returncode: run(*git, "fetch", "-q", "origin")
        run(*git, "sparse-checkout", "set", "--cone", sub); run(*git, "checkout", "-q", "--detach", commit)
        adv = [py, f"{HERE}/adv_build.py", "--src", src, "--rules", RULES, "--out", data, "--advisories", f"{W}/advisories", "--patches", f"{W}/patches", "--cache", f"{W}/cache"]
        with ThreadPoolExecutor(2) as ex:              # independent of each other
            jobs = [ex.submit(run, *adv), ex.submit(run, py, f"{HERE}/ast_extract.py", "--src", src, "--rules", rules, "--out", data)]
        for j in jobs: j.result()
        run(py, f"{HERE}/lookalike.py", "--data", data, "--rules", rules, "--prefix", pre)
        json.dump({"stack": a.stack, "repository": R["source"]["url"], "commit": commit, "subdir": sub}, open(f"{data}/source.json", "w"))
    with ThreadPoolExecutor(6) as ex: got = {"commit": commit, "sha256": dict(zip(names, ex.map(sha, (f"{data}/{n}" for n in names))))}
    if a.cmd == "accept": json.dump(got, open(hashes, "w"), indent=1); return print("recorded", hashes)
    want = json.load(open(hashes)) if os.path.exists(hashes) else None
    if want != got: sys.exit("DIFFERENT from the published database: " + (", ".join(n for n in names if want["sha256"].get(n) != got["sha256"][n]) or "commit") if want else "no expected hashes recorded; run accept")
    print(f"identical to the published {a.stack} database ({len(names)} files). Next: sast.py load")

if __name__ == "__main__": main()
