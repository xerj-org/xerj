/-
Dump every user-facing declaration defined in a Mathlib module.

Run from a Mathlib checkout at the pinned commit, after `lake exe cache get`
has filled `.lake` with oleans. This process imports those oleans. It does
not elaborate Mathlib's sources and it does not rebuild them.

    export MATHLIB_DECL_OUT=scripts/mathlib-index/out
    lake env lean scripts/mathlib-index/DumpDecls.lean

`set_option maxHeartbeats 0` is required: the walk is a few hundred thousand
constants, and the default heartbeat budget is a timeout, not a property of
the catalog.

A declaration is kept when all of the following hold:

* its defining module's root is `Mathlib` (Init, Std, Batteries, Lean, and
  the other dependencies imported by `import Mathlib` are not Mathlib);
* the name is not internal (`Name.isInternalDetail`: a component starting
  with `_`, or a generated `eq_`, `match_`, `proof_`, or `omega_` suffix);
* it is not an auxiliary recursor and not a `noConfusion` lemma;
* its kernel kind is an axiom, theorem (`lemma` is the same kernel object),
  definition, or inductive. Abbreviations are definitions whose reducibility
  hint is `.abbrev`. Classes are inductives registered as classes;
  structures are the other inductives registered as structures. Constructors,
  recursors, quotients, and opaques are not in the requested kind list.

`used_constants` is `ConstantInfo.getUsedConstantsAsSet` (the constants in
the type and the value), restricted to names that pass the same filter, then
sorted. Lists longer than 64 are cut and `used_constants_truncated` is true.
`axioms` is `Lean.collectAxioms`. On imported oleans that result is the
axiom set the compiler stored when the olean was built, so the walk does not
re-traverse every proof. A failure is recorded as an empty list and counted;
it is not filled in.
-/

import Mathlib

open Lean Meta

set_option maxHeartbeats 0
set_option Elab.async false

namespace MathlibIndex

/-- Pinned in lockstep with `extract.sh`. The shell script refuses a checkout
whose `HEAD` is not this commit before this file runs. -/
def mathlibCommit : String := "02a839bc624a28155c9f37ede1e7945c955633f4"

def leanVersion : String := "v4.37.0-rc1"

def sigLimit : Nat := 600

/-- Hygiene names (`inst._@.Module…_hygCtx`) are elaborator locals, not part of
the declaration a reader looks up. They are printed as `_`. -/
def isHygiene (s : String) : Bool :=
  (s.splitOn "_hyg").length > 1 || (s.splitOn "._@").length > 1

def prettyConst (n : Name) : String :=
  let s := toString n
  if isHygiene s then "_"
  else
    -- Instance projections (`instHAdd`, `instOfNatNat`) are not part of the
    -- statement. The class they implement is already a binder.
    match n with
    | .str _ last =>
      if last.startsWith "inst" && last.length > 4 then "_" else s
    | _ => s

def docLimit : Nat := 1500

def usedCap : Nat := 64

def shardSize : Nat := 8000

def rootName : Name → Name
  | .str .anonymous s => .str .anonymous s
  | .num .anonymous k => .num .anonymous k
  | .str p _ => rootName p
  | .num p _ => rootName p
  | .anonymous => .anonymous

def moduleOf (env : Environment) (n : Name) : Option Name :=
  match env.getModuleIdxFor? n with
  | some idx => env.header.moduleNames[idx]?
  | none => none

def modulePath (n : Name) : String :=
  let parts := n.components.filterMap fun
    | .str _ s => some s
    | .num _ k => some (toString k)
    | .anonymous => none
  String.intercalate "/" parts ++ ".lean"

/-- Kinds the catalog publishes. `none` means "not a user-facing declaration". -/
def declKind? (env : Environment) (n : Name) (ci : ConstantInfo) : Option String :=
  if n.isInternalDetail || n.hasMacroScopes || isAuxRecursor env n || isNoConfusion env n then
    none
  else
    match ci with
    | .axiomInfo _ => some "axiom"
    | .thmInfo _ => some "theorem"
    | .defnInfo info =>
      some (if info.hints.isAbbrev then "abbrev" else "def")
    | .inductInfo _ =>
      if isClass env n then some "class"
      else if isStructure env n then some "structure"
      else some "inductive"
    | .ctorInfo _ | .recInfo _ | .opaqueInfo _ | .quotInfo _ => none

