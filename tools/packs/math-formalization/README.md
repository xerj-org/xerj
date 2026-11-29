# math-formalization

One concept per theorem, topic, or conjecture. Each record carries the
literature names the sources wrote, the Lean declaration names, and a
`formalization_status`:

| status | when |
|---|---|
| `formalized` | a Mathlib list gives a `decl` / `decls` name, a topic list gives a Lean name, or formal-conjectures says `formal_proof using lean4` or `formal_proof using formal_conjectures` |
| `partly` | the only Lean proof attribute is `conditional formal_proof` |
| `statement-only` | a Mathlib `statement` name with no decl, or a formal-conjectures theorem with no Lean `formal_proof` |
| `missing` | the list names it and none of the above applies |

An external URL does not change the status. Comments are stored and are not a status. The rules are also on the map at `landing/math/index.html`.

A GitHub URL in an upstream record that points at a branch name is kept in this pack. The copy published at `landing/math/data.json` rewrites that URL to the repository plus the ref as text. The site lint refuses a `blob/<branch>` link, because a branch can disappear.

The records are generated. Edit the pins in `scripts/math-corpus/refresh.py` and run:

```sh
python3 scripts/math-corpus/refresh.py
```

That rewrites `records/entries.jsonl`, `landing/math/data.json`, and `landing/math/index.html`.

## Ask "is X in Lean, under what name?"

Offline, no node:

```sh
python3 scripts/math-corpus/lookup.py "Pythagorean theorem"
```

The field to read is `formalization_status`. Proved declaration names are `proved_declarations`. Statement names are `statement_declarations`. `lean_declarations` is the union, and it is what this recipe puts in `defs`, so after a build and an index:

```sh
xerj corpus build math-formalization --recipe tools/packs/math-formalization/recipe.toml
xerj corpus add math-formalization --from ~/.xerj-code/builds/math-formalization/pack/math-formalization
xerj corpus index math-formalization
xerj code math-formalization --def irrational_sqrt_two
```

`xerj corpus build` was not run for the page. The page and `lookup.py` read the jsonl / `data.json` directly. There is no separate MCP tool: `xerj_search` and `xerj code` answer once the pack is indexed on a node, and `https://xerj.org/math/data.json` is the same document without a node.

## Licence

Apache-2.0 for the pack, because the Mathlib lists and formal-conjectures are Apache-2.0. MSC codes and Wikipedia titles come from 1000-plus (Unlicense) and the entry evidence names that file. Commits are recorded in `landing/math/data.json`.
