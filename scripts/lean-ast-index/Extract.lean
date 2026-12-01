/-
Lean 4 structural extractor.

Reads elaborated kernel `Expr`s (via `importModules` on `.olean`s, or via
`Elab.Frontend.runFrontend` on a source file) and the source syntax of the
same file when it is on disk.

The type skeleton printed here is the signature contract. Universe parameters
are renamed `u0`, `u1`, … in order of first appearance. Local binders are
renamed `x0`, `x1`, … in order of first appearance. `Sort 0` is printed
`Prop` and `Sort 1` is printed `Type`. Metadata nodes are dropped.

Binder names and universe-parameter names in the skeleton are normalized.
Constant names are not.
-/
import Lean

open Lean
open Lean.Meta
open Lean.Elab

namespace Extract

structure SkelState where
  levels : List (Name × Nat) := []
  nextLevel : Nat := 0
  fvars : List (Name × String) := []
  nextFvar : Nat := 0

def lkup (xs : List (Name × α)) (n : Name) : Option α :=
  match xs with
  | [] => none
  | (k, v) :: t => if k == n then some v else lkup t n

def fresh : StateM SkelState String := do
  let st ← get
  let x := s!"x{st.nextFvar}"
  set { st with nextFvar := st.nextFvar + 1 }
  return x

def lvl (l : Level) : StateM SkelState String := do
  match l with
  | .zero => return "0"
  | .succ l => return s!"(succ {← lvl l})"
  | .max a b => return s!"(max {← lvl a} {← lvl b})"
  | .imax a b => return s!"(imax {← lvl a} {← lvl b})"
  | .param n =>
    let st ← get
    match lkup st.levels n with
    | some k => return s!"u{k}"
    | none =>
      let k := st.nextLevel
      set { st with levels := (n, k) :: st.levels, nextLevel := k + 1 }
      return s!"u{k}"
  | .mvar _ => return "?u"

def escStr (s : String) : String :=
  (s.replace "\\" "\\\\").replace "\"" "\\\""

def listGet? (xs : List String) (i : Nat) : Option String :=
  match xs, i with
  | [], _ => none
  | h :: _, 0 => some h
  | _ :: t, n + 1 => listGet? t n

partial def skel (e : Expr) (bs : List String) : StateM SkelState String := do
  match e with
  | .mdata _ b => skel b bs
  | .bvar i => return (listGet? bs i).getD s!"#{i}"
  | .fvar id =>
    let st ← get
    match lkup st.fvars id.name with
    | some s => return s
    | none =>
      let x := s!"x{st.nextFvar}"
      set { st with fvars := (id.name, x) :: st.fvars, nextFvar := st.nextFvar + 1 }
      return x
  | .mvar _ => return "?m"
  | .sort l =>
    if l.isZero then return "Prop"
    else
      match l with
      | .succ l' =>
        if l'.isZero then return "Type" else return s!"(Sort {← lvl l})"
      | _ => return s!"(Sort {← lvl l})"
  | .const n ls =>
    if ls.isEmpty then return n.toString
    else
      let mut parts : Array String := #[]
      for l in ls do
        parts := parts.push (← lvl l)
      return "(" ++ n.toString ++ " " ++ String.intercalate " " parts.toList ++ ")"
  | .app .. =>
    let fn := e.getAppFn
    let args := e.getAppArgs
    let fs ← skel fn bs
    let mut parts : Array String := #[]
    for a in args do
      parts := parts.push (← skel a bs)
    return "(" ++ fs ++ " " ++ String.intercalate " " parts.toList ++ ")"
  | .lam _ t b _ =>
    let x ← fresh
    let ts ← skel t bs
    let body ← skel b (x :: bs)
    return s!"(fun {x} : {ts}, {body})"
  | .forallE _ t b _ =>
    let x ← fresh
    let ts ← skel t bs
    let body ← skel b (x :: bs)
    return s!"(forall {x} : {ts}, {body})"
  | .letE _ t v b _ =>
    let x ← fresh
    let ts ← skel t bs
    let vs ← skel v bs
    let body ← skel b (x :: bs)
    return s!"(let {x} : {ts} := {vs} in {body})"
  | .lit (.natVal n) => return s!"(lit {n})"
  | .lit (.strVal s) => return s!"(str \"{escStr s}\")"
  | .proj n i b => return s!"(proj {n} {i} {← skel b bs})"

