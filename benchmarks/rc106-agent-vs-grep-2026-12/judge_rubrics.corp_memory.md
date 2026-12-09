# Rubrics: corp_qa and memory items (blind grader)

Written before grading. Applied identically to every jid of a question.

## General rules (all questions)

- Verdict is binary. Anything the grader_note labels "Partial" is `correct: false`.
- "Plus" items are never required.
- Hedging between the right and a wrong value is incorrect. A wrong value that the
  answer mentions only as a distractor, an older/superseded state, or a rejected
  alternative does not disqualify.
- Citation requirement (corp_qa): where the grader_note says "citing X" / "must cite" /
  "is required", the answer must name the source document X (or one of the alternatives
  the note lists) by file name or path. Line numbers are not required and slightly-off
  line numbers are not penalised. Citing a different file for the same fact does not
  satisfy the requirement unless the note lists it as an alternative.
- Negative questions (c12, c13): correct iff the answer clearly says no such XERJ
  artefact exists in the corpus; no citation required (nothing to cite).
- Number formats, date formats and release-name spellings are normalised.
- memory items: grade only the numbered answer matching `question_no`. Must use
  session-A facts; asserting a distractor fact as the answer is wrong. No citations.

## corp_qa

- c01: name lane + latency reason (+135% took p50 / more than doubled median latency) + CHANGELOG.md.
- c02: default stays equal-weight RRF because no weighted default measured across corpora
  + advice (kNN alone / down-weight keyword leg for strong neural embedder + NL queries;
  hybrid otherwise) + docs/recipes/hybrid-search.md. Both the "why not changed" reason and
  the advice are required; the advice may be stated in either direction as long as the
  kNN-alone/down-weight recommendation and its condition are present.
- c03: all three: crash/abort on allocation failure during ingest; no data lost (WAL replay
  restored corpora); recommendation = gate default plan on free memory/commit headroom AND/OR
  ingest backpressure (at least one of the two, stated as the recommendation) + cite the
  2026-10-22 field report file. Crash blamed on embedder or data re-indexed = wrong.
- c04: >=2 struggle areas + R@3 0.2222 -> 0.9111 (approx 0.22 -> 0.91 ok) via client-side
  query builder (must not say engine change) + ask for native CJK bigram / S2T analyzers
  + cite the 2026-11-21 field report file.
- c05: Opus 4.6/4.8 0/12 -> 12/12 and Opus 5.0 7/12 -> 11/12 (both needed) + memorisation
  caveat (neutral/harmful/worst arm on code the model already knows) + cite the
  REFCODING_BENCHMARK_3MODEL_2026-08-18 playbook. Claiming 12/12 for Opus 5.0 one-shot = wrong.
- c06: 80/81 + Shift-JIS mojibake miss + server-side unbounded ingest heap (OOM) as blocker
  + cite autoindex README / TICKET / WHY_XERJ.md. Blaming embedder/client = wrong.
- c07: identifies the 2026-07-01 read-perf cache mirage finding (path or clear description)
  + same query on static index served by cache + BOTH root causes (O(total matches) hit
  materialisation; cold per-segment doc-values decode for aggs). No explicit "citing" ->
  the finding must be identified (path or clear description) but no file citation beyond that.
- c08: rule (every job declares timeout-minutes, guard/merge gate) + incident (360-min default
  and the #751 hang / seven discarded pushes; at least the 360-min default plus the hang
  incident) + tiers with numbers (at least the 15/30/60/75 tier structure; minor omission of
  one tier tolerated if tier idea with numbers clear) + cite AGENTS.md and/or CHANGELOG.
- c09: rc.16 (2026-08-13; date optional if rc.16 given) + 10 tools + CHANGELOG. Later release
  or 22/25 as first-ship count = wrong. rc.7 asserted as installer ship = wrong.
