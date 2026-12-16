"""Extract one Reservoir checkout.

Olean mode when `lake exe cache get` exits 0 and the package build directory
contains at least one `.olean`. Otherwise a source-header scan of the `.lean`
files. A repository is never both.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import time
from pathlib import Path

from lean_ast_index.scale import scan_lean_file

EXTRACT = Path(__file__).resolve().parent / "Extract.lean"


def toolchain_of(repo: Path) -> str:
    path = repo / "lean-toolchain"
    if not path.is_file():
        return ""
    return path.read_text(encoding="utf-8", errors="replace").strip()


def own_modules(repo: Path) -> list[str]:
    """Modules compiled into this package, not into a dependency."""
    build = repo / ".lake" / "build" / "lib" / "lean"
    if not build.is_dir():
        return []
    mods = []
    for path in build.rglob("*.olean"):
        rel = path.relative_to(build).with_suffix("")
        mods.append(".".join(rel.parts))
    return sorted(mods)


def cache_get(repo: Path, timeout: int) -> dict:
    started = time.time()
    try:
        proc = subprocess.run(
            ["lake", "exe", "cache", "get"],
            cwd=repo,
            text=True,
            capture_output=True,
            timeout=timeout,
        )
        tail = (proc.stderr or proc.stdout or "").strip().splitlines()
        return {
            "exit": proc.returncode,
            "seconds": round(time.time() - started, 3),
            "tail": tail[-1][:300] if tail else "",
            "timeout": False,
        }
    except subprocess.TimeoutExpired as exc:
        return {
            "exit": None,
            "seconds": round(time.time() - started, 3),
            "tail": "timeout",
            "timeout": True,
            "note": str(exc)[:200],
        }
    except FileNotFoundError:
        return {"exit": None, "seconds": 0, "tail": "lake not on PATH", "timeout": False}


def source_scan(repo: Path, out_dir: Path) -> dict:
    files = [
        path
        for path in repo.rglob("*.lean")
        if ".lake" not in path.parts and ".git" not in path.parts
    ]
    out_dir.mkdir(parents=True, exist_ok=True)
    dest = out_dir / "source-ast.jsonl"
    count = 0
    with dest.open("w", encoding="utf-8") as handle:
        for path in files:
            for row in scan_lean_file(path, repo):
                handle.write(json.dumps(row, ensure_ascii=False) + "\n")
                count += 1
    return {"files": len(files), "declarations": count, "path": str(dest)}


def olean_extract(repo: Path, modules: list[str], out_dir: Path, timeout: int) -> dict:
    mod_file = out_dir / "modules.txt"
    out_dir.mkdir(parents=True, exist_ok=True)
    mod_file.write_text("\n".join(modules) + "\n", encoding="utf-8")
    # Source roots: the checkout itself. Lake packages are extra roots so
    # imports of dependency modules can still be named, but we only emit
    # the modules listed in modules.txt.
    srcs = [str(repo)]
    pkgs = repo / ".lake" / "packages"
    if pkgs.is_dir():
        for child in pkgs.iterdir():
            if child.is_dir():
                srcs.append(str(child))
    cmd = [
        "lake",
        "env",
        "lean",
        "--run",
        str(EXTRACT),
        "--modules-file",
        str(mod_file),
        "--out-dir",
        str(out_dir / "modules"),
    ]
    for src in srcs:
        cmd.extend(["--src", src])
    started = time.time()
    try:
        proc = subprocess.run(
            cmd, cwd=repo, text=True, capture_output=True, timeout=timeout
        )
    except subprocess.TimeoutExpired:
        return {"exit": None, "timeout": True, "seconds": round(time.time() - started, 3)}
    tail = (proc.stderr or "").strip().splitlines()
    return {
        "exit": proc.returncode,
        "timeout": False,
        "seconds": round(time.time() - started, 3),
        "tail": tail[-3:],
    }


def extract_repo(repo: Path, out_dir: Path, cache_timeout: int, extract_timeout: int) -> dict:
    report = {
        "repo": str(repo),
        "toolchain": toolchain_of(repo),
    }
    cache = cache_get(repo, cache_timeout)
    report["cache_get"] = cache
    modules = own_modules(repo) if cache.get("exit") == 0 and not cache.get("timeout") else []
    if modules:
        report["mode"] = "olean"
        report["modules"] = len(modules)
        report["olean"] = olean_extract(repo, modules, out_dir, extract_timeout)
        # Count jsonl lines written.
        decls = 0
        mod_dir = out_dir / "modules"
        if mod_dir.is_dir():
            for path in mod_dir.rglob("*.jsonl"):
                with path.open(encoding="utf-8") as handle:
                    decls += sum(1 for line in handle if line.strip())
        report["declarations"] = decls
        return report
    report["mode"] = "source-ast"
    report["source"] = source_scan(repo, out_dir)
    report["declarations"] = report["source"]["declarations"]
    return report


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--cache-timeout", type=int, default=90)
    parser.add_argument("--extract-timeout", type=int, default=600)
    args = parser.parse_args()
    report = extract_repo(args.repo, args.out, args.cache_timeout, args.extract_timeout)
    args.out.mkdir(parents=True, exist_ok=True)
    (args.out / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({k: report[k] for k in ("mode", "declarations", "toolchain") if k in report}))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