def runSkel (e : Expr) : String :=
  (skel e []).run' {}

def skipBinders (e : Expr) : Expr :=
  match e with
  | .forallE _ _ b _ => skipBinders b
  | .mdata _ b => skipBinders b
  | .letE _ _ _ b _ => skipBinders b
  | e => e

def headConst? (e : Expr) : Option Name :=
  match (skipBinders e).getAppFn with
  | .const n _ => some n
  | _ => none

def sortNames (ns : Array Name) : Array Name :=
  let arr := ns.qsort fun a b => a.toString < b.toString
  Id.run do
    let mut out : Array Name := #[]
    let mut prev : Option String := none
    for n in arr do
      let s := n.toString
      if prev != some s then
        out := out.push n
        prev := some s
    return out

def namesJson (ns : Array Name) : Json :=
  Json.arr (ns.map fun n => Json.str n.toString)

def kindOf : ConstantInfo → String
  | .axiomInfo _ => "axiom"
  | .defnInfo _ => "def"
  | .thmInfo _ => "theorem"
  | .opaqueInfo _ => "opaque"
  | .quotInfo _ => "quot"
  | .inductInfo _ => "inductive"
  | .ctorInfo _ => "constructor"
  | .recInfo _ => "recursor"

structure SynDecl where
  fullName : Name
  ident : Name
  kind : String
  attrs : Array String
  doc : Option String
  startLine : Option Nat := none
  startColumn : Option Nat := none
  endLine : Option Nat := none
  endColumn : Option Nat := none
  excerpt : Option String := none

inductive Frame where
  | ns (n : Name)
  | sec

def nsOf (frames : Array Frame) : Name :=
  frames.foldl (init := Name.anonymous) fun acc f =>
    match f with
    | .ns n => acc ++ n
    | .sec => acc

partial def firstIdent (stx : Syntax) : Option Name :=
  match stx with
  | .ident _ _ n _ => some n
  | .node _ _ args => args.foldl (fun acc a => acc <|> firstIdent a) none
  | _ => none

partial def idents (stx : Syntax) : Array Name :=
  match stx with
  | .ident _ _ n _ => #[n]
  | .node _ _ args => args.foldl (fun acc a => acc ++ idents a) #[]
  | _ => #[]

partial def findKind (stx : Syntax) (k : Name) : Array Syntax :=
  Id.run do
    let mut out : Array Syntax := #[]
    if stx.getKind == k then
      out := out.push stx
    match stx with
    | .node _ _ args =>
      for a in args do
        out := out ++ findKind a k
    | _ => pure ()
    return out

partial def nestedDecls (stx : Syntax) : Array Syntax :=
  Id.run do
    if stx.getKind == `Lean.Parser.Command.declaration then
      return #[stx]
    match stx with
    | .node _ _ args =>
      let mut out : Array Syntax := #[]
      for a in args do
        out := out ++ nestedDecls a
      return out
    | _ => return #[]

def kindStr (stx : Syntax) : String :=
  stx.getKind.toString

def innerKind (stx : Syntax) : String :=
  Id.run do
    for a in stx.getArgs do
      let k := kindStr a
      if k.startsWith "Lean.Parser.Command." &&
          k != "Lean.Parser.Command.declModifiers" &&
          k != "Lean.Parser.Command.docComment" then
        return k
    return kindStr stx

def dedupStr (xs : Array String) : Array String :=
  Id.run do
    let mut out : Array String := #[]
    for s in xs do
      unless out.contains s do
        out := out.push s
    return out

/-- First identifier-like token in a source slice. Skips `@`, `[`, and spaces,
so both `simp` and `stacks 08YG` yield the attribute name the file wrote. -/
def firstToken (s : String) : String :=
  Id.run do
    let mut out := ""
    let mut started := false
    for c in s.toList do
      let ok := c.isAlphanum || c == '_' || c == '\'' || c == '.'
      if ok then
        started := true
        out := out.push c
      else if started then
        break
    return out

def attrSpanName (input : String) (inst : Syntax) : Option String :=
  match inst.getPos?, inst.getTailPos? with
  | some a, some b =>
    let tok := firstToken (a.extract input b)
    if tok.isEmpty then none else some tok
  | _, _ => none

/-- Attribute names from `@[...]`, read off the source span of each
`attrInstance`. Builtin attributes (`simp`) and Mathlib attributes
(`stacks`, `wikidata`) are both whatever token the file wrote. -/
def attrNames (input : String) (stx : Syntax) : Array String :=
  dedupStr (findKind stx `Lean.Parser.Term.attrInstance |>.filterMap (attrSpanName input))

