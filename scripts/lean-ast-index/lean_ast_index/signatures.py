"""Structural signature keys and the inverted lookup index.

The skeleton string is produced by ``Extract.lean``. This module only
hashes that string together with the head, the sorted typeclass set, the
binder signatures, and the sorted type-level constants. It does not
re-parse Lean expressions.
"""

from __future__ import annotations

import hashlib
from collections import defaultdict

# Unordered pairs are emitted only at or below this set size. Larger sets
# use the set fingerprint and set ``const_pair_truncated``.
PAIR_CAP = 32


def _sha256(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def const_set_fp(consts: list[str]) -> str:
    return _sha256("\n".join(sorted(set(consts))))


def const_pair_fp(consts: list[str], cap: int = PAIR_CAP) -> tuple[str, bool]:
    cs = sorted(set(consts))
    if len(cs) > cap:
        return const_set_fp(cs), True
    pairs = [f"{cs[i]}\t{cs[j]}" for i in range(len(cs)) for j in range(i + 1, len(cs))]
    return _sha256("\n".join(pairs)), False


def signature_payload(rec: dict) -> str:
    tcs = sorted(rec.get("typeclasses") or [])
    binders = list(rec.get("binder_signatures") or [])
    set_fp = const_set_fp(list(rec.get("type_constants") or []))
    return "\n".join(
        [
            "head:" + (rec.get("conclusion_head") or ""),
            "skeleton:" + (rec.get("type_skeleton") or ""),
            "typeclasses:" + ",".join(tcs),
            "binders:" + ";;".join(binders),
            "const_fp:" + set_fp,
        ]
    )


def signature_key(rec: dict) -> str:
    return _sha256(signature_payload(rec))


def annotate(rec: dict) -> dict:
    """Copy ``rec`` and add fingerprint fields. Does not mutate the input."""
    out = dict(rec)
    consts = sorted(set(rec.get("type_constants") or []))
    out["type_constants"] = consts
    pair_fp, truncated = const_pair_fp(consts)
    out["const_set_fp"] = const_set_fp(consts)
    out["const_pair_fp"] = pair_fp
    out["const_pair_truncated"] = truncated
    out["signature_key"] = signature_key(out)
    return out


def build_index(records: list[dict]) -> dict:
    """Inverted postings. Each value is a sorted list of record ids."""
    by_head: dict[str, list[str]] = defaultdict(list)
    by_tc: dict[str, list[str]] = defaultdict(list)
    by_tc_set: dict[str, list[str]] = defaultdict(list)
    by_pair: dict[str, list[str]] = defaultdict(list)
    for rec in records:
        rid = rec["id"]
        head = rec.get("conclusion_head") or ""
        if head:
            by_head[head].append(rid)
        tcs = sorted(rec.get("typeclasses") or [])
        if tcs:
            by_tc_set[",".join(tcs)].append(rid)
            for name in tcs:
                by_tc[name].append(rid)
        by_pair[rec["const_pair_fp"]].append(rid)

    def finish(groups: dict[str, list[str]]) -> dict[str, list[str]]:
        return {key: sorted(set(ids)) for key, ids in sorted(groups.items())}

    return {
        "by_head": finish(by_head),
        "by_typeclass": finish(by_tc),
        "by_typeclass_set": finish(by_tc_set),
        "by_const_pair": finish(by_pair),
    }


def lookup(
    index: dict,
    *,
    head: str | None = None,
    typeclasses: list[str] | None = None,
    const_pair_fp: str | None = None,
) -> list[str]:
    """Intersection of the requested postings. Empty constraints are ignored.

    With no constraints, the result is empty: a lookup has to name structure.
    """
    sets: list[set[str]] = []
    if head:
        sets.append(set(index["by_head"].get(head, [])))
    for name in typeclasses or []:
        sets.append(set(index["by_typeclass"].get(name, [])))
    if const_pair_fp:
        sets.append(set(index["by_const_pair"].get(const_pair_fp, [])))
    if not sets:
        return []
    hit = sets[0]
    for other in sets[1:]:
        hit &= other
    return sorted(hit)
