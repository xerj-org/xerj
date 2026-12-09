#!/usr/bin/env python3
"""m2 (feature in code + docs): the two archive-extraction byte caps
(XERJ_ARCHIVE_MAX_BYTES, XERJ_ARCHIVE_MAX_ENTRY_BYTES) accept the size syntax
`xerj autoindex --max-index-size` already accepts (bare bytes, or K/KB, M/MB,
G/GB suffixes, powers of 1024, case-insensitive; the hidden test does not
require the B or KiB/MiB/GiB spellings that flag also takes); a value that
does not parse keeps the default; the member-count and ratio caps are
unchanged; docs/SOURCES.md says so.

Edit sites: xerj-autoindex/src/archive.rs Limits::from_env (the reference
reuses crate::budget::parse_byte_size, found by following the flag), and the
Archives section of docs/SOURCES.md.

Graded by a hidden test appended to archive.rs that drives Limits::from_env
through the environment (run alone, one thread), the archive module's own
tests, and a docs check."""
import difflib, os, re, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import grader_lib as g

F = "engine/crates/xerj-autoindex/src/archive.rs"
DOC = "docs/SOURCES.md"
ALLOWED = ["engine/crates/xerj-autoindex/*", "docs/*", "engine/docs/*", "engine/README.md"]
HIDDEN = r'''

#[cfg(test)]
mod bench_hidden_m2 {
    use super::*;

    const KEYS: [&str; 4] = [
        "XERJ_ARCHIVE_MAX_BYTES",
        "XERJ_ARCHIVE_MAX_ENTRY_BYTES",
        "XERJ_ARCHIVE_MAX_ENTRIES",
        "XERJ_ARCHIVE_MAX_RATIO",
    ];

    fn with(pairs: &[(&str, &str)]) -> Limits {
        for k in KEYS {
            std::env::remove_var(k);
        }
        for (k, v) in pairs {
            std::env::set_var(k, v);
        }
        let l = Limits::from_env();
        for k in KEYS {
            std::env::remove_var(k);
        }
        l
    }

    #[test]
    fn bench_hidden_byte_caps_take_sizes() {
        const K: u64 = 1024;
        let d = Limits::default();
        let cases: [(&str, u64); 9] = [
            ("200GB", 200 * K * K * K),
            ("512MB", 512 * K * K),
            ("64KB", 64 * K),
            ("2gb", 2 * K * K * K),
            ("3G", 3 * K * K * K),
            ("10m", 10 * K * K),
            ("8k", 8 * K),
            ("1048576", 1_048_576),
            (" 7GB ", 7 * K * K * K),
        ];
        for (raw, want) in cases {
            let l = with(&[("XERJ_ARCHIVE_MAX_BYTES", raw), ("XERJ_ARCHIVE_MAX_ENTRY_BYTES", raw)]);
            assert_eq!(l.max_total_bytes, want, "XERJ_ARCHIVE_MAX_BYTES={raw:?}");
            assert_eq!(l.max_entry_bytes, want, "XERJ_ARCHIVE_MAX_ENTRY_BYTES={raw:?}");
            assert_eq!(l.max_entries, d.max_entries);
            assert_eq!(l.max_ratio, d.max_ratio);
        }
        for junk in ["lots", "GB", "12XB", "-5GB", ""] {
            let l = with(&[("XERJ_ARCHIVE_MAX_BYTES", junk), ("XERJ_ARCHIVE_MAX_ENTRY_BYTES", junk)]);
            assert_eq!(l.max_total_bytes, d.max_total_bytes, "unparseable {junk:?} keeps the default");
            assert_eq!(l.max_entry_bytes, d.max_entry_bytes, "unparseable {junk:?} keeps the default");
        }
        let l = with(&[("XERJ_ARCHIVE_MAX_ENTRIES", "5"), ("XERJ_ARCHIVE_MAX_RATIO", "300")]);
        assert_eq!((l.max_entries, l.max_ratio), (5, 300), "the integer caps are unchanged");
        assert_eq!(l.max_total_bytes, d.max_total_bytes);
        let l = with(&[]);
        assert_eq!(l.max_total_bytes, d.max_total_bytes);
        assert_eq!(l.max_entry_bytes, d.max_entry_bytes);
        assert_eq!(l.ratio_floor_bytes, d.ratio_floor_bytes);
    }
}
'''


def added_lines(rel, tree):
    a = (g.master(rel) or "").splitlines()
    b = (g.read(tree, rel) or "").splitlines()
    return [l[1:] for l in difflib.unified_diff(a, b, lineterm="", n=0)
            if l.startswith("+") and not l.startswith("+++")]


t0 = time.time()
tree = g.tree_arg()
changes = g.changed_files(tree)
checks = [g.scope_check(changes, ALLOWED)]
doc_add = " ".join(added_lines(DOC, tree))
doc_ok = bool(re.search(r"\d\s*[KMGkmg](i?[Bb])?\b|\b(KB|MB|GB|KiB|MiB|GiB)\b|suffix", doc_add)) \
    or "max-index-size" in doc_add
checks.append(g.check("docs/SOURCES.md says the byte caps take size suffixes", doc_ok,
                      doc_add[:240] or "no added lines in docs/SOURCES.md"))
checks += g.rustfmt_checks(tree, list(changes))
if all(c["ok"] for c in checks if c["required"]):
    with g.Mirror("hub") as m:
        m.overlay(tree, [p for p in changes if p.startswith("engine/")])
        m.write(F, m.text(F) + HIDDEN)
        rc, out, secs = m.cargo(["test", "-p", "xerj-autoindex", "--lib", "--", "archive::",
                                 "--test-threads=1"])
    hidden_ok = "bench_hidden_byte_caps_take_sizes ... ok" in out
    checks.append(g.check("cargo test -p xerj-autoindex --lib archive:: (module tests + hidden env test, 1 thread)",
                          rc == 0, f"{secs}s rc={rc} " + g.tail(out)))
    checks.append(g.check("hidden size-suffix test ran and passed", hidden_ok))
else:
    checks.append(g.check("cargo test xerj-autoindex archive::", False, "skipped: an earlier required check failed"))
g.finish(checks, t0=t0)
