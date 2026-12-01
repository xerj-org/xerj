"""Shallow-clone eligible Reservoir repositories. Extraction is separate.

Writes one JSON line per attempt to the status file. Does not run Lean.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path

from lean_ast_index.scale import select_reservoir


def load_catalog(pack_data: Path) -> list[dict]:
    rows = []
    for path in sorted((pack_data / "reservoir").rglob("*.json")):
        rows.append(json.loads(path.read_text(encoding="utf-8")))
    return rows


def clone_one(row: dict, dest_root: Path, timeout: int) -> dict:
    owner = row.get("owner") or "unknown"
    name = row.get("name") or "noname"
    dest = dest_root / f"{owner}--{name}"
    url = row.get("git_url") or row.get("repo_url")
    started = time.time()
    if dest.exists() and (dest / ".git").is_dir():
        return {
            "id": row["id"],
            "full_name": row.get("full_name"),
            "dest": str(dest),
            "status": "already-cloned",
            "seconds": 0,
        }
    dest.parent.mkdir(parents=True, exist_ok=True)
    try:
        proc = subprocess.run(
            ["git", "clone", "--depth", "1", "--quiet", url, str(dest)],
            text=True,
            capture_output=True,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        return {
            "id": row["id"],
            "full_name": row.get("full_name"),
            "dest": str(dest),
            "status": "clone-timeout",
            "seconds": round(time.time() - started, 3),
        }
    status = "cloned" if proc.returncode == 0 else "clone-failed"
    err = (proc.stderr or proc.stdout or "").strip().splitlines()
    return {
        "id": row["id"],
        "full_name": row.get("full_name"),
        "url": url,
        "dest": str(dest),
        "status": status,
        "exit": proc.returncode,
        "error": err[-1][:300] if err else "",
        "seconds": round(time.time() - started, 3),
        "license": row.get("package_license") or "",
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--pack-data", type=Path, required=True)
    parser.add_argument("--dest", type=Path, required=True)
    parser.add_argument("--status", type=Path, required=True)
    parser.add_argument("--jobs", type=int, default=6)
    parser.add_argument("--timeout", type=int, default=120)
    args = parser.parse_args()
    eligible, skipped = select_reservoir(load_catalog(args.pack_data))
    args.dest.mkdir(parents=True, exist_ok=True)
    args.status.parent.mkdir(parents=True, exist_ok=True)
    args.status.write_text(
        json.dumps({"eligible": len(eligible), "skipped": len(skipped), "attempts": []}) + "\n",
        encoding="utf-8",
    )
    attempts = []
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        futures = [pool.submit(clone_one, row, args.dest, args.timeout) for row in eligible]
        for fut in as_completed(futures):
            item = fut.result()
            attempts.append(item)
            print(f"{item['status']:16} {item.get('full_name')}", flush=True)
    attempts.sort(key=lambda item: item["id"])
    payload = {
        "eligible": len(eligible),
        "skipped": [
            {"id": row["id"], "full_name": row.get("full_name"), "reason": row["reason"]}
            for row in skipped
        ],
        "attempts": attempts,
    }
    args.status.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    cloned = sum(1 for item in attempts if item["status"] in ("cloned", "already-cloned"))
    print(f"cloned {cloned} failed {len(attempts) - cloned} skipped {len(skipped)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
