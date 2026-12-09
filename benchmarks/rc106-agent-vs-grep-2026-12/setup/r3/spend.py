#!/usr/bin/env python3
"""Sum total_cost_usd of every result event under the given dirs (kept, failed, partial, all sessions)."""
import json, glob, os, sys, collections
tot = 0.0; by = collections.Counter(); n = collections.Counter()
for root in sys.argv[1:]:
    for f in glob.glob(os.path.join(root, "**", "*.jsonl"), recursive=True) + glob.glob(os.path.join(root, "**", ".partial", "*.jsonl"), recursive=True):
        c = 0.0
        for l in open(f, errors="replace"):
            if '"type":"result"' in l:
                try: c += json.loads(l).get("total_cost_usd") or 0
                except Exception: pass
        if not c: continue
        b = os.path.basename(f); agent = b.split("__")[0]
        tot += c; by[agent] += c; n[agent] += 1
print(f"total ${tot:.2f}  " + "  ".join(f"{k}: ${v:.2f} ({n[k]} files)" for k, v in sorted(by.items())))
