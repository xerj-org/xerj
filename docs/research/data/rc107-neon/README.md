# Cold-suite reports behind the rc.107 (Neon) research notes

Two runs of [`scripts/bench/neon-suite/`](../../../../scripts/bench/neon-suite/)
on 2026-12-12, x86_64 Linux, every throwaway node lexical
(`--embed-mode lexical`), query cache off, no live node:

| File | Binary | Passed |
|---|---|---:|
| `neon-suite-rc106-release-x86_64-lexical.json` | published `xerj-1.0.0-rc.106-x86_64-unknown-linux-musl` | 46/80 |
| `neon-suite-rc107-neon-c485455a9-x86_64-lexical.json` | development build of `rc107-neon` at `c485455a9` | 80/80 |

Each file's `meta.xerj_bin_sha256` identifies the binary. The rc.107 release
build is measured the same way before any of these numbers is quoted for it.
