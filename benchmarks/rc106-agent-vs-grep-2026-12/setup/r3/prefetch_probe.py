#!/usr/bin/env python3
"""Round 3: run the pinned product hook (prefetch mode) once per benchmark prompt, outside any
agent session, and log what it did.

  python3 -I setup/r3/prefetch_probe.py warm|cold OUT.jsonl [--prefetch-ms MS]

warm: the exact prompt of every qa / corp_qa / code_edit2 / ref_code record (grep-arm prompt =
      the cand-prefetch* prompt), so the node's query-embedding cache (xerj-ai embedder.rs
      QueryEmbeddingCache, process-wide, no switch) holds every benchmark prompt before the
      matrix: every treatment run then sees the same (warm) path, whatever its position.
cold: the same prompts with a unique token appended (a cache miss), with the product budget
      (3000 ms): the latency and firing a real, never-seen prompt gets on this node and load.
"""
import json, os, subprocess, sys, time, uuid
BENCH = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
NODE = "/home/user/ai/xerj-bench-data/node/current/bin/node"
HOOK = os.path.join(BENCH, "setup/hooks/r3/xerj-hooks/hook.cjs")
XERJ = "/home/user/ai/xerj-bench-data/bin/rc106-cand/xerj"
URL = "http://127.0.0.1:19260"
CORPUS = "/home/user/ai/xerj-bench-data/corpus/xerj-6dc137b19"
CORP = "/home/user/ai/xerj-bench-data/corpus/corp-brain-6dc137b19"
PEERS = "/home/user/ai/xerj-bench-data/corpus/ref-peers-2026-12-08"
SUITES = [("qa", "questions.jsonl", "ax", CORPUS), ("corp_qa", "corp/questions_corp.jsonl", "corp", CORP),
          ("code_edit2", "code_edit2/tasks.jsonl", "ax", CORPUS), ("ref_code", "ref_code/tasks.jsonl", "ref", PEERS)]
mode, out = sys.argv[1], sys.argv[2]
ms = sys.argv[sys.argv.index("--prefetch-ms") + 1] if "--prefetch-ms" in sys.argv else ("15000" if mode == "warm" else "3000")
env = dict(os.environ, XERJ_DISABLE_FEEDBACK="true")
with open(out, "a") as f:
    for suite, rel, prefix, cwd in SUITES:
        for line in open(os.path.join(BENCH, rel)):
            if not line.strip():
                continue
            qid = json.loads(line)["id"]
            prompt = subprocess.run(["python3", "-I", os.path.join(BENCH, "runlib.py"), "prompt", suite,
                                     os.path.join(BENCH, rel), qid, "claude-haiku", "grep", "main"],
                                    capture_output=True, text=True, env=env).stdout
            if mode == "cold":
                prompt += f" zz{uuid.uuid4().hex[:10]}"
            ev = {"hook_event_name": "UserPromptSubmit", "prompt": prompt, "cwd": cwd,
                  "session_id": "probe-" + uuid.uuid4().hex}
            logf = out + ".hooklog"
            t0 = time.time()
            r = subprocess.run([NODE, HOOK, "--mode", "prefetch", "--url", URL, "--prefix", prefix,
                                "--xerj-cmd", XERJ, "--prefetch-ms", ms], input=json.dumps(ev),
                               capture_output=True, text=True, env=dict(env, XERJ_HOOKS_LOG=logf))
            wall = (time.time() - t0) * 1000
            last = open(logf).read().strip().splitlines()[-1]
            m = json.loads(last)
            rec = {"mode": mode, "suite": suite, "qid": qid, "prefix": prefix, "outcome": m.get("outcome"),
                   "hook_ms": m.get("ms"), "wall_ms": round(wall, 1), "bytes": m.get("bytes"),
                   "prefetch_ms_budget": int(ms), "ts": m.get("ts")}
            f.write(json.dumps(rec) + "\n"); f.flush()
            print(suite, qid, rec["outcome"], rec["hook_ms"] and round(rec["hook_ms"]), rec["bytes"])
