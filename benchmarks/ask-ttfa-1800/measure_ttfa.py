#!/usr/bin/env python3
"""Measure real Time-to-First-Answer (TTFA) for `xerj ask <source> "<question>"`
across source types (#1800):
  1. Local directory (cold + warm)
  2. Large local directory with `--fast-first` progressive partial answer
  3. Single `.jsonl` file (GitHub issues export, cold + warm)
  4. Single `.csv` file (cold + warm)
  5. Git repository URL (`file://` shallow clone `--depth 1`, verifying `pin_sha`)
  6. Missing-evidence default abstention (`abstain: true`, `escalate: true`)

Usage:
  python3 benchmarks/ask-ttfa-1800/measure_ttfa.py --bin /path/to/xerj
"""

import argparse
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

OUT_DIR = Path(__file__).resolve().parent


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait_node(url: str, timeout_s: float = 30.0):
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            with urllib.request.urlopen(url + "/", timeout=1.0) as r:
                if r.status == 200:
                    return
        except Exception:
            time.sleep(0.15)
    raise RuntimeError(f"xerj node did not become ready at {url}")


def run_ask(xerj_bin: str, url: str, state_dir: str, args: list[str]) -> dict:
    env = os.environ.copy()
    env["XERJ_URL"] = url
    env["XERJ_ASK_STATE_DIR"] = state_dir
    env["XERJ_AUTO_NEURAL"] = "0"
    env["XERJ_DISABLE_FEEDBACK"] = "true"
    t0 = time.monotonic()
    proc = subprocess.run(
        [xerj_bin, "ask"] + args,
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    wall = time.monotonic() - t0
    return {
        "exit": proc.returncode,
        "wall_s": round(wall, 3),
        "stdout": proc.stdout,
        "stderr": proc.stderr,
    }


def make_fixtures(work: Path) -> dict:
    # 1. Local folder (24 Rust + Markdown files)
    folder = work / "local-project"
    (folder / "src").mkdir(parents=True)
    (folder / "README.md").write_text(
        "# Local Project\n\nWAL rotation flushes every 64 MB segment and compacts tombstones.\n"
    )
    for i in range(23):
        (folder / "src" / f"mod_{i:02d}.rs").write_text(
            f"//! Module {i}\npub fn handler_{i}(x: u64) -> u64 {{ x + {i} }}\n"
        )
    (folder / "src" / "wal.rs").write_text(
        "//! Write-ahead log segment rotation.\n"
        "pub const WAL_ROTATE_BYTES: usize = 64 * 1024 * 1024;\n"
        "pub fn rotate_wal_segment(bytes_written: usize) -> bool { bytes_written >= WAL_ROTATE_BYTES }\n"
    )

    # 2. Large folder (210 files for --fast-first progressive partial answer)
    large = work / "large-project"
    (large / "src").mkdir(parents=True)
    (large / "README.md").write_text(
        "# Large Project\n\nCheckpoint verification validates SHA-256 digests before replay.\n"
    )
    (large / "src" / "checkpoint.rs").write_text(
        "pub fn verify_checkpoint_digest(expected: &str, actual: &str) -> bool { expected == actual }\n"
    )
    for i in range(208):
        (large / "src" / f"worker_{i:03d}.rs").write_text(
            f"pub fn worker_step_{i}(n: usize) -> usize {{ n * 2 + {i} }}\n"
        )

    # 3. Single JSONL (100 GitHub issue records)
    issues = work / "github-issues.jsonl"
    rows = []
    for i in range(1, 101):
        if i == 42:
            rows.append(json.dumps({
                "number": 42,
                "title": "Calibrated abstain prevents wrong-and-confident MCP replies",
                "state": "open",
                "labels": ["calibration", "mcp"],
                "body": "Attach PAVA isotonic confidence and default abstain when p_cal < 0.80.",
            }))
        else:
            rows.append(json.dumps({
                "number": i,
                "title": f"Maintenance task {i}",
                "state": "closed" if i % 2 == 0 else "open",
                "labels": ["chore"],
                "body": f"Routine item number {i} for background maintenance.",
            }))
    issues.write_text("\n".join(rows) + "\n")

    # 4. Single CSV (200 rows)
    csv_path = work / "service-metrics.csv"
    csv_lines = ["service,endpoint,p99_ms,owner,notes"]
    for i in range(1, 201):
        if i == 77:
            csv_lines.append("search-gateway,/v1/hybrid,18.4,retrieval-team,RRF fusion with lexical fallback")
        else:
            csv_lines.append(f"svc-{i:03d},/health,{5 + (i % 20)}.0,infra-team,routine heartbeat")
    csv_path.write_text("\n".join(csv_lines) + "\n")

    # 5. Local git repository (cloned via file:// URL)
    repo = work / "sample-git-repo"
    (repo / "src").mkdir(parents=True)
    (repo / "README.md").write_text("# Sample Git Repo\n\nUses xxHash32 seed 0 for block checksums.\n")
    (repo / "src" / "checksum.rs").write_text(
        "pub const BLOCK_CHECKSUM_SEED: u32 = 0;\n"
        "pub fn block_checksum(data: &[u8]) -> u32 { data.len() as u32 ^ BLOCK_CHECKSUM_SEED }\n"
    )
    git_env = {**os.environ, "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1"}
    subprocess.check_call(["git", "-C", str(repo), "init", "-q"], env=git_env)
    subprocess.check_call(["git", "-C", str(repo), "add", "."], env=git_env)
    subprocess.check_call(
        [
            "git", "-C", str(repo),
            "-c", "user.name=bench",
            "-c", "user.email=bench@example.invalid",
            "commit", "-qm", "initial commit",
        ],
        env=git_env,
    )
    pin_sha = subprocess.check_output(
        ["git", "-C", str(repo), "rev-parse", "HEAD"], text=True, env=git_env
    ).strip()

    return {
        "folder": folder,
        "large": large,
        "issues": issues,
        "csv": csv_path,
        "repo_url": f"file://{repo}",
        "repo_pin": pin_sha,
    }


def extract_partial_ttfa(stderr: str):
    for line in stderr.splitlines():
        if "partial time to first answer" in line:
            parts = line.strip().split()
            for tok in parts:
                if tok.endswith("s"):
                    try:
                        return float(tok[:-1])
                    except ValueError:
                        pass
    return None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True, help="Path to built xerj binary")
    args = ap.parse_args()

    work = Path(tempfile.mkdtemp(prefix="xerj-ask-ttfa-1800-"))
    data_dir = work / "node-data"
    state_dir = work / "ask-state"
    port = free_port()
    url = f"http://127.0.0.1:{port}"
    server = None
    try:
        server = subprocess.Popen(
            [args.bin, "-d", str(data_dir), "--insecure", "--port", str(port)],
            env={**os.environ, "XERJ_AUTO_NEURAL": "0", "XERJ_DISABLE_FEEDBACK": "true"},
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        wait_node(url)
        fx = make_fixtures(work)

        results = []

        # 1. Local directory (cold + warm)
        r_cold = run_ask(args.bin, url, str(state_dir), [str(fx["folder"]), "WAL_ROTATE_BYTES", "--json", "--yes"])
        r_warm = run_ask(args.bin, url, str(state_dir), [str(fx["folder"]), "WAL_ROTATE_BYTES", "--json"])
        j_cold = json.loads(r_cold["stdout"])
        results.append({
            "source": "Local directory (25 files)",
            "source_kind": j_cold.get("source_kind"),
            "cold_ttfa_s": r_cold["wall_s"],
            "warm_ttfa_s": r_warm["wall_s"],
            "hits": len(j_cold.get("hits", {}).get("hits", [])),
            "abstain": j_cold.get("abstain"),
            "exit_cold": r_cold["exit"],
            "exit_warm": r_warm["exit"],
        })

        # 2. Large directory with --fast-first (partial first answer + full index)
        r_ff = run_ask(
            args.bin, url, str(state_dir),
            [str(fx["large"]), "verify_checkpoint_digest", "--fast-first", "--json", "--yes"],
        )
        r_ff_warm = run_ask(
            args.bin, url, str(state_dir),
            [str(fx["large"]), "verify_checkpoint_digest", "--json"],
        )
        partial_s = extract_partial_ttfa(r_ff["stderr"])
        has_partial_flag = '"partial": true' in r_ff["stdout"]
        results.append({
            "source": "Large local directory (210 files, --fast-first)",
            "source_kind": "local-directory",
            "partial_ttfa_s": partial_s,
            "cold_ttfa_s": r_ff["wall_s"],
            "warm_ttfa_s": r_ff_warm["wall_s"],
            "partial_flag_emitted": has_partial_flag,
            "exit_cold": r_ff["exit"],
            "exit_warm": r_ff_warm["exit"],
        })

        # 3. Single JSONL (GitHub issues export)
        r_jsonl_cold = run_ask(args.bin, url, str(state_dir), [str(fx["issues"]), "PAVA isotonic confidence", "--json", "--yes"])
        r_jsonl_warm = run_ask(args.bin, url, str(state_dir), [str(fx["issues"]), "PAVA isotonic confidence", "--json"])
        j_jsonl = json.loads(r_jsonl_cold["stdout"])
        results.append({
            "source": "Single .jsonl (100 GitHub issues)",
            "source_kind": j_jsonl.get("source_kind"),
            "cold_ttfa_s": r_jsonl_cold["wall_s"],
            "warm_ttfa_s": r_jsonl_warm["wall_s"],
            "hits": len(j_jsonl.get("hits", {}).get("hits", [])),
            "abstain": j_jsonl.get("abstain"),
            "exit_cold": r_jsonl_cold["exit"],
            "exit_warm": r_jsonl_warm["exit"],
        })

        # 4. Single CSV (200 rows)
        r_csv_cold = run_ask(args.bin, url, str(state_dir), [str(fx["csv"]), "search-gateway RRF fusion", "--json", "--yes"])
        r_csv_warm = run_ask(args.bin, url, str(state_dir), [str(fx["csv"]), "search-gateway RRF fusion", "--json"])
        j_csv = json.loads(r_csv_cold["stdout"])
        results.append({
            "source": "Single .csv (200 rows)",
            "source_kind": j_csv.get("source_kind"),
            "cold_ttfa_s": r_csv_cold["wall_s"],
            "warm_ttfa_s": r_csv_warm["wall_s"],
            "hits": len(j_csv.get("hits", {}).get("hits", [])),
            "abstain": j_csv.get("abstain"),
            "exit_cold": r_csv_cold["exit"],
            "exit_warm": r_csv_warm["exit"],
        })

        # 5. Local git repo URL (file:// shallow clone)
        r_git_cold = run_ask(args.bin, url, str(state_dir), [fx["repo_url"], "BLOCK_CHECKSUM_SEED", "--json", "--yes"])
        r_git_warm = run_ask(args.bin, url, str(state_dir), [fx["repo_url"], "BLOCK_CHECKSUM_SEED", "--json"])
        j_git = json.loads(r_git_cold["stdout"])
        results.append({
            "source": "Git repo URL (shallow --depth 1 clone)",
            "source_kind": j_git.get("source_kind"),
            "pin_sha_matches": j_git.get("pin_sha") == fx["repo_pin"],
            "pin_sha": j_git.get("pin_sha"),
            "cold_ttfa_s": r_git_cold["wall_s"],
            "warm_ttfa_s": r_git_warm["wall_s"],
            "hits": len(j_git.get("hits", {}).get("hits", [])),
            "abstain": j_git.get("abstain"),
            "exit_cold": r_git_cold["exit"],
            "exit_warm": r_git_warm["exit"],
        })

        # 6. Missing-evidence default abstention check
        r_miss = run_ask(args.bin, url, str(state_dir), [str(fx["folder"]), "nonexistent_quantum_flux_token_xyz", "--json"])
        j_miss = json.loads(r_miss["stdout"])
        abstention_check = {
            "exit": r_miss["exit"],
            "hits": len(j_miss.get("hits", {}).get("hits", [])),
            "abstain": j_miss.get("abstain"),
            "escalate": j_miss.get("escalate"),
            "abstain_reason": j_miss.get("abstain_reason"),
            "wall_s": r_miss["wall_s"],
        }

        payload = {
            "issue": 1800,
            "release": "v1.0.0-rc.108",
            "embed_mode": "lexical (XERJ_AUTO_NEURAL=0)",
            "measurements": results,
            "missing_evidence_abstention": abstention_check,
        }
        (OUT_DIR / "results.json").write_text(json.dumps(payload, indent=2) + "\n")

        rows_md = []
        for m in results:
            extra = []
            if "partial_ttfa_s" in m and m["partial_ttfa_s"] is not None:
                extra.append(f"partial TTFA {m['partial_ttfa_s']:.2f}s (`partial: true`)")
            if m.get("pin_sha_matches"):
                extra.append(f"`pin_sha` verified (`{m['pin_sha'][:12]}`)")
            if "hits" in m:
                extra.append(f"{m['hits']} hit(s)")
            rows_md.append(
                f"| {m['source']} | `{m['source_kind']}` | {m['cold_ttfa_s']:.2f}s | {m['warm_ttfa_s']:.2f}s | {', '.join(extra)} |"
            )

        md = f"""# `#1800` — Zero-Setup `xerj ask <source> "<question>"` Time-to-First-Answer (TTFA)

Real end-to-end TTFA measurements taken against a local `--insecure` XERJ node (`XERJ_AUTO_NEURAL=0`)
using the built `xerj` binary on throwaway data and state directories.

Reproduce:
```sh
python3 benchmarks/ask-ttfa-1800/measure_ttfa.py --bin /path/to/xerj
```

## Measured TTFA Across Source Types

| Source | Detected `source_kind` | Cold TTFA (index + search) | Warm TTFA (cached index) | Notes |
|---|---|---:|---:|---|
{chr(10).join(rows_md)}

## Default Abstention on Missing Evidence

- Query: `xerj ask <folder> "nonexistent_quantum_flux_token_xyz" --json`
- Observed: `exit = {abstention_check['exit']}`, `hits = {abstention_check['hits']}`, `abstain = {abstention_check['abstain']}`, `escalate = {abstention_check['escalate']}`, `abstain_reason = "{abstention_check['abstain_reason']}"`, wall `{abstention_check['wall_s']:.2f}s`.

Raw machine-readable timings: [`results.json`](./results.json).
"""
        (OUT_DIR / "RESULTS.md").write_text(md)
        print(json.dumps(payload, indent=2))
    finally:
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
