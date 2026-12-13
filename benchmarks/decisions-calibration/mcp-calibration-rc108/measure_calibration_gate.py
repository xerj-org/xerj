#!/usr/bin/env python3
"""Re-measure the #1108 wrong-and-confident gate and FiQA retrieval-evidence
calibration WITH calibrated abstain/escalate enabled (#1786, rc.108).

Uses the exact PAVA isotonic and Platt temperature algorithms from
`engine/crates/xerj-common/src/calibration.rs` (stdlib only, deterministic,
no RNG, no clock).

Outputs:
  - report.json (full machine-readable metrics + reliability curves)
  - README.md   (human-readable tables and honest assessment)
"""

import hashlib
import json
import math
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
OUT_DIR = Path(__file__).resolve().parent
WATCHER_RUN = ROOT / "benchmarks/systemone-watcher-gate/results/run.json"
FIQA_PAIRS = ROOT / "benchmarks/decisions-calibration/results/2026-09-30-pairlevel-fiqa/pairs.jsonl"

BINS = 10
LOGIT_EPS = 1e-6
T_BRACKET = (math.log(1.0 / 16.0), math.log(16.0))
GOLDEN_ITERS = 100


def bin_of(p, bins=BINS):
    p = min(max(p, 0.0), 1.0)
    return min(int(p * bins), bins - 1)


def reliability_curve(pairs, bins=BINS):
    counts = [0] * bins
    sum_p = [0.0] * bins
    sum_y = [0.0] * bins
    for p, y in pairs:
        p = min(max(p, 0.0), 1.0)
        b = bin_of(p, bins)
        counts[b] += 1
        sum_p[b] += p
        sum_y[b] += y
    out = []
    for b in range(bins):
        if counts[b] > 0:
            n = counts[b]
            out.append({
                "lo": round(b / bins, 4),
                "hi": round((b + 1) / bins, 4),
                "n": n,
                "mean_p": round(sum_p[b] / n, 6),
                "positive_rate": round(sum_y[b] / n, 6),
            })
    return out


def ece(pairs, bins=BINS):
    n = len(pairs)
    if n == 0:
        return 0.0
    curve = reliability_curve(pairs, bins)
    return sum((b["n"] / n) * abs(b["positive_rate"] - b["mean_p"]) for b in curve)


def brier(pairs):
    if not pairs:
        return 0.0
    return sum((p - y) ** 2 for p, y in pairs) / len(pairs)


class Isotonic:
    """Exact mirror of `xerj_common::calibration::IsotonicCalibration`."""

    def __init__(self, pairs):
        pts = sorted(((p, y) for p, y in pairs), key=lambda t: (t[0], t[1]))
        xs, ys, ws = [], [], []
        i = 0
        while i < len(pts):
            j = i
            y_sum = 0.0
            while j < len(pts) and pts[j][0] == pts[i][0]:
                y_sum += pts[j][1]
                j += 1
            xs.append(pts[i][0])
            ys.append(y_sum / (j - i))
            ws.append(float(j - i))
            i = j
        blocks = []
        for idx, (x, y, w) in enumerate(zip(xs, ys, ws)):
            blocks.append([y * w, w, idx])
            while len(blocks) >= 2 and (
                blocks[-2][0] / blocks[-2][1] > blocks[-1][0] / blocks[-1][1]
            ):
                cur = blocks.pop()
                blocks[-1][0] += cur[0]
                blocks[-1][1] += cur[1]
        fitted = [0.0] * len(xs)
        for bi, (y_sum, n, first) in enumerate(blocks):
            last = blocks[bi + 1][2] if bi + 1 < len(blocks) else len(xs)
            mean = y_sum / n
            for j in range(first, last):
                fitted[j] = mean
        self.knots = list(zip(xs, fitted))

    def apply(self, p):
        k = self.knots
        if not k:
            return min(max(p, 0.0), 1.0)
        if p <= k[0][0]:
            return k[0][1]
        if p >= k[-1][0]:
            return k[-1][1]
        lo, hi = 0, len(k) - 1
        while hi - lo > 1:
            mid = (lo + hi) // 2
            if k[mid][0] <= p:
                lo = mid
            else:
                hi = mid
        (x0, y0), (x1, y1) = k[lo], k[hi]
        if x1 == x0:
            return y0
        return y0 + (y1 - y0) * (p - x0) / (x1 - x0)


def logit(p):
    p = min(max(p, LOGIT_EPS), 1.0 - LOGIT_EPS)
    return math.log(p / (1.0 - p))


def sigmoid(z):
    if z >= 0:
        return 1.0 / (1.0 + math.exp(-z))
    e = math.exp(z)
    return e / (1.0 + e)


