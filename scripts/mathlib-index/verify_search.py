#!/usr/bin/env python3
"""Build the mathlib-declarations pack, index it, and run the check queries.

Writes scripts/mathlib-index/out/search-results.json and
tools/packs/mathlib-declarations/pack-stats.json.

The node is a local --insecure process on 127.0.0.1. XERJ_BIN selects the
binary. The default looks for the musl rc.105 build under /tmp/xerj-bin,
which is what this machine can run (glibc 2.39; the gnu build wants 2.43).
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
OUT = ROOT / "scripts" / "mathlib-index" / "out"
RECIPE = ROOT / "tools" / "packs" / "mathlib-declarations" / "recipe.toml"
PACK_STATS = ROOT / "tools" / "packs" / "mathlib-declarations" / "pack-stats.json"
QUERIES = [
    "Pythagorean theorem",
    "Cauchy-Schwarz inequality",
    "Fundamental theorem of calculus",
    "Sylow theorem",
    "Prime number theorem",
    "InnerProductSpace",
    "ContinuousOn",
    "IsPrime",
    "EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two",
]


def xerj_bin() -> Path:
    env = os.environ.get("XERJ_BIN")
    if env:
        return Path(env)
    found = sorted(Path("/tmp/xerj-bin").glob("xerj-*/xerj"))
    if not found:
        raise SystemExit("set XERJ_BIN to a xerj binary")
    return found[-1]


def run(cmd, **kwargs):
    print("+", " ".join(str(c) for c in cmd), flush=True)
    proc = subprocess.run(cmd, text=True, **kwargs)
    return proc


def node_up(url: str) -> bool:
    try:
        with urllib.request.urlopen(url, timeout=2) as resp:
            return resp.status < 500
    except Exception:
        return False


def ensure_node(binary: Path, url: str, data_dir: Path) -> None:
    if node_up(url):
        return
    data_dir.mkdir(parents=True, exist_ok=True)
    log = data_dir / "node.log"
    handle = log.open("ab")
    subprocess.Popen(
        [str(binary), "--insecure", "--data-dir", str(data_dir), "--detach"],
        stdout=handle,
        stderr=handle,
        start_new_session=True,
    )
    for _ in range(40):
        if node_up(url):
            return
        time.sleep(0.25)
    raise SystemExit(f"node did not answer {url}; see {log}")


def dir_size(path: Path) -> int:
    if not path.exists():
        return 0
    total = 0
    if path.is_file():
        return path.stat().st_size
    for p in path.rglob("*"):
        if p.is_file():
            total += p.stat().st_size
    return total


def main() -> int:
    binary = xerj_bin()
    url = os.environ.get("XERJ_URL", "http://127.0.0.1:9200")
    code_home = Path(os.environ.get("XERJ_CODE_HOME", str(Path.home() / ".xerj-code")))
    data_dir = Path(os.environ.get("XERJ_DATA_DIR", "/tmp/xerj-mathlib-node"))
    env = os.environ.copy()
    env["XERJ_CODE_HOME"] = str(code_home)
    env["XERJ_URL"] = url

    if not (OUT / "records").is_dir():
        raise SystemExit(f"no records at {OUT / 'records'}; run extract.sh first")

    pack = code_home / "builds" / "mathlib-declarations" / "pack" / "mathlib-declarations"
    queries_only = os.environ.get("QUERIES_ONLY") == "1" and pack.is_dir() and node_up(url)
    if queries_only:
        previous = {}
        if PACK_STATS.exists():
            previous = json.loads(PACK_STATS.read_text(encoding="utf-8"))
        build_s = previous.get("build_s")
        index_s = previous.get("index_s")
        pack_bytes = dir_size(pack)
    else:
        t0 = time.perf_counter()
        proc = run(
            [str(binary), "corpus", "build", "mathlib-declarations", "--recipe", str(RECIPE)],
            env=env,
            capture_output=True,
        )
        build_s = time.perf_counter() - t0
        sys.stdout.write(proc.stdout)
        sys.stderr.write(proc.stderr)
        if proc.returncode != 0:
            return proc.returncode
        if not pack.is_dir():
            raise SystemExit(f"pack directory missing: {pack}")
        pack_bytes = dir_size(pack)

        proc = run(
            [str(binary), "corpus", "add", "mathlib-declarations", "--from", str(pack)],
            env=env,
            capture_output=True,
        )
        sys.stdout.write(proc.stdout)
        sys.stderr.write(proc.stderr)
        if proc.returncode != 0:
            return proc.returncode

        ensure_node(binary, url, data_dir)
        t1 = time.perf_counter()
        proc = run(
            [str(binary), "corpus", "index", "mathlib-declarations", "--url", url],
            env=env,
            capture_output=True,
        )
        index_s = time.perf_counter() - t1
        sys.stdout.write(proc.stdout)
        sys.stderr.write(proc.stderr)
        if proc.returncode != 0:
            return proc.returncode

    queries = []
    for query in QUERIES:
        tq = time.perf_counter()
        proc = run(
            [
                str(binary),
                "code",
                "mathlib-declarations",
                query,
                "--url",
                url,
                "-k",
                "5",
                "--json",
            ],
            env=env,
            capture_output=True,
        )
        elapsed = time.perf_counter() - tq
        hits = []
        if proc.returncode == 0 and proc.stdout.strip():
            try:
                payload = json.loads(proc.stdout)
            except json.JSONDecodeError:
                payload = {}
            for hit in payload.get("hits", {}).get("hits", [])[:5]:
                src = hit.get("_source") or {}
                hits.append(
                    {
                        "name": src.get("name") or src.get("title"),
                        "kind": src.get("kind"),
                        "module": src.get("module"),
                        "score": hit.get("_score"),
                        "docstring": (src.get("docstring") or "")[:400],
                    }
                )
        queries.append(
            {
                "query": query,
                "exit": proc.returncode,
                "seconds": round(elapsed, 3),
                "hits": hits,
            }
        )
        top = hits[0]["name"] if hits else ""
        print(
            f"query {query!r} exit={proc.returncode} hits={len(hits)} top={top}",
            flush=True,
        )

    index_bytes = dir_size(data_dir)
    result = {
        "xerj": subprocess.check_output([str(binary), "--version"], text=True).strip(),
        "url": url,
        "build_s": None if build_s is None else round(build_s, 3),
        "pack_bytes": pack_bytes,
        "pack": str(pack),
        "index_s": None if index_s is None else round(index_s, 3),
        "index_bytes": index_bytes,
        "queries": queries,
    }
    (OUT / "search-results.json").write_text(
        json.dumps(result, indent=2) + "\n", encoding="utf-8"
    )
    manifest = pack / "manifest.json"
    manifest_doc = json.loads(manifest.read_text()) if manifest.exists() else {}
    counts = manifest_doc.get("counts") or {}
    stats = {
        "provenance": "measured",
        "xerj": result["xerj"],
        "build_s": result["build_s"],
        "pack_bytes": pack_bytes,
        "index_s": result["index_s"],
        "node_data_bytes": index_bytes,
        "envelopes": counts.get("envelopes"),
        "records": counts.get("records"),
        "shards": counts.get("shards"),
    }
    PACK_STATS.write_text(json.dumps(stats, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(stats, indent=2))
    failed = [q["query"] for q in queries if q["exit"] != 0 or not q["hits"]]
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
