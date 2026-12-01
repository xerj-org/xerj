#!/usr/bin/env python3
"""Run DumpDecls.lean inside a pinned checkout.

The caller must already have finished ``lake exe cache get`` and
``lake build <libs>:elabArts``. This script only reads the oleans.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

TEMPLATE = Path(__file__).resolve().parent / "DumpDecls.lean"


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--clone", type=Path, required=True)
    ap.add_argument("--imports", nargs="+", required=True)
    ap.add_argument("--prefixes", nargs="+", required=True)
    args = ap.parse_args()
    text = TEMPLATE.read_text(encoding="utf-8")
    import_block = "-- BEGIN GENERATED IMPORTS\n" + "\n".join(
        f"import {name}" for name in args.imports
    ) + "\n-- END GENERATED IMPORTS"
    text = re.sub(
        r"-- BEGIN GENERATED IMPORTS.*?-- END GENERATED IMPORTS",
        import_block,
        text,
        count=1,
        flags=re.S,
    )
    prefix_lit = ", ".join(f'"{p}"' for p in args.prefixes)
    text = re.sub(
        r"def projectPrefixes : Array String := #\[[^\]]*\]",
        f"def projectPrefixes : Array String := #[{prefix_lit}]",
        text,
        count=1,
    )
    dest = args.clone / "DumpDecls.lean"
    dest.write_text(text, encoding="utf-8")
    proc = subprocess.run(
        ["lake", "lean", "DumpDecls.lean"],
        cwd=args.clone,
        text=True,
        capture_output=True,
    )
    sys.stderr.write(proc.stderr)
    sys.stdout.write(proc.stdout)
    if proc.returncode != 0:
        raise SystemExit(proc.returncode)
    out = args.clone / "decls-olean.jsonl"
    if not out.is_file():
        raise SystemExit(f"no {out}")
    print(f"wrote {out} bytes={out.stat().st_size}", file=sys.stderr)


if __name__ == "__main__":
    main()