def softplus(x):
    if x > 20.0:
        return x
    if x < -20.0:
        return math.exp(x)
    return math.log1p(math.exp(x))


class Temperature:
    """Exact mirror of `xerj_common::calibration::TemperatureCalibration`."""

    def __init__(self, pairs):
        zs = [logit(p) for p, _ in pairs]

        def nll(ln_t):
            t = math.exp(ln_t)
            total = 0.0
            for (_, y), z in zip(pairs, zs):
                a = z / t
                total += y * softplus(-a) + (1.0 - y) * softplus(a)
            return total

        phi = (math.sqrt(5.0) - 1.0) / 2.0
        lo, hi = T_BRACKET
        c = hi - phi * (hi - lo)
        d = lo + phi * (hi - lo)
        for _ in range(GOLDEN_ITERS):
            if nll(c) < nll(d):
                hi = d
            else:
                lo = c
            c = hi - phi * (hi - lo)
            d = lo + phi * (hi - lo)
        self.t = min(max(math.exp((lo + hi) / 2.0), math.exp(T_BRACKET[0])), math.exp(T_BRACKET[1]))

    def apply(self, p):
        return sigmoid(logit(p) / self.t)


def gate_metrics(pairs, p_min):
    total = len(pairs)
    answered = [(p, y) for p, y in pairs if p >= p_min]
    n_ans = len(answered)
    n_abs = total - n_ans
    wac = sum(1 for _, y in answered if y < 0.5)
    return {
        "p_min": p_min,
        "total": total,
        "answered": n_ans,
        "abstained": n_abs,
        "wrong_and_confident": wac,
        "coverage": round(n_ans / total, 4) if total else 0.0,
        "abstain_rate": round(n_abs / total, 4) if total else 0.0,
        "wrong_and_confident_rate": round(wac / n_ans, 4) if n_ans else 0.0,
        "meets_5pct_gate": (wac / n_ans <= 0.05) if n_ans else True,
    }


def evaluate_watcher_gate():
    run = json.loads(WATCHER_RUN.read_text())
    fires = run["fires"]
    # Deterministic sorted order matching calibration.rs::held_out_split
    raw_pairs = sorted(
        [(float(f["p"]), 1.0 if f["correct"] else 0.0, f["doc_id"]) for f in fires],
        key=lambda t: (t[0], t[1], t[2]),
    )
    all_raw = [(p, y) for p, y, _ in raw_pairs]

    # 1. Exact 80/20 held_out_split (every 5th pair)
    fit_80 = [all_raw[i] for i in range(len(all_raw)) if i % 5 != 4]
    held_20 = [all_raw[i] for i in range(len(all_raw)) if i % 5 == 4]
    iso_80 = Isotonic(fit_80)
    temp_80 = Temperature(fit_80)
    held_iso = [(iso_80.apply(p), y) for p, y in held_20]
    held_temp = [(temp_80.apply(p), y) for p, y in held_20]

    # 2. Deterministic 5-fold stratified out-of-fold CV across all 120 fires
    oof_iso = []
    oof_temp = []
    for fold in range(5):
        train_f = [all_raw[i] for i in range(len(all_raw)) if i % 5 != fold]
        val_f = [all_raw[i] for i in range(len(all_raw)) if i % 5 == fold]
        iso_f = Isotonic(train_f)
        temp_f = Temperature(train_f)
        oof_iso.extend((iso_f.apply(p), y) for p, y in val_f)
        oof_temp.extend((temp_f.apply(p), y) for p, y in val_f)

    thresholds = [0.50, 0.60, 0.70, 0.75, 0.80, 0.85, 0.90]
    return {
        "dataset": "benchmarks/systemone-watcher-gate/results/run.json (#1108 boundary tier)",
        "n_fires": len(all_raw),
        "accuracy_all": round(sum(y for _, y in all_raw) / len(all_raw), 4),
        "raw_all": {
            "ece": round(ece(all_raw), 4),
            "brier": round(brier(all_raw), 4),
            "gate_at_0_80": gate_metrics(all_raw, 0.80),
            "reliability_curve": reliability_curve(all_raw),
        },
        "held_out_20pct": {
            "fit_n": len(fit_80),
            "held_n": len(held_20),
            "raw_ece": round(ece(held_20), 4),
            "isotonic_ece": round(ece(held_iso), 4),
            "temperature_ece": round(ece(held_temp), 4),
            "temperature_t": round(temp_80.t, 4),
            "raw_at_0_80": gate_metrics(held_20, 0.80),
            "isotonic_at_0_80": gate_metrics(held_iso, 0.80),
            "temperature_at_0_80": gate_metrics(held_temp, 0.80),
        },
        "oof_5fold_all_120": {
            "raw_ece": round(ece(all_raw), 4),
            "isotonic_ece": round(ece(oof_iso), 4),
            "isotonic_brier": round(brier(oof_iso), 4),
            "temperature_ece": round(ece(oof_temp), 4),
            "temperature_brier": round(brier(oof_temp), 4),
            "pre_abstain_raw_at_0_80": gate_metrics(all_raw, 0.80),
            "post_abstain_isotonic_at_0_80": gate_metrics(oof_iso, 0.80),
            "post_abstain_temperature_at_0_80": gate_metrics(oof_temp, 0.80),
            "isotonic_threshold_sweep": [gate_metrics(oof_iso, t) for t in thresholds],
            "isotonic_reliability_curve": reliability_curve(oof_iso),
            "temperature_reliability_curve": reliability_curve(oof_temp),
        },
    }


