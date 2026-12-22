# Label packs

A label pack teaches `xerj autoindex` what matters in a codebase. While a folder is being indexed, each function record
gets labels: which calls are dangerous and why, how the function can be reached, which risk patterns it shows, and which
past bug it resembles. Search, the console and AI agents then read the labels instead of working them out again.

```sh
xerj autoindex freebsd-src --label-pack auto             # pick packs from what is in the tree
xerj autoindex freebsd-src --label-pack freebsd-kernel   # or name one
xerj autoindex app --label-pack ./our-rules.json         # or bring your own
xerj hub labels list                                     # what there is
```

Nothing is labelled without the option. `auto` may download packs from the Corpus Hub: only the pack is fetched, and
nothing about your code is sent. A download is checked against a hash inside the XERJ binary. `builtin` works like
`auto` without a network, using the rules in the binary, which know no past bugs.

A label is a reason to look, not a finding.

## Layers

A pack is a stack of layers. `freebsd-kernel` extends `c-kernel`, which extends `c`:

| Layer | Knows | Example |
|---|---|---|
| language | the language and its standard library | `strcpy` never checks the destination size |
| domain | a kind of program | a kernel must not trust a user pointer |
| product | one codebase | `copyin` moves user memory in FreeBSD |

A layer adds to its parents. An entry with the same key replaces the parent's; `null` (or `drop_calls`) removes it.
Several parents are applied left to right, each layer once; a cycle is an error. Each label records the layer it came from.

## Labels

A label is a path in one vocabulary shared by every language, most general part first: `memory.copy.from-user`,
`injection.command`, `lifetime.free`. A record stores the label and all its ancestors, so a search for `memory` finds
everything below it, whatever the language.

Roots: `memory`, `lifetime`, `concurrency`, `injection`, `deserialization`, `crypto`, `privilege`, `input`,
`filesystem`, `network`, `disclosure`, `failure`.

## What a record gets

| Field | Holds |
|---|---|
| `labels` | every label of the function, with ancestors |
| `risk_calls` | dangerous calls: `line`, `callee`, `class`, `label`, `layer` it came from, `safer` alternative |
| `risk_why` | `class: why it is dangerous` for each class above |
| `risk_patterns`, `risk_pattern_at` | risky constructs found in the syntax tree, and their lines (C) |
| `entry` | how the function is entered from outside, for example `syscall` or `ioctl` (C) |
| `reach`, `reach_via` | the kinds of entry that lead to it, and through which caller (C) |
| `resembles` | past bugs it looks like: `advisory`, `advisory_title`, `url`, `bug_class`, `function`, `path`, `score`, `missing_guards`, `diff` (needs a downloaded pack) |
| `label_pack` | `slug@version`; the version is `builtin` or `local` when nothing was downloaded |

```sh
curl localhost:9200/ax-*/_search -H 'content-type: application/json' -d '{
  "query": { "bool": { "filter": [ { "term": { "labels": "memory.copy" } }, { "term": { "reach": "syscall" } } ] } } }'
```

Keep label conditions in `bool.filter`, as above. On a large index a bare `term` query can take many times longer.

## Several packs in one tree

Each pack applies to a folder and to the languages it names. A file gets the most deeply rooted pack that covers its
language; ties go to the pack with more layers. So one repository can use `freebsd-kernel` under `sys/`, `openssl` under
`crypto/openssl/` and `python` for its scripts.

`auto` finds a product by its marker files at any depth, then falls back to the language layer.

Index the top folder of a source tree, not a folder inside it. Started on `freebsd-src/sys`, `auto` does not recognise
FreeBSD and uses the general C layer. Naming `freebsd-kernel` there works, but reports more resemblances than the same
code indexed from the top (596 against 190 on `kern`, `netinet` and `sys`).

## Layer file

```json
{
  "format": "xerj-label-pack/1",
  "slug": "freebsd-kernel",
  "title": "FreeBSD kernel",
  "extends": ["c-kernel"],
  "languages": ["c"],
  "detect": [ { "all": ["sys/kern/kern_exec.c", "sys/sys/param.h"], "root": "sys" } ],
  "exclude": ["sys/contrib/tool"],
  "classes": {
    "user-copyin": { "label": "memory.copy.from-user", "cwe": ["CWE-787"], "why": "The caller controls the length." }
  },
  "calls": [
    { "name": "copyin", "class": "user-copyin", "safe_alternative": "check the length first" },
    { "name": "run", "qualifier": ["subprocess"], "languages": ["python"], "class": "command-execution" },
    { "pattern": "^mac_\\w+_check_\\w+$", "class": "priv-check" }
  ],
  "drop_calls": ["bcopy"],
  "analysis": { "engine": {}, "parser": {}, "features": {}, "entry_points": {}, "source": {} }
}
```

- `languages`: a layer's own list replaces its parent's.
- `detect`: one or more ways to recognise the product. `all`: paths relative to its top folder; all must exist. `root`:
  the folder below it the pack covers.
- `exclude`: folders the pack leaves to the next one, such as bundled tools.
- `calls[].name` is the bare callee. `qualifier` lists what must stand before it on the call's line, for names that are
  harmless elsewhere; `.`, `::`, `->` and `?.` all separate. `bare: true` is the opposite: only without a qualifier, as
  in `eval(...)` but not `model.eval()`. An import alias is not followed.
- `calls[].pattern` is a regular expression, used when no name matches.
- `analysis` drives the structural C analysis. Objects merge key by key; any other value replaces the parent's.
- Unknown keys are an error.

## Pack file

`<slug>-<version>.xlp` is zstd-compressed JSON: `{format, slug, version, layers: [every layer, parents first], bugs,
advisories, provenance}`. A pack holds its whole stack, so it does not change when a parent does.

```sh
xerj hub labels check our-rules.json                               # is it valid?
xerj hub labels pack our-rules.json --version 1 --out dist         # one file to share
xerj autoindex app --label-pack dist/our-rules-1.xlp
```

`xerj hub labels build freebsd-kernel` makes the FreeBSD pack, past bugs included, from FreeBSD's source history and
advisories. `xerj hub labels analyze` writes the raw C analysis as NDJSON.

## Limits

- Labels come from names and syntax: no types, macros, aliases or data flow. Calls through function pointers are not
  followed. A function without labels has not been cleared.
- Reach, risk patterns and past bugs are worked out for C only. Other languages get dangerous calls.
- Past bugs exist for the FreeBSD kernel only. One in two known sibling bugs is missed by the matcher: for fixes that
  changed two or more functions, one function's old code finds another of the same fix in the first 15 results for 51%
  of 593 queries.
- Reach, resemblance and the packs `auto` picks depend on the whole tree, but a re-run writes only changed files. Run
  with `--fresh` after a large change to update them everywhere.
- `--label-pack` cannot be combined with `--watch` yet, and an existing index keeps the option it was built with.
