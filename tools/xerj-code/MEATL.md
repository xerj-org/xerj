# MEATL — Minimal Evaluable Autonomous Token Language

A compact notation for messages **no human reads**: agent-to-tool queries,
agent-to-agent handoffs, and structured findings. An agent pays for every
token a tool returns and for every token it writes. MEATL makes those
messages short without making them ambiguous.

**Evaluable is the load-bearing word.** Terse output that a program cannot
check is not a saving. Every MEATL line has a grammar, and the grammar is
code: `xerj_common::xccode::render::meatl_check` (in
`engine/crates/xerj-common/src/xccode/render.rs`). Every line XERJ prints is
built in that file and tested against that function, so this page and the
binary cannot drift apart.

## Where XERJ speaks it

| Surface | How to ask | Lines |
|---|---|---|
| `xerj code <corpus> "<q>"` | `--meatl` | `@mode`, `@weak`, `@ok`, `@no` |
| `xerj search "<q>"` | `--meatl`, `--meatl-passage` | `@weak`, `@ok`, `@no` |
| `xerj def <symbol>` | `--meatl`, `--meatl-passage` | `@weak`, `@ok`, `@no` |
| MCP `xerj_search`, `xerj_def` | `format: "meatl"`, `format: "meatl_passage"` | `@weak`, `@ok`, `@no`, `@mode` |
| MCP `xerj_code_search` | `format: "meatl"` | `@mode`, `@weak`, `@ok`, `@no` |

The default output of every surface above is still text for a reader. MEATL
is opt-in.

## Where it applies

| Message | Use MEATL? |
|---|---|
| Agent → retrieval tool, tool → agent | **Yes** |
| Agent → agent handoff | **Yes** |
| Structured findings a program consumes | **Yes** |
| Commit messages, PR bodies, code comments | **No**: people read these |
| Any text shown to the user | **No** |

**Never compress user-facing prose.** If a person has to reread a summary or
ask what a token meant, the time lost is more than the tokens saved.

## Grammar

One statement per line. A line is a verb, then fields separated by exactly
one space. A field is `key=value` or a bare flag. An unknown verb, key or
flag is an error, not a warning.

```
<line>   := "@mode " <text>
          | "@" <verb> { " " <field> }
<verb>   := need | ok | no | weak | edit | fail | done
<field>  := <key> "=" <value> | <flag>
<flag>   := weak | archived
<value>  := <bare> | '"' <quoted> '"'
<bare>   := one or more characters, none of: space, tab, newline, '"', '\', '='
<quoted> := any characters, with  \"  \\  \n  \t  as the only escapes
```

A key appears at most once on a line. Field order is free; XERJ writes the
order shown in the tables below.

`@mode` is the one line whose remainder is free text: a note on how the
answer was produced (which retrieval arms ran, why a page is empty).

### Verbs

| Verb | Meaning | Required | Optional |
|---|---|---|---|
| `@need` | request retrieval | `q` | `k`, `corpus`, `lang` |
| `@ok` | found supporting evidence | `f` | `score` or `rrf`, `kind`, `why`, `more`, `p`, flags |
| `@no` | searched, found nothing usable | `q` | `why` |
| `@weak` | the answer may be wrong, for the stated reason | `why` | `fix` |
| `@edit` | a change was made | `f` | `why` |
| `@fail` | an attempt failed | `e` | `f`, `why` |
| `@done` | task complete | none | `f`, `why` |
| `@mode` | note on how the answer was produced | free text | |

### Keys

| Key | Value |
|---|---|
| `q` | query string, always quoted |
| `k` | max results (integer) |
| `corpus` | corpus name |
| `lang` | language filter |
| `f` | `path:line` or `path:start-end`: **provenance, required for evidence**. A page, a notebook cell or a data row is quoted: `f="guide.pdf page 3"` |
| `e` | error slug, kebab-case |
| `why` | short reason. On a `xerj code` hit: the licence of the hit's repository |
| `score` | BM25 score, two decimals |
| `rrf` | fused-rank score, four decimals (hybrid retrieval) |
| `kind` | symbol kind: `function`, `struct`, `class`, ... |
| `more` | other matched lines of the same file, comma separated: `more=:93,:131` |
| `fix` | the command that repairs what `@weak` reports, quoted |
| `p` | the short passage, always quoted. Present only in the passage variant |

### Flags

| Flag | Meaning |
|---|---|
| `weak` | this hit scores well below the best one, or the whole page is weak |
| `archived` | the path looks like a backup or archived copy |

## The passage variant

A locator line tells an agent where to look. It then has to read the file,
which is a second call and usually more tokens than the passage. The passage
variant puts the first lines of the match on the same line, in `p`:

```
@ok f=src/indexer/log_merge_policy.rs:20 kind=struct more=:131,:214 p="#[derive(Debug, Clone)]\npub struct LogMergePolicy"
```

`xerj search --meatl-passage`, `xerj def --meatl-passage` and
`format: "meatl_passage"` print it. `p` is cut at 320 characters by default
(`--full N` / `full: N` changes that), back to a whole line when that keeps at
least half of them.

## Examples

What XERJ prints:

```
@mode hybrid RRF(k=60) — BM25 over 9 index(es), vector over 3 of 9
@weak why=corpus-may-not-cover
@ok f=tantivy/src/reader.rs:30 score=12.35 why=Apache-2.0/MIT
@ok f=elasticsearch/server/src/main/Node.java:80 score=9.01 why=AGPL
@ok f=scann/tune.md:10 rrf=0.0328 weak
@ok f=src/indexer/log_merge_policy.rs:20 kind=struct more=:131,:214
@ok f=src/indexer/mod.rs:50 kind=type p="pub type DefaultMergePolicy = LogMergePolicy;"
@weak why=index-stale fix="xerj autoindex /repo --prefix tv"
@no q="io_uring submission queue" why=no-match-in-corpus
@no q="LogMergePolicy" why=no-index-under-prefix
```

What an agent writes:

```
@need q="graceful shutdown broadcast channel" k=3 corpus=async-rust
@ok f=tokio/src/sync/broadcast.rs:412-448 why=cancel-safe-recv score=0.81
@edit f=src/server.rs:88 why=adopt-broadcast-shutdown
@fail e=type-mismatch f=src/server.rs:91 why=recv-returns-result
@done f=src/server.rs why=shutdown-path-tested
```

## The `@no` verb matters most

An agent that finds nothing must say so. Without `@no`, a retrieval that
failed looks the same as a retrieval that was never tried, and the next agent
in the chain runs the same dead query again. `@no` is the line that stops the
loop.

## Validating

The grammar above is `meatl_check(line) -> Result<(), String>`. The error
names what is wrong (`unknown key 'colour'`, `@ok requires 'f'`). Tests in the
same file run every line shape XERJ ships, and every example on this page,
through it:

```sh
cd engine && cargo test -p xerj-common meatl
```

Wire the same check into any pipeline that consumes MEATL. An unchecked terse
format turns into a dialect.

## What MEATL does not do

It does not compress *reasoning*. An agent that shortens its thinking to save
tokens reasons worse, and the failed task costs more than the tokens saved.
MEATL compresses the **report**, never the work.
