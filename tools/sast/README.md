# XERJ SAST corpora

A database of a source tree built for security review by AI agents: every function with its syntax tree, every
dangerous call, structural risk features, entry points, callers, and current code that resembles what past security
advisories had to fix. An agent looks things up instead of grepping.

The first stack is the **FreeBSD kernel** (`sys/`). Hosted copy, no key needed: <https://freebsd.xerj.org>
(MCP: `https://freebsd.xerj.org/mcp`).

> Everything here is a **candidate for review** from syntactic heuristics. Nothing in it is a confirmed vulnerability.
> Report a real FreeBSD vulnerability privately to secteam@FreeBSD.org, not in a public issue.

## Build the same database

Needs Python 3.11+, `git`, about 5 GB of disk and network access to GitHub and freebsd.org. A first build took under
5 minutes on a 20-core machine.

```sh
python3 tools/sast/sast.py build        # work directory: ~/.xerj-sast/freebsd
```

The source commit, parser versions, every advisory and every patch are pinned, so the output is the same for everyone.
`build` ends by comparing its files with the hashes in `rules/freebsd-expected.json` and says which file differs, if any.

Load it into a node and query it:

```sh
xerj --data-dir ~/.xerj-sast/node --insecure &
python3 tools/sast/sast.py load

python3 tools/sast/query.py next --class use-after-free --subsystem kern
python3 tools/sast/query.py func sys_ptrace
python3 tools/sast/query.py ast kern_execve
python3 tools/sast/query.py sinks --callee copyin --subsystem netinet
python3 tools/sast/query.py bug SA-26:103
```

`XERJ_URL` selects another node. `load` replaces the six `fbsd-*` indices and touches nothing else.

## What is in it

| Index | One record per |
|---|---|
| `fbsd-func` | function: code, calls, dangerous calls, features, entry kind, reachability |
| `fbsd-sink` | dangerous call site |
| `fbsd-ast` | function: syntax tree as an S-expression |
| `fbsd-advisory` | FreeBSD security advisory |
| `fbsd-vuln` | function changed by an advisory's fix, before and after |
| `fbsd-lookalike` | current function that resembles a function before its fix |

## Rules are data

- `rules/freebsd.json`: the dangerous functions (class, why it is dangerous, safer alternative), risk features with
  their measured precision, and entry points. `ast_test.py --src <checkout>` checks that each function exists.
- `rules/freebsd-bug-classes.json`: the wording that decides an advisory's bug class.
- `rules/freebsd-advisories.lock.json`: every advisory with its hash and the commit or patch that fixed it.
- `rules/freebsd-expected.json`: hashes of the published database.

To change a rule, edit the file, run `sast.py build`, review the difference, then run `sast.py accept`.
To pick up new advisories, run `adv_build.py --update`. To move to newer source, change `source.commit`.

**Adding a stack** (another kernel, a C library, a daemon): write `rules/<stack>.json` with its repository, commit and
dangerous functions, then `sast.py build --stack <stack>`. The extraction engine is stack-neutral for C. The advisory
tools read FreeBSD's advisory format, so another project's advisories need their own reader.

## Limits

Measured on FreeBSD `5c05399be`, 2026-12-21: 157,194 functions, 106,973 dangerous call sites, 760 advisories, 1,211
changed functions or hunks from the 308 advisories that touch `sys/`, and 394 look-alike pairs over 316 functions.

- **The matcher misses a lot.** For fixes that touched two or more functions, one function's old code finds another
  function of the same fix in the top 15 for 51% of 593 queries (top 1: 26%). A function that is absent from the queue
  has not been cleared. Fixes that changed more than 100 functions (only SA-18:03) are not matched.
- **Feature precision varies from nearly always useful to mostly noise.** `rules/freebsd.json` records, per feature, how
  many sampled hits an AI agent judged worth review. The samples are small and some were used for tuning, so read them
  as optimistic. `malloc_mul_unchecked`, for one, was worth review in 1 of 30.
- **Bug classes come from keyword rules.** In the last hand-check of 30 kernel advisories 6 were wrong; expect 20 to 30%
  on the rest. Read the advisory text before relying on the class.
- **No types, macro expansion, aliasing or cross-function data flow.** Calls through function pointers are not followed.
  Callers and reachability go by name, so they over-approximate.
- 2,012 functions contain a syntax error node and may lack some calls; 16 expected functions were lost, `ipfioctl` among them.
- `sys/` only. Userland advisories are searchable but have no function records.

## Hosted site

The page draws the source as a graph: subsystems hold files, files hold functions, and yellow marks code that resembles
a past bug, or the dangerous call or risk pattern you pick. Click a function for its call graph, code, syntax tree and
the fix it resembles. `site/public/map.js` is the canvas map, `app.js` the interface, `core.js` the lookups that the
Worker shares.

`site/` turns the database into static compressed lookup files plus a small Worker. It fits the Cloudflare Workers free
plan: fewer than 20,000 files, and the web page reads the files directly, so only `/api/*` and `/mcp` count as Worker
requests.

```sh
python3 tools/sast/sast.py site
cd tools/sast/site && wrangler deploy     # set your own hostname in wrangler.toml first
```

## Tests

```sh
~/.xerj-sast/freebsd/venv/bin/python tools/sast/ast_test.py    # parser, features, dangerous calls
~/.xerj-sast/freebsd/venv/bin/python tools/sast/adv_test.py    # advisory parsing across eras
python3 tools/sast/site/test_site.py                           # site, API and MCP on a fixture; needs wrangler
```

FreeBSD source and advisories belong to their authors and keep their own licences; none of that text is in this
directory. Not affiliated with the FreeBSD Project.