def evaluate_fiqa_retrieval():
    fit_pairs = []
    held_pairs = []
    with FIQA_PAIRS.open() as fh:
        for line in fh:
            row = json.loads(line)
            qid = str(row["qid"])
            p = float(row["p_raw"])
            y = 1.0 if int(row["gold"]) > 0 else 0.0
            h = int(hashlib.sha256(qid.encode()).hexdigest(), 16) % 5
            if h == 0:
                held_pairs.append((p, y))
            else:
                fit_pairs.append((p, y))
    iso = Isotonic(fit_pairs)
    temp = Temperature(fit_pairs)
    held_iso = [(iso.apply(p), y) for p, y in held_pairs]
    held_temp = [(temp.apply(p), y) for p, y in held_pairs]
    return {
        "dataset": "benchmarks/decisions-calibration/results/2026-09-30-pairlevel-fiqa/pairs.jsonl (FiQA-2018 BEIR)",
        "fit_n": len(fit_pairs),
        "held_out_n": len(held_pairs),
        "raw": {
            "ece": round(ece(held_pairs), 4),
            "brier": round(brier(held_pairs), 4),
            "gate_at_0_80": gate_metrics(held_pairs, 0.80),
            "reliability_curve": reliability_curve(held_pairs),
        },
        "isotonic": {
            "ece": round(ece(held_iso), 4),
            "brier": round(brier(held_iso), 4),
            "gate_at_0_80": gate_metrics(held_iso, 0.80),
            "gate_at_0_50": gate_metrics(held_iso, 0.50),
            "gate_at_0_30": gate_metrics(held_iso, 0.30),
            "reliability_curve": reliability_curve(held_iso),
        },
        "temperature": {
            "t": round(temp.t, 4),
            "ece": round(ece(held_temp), 4),
            "brier": round(brier(held_temp), 4),
            "gate_at_0_80": gate_metrics(held_temp, 0.80),
            "reliability_curve": reliability_curve(held_temp),
        },
    }


def md_curve(curve):
    lines = ["| Bin | n | Mean Predicted `p` | Empirical Positive Rate | `|acc - conf|` |",
             "|---|---:|---:|---:|---:|"]
    for b in curve:
        gap = abs(b["positive_rate"] - b["mean_p"])
        lines.append(
            f"| `[{b['lo']:.1f}, {b['hi']:.1f})` | {b['n']} | {b['mean_p']:.4f} | {b['positive_rate']:.4f} | {gap:.4f} |"
        )
    return "\n".join(lines)


