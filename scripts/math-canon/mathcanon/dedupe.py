"""Cross-source identity.

Strong keys always merge: Wikidata QID, normalized canonical title, a
PlanetMath canonical name, a Kerodon tag, and a single subject cross-link.

Aliases are weak. They merge only when the two clusters do not already carry
disjoint Wikidata QIDs. ``\\pmrelated`` is not an alias and is not a key:
"related" is not "same theorem".
"""

from __future__ import annotations

from collections import defaultdict

from .msc import Catalog
from .normalize import normalize_title, usable_title_key
from .records import Entry

TITLE_PRIORITY = ("wikipedia", "planetmath", "nlab", "proofwiki", "eom", "kerodon")
KIND_PRIORITY = ("planetmath", "wikipedia", "proofwiki", "eom", "nlab", "kerodon")
MSC_PRIORITY = ("source", "source-repo", "wikidata")

RECORD_KEYS = (
    "aliases",
    "attribution",
    "body",
    "body_policy",
    "id",
    "kind",
    "msc_branch",
    "msc_codes",
    "msc_method",
    "origin_ids",
    "origin_sources",
    "qid_conflict",
    "record_licence",
    "title",
    "urls",
    "wikidata_qid",
)


def _qid_token(qid: str) -> str:
    qid = qid.strip().upper()
    if len(qid) >= 2 and qid[0] == "Q" and qid[1:].isdigit():
        return qid
    return ""


def strong_keys(entry: Entry) -> list[str]:
    keys: list[str] = []
    qid = _qid_token(entry.wikidata_qid)
    if qid:
        keys.append(f"qid:{qid}")
    norm = normalize_title(entry.title)
    if usable_title_key(norm):
        keys.append(f"title:{norm}")
    for extra in entry.extra_titles:
        extra_norm = normalize_title(extra)
        if usable_title_key(extra_norm):
            keys.append(f"title:{extra_norm}")
    for strong in entry.strong_ids:
        token = strong.strip()
        if token:
            keys.append(token)
    # de-dupe, stable
    seen: set[str] = set()
    out: list[str] = []
    for key in keys:
        if key not in seen:
            seen.add(key)
            out.append(key)
    return out


def weak_alias_keys(entry: Entry) -> list[str]:
    """Normalized aliases that may name the same entry as someone else's title.

    The returned strings are title-key suffixes (``title:{norm}``). They are
    applied only in the weak pass, so a QID disagreement can still veto them.
    """
    own = normalize_title(entry.title)
    out: list[str] = []
    seen: set[str] = set()
    for alias in entry.aliases:
        norm = normalize_title(alias)
        if not usable_title_key(norm) or norm == own or norm in seen:
            continue
        seen.add(norm)
        out.append(norm)
    return out


class _UnionFind:
    def __init__(self, size: int) -> None:
        self.parent = list(range(size))

    def find(self, item: int) -> int:
        parent = self.parent
        while parent[item] != item:
            parent[item] = parent[parent[item]]
            item = parent[item]
        return item

    def union(self, left: int, right: int) -> int:
        ra, rb = self.find(left), self.find(right)
        if ra == rb:
            return ra
        if ra > rb:
            ra, rb = rb, ra
        self.parent[rb] = ra
        return ra


def _first(members: list[Entry], order: tuple[str, ...], pick) -> str:
    for source in order:
        for entry in members:
            if entry.source != source:
                continue
            value = pick(entry)
            if value:
                return value
    for entry in members:
        value = pick(entry)
        if value:
            return value
    return ""


def _unique(items: list[str], cap: int) -> list[str]:
    out: list[str] = []
    seen: set[str] = set()
    for item in items:
        text = item.strip()
        if not text or text in seen:
            continue
        seen.add(text)
        out.append(text)
        if len(out) >= cap:
            break
    return out


def _choose_msc(members: list[Entry], catalog: Catalog) -> tuple[str, list[str], str]:
    for method in MSC_PRIORITY:
        codes: list[str] = []
        for entry in members:
            if entry.msc_method != method:
                continue
            for code in entry.msc_codes:
                branch = catalog.branch_of(code)
                if branch is None:
                    continue
                token = code.strip().upper()
                if token not in codes:
                    codes.append(token)
        if codes:
            branch = catalog.branch_of(codes[0])
            assert branch is not None
            return branch, codes, method
    for entry in members:
        if entry.msc_method == "work-domain" and entry.msc_codes:
            branch = catalog.branch_of(entry.msc_codes[0])
            if branch is not None:
                return branch, [entry.msc_codes[0].strip().upper()], "work-domain"
    title = _first(members, TITLE_PRIORITY, lambda entry: entry.title)
    guessed = catalog.keyword_branch(title)
    if guessed is not None:
        branch, method = guessed
        return branch, [f"{branch}-XX"], method
    return "unclassified", [], "unclassified"


