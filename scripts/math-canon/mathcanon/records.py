"""One structured entry, before cross-source dedupe."""

from __future__ import annotations

from dataclasses import dataclass, field


@dataclass
class Entry:
    source: str
    source_id: str
    title: str
    kind: str
    aliases: list[str] = field(default_factory=list)
    urls: list[str] = field(default_factory=list)
    wikidata_qid: str = ""
    msc_codes: list[str] = field(default_factory=list)
    # source | source-repo | wikidata | work-domain | "" (keyword is applied later)
    msc_method: str = ""
    body: str = ""
    body_policy: str = "locator-only"  # or licensed-excerpt
    record_licence: str = ""
    attribution: str = ""
    # Extra strong title keys (normalized), e.g. the single Wikipedia title a
    # page links as its subject. Not a bag of "see also" links.
    extra_titles: list[str] = field(default_factory=list)
    # Strong non-title keys, e.g. "pm:FermatsLittleTheorem" or "kerodon:000H".
    strong_ids: list[str] = field(default_factory=list)

    def origin_id(self) -> str:
        return f"{self.source}:{self.source_id}"
