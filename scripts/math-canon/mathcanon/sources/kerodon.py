"""Kerodon tags (kerodon.net), the Stacks-style structure of Jacob Lurie's notes.

Kerodon's about page names Jacob Lurie as the author and does not grant an
open licence. robots.txt allows ``/tag/`` except citation pages. This adapter
stores the tag, the environment kind, the identifier label, and the section
heading. It does not store the sentence that follows the identifier.

The section heading is the page's ``h1`` text (a structural title such as
"Simplicial Sets"), not a paragraph.
"""

from __future__ import annotations

import html as html_lib
import re
from collections import deque
from concurrent.futures import ThreadPoolExecutor

from ..http import Client
from ..records import Entry

HOME = "https://kerodon.net/"
ROOT = "https://kerodon.net/tag/0000"
WANTED = {"theorem", "lemma", "proposition", "corollary", "conjecture", "definition"}

_TAG = re.compile(r"/tag/([0-9A-Z]{4})(?![0-9A-Z])")
_ARTICLE = re.compile(
    r'<article class="(env-[a-z0-9-]+)" id="([0-9A-Z]{4})">(.*?)</article>',
    re.S,
)
_IDENT = re.compile(r'<a class="environment-identifier"[^>]*>(.*?)</a>', re.S)
_H1 = re.compile(r'<h1[^>]*class="([^"]*)"[^>]*>(.*?)</h1>', re.S)


def html_text(fragment: str) -> str:
    text = re.sub(r"<[^>]+>", " ", fragment)
    text = html_lib.unescape(text)
    return re.sub(r"\s+", " ", text).strip()


def _kind(class_name: str) -> str:
    return class_name.split("-", 1)[-1].lower()


def parse_tag_page(page_html: str) -> tuple[str, list[dict]]:
    """Return ``(section heading, environments)``.

    Each environment dict has ``tag``, ``kind``, ``label``, ``wanted``.
    ``label`` is the identifier anchor only.
    """
    heading = ""
    h1 = _H1.search(page_html)
    if h1:
        heading = html_text(h1.group(2))[:200]
    found: list[dict] = []
    seen: set[str] = set()
    for class_name, tag, inner in _ARTICLE.findall(page_html):
        kind = _kind(class_name)
        ident = _IDENT.search(inner)
        label = html_text(ident.group(1)) if ident else kind
        # The anchor ends before the statement. Guard anyway.
        if len(label) > 180:
            label = label[:180].rsplit(" ", 1)[0]
        if tag in seen:
            continue
        seen.add(tag)
        found.append(
            {
                "tag": tag,
                "kind": kind,
                "label": label,
                "wanted": kind in WANTED,
            }
        )
    if h1:
        h1_kind = _kind(h1.group(1))
        # The page's own tag, when the h1 is itself a theorem-like environment
        # and the article list did not already include it.
        own = _TAG.search(page_html[h1.start() : h1.start() + 400])
        # Prefer the data-tag inside the h1.
        data = re.search(r'data-tag="([0-9A-Z]{4})"', h1.group(2))
        own_tag = data.group(1) if data else (own.group(1) if own else "")
        if own_tag and own_tag not in seen and h1_kind in WANTED:
            found.append(
                {
                    "tag": own_tag,
                    "kind": h1_kind,
                    "label": heading or h1_kind,
                    "wanted": True,
                }
            )
    return heading, found


def discover_tags(page_html: str) -> list[str]:
    seen: list[str] = []
    known: set[str] = set()
    for tag in _TAG.findall(page_html):
        if tag not in known:
            known.add(tag)
            seen.append(tag)
    return seen


def entry_for(env: dict, section: str) -> Entry:
    label = env["label"] or env["kind"]
    title = label
    if section and section not in label:
        title = f"{label} — {section}"[:240]
    url = f"https://kerodon.net/tag/{env['tag']}"
    body = (
        f"Kerodon tag {env['tag']}. Kind: {env['kind']}. Label: {label}. "
        f"Section: {section or 'unknown'}. URL: {url}"
    )
    return Entry(
        source="kerodon",
        source_id=env["tag"],
        title=title,
        kind=env["kind"],
        urls=[url],
        msc_codes=["18-XX"],
        msc_method="work-domain",
        body=body,
        body_policy="locator-only",
        record_licence="kerodon-all-rights-reserved",
        attribution=(
            "Kerodon by Jacob Lurie. No open licence is stated on "
            "https://kerodon.net/about. Locator only; statement text is not stored."
        ),
        strong_ids=[f"kerodon:{env['tag']}"],
    )


