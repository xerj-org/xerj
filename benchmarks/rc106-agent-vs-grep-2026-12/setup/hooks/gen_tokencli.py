#!/usr/bin/env python3
"""Settings for the token-CLI hook arms (rc106-token-cli branch).

  python3 -I gen_tokencli.py [OUTDIR]

Writes <mode>-<code|corp>.settings.json for mode in rewrite, prefetch,
prefetch+rewrite. The hook is rewrite-hook.cjs next to this file (a copy of
packaging/npm/xerj/lib/hook.cjs from that branch; the name ends in hook.cjs so
runlib.py hook-settings accepts it); the xerj binary is the token-CLI build.
The arm's allowlist must add Bash(<XERJ>:*) (see tokencli.allowlist.txt):
rewritten commands start with the absolute xerj path, and --permission-mode
dontAsk denies anything not allowed.
"""
import json, os, shlex, sys

NODE = "/home/user/ai/xerj-bench-data/node/current/bin/node"
XERJ = "/home/user/ai/xerj-bench-data/bin/rc106-tokencli/xerj"
URL = "http://127.0.0.1:19206"
LOG = "/home/user/ai/xerj-bench-data/hooks-log/rc106-hooks.jsonl"
HERE = os.path.dirname(os.path.abspath(__file__))
HOOK = os.path.join(HERE, "rewrite-hook.cjs")
out = sys.argv[1] if len(sys.argv) > 1 else HERE
for name, prefix in (("code", "ax"), ("corp", "corp")):
    for mode in ("rewrite", "prefetch", "prefetch+rewrite"):
        args = [NODE, HOOK, "--mode", mode.replace("+", ","), "--url", URL, "--prefix", prefix,
                "--xerj-cmd", XERJ, "--grep", "compact", "--budget", "1500", "--cap", "1400", "--k", "6"]
        hook = {"type": "command", "command": f"XERJ_HOOKS_LOG={shlex.quote(LOG)} " + " ".join(shlex.quote(a) for a in args),
                "timeout": 6}
        h = {"SessionStart": [{"hooks": [hook]}]}
        if "rewrite" in mode:
            h["PreToolUse"] = [{"matcher": "Bash", "hooks": [hook]}]
            h["PostToolUse"] = [{"matcher": "Grep", "hooks": [hook]}]
        if "prefetch" in mode:
            h["UserPromptSubmit"] = [{"hooks": [hook]}]
        fn = os.path.join(out, f"{mode}-{name}.settings.json")
        with open(fn, "w") as f:
            json.dump({"hooks": h}, f, indent=2); f.write("\n")
        print(fn)
