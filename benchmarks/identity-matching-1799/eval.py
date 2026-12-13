#!/usr/bin/env python3
"""Evaluate `xerj corpus match-identities` against labelled multi-platform ground truth (#1799).

Measures pairwise precision, recall, F1, hard-negative false-positive count,
and cluster-level false-merge rate across a threshold sweep.
"""

from __future__ import annotations

import itertools
import json
import subprocess
import sys
from pathlib import Path


def canon(a: str, b: str) -> tuple[str, str]:
    return (a, b) if a <= b else (b, a)


def load_ground_truth(labels_path: Path):
    data = json.loads(labels_path.read_text())
    clusters = data["ground_truth_clusters"]
    entity_of: dict[str, int] = {}
    pos_pairs: set[tuple[str, str]] = set()
    for cid, members in enumerate(clusters):
        for m in members:
            entity_of[m] = cid
        for a, b in itertools.combinations(members, 2):
            pos_pairs.add(canon(a, b))
    hard_neg = {canon(a, b) for a, b in data["hard_negative_pairs"]}
    return entity_of, pos_pairs, hard_neg, clusters


def evaluate_threshold(
    xerj_bin: str,
    dataset: Path,
    threshold: float,
    entity_of: dict[str, int],
    pos_pairs: set[tuple[str, str]],
    hard_neg: set[tuple[str, str]],
):
    cmd = [
        xerj_bin,
        "corpus",
        "match-identities",
        "--input",
        str(dataset),
        "--threshold",
        f"{threshold:.2f}",
        "--cluster",
        "--json",
    ]
    proc = subprocess.run(cmd, check=True, capture_output=True, text=True)
    report = json.loads(proc.stdout)

    pred_edges = {canon(e["left_id"], e["right_id"]) for e in report["edges"]}
    tp = len(pred_edges & pos_pairs)
    fp = len(pred_edges - pos_pairs)
    fn = len(pos_pairs - pred_edges)
    prec = tp / (tp + fp) if (tp + fp) else 1.0
    rec = tp / (tp + fn) if (tp + fn) else 1.0
    f1 = 2 * prec * rec / (prec + rec) if (prec + rec) else 0.0
    hard_neg_fp = len(pred_edges & hard_neg)

    # Cluster-level evaluation (transitive closure after hub guards)
    pred_cluster_pairs: set[tuple[str, str]] = set()
    impure_clusters = 0
    multi_clusters = 0
    for c in report["clusters"]:
        mems = c["member_ids"]
        if len(mems) > 1:
            multi_clusters += 1
            gt_entities = {entity_of[m] for m in mems}
            if len(gt_entities) > 1:
                impure_clusters += 1
            for a, b in itertools.combinations(mems, 2):
                pred_cluster_pairs.add(canon(a, b))

    c_tp = len(pred_cluster_pairs & pos_pairs)
    c_fp = len(pred_cluster_pairs - pos_pairs)
    c_fn = len(pos_pairs - pred_cluster_pairs)
    c_prec = c_tp / (c_tp + c_fp) if (c_tp + c_fp) else 1.0
    c_rec = c_tp / (c_tp + c_fn) if (c_tp + c_fn) else 1.0
    c_f1 = 2 * c_prec * c_rec / (c_prec + c_rec) if (c_prec + c_rec) else 0.0
    all_neg_pairs = (len(entity_of) * (len(entity_of) - 1) // 2) - len(pos_pairs)
    false_merge_rate = c_fp / all_neg_pairs if all_neg_pairs else 0.0

    return {
        "threshold": threshold,
        "edges": len(pred_edges),
        "tp": tp,
        "fp": fp,
        "fn": fn,
        "precision": prec,
        "recall": rec,
        "f1": f1,
        "hard_neg_fp": hard_neg_fp,
        "cluster_tp": c_tp,
        "cluster_fp": c_fp,
        "cluster_fn": c_fn,
        "cluster_precision": c_prec,
        "cluster_recall": c_rec,
        "cluster_f1": c_f1,
        "multi_clusters": multi_clusters,
        "impure_clusters": impure_clusters,
        "false_merge_rate": false_merge_rate,
        "blocked_merges": report["blocked_merges_count"],
        "missed_pairs": sorted(pos_pairs - pred_cluster_pairs),
        "false_pairs": sorted(pred_cluster_pairs - pos_pairs),
    }


def main() -> int:
    if len(sys.argv) < 2:
        print("usage: eval.py <path-to-xerj-binary>", file=sys.stderr)
        return 2
    xerj_bin = sys.argv[1]
    here = Path(__file__).resolve().parent
    dataset = here / "dataset.jsonl"
    labels = here / "labels.json"
    entity_of, pos_pairs, hard_neg, _ = load_ground_truth(labels)

    print(
        f"Dataset: {len(entity_of)} profiles, {len(pos_pairs)} positive pairs, "
        f"{len(hard_neg)} explicit hard-negative pairs\n"
    )
    print(
        f"{'thresh':>6}  {'edge P':>7} {'edge R':>7} {'edge F1':>7}  "
        f"{'clust P':>7} {'clust R':>7} {'clust F1':>8}  {'HN FP':>5}  {'FM rate':>9}  {'blocked':>7}"
    )
    rows = []
    for t in [0.50, 0.60, 0.65, 0.70, 0.75, 0.80, 0.85]:
        r = evaluate_threshold(xerj_bin, dataset, t, entity_of, pos_pairs, hard_neg)
        rows.append(r)
        print(
            f"{r['threshold']:>6.2f}  {r['precision']:>7.4f} {r['recall']:>7.4f} {r['f1']:>7.4f}  "
            f"{r['cluster_precision']:>7.4f} {r['cluster_recall']:>7.4f} {r['cluster_f1']:>8.4f}  "
            f"{r['hard_neg_fp']:>5d}  {r['false_merge_rate']:>9.6f}  {r['blocked_merges']:>7d}"
        )

    default = next(r for r in rows if abs(r["threshold"] - 0.70) < 1e-6)
    print("\nAt default threshold 0.70:")
    print(f"  missed cluster pairs: {default['missed_pairs']}")
    print(f"  false  cluster pairs: {default['false_pairs']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