def stripDoc (s : String) : String :=
  let s := s.trimAscii.toString
  let s := if String.startsWith s "/--" then (String.drop s 3).toString else s
  let s := if String.endsWith s "-/" then (String.take s (s.length - 2)).toString else s
  s.trimAscii.toString

def docOf (stx : Syntax) : Option String :=
  match (findKind stx `Lean.Parser.Command.docComment)[0]? with
  | none => none
  | some d =>
    match d.reprint with
    | some t => some (stripDoc t)
    | none => none

def sliceExcerpt (input : String) (stx : Syntax) : Option String :=
  match stx.getPos?, stx.getTailPos? with
  | some a, some b =>
    let raw := a.extract input b
    if raw.length > 600 then some (raw.take 600).toString else some raw
  | _, _ => none

def spanOf (fmap : FileMap) (stx : Syntax) :
    Option Nat × Option Nat × Option Nat × Option Nat :=
  match stx.getPos?, stx.getTailPos? with
  | some a, some b =>
    let p := fmap.toPosition a
    let q := fmap.toPosition b
    (some p.line, some p.column, some q.line, some q.column)
  | _, _ => (none, none, none, none)

def synOfDecl (ns : Name) (input : String) (fmap : FileMap) (stx : Syntax) : Option SynDecl := do
  let idStx ← (findKind stx `Lean.Parser.Command.declId)[0]?
  let ident ← firstIdent idStx
  let (sl, sc, el, ec) := spanOf fmap stx
  some {
    fullName := ns ++ ident
    ident
    kind := innerKind stx
    attrs := attrNames input stx
    doc := docOf stx
    startLine := sl
    startColumn := sc
    endLine := el
    endColumn := ec
    excerpt := sliceExcerpt input stx
  }

def popFrame (frames : Array Frame) : Array Frame :=
  if frames.isEmpty then frames else frames.pop

def parseSyntax (env : Environment) (input : String) (fileName : String) : IO (Array SynDecl) := do
  let inputCtx := Parser.mkInputContext input fileName
  let (_, ps, msgs0) ← Parser.parseHeader inputCtx
  let pmctx : Parser.ParserModuleContext := { env, options := {} }
  let mut ps := ps
  let mut msgs := msgs0
  let mut cmds : Array Syntax := #[]
  for _ in [0:200000] do
    let (stx, ps', msgs') := Parser.parseCommand inputCtx pmctx ps msgs
    ps := ps'
    msgs := msgs'
    if Parser.isTerminalCommand stx then
      break
    cmds := cmds.push stx
  let fmap := inputCtx.fileMap
  let mut frames : Array Frame := #[]
  let mut out : Array SynDecl := #[]
  for cmd in cmds do
    let k := kindStr cmd
    if k == "Lean.Parser.Command.namespace" then
      match firstIdent cmd with
      | some n => frames := frames.push (.ns n)
      | none => pure ()
    else if k.endsWith ".section" || k == "Lean.Parser.Command.section" then
      frames := frames.push .sec
    else if k == "Lean.Parser.Command.end" || k.endsWith ".end" then
      frames := popFrame frames
    else
      let ns := nsOf frames
      for d in nestedDecls cmd do
        match synOfDecl ns input fmap d with
        | some s => out := out.push s
        | none => pure ()
  return out

def matchSyn (constName : Name) (decls : Array SynDecl) : Option SynDecl :=
  match decls.find? (fun d => d.fullName == constName) with
  | some d => some d
  | none =>
    let shorts := decls.filter fun d => d.ident == constName.getString!.toName ||
      d.ident == constName
    -- last-component match, only when unique in the file
    let last := constName.getString!
    let hits := decls.filter fun d => d.ident.getString! == last || d.fullName.getString! == last
    if hits.size == 1 then hits[0]? else shorts[0]?

def joptN (o : Option Nat) : Json :=
  match o with
  | some n => toJson n
  | none => .null

def joptS (o : Option String) : Json :=
  match o with
  | some s => Json.str s
  | none => .null

def whnfHead? (e : Expr) : MetaM (Option String) := do
  tryCatch
    (do
      let b ← whnf e
      return match b.getAppFn with
        | .const n _ => some n.toString
        | _ => none)
    (fun _ => pure none)

