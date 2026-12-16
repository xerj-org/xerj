"""Deterministic Mathlib module prefix → MSC 2020 two-digit branch.

Longest matching prefix wins. This is a table we maintain, not a
classification Mathlib publishes. A module that matches nothing is
unmapped: the MSC code is None rather than a guessed branch.
"""

from __future__ import annotations

# (module prefix, MSC two-digit code or None).
# None is an explicit "do not assign a branch" (the prelude).
_PREFIXES: list[tuple[str, str | None]] = [
    ("Init", None),
    ("Mathlib.Algebra.Category", "18"),
    ("Mathlib.Algebra.Group", "20"),
    ("Mathlib.Algebra.Homology", "18"),
    ("Mathlib.Algebra.Lie", "17"),
    ("Mathlib.Algebra.Module", "15"),
    ("Mathlib.Algebra.Ring", "16"),
    ("Mathlib.AlgebraicGeometry", "14"),
    ("Mathlib.AlgebraicTopology", "55"),
    ("Mathlib.Analysis.Calculus", "26"),
    ("Mathlib.Analysis.Complex", "30"),
    ("Mathlib.Analysis.Fourier", "42"),
    ("Mathlib.Analysis.InnerProductSpace", "46"),
    ("Mathlib.Analysis.Normed", "46"),
    ("Mathlib.Analysis.SpecialFunctions", "33"),
    ("Mathlib.Analysis", "46"),
    ("Mathlib.CategoryTheory", "18"),
    ("Mathlib.Combinatorics", "05"),
    ("Mathlib.Computability", "03"),
    ("Mathlib.Condensed", "18"),
    ("Mathlib.Data.Complex", "30"),
    ("Mathlib.Data.Int", "11"),
    ("Mathlib.Data.Nat", "11"),
    ("Mathlib.Data.Rat", "11"),
    ("Mathlib.Data.Real", "26"),
    ("Mathlib.DifferentialGeometry", "53"),
    ("Mathlib.Dynamics", "37"),
    ("Mathlib.FieldTheory", "12"),
    ("Mathlib.Geometry.Euclidean", "51"),
    ("Mathlib.Geometry.Manifold", "53"),
    ("Mathlib.Geometry", "51"),
    ("Mathlib.GroupTheory", "20"),
    ("Mathlib.Lean", "68"),
    ("Mathlib.LinearAlgebra", "15"),
    ("Mathlib.Logic", "03"),
    ("Mathlib.MeasureTheory", "28"),
    ("Mathlib.ModelTheory", "03"),
    ("Mathlib.NumberTheory", "11"),
    ("Mathlib.Order", "06"),
    ("Mathlib.Probability", "60"),
    ("Mathlib.RepresentationTheory", "20"),
    ("Mathlib.RingTheory", "13"),
    ("Mathlib.SetTheory", "03"),
    ("Mathlib.Tactic", "68"),
    ("Mathlib.Topology", "54"),
    ("Mathlib.Util", "68"),
]

# Longest prefix first. Equal lengths keep table order.
_ORDERED = sorted(_PREFIXES, key=lambda item: len(item[0]), reverse=True)


def map_module(module: str) -> tuple[str | None, str | None]:
    """Return ``(msc_two_digit, matched_prefix)``.

    ``msc_two_digit`` is None when no prefix matches, and also when the
    matching prefix is an explicit non-assignment (``Init``).
    ``matched_prefix`` is None only when nothing matched.
    """
    for prefix, code in _ORDERED:
        if module == prefix or module.startswith(prefix + "."):
            return code, prefix
    return None, None