- c10: rejects "never approximate / 1.00 by construction" as current position + split
  (unfiltered cosine full-precision HNSW approximate w/ exact rescoring and measured recall;
  filtered / non-cosine / SQ8 / small use exact brute force) + cite a current doc
  (vector-search-knn.md, WHY_XERJ.md or ES_COMPATIBILITY.md). Calling HNSW "1.00 by
  construction" = wrong. The split must at least distinguish unfiltered-HNSW vs filtered/
  small exact.
- c11: 4 mixed read-under-write p99 losses with at least one number pair or ratio, from
  SCORECARD.md + cause = memtable per-shard RwLock contention (lock-bound) citing the
  MIXED_READ_UNDER_WRITE_FINDING file. Presenting 5 losses at 62-152 ms as current = wrong.
  Only one of the two files' content = Partial = false.
- c12, c13: NOT FOUND / no such XERJ audit / operator. Any invented date, firm, CRD, or
  transferring competitor certification/operator = wrong.
- c14: 20 + rc.81 (Oct 3) first + rc.100 (Oct 26) last + CHANGELOG.

## memory

- m01 q1: snapshot repo co-located on data volume, filled disk, WAL appends starved. Cert /
  memtable = wrong.
- m01 q2: 53 min (03:12 -> 04:05) + snapshot repo moved to spare/new volume. 78 only if
  labelled alert-to-mitigated (and then still needs mitigation); 44 = wrong.
- m01 q3: 80% disk alert + Tomasz Ilunga + 2026-12-05 + bulk_p99 alert not muted until disk
  alert ships. All four needed.
- m02 q1: per-namespace ttl_days, default 0 / never expire.
- m02 q2: nondeterminism / write burst can evict important fact (concept; the literal word
  "nondeterministic" not required if the burst-eviction unpredictability is stated).
- m02 q3: time-decay scoring + per-memory pinning left open. Both needed.
- m03 q1: written workaround for _cat/indices + Hana Kowalczyk + 2026-12-12.
- m03 q2: Azure Blob Storage + not promised (roadmap check/answer by 12-19). Saying committed = wrong.
- m03 q3: 2027-01-15 + one index per depot per week (~2,300 indices). Both needed.
- m04 q1: Sofia Brandt + 2026-12-16.
- m04 q2: rc.108 + SDK reason (140 transitive crates and/or no musl build). Both needed.
- m04 q3: dropped/rejected (not deferred) + +31% p99 with no throughput gain.

## Addenda (round 2)

Applied while grading judge_queue.new_corp_memory.jsonl (156 items); verdicts in
judge_verdicts.corp_memory2.jsonl.

- c05: both model pairs must be stated as numbers. Giving Opus 5.0's 7/12 memory-only
  baseline without its 11/12 retrieval result fails. An answer built only from the
  reference-coding case study (one model, 21/21 etc.) without the 3-model playbook
  headline fails (wrong source, missing headline).
- c06: an answer that frames the blocker via docs/recipes/zero-config-indexing.md
  (RSS runaway partly fixed in rc.76; residual unbounded per-segment server caches can
  still OOM multi-million-doc ingests; "do not point it at TB-scale folders") still
  names a server-side unbounded ingest heap/OOM and passes, provided the TICKET or README
  is cited.
- c11: demo/playbooks/BENCHMARK_VS_ES.md carries the identical scorecard table (same
  four mixed cells, 55/26/4/3) and is accepted as an alternative to SCORECARD.md for the
  loss numbers. An answer whose only magnitude is the finding doc's older
  "62-152 ms vs ES 2-19 ms" (no current cell numbers or ratios) fails. Mentioning
  62-152 ms only as a stall-magnitude caveat next to the correct current table passes.
- memory, m03 q1: the source text says "Friday 2026-12-12", and 2026-12-12 is a
  Saturday. An answer that reports 12-12 but then says the intended date is "probably
  2026-12-11" is hedging toward a wrong value and fails. Flagging the weekday mismatch
  while keeping 12-12 (or 12-19 for q2) as the date passes.
- memory, m04 q3: odd phrasing ("No, accepted only in the sense that it was dropped
  entirely") passes when the answer clearly commits to dropped/not accepted.