def classSplit (type : Expr) : MetaM (Array String × Array String × Option String) := do
  forallTelescope type fun fvars body => do
    let mut tcs : Array String := #[]
    let mut binders : Array String := #[]
    for fvar in fvars do
      let t ← inferType fvar
      match ← isClass? t with
      | some cls => tcs := tcs.push cls.toString
      | none => binders := binders.push (runSkel t)
    let headW ← whnfHead? body
    return (tcs, binders, headW)

def analyze (info : ConstantInfo) (moduleName : String) (imports : Array String)
    (syn? : Option SynDecl) : MetaM Json := do
  let type := info.type
  let skelType := runSkel type
  let skelConc := runSkel (skipBinders type)
  let head := (headConst? type).map (·.toString)
  let split ← tryCatch (some <$> classSplit type) (fun _ => pure none)
  let (tcs, binders, headW) := split.getD (#[], #[], none)
  let axioms ← tryCatch (collectAxioms info.name) (fun _ => pure (#[] : Array Name))
  let axioms := sortNames axioms
  let typeConsts := sortNames type.getUsedConstants
  let valueConsts :=
    match info.value? (allowOpaque := true) with
    | some v => sortNames v.getUsedConstants
    | none => #[]
  let usesSorry :=
    valueConsts.any (· == ``sorryAx) || axioms.any (· == ``sorryAx)
  let synKind := syn?.map (·.kind)
  let attrs := match syn? with
    | some s => s.attrs
    | none => #[]
  let doc := syn?.bind (·.doc)
  return Json.mkObj [
    ("name", Json.str info.name.toString),
    ("module", Json.str moduleName),
    ("decl_kind", Json.str (kindOf info)),
    ("syntax_kind", joptS synKind),
    ("syntax_matched", toJson syn?.isSome),
    ("attrs", Json.arr (attrs.map Json.str)),
    ("doc", joptS doc),
    ("imports", Json.arr (imports.map Json.str)),
    ("span_start_line", joptN (syn?.bind (·.startLine))),
    ("span_start_column", joptN (syn?.bind (·.startColumn))),
    ("span_end_line", joptN (syn?.bind (·.endLine))),
    ("span_end_column", joptN (syn?.bind (·.endColumn))),
    ("source_excerpt", joptS (syn?.bind (·.excerpt))),
    ("level_params", Json.arr (info.levelParams.toArray.map (fun n => Json.str n.toString))),
    ("conclusion_head", joptS head),
    ("conclusion_head_whnf", joptS headW),
    ("type_skeleton", Json.str skelType),
    ("conclusion_skeleton", Json.str skelConc),
    ("binder_signatures", Json.arr (binders.map Json.str)),
    ("typeclasses", Json.arr (tcs.map Json.str)),
    ("type_constants", namesJson typeConsts),
    ("value_constants", namesJson valueConsts),
    ("axioms", namesJson axioms),
    ("uses_sorry", toJson usesSorry)
  ]

def coreCtx : Core.Context :=
  { fileName := "<lean-ast-index>", fileMap := default }

def runMeta (env : Environment) (x : MetaM Json) : IO Json := do
  let (j, _) ← x.run'.toIO coreCtx { env }
  return j

def constsOfModule (env : Environment) (mod : Name) : IO (Array ConstantInfo × Array String) := do
  let names := env.header.moduleNames
  let mut idx : Option Nat := none
  for i in [0:names.size] do
    if names[i]! == mod then
      idx := some i
  match idx with
  | none =>
    throw <| IO.userError s!"module {mod} is not in the imported environment ({names.size} modules loaded). Fetch its .olean (lake exe cache get) and pass its source root with --src."
  | some i =>
    let data := env.header.moduleData[i]!
    let imports := data.imports.map fun imp => imp.module.toString
    return (data.constants, imports)

def currentConsts (env : Environment) : Array ConstantInfo :=
  env.constants.map₂.foldl (init := #[]) fun acc _ info => acc.push info

def findSource (srcs : Array String) (mod : Name) : IO (Option String) := do
  let rel := mod.toString.replace "." "/" ++ ".lean"
  for root in srcs do
    let p := System.FilePath.mk root / rel
    if ← p.pathExists then
      return some p.toString
  return none

def emitConsts (env : Environment) (moduleName : String) (imports : Array String)
    (infos : Array ConstantInfo) (syn : Array SynDecl) (includeAux : Bool)
    (handle : IO.FS.Handle) : IO Nat := do
  let mut n : Nat := 0
  let mut infos := infos.qsort fun a b => a.name.toString < b.name.toString
  for info in infos do
    if !includeAux && info.name.isInternal then
      continue
    let syn? := matchSyn info.name syn
    let j ← runMeta env (analyze info moduleName imports syn?)
    handle.putStrLn j.compress
    n := n + 1
  return n

def loadSyntax (env : Environment) (path : String) : IO (Array SynDecl) := do
  let input ← IO.FS.readFile path
  parseSyntax env input path

structure Config where
  modules : Array Name := #[]
  elaborate : Array String := #[]
  elaborateModule : Option Name := none
  srcs : Array String := #[]
  out : String := ""
  includeAux : Bool := false

def parseArgs (args : List String) : Except String Config :=
  let rec go (args : List String) (cfg : Config) : Except String Config :=
    match args with
    | [] =>
      if cfg.out == "" then
        throw "missing --out <jsonl>"
      else if cfg.modules.isEmpty && cfg.elaborate.isEmpty then
        throw "pass --module <Name> and/or --elaborate <file.lean>"
      else
        pure cfg
    | "--module" :: m :: rest =>
      go rest { cfg with modules := cfg.modules.push m.toName }
    | "--elaborate" :: f :: rest =>
      go rest { cfg with elaborate := cfg.elaborate.push f }
    | "--module-name" :: m :: rest =>
      go rest { cfg with elaborateModule := some m.toName }
    | "--src" :: s :: rest =>
      go rest { cfg with srcs := cfg.srcs.push s }
    | "--out" :: o :: rest =>
      go rest { cfg with out := o }
    | "--include-aux" :: rest =>
      go rest { cfg with includeAux := true }
    | other :: _ =>
      throw s!"unknown argument {other}"
  go args {}

def elaborateFile (path : String) (modName : Name) : IO Environment := do
  let input ← IO.FS.readFile path
  let opts := Elab.async.set ({} : Options) false
  let opts := maxHeartbeats.set opts 5000000
  match ← Lean.Elab.runFrontend input opts path modName with
  | some env => return env
  | none => throw <| IO.userError s!"elaboration failed: {path}"

end Extract

open Extract

unsafe def main (args : List String) : IO UInt32 := do
  enableInitializersExecution
  initSearchPath (← findSysroot)
  let cfg ← match parseArgs args with
    | .ok c => pure c
    | .error e =>
      IO.eprintln s!"extract: {e}"
      IO.eprintln "usage: extract --out <jsonl> [--module <Name>]... [--src <dir>]... [--elaborate <file.lean>] [--module-name <Name>] [--include-aux]"
      return 2
  let t0 ← IO.monoNanosNow
  IO.FS.withFile cfg.out .write fun handle => do
    -- Elaborated source files (no olean). One environment each.
    for path in cfg.elaborate do
      let modName := cfg.elaborateModule.getD ((System.FilePath.mk path).fileStem.getD "Main" |>.toName)
      let env ← elaborateFile path modName
      let input ← IO.FS.readFile path
      let syn ← parseSyntax env input path
      let imports := env.header.imports.map fun i => i.module.toString
      let n ← emitConsts env modName.toString imports (currentConsts env) syn cfg.includeAux handle
      IO.eprintln s!"extract-done mode=elaborate module={modName} decls={n} file={path}"
    -- Olean modules, one import batch so a shared dependency cone is loaded once.
    if !cfg.modules.isEmpty then
      let imports : Array Import := cfg.modules.map fun m => { module := m }
      let env ← importModules imports {} (loadExts := true) (leakEnv := true)
      for mod in cfg.modules do
        let (infos, imps) ← constsOfModule env mod
        let syn ← match ← findSource cfg.srcs mod with
          | some p => loadSyntax env p
          | none => pure (#[] : Array SynDecl)
        let n ← emitConsts env mod.toString imps infos syn cfg.includeAux handle
        IO.eprintln s!"extract-done mode=olean module={mod} decls={n} syntax={syn.size}"
  let t1 ← IO.monoNanosNow
  let ms := (t1 - t0) / 1000000
  IO.eprintln s!"extract-wall-ms {ms}"
  return 0
