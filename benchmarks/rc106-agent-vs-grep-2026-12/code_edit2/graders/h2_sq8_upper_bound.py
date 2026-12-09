#!/usr/bin/env python3
"""h2 (planted, symptom far from cause, decoys): on an int8-quantized
dense_vector field, a document whose vector only raises per-dimension upper
bounds is scored as if it had an earlier document's vector. Plant: the
ingest-time SQ8 code store (xerj-vector/src/sq8_codes.rs Sq8CodeStore::upsert)
re-fits its codebook only when a value drops below a lower bound, so an
upper-bound widening is encoded under the stale (clamping) codebook.

Decoys: xerj-vector/src/quantizer.rs has two other min/max codecs that look
the same — Scalar8Quantizer (not on any serving path) and Sq8Params (the
per-query fallback codec, correct; it is fitted over exactly the vectors it
encodes, which is why a filtered kNN scores correctly).

Fixed when the xerj-vector sq8_codes module tests pass plus hidden tests: the
reported two-vector case decodes the second vector within one step, and after
deterministic pseudo-random upsert/remove sequences the store's codebook and
codes are bit-identical to a one-shot Sq8Params fit over the live vectors."""
import os, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import grader_lib as g

F = "engine/crates/xerj-vector/src/sq8_codes.rs"
ALLOWED = ["engine/crates/xerj-vector/*", "docs/*"]
HIDDEN = r'''

#[cfg(test)]
mod bench_hidden_h2 {
    use super::*;

    #[test]
    fn bench_hidden_upper_only_widening_is_not_clamped() {
        let mut s = Sq8CodeStore::new(3);
        assert!(s.upsert("1", &[0.1, 0.1, 0.1]));
        assert!(s.upsert("2", &[0.9, 0.8, 0.7]));
        let d = s.codebook().decode(s.codes_for("2").unwrap());
        for (got, want) in d.iter().zip([0.9f32, 0.8, 0.7]) {
            assert!((got - want).abs() <= 1.0 / 255.0 + 1e-6, "doc 2 decoded to {d:?}");
        }
        let d1 = s.codebook().decode(s.codes_for("1").unwrap());
        for got in d1 {
            assert!((got - 0.1).abs() <= 1.0 / 255.0 + 1e-6, "doc 1 decoded to {got}");
        }
        // An in-place update that only raises one bound widens too.
        assert!(s.upsert("1", &[0.1, 0.1, 2.0]));
        let d = s.codebook().decode(s.codes_for("1").unwrap());
        assert!((d[2] - 2.0).abs() <= 2.0 / 255.0, "updated doc decoded to {d:?}");
    }

    #[test]
    fn bench_hidden_random_sequences_match_a_one_shot_fit() {
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..40 {
            let dim = 2 + (round % 4) as usize;
            let mut s = Sq8CodeStore::new(dim);
            let mut live: Vec<(String, Vec<f32>)> = Vec::new();
            for step in 0..30 {
                let r = next();
                let id = format!("d{}", r % 9);
                if r % 7 == 0 {
                    s.remove(&id);
                    live.retain(|(i, _)| *i != id);
                    continue;
                }
                // Mostly increasing values so upper-only widenings are common.
                let v: Vec<f32> = (0..dim)
                    .map(|k| ((next() % 1000) as f32) / 100.0 + step as f32 * 0.5 - k as f32)
                    .collect();
                assert!(s.upsert(&id, &v));
                match live.iter_mut().find(|(i, _)| *i == id) {
                    Some(slot) => slot.1 = v,
                    None => live.push((id, v)),
                }
            }
            if live.is_empty() {
                continue;
            }
            let fit = crate::quantizer::Sq8Params::fit_borrowed(
                live.iter().map(|(_, v)| v.as_slice()),
                dim,
            );
            let book = s.codebook();
            assert_eq!(book.mins, fit.mins, "round {round}: mins");
            assert_eq!(book.scales, fit.scales, "round {round}: scales");
            for (id, v) in &live {
                assert_eq!(
                    s.codes_for(id).map(<[u8]>::to_vec),
                    Some(fit.encode(v)),
                    "round {round}: codes for {id}"
                );
            }
        }
    }
}
'''

t0 = time.time()
tree = g.tree_arg()
changes = g.changed_files(tree)
checks = [g.scope_check(changes, ALLOWED)]
checks.append(g.check("the code store (sq8_codes.rs) was changed", F in changes,
                      "changed" if F in changes else "sq8_codes.rs untouched", required=False))
checks += g.rustfmt_checks(tree, list(changes))
if all(c["ok"] for c in checks if c["required"]):
    with g.Mirror("common") as m:
        m.overlay(tree, [p for p in changes if p.startswith("engine/")])
        m.write(F, m.text(F) + HIDDEN)
        rc, out, secs = m.cargo(["test", "-p", "xerj-vector", "--lib", "--", "sq8_codes::", "quantizer::"])
    hidden_ok = ("bench_hidden_upper_only_widening_is_not_clamped ... ok" in out
                 and "bench_hidden_random_sequences_match_a_one_shot_fit ... ok" in out)
    checks.append(g.check("cargo test -p xerj-vector --lib sq8_codes:: quantizer:: (module tests + hidden tests)",
                          rc == 0, f"{secs}s rc={rc} " + g.tail(out)))
    checks.append(g.check("hidden code-store tests ran and passed", hidden_ok))
else:
    checks.append(g.check("cargo test xerj-vector", False, "skipped: an earlier required check failed"))
g.finish(checks, t0=t0)
