"""Shared utilities for the XERJ Neon All-Use-Cases cold validation suite.

Follows scripts/bench/README.md discipline:
- Private loopback ports (never :9200), throwaway data dirs cleaned on exit.
- XERJ_DISABLE_QUERY_CACHE=1, XERJ_DISABLE_FEEDBACK=true, XERJ_NO_AUTOSTART=1.
- Verifies xerj_query_cache_hits == 0 on every timed throwaway node via /v1/metrics.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import socket
import statistics
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any


def clean_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = dict(os.environ)
    env["XERJ_DISABLE_FEEDBACK"] = "true"
    env["XERJ_NO_AUTOSTART"] = "1"
    env["XERJ_DISABLE_QUERY_CACHE"] = "1"
    if extra:
        env.update(extra)
    return env


def port_range() -> tuple[int, int]:
    """Loopback ports the suite may use: `NEON_SUITE_PORTS=LO-HI` (run.py --ports)."""
    raw = os.environ.get("NEON_SUITE_PORTS", "29710-31900")
    lo, _, hi = raw.partition("-")
    return int(lo), int(hi or lo)


def pick_free_port_triple() -> int:
    """Find a free port p such that p, p+1, p+2 are all bindable on 127.0.0.1."""
    lo, hi = port_range()
    for base in range(lo, hi - 2, 3):
        sockets = []
        ok = True
        for p in (base, base + 1, base + 2):
            s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                s.bind(("127.0.0.1", p))
                sockets.append(s)
            except OSError:
                ok = False
                break
        for s in sockets:
            s.close()
        if ok:
            return base
    raise RuntimeError("Could not find free loopback port triple")


def http_json(
    url: str,
    method: str = "GET",
    body: Any = None,
    timeout: float = 30.0,
    raw_body: bytes | None = None,
    content_type: str = "application/json",
) -> tuple[int, Any, int, int]:
    """Return (status_code, parsed_json_or_text, elapsed_ms, response_bytes)."""
    data = raw_body
    if data is None and body is not None:
        data = json.dumps(body).encode("utf-8")
    headers = {}
    if data is not None:
        headers["content-type"] = content_type
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    t0 = time.monotonic()
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read()
            ms = int((time.monotonic() - t0) * 1000)
            status = resp.status
    except urllib.error.HTTPError as e:
        raw = e.read()
        ms = int((time.monotonic() - t0) * 1000)
        status = e.code
    nbytes = len(raw)
    text = raw.decode("utf-8", errors="replace")
    try:
        parsed = json.loads(text) if text.strip() else {}
    except Exception:
        parsed = text
    return status, parsed, ms, nbytes


def run_cli(
    xerj_bin: str,
    args: list[str],
    cwd: str | Path | None = None,
    timeout: float = 30.0,
    extra_env: dict[str, str] | None = None,
    stdin_text: str | None = None,
) -> dict[str, Any]:
    env = clean_env(extra_env)
    t0 = time.monotonic()
    p = subprocess.run(
        [xerj_bin, *args],
        cwd=str(cwd) if cwd else None,
        input=stdin_text,
        capture_output=True,
        text=True,
        timeout=timeout,
        env=env,
    )
    ms = int((time.monotonic() - t0) * 1000)
    return {
        "rc": p.returncode,
        "stdout": p.stdout or "",
        "stderr": p.stderr or "",
        "ms": ms,
        "bytes": len((p.stdout or "").encode("utf-8")),
    }


def parse_trace_stderr(stderr: str) -> dict[str, Any]:
    """Parse XERJ_TRACE_STAGES=1 stderr lines."""
    stages: list[dict[str, Any]] = []
    literal_walks = 0
    vector_gets = 0
    semantic_bytes: list[int] = []
    deepen_bytes: list[int] = []
    for line in stderr.splitlines():
        if not line.startswith("xerj-trace"):
            continue
        m = re.match(r"xerj-trace\s+\+(\d+)\s+ms\s+(\d+)\s+ms\s+(\S+)\s*(.*)", line)
        if not m:
            continue
        start_ms, dur_ms, name, note = int(m.group(1)), int(m.group(2)), m.group(3), m.group(4).strip()
        stages.append({"start_ms": start_ms, "ms": dur_ms, "name": name, "note": note})
        if name == "literal-walk":
            literal_walks += 1
        elif name == "http" and "_xerj_vectors" in note:
            vector_gets += 1
        elif name == "http" and "GET /" in note and "/_settings" not in note and "/v1/" not in note and "q=" not in note:
            # In candidate 3, vector GET trace lines truncate right before /_xerj_vectors
            if "," in note or "docs" in note:
                vector_gets += 1
        if name == "http" and "q=semantic" in note:
            bm = re.search(r"bytes=(\d+)", note)
            if bm:
                semantic_bytes.append(int(bm.group(1)))
        if name == "http" and "ignore_unavailable=true" in note:
            bm = re.search(r"bytes=(\d+)", note)
            if bm:
                deepen_bytes.append(int(bm.group(1)))
    return {
        "stages": stages,
        "literal_walks": literal_walks,
        "vector_gets": vector_gets,
        "semantic_max_bytes": max(semantic_bytes) if semantic_bytes else 0,
        "semantic_total_bytes": sum(semantic_bytes),
        "deepen_total_bytes": sum(deepen_bytes),
    }


def mcp_stdio_calls(
    xerj_bin: str,
    url: str,
    calls: list[dict[str, Any]],
    extra_args: list[str] | None = None,
    timeout: float = 20.0,
    extra_env: dict[str, str] | None = None,
) -> list[dict[str, Any]]:
    """Send initialize + notifications/initialized + custom JSON-RPC requests to `xerj mcp`."""
    msgs = [
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "neon-suite", "version": "1.0"},
            },
        },
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
    ]
    for idx, c in enumerate(calls, start=2):
        msgs.append({"jsonrpc": "2.0", "id": idx, **c})
    stdin_payload = "\n".join(json.dumps(m) for m in msgs) + "\n"
    res = run_cli(
        xerj_bin,
        ["mcp", "--url", url, *(extra_args or [])],
        stdin_text=stdin_payload,
        extra_env=extra_env,
        timeout=timeout,
    )
    replies = []
    for line in res["stdout"].splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            replies.append(json.loads(line))
        except Exception:
            pass
    return replies


def pct(vals: list[float | int], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    k = (len(s) - 1) * (p / 100.0)
    lo = int(k)
    hi = min(lo + 1, len(s) - 1)
    return round(s[lo] + (s[hi] - s[lo]) * (k - lo), 1)


def median(vals: list[float | int]) -> float:
    return round(float(statistics.median(vals)), 1) if vals else 0.0


@dataclass
class ThrowawayNode:
    xerj_bin: str
    embed_mode: str = "lexical"  # "lexical" | "neural" | "auto"
    extra_env: dict[str, str] = field(default_factory=dict)
    keep: bool = False
    port: int = field(init=False)
    url: str = field(init=False)
    rest_url: str = field(init=False)
    tmpdir: Path = field(init=False)
    proc: subprocess.Popen | None = field(default=None, init=False)
    log_handle: Any = field(default=None, init=False)

    def __enter__(self) -> "ThrowawayNode":
        self.port = pick_free_port_triple()
        self.url = f"http://127.0.0.1:{self.port}"
        self.rest_url = f"http://127.0.0.1:{self.port + 1}"
        self.tmpdir = Path(tempfile.mkdtemp(prefix="xerj-neon-node-"))
        data_dir = self.tmpdir / "data"
        data_dir.mkdir(parents=True, exist_ok=True)
        cfg = self.tmpdir / "node.toml"
        cfg.write_text(
            f'[server]\n'
            f'es_compat_port = {self.port}\n'
            f'rest_port = {self.port + 1}\n'
            f'grpc_port = {self.port + 2}\n'
            f'bind_address = "127.0.0.1"\n'
            f'data_dir = "{data_dir}"\n',
            encoding="utf-8",
        )
        self.log_handle = open(self.tmpdir / "node.log", "w")
        args = [self.xerj_bin, "--config", str(cfg), "--insecure"]
        # `NEON_SUITE_EMBED_MODE` (run.py --embed-mode) overrides every node's
        # mode, e.g. `lexical` on a host where no model may load.
        embed_mode = os.environ.get("NEON_SUITE_EMBED_MODE") or self.embed_mode
        if embed_mode:
            args += ["--embed-mode", embed_mode]
        self.proc = subprocess.Popen(
            args,
            stdout=self.log_handle,
            stderr=subprocess.STDOUT,
            env=clean_env(self.extra_env),
        )
        deadline = time.monotonic() + 30.0
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                self.log_handle.flush()
                tail = (self.tmpdir / "node.log").read_text(errors="replace")[-1200:]
                raise RuntimeError(f"Throwaway node exited early ({self.proc.returncode}):\n{tail}")
            try:
                st, _, _, _ = http_json(f"{self.url}/health/live", timeout=1.0)
                if st == 200:
                    # Trigger embedder identity check up front so model load isn't billed to query 1
                    http_json(f"{self.url}/v1/embedding/identity", timeout=30.0)
                    return self
            except Exception:
                time.sleep(0.15)
        raise RuntimeError(f"Timed out waiting for throwaway node on {self.url}")

    def query_cache_hits(self) -> int | None:
        """Read xerj_query_cache_hits from /v1/metrics (scripts/bench/README.md guard)."""
        for base in (self.rest_url, self.url):
            try:
                st, body, _, _ = http_json(f"{base}/v1/metrics", timeout=3.0)
                if st == 200 and isinstance(body, str):
                    total = 0
                    found = False
                    for line in body.splitlines():
                        if line.startswith("xerj_query_cache_hits"):
                            parts = line.split()
                            if len(parts) >= 2:
                                total += int(float(parts[-1]))
                                found = True
                    if found:
                        return total
            except Exception:
                continue
        return None

    def __exit__(self, exc_type, exc, tb) -> None:
        if self.proc is not None:
            try:
                self.proc.terminate()
                self.proc.wait(timeout=5)
            except Exception:
                self.proc.kill()
        if self.log_handle is not None:
            try:
                self.log_handle.close()
            except Exception:
                pass
        if not self.keep and self.tmpdir.exists():
            shutil.rmtree(self.tmpdir, ignore_errors=True)
