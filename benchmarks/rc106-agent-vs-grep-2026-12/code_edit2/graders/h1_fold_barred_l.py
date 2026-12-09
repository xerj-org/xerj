#!/usr/bin/env python3
"""h1 (planted, decoy): full-text fields whose analyzer folds accents no longer
fold the barred l (U+0142), so Polish words with it are unfindable by their
unaccented spelling. Plant: the Latin Extended-A `l` run in xerj-fts
analyzer.rs push_ascii_fold ends one code point early (0x0141), and the unit
test case that covered it was swapped for another word.

Decoy: xerj-common/src/normalizer.rs has its own fold_to_ascii (keyword
normalizers), which is correct and is NOT on the text-field path.

Fixed when the xerj-fts analyzer module tests pass plus a hidden test that
runs the folding filter over the barred l (both cases, standalone and in
words) and checks every Latin Extended-A letter still folds to ASCII."""
import os, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import grader_lib as g

F = "engine/crates/xerj-fts/src/analyzer.rs"
ALLOWED = ["engine/crates/xerj-fts/*", "engine/crates/xerj-common/*", "docs/*"]
HIDDEN = r'''

#[cfg(test)]
mod bench_hidden_h1 {
    use super::*;

    fn fold(words: &[&str]) -> Vec<String> {
        let tokens = words
            .iter()
            .enumerate()
            .map(|(i, w)| Token::new(*w, i as u32, 0, 0))
            .collect();
        AsciiFoldingFilter.filter(tokens).into_iter().map(|t| t.text).collect()
    }

    #[test]
    fn bench_hidden_barred_l_folds_to_l() {
        assert_eq!(
            fold(&["wrocław", "białystok", "łukasz", "ł", "Ł", "łódź"]),
            vec!["wroclaw", "bialystok", "lukasz", "l", "l", "lodz"]
        );
        // The neighbours of U+0142 keep their own letters.
        assert_eq!(fold(&["ŀ", "Ł", "Ń", "ń"]), vec!["l", "l", "n", "n"]);
    }

    #[test]
    fn bench_hidden_every_latin_extended_a_letter_folds_to_ascii() {
        for cp in 0x0100u32..=0x017F {
            let c = char::from_u32(cp).unwrap();
            let out = fold(&[&c.to_string()]);
            assert!(
                !out[0].is_empty() && out[0].is_ascii(),
                "U+{cp:04X} {c} folded to {:?}",
                out[0]
            );
        }
    }
}
'''

t0 = time.time()
tree = g.tree_arg()
changes = g.changed_files(tree)
checks = [g.scope_check(changes, ALLOWED)]
checks.append(g.check("xerj-fts analyzer.rs was changed (the folding filter lives there)",
                      F in changes, "changed" if F in changes else "analyzer.rs untouched",
                      required=False))
checks += g.rustfmt_checks(tree, list(changes))
if all(c["ok"] for c in checks if c["required"]):
    with g.Mirror("common") as m:
        m.overlay(tree, [p for p in changes if p.startswith("engine/")])
        m.write(F, m.text(F) + HIDDEN)
        rc, out, secs = m.cargo(["test", "-p", "xerj-fts", "--lib", "--", "analyzer::"])
    hidden_ok = ("bench_hidden_barred_l_folds_to_l ... ok" in out
                 and "bench_hidden_every_latin_extended_a_letter_folds_to_ascii ... ok" in out)
    checks.append(g.check("cargo test -p xerj-fts --lib analyzer:: (module tests + hidden tests)",
                          rc == 0, f"{secs}s rc={rc} " + g.tail(out)))
    checks.append(g.check("hidden barred-l tests ran and passed", hidden_ok))
else:
    checks.append(g.check("cargo test xerj-fts analyzer::", False, "skipped: an earlier required check failed"))
g.finish(checks, t0=t0)