def _compose_body(members: list[Entry]) -> tuple[str, str]:
    excerpts: list[str] = []
    locators: list[str] = []
    for source in TITLE_PRIORITY:
        for entry in members:
            if entry.source != source or not entry.body.strip():
                continue
            if entry.body_policy == "licensed-excerpt":
                excerpts.append(entry.body.strip())
            else:
                locators.append(entry.body.strip())
    chunks = excerpts or locators
    policy = "licensed-excerpt" if excerpts else "locator-only"
    body = "\n\n".join(chunks)
    if len(body) > 1600:
        body = body[:1600].rsplit(" ", 1)[0].rstrip() + "…"
    return body, policy


def _licence(members: list[Entry]) -> str:
    tokens: list[str] = []
    for entry in members:
        for token in entry.record_licence.split("/"):
            token = token.strip()
            if token and token not in tokens:
                tokens.append(token)
    return "/".join(sorted(tokens))


def cluster_entries(entries: list[Entry], catalog: Catalog) -> tuple[list[dict], dict]:
    uf = _UnionFind(len(entries))
    index: dict[str, int] = {}
    for pos, entry in enumerate(entries):
        for key in strong_keys(entry):
            previous = index.get(key)
            if previous is None:
                index[key] = pos
            else:
                uf.union(previous, pos)

    qids: dict[int, set[str]] = defaultdict(set)
    for pos, entry in enumerate(entries):
        qid = _qid_token(entry.wikidata_qid)
        if qid:
            qids[uf.find(pos)].add(qid)

    alias_vetoes = 0
    alias_merges = 0
    for pos, entry in enumerate(entries):
        for norm in weak_alias_keys(entry):
            key = f"title:{norm}"
            previous = index.get(key)
            if previous is None:
                index[key] = pos
                continue
            left, right = uf.find(previous), uf.find(pos)
            if left == right:
                continue
            left_q, right_q = qids.get(left, set()), qids.get(right, set())
            if left_q and right_q and left_q.isdisjoint(right_q):
                alias_vetoes += 1
                continue
            root = uf.union(previous, pos)
            merged = left_q | right_q
            qids.pop(left, None)
            qids.pop(right, None)
            if merged:
                qids[root] = merged
            alias_merges += 1

    groups: dict[int, list[Entry]] = defaultdict(list)
    for pos, entry in enumerate(entries):
        groups[uf.find(pos)].append(entry)

    records: list[dict] = []
    multi = 0
    pair_counts: dict[str, int] = defaultdict(int)
    for members in groups.values():
        members = sorted(members, key=lambda entry: (entry.source, entry.source_id, entry.title))
        title = _first(members, TITLE_PRIORITY, lambda entry: entry.title)
        kind = _first(members, KIND_PRIORITY, lambda entry: entry.kind)
        qid_set: list[str] = []
        for entry in members:
            token = _qid_token(entry.wikidata_qid)
            if token and token not in qid_set:
                qid_set.append(token)
        conflict = len(qid_set) > 1
        qid = "" if conflict else (qid_set[0] if qid_set else "")
        if qid:
            record_id = f"wd:{qid}"
        else:
            norm = normalize_title(title)
            record_id = f"title:{norm}" if norm else f"src:{members[0].origin_id()}"
        branch, codes, method = _choose_msc(members, catalog)
        body, policy = _compose_body(members)
        aliases = _unique(
            [entry.title for entry in members if entry.title != title]
            + [alias for entry in members for alias in entry.aliases],
            24,
        )
        urls = _unique([url for entry in members for url in entry.urls], 12)
        origin_sources = sorted({entry.source for entry in members})
        origin_ids = _unique([entry.origin_id() for entry in members], 12)
        attributions = _unique([entry.attribution for entry in members if entry.attribution], 8)
        if len(origin_sources) >= 2:
            multi += 1
            for i, left in enumerate(origin_sources):
                for right in origin_sources[i + 1 :]:
                    pair_counts[f"{left}|{right}"] += 1
        records.append(
            {
                "aliases": aliases,
                "attribution": " | ".join(attributions),
                "body": body,
                "body_policy": policy,
                "id": record_id,
                "kind": kind,
                "msc_branch": branch,
                "msc_codes": codes,
                "msc_method": method,
                "origin_ids": origin_ids,
                "origin_sources": origin_sources,
                "qid_conflict": conflict,
                "record_licence": _licence(members),
                "title": title,
                "urls": urls,
                "wikidata_qid": qid,
            }
        )

    # Identical ids would collapse in the pack. Suffix deterministically.
    seen_ids: dict[str, int] = {}
    for record in records:
        base = record["id"]
        n = seen_ids.get(base, 0) + 1
        seen_ids[base] = n
        if n > 1:
            record["id"] = f"{base}~{n}"
    records.sort(key=lambda record: record["id"])
    stats = {
        "input_entries": len(entries),
        "deduplicated_total": len(records),
        "multi_source_records": multi,
        "pairwise_overlap": dict(sorted(pair_counts.items())),
        "alias_merges": alias_merges,
        "alias_qid_vetoes": alias_vetoes,
    }
    return records, stats
