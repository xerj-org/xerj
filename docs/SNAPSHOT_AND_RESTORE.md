# Snapshot and restore

XERJ implements a subset of the Elasticsearch snapshot API. A snapshot is a
filesystem copy of one or more index directories into a repository directory,
plus a `manifest.json` at the snapshot root that records the size and SHA-256
of every copied file. A restore copies those directories into a staging area,
verifies every checksum, and only then swaps them in for the live indices and
reopens them.

Restore replaces the selected indices with their snapshot-time state: every
write made after the snapshot is gone. It no longer deletes anything before the
snapshot has been verified, and an index whose reopen fails keeps its previous
data. Read [Restore replaces index
directories](#restore-replaces-index-directories) before you run one.

Everything below was read out of the source. The handlers are in
`engine/crates/xerj-api/src/es_compat.rs`, the engine work is
`Engine::create_snapshot` and `Engine::restore_snapshot` in
`engine/crates/xerj-engine/src/engine.rs`, the routes are in
`engine/crates/xerj-api/src/router.rs`, and the authorization rules are in
`engine/crates/xerj-api/src/authz.rs`.

## Routes

| Method | Path | Handler |
|---|---|---|
| `PUT` | `/_snapshot/{repo}` | register or replace a repository |
| `GET` | `/_snapshot/{repo}` | read a repository config (`*` or `_all` returns all of them) |
| `DELETE` | `/_snapshot/{repo}` | deregister a repository |
| `PUT` | `/_snapshot/{repo}/{snapshot}` | take a snapshot |
| `GET` | `/_snapshot/{repo}/{snapshot}` | read one snapshot's info (`_all` or `*` lists snapshots) |
| `POST` | `/_snapshot/{repo}/{snapshot}/_restore` | restore |
| `GET` | `/_cat/repositories` | plain-text `name type` lines, one per repository, no header row |

Those are all the snapshot routes the router registers (`router.rs:485-497`,
`router.rs:763`). There is no `DELETE /_snapshot/{repo}/{snapshot}`, no
`_status`, no `_verify`, no `_cleanup`, and no snapshot lifecycle management.
See [What is not supported](#what-is-not-supported).

## Register a repository

The body you send is stored verbatim under the repository name
(`es_compat.rs:23138`). Only one field is ever read back out: the string at
`settings.location`, which is the filesystem path the snapshot directory is
created under (`es_compat.rs:23197-23201`).

The repository name must not be empty and must not contain `..`, `/`, `\`, or a
NUL byte. Violations return HTTP 400 with `"type":
"mapper_parsing_exception"` (`es_compat.rs:23086-23098`).

The location is bounded. `validate_snapshot_path` rejects any location that
contains a `..` path component, and requires the location to canonicalize to a
path inside `server.data_dir` or inside one of the base directories listed in
`limits.snapshot_repo_allowlist` in the TOML config
(`engine.rs:1971-1997`, `xerj-common/src/config.rs:960`). The allowlist defaults
to empty, which means only `data_dir` is permitted. This is checked when a
snapshot is created or restored, not when the repository is registered, so a
bad location is accepted by `PUT /_snapshot/{repo}` and only fails later.

One more root is allowed for **restore only**: the Corpus Hub pack cache of the
user the server runs as (`$XERJ_HUB_HOME/packs`, else `~/.xerj/hub/packs`),
which is where `xerj hub pull` and `xerj ask` extract a verified, signed pack
before asking the server to restore it. It is controlled by
`limits.hub_pack_restore` (default `true`; `false` turns it off). The grant is
narrower than an allowlist entry: a snapshot can never be *created* there, the
directory must be a real directory (not a symlink) owned by the server's user,
and the repository location is still canonicalized, so a symlink inside the
cache that points elsewhere is refused. A server running as another user, in a
container or on another machine does not share the cache; there, add the
directory to `limits.snapshot_repo_allowlist` (the `xerj hub pull` error prints
the exact line).

If `settings.location` is absent the handler falls back to
`/tmp/xerj-snapshots` (`es_compat.rs:23201`). That fallback is outside the
default `data_dir` and will therefore be refused by the location check, so
always set `settings.location` explicitly.

```bash
curl -sS -X PUT localhost:9200/_snapshot/backups \
  -H "Authorization: ApiKey $XERJ_ADMIN_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"type":"fs","settings":{"location":"./data/snapshots"}}'
```

Response:

```json
{"acknowledged": true}
```

The repository registry is persisted atomically to
`<data_dir>/_snapshot_repos.json` on every `PUT /_snapshot/{repo}` and
`DELETE /_snapshot/{repo}` (`Engine::register_snapshot_repo`,
`Engine::unregister_snapshot_repo` in `engine.rs`), and reloaded on boot when
storage is available. If `_snapshot_repos.json` is corrupt or unreadable at
boot, XERJ logs a warning and starts with an empty registry rather than failing
startup.

## Take a snapshot

```bash
curl -sS -X PUT localhost:9200/_snapshot/backups/2026-08-04 \
  -H "Authorization: ApiKey $XERJ_ADMIN_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"indices":"logs-*"}'
```

The body is optional. The only field read is `indices`
(`es_compat.rs:23210-23217`).

### Both spellings of `indices`

Since rc.10 the create handler parses `indices` as an array of names or
patterns, or as a single string that may itself be comma-separated:

```json
{"indices": ["logs-2026-08", "metrics-*"]}
{"indices": "logs-2026-08,metrics-*"}
```

Before rc.10 only the array spelling was read. The string spelling fell through
to "absent", which means "every index on the node", so `{"indices":"logs-*"}`
captured everything. Both spellings now parse the same way.

### Patterns resolve against what you can see

`Engine::create_snapshot` takes concrete index names, so the handler expands
patterns before calling it. It expands them over `Engine::index_name_list()`
(`es_compat.rs:23225-23249`), which filters through
`xerj_engine::index_guard::visible` (`engine.rs:1250-1256`). The middleware
installs the request's principal as that visibility rule
(`authz.rs:1272-1273`), so the set of indices captured is the set the caller is
allowed to see. Before rc.10 the wildcard reached the engine verbatim, matched
nothing, and produced an empty snapshot, so `{"indices":["*"]}` used to back up
nothing at all.

The matcher used on this path is `glob_match_simple`
(`es_compat.rs:19590-19601`). It handles exactly three shapes: `*` on its own,
a trailing wildcard (`logs-*`), and a leading wildcard (`*-2026`). Anything
else is compared as an exact string, so a mid-pattern wildcard such as
`logs-*-2026` matches nothing here. `_all` and `*` both expand to every visible
index.

### With no `indices` at all

If `indices` is absent, the engine snapshots every open index except its own
internal ones. "Internal" here means a name starting with `.xerj_`
(`is_system_index`, `engine.rs:1925-1927`). The reserved agent-memory and
second-brain namespace uses the prefix `.xerj-memory-` with a hyphen
(`xerj-common/src/types.rs:190`), which is not `.xerj_`, so an unnamed snapshot
does include every brain on the node. That is exactly why an unnamed snapshot
is superuser-only; see [Authorization](#authorization).

### What gets copied, and when

For each selected index the engine flushes the memtable and then copies the
index directory: WAL files, segment files, `snapshot.json` (the segment
catalogue), and the schema, settings and `es_mapping.json` files
(`Engine::copy_index_for_snapshot` in `engine.rs`, helpers in
`xerj-engine/src/snapshot_copy.rs`). Each file is hashed with SHA-256 while it
is copied and `fsync`ed, and each directory is `fsync`ed after its files.

Writes, flushes and merges are not stopped during the copy. Instead, each
index copy is checked for consistency and retried if it is not:

1. The copy holds a segment read lease, so files of segments a merge retires
   mid-copy stay on disk until the copy is done.
2. Segment files under `segments/` whose id the leased catalogue does not name
   (the output of a flush or merge that published during the copy) are not
   copied. On open, a `.seg` the catalogue does not name is resurrected, so
   copying one would duplicate documents.
3. The copy is accepted only if no new catalogue was published while it ran
   and the copied `snapshot.json` names exactly the leased segment set.
   Otherwise the index directory in the snapshot is cleared and the copy runs
   again, up to 5 attempts.

WAL files are copied as they are. A write racing the copy can leave a torn
last record in the copied WAL, which WAL replay already tolerates after a
crash; the documents in it were acknowledged after the snapshot started.

Indices are still captured one after another, each at its own instant. There
is no cross-index point-in-time consistency.

The manifest lists the indices that were actually copied. A requested index
that is not open on the node, or whose copy could not be made consistent in 5
attempts, is left out of `indices` and reported in `failures`, and the
snapshot `state` becomes `PARTIAL` (some indices copied) or `FAILED` (none
copied). The HTTP status is still 200, as in Elasticsearch.

`manifest.json` is written last, through a temporary file, `fsync` and rename.
A snapshot directory without a manifest is not a usable snapshot.

The whole snapshot is first built in a hidden sibling directory,
`<location>/.<snapshot>.building-<uuid>`, and renamed to `<location>/<snapshot>`
only after its manifest is on disk. Taking a snapshot again under a name that
already holds one (a directory with a `manifest.json`) is allowed, since there
is no route to delete a snapshot:

- a `SUCCESS` attempt replaces the previous snapshot: the old directory is
  renamed to `.<snapshot>.replaced-<uuid>`, the new one is renamed in, and the
  old one is then removed;
- a `PARTIAL` or `FAILED` attempt is discarded and the previous snapshot stays
  exactly as it was. The response carries the attempt's own `state` and
  `failures` plus `"previous_snapshot_kept": true`.

A crash during a create leaves at most a `.<snapshot>.building-<uuid>` (and,
mid-replacement, a `.<snapshot>.replaced-<uuid>`) directory in the repository.
Neither is cleaned up automatically. A `.replaced-` directory is a complete
earlier snapshot: rename it back to `<snapshot>` if `<snapshot>` is missing.
A `.building-` directory without a `manifest.json` can be deleted.

### Response

The operation is synchronous. There is no `wait_for_completion` on create. The
response is `{"accepted": true, "snapshot": <manifest>}` where the manifest is
the JSON written to `manifest.json` without its `xerj_files` key (the per-file
sizes and digests, which can run to thousands of entries):

```json
{
  "accepted": true,
  "snapshot": {
    "snapshot": "2026-08-04",
    "uuid": "…",
    "version": "8.13.0",
    "indices": ["logs-2026-08"],
    "state": "SUCCESS",
    "start_time_in_millis": 1754265600123,
    "end_time_in_millis": 1754265601047,
    "duration_in_millis": 924,
    "failures": [],
    "shards": {"total": 1, "failed": 0, "successful": 1}
  }
}
```

A requested index that was not copied appears in `failures`:

```json
"indices": ["logs-2026-08"],
"state": "PARTIAL",
"failures": [{"index": "logs-2026-09", "shard_id": 0, "reason": "index not found", "status": "NOT_FOUND"}],
"shards": {"total": 2, "failed": 1, "successful": 1}
```

The on-disk `manifest.json` additionally carries
`"xerj_files": {"<index>": {"<relative path>": {"size": N, "sha256": "<hex>"}}}`,
which restore verifies.

The timestamps are real. `start_time_in_millis` is sampled before the flush and
copy work begins and `end_time_in_millis` after it finishes, so
`duration_in_millis` is the elapsed wall-clock time of the copy
(`engine.rs:1655`, `engine.rs:1692`, `engine.rs:1702`).

The `shards` counts are index counts, not shard counts: `total` is the number of
requested indices, `successful` the number copied and `failed` the rest. `version` is the
hardcoded string `"8.13.0"`, which is the ES protocol version XERJ reports, not
a XERJ version.

The snapshot name is validated the same way the repository name is, and must
also not be `.` or `..` (`es_compat.rs:23105-23123`).

## Inspect

```bash
curl -sS localhost:9200/_snapshot/backups/2026-08-04 \
  -H "Authorization: ApiKey $XERJ_ADMIN_KEY"
```

Returns `{"snapshots": [<manifest>]}`, or 404
`index_not_found_exception` if either the repository or the snapshot is unknown
(`es_compat.rs:23265-23283`).

The handler reads committed `manifest.json` files from the registered
filesystem repository. Snapshots remain readable across restarts without
re-registering the repository. Internal file checksums are omitted from the
response.

`GET /_snapshot/{repo}/_all` and `GET /_snapshot/{repo}/*` return snapshots
sorted by name. An empty repository returns `{"snapshots":[]}`. Unpublished
build and replacement directories are excluded. A corrupt manifest fails the
request so a partial list cannot be mistaken for a complete inventory.

## Restore replaces index directories

```bash
curl -sS -X POST 'localhost:9200/_snapshot/backups/2026-08-04/_restore?wait_for_completion=true' \
  -H "Authorization: ApiKey $XERJ_ADMIN_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"indices":"logs-2026-08"}'
```

A restore runs in two phases (`Engine::restore_snapshot`,
`Engine::stage_restore` and `Engine::swap_in_restored_index` in `engine.rs`).

**Stage and verify.** Every selected index is copied out of the snapshot into
`<data_dir>/_restore/<uuid>/new/<index>`, hashing each file. When the manifest
has `xerj_files`, the staged files must match it exactly: a file with a
different size or SHA-256, a listed file that is missing, or a file the
manifest does not list refuses the restore. A selected index with no directory
in the snapshot, or with no checksum entry in a manifest that has
`xerj_files`, also refuses it. A refusal is an HTTP 500 `store_exception`
whose reason names the index and the first files that failed. Nothing live has
been touched at that point: every index keeps serving its current data, and
the staging directory is removed.

**Swap.** Then, for each staged index in turn:

1. the live handle is taken out of service the way a delete does it (merges
   stopped, a bounded wait for in-flight requests),
2. `<data_dir>/<index>` is renamed to `_restore/<uuid>/old/<index>`,
3. the staged copy is renamed to `<data_dir>/<index>`,
4. the index is reopened and its persisted ES mapping reloaded,
5. the previous directory is removed through `<data_dir>/_trash`.

During steps 1 to 4 the index name is reserved the same way a delete reserves
it, so a bulk or index request that would auto-create the index is refused
(`resource_already_exists_exception`) instead of opening a second, empty index
over the directory being swapped. Requests in that window fail; they are not
queued. A restore of an index that is being deleted, or whose swap another
restore is running, is refused for that index. The other way round, a
`DELETE` of an index whose restore swap is running is refused (HTTP 503
`no_shard_available_action_exception`, whose reason says a delete or a
restore of the index is in progress); a `DELETE` of a name that no longer
exists still answers 404.

The restore runs on its own server task. If the client disconnects or times
out (for example behind a proxy with a shorter timeout than the restore), the
restore does not stop: it finishes or rolls back exactly as described here,
and the outcome is only in the server log. Check `_cat/indices` or the
index's document count before retrying.

If step 4 fails (for example a mapping blob that does not parse), the restored
copy is moved away, the previous directory is renamed back, and the previous
handle is put back in service, so that index keeps its previous data and keeps
accepting writes. Its merge scheduling, HNSW stale rebuild and SQ8 code-store
walks are restarted.

If that rollback itself fails (one of its renames returns an error), the
previous copy is left at `_restore/<uuid>/old/<index>`, the staging directory
is not removed, and the error says the previous copy was NOT put back and
names its path. The index name stays reserved until the node restarts, so
nothing is created in its place. To recover: stop the node, move
`_restore/<uuid>/old/<index>` to `<data_dir>/<index>` (remove whatever is at
`<data_dir>/<index>` first, after checking it is not the only copy), and start
the node. The restore then returns HTTP 500 naming each index that was
rolled back and listing the indices that were restored. Indices restored
before the failure stay restored: the swap is per index, not across indices.

On success, every document written to a restored index after the snapshot was
taken is gone, and so is every mapping change. There is no merge mode, no dry
run, and no way to restore under a different name (see the rejected options
below). The list of index names in the response is the set that was restored.

**Snapshots without checksums.** A snapshot written before this change, and a
Corpus Hub pack built from one, has no `xerj_files` in its manifest. It still
restores through the same staged swap, but its files cannot be verified; a
warning is logged for each such index.

**Disk space.** Staging holds a full copy of every selected index under
`<data_dir>/_restore` next to the live indices until each swap is done, so a
restore needs free space on the `data_dir` filesystem at least equal to the
total size of the selected indices in the snapshot. Every staged file is also
`fsync`ed. If the disk fills during staging, the restore fails before anything
live is touched and the staging directory is removed.

**Crash during a restore.** The staging directory `<data_dir>/_restore` is not
opened as an index and is not cleaned at boot. A crash between steps 2 and 3
leaves the index's only copy at `_restore/<uuid>/old/<index>`; move it back to
`<data_dir>/<index>` before restarting to recover it. Any other leftover
`_restore/<uuid>` directory is a staging copy and can be deleted.

### Selecting indices to restore

`indices` accepts the same two spellings as create: an array, or a single
string that may be comma-separated (`es_compat.rs:23345-23356`). Each entry is
split on commas again in the engine, and each resulting pattern is matched
against the index list in the snapshot's own `manifest.json`
(`engine.rs:1765-1806`).

The matcher on the restore path is `glob_match` (`engine.rs:2066-2087`), a full
wildcard matcher supporting `*` and `?` anywhere in the pattern. This is a
different matcher from the one the create path uses, so a pattern that selects
nothing when taking a snapshot may still select something when restoring one.

- A pattern with no `*` that matches nothing in the snapshot is an error: HTTP
  400, `"type": "search_phase_execution_exception"`, reason
  `[{snapshot}] no index matches [{pattern}] in snapshot` (`engine.rs:1795-1802`).
  A wildcard that matches nothing is not an error.
- A wildcard never selects a `.xerj_*` internal index unless the pattern itself
  starts with `.` (`engine.rs:1786-1793`).
- With no `indices` at all, every index in the manifest except `.xerj_*` ones is
  restored (`engine.rs:1775-1782`).

Index names coming out of the manifest are revalidated with `IndexName::new`
before any filesystem operation, and the destination directory is checked to be
inside `data_dir` both lexically and after canonicalization
(`engine.rs:1822-1834`, `engine.rs:1844-1855`,
`engine.rs:1866-1877`).

### Restore options that are rejected

These five options are refused with HTTP 400, `"type":
"illegal_argument_exception"`, reason `restore option [{name}] is not supported
by this XERJ version` (`es_compat.rs:23316-23343`):

`rename_pattern`, `rename_replacement`, `feature_states`, `index_settings`,
`ignore_index_settings`

They fail loud rather than being ignored, because ignoring a rename would
overwrite the source index instead of creating a copy.

Any other field in the restore body is ignored. The handler reads only
`indices` and the five names above, so `include_global_state`,
`include_aliases`, `partial` and friends have no effect and produce no error.

### `wait_for_completion`

`wait_for_completion` is a query-string parameter and is compared to the exact
string `"true"` (`es_compat.rs:23358-23361`). `wait_for_completion=1` and
`wait_for_completion=TRUE` both read as false.

The restore runs synchronously either way. The flag only picks the response
shape (`es_compat.rs:23368-23386`):

```json
{"accepted": true}
```

or, with `wait_for_completion=true`:

```json
{
  "snapshot": {
    "snapshot": "2026-08-04",
    "indices": ["logs-2026-08"],
    "shards": {"total": 1, "failed": 0, "successful": 1}
  }
}
```

Again, those counts are index counts.

## Authorization

Snapshot and restore are the only two routes where an index pattern in a
request body is decided by the authorization middleware itself rather than left
to the engine's visibility guard (`authz.rs:1143-1152`). The reason is in the
code: `create_snapshot` walks the index map and `restore_snapshot` expands
against the snapshot manifest and then removes and rewrites index directories,
so neither passes through `get_index` or `delete_index`, which is where every
other body-named target meets the guard.

The rules, as `decide` and `authorize_expression` apply them:

- **Superuser skips all of it** (`authz.rs:1291-1293`). A principal is
  superuser when it presents the configured admin key, and also when
  `auth.enabled` is false or `auth.admin_api_key` is empty, which is the
  point-at-a-folder local posture (`auth.rs:214-222`). A superuser can back up
  and restore everything.

- **Naming no indices at all is superuser-only.** For any non-GET, non-HEAD
  request under `/_snapshot/` with three or more path segments, an empty set of
  demanded indices is refused (`authz.rs:1333-1358`). That covers both `PUT
  /_snapshot/{repo}/{snap}` with no body and `POST
  /_snapshot/{repo}/{snap}/_restore` with no `indices`, because both cover
  every index on the node, brains included. The 403 names the resource as
  `<all indices>` and the action as `create_snapshot` or `restore_snapshot`.

- **A pattern that may reach the reserved namespace needs an explicit grant.**
  `may_reach_reserved` (`authz.rs:177-191`) judges a pattern by the literal
  text before its first `*`: the expression qualifies if that prefix starts
  with `.xerj-memory-` or is itself a prefix of `.xerj-memory-`. So `*`, `_all`,
  `.*`, `.xerj-*` and `.xerj-memory-alice*` all qualify. For those, only a
  superuser, or a scoped key whose `role_descriptors` grant that very pattern
  with the required privilege, is allowed through (`authz.rs:1175-1193`). An
  unscoped key is never allowed a reserved-reaching pattern on these two
  routes.

- **Narrower patterns work normally.** `logs-*` does not qualify under
  `may_reach_reserved`, so it is not refused and is not subject to the extra
  check. The ordinary per-tenant backup keeps working.

- **Concrete names go through the normal per-index check**, resolving aliases
  first (`authz.rs:1194-1202`).

- **Restore demands write, not read.** `body_targets` records snapshot
  `indices` as `ReadIndex`, and `decide` upgrades every demand to `WriteIndex`
  when the last path segment is `_restore` (`authz.rs:895-905`,
  `authz.rs:1342-1347`), because a restore overwrites what it names.

A refusal is an ES-shaped 403 naming the resource and the action, with the
grant that would fix it (`authz.rs:242-262`).

Note that "unscoped" is a real category here: a key with no usable
`role_descriptors` keeps its historical reach over ordinary indices but has no
privilege at all on `.xerj-memory-*` (`auth.rs:99-106`). And an explicit grant
is not second-guessed: a scoped key minted with `names: ["*"]` does satisfy the
check above, because `*` matches every index and that is what the operator
asked for. Only a superuser can mint such a key. To keep brains isolated, grant
concrete names or a prefix that excludes `.xerj-memory-`.

## The native backup route

`POST /v1/admin/backup` calls the same `Engine::create_snapshot`
(`native.rs:779-815`). Its body has three optional fields: `repo_path`, `name`
and `indices` (`native.rs:770-777`). `repo_path` defaults to
`<data_dir>/_backups` and `name` defaults to `backup-<uuid>`. It returns HTTP
201 with the manifest under a `manifest` key.

Two differences from the ES route are worth knowing:

- It passes `indices` to the engine unchanged, with no pattern expansion. The
  engine looks index names up exactly, so a wildcard here matches nothing.
- The authorization middleware classifies `/v1/...` as a cluster route, not as
  a snapshot route (`authz.rs:473-480`, `authz.rs:675-677`), so the
  snapshot-specific pattern rule above does not apply to it. It falls through
  to the general cluster-mutation rule: a scoped key is refused, an unscoped
  key is allowed (`authz.rs:1386-1396`).

The repository location check still applies, since it lives inside
`Engine::create_snapshot`.

## What is not supported

Confirmed absent from the code, not merely undocumented:

- **Deleting a snapshot.** The route table registers only `PUT` and `GET` on
  `/_snapshot/{repo}/{snapshot}` (`router.rs:491-493`). Removing a snapshot
  means deleting its directory yourself.
- **`_status`, `_verify`, `_cleanup`, `_slm`.** No routes exist for any of
  them.
- **`GET /_snapshot`** with no repository. The route is `/_snapshot/:repo`; use
  `GET /_snapshot/_all` or `GET /_snapshot/*` to list repositories.
- **Snapshot selector patterns.** Only exact names, `_all`, and `*` are
  supported. Partial patterns and comma-separated selectors are not expanded.
- **Anything but a local filesystem repository.** The `type` field you send is
  stored and echoed by `_cat/repositories` but is never acted on. There is no
  S3, GCS, Azure or HDFS implementation; the engine always does a local
  recursive directory copy.
- **Incremental or deduplicated snapshots.** Every snapshot copies the full
  index directory. There is no shared blob store and no reference counting
  between snapshots.
- **Global cluster state.** Only per-index directories and the manifest are
  written. Index templates, ILM policies, cluster settings, enrich policies,
  transform pipelines and security keys are not captured, and are not restored.
- **Restore rename, per-index settings overrides, and feature states.**
  Rejected with 400, as listed above.
- **`ignore_unavailable`, `include_global_state`, `partial`,
  `include_aliases`.** Not parsed on either verb.
- **Cluster-wide coordination.** Both operations act on the local node's
  `data_dir`.
- **Compression or encryption of the copy.** Files are copied as they are on
  disk.
- **Point-in-time consistency across indices,** and a lock against two
  restores of the same index. Each index copy is made consistent on its own;
  see [What gets copied, and when](#what-gets-copied-and-when). Only the swap
  step of a restore is exclusive per index; two restores can stage the same
  index at the same time, and the later swap wins.
- **Fencing late writers after a restore.** A request that still holds the old
  index handle after the 3-second swap wait can, in principle, still write a
  file into the restored directory by path. Delete fences this case
  (#3274); restore does not yet.
- **Automatic cleanup of an interrupted restore.** See "Crash during a
  restore" above.
- **Object-storage (`storage.backend = "s3"`) awareness.** A snapshot copies
  the node's local index directory; it does not read or write the bucket.

## Related

- [`docs/ARCHITECTURE.md`](./ARCHITECTURE.md) for where the engine, storage and
  API layers sit.
- `CHANGELOG.md` for the rc.10 entry describing the snapshot authorization fix
  and the `indices` parsing fix.
