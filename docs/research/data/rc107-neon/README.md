# Cold-suite reports behind the rc.107 (Neon) research notes

Two runs of [`scripts/bench/neon-suite/`](../../../../scripts/bench/neon-suite/)
as committed on `rc107-neon` (`c485455a9`), on 2026-12-12, x86_64 Linux,
query cache off, no live node. Every throwaway node is lexical
(`--embed-mode lexical`, `XERJ_AUTO_NEURAL=0`) except the one in
`memory_mcp`, which the suite starts with `--embed-mode neural` (the built-in
all-MiniLM-L6-v2 model):

| File | Binary | Passed |
|---|---|---:|
| `neon-suite-rc106-release-x86_64.json` | published `xerj-1.0.0-rc.106-x86_64-unknown-linux-musl` | 44/80 |
| `neon-suite-rc107-neon-c485455a9-x86_64.json` | development build of `rc107-neon` at `c485455a9` | 80/80 |

Each file's `meta.xerj_bin_sha256` identifies the binary. Each binary ran
from its own source tree, because two checks in `multiturn_abstention` read
source files of the tree the suite sits in rather than the binary.

One check was changed for these runs. `sec_cve_advisory_exact_blast_radius`
calls `xerj refs`, which searches the current working directory, without
setting one. Run from the repository root, it passes on both binaries by
finding the check's own text in the suite's files; run from any other
directory, it fails on both. In these runs it calls `xerj refs` inside the
check's fixture (`cwd=str(repo)`, one line in
`cats/cat14_security_audit_taint.py`), where it passes on both binaries for
the right reason. The committed suite gives the same totals from the
repository root (44/80 and 80/80) and one fewer each from an empty
directory (43/80 and 79/80).

The rc.107 release build is measured the same way before any of these
numbers is quoted for it.
