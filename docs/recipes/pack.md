# Export query-aware context

`xerj pack "<question>" [--prefix <index> | --corpus <slug>] [--max-tokens N] [--format md|xml] [-o file]`

The command exports evidence already indexed on the configured node. Ranking
and passage selection reuse search infrastructure; the default search is
lexical, not neural. The document contains the question, scope, UTC date,
`made with xerj`, admitted paths, snippets, source identities and locations.
Versions are the index document `_version` when returned, not a filesystem or
Git revision; Hub scope additionally carries the pack pin. Unknown ranges stay
unknown; a match line is not a snippet's start line. Multiline symbol
declarations use an unambiguous indexed name position to derive their origin;
otherwise only the opaque record locator is shown.
Truncated snippets are marked, and their line ranges describe only admitted text.
Exact duplicate line spans are suppressed conservatively; overlapping and unknown spans survive.
Tree entries and Markdown metadata quote control characters; XML attributes preserve
them with character references instead of normalizing source identities.

The estimator is `ceil(final UTF-8 bytes / 4)`, including escaping, metadata,
formatting and the accounting footer. Defaults: 8000 estimated tokens; accepted
range: 32–1000000. The mandatory envelope and some evidence must fit. This is
not a tokenizer guarantee: actual model counts, particularly for CJK and emoji,
can differ. Evidence is trimmed before serialization, never by cutting markup.

Stdout contains only the artifact. Diagnostics go to stderr. `-o` stages beside
the destination, syncs it and publishes without replacement. Existing paths,
including dangling symlinks, are refused; a concurrent writer cannot be replaced.
Publication failure drops staging. Exit 0 means an artifact; 1 means empty results
or an operational failure; 2 means invalid arguments or insufficient budget.

## Privacy and network behavior

Local mode uses only the configured node (`--url` / `XERJ_URL`) and existing
loopback API-key discovery (`--api-key` / `XERJ_API_KEY`). The node must be running.
There is no automatic local-to-Hub routing. Explicit `--corpus` reads an already
verified, restored cached pack using the existing ledger, pin and licence rules.
Without `--url` or `XERJ_URL`, it uses the pull ledger's recorded loopback node.
A remote recorded node requires an explicit URL. It does not download, restore,
start a node, contact a hosted Hub or update LRU state. Pull a pack explicitly through the normal Hub commands first. Excluded
licences are refused; approach-only material carries a read-do-not-copy warning.

Retrieved source paths are never reopened for content. Local staleness checking
may inspect catalog metadata and file modification times. Export does not send
feedback. Questions and evidence are sent to the selected node; normal configured
proxy/TLS rules apply. HTTP redirects are refused; select the final node URL explicitly. The output contains source paths and indexed text, which
may itself contain private information or secrets. Review it before sharing.
Credentials and arbitrary response fields are not document metadata.

Export limits include 16 MiB per decompressed JSON response, 256 hits in a primary search response,
50 admitted candidates, JSON depth 64, 65536 structural JSON markers before
value allocation, and 1 MiB per snippet or Hub window input. Ranking inputs
are capped at 65536 lines and checked for range overflow before shared ranking. Secondary symbol and catalog responses
share the byte and metadata limits. Questions are limited to 16384
UTF-8 bytes, source metadata fields to 4096 bytes, paths to 1024 bytes and 32
components, and output to 4000000 bytes.
An oversized or malformed response is an error, not an empty result.

## Isolated source-built demonstration

Run from the repository root after a scoped release build. This block uses a
private temporary directory, synthetic data and a temporary loopback node. It
removes only its own files and stops only its own child process. The chosen port
can race another process; readiness verifies the node reports the child PID
before indexing anything. Failed readiness stops the demonstration.

