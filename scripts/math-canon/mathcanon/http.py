"""Small HTTP client that records the status it actually got.

Successful responses may be cached. Failures are not cached, so a later run
can observe a source that starts answering. Nothing here invents a body when
the network fails.
"""

from __future__ import annotations

import hashlib
import json
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path

USER_AGENT = (
    "xerj-math-canon/1.0 "
    "(open-licence math reference ingest; +https://github.com/xerj-org/xerj)"
)

MAX_BODY = 8 * 1024 * 1024


@dataclass
class Response:
    url: str
    status: int | None
    error: str | None
    body: bytes
    content_type: str
    final_url: str

    def text(self, encoding: str = "utf-8") -> str:
        return self.body.decode(encoding, errors="replace")

    def json(self) -> object | None:
        if self.status != 200 or not self.body:
            return None
        try:
            return json.loads(self.body.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            return None

    def attempt(self) -> dict:
        err = self.error
        if err is None and self.status is not None and self.status >= 400:
            # Keep a short marker of an HTML challenge without storing the page.
            head = self.body[:180].decode("utf-8", errors="replace")
            if "Just a moment" in head:
                err = "cloudflare-challenge"
            elif "Server Error" in head or "502" in head:
                err = "server-error-page"
            else:
                err = f"http-{self.status}"
        return {
            "url": self.url,
            "final_url": self.final_url,
            "http_status": self.status,
            "content_type": self.content_type,
            "bytes": len(self.body),
            "error": err,
        }


class Client:
    def __init__(self, cache_dir: Path | None, timeout: float = 40.0) -> None:
        self.cache_dir = cache_dir
        self.timeout = timeout
        if cache_dir is not None:
            cache_dir.mkdir(parents=True, exist_ok=True)

    def get(self, url: str, *, cache: bool = True, accept: str | None = None) -> Response:
        cached = self._read_cache(url) if cache else None
        if cached is not None:
            return cached
        headers = {"User-Agent": USER_AGENT}
        if accept:
            headers["Accept"] = accept
        req = urllib.request.Request(url, headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as resp:
                body = resp.read(MAX_BODY + 1)
                truncated = len(body) > MAX_BODY
                if truncated:
                    body = body[:MAX_BODY]
                response = Response(
                    url=url,
                    status=getattr(resp, "status", 200),
                    error="body-truncated" if truncated else None,
                    body=body,
                    content_type=resp.headers.get("Content-Type", ""),
                    final_url=resp.geturl(),
                )
        except urllib.error.HTTPError as exc:
            body = exc.read(MAX_BODY + 1)[:MAX_BODY]
            response = Response(
                url=url,
                status=exc.code,
                error=None,
                body=body,
                content_type=exc.headers.get("Content-Type", "") if exc.headers else "",
                final_url=url,
            )
        except Exception as exc:  # noqa: BLE001 — recorded, not hidden
            response = Response(
                url=url,
                status=None,
                error=f"{type(exc).__name__}: {exc}",
                body=b"",
                content_type="",
                final_url=url,
            )
        if cache and response.status == 200 and response.error is None:
            self._write_cache(url, response)
        return response

    def _path(self, url: str) -> Path | None:
        if self.cache_dir is None:
            return None
        digest = hashlib.sha256(url.encode("utf-8")).hexdigest()
        return self.cache_dir / digest

    def _read_cache(self, url: str) -> Response | None:
        path = self._path(url)
        if path is None or not path.exists():
            return None
        try:
            payload = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            return None
        if payload.get("url") != url:
            return None
        return Response(
            url=url,
            status=payload.get("status"),
            error=payload.get("error"),
            body=bytes.fromhex(payload.get("body_hex", "")),
            content_type=payload.get("content_type", ""),
            final_url=payload.get("final_url", url),
        )

    def _write_cache(self, url: str, response: Response) -> None:
        path = self._path(url)
        if path is None:
            return
        payload = {
            "url": url,
            "status": response.status,
            "error": response.error,
            "content_type": response.content_type,
            "final_url": response.final_url,
            "body_hex": response.body.hex(),
        }
        path.write_text(json.dumps(payload), encoding="utf-8")