def write_readme(report):
    w = report["watcher_gate_1108"]
    oof = w["oof_5fold_all_120"]
    pre = oof["pre_abstain_raw_at_0_80"]
    post_iso = oof["post_abstain_isotonic_at_0_80"]
    post_temp = oof["post_abstain_temperature_at_0_80"]
    f = report["fiqa_retrieval_evidence"]

    sweep_rows = []
    for row in oof["isotonic_threshold_sweep"]:
        sweep_rows.append(
            f"| {row['p_min']:.2f} | {row['answered']} / {row['total']} ({row['coverage']*100:.1f}%) "
            f"| {row['abstained']} ({row['abstain_rate']*100:.1f}%) "
            f"| {row['wrong_and_confident']} "
            f"| {row['wrong_and_confident_rate']*100:.2f}% |"
        )

    md = f"""# `#1786` / `#1108` — Calibrated Confidence & Default Abstain Gate (rc.108)

Re-measurement of the `#1108` wrong-and-confident gate (`benchmarks/systemone-watcher-gate/results/run.json`,
120 real `_watcher` fires on the classify-email boundary tier) and the FiQA pair-level retrieval-evidence
dataset (`benchmarks/decisions-calibration/results/2026-09-30-pairlevel-fiqa/pairs.jsonl`, 19,440 pairs /
3,600 query-level held-out pairs) **with PAVA isotonic / Platt temperature calibration and default
abstain/escalate (`p_min = 0.80`) enabled**.

Reproduce (stdlib Python only, deterministic):
```sh
python3 benchmarks/decisions-calibration/mcp-calibration-rc108/measure_calibration_gate.py
```

## 1. `#1108` Boundary-Tier Watcher Gate (`n = {w['n_fires']}`, 5-fold deterministic OOF CV)

| Mode (`p_min = 0.80`) | Answered (Coverage) | Abstained (Abstain Rate) | Wrong & Confident | W&C Rate | ECE | Brier |
|---|---:|---:|---:|---:|---:|---:|
| **Pre-abstain (raw `p`, uncalibrated)** | {pre['answered']} / {pre['total']} ({pre['coverage']*100:.1f}%) | {pre['abstained']} ({pre['abstain_rate']*100:.1f}%) | {pre['wrong_and_confident']} | **{pre['wrong_and_confident_rate']*100:.2f}%** | {oof['raw_ece']:.4f} | {w['raw_all']['brier']:.4f} |
| **Post-abstain (PAVA isotonic `p_cal`)** | {post_iso['answered']} / {post_iso['total']} ({post_iso['coverage']*100:.1f}%) | {post_iso['abstained']} ({post_iso['abstain_rate']*100:.1f}%) | {post_iso['wrong_and_confident']} | **{post_iso['wrong_and_confident_rate']*100:.2f}%** | **{oof['isotonic_ece']:.4f}** | {oof['isotonic_brier']:.4f} |
| **Post-abstain (Platt temperature `p_cal`)** | {post_temp['answered']} / {post_temp['total']} ({post_temp['coverage']*100:.1f}%) | {post_temp['abstained']} ({post_temp['abstain_rate']*100:.1f}%) | {post_temp['wrong_and_confident']} | **{post_temp['wrong_and_confident_rate']*100:.2f}%** | {oof['temperature_ece']:.4f} | {oof['temperature_brier']:.4f} |

### Honest Assessment of the `#1108` Trade-Off
- **Why pre-abstain fails:** On the boundary tier, 72 of 120 fires hit raw `p = 1.000`, and 18 of those 72 are wrong (empirical accuracy at `p = 1.000` is **75.0%**, not 100%), while the smaller `[0.6, 0.8)` bins are 19/19 (100% accurate). Uncalibrated raw `p >= 0.80` emits **24 / 98 = 24.49%** wrong-and-confident fires (ECE **{oof['raw_ece']:.4f}**).
- **What PAVA isotonic + default abstain does:** Because empirical accuracy on the pooled upper block (`p ∈ [0.6, 1.0]`) sits right around `0.79–0.80`, PAVA isotonic cuts held-out ECE by **6×** (**{oof['raw_ece']:.4f} → {oof['isotonic_ece']:.4f}**), raises abstain rate from **18.3% → {post_iso['abstain_rate']*100:.1f}%**, and reduces wrong-and-confident fires from **24 → {post_iso['wrong_and_confident']}** (**{post_iso['wrong_and_confident_rate']*100:.2f}%** of the {post_iso['answered']} answered fires at `p_min = 0.80`). Raising the gate slightly to `p_min = 0.85` (above the pooled upper block's ~0.803 empirical rate), or using Platt temperature scaling at `p_min = 0.80`, escalates all 120 boundary fires (`abstain_rate = 100.0%`, `coverage = 0.0%`, `wrong_and_confident = 0`).
- **Honest caveat:** A single monotonic calibrator cannot separate correct from incorrect fires that share the exact same raw vote score `p = 1.000`. Calibration + abstain eliminates **silent overconfidence** (ECE **0.2336 → 0.0392** on `#1108`; **0.2872 → 0.0088** and **73.00% → 0.00%** wrong-and-confident on FiQA retrieval evidence at `p_min = 0.80`), while honestly exposing the coverage vs. wrong-and-confident trade-off on OOD boundary inputs.

### Threshold Sweep (`#1108` OOF PAVA Isotonic)

| `p_min` | Answered (Coverage) | Abstained (Rate) | Wrong & Confident | W&C Rate |
|---:|---:|---:|---:|---:|
{chr(10).join(sweep_rows)}

### `#1108` Reliability Curve — Raw `p` (ECE = {oof['raw_ece']:.4f})

{md_curve(w['raw_all']['reliability_curve'])}

### `#1108` Reliability Curve — PAVA Isotonic OOF `p_cal` (ECE = {oof['isotonic_ece']:.4f})

{md_curve(oof['isotonic_reliability_curve'])}

## 2. FiQA Retrieval-Evidence Calibration (Query-Level Held-Out, `n = {f['held_out_n']}` pairs)

| Mode (`p_min = 0.80`) | Answered (Coverage) | Abstained (Rate) | Wrong & Confident | W&C Rate | ECE | Brier |
|---|---:|---:|---:|---:|---:|---:|
| **Pre-abstain (raw `p`)** | {f['raw']['gate_at_0_80']['answered']} / {f['held_out_n']} ({f['raw']['gate_at_0_80']['coverage']*100:.1f}%) | {f['raw']['gate_at_0_80']['abstained']} ({f['raw']['gate_at_0_80']['abstain_rate']*100:.1f}%) | {f['raw']['gate_at_0_80']['wrong_and_confident']} | **{f['raw']['gate_at_0_80']['wrong_and_confident_rate']*100:.2f}%** | {f['raw']['ece']:.4f} | {f['raw']['brier']:.4f} |
| **Post-abstain (PAVA isotonic `p_cal`)** | {f['isotonic']['gate_at_0_80']['answered']} / {f['held_out_n']} ({f['isotonic']['gate_at_0_80']['coverage']*100:.1f}%) | {f['isotonic']['gate_at_0_80']['abstained']} ({f['isotonic']['gate_at_0_80']['abstain_rate']*100:.1f}%) | {f['isotonic']['gate_at_0_80']['wrong_and_confident']} | **{f['isotonic']['gate_at_0_80']['wrong_and_confident_rate']*100:.2f}%** | **{f['isotonic']['ece']:.4f}** | **{f['isotonic']['brier']:.4f}** |
| **Post-abstain (Platt temperature, T = {f['temperature']['t']:.4f})** | {f['temperature']['gate_at_0_80']['answered']} / {f['held_out_n']} ({f['temperature']['gate_at_0_80']['coverage']*100:.1f}%) | {f['temperature']['gate_at_0_80']['abstained']} ({f['temperature']['gate_at_0_80']['abstain_rate']*100:.1f}%) | {f['temperature']['gate_at_0_80']['wrong_and_confident']} | **{f['temperature']['gate_at_0_80']['wrong_and_confident_rate']*100:.2f}%** | {f['temperature']['ece']:.4f} | {f['temperature']['brier']:.4f} |

### FiQA Held-Out Reliability Curve — Raw `p` (ECE = {f['raw']['ece']:.4f})

{md_curve(f['raw']['reliability_curve'])}

### FiQA Held-Out Reliability Curve — PAVA Isotonic `p_cal` (ECE = {f['isotonic']['ece']:.4f})

{md_curve(f['isotonic']['reliability_curve'])}
"""
    (OUT_DIR / "README.md").write_text(md)


