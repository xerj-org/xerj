/-- A one-method class so the extractor can see a typeclass binder. -/
class ToyGroup (G : Type) where
  mul : G → G → G

def toyDouble (n : Nat) : Nat := n + n

namespace Toy

/-- Reflexivity with an explicit typeclass hypothesis. -/
theorem toy_refl {G : Type} [ToyGroup G] (x : G) : x = x := rfl

/-- A simp lemma whose left-hand side is a defined function. -/
@[simp] theorem toyDouble_zero : toyDouble 0 = 0 := rfl

/-- A proof that is intentionally unfinished. -/
theorem toy_sorry (n : Nat) : n = n := by
  sorry

end Toy