```bash
set -euo pipefail
export XERJ_DISABLE_FEEDBACK=true XERJ_NO_AUTOSTART=1
bin="$PWD/engine/target/release/xerj"
test -x "$bin"
scratch=$(mktemp -d)
mkdir "$scratch/home"
server_pid=
cleanup() {
  if [ -n "$server_pid" ]; then
    kill "$server_pid" 2>/dev/null || true
    wait "$server_pid" 2>/dev/null || true
  fi
  rm -rf "$scratch"
}
trap cleanup EXIT
port=$(python3 - <<'PY'
import socket
for port in range(19400, 19900, 3):
    sockets = []
    try:
        for p in range(port, port + 3):
            s = socket.socket(); sockets.append(s); s.bind(('127.0.0.1', p))
        print(port)
        break
    except OSError:
        pass
    finally:
        for s in sockets: s.close()
else:
    raise SystemExit('no free port triple')
PY
)
export XERJ_URL="http://127.0.0.1:$port"
env -u XERJ_API_KEY -u XERJ_AUTH HOME="$scratch/home" XERJ_CODE_HOME="$scratch/code" XERJ_HUB_HOME="$scratch/hub" "$bin" --insecure --port "$port" --data-dir "$scratch/node" >"$scratch/node.log" 2>&1 &
server_pid=$!
ready=0
for attempt in $(seq 1 240); do
  if curl -fsS -m 1 "$XERJ_URL/_cluster/health" >/dev/null 2>&1 &&
     curl -fsS -m 1 "$XERJ_URL/_nodes" 2>/dev/null |
       python3 -c 'import json,sys; nodes=json.load(sys.stdin)["nodes"].values(); assert {n.get("process",{}).get("id") for n in nodes} == {int(sys.argv[1])}' "$server_pid" 2>/dev/null; then
    ready=1; break
  fi
  kill -0 "$server_pid"
  sleep 0.25
done
test "$ready" -eq 1
mkdir "$scratch/source"
printf 'pub struct Cache { pub capacity: usize }\n' >"$scratch/source/cache.rs"
env -u XERJ_API_KEY -u XERJ_AUTH HOME="$scratch/home" XERJ_CODE_HOME="$scratch/code" XERJ_HUB_HOME="$scratch/hub" "$bin" autoindex "$scratch/source" --url "$XERJ_URL" --prefix pack-demo --state-dir "$scratch/state" --no-graph --progress none
env -u XERJ_API_KEY -u XERJ_AUTH HOME="$scratch/home" XERJ_CODE_HOME="$scratch/code" XERJ_HUB_HOME="$scratch/hub" "$bin" pack 'Cache capacity' --prefix pack-demo --format md --max-tokens 1000 -o "$scratch/context.md"
env -u XERJ_API_KEY -u XERJ_AUTH HOME="$scratch/home" XERJ_CODE_HOME="$scratch/code" XERJ_HUB_HOME="$scratch/hub" "$bin" pack 'Cache capacity' --prefix pack-demo --format xml --max-tokens 1000 -o "$scratch/context.xml"
python3 - "$scratch" <<'PY'
import pathlib, re, sys, xml.etree.ElementTree as ET
root = pathlib.Path(sys.argv[1])
for name in ('context.md', 'context.xml'):
    raw = (root / name).read_bytes()
    count = (len(raw) + 3) // 4
    assert count <= 1000
    if name.endswith('.xml'):
        tree = ET.fromstring(raw)
        assert tree.tag == 'xerj_pack'
        assert int(tree.find('summary').attrib['estimated_tokens']) == count
    else:
        assert int(re.search(rb'estimated tokens: (\d+)', raw).group(1)) == count
    print(name, len(raw), 'bytes;', count, 'estimated tokens; valid')
PY
cat "$scratch/context.md" "$scratch/context.xml"
cp "$scratch/context.md" "$scratch/original.md"
if env -u XERJ_API_KEY -u XERJ_AUTH HOME="$scratch/home" XERJ_CODE_HOME="$scratch/code" XERJ_HUB_HOME="$scratch/hub" "$bin" pack 'Cache capacity' --prefix pack-demo -o "$scratch/context.md"; then
  exit 1
fi
cmp "$scratch/original.md" "$scratch/context.md"
status=0
env -u XERJ_API_KEY -u XERJ_AUTH HOME="$scratch/home" XERJ_CODE_HOME="$scratch/code" XERJ_HUB_HOME="$scratch/hub" "$bin" pack 'Cache capacity' --prefix pack-demo --max-tokens 32 -o "$scratch/tiny.md" || status=$?
test "$status" -eq 2
test ! -e "$scratch/tiny.md"
echo 'no-clobber and insufficient-budget negative controls passed'
```

The syntax, estimator, limits and exits above are implementation decisions for
issue #3861; they are not attributed to informal maintainer approval.