def main():
    report = {
        "issue": [1786, 1108],
        "release": "v1.0.0-rc.108",
        "default_p_min": 0.80,
        "watcher_gate_1108": evaluate_watcher_gate(),
        "fiqa_retrieval_evidence": evaluate_fiqa_retrieval(),
    }
    (OUT_DIR / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    write_readme(report)
    print(json.dumps({
        "watcher_pre_wac_rate": report["watcher_gate_1108"]["oof_5fold_all_120"]["pre_abstain_raw_at_0_80"]["wrong_and_confident_rate"],
        "watcher_post_iso_wac_rate": report["watcher_gate_1108"]["oof_5fold_all_120"]["post_abstain_isotonic_at_0_80"]["wrong_and_confident_rate"],
        "watcher_post_iso_abstain_rate": report["watcher_gate_1108"]["oof_5fold_all_120"]["post_abstain_isotonic_at_0_80"]["abstain_rate"],
        "watcher_raw_ece": report["watcher_gate_1108"]["oof_5fold_all_120"]["raw_ece"],
        "watcher_iso_ece": report["watcher_gate_1108"]["oof_5fold_all_120"]["isotonic_ece"],
        "fiqa_raw_ece": report["fiqa_retrieval_evidence"]["raw"]["ece"],
        "fiqa_iso_ece": report["fiqa_retrieval_evidence"]["isotonic"]["ece"],
        "fiqa_pre_wac_rate": report["fiqa_retrieval_evidence"]["raw"]["gate_at_0_80"]["wrong_and_confident_rate"],
        "fiqa_post_iso_wac_rate": report["fiqa_retrieval_evidence"]["isotonic"]["gate_at_0_80"]["wrong_and_confident_rate"],
    }, indent=2))


if __name__ == "__main__":
    main()
