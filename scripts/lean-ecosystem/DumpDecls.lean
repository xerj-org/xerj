/-
Dump user-facing declarations from an elaborated Lean environment.

`has_sorry` is true only when `collectAxioms` reports `sorryAx`. This file
does not scan proof source. The kernel stores `lemma` and `theorem` as the
same object, and `class` as a structure, so the surface keyword is the token
on the source line at the declaration range the environment recorded.
`projectPrefixes` is rewritten by extract.py before `lake env lean` runs.
-/
import Lean
-- BEGIN GENERATED IMPORTS
import PFR
import PFRPalomar.Challenge
import PFRPalomar.Solution
-- END GENERATED IMPORTS

open Lean Meta

def projectPrefixes : Array String := #["PFR", "PFRPalomar"]

def outPath : System.FilePath := "decls-olean.jsonl"

def startsWithPrefix (mod : Name) : Bool :=
  let s := mod.toString
  projectPrefixes.any fun p => s == p || s.startsWith (p ++ ".")

def moduleFile (mod : Name) : String :=
  let parts := mod.components.map (·.toString)
  String.intercalate "/" parts ++ ".lean"

def jsonEscape (s : String) : String := Id.run do
  let mut out := ""
  for c in s.toList do
    if c == '\"' then out := out ++ "\\\""
    else if c == '\\' then out := out ++ "\\\\"
    else if c == '\n' then out := out ++ "\\n"
    else if c == '\r' then out := out ++ "\\r"
    else if c == '\t' then out := out ++ "\\t"
    else if c.val < 0x20 then pure ()
    else out := out.push c
  return out

def truncateText (s : String) (n : Nat) : String × Bool :=
  let cs := s.toList
  if cs.length <= n then (s, false) else (String.ofList (cs.take n) ++ "…", true)

def keywordOnLine (line : String) : Option String := Id.run do
  let kws := ["theorem", "lemma", "def", "abbrev", "structure", "class", "inductive",
              "instance", "axiom", "opaque", "example"]
  let chars := line.toList.toArray
  let isCont (c : Char) : Bool := c.isAlphanum || c == '_' || c == '\''
  let mut i : Nat := 0
  let mut best : Option String := none
  while i < chars.size do
    let mut hit : Option String := none
    for kw in kws do
      let ks := kw.toList.toArray
      if i + ks.size <= chars.size then
        let mut ok := true
        for j in [:ks.size] do
          if chars[i + j]! != ks[j]! then
            ok := false
        if ok then
          let prevOk := i == 0 || !isCont chars[i - 1]!
          let after := i + ks.size
          let nextOk := after == chars.size || !isCont chars[after]!
          if prevOk && nextOk then
            hit := some kw
    match hit with
    | some kw =>
      best := some kw
      i := i + kw.length
    | none =>
      i := i + 1
  return best

def kernelKind (env : Environment) (n : Name) (ci : ConstantInfo) : Option String :=
  match ci with
  | .thmInfo _ => some "theorem"
  | .defnInfo info =>
      match info.hints with
      | .abbrev => some "abbrev"
      | _ => some "def"
  | .inductInfo _ =>
      if isClass env n then some "class"
      else if isStructure env n then some "structure"
      else some "inductive"
  | _ => none

def surfaceKind (fallback : String) (line : Option String) : Option String :=
  match line with
  | none => some fallback
  | some text =>
      match keywordOnLine text with
      | some "instance" => none
      | some "axiom" => none
      | some "opaque" => none
      | some "example" => none
      | some kw => some kw
      | none => some fallback

def dump : MetaM Unit := do
  let env ← getEnv
  let mut handle ← IO.FS.Handle.mk outPath IO.FS.Mode.write
  let mut count : Nat := 0
  for idx in [:env.header.moduleData.size] do
    let mod := env.header.moduleNames[idx]!
    unless startsWithPrefix mod do
      continue
    let data := env.header.moduleData[idx]!
    let nConsts := min data.constNames.size data.constants.size
    let path := moduleFile mod
    let fileText ← IO.FS.readFile path |>.toBaseIO
    let lines : Option (Array String) :=
      match fileText with
      | .ok t => some (t.splitOn "\n" |>.toArray)
      | .error _ => none
    for j in [:nConsts] do
      let n := data.constNames[j]!
      let ci := data.constants[j]!
      if n.isInternal || n.isInternalDetail then
        continue
      let some k0 := kernelKind env n ci | continue
      let ranges ← findDeclarationRanges? n
      let lineNo : Nat :=
        match ranges with
        | some r => r.selectionRange.pos.line
        | none => 0
      let srcLine : Option String := do
        let ls ← lines
        if lineNo == 0 || lineNo > ls.size then none else some ls[lineNo - 1]!
      let some kind := surfaceKind k0 srcLine | continue
      let axs ← collectAxioms n
      let hasSorry := axs.any fun a => a == ``sorryAx || a.toString == "sorryAx"
      let ty ← withOptions (fun o => o.set `pp.unicode.fun true) do
        ppExpr ci.type
      let (sig, sigCut) := truncateText (ty.pretty 120) 800
      let doc? ← findDocString? env n
      let (doc, _) := truncateText (doc?.getD "") 2000
      let obj :=
        "{\"name\":\"" ++ jsonEscape n.toString ++
        "\",\"kind\":\"" ++ kind ++
        "\",\"module\":\"" ++ jsonEscape mod.toString ++
        "\",\"file_path\":\"" ++ jsonEscape path ++
        "\",\"line\":" ++ toString lineNo ++
        ",\"docstring\":\"" ++ jsonEscape doc ++
        "\",\"signature\":\"" ++ jsonEscape sig ++
        "\",\"signature_truncated\":" ++ (if sigCut then "true" else "false") ++
        ",\"has_sorry\":" ++ (if hasSorry then "true" else "false") ++
        ",\"extraction_method\":\"olean\"}"
      handle.putStrLn obj
      count := count + 1
  IO.eprintln s!"olean_decls {count}"

run_meta dump