def ingest(client: Client, jobs: int = 4, page_cap: int = 25000) -> tuple[list[Entry], dict]:
    robots = client.get("https://kerodon.net/robots.txt", cache=False)
    attempts = [robots.attempt()]
    if robots.status == 200 and re.search(r"(?m)^Disallow:\s*/\s*$", robots.text()):
        return [], {
            "outcome": "blocked",
            "licence": None,
            "licence_note": "robots.txt disallows the whole site; no pages were fetched.",
            "access": {"outcome": "blocked", "attempts": attempts},
            "raw_count": 0,
            "theorem_like_count": 0,
        }
    seeds = [ROOT, HOME]
    queue: deque[str] = deque()
    queued: set[str] = set()
    for url in seeds:
        response = client.get(url, cache=True)
        attempts.append(response.attempt())
        if response.status != 200:
            continue
        for tag in discover_tags(response.text()):
            if tag not in queued:
                queued.add(tag)
                queue.append(tag)
    if not queue and all(item.get("http_status") != 200 for item in attempts[1:]):
        return [], {
            "outcome": "blocked",
            "licence": None,
            "licence_note": "Kerodon did not return a tag index. No entries were created.",
            "access": {"outcome": "blocked", "attempts": attempts},
            "raw_count": 0,
            "theorem_like_count": 0,
        }

    pages: dict[str, str] = {}
    errors = 0
    error_samples: list[str] = []
    complete = True

    def fetch(tag: str) -> tuple[str, object]:
        url = f"https://kerodon.net/tag/{tag}"
        # Citation URLs are disallowed by robots.txt and are not requested.
        return tag, client.get(url, cache=True)

    workers = max(1, jobs)
    while queue and len(pages) < page_cap:
        batch: list[str] = []
        while queue and len(batch) < workers * 4 and len(pages) + len(batch) < page_cap:
            batch.append(queue.popleft())
        with ThreadPoolExecutor(max_workers=workers) as pool:
            for tag, response in pool.map(fetch, batch):
                if response.status != 200:
                    errors += 1
                    if len(error_samples) < 8:
                        error_samples.append(f"{response.status} {response.error or ''} /tag/{tag}")
                    continue
                text = response.text()
                pages[tag] = text
                for found in discover_tags(text):
                    # Do not stop discovering at the fetch cap. Tags past the
                    # cap stay queued so `complete` is false instead of a
                    # silent drop that looks like a finished crawl.
                    if found not in queued:
                        queued.add(found)
                        queue.append(found)
    if queue:
        complete = False

    environments: dict[str, dict] = {}
    sections: dict[str, str] = {}
    raw_envs = 0
    for tag, text in pages.items():
        section, found = parse_tag_page(text)
        for env in found:
            raw_envs += 1
            previous = environments.get(env["tag"])
            if previous is None:
                environments[env["tag"]] = env
                sections[env["tag"]] = section
            elif not previous["label"] and env["label"]:
                environments[env["tag"]] = env
                sections[env["tag"]] = section or sections.get(env["tag"], "")
    entries = [
        entry_for(env, sections.get(env["tag"], ""))
        for env in environments.values()
        if env["wanted"]
    ]
    entries.sort(key=lambda entry: entry.source_id)
    # raw_count counts distinct environment tags of every kind, not chapter
    # pages. theorem_like_count is the six requested kinds.
    return entries, {
        "outcome": "ok" if complete else "partial",
        "complete": complete,
        "licence": "kerodon-all-rights-reserved",
        "licence_note": (
            "https://kerodon.net/about identifies Kerodon as an online textbook "
            "by Jacob Lurie and states no open licence. Records are tag, kind, "
            "identifier, section heading, and URL. Statement sentences are not stored. "
            "Every entry is filed under MSC 18-XX with method work-domain because "
            "Kerodon is a textbook on categorical homotopy theory and tags do not "
            "carry per-item MSC codes."
        ),
        "access": {"outcome": "ok" if complete else "partial", "attempts": attempts[:6]},
        "raw_count": len(environments),
        "theorem_like_count": len(entries),
        "environment_mentions": raw_envs,
        "pages_fetched": len(pages),
        "pages_queued": len(queued),
        "page_cap": page_cap,
        "fetch_errors": errors,
        "fetch_error_samples": error_samples,
        "robots": "Disallow: /changes, /recent-comments, /tag/*/cite — tag pages are allowed",
    }
