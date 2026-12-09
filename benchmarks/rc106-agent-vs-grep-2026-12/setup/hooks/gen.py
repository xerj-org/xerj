#!/usr/bin/env python3
"""Generate `claude --settings` files for the XERJ hook arms.

  python3 -I gen.py OUTDIR URL NAME:PREFIX[,NAME:PREFIX...] [--log FILE]

Writes OUTDIR/<mode>-<NAME>[-cli].settings.json for mode in hint, augment,
redirect. The -cli variants name the `xerj search`/`xerj def` CLI (absolute
binary path) instead of the MCP server "xerj"; augment-<NAME>-plain names
no tool at all (for an arm with neither the MCP server nor the CLI allowed). The hook script is the hook.cjs
next to this file; node is the absolute path below (the runner's env -i PATH has
no node). No other setting is touched, so --setting-sources/--strict-mcp-config
/--allowedTools of the runner stay in force.
"""
import json, os, shlex, sys

NODE = "/home/user/ai/xerj-bench-data/node/current/bin/node"
XERJ = "/home/user/ai/xerj-bench-data/bin/rc106/xerj"
HOOK = os.path.join(os.path.dirname(os.path.abspath(__file__)), "hook.cjs")
MATCH = {"hint": ("PreToolUse", "Grep|Glob|Read"), "augment": ("PostToolUse", "Grep|Glob|Bash"),
         "redirect": ("PreToolUse", "Grep|Glob")}

def main():
    out, url, pairs = sys.argv[1], sys.argv[2], sys.argv[3]
    log = sys.argv[sys.argv.index("--log") + 1] if "--log" in sys.argv else None
    os.makedirs(out, exist_ok=True)
    for pair in pairs.split(","):
        name, prefix = pair.split(":")
        for mode, (event, matcher) in MATCH.items():
            for cli in (False, True, "plain") if mode == "augment" else (False, True):
                args = [NODE, HOOK, "--mode", mode, "--url", url, "--prefix", prefix]
                args += ["--xerj-cmd", "-"] if cli == "plain" else ["--xerj-cmd", XERJ] if cli else ["--mcp", "xerj"]
                if mode == "redirect":
                    args += ["--max-redirects", "2"]
                cmd = " ".join(shlex.quote(a) for a in args)
                if log:
                    cmd = f"XERJ_HOOKS_LOG={shlex.quote(log)} {cmd}"
                hook = {"type": "command", "command": cmd, "timeout": 3}
                doc = {"hooks": {"SessionStart": [{"hooks": [hook]}],
                                 event: [{"matcher": matcher, "hooks": [hook]}]}}
                fn = os.path.join(out, f"{mode}-{name}{'-plain' if cli == 'plain' else '-cli' if cli else ''}.settings.json")
                with open(fn, "w") as f:
                    json.dump(doc, f, indent=2); f.write("\n")
                print(fn)

main()