def clip (s : String) (n : Nat) : String :=
  if s.utf8ByteSize ≤ n then s
  else (s.take n).copy ++ "…"

structure Buf where
  parts : Array String
  size : Nat
  limit : Nat
  cut : Bool

def Buf.start (limit : Nat) : Buf :=
  { parts := #[], size := 0, limit := limit, cut := false }

def Buf.push (b : Buf) (s : String) : Buf :=
  if s.isEmpty then
    b
  else if b.size ≥ b.limit then
    { b with cut := true }
  else
    let room := b.limit - b.size
    if s.utf8ByteSize ≤ room then
      { b with parts := b.parts.push s, size := b.size + s.utf8ByteSize }
    else
      { b with
        parts := b.parts.push ((s.take room).copy ++ "…")
        size := b.limit
        cut := true }

def Buf.render (b : Buf) : String :=
  b.parts.foldl (init := "") (· ++ ·)

def binderShown (n : Name) : String :=
  match n with
  | .anonymous => "_"
  | .str .anonymous s =>
    if s.isEmpty || s.front == '_' || isHygiene s then
      if s.startsWith "inst" then "inst" else "_"
    else
      s
  | _ =>
    let s := toString n
    if isHygiene s then "_" else s

def binder (bi : BinderInfo) (shown : String) (ty : String) : String :=
  match bi with
  | .default => s!"({shown} : {ty})"
  | .implicit => s!"\{{shown} : {ty}}"
  | .strictImplicit => s!"⦃{shown} : {ty}⦄"
  | .instImplicit => s!"[{shown} : {ty}]"

def isAtomic (e : Expr) : Bool :=
  match e.consumeMData with
  | .bvar _ | .fvar _ | .mvar _ | .const _ _ | .sort _ | .lit _ => true
  | _ => false

def infixSym (n : Name) : Option String :=
  if n == ``Eq then some " = "
  else if n == ``Iff then some " ↔ "
  else if n == ``And then some " ∧ "
  else if n == ``Or then some " ∨ "
  else if n == ``Ne then some " ≠ "
  else if n == ``HEq then some " ≍ "
  else if n == ``LT.lt then some " < "
  else if n == ``LE.le then some " ≤ "
  else if n == ``GT.gt then some " > "
  else if n == ``GE.ge then some " ≥ "
  else if n == ``HAdd.hAdd then some " + "
  else if n == ``HSub.hSub then some " - "
  else if n == ``HMul.hMul then some " * "
  else if n == ``HDiv.hDiv then some " / "
  else if n == ``HPow.hPow then some " ^ "
  else if n == ``HSMul.hSMul then some " • "
  else if n == ``HVAdd.hVAdd then some " +ᵥ "
  else if n == ``VSub.vsub then some " -ᵥ "
  else if n == ``Membership.mem then some " ∈ "
  else none

/-- Structural pretty-printer. It does not delaborate: delaboration looks up
notation in the whole environment and dominates the runtime at this scale.
Binders, the common logical connectives, and constant names are printed, and
the result is cut at `sigLimit` characters. -/
partial def pp (e : Expr) (depth : Nat) (b : Buf) (bvars : Array String) (quant : Bool) : Buf :=
  if depth == 0 || b.size ≥ b.limit then
    b.push "…"
  else
    match e.consumeMData with
    | .bvar i =>
      if i < bvars.size then b.push bvars[bvars.size - 1 - i]!
      else b.push s!"#{i}"
    | .fvar _ | .mvar _ => b.push "_"
    | .sort u =>
      match u with
      | .zero => b.push "Prop"
      | .succ .zero => b.push "Type"
      | _ => b.push "Type _"
    | .const n _ => b.push (prettyConst n)
    | .lit (.natVal k) => b.push (toString k)
    | .lit (.strVal s) => b.push s!"\"{clip s 40}\""
    | .proj n i body =>
      let b := b.push s!"{n}.{i} "
      pp body (depth - 1) b bvars false
    | .lam n ty body bi =>
      let shown := binderShown n
      let tyBuf := pp ty (depth - 1) (Buf.start 80) bvars false
      let b := b.push "λ "
      let b := b.push (binder bi shown tyBuf.render)
      let b := b.push " => "
      pp body (depth - 1) b (bvars.push shown) false
    | .letE n ty val body _ =>
      let shown := binderShown n
      let b := b.push s!"let {shown} : "
      let b := pp ty (depth - 1) b bvars false
      let b := b.push " := "
      let b := pp val (depth - 1) b bvars false
      let b := b.push "; "
      pp body (depth - 1) b (bvars.push shown) false
    | .forallE n ty body bi =>
      let shown := binderShown n
      let tyBuf := pp ty (depth - 1) (Buf.start 120) bvars false
      let b := if quant then b else b.push "∀ "
      let b := b.push (binder bi shown tyBuf.render)
      let b := b.push ", "
      pp body (depth - 1) b (bvars.push shown) true
    | .app .. =>
      let fn := e.getAppFn.consumeMData
      let args := e.getAppArgs
      match fn with
      | .const n _ =>
        if n == ``OfNat.ofNat then
          match args.back? with
          | some (.lit (.natVal k)) => b.push (toString k)
          | _ => ppApp fn args depth b bvars
        else if (n == ``Not || n == ``Neg.neg) && args.size ≥ 1 then
          let b := b.push (if n == ``Not then "¬" else "-")
          ppMaybeParen args.back! (depth - 1) b bvars
        else
          match infixSym n with
          | some sym =>
            if args.size ≥ 2 then
              let b := ppMaybeParen args[args.size - 2]! (depth - 1) b bvars
              let b := b.push sym
              ppMaybeParen args.back! (depth - 1) b bvars
            else
              ppApp fn args depth b bvars
          | none => ppApp fn args depth b bvars
      | _ => ppApp fn args depth b bvars
    | .mdata _ body => pp body depth b bvars quant

where
  ppMaybeParen (a : Expr) (depth : Nat) (b : Buf) (bvars : Array String) : Buf :=
    if isAtomic a then
      pp a depth b bvars false
    else
      let b := b.push "("
      let b := pp a depth b bvars false
      b.push ")"

  ppApp (fn : Expr) (args : Array Expr) (depth : Nat) (b : Buf) (bvars : Array String) : Buf :=
    Id.run do
      let mut b := pp fn (depth - 1) b bvars false
      for a in args do
        if b.size ≥ b.limit then
          return b
        b := b.push " "
        b := ppMaybeParen a (depth - 1) b bvars
      return b

def renderType (e : Expr) : String × Bool :=
  let b := pp e 24 (Buf.start sigLimit) #[] false
  let s := b.render
  if s.isEmpty then ("_", true) else (s, b.cut)

def pad3 (n : Nat) : String :=
  let s := toString n
  if n < 10 then s!"00{s}" else if n < 100 then s!"0{s}" else s

structure Shard where
  dir : System.FilePath
  index : Nat
  filled : Nat
  handle : IO.FS.Handle
  bytes : Nat

def Shard.create (dir : System.FilePath) : IO Shard := do
  let h ← IO.FS.Handle.mk (dir / "decls-000.jsonl") .write
  return { dir, index := 0, filled := 0, handle := h, bytes := 0 }

def Shard.writeLine (s : Shard) (line : String) : IO Shard := do
  let mut s := s
  if s.filled ≥ shardSize then
    s.handle.flush
    let index := s.index + 1
    let h ← IO.FS.Handle.mk (s.dir / s!"decls-{pad3 index}.jsonl") .write
    s := { s with index, filled := 0, handle := h }
  s.handle.putStrLn line
  return { s with filled := s.filled + 1, bytes := s.bytes + line.utf8ByteSize + 1 }

def namesJson (ns : Array Name) : Json :=
  Json.arr (ns.map fun n => Json.str (toString n))

/-- `Nat + Nat` will not coerce to `Json` (elaborator looks for `HAdd _ _ Json`). -/
def jnat (n : Nat) : Json :=
  Json.num (JsonNumber.fromNat n)

structure Counts where
  visited : Nat := 0
  total : Nat := 0
  -- `theorem` is a keyword, so the field cannot use that identifier.
  nTheorem : Nat := 0
  defn : Nat := 0
  structure_ : Nat := 0
  inductive_ : Nat := 0
  class_ : Nat := 0
  abbrev_ : Nat := 0
  axiom_ : Nat := 0
  withDoc : Nat := 0
  sigTrunc : Nat := 0
  usedTrunc : Nat := 0
  axiomFail : Nat := 0
  modulesWithDoc : Nat := 0

def Counts.bump (c : Counts) (kind : String) : Counts :=
  match kind with
  | "theorem" => { c with nTheorem := c.nTheorem + 1 }
  | "def" => { c with defn := c.defn + 1 }
  | "structure" => { c with structure_ := c.structure_ + 1 }
  | "inductive" => { c with inductive_ := c.inductive_ + 1 }
  | "class" => { c with class_ := c.class_ + 1 }
  | "abbrev" => { c with abbrev_ := c.abbrev_ + 1 }
  | "axiom" => { c with axiom_ := c.axiom_ + 1 }
  | _ => c

def meaningfulUsed (env : Environment) (self : Name) (ci : ConstantInfo) : Array Name × Bool :=
  Id.run do
    let mut arr : Array Name := #[]
    for n in ci.getUsedConstantsAsSet do
      if n == self || n.isInternalDetail || n.hasMacroScopes then
        continue
      match moduleOf env n with
      | some mod =>
        if rootName mod == `Mathlib then
          if let some info := env.find? n then
            if (declKind? env n info).isSome then
              arr := arr.push n
      | none => pure ()
    let sorted := arr.qsort Name.lt
    if sorted.size > usedCap then
      (sorted.extract 0 usedCap, true)
    else
      (sorted, false)

def joinDocs (docs : Array ModuleDoc) : String :=
  String.intercalate "\n\n" (docs.toList.map (·.doc))

def isBlank (s : String) : Bool :=
  s.toList.all fun c => c.isWhitespace

/-- Short name for a Mathlib cross-reference attribute. The URL is not stored
here: `align_literature.py` rebuilds it with the same scheme as
`Mathlib.CrossRef.Database.url`, and only for an id this dump actually saw. -/
def crossRefDb : Mathlib.CrossRef.Database → String
  | .wikidata => "wikidata"
  | .stacks => "stacks"
  | .kerodon => "kerodon"
  | .dlmf => "dlmf"
  | .lmfdb => "lmfdb"
  | .oeis => "oeis"
  | .pibase _ => "pibase"

def dump (env : Environment) (outDir : System.FilePath) : MetaM Unit := do
  let t0 ← IO.monoMsNow
  let recDir := outDir / "records"
  IO.FS.createDirAll recDir
  let mut shard ← Shard.create recDir
  let mut counts : Counts := {}
  for (n, ci) in env.toKernelEnv.constants do
    counts := { counts with visited := counts.visited + 1 }
    if counts.visited % 50000 == 0 then
      IO.eprintln s!"mathlib-index: visited {counts.visited} constants, kept {counts.total}"
    let some kind := declKind? env n ci | continue
    let some mod := moduleOf env n | continue
    if rootName mod != `Mathlib then
      continue
    let (sig0, sigCut0) := renderType ci.type
    let (sig, sigCut) :=
      if kind == "structure" || kind == "class" then
        match getStructureInfo? env n with
        | some info =>
          if info.fieldNames.isEmpty then
            (sig0, sigCut0)
          else
            let fs := info.fieldNames.map fun f =>
              match f with
              | .str _ s => if isHygiene s then "_" else s
              | _ => prettyConst f
            let extra := " fields " ++ String.intercalate ", " fs.toList
            let combined := sig0 ++ extra
            if combined.utf8ByteSize ≤ sigLimit then
              (combined, sigCut0)
            else
              (clip combined sigLimit, true)
        | none => (sig0, sigCut0)
      else
        (sig0, sigCut0)
    let doc? ← findSimpleDocString? env n (includeBuiltin := false)
    let doc := clip (doc?.getD "") docLimit
    let (used, usedCut) := meaningfulUsed env n ci
    let axioms ← try
      let axs ← collectAxioms n
      pure (some axs)
    catch _ =>
      pure none
    let axiomFail := axioms.isNone
    let axs := axioms.getD #[]
    let recJson : Json := Json.mkObj [
      ("name", Json.str (toString n)),
      ("kind", Json.str kind),
      ("module", Json.str (toString mod)),
      ("source", Json.str (modulePath mod)),
      ("signature", Json.str sig),
      ("signature_truncated", Json.bool sigCut),
      ("docstring", Json.str doc),
      ("used_constants", namesJson used),
      ("used_constants_truncated", Json.bool usedCut),
      ("axioms", namesJson axs),
      ("axioms_collected", Json.bool !axiomFail),
      ("mathlib_commit", Json.str mathlibCommit),
      ("lean_version", Json.str leanVersion)
    ]
    let line := recJson.compress
    shard ← shard.writeLine line
    counts := counts.bump kind
    counts := { counts with total := counts.total + 1 }
    if !doc.isEmpty then
      counts := { counts with withDoc := counts.withDoc + 1 }
    if sigCut then
      counts := { counts with sigTrunc := counts.sigTrunc + 1 }
    if usedCut then
      counts := { counts with usedTrunc := counts.usedTrunc + 1 }
    if axiomFail then
      counts := { counts with axiomFail := counts.axiomFail + 1 }
  shard.handle.flush
  let mut modHandle ← IO.FS.Handle.mk (outDir / "module_docs.jsonl") .write
  let mut modBytes : Nat := 0
  for mod in env.allImportedModuleNames do
    if rootName mod != `Mathlib then
      continue
    match getModuleDoc? env mod with
    | some docs =>
      let text := clip (joinDocs docs) 8000
      if isBlank text then
        continue
      let line := (Json.mkObj [
        ("module", Json.str (toString mod)),
        ("source", Json.str (modulePath mod)),
        ("docstring", Json.str text),
        ("mathlib_commit", Json.str mathlibCommit)
      ]).compress
      modHandle.putStrLn line
      modBytes := modBytes + line.utf8ByteSize + 1
      counts := { counts with modulesWithDoc := counts.modulesWithDoc + 1 }
    | none => pure ()
  modHandle.flush
  let mut xrefHandle ← IO.FS.Handle.mk (outDir / "cross_refs.jsonl") .write
  let mut xrefCount : Nat := 0
  let mut xrefBytes : Nat := 0
  -- `tagExt`'s imported state is one array of tags per module.
  let groups := Mathlib.CrossRef.tagExt.getState env
  for group in groups do
    for t in group do
      let line := (Json.mkObj [
        ("decl", Json.str (toString t.declName)),
        ("database", Json.str (crossRefDb t.database)),
        ("tag", Json.str t.tag),
        ("comment", Json.str t.comment),
        ("mathlib_commit", Json.str mathlibCommit)
      ]).compress
      xrefHandle.putStrLn line
      xrefCount := xrefCount + 1
      xrefBytes := xrefBytes + line.utf8ByteSize + 1
  xrefHandle.flush
  let t1 ← IO.monoMsNow
  let stats : Json := Json.mkObj [
    ("mathlib_commit", Json.str mathlibCommit),
    ("lean_version", Json.str leanVersion),
    ("declarations", jnat counts.total),
    ("visited_constants", jnat counts.visited),
    ("with_docstring", jnat counts.withDoc),
    ("modules_with_doc", jnat counts.modulesWithDoc),
    ("signature_truncated", jnat counts.sigTrunc),
    ("used_constants_truncated", jnat counts.usedTrunc),
    ("axiom_lookup_failures", jnat counts.axiomFail),
    ("record_bytes", jnat shard.bytes),
    ("module_doc_bytes", jnat modBytes),
    ("cross_refs", jnat xrefCount),
    ("cross_ref_bytes", jnat xrefBytes),
    ("shards", jnat (shard.index + 1)),
    ("walk_ms", jnat (t1 - t0)),
    ("by_kind", Json.mkObj [
      ("theorem", jnat counts.nTheorem),
      ("def", jnat counts.defn),
      ("structure", jnat counts.structure_),
      ("inductive", jnat counts.inductive_),
      ("class", jnat counts.class_),
      ("abbrev", jnat counts.abbrev_),
      ("axiom", jnat counts.axiom_)
    ])
  ]
  IO.FS.writeFile (outDir / "extract-stats.json") (stats.compress ++ "\n")
  IO.eprintln s!"STATS {stats.compress}"

end MathlibIndex

run_meta do
  let some out ← IO.getEnv "MATHLIB_DECL_OUT" |
    throwError "MATHLIB_DECL_OUT is unset; it is the directory the catalog is written to"
  MathlibIndex.dump (← getEnv) out
