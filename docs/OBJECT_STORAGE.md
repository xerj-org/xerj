# Object storage

XERJ meets object storage in two independent places, and conflating them is the
mistake this page exists to prevent:

- **As a SOURCE of documents** — `xerj autoindex s3://bucket/prefix`, shipped.
  Part 1, "Indexing object storage".
- **As a HOME for the index itself** — segments living in a bucket, wired as of
  issue #965: one immutable bundle object per segment plus a `snapshot.json`
  catalogue, single writer per index (a second writer is detected by a
  conditional catalogue PUT and refused). The WAL stays local. Part 2,
  "Object storage".

---

# Part 1 — Indexing object storage

`xerj autoindex` takes a bucket where it used to take a folder:

```sh
xerj autoindex s3://acme-docs/handbook
```

Everything after that is the discovery pipeline you already know — format
sniffing, the code and document extractors, the plan, the resume journal, the
incremental reconcile. The bucket is a *source*, not a different product.

- [What it needs](#what-it-needs)
- [What change detection uses](#what-change-detection-uses)
- [What it costs, in requests](#what-it-costs-in-requests)
- [Where the bytes go](#where-the-bytes-go)
- [Which keys are skipped](#which-keys-are-skipped)
- [Deletions](#deletions)
- [What is not implemented](#what-is-not-implemented)
- [Measured runs](#measured-runs)

---

## What it needs

**Credentials** come from the environment and from nowhere else:
`AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`, plus `AWS_SESSION_TOKEN` for
temporary credentials. **Profile files (`AWS_PROFILE`, `~/.aws/credentials`),
instance metadata (IMDS) and SSO are not read** — `aws-config` is deliberately
not a dependency of this crate, for two reasons: a chain that reaches the
network has failure modes an indexing run should not inherit (IMDS on a machine
that is not an EC2 instance hangs until its timeout), and taking it re-enables
the SDK's default HTTPS client, which pulls in the `aws-lc-rs` C/assembly crypto
backend that XERJ's cross-compile matrix excludes. `xerj-storage`'s index-side
client takes the same position. If your keys live in a profile, export them for
the run:

```sh
env AWS_ACCESS_KEY_ID=… AWS_SECRET_ACCESS_KEY=… xerj autoindex s3://acme-docs/handbook
```

Credentials are never taken from the URL — a URL of the form
`s3://key:secret@bucket/p` is refused by name, because that shape puts a
credential in every request line and every log that records one.

**An endpoint** is needed for anything that is not Amazon S3:

```sh
# MinIO, Ceph, SeaweedFS, localstack …
xerj autoindex s3://mybucket/docs --endpoint-url http://127.0.0.1:9000

# Cloudflare R2 — the account host has no default, so it is required
xerj autoindex r2://mybucket/docs \
  --endpoint-url https://<account-id>.r2.cloudflarestorage.com
```

`--endpoint-url` falls back to `AWS_ENDPOINT_URL_S3`, then `AWS_ENDPOINT_URL`,
which is the precedence the AWS CLI uses. When an endpoint is given, the bucket
is addressed in the path (`/bucket/key`) rather than as a subdomain, because
virtual-host addressing on a private store needs DNS nobody set up.

Passing `--endpoint-url` with a *folder* is an error rather than a no-op. A flag
that is accepted and ignored is the failure shape this project refuses on
purpose.

**The prefix is a folder.** `s3://b/docs` lists `docs/` and *not* `docs-old/`,
even though plain S3 prefix matching is a string prefix. The effective prefix is
printed at the start of the run so the choice is visible.

**Errors name the fix.** Missing credentials, a missing bucket, access denied, a
bad signature and an unreachable endpoint each produce a different message
naming the thing to change — and none of them echoes a credential.

## What change detection uses

The **ETag plus the size**, treated as an opaque token.

```
etag:"9bb58f26192e4ba00f01e2e7b136bbd8"|size:11
etag:"ab484de63d3380a7a74265e4771c85fd-2"|size:16777216      ← multipart, used as-is
```

This is the decision that makes an incremental run cheap. The alternative —
downloading every object on every run to hash it — is the cost this feature
exists to remove.

What is deliberately *not* assumed:

- **An ETag is not an MD5.** A multipart upload's ETag is a digest of digests
  with a `-N` part-count suffix, and server-side encryption changes it again.
  XERJ never compares an ETag to a locally computed checksum; it only asks
  whether the string changed.
- **A `-N` ETag is not second-class.** It is stored verbatim and compared
  verbatim.
- **No ETag at all** (a store that omits it) falls back to last-modified plus
  size, and the run says how many objects that applied to — that pair can miss a
  same-size rewrite inside the timestamp's resolution.
- **Neither** available means the object is fetched every run. Correct and
  expensive beats cheap and wrong.

The token is recorded per object in `<state-dir>/object-source.json`, beside the
resume journal:

```json
{
  "version": 1,
  "source": "s3://acme-docs/handbook/",
  "last_run": {
    "finished": "2026-09-19T10:04:11.899Z",
    "objects_listed": 6,
    "objects_admitted": 5,
    "objects_downloaded": 0,
    "bytes_downloaded": 0,
    "objects_unchanged_not_downloaded": 5,
    "objects_removed_locally": 0,
    "list_requests_class_a": 1,
    "get_requests_class_b": 0,
    "transfer_ms": 1
  },
  "objects": {
    "intro.md": {
      "change_token": "etag:\"9bb58f26…\"|size:842",
      "size": 842,
      "etag": "\"9bb58f26…\"",
      "last_modified": "2026-09-19T10:00:00Z",
      "fetched": "2026-09-19T10:04:11.771Z"
    }
  }
}
```

It is a transfer cache, not an index record: losing it costs a re-download and
nothing else, which is why it is a sidecar rather than a journal entry.

`last_run` beside it records what the most recent materialisation cost — the two
request counts, what was downloaded, what was skipped as unchanged — so "what did
this run charge me" is answerable after the terminal has scrolled, and on the
unchanged re-run path where no fresh run document is written.

A second condition has to hold as well as the token matching: the mirrored file
must be present at the size the store reports. That is what makes a run killed
half-way through heal itself instead of indexing a truncated file.

## What it costs, in requests

Object stores bill per request, and the two classes are priced very differently.
On Cloudflare R2's free tier: **1,000,000 class-A operations a month**
(LIST/PUT/COPY — the scarce ones) and **10,000,000 class-B** (GET/HEAD), with
egress free.

**An autoindex run over a bucket performs no writes at all.** No PutObject, no
CopyObject, no multipart upload, no bucket creation. Its only class-A cost is
listing:

```
class-A per run = ceil(objects_under_the_prefix / 1000)
class-B per run = one GET per object whose ETag or size changed
```

Both lines assume every request succeeds first time. **The printed counts are
wire attempts, not logical calls**: the client's own retry loop charges the
counter before each attempt, so a LIST that the store throttles twice before
answering is reported as three requests, which is what the store bills. The
AWS SDK's own retry layer is switched off for exactly this reason — an
SDK-internal retry is invisible to a counter wrapped around the call, and the
undercount would be worst precisely when throttling makes the number matter. A
run that hits throttling also prints how many of its requests were retries.

**A failed run is not free, and is not paid for twice.** If a download fails
(anything other than "the object is gone", which is a normal LIST/GET race), the
run aborts rather than presenting the object as deleted. Every object whose
bytes had already landed is recorded in the manifest before the error is
returned — and during a long transfer the manifest is checkpointed every ten
seconds — so the re-run pays one GET per object it had *not* already fetched,
not N again. Its LIST cost is paid again in full: a resumed run re-lists, so
`ceil(objects / 1000)` class-A requests are spent every time. The partial
manifest records the run as `aborted`, with what it spent.
The number that empties a free tier is never a single run — it is a schedule. At
1,000,000 class-A a month you have about **23 operations a minute for the whole
account**:

| Objects under the prefix | LIST per run | Daily | Hourly | Every 5 min | Every minute |
| --- | --- | --- | --- | --- | --- |
| 1,000 | 1 | 30 (0.003%) | 720 (0.07%) | 8,640 (0.9%) | 43,200 (4.3%) |
| 10,000 | 10 | 300 (0.03%) | 7,200 (0.7%) | 86,400 (8.6%) | 432,000 (43%) |
| 100,000 | 100 | 3,000 (0.3%) | 72,000 (7.2%) | 864,000 (86%) | **4,320,000 (432%)** |
| 1,000,000 | 1,000 | 30,000 (3%) | 720,000 (72%) | **8,640,000 (864%)** | **43,200,000 (4,320%)** |

Percentages are of one month's free class-A allowance, and they are for **this
prefix alone** — the same allowance covers everything else the account does.

So: a daily or hourly re-index of a normal corpus is free-tier work. A
minute-interval watcher over a six-figure bucket is not, and no default in XERJ
creates one. `xerj autoindex` is a one-shot command; it does not poll, it does
not run a watcher, and it has no background listing loop. If you put it in cron,
the interval is the cost.

Every object-store run prints both halves of this so you do not have to compute
it:

```
autoindex: object store requests this run: 2 LIST (class A) + 1200 GET (class B), 0 MB transferred
autoindex: re-running this at the same size costs 2 class-A request(s) each time:
  60/month daily (0.0%), 1440/month hourly (0.1%), 17280/month every 5 minutes (1.7%)
  of a 1,000,000/month free allowance
```

Those lines are emitted on the warning channel, not the chatty one, so `--quiet`
does not hide them. The same numbers are in the run document under
`object_source` (`list_requests_class_a`, `get_requests_class_b`,
`objects_unchanged_not_downloaded`, …), so a run can be priced after the fact.

Three more things that keep the count down:

- **1,000 keys per LIST page**, the protocol maximum. Asking for fewer would
  multiply the class-A cost of every run.
- **Skipped keys cost nothing.** `node_modules/`, `.git/`, dotfiles and unsafe
  keys are filtered from the listing, so they are never fetched.
- **`--dry-run` never downloads.** It lists, prices the transfer and stops. Once
  the mirror is current there is nothing to transfer, so a dry run then gives the
  full discovery-plan projection for the cost of the listing alone.

A single run will refuse to list past 10,000 pages (10 million keys) and tell you
to narrow the prefix. That is 1% of a monthly allowance in one command, which is
the point at which an operator should be asked rather than billed.

## Where the bytes go

Objects are streamed into a **local mirror** under the state directory:

```
<state-dir>/object-cache/<bucket>-<prefix>/…
```

and the ordinary walk runs over that mirror. The consequences, plainly:

- **Extraction sees exactly the bytes it sees for a folder.** Nothing about
  sniffing, the tree-sitter extractors, PDF/DOCX/SQLite handling or the
  content-identity contract changed.
- **You need local disk for the prefix you index.** `--state-dir` moves the
  mirror; the path is printed on every run, with the byte count before the
  transfer starts.
- **Nothing is held in memory.** Transfer is `io::copy` through a 256 KiB buffer
  into a `.part` file that is then atomically renamed, at most 16 objects in
  flight. Measured: a 1 GiB object moves with about 4 MB of RSS growth.

Why a mirror rather than piping the network stream into the extractors: several
of them are not sequential readers. A PDF is read from its trailer backwards, a
DOCX is a ZIP whose central directory is at the *end*, SQLite seeks by page, and
the content-identity contract reads each file twice (hash, then extract) plus a
third time on verify. Over a network stream each of those becomes either a
re-GET — more requests, more money — or a whole-object copy in memory, which is
the one thing that must not happen.

**The index still lives on local disk**, in the XERJ node `--url` points at.
Nothing in this path writes to the bucket. Keeping the *index* in object storage
is separate work and is not part of this feature.

## Which keys are skipped

An object key is an arbitrary string, not a path. Keys that cannot become a safe
and portable relative path are refused by name, and the run reports each rule
with a count:

| Rule | What it catches |
| --- | --- |
| `object:folder-marker` | the key equals the prefix, or ends in `/` (every console makes these) |
| `object:unsafe-key` | `..`, `.`, an empty component (`a//b`), a leading `/`, a backslash, a control character, a component over 255 bytes, a trailing dot or space, a Windows reserved basename (`CON`, `NUL`, `COM1`…) |
| `object:case-collision` | two keys that differ only in case, which would be one file on macOS or Windows |
| `hidden:dotfile` | any dot-prefixed component — a bucket's `.env`, `.git/config` and `.ssh/id_rsa` stay out of a queryable index, exactly as in a folder |
| `default:build-output` | `node_modules/`, `vendor/`, `target/`, `dist/`, `build/`, `.venv/`, `__pycache__/` — the same built-in list the walk uses |

Two exceptions to the dotfile rule: `.gitignore` and `.xerjignore` **are**
fetched, so a bucket's own ignore rules still apply to it. The walker then
declines to index them, under the same hidden-name rule.

The unportable-key rules are applied on **every** platform, not only on Windows,
so one bucket produces one corpus whatever machine indexes it. A key that is
refused is named in the report rather than silently missing.

## Deletions

An object that disappears from the bucket stops appearing in search results on
the next run, and it does so through the reconcile machinery that already handles
a deleted file — there is no second mechanism. **That machinery is the generated
`--no-graph` journal**, which reconciles add, change, delete, rename and no-op
runs. A bucket indexed on the default graph-enabled path inherits the same limit
a *folder* has there: the run refuses, makes no remote mutation, and prints which
content groups vanished and the three recovery routes. This is not an
object-store restriction — it is where corpus-generation reconcile has landed so
far — but it decides which flag you want when the source is a live bucket:

```sh
# a bucket whose objects get deleted: use the generated journal
xerj autoindex s3://acme-docs/handbook --no-graph
```

The mechanism: after listing, the mirror is walked and every file the store no
longer lists is deleted from it (along with stale `.part` files and any directory
that empties). The walk then sees a smaller corpus, and the existing incremental
reconcile removes those documents.

The mirror is walked rather than the manifest diffed, on purpose: a lost or
corrupt manifest must not be able to leave a deleted object searchable forever.

Two failure directions are handled asymmetrically, because they are not
symmetric:

- An object that is **listed and then 404s** was deleted between the LIST and the
  GET. That race is normal on a live bucket, so the run treats it as deleted and
  continues.
- Any **other** GET failure aborts the run before anything is indexed. Skipping a
  failed download would present the object to the reconcile step as deleted, and
  a transient 500 would then delete live documents.

## What is not implemented

Said plainly, because the absence of a feature is a fact about the product:

- **The index is not in the bucket.** Only the *source* documents are.
- **No watch mode.** There is no polling, no event subscription, no S3 event
  notification / SQS integration. A re-run is how you pick up changes, and the
  run tells you what a schedule would cost.
- **No server-side filtering.** There is no `--include` / `--exclude` glob for
  keys yet; filtering is the built-in rule set above plus the prefix.
- **No versioned-object support.** The current version of each key is indexed;
  object versions and delete markers are not enumerated.
- **No requester-pays, no SSE-C.** A bucket that needs
  `x-amz-request-payer` or a customer-provided encryption key is not supported.
- **The bucket's ignore files are honoured only where they were fetched.** Only
  `.gitignore` / `.xerjignore` objects are mirrored; a rule file kept outside the
  prefix has no effect.
- **The embedder is the node's.** Indexing a bucket does not change it: from
  rc.106 a new index gets the built-in neural model when the node can load it
  and the lexical embedder otherwise (see `docs/EXPERIMENTAL_ONNX.md` for the
  ONNX backend).

## Measured runs

Against MinIO (`quay.io/minio/minio:latest`, loopback), from the suite in
`engine/crates/xerj-autoindex/src/objsource_minio_tests.rs`:

| Case | Result |
| --- | --- |
| first run, 4 keys in the prefix | 3 admitted (`.env` skipped), 3 downloaded, **1 LIST + 3 GET**, 4 ms |
| unchanged re-run | 0 downloaded, 0 bytes, **1 LIST + 0 GET**, 1 ms |
| one changed, one new, one deleted | 2 downloaded, 1 unchanged, 1 removed, 2 GET, 4 ms |
| 1,200 keys | **2 LIST pages**, 1,200 GET, 252 ms; re-run 1,200 unchanged, 2 LIST, **0 GET** |
| real multipart upload | ETag `"ab484de63d3380a7a74265e4771c85fd-2"`; re-run 0 GET |
| 1 GiB object | 1,024 MB, **RSS 22 MB → 26 MB**, 281–318 ms over four runs; not re-downloaded on the second run |

The 1 GiB row is the one worth reading carefully. The RSS figure is the claim —
a gigabyte moves through a 256 KiB copy buffer, so memory does not track object
size — and the millisecond figure is not: it is a loopback transfer from a
container on the same host with the object in page cache, on an idle 32-core /
119 GiB box (load average ~2.4), and it varies by ±10% run to run. Four runs on
2026-09-20 gave 281, 294, 300 and 318 ms. Do not read it as a throughput
benchmark; nothing here is one.

The suite is skipped with a printed reason when `XERJ_MINIO_ENDPOINT` is unset,
so it never needs an account and never touches a paid store. The big-object and
many-object cases exist so they do not have to.

### End to end, against a running node

The suite above stops at the mirror. These runs go all the way to search results,
against a real `xerj` node (v1.0.0-rc.74, auth on, throwaway data dir) and a
loopback MinIO holding six keys under `handbook/` — four small text/code objects,
a 12 MiB log uploaded as a **real 3-part multipart** (`…-3` ETag), plus `.env`
and a sibling `handbook-old/` prefix that must not be indexed:

| Run | Requests | Result |
| --- | --- | --- |
| first index | **1 LIST + 5 GET** | 5 objects, 9,997 documents live in 11.3 s; `.env` skipped, `handbook-old/` never listed; searches for terms in each object return that object |
| unchanged re-run | **1 LIST + 0 GET** | 0 records submitted, 0.1 s; the multipart object is not re-fetched |
| one object changed | **1 LIST + 1 GET** | only the changed key is fetched, and its new text is searchable on that run |
| one object deleted (`--no-graph`) | **1 LIST + 0 GET** | the deleted object's documents are gone from the index; every other document survives |

Two facts worth stating because they were checked rather than assumed:

- The mirrored 12 MiB multipart object is **byte-identical** to what was
  uploaded (same MD5), and the same corpus indexed from a plain folder produces
  the same document count as indexing it from the bucket — the object path is
  not a second, weaker extraction path.
- The deletion row needs `--no-graph`, for the reason in [Deletions](#deletions).

Everything measured here is MinIO, which is S3-compatible but is not Amazon S3
and is not R2. The `r2://` scheme, the account-host endpoint and the R2 pricing
arithmetic above are implemented and reasoned from Cloudflare's published
pricing; the numbers in these tables were not taken from a paid store, and this
page does not claim they were.

---

# Part 2 — Object storage

XERJ can talk to S3-compatible object storage — Cloudflare R2, MinIO, AWS S3 —
through `StorageBackend`. This page says exactly what that means today, because
the honest answer has two halves and only one of them is finished.

**Implemented and tested against real endpoints:** the client
(`engine/crates/xerj-storage/src/s3.rs`) and the read-through segment cache
(`engine/crates/xerj-storage/src/cache.rs`).

**Implemented, tested against the in-process simulation:** the index path
(issue #965) — `storage.backend = "s3"` with an `s3_bucket` packs each flushed
segment family into one immutable bundle object, publishes a `snapshot.json`
catalogue beside it, and lets a fresh node hydrate everything back. The
shape of that wiring is [The index path](#the-index-path); what it deliberately
does not attempt yet is [What is not wired](#what-is-not-wired).

## Contents

- [The client](#the-client)
- [Request cost is a design constraint](#request-cost-is-a-design-constraint)
- [Free-tier arithmetic](#free-tier-arithmetic)
- [The operation budget](#the-operation-budget)
- [The index path](#the-index-path)
- [The read-through cache](#the-read-through-cache)
- [Measurements](#measurements)
- [Retry and timeout policy](#retry-and-timeout-policy)
- [Credentials](#credentials)
- [What is not wired](#what-is-not-wired)
- [Running the tests](#running-the-tests)

## The client

`xerj_storage::s3::S3Backend` implements the `StorageBackend` trait over
`aws-sdk-s3`:

| Trait method | Request | Billing class |
|---|---|---|
| `read_range` | `GetObject` with `Range: bytes=<start>-<end>` | Class B |
| `write` | `PutObject` | **Class A** |
| `list` | `ListObjectsV2`, paginated | **Class A, once per page** |
| `exists` | `HeadObject` | Class B |
| `metadata` | `HeadObject` (size, last-modified, ETag) | Class B |
| `delete` | `DeleteObject` | free |

Configuration is `S3Config`: bucket, key prefix, region, endpoint override, and
path-style addressing. One type covers all three providers.

```rust
use xerj_storage::s3::{S3Backend, S3Config};

// Cloudflare R2
let r2 = S3Backend::connect(
    S3Config::new("my-bucket")
        .with_prefix("xerj/")
        .with_region("auto")
        .with_endpoint("https://<account-id>.r2.cloudflarestorage.com"),
)?;

// MinIO
let minio = S3Backend::connect(
    S3Config::new("my-bucket").with_endpoint("http://127.0.0.1:9000"),
)?;

// AWS S3 — no endpoint override, and a real region
let s3 = S3Backend::connect(S3Config::new("my-bucket").with_region("eu-west-1"))?;
```

Defaults worth knowing:

- **`region` is `"auto"`.** R2 requires that literal value and MinIO ignores
  the field. AWS S3 is the case you must configure.
- **`force_path_style` is `true`** — `<endpoint>/<bucket>/<key>`. Path style
  works on R2, MinIO and AWS S3; virtual-host style works on two of the three,
  so the default is the one that works everywhere.
- **`connect` does no I/O.** It does not verify the bucket or the credentials,
  because a `HeadBucket` probe on every startup is a billed request spent on
  something the first real operation reports anyway.

`FileMetadata::created` is always `None` for an object store. Object stores
record one last-modified time, and a `PutObject` that replaces an object resets
it; reporting that as a creation time would be a fabrication.

## Request cost is a design constraint

Object stores bill per request, and the numbers are small enough that a polling
interval is an architectural decision rather than a tuning knob.

Cloudflare R2's free tier, per **account**, per month:

| | Allowance | What counts |
|---|---|---|
| Storage | 10 GB-month | |
| Class A | **1,000,000** | `PutObject`, `ListObjectsV2`, `CopyObject`, `CreateMultipartUpload`, `UploadPart`, `CompleteMultipartUpload` |
| Class B | 10,000,000 | `GetObject`, `HeadObject` |
| Free | unlimited | `DeleteObject`, `AbortMultipartUpload` |
| Egress | free | |

1,000,000 Class A operations a month is **about 23 per minute for everything
the account does** — every bucket, every client, not just XERJ.

A `ListObjectsV2` page is a Class A operation, and a page holds at most 1,000
keys. So the cost of watching a bucket is proportional to how many objects are
in it, not to how often you find something.

## Free-tier arithmetic

Class A operations per month for one poller doing `ListObjectsV2`, as a
percentage of R2's 1,000,000 free Class A allowance. A 30-day month is
2,592,000 seconds; a bucket of *n* objects needs `ceil(n / 1000)` pages per
cycle.

| Poll interval | 1 object | 10,000 objects | 100,000 objects | 1,000,000 objects |
|---|---|---|---|---|
| 5 s | 518,400 (52%) | 5,184,000 (518%) | 51,840,000 (5,184%) | 518,400,000 (51,840%) |
| 30 s | 86,400 (9%) | 864,000 (86%) | 8,640,000 (864%) | 86,400,000 (8,640%) |
| 60 s | 43,200 (4%) | 432,000 (43%) | 4,320,000 (432%) | 43,200,000 (4,320%) |
| 5 min | 8,640 (0.9%) | 86,400 (9%) | 864,000 (86%) | 8,640,000 (864%) |
| 1 hour | 720 (0.07%) | 7,200 (0.7%) | 72,000 (7%) | 720,000 (72%) |
| 1 day | 30 (0.003%) | 300 (0.03%) | 3,000 (0.3%) | 30,000 (3%) |

Read the row you are actually in:

- A watcher polling **every 5 seconds spends half the free tier on an empty
  bucket**, finding nothing.
- Polling a **100,000-object bucket every 60 seconds costs over four times the
  entire free allowance** — 100 pages a cycle, 43,200 cycles a month.
- Anything at or above 10,000 objects wants an interval of **5 minutes or
  more**, and a million-object bucket wants **hourly at the very fastest**.

The same arithmetic on the write side, because `PutObject` is Class A too.
The index path as wired (#965) spends **two Class A operations per flush**: one
`PutObject` for the segment bundle, one for the `snapshot.json` catalogue.
Flushing every 30 seconds, that is 172,800 a month — **17% of the tier**.
Deletes (retired segments) are free. A read-mostly node that boots once a day
spends one catalogue `GET` plus one `GET` per segment it does not already have
cached locally — Class B, of which there are ten times as many.

That "two per flush" is only possible because a segment is one object, not one
object per file. The counterfactual, had the wiring gone the naive way:

| Flush interval | 1 object per segment | 104 objects per segment (one per file) |
|---|---|---|
| 30 s | 86,400 (9%) | 8,985,600 (**899%**) |
| 5 min | 8,640 (0.9%) | 898,560 (90%) |

104 is a hand count of one real 25-field index in this repository — `.seg`,
`.sidx`, `.dv`, `.ids`, and `.fst`/`.meta`/`.norms`/`.post` per indexed field —
not a figure any test asserts. Uploading a segment as one object per file
would cost nine times the free tier at a 30-second flush interval, and it
would still be several times over at a tenth of 104. This is why the bundle
format exists at all; the pinning test is now
`object_store_mode_makes_a_single_writer_index_stateless` (in `index_store.rs`),
which asserts the flipped property end-to-end: a fresh node on an empty data
directory sees **every** segment the catalogue names, not zero.

## The operation budget

Every billed attempt is counted, by class, and the counters are readable:

```rust
use xerj_storage::backend::StorageBackend;

let ops = backend.ops().expect("object stores have counters; local disk does not");
println!("Class A: {}  Class B: {}  retried: {}", ops.class_a, ops.class_b, ops.retried);
```

Counted per **wire attempt**, not per logical call — a `PutObject` that fails
once and succeeds on retry is billed twice and counted twice. This is why the
AWS SDK's own retry layer is switched off and retries happen in XERJ's code: an
SDK-internal retry is invisible to a counter wrapped around the call, and an
undercount is the number that produces a surprise invoice.

A listing is bounded twice, because a store that keeps answering "truncated"
bills a Class A request per page for as long as it likes. A continuation token
that has already been seen ends the listing with an error (any cycle length, not
just an immediately repeated token), and `S3Config::max_list_pages` (default
10,000 pages, i.e. 10 million keys and 1% of R2's monthly free allowance) ends
it even when the tokens never repeat.

`OpBudget` puts a ceiling on it:

```rust
use xerj_storage::backend::OpBudget;

let backend = S3Backend::connect(
    S3Config::new("my-bucket").with_budget(OpBudget::new(50_000, 500_000)),
)?;
```

Past the ceiling, requests are refused before they leave the process, with an
error naming the limit. `DeleteObject` is never refused, so cleanup always
works.

**What the budget is not:** a monthly quota. The counters live in one process
and reset when it restarts, and they know nothing about other clients on the
same bucket. It is a circuit breaker that stops one runaway loop from spending
a month's allowance in an afternoon. Staying inside a monthly free tier is the
arithmetic above; the budget only bounds the blast radius of a bug.

The default is **no ceiling**, because a ceiling that fires in the middle of a
legitimate bulk ingest is worse than no ceiling — the number has to match your
own traffic.

For an operator-facing feature that would otherwise have none, there is a
preset:

```rust
OpBudget::r2_free_tier_slice()   // 200,000 Class A, 2,000,000 Class B
```

A fifth of R2's monthly free allowance, so an account that also serves other
traffic is not spent dry by one process. Its own doc comment says what it cannot
do: the counters are process-lifetime, so it approximates a monthly bound only
for a process that lives about a month. A CLI run that exits in a minute will
never reach it, and a server restarted daily gets thirty times what the name
suggests. Use the table above for the monthly arithmetic; use the preset to stop
a bug.

## The index path

`storage.backend = "s3"` makes the bucket the home of the index (issue #965).
Local remains the default; this is an opt-in deployment shape, not a tuning
knob. It needs `storage.s3_bucket` to name a bucket that **already exists** —
XERJ never calls `CreateBucket`, so there is no default to fall back on, and a
config that says `backend = "s3"` with no bucket refuses to start rather than
silently writing to disk.

```toml
[storage]
backend     = "s3"
s3_bucket   = "acme-index"
s3_prefix   = "xerj/"            # every key lives under this
s3_region   = "auto"             # R2 wants the literal "auto"
s3_endpoint = ""                 # "" = AWS S3; set for R2/MinIO (path-style)
```

Every index gets its own key namespace, `<s3_prefix>indices/<name>/`, and the
index name's charset is re-checked before it becomes a key.

**One immutable object per segment.** A flushed segment family — `.seg`,
`.sidx`, `.dv`, `.ids`, the per-field FTS files, and the synthesized
`.complete` marker — is packed into `segments/{id}.bundle` (format `ZBM1`,
magic `XBB1`, adapted from quickwit's split format, Apache-2.0 — approach
cited, no code taken). The body is the family's bytes in name order; the
footer carries each file's name, absolute offset, length and **CRC32**, plus a
CRC over the footer itself; the trailer locates the footer. Unpacking verifies
**every** per-file CRC before it writes anything to disk — a corrupt bundle
leaves no partial family behind, which the tests pin by flipping bytes in the
body, the trailer magic and the format version separately.

**The catalogue.** `snapshot.json` is the bucket-side truth for which segments
exist. It carries a monotonically increasing generation; publication is
serialised behind a per-store lock, and the store verifies every segment named
in the local snapshot is durable in the bucket before publishing — a bundle
that failed to upload blocks the catalogue rather than shipping a dangling
name.

**Durability order.** Bundle `PUT` **before** catalogue `PUT`, always. A bundle
the catalogue does not name is an orphan a later GC can delete; a catalogue
name with no bundle is an index that cannot open. This order makes the bad
direction impossible from a crash between the two writes. On the flush path an
upload failure surfaces to the caller: the flush returns `Err`, the data stays
in the WAL and memtable, and the segment is abandoned unpublished. A catalogue
failure after a successful bundle upload defers maintenance instead of losing
the flush.

**Merges publish before retiring.** The merged output is bundled and
catalogued first; only then are the input segments' bundles deleted
(`DeleteObject` — free, best-effort, tolerant of an already-missing object). A
crash in between leaves input bundles as orphans: recoverable garbage, not
loss.

**A fresh node hydrates.** Boot is one catalogue `GET`, then one `GET` per
segment family the node does not already have on disk. A local snapshot that
is *ahead* of the bucket (a local-mode index being moved onto the bucket) is
adopted: the missing bundles are uploaded and the first catalogue published. A
catalogue that names a segment with **no bundle** refuses to open — the error
says so — rather than serving a subset of the index. The per-index meta files
(`settings.json`, `schema.json`, the analysis binding, the embedding identity,
`es_mapping.json`) ride the same bucket under `meta/`, so a fresh node
re-creates the same index, not a dynamically re-mapped lookalike.

**Single writer per index, enforced at the catalogue.** One node writes an
index at a time. The contract is unchanged; what changed is that breaking it
is now detected instead of silently losing a writer's segments. The WAL stays
**local**: the bucket holds segments, not the write-ahead log, so a node that
loses its disk loses whatever had not flushed, exactly as in local mode.

**Writer fencing.** Every catalogue `PUT` is a compare-and-swap. A store
remembers the entity tag of the catalogue it booted from or last published
and sends `If-Match: <that tag>` (or `If-None-Match: *` when there was no
catalogue yet). S3, R2 and MinIO refuse the write with `412` when the
catalogue has moved on. A `409 ConditionalRequestConflict` (AWS: another
conditional write to the key is still in flight, which can be this client's
own earlier attempt) is not treated as a refusal; it is retried like a `503`.
What happens after a `412`:

- The catalogue keeps the other writer's generation. Nothing this node
  wrote reaches it.
- This node fences the index: every write (index, bulk, delete, the WAL-only
  turbo paths) fails with `object-store writer conflict: …` (a storage
  error, HTTP 500, over the API), `_flush` returns the same error, and no
  bundle is uploaded or deleted any more. Reads keep working. A fenced node
  never deletes a bucket object, because the other writer's catalogue may
  still name it.
- It writes `object_store_fenced.json` into the index's data directory
  (tmp file, fsync, rename, directory fsync). While that file exists the
  index refuses to open, so a restart cannot adopt this node's divergent
  view over the other writer's catalogue. If that write itself fails, the
  running node stays fenced and logs an error, but the next open is not
  blocked by the marker.
- **Recovery:** stop the node, move the index's data directory
  (`<data_dir>/<index>`) aside, recreate it with only an empty `wal/`
  directory inside (index existence is still local: boot opens the
  directories that have a `wal/`), and start again. The index hydrates from
  the bucket, i.e. from the winner's view, and this node can write again.
  Writes it accepted after it diverged stay in the moved directory (its WAL
  and local segments) and are not merged back.

Lost responses are told apart from a second writer, within these limits:

- A retried `PUT` refused because its first attempt landed: the store
  re-reads the catalogue, finds exactly the bytes it is sending, and carries
  on.
- A publish that landed but was reported as an error (every retry timed out
  or got a `5xx`): the store remembers a digest of those catalogue bytes, in
  memory and in `object_store_base.json`. The next refused `PUT` that finds
  them in the bucket adopts that version and retries once. Boot, with a
  local snapshot ahead of the bucket, accepts them as this directory's own
  publish and records that bucket version as the directory's new base, and
  the remembered digests carry over to the reopened store, so a further
  failed publish and crash still reopen. At most the last 64 such attempts
  are remembered; a match against an older, dropped one is treated as
  another writer (fail-closed).
- A `PUT` that landed while the local `object_store_base.json` write failed
  (disk full, I/O error): the in-memory version still moves on, so the
  running node keeps publishing. If the node then also crashes before its
  next successful publish, with a local snapshot ahead of the bucket, the
  base file is stale and the open is refused (fail-closed, same recovery).
- If re-reading the catalogue after a `412` fails, the publish is deferred,
  not fenced; the next publish checks again.

These cases are tested against the in-process simulation with injected
errors, not against a real endpoint.

**A stale writer is refused at boot too.** Each data directory records the
tag and generation of the catalogue it last read or published
(`object_store_base.json`). Boot normally lets the higher generation win, so
a local snapshot ahead of the bucket (this node's own publish was deferred,
e.g. by a network failure) is adopted and published. If the bucket catalogue
is no longer the version the directory last saw, another node has published
since, and adopting the local view would overwrite it: the open is refused,
with the same recovery. A directory written by an older binary has no record
and keeps the old rule.

What this does **not** cover:

- A provider that ignores `If-Match` / `If-None-Match` on `PutObject` turns
  the conditional `PUT` back into a blind overwrite, and the client cannot
  tell. AWS S3, Cloudflare R2 and MinIO document both headers. Check any
  other S3-compatible store before relying on the fence.
- Only the catalogue is fenced. The bundle a losing writer uploaded just
  before its catalogue `PUT` was refused stays in the bucket as an orphan
  (see the next paragraph).
- There is no lease and no automatic hand-over: the fence detects a second
  writer at its first catalogue publish, it does not stop a second node from
  starting. Fencing is tested against the in-process simulation, not yet
  against a real endpoint.

**Collecting orphan bundles: `xerj storage gc`.**

```sh
xerj storage gc --index logs --config /etc/xerj/xerj.toml            # dry run
xerj storage gc --index logs --config /etc/xerj/xerj.toml --yes      # delete
```

It reads the node's `[storage]` section, opens the same per-index namespace
the node uses (`<s3_prefix>/indices/<name>/`), lists `segments/*.bundle`,
reads `snapshot.json`, and deletes every bundle the catalogue does not name
that is older than `--grace-hours` (default 24). Without `--yes` it deletes
nothing. The JSON report on stdout lists every bundle it deleted (or would
delete), every unreferenced bundle it kept as too young, and the catalogue
generation it judged against. The node does not need to be running, and the
command needs the node's credentials in the environment.

The order and the grace period are what make it safe next to a live writer:

- It **lists before it reads the catalogue**. A writer uploads a bundle
  before the catalogue that names it, so any listed bundle that has been
  catalogued by the time the catalogue is read is protected by name.
- The **grace period** protects a bundle a live writer has uploaded but not
  catalogued yet: the window inside one flush, or a catalogue publish
  deferred by an outage and retried on the next flush. Set it longer than the
  longest catalogue outage you expect a writer to ride out.
- **No catalogue, no collection.** Without `snapshot.json`, or with one that
  does not parse, it refuses and deletes nothing.
- A node that booted from an older catalogue and has not hydrated a segment
  yet would fail that hydration if the segment's bundle is collected. The
  grace period bounds this too: a bundle is only collected once the
  catalogue has stopped naming it and its upload is older than the grace
  period.

Cost: one `ListObjectsV2` page (Class A) per 1,000 objects under `segments/`,
one catalogue `GET` and one `HeadObject` per unreferenced bundle (Class B),
and one `DeleteObject` (free on R2) per deletion. Exit codes: 0 done, 1 error,
2 usage. Tested against the in-process simulation
(`object_gc.rs` unit tests), not against a real endpoint.

**Costs worth knowing before opting in:**

- Flush latency gains a synchronous upload round trip (pack + `PUT` +
  catalogue `PUT`); the flush does not return until both are durable in the
  bucket.
- Boot on a cold disk pays one `GET` per segment; on the slow-box R2 terms in
  [Measurements](#measurements) that is the 3.72 s row times your segment
  count, once.
- Bundles are packed **in memory** before the single `PUT`, and the client has
  no multipart upload, so a segment family must fit both RAM and the
  provider's 5 GiB single-PUT ceiling.
- Orphan bundles — a crash between bundle and catalogue, a retired input a
  crash saved from deletion, or the last bundle of a fenced writer —
  accumulate until you run `xerj storage gc`. Nothing runs it on a schedule.
- The conditional catalogue `PUT` costs nothing extra: still one Class A
  request per publish. A refused publish adds one catalogue `GET`.

## The read-through cache

`SegmentCache` keeps a local copy of fetched objects, so on a per-request-billed
store the hit rate *is* the cost model: every miss is a `GetObject`.

```rust
let cache = SegmentCache::new("/var/lib/xerj/cache", 8 * 1024 * 1024 * 1024, backend);

let footer = cache.get_range("segments/seg-0001.seg", offset, len).await?;
let stats = cache.stats();
println!("hit rate {:?}, fetched {} bytes", stats.hit_rate(), stats.bytes_fetched);
```

Two read paths, and the difference matters:

- **`get_range`** — serves the range from the cached object; on a miss fetches
  the **whole object**, caches it, then slices. Right when the object will be
  read again, which is the engine's normal pattern (segment reads are `mmap`
  over a whole file).
- **`get_range_uncached`** — fetches **only the range** and caches nothing.
  Right for a cold one-off probe: a footer, a header, one skip-list block. Same
  single billed request either way, so the saving is bandwidth and latency, not
  operations.

`maybe_evict()` brings the directory under `max_size_bytes`, removing
oldest-by-mtime first — **when something calls it**. Nothing does yet outside
tests: there is no background evictor, so whatever drives the cache has to drive
eviction, or the directory grows until the disk does. Cache entries are written
temp-file-plus-rename, because a half-written entry `exists()` and would serve
short reads forever.

The cache also never revalidates: a cached key is served from disk forever, with
no `ETag`/`If-None-Match` check. That is correct for the only thing it is used
for — segment files, which are immutable once written and replaced by a new id
rather than edited — and wrong for anything mutable. Before caching a key whose
bytes can change under the same name, add revalidation; do not assume the cache
will notice.

## Measurements

All from runs in this repository, on 2026-09-19. A 4 MiB object standing in for
a small segment, a 64 KiB range read from offset 1,000,000, five runs, medians.

**MinIO on loopback** (`quay.io/minio/minio:latest`, 127.0.0.1) — these isolate
the software path, with effectively no network:

| | Median | Range |
|---|---|---|
| Cold range read (whole-object fetch, 4 MiB) | 5.98 ms | 5.49–7.96 ms |
| Uncached ranged read (64 KiB only) | 1.67 ms | 1.41–2.01 ms |
| Warm range read (from local cache) | 0.068 ms | 0.065–0.109 ms |

**Cloudflare R2** over the internet from a sandboxed CI-style box, one run on
2026-09-19 that has not been repeated (R2 traffic from this repository is
currently frozen, so treat the row as a recorded observation rather than a
reproducible measurement):

| | Measured |
|---|---|
| Cold range read (whole-object fetch, 4 MiB) | 3.72 s |
| Uncached ranged read (64 KiB only) | 0.67 s |
| Warm range read (from local cache) | 0.00012 s |

The R2 figures are dominated by that box's ~1 MB/s effective throughput. They
are **not** a claim about R2's performance, and nothing here is a
throughput benchmark. What they do show, and what the loopback numbers hide, is
the shape: when bandwidth is the constraint, fetching a whole 4 MiB object to
serve a 64 KiB range costs 5.6× more than fetching the range. That is the whole
reason `get_range_uncached` exists.

Cache accounting, asserted rather than observed (from
`read_through_cache_measured_cold_and_warm`): ten range reads of one object
produce **1 miss and 9 hits** — one billed `GetObject` for ten reads, hit rate
0.900. `get_range` transferred 4,194,304 bytes; `get_range_uncached` of the same
range transferred 65,536.

Neither measurement involves the index path, which fetches whole **bundles**
rather than ranges of a bare segment file — a different access pattern, and
the reason the index path does not go through this cache. See
[The index path](#the-index-path).

## Retry and timeout policy

- Up to **4 attempts** (3 retries). Exponential backoff from 100 ms, doubling,
  capped at 5 s, full-jittered into the lower half of each interval so a fleet
  does not resynchronise.
- **Retried:** connect/dispatch failures, response-parse failures, per-attempt
  timeouts, any HTTP 5xx, HTTP 429, and the S3 codes `SlowDown`,
  `RequestTimeout`, `InternalError`, `ServiceUnavailable`,
  `RequestTimeTooSkewed`, `ThrottlingException`, `TooManyRequests`.
- **Not retried:** any other 4xx — `AccessDenied`, `NoSuchBucket`,
  `InvalidAccessKeyId`, `SignatureDoesNotMatch`. Retrying a rejected signature
  spends billed requests and never succeeds.
- **5 s** connect timeout, **30 s** per-attempt timeout, and **no**
  whole-operation timeout: a 4 GiB upload and a 4 KiB footer read have no
  shared deadline, so the caller owns that.
- A missing object is an `io::ErrorKind::NotFound`, the same as a missing local
  file, rather than a generic backend error. A missing **bucket** is not: it
  carries the provider's `NoSuchBucket` code and is a permanent error, because a
  mistyped bucket reported as "the object is absent" is a configuration mistake
  hidden behind an empty store.
  The `HeadObject` path (`exists`, `metadata`) is the one exception and cannot
  be fixed here: a HEAD response has no body, so there is no error code to read
  and a missing bucket is indistinguishable from a missing key — `exists()`
  answers `false`. Probe a bucket once with `list()` at startup if that
  distinction matters to you. (Pinned by
  `a_missing_bucket_is_an_error_not_an_absent_object`.)

All of it is `RetryPolicy` / `S3Config`, and `RetryPolicy::none()` makes one
logical call cost exactly one billed request.

## Credentials

From the environment, and nowhere else:

```sh
export AWS_ACCESS_KEY_ID=...
export AWS_SECRET_ACCESS_KEY=...
export AWS_SESSION_TOKEN=...   # optional
```

`aws-config` is deliberately not a dependency, so there is **no** IMDS probe,
no SSO, no profile files, no web identity. Two reasons: on a box with no
instance metadata service the IMDS probe is a multi-second startup stall for a
lookup that cannot succeed, and a credential chain that silently picks up an
unrelated profile is how data ends up in the wrong bucket.

A missing or half-set credential is an error that names the variables and
echoes no values, so it is safe in a log.

## What is not wired

**`storage.backend = "s3"` works now** (issue #965 — the design and the
durability contract are in [The index path](#the-index-path)). The gap this
section used to document was measured before it was closed:
`object_store_mode_does_not_yet_make_an_index_stateless` (in `index_store.rs`)
ran the experiment — index into a bucket-backed store, drop the node, open a
fresh store on an empty data directory — and the fresh node saw **zero
segments**, because no catalogue ever left local disk. Its successor
`object_store_mode_makes_a_single_writer_index_stateless` asserts the flipped
property, and the engine-level journey
`an_s3_index_round_trips_to_a_fresh_node`
(`engine/crates/xerj-engine/tests/object_storage_e2e.rs`) fails on the #965
base commit with `the flush must publish the snapshot catalogue` and passes
after — the fail-before evidence for the change.

What remains deliberately unwired:

- **Multi-writer publication.** One node writes an index at a time. A second
  writer is now detected at its first catalogue publish and fenced (see
  [Writer fencing](#the-index-path)), so two writers no longer clobber each
  other's catalogue on providers that honour `If-Match`. Still not built: a
  scheme where two nodes can both keep writing one index (per-node prefixes
  plus a merge step, or immutable gen-N catalogues plus a `CURRENT` pointer),
  a lease that stops a second writer before it starts, a lease fallback for
  providers without conditional `PUT`, and automatic hand-over.
- **Multipart upload.** The client implements none, so an object is capped at
  the provider's 5 GiB single-PUT limit — and because the bundle is packed in
  memory, RAM runs out long before that on most boxes.
- **Crash-consistency tests against a real endpoint**, including a killed
  process mid-upload. Everything the wiring claims about crashes is pinned
  against the in-process simulation; a real endpoint can reorder, throttle and
  tear in ways the simulation explicitly does not reproduce.
- **Scheduled orphan collection.** `xerj storage gc` removes orphan bundles
  when an operator runs it; the node never runs it by itself. It covers
  `segments/*.bundle` only, not `meta/` objects.

Also not implemented, unchanged from before #965 and independent of the index
path: bulk delete, server-side copy, object tagging, versioning, SSE-C.

## Running the tests

Unit tests need nothing. The index-path suites (issue #965) also need nothing:
they run against the in-process filesystem simulation, not an endpoint — the
object-store tests in `index_store.rs`, the `bundle.rs` unit tests, the
orphan-collection tests in `object_gc.rs`, and the engine journey
`object_storage_e2e.rs` all pass with a clean environment. The simulation
implements the conditional `PUT` (one process-wide lock, a content-hash
entity tag), so two stores on one simulated bucket behave like two nodes on
one bucket: `a_second_writer_on_one_prefix_is_refused_and_fenced`,
`a_stale_writer_whose_local_view_is_ahead_refuses_to_open`,
`a_lost_response_on_the_catalogue_put_is_not_a_conflict`,
`a_publish_that_landed_but_errored_does_not_fence_the_only_writer`,
`a_restart_after_a_landed_but_errored_publish_opens`,
`a_second_restart_after_an_accepted_own_publish_opens`,
`a_failed_base_persist_after_a_landed_publish_does_not_fence` and the two
controls `a_second_writer_after_an_ambiguous_publish_is_still_fenced` and
`a_stale_writer_with_an_unconfirmed_publish_still_refuses_to_open` pin the
fencing rules. The
integration tests below need an endpoint and **skip with
a printed reason** when one is absent — verified by running them with the
environment unset, which prints eight explicit skips rather than eight silent
passes.

```sh
docker run -d --name xerj-minio -p 9000:9000 \
  -e MINIO_ROOT_USER=minioadmin -e MINIO_ROOT_PASSWORD=minioadmin \
  quay.io/minio/minio:latest server /data
# create the bucket first — XERJ never calls CreateBucket

export XERJ_S3_TEST_ENDPOINT=http://127.0.0.1:9000
export XERJ_S3_TEST_BUCKET=xerj-test
export XERJ_S3_TEST_REGION=us-east-1
export AWS_ACCESS_KEY_ID=minioadmin AWS_SECRET_ACCESS_KEY=minioadmin

cd engine
cargo test -p xerj-storage --test s3_object_store -- --nocapture
```

Every test writes under its own key prefix and deletes what it wrote.

`XERJ_S3_TEST_PAGINATION=1` adds the test that crosses `ListObjectsV2`'s
1,000-key page boundary. It writes 1,200 objects, which is **1,200 Class A
operations** — free on MinIO, metered on R2. That is why it is opt-in.

The same suite ran green against R2 once, on 2026-09-19, by pointing
`XERJ_S3_TEST_ENDPOINT` at `https://<account>.r2.cloudflarestorage.com` with
`XERJ_S3_TEST_REGION=auto`. That run is not repeated on demand and no CI job
does it: every number this repository re-verifies comes from MinIO. Read the
operation counts each test prints before you point it at a metered bucket —
the pagination test alone is 1,200 Class A operations.

---

# Part 3 — Tencent Cloud COS (`storage.backend = "cos"`)

XERJ also includes a first-class, pure-Rust Tencent Cloud COS backend
(`CosBackend`, talking directly to the COS XML REST API over `rustls` + `ring`)
designed for persisting index segments, catalogues, and index metadata directly
to Tencent Cloud Object Storage.

## Configuration

```toml
[storage]
backend = "cos"
cos_bucket = "my-xerj-index-1250000000"   # or bare name + cos_appid
cos_region = "ap-guangzhou"
cos_prefix = "xerj/"
cos_use_internal_endpoint = true          # VPC internal endpoint (recommended on CVM/TKE)
cos_storage_class = "STANDARD"
cos_multipart_threshold_mb = 64
cos_multipart_part_size_mb = 16           # >= 5 MiB (COS protocol minimum)
cos_multipart_concurrency = 4
cos_verify_crc64 = true
cos_conditional_if_match = false          # default: Sequential Catalog fencing
cos_catalog_retain_generations = 1000
cos_auto_discover_indices = false         # set true for empty-disk auto-discovery
cos_delete_on_index_drop = false          # default false; set true or use `xerj storage purge`
```

Endpoint routing:
- Public virtual-hosted (default): `https://<bucket>-<appid>.cos.<region>.myqcloud.com`
- VPC internal (`cos_use_internal_endpoint = true`): `https://<bucket>-<appid>.cos-internal.<region>.tencentcos.cn`
- Custom suffix (`cos_endpoint = "cos.accelerate.myqcloud.com"`): `{scheme}://<bucket>-<appid>.<suffix>`
- Full URL (`cos_endpoint = "http://127.0.0.1:18080"`): path-style for local stubs or private gateways

If you prefer the S3-compatible endpoint via `storage.backend = "s3"`, set
`storage.s3_force_path_style = false` to force virtual-hosted addressing.

## Credentials

By default (`cos_credentials_source = "env"`), credentials come only from the
environment — never from `xerj.toml`, URLs, or implicit network probes:

1. `COS_SECRET_ID` + `COS_SECRET_KEY` (optional `COS_SESSION_TOKEN` for STS)
2. Fallback: `TENCENTCLOUD_SECRET_ID` + `TENCENTCLOUD_SECRET_KEY` (optional `TENCENTCLOUD_SECURITY_TOKEN`)

On CVM/TKE instances, you may explicitly opt in to
`cos_credentials_source = "cvm_metadata"` (with optional `cos_cam_role`) to
fetch and auto-refresh temporary CAM role credentials from the instance
metadata endpoint.

## Writer Fencing on COS (Sequential Catalog)

Because `If-Match` conditional overwrites are not uniformly enabled across all
COS regions/gateways, `CosBackend` defaults (`cos_conditional_if_match = false`)
to **Sequential Catalog** fencing, which relies only on COS's universal
`x-cos-forbid-overwrite: true` and strongly consistent `ListObjectsV2`:

1. Every publication strictly claims `catalogs/seq-{last_confirmed_seq + 1:020}.json`
   with `x-cos-forbid-overwrite: true` — independent of local `snapshot.generation`
   so a lagging writer whose local generation jumped ahead still collides on the
   exact next sequence slot (`409 ObjectAlreadyExists` → Writer Fencing).
2. Immediately after claiming `seq-{S+1}`, the writer issues a 1-key
   `list_after("catalogs/seq-", claimed_key, 1)` probe. If any higher sequence
   key already exists (stale-slot reuse after historical catalog GC), the writer
   deletes its misplaced object and fences itself immediately.
3. After high-water confirmation, `snapshot.json` is updated best-effort as a
   human-readable mirror. Both boot and `xerj storage gc` treat the highest
   `catalogs/seq-*` entry as authoritative.

## Bidirectional Streaming, Multipart Upload, and CRC-64/XZ

- Segment bundles are streamed to `<index_dir>/.bundle_tmp/` via
  `bundle::pack_to_file` (excluded from `_snapshot` copies and cleared on boot)
  and uploaded via `CosBackend::write_from_file`: single `PUT` up to
  `cos_multipart_threshold_mb`, concurrent COS Multipart Upload above it, with
  automatic `AbortMultipartUpload` on part failure.
- Cold hydration downloads via `CosBackend::read_to_file` (256 KiB stream buffer)
  and unpacks via `bundle::unpack_from_file` (verifying every ZBM1 per-file
  CRC-32 before touching `segments/`).
- With `cos_verify_crc64 = true`, `x-cos-hash-crc64ecma` (CRC-64/XZ) is verified
  on single PUTs, multipart uploads (via GF(2) `crc64_combine`), and full
  `200 OK` GETs (never on `206 Partial Content` range reads).

## Garbage Collection (`xerj storage gc`)

```sh
# Dry run: list orphan bundles and stale incomplete multipart uploads
COS_SECRET_ID=... COS_SECRET_KEY=... \
  xerj storage gc --index logs --config /etc/xerj/cos.toml

# Apply: batch-delete orphan bundles (POST /?delete) and abort stale uploads
COS_SECRET_ID=... COS_SECRET_KEY=... \
  xerj storage gc --index logs --config /etc/xerj/cos.toml --grace-hours 24 --yes

# Optional: also prune historical catalogs/seq-* older than 30 days outside retention window
COS_SECRET_ID=... COS_SECRET_KEY=... \
  xerj storage gc --index logs --config /etc/xerj/cos.toml \
  --grace-hours 24 --prune-catalogs --catalog-retain-days 30 --yes

# Explicit index purge (dry run by default; deletes catalogs first, then segments/vectors/meta)
COS_SECRET_ID=... COS_SECRET_KEY=... \
  xerj storage purge --index logs --config /etc/xerj/cos.toml --yes
```

## Vector Snapshots and Stateless Cold Start

- **HNSW vector snapshot persistence**: `Index::save_hnsw_to_disk` stream-packs
  `hnsw/graph.bin` and `hnsw/ids.json` into a CRC32-verified `ZVB1` bundle at
  `vectors/hnsw-<seq_no>.bundle`, records its pointer in
  `IndexSnapshot::vector_snapshot`, and publishes the catalogue. Fresh nodes
  hydrate `hnsw/` from `vectors/hnsw-<seq_no>.bundle` on boot, avoiding an
  O(N log N) HNSW rebuild (and fall back cleanly to rebuild if unavailable).
- **Stateless empty-disk auto-discovery**: with `cos_auto_discover_indices = true`,
  `Engine::new` enumerates `<cos_prefix>/indices/` with `delimiter="/"`
  (`CommonPrefixes`) and automatically creates local skeleton `wal/` directories
  so a brand-new empty node boots and hydrates every index in the prefix.

## Running the COS Integration Tests

```sh
export XERJ_COS_TEST_BUCKET="xerj-ci-1250000000"
export XERJ_COS_TEST_REGION="ap-guangzhou"
export COS_SECRET_ID="..."
export COS_SECRET_KEY="..."

cd engine
cargo test -p xerj-storage --test cos_object_store -- --nocapture
```

## Measured COS Runs

Verified against live Tencent Cloud COS (`b-1253121517`, region `ap-guangzhou`,
public virtual-hosted endpoint, `cos_verify_crc64 = true`, Sequential Catalog
fencing enabled):

1. **`cos_object_store` integration suite** (4 tests, **2.89 s**, 0 failed):
   - `cos_small_object_range_head_and_crc64`: CAM SHA-1 signing, `Content-MD5`,
     `HEAD` `x-cos-hash-crc64ecma`, `200 OK` CRC-64/XZ verification, `206`
     partial range read without false CRC64 rejection.
   - `cos_multipart_streaming_upload_and_download`: 11 MiB 3-part streaming
     upload (`5 + 5 + 1 MiB`) + GF(2) `crc64_combine` verification + streaming
     download to file.
   - `cos_forbid_overwrite_and_batch_delete`: real `x-cos-forbid-overwrite: true`
     HTTP 409 conflict mapped to `PreconditionFailed`, `POST /?delete` batch
     delete with `Content-MD5`, and `ListMultipartUploads`.
   - `cos_index_store_round_trip_and_cold_hydrate`: `IndexStore` flush to COS
     and empty-dir cold hydration.

2. **Apples-to-apples frozen GooseFS `branch-2.0.2` benchmark vs Local-FS**
   (commit `0f392fcde92`, `git archive` clean snapshot: 3,683 regular files +
   1 symlink, 52.8 MiB, 2,830 Java, 152 Markdown; `--release` fat-LTO binary;
   `--no-ignore --fresh --progress plain` with graph enabled, prefix `gfs202`,
   COS prefix `gfs202-bench/`, Apple M4 Pro 14c / 48 GiB macOS):

   | Metric | Local-FS (macOS M4 Pro) | Local-FS (Linux 48c EPYC) | COS `b-1253121517` (macOS M4 Pro, public) |
   |---|---:|---:|---:|
   | `autoindex` files / records / datasets | 3,591 / 48,121 / 14 | 3,591 / 48,121 / 14 | **3,591 / 48,121 / 14** (bit-exact parity) |
   | Code files indexed / junk | 3,046 / 0 (32 binary junk) | 3,046 / 0 (32 binary junk) | **3,046 / 0** (32 binary junk) |
   | Full index wall `T_index` | 65.7 s | 15.6 s | **166.0 s** (+100.3 s public COS upload; 0 COS retries/errors) |
   | Writer RSS (before → peak → after) | 111 → 2,257 → 2,021 MiB | ~111 → 1,800 → 904 MiB | **117 → 2,815 → 1,292 MiB** |
   | Empty-disk cold boot + auto-discover | N/A (local disk only) | N/A (local disk only) | **88.0 s** (30 indices auto-discovered + HNSW hydrated, 0 WARN/ERROR) |
   | Hydrated reader steady-state RSS | 2,021 MiB (writer node) | 904 MiB (writer node) | **126 MiB** (`129,248 KB`, 16× lower than macOS writer) |
   | 10-symbol `xerj def` acceptance | 10 / 10 HIT | 10 / 10 HIT | **10 / 10 HIT** (on COS-hydrated Node B) |
   | Hot query `X-http` median (M1–M10) | 0.21–0.49 ms | 0.27–0.81 ms | **0.19–0.55 ms** (local mmap, 0 COS calls) |
   | Hot query `X-mcp` median / `xerj_map` | 184.7–200.8 ms / 3.92 ms | 27.0–31.3 ms / 5.60 ms | **184.1–189.0 ms / 3.63 ms** |
   | Hot query `X-cli` median (M1–M10) | 470.0–538.8 ms | 501.0–519.4 ms | **477.0–519.4 ms** |

   - **HNSW vector snapshot hydration**: empty-disk Node B hydrated
     `vectors/hnsw-49501.bundle` (`gfs202-docs`, 45,980 docs / 35.8 MB) and
     `vectors/hnsw-228.bundle` (`gfs202-conf`, 225 docs) directly from COS.
   - **GC dry run (`xerj storage gc --index gfs202-docs`)**: verified
     authoritative sequential catalog `catalog_seq = 25` (`catalog_generation = 25`),
     2/2 live compacted bundles referenced, 0 orphans, 0 stale multipart uploads.
   - **Amortization (`X-http` vs `rg` on M1)**: single-node public COS write
     raises break-even from ~893 (macOS Local-FS) to ~2,328 queries; for
     stateless multi-node / CI-indexed fleets, indexing once into COS allows
     any empty-disk reader to hydrate at 126 MiB RSS with 0.19–0.55 ms queries
     and no source checkout.

   (An earlier `--no-graph` workspace run into `goosefs-branch-2.0.2/` also
   completed in 105.9 s for 3,432 files / 47,089 records and hydrated 27
   indices onto an empty disk in 89.8 s with 0 COS warnings/errors.)

During initial live concurrency testing on this dataset, sharing a single
pooled `reqwest::Client` across Tokio `MultiThread` HTTP workers and the
off-runtime `CurrentThread` `object_io_runtime` exposed a 30 s keep-alive stall
when a worker borrowed a connection whose hyper driver was parked on the idle
`current_thread` runtime. Splitting `CosBackend` into an HTTP/1.1 pooled client
for `MultiThread` and a `pool_max_idle_per_host(0)` client for `CurrentThread`
eliminated every stall (regression test:
`cos::tests::current_thread_request_does_not_poison_multi_thread_pool`).


