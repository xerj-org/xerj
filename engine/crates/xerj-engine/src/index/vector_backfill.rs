//! Deferred `semantic_text` vectors: keyword-searchable first, vectors
//! backfilled in the background (rc.106, `index.xerj_vectors = "deferred"`).
//!
//! With the built-in neural embedder, embedding is most of the cost of
//! ingesting a corpus: on the 49 MB code checkout `xerj autoindex` took
//! ~14 min with every passage embedded inline, against ~1m43s with the lexical
//! embedder (commit 75fb4f824). Nothing about BM25 needs the vectors, so an
//! index created with `index.xerj_vectors: deferred` publishes each document
//! without its derived vector, and this module embeds the documents that lack
//! one afterwards.
//!
//! Design, and why it is server-side:
//!
//! * The work is derived entirely from the index's own state: a document whose
//!   `semantic_text` field holds a string but whose companion vector
//!   (`<field>_vector`) is absent is pending. Nothing else is recorded, so the
//!   backfill is resumable and idempotent by construction — a node restart
//!   reopens the index, which starts a pass, and the pass finds exactly what is
//!   still missing. A client-side backfill would need the client to stay alive
//!   (or be re-run) for vectors to appear; the node is the one process that is
//!   always there.
//! * Vectors come from this index's own embedder (`Index::embedder`), the one
//!   its recorded execution identity (`embedding_execution.json`) names. The
//!   identity is recorded when the index is created, not when its first vector
//!   is written, so a deferred index records `neural` while it backfills, and
//!   no document ever receives a vector from another backend. A document with
//!   no vector is simply absent from the kNN leg; it is never scored with a
//!   lexical feature hash.
//! * A backfilled document is re-published through the ordinary per-document
//!   path with `if_seq_no` = the sequence number read before its source: a
//!   concurrent client write wins (the backfill's copy is refused as a version
//!   conflict and the newer document, if itself deferred, is picked up by the
//!   next pass). WAL, refresh, HNSW and the version map see an ordinary update.
//! * CPU is bounded node-wide: one batch at a time across every index (a
//!   process-wide semaphore), and a batch holds at most
//!   `XERJ_VECTOR_BACKFILL_THREADS x 16` passages, so it occupies at most about
//!   that many embed workers. It is low priority: a pass waits until the index
//!   has had no deferred write for `XERJ_VECTOR_BACKFILL_QUIET_MS` (default
//!   3 s), so a running `xerj autoindex` finishes at keyword speed before the
//!   backfill competes with it. Query embeddings run on the caller's thread
//!   (`NeuralEmbedder::run_batches`), so they never queue behind a batch.
//!
//! Residual: a pass started more than the quiet period after a deferred
//! write's embed step, but before that write was published, can miss it. The
//! worker therefore re-scans once a minute after an all-clear pass before it
//! stops, and every node start re-scans.

use super::*;

/// The index setting. `"deferred"` defers; anything else (or absent) embeds
/// inline as before.
pub(crate) const VECTORS_SETTING_POINTER: &str = "/index/xerj_vectors";
const VECTORS_SETTING_FLAT: &str = "index.xerj_vectors";

/// Passages per backfill batch, per allowed embed worker. A forward pass holds
/// at most 4,096 padded tokens (`neural.rs` `PADDED_TOKEN_BUDGET`), i.e. 16 rows
/// of the 256-token window a 512-byte passage fills; so `threads x 16` passages
/// are about `threads` forward-pass jobs.
const PASSAGES_PER_THREAD: usize = 16;

/// Documents whose sources one scan step reads at once.
const SCAN_PAGE: usize = 256;

/// Retry delay after an incomplete pass (`XERJ_VECTOR_BACKFILL_RETRY_MS`,
/// default 30 s), doubling up to [`RETRY_BACKOFF_MAX`].
fn retry_backoff_min() -> std::time::Duration {
    std::time::Duration::from_millis(
        env_usize("XERJ_VECTOR_BACKFILL_RETRY_MS").unwrap_or(30_000) as u64
    )
}
const RETRY_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_secs(600);

/// Re-scan delay after an all-clear pass (see the module docs' residual).
const SETTLE_RESCAN: std::time::Duration = std::time::Duration::from_secs(60);

/// Maximum number of permanently skipped document samples reported in
/// `GET /{index}/_xerj_vectors`.
const SKIPPED_SAMPLES_LIMIT: usize = 20;

/// Metadata recorded when a document fails backfill with a deterministic,
/// permanent per-document rejection so it is not re-embedded on every pass
/// until the client updates or deletes it.
#[derive(Debug, Clone)]
struct SkippedBackfillDoc {
    seq_no: u64,
    path: Option<String>,
    reason: String,
}

/// `true` only for deterministic per-document rejections that retrying the
/// exact same document version cannot resolve. Transient / operational errors
/// (storage, WAL, memory circuit breaker, overload, index blocks, embedding
/// backend faults, cluster unavailability) return `false` so the worker
/// retries them with backoff.
fn is_permanent_doc_error(err: &EngineError) -> bool {
    matches!(
        err,
        EngineError::Common(
            xerj_common::XerjError::InvalidDocumentJson { .. }
                | xerj_common::XerjError::InvalidMapping { .. }
                | xerj_common::XerjError::SerializationError { .. }
        )
    )
}

/// Ensure a prepared backfill document fits within `MAX_INDEXED_DOCUMENT_BYTES`.
///
/// Large (~1 MB+) documents can pass deferred ingest before vectors are added,
/// then expand past the 8 MiB per-document ceiling once `<target>_chunks`
/// passage vectors are attached. When that happens, strip each `<target>_chunks`
/// key while preserving the single pooled `<target>` vector; if the source is
/// still over the ceiling, also strip `__xerj_passage_meta__*` metadata keys.
///
/// Returns `true` when any chunk or passage-metadata keys were stripped.
fn fit_backfill_source_within_limit(source: &mut Value, specs: &[(String, String)]) -> bool {
    if xerj_common::document_limit::json_value_exceeds_indexed_document_limit(source).is_none() {
        return false;
    }
    let mut trimmed = false;
    if let Some(obj) = source.as_object_mut() {
        for (_, target) in specs {
            if obj.remove(format!("{target}_chunks").as_str()).is_some() {
                trimmed = true;
            }
        }
    }
    if xerj_common::document_limit::json_value_exceeds_indexed_document_limit(source).is_some() {
        let before = source.as_object().map_or(0, serde_json::Map::len);
        strip_internal_passage_metadata(source);
        let after = source.as_object().map_or(0, serde_json::Map::len);
        if after < before {
            trimmed = true;
        }
    }
    trimmed
}

/// `true` when `settings` carry `index.xerj_vectors: deferred` in either the
/// nested or the flat spelling.
pub(crate) fn settings_defer_vectors(settings: &Value) -> bool {
    settings
        .pointer(VECTORS_SETTING_POINTER)
        .or_else(|| settings.get(VECTORS_SETTING_FLAT))
        .or_else(|| settings.pointer("/index.xerj_vectors"))
        .and_then(Value::as_str)
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("deferred"))
}

fn env_usize(name: &str) -> Option<usize> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
}

/// Embed workers one backfill batch may occupy: `XERJ_VECTOR_BACKFILL_THREADS`,
/// else three quarters of the cores (at least one), leaving room for queries
/// and other writes.
pub fn backfill_threads() -> usize {
    env_usize("XERJ_VECTOR_BACKFILL_THREADS").unwrap_or_else(|| {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        (cores * 3 / 4).max(1)
    })
}

fn quiet_period() -> std::time::Duration {
    std::time::Duration::from_millis(
        env_usize("XERJ_VECTOR_BACKFILL_QUIET_MS").unwrap_or(3_000) as u64
    )
}

/// One backfill batch in flight on the whole node.
fn node_gate() -> &'static Semaphore {
    static GATE: std::sync::OnceLock<Semaphore> = std::sync::OnceLock::new();
    GATE.get_or_init(|| Semaphore::new(1))
}

const STATE_IDLE: u8 = 0;
const STATE_WAITING: u8 = 1;
const STATE_SCANNING: u8 = 2;
const STATE_EMBEDDING: u8 = 3;
const STATE_COMPLETE: u8 = 4;
const STATE_INCOMPLETE: u8 = 5;

fn state_name(state: u8) -> &'static str {
    match state {
        STATE_WAITING => "waiting_for_ingest",
        STATE_SCANNING => "scanning",
        STATE_EMBEDDING => "embedding",
        STATE_COMPLETE => "complete",
        STATE_INCOMPLETE => "incomplete",
        _ => "not_scanned",
    }
}

/// Per-index backfill state. Counts are exact after a scan and maintained
/// incrementally between scans (a deferred overwrite of a pending document is
/// counted twice until the next scan corrects it).
#[derive(Default)]
pub(crate) struct VectorBackfill {
    running: AtomicBool,
    dirty: AtomicBool,
    state: std::sync::atomic::AtomicU8,
    scanned: AtomicBool,
    semantic_docs: AtomicU64,
    with_vectors: AtomicU64,
    pending: AtomicU64,
    skipped_count: AtomicU64,
    deferred_writes: AtomicU64,
    embedded: AtomicU64,
    conflicts: AtomicU64,
    failed: AtomicU64,
    passes: AtomicU64,
    passages: AtomicU64,
    last_note: parking_lot::Mutex<Option<std::time::Instant>>,
    first_pending_at: parking_lot::Mutex<Option<std::time::Instant>>,
    last_complete_secs: parking_lot::Mutex<Option<f64>>,
    last_error: parking_lot::Mutex<Option<String>>,
    skipped_permanent: parking_lot::Mutex<std::collections::HashMap<String, SkippedBackfillDoc>>,
}

impl VectorBackfill {
    /// `docs` documents were published without their vectors.
    pub(crate) fn note_deferred(&self, docs: u64) {
        self.deferred_writes.fetch_add(docs, Ordering::Relaxed);
        self.pending.fetch_add(docs, Ordering::Relaxed);
        self.semantic_docs.fetch_add(docs, Ordering::Relaxed);
        *self.last_note.lock() = Some(std::time::Instant::now());
        self.first_pending_at
            .lock()
            .get_or_insert_with(std::time::Instant::now);
        let state = self.state.load(Ordering::Relaxed);
        if state == STATE_IDLE || state == STATE_COMPLETE || state == STATE_INCOMPLETE {
            self.state.store(STATE_WAITING, Ordering::Relaxed);
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    fn since_last_note(&self) -> Option<std::time::Duration> {
        self.last_note.lock().map(|t| t.elapsed())
    }

    /// The `GET /{index}/_xerj_vectors` entry.
    pub(crate) fn status(&self, deferred: bool, backend: &str) -> Value {
        let state = self.state.load(Ordering::Relaxed);
        let semantic = self.semantic_docs.load(Ordering::Relaxed);
        let with = self.with_vectors.load(Ordering::Relaxed).min(semantic);
        let pending = self.pending.load(Ordering::Relaxed);
        let skipped = self.skipped_count.load(Ordering::Relaxed);
        let scanned = self.scanned.load(Ordering::Relaxed);
        let mut out = serde_json::json!({
            "mode": if deferred { "deferred" } else { "inline" },
            "embedder": backend,
            "state": state_name(state),
            "counts_exact": scanned && !matches!(state, STATE_WAITING),
            "semantic_docs": semantic,
            "docs_with_vectors": with,
            "docs_pending": pending,
            "docs_skipped": skipped,
            "embedded_since_start": self.embedded.load(Ordering::Relaxed),
            "passages_embedded_since_start": self.passages.load(Ordering::Relaxed),
            "deferred_writes_since_start": self.deferred_writes.load(Ordering::Relaxed),
            "conflicts_skipped": self.conflicts.load(Ordering::Relaxed),
            "failed": self.failed.load(Ordering::Relaxed),
            "passes": self.passes.load(Ordering::Relaxed),
            "backfill_threads": backfill_threads(),
        });
        if semantic > 0 {
            // Floor, so 99.6% is never printed as 100%.
            let pct = (with as f64 * 1000.0 / semantic as f64).floor() / 10.0;
            out["coverage_pct"] = serde_json::json!(pct);
        }
        if skipped > 0 {
            let mut entries: Vec<(String, SkippedBackfillDoc)> = self
                .skipped_permanent
                .lock()
                .iter()
                .map(|(id, doc)| (id.clone(), doc.clone()))
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            entries.truncate(SKIPPED_SAMPLES_LIMIT);
            let samples: Vec<Value> = entries
                .into_iter()
                .map(|(id, doc)| {
                    serde_json::json!({
                        "id": id,
                        "path": doc.path,
                        "reason": doc.reason,
                    })
                })
                .collect();
            if !samples.is_empty() {
                out["skipped_samples"] = Value::Array(samples);
            }
        }
        if let Some(secs) = *self.last_complete_secs.lock() {
            out["last_backfill_secs"] = serde_json::json!((secs * 10.0).round() / 10.0);
        }
        if let Some(e) = self.last_error.lock().clone() {
            out["last_error"] = serde_json::json!(e);
        }
        out
    }
}

/// What one scanned document needs.
fn needs_vector(source: &Value, specs: &[(String, String)]) -> Option<bool> {
    let obj = source.as_object()?;
    let mut has_text = false;
    let mut missing = false;
    for (field, target) in specs {
        let Some(text) = obj.get(field).and_then(Value::as_str) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        has_text = true;
        if obj.get(target).is_none_or(Value::is_null) {
            missing = true;
        }
    }
    has_text.then_some(missing)
}

/// Rough passage count of a document's semantic text, for batch sizing.
fn estimated_passages(source: &Value, specs: &[(String, String)]) -> usize {
    specs
        .iter()
        .filter_map(|(field, _)| source.get(field).and_then(Value::as_str))
        .map(|t| t.len().div_ceil(448).max(1))
        .sum::<usize>()
        .max(1)
}

impl Index {
    /// `true` when this index defers `semantic_text` vectors and its embedder is
    /// a real model. The lexical feature hash is cheap enough to compute inline,
    /// so the setting does not change a lexical index.
    pub(crate) async fn vectors_deferred(&self) -> bool {
        let deferred = settings_defer_vectors(&*self.settings.read().await);
        deferred && self.embedder.read().await.is_active()
    }

    /// `(field, target)` for every `semantic_text` field.
    async fn semantic_targets(&self) -> Vec<(String, String)> {
        let schema = self.schema.read().await;
        schema
            .schema
            .fields
            .iter()
            .filter_map(|fc| {
                fc.embedding.as_ref().map(|emb| {
                    (
                        fc.name.clone(),
                        emb.target_field
                            .clone()
                            .unwrap_or_else(|| format!("{}_vector", fc.name)),
                    )
                })
            })
            .collect()
    }

    /// Backfill status for `GET /{index}/_xerj_vectors`. `None` when the index
    /// has no `semantic_text` field.
    pub async fn vector_backfill_status(&self) -> Option<Value> {
        if self.semantic_targets().await.is_empty() {
            return None;
        }
        let deferred = self.vectors_deferred().await;
        let backend = self.embedding_config.mode.trim().to_ascii_lowercase();
        let mut status = self.vector_backfill.status(deferred, &backend);
        if !deferred && !self.vector_backfill.scanned.load(Ordering::Relaxed) {
            // An inline index embeds every document before it is published.
            status["state"] = serde_json::json!("inline");
        }
        Some(status)
    }

    /// Record `docs` deferred documents and make sure a worker will embed them.
    pub(crate) fn note_deferred_vectors(&self, docs: u64) {
        if docs == 0 {
            return;
        }
        self.vector_backfill.note_deferred(docs);
        self.ensure_vector_backfill_worker();
    }

    /// Start the worker unless one is running. Called on open for a deferred
    /// index and after every deferred write.
    pub(crate) fn ensure_vector_backfill_worker(&self) {
        let Some(index) = self.self_ref.get().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        if index.vector_backfill.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak = Arc::downgrade(&index);
        drop(index);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            if let Some(index) = weak.upgrade() {
                index.vector_backfill.running.store(false, Ordering::SeqCst);
            }
            return;
        };
        runtime.spawn(async move {
            vector_backfill_worker(weak).await;
        });
    }

    /// Open-time hook: a deferred index re-scans after a restart.
    pub(crate) fn resume_vector_backfill_on_open(&self) {
        let Some(index) = self.self_ref.get().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let weak = Arc::downgrade(&index);
        drop(index);
        runtime.spawn(async move {
            let Some(index) = weak.upgrade() else { return };
            if index.vectors_deferred().await && !index.semantic_targets().await.is_empty() {
                index.vector_backfill.dirty.store(true, Ordering::SeqCst);
                index.ensure_vector_backfill_worker();
            }
        });
    }

    /// Read `ids` without counting them as GETs (the backfill is not a client).
    async fn backfill_read(&self, ids: &[&str]) -> Vec<Result<Option<Value>>> {
        use crate::collection_publication::ReadAdmission;
        loop {
            let token = loop {
                let notified = self.collection_publication.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                match self.collection_publication.try_admit_reader() {
                    ReadAdmission::Admitted(token) => break token,
                    ReadAdmission::Poisoned => {
                        return ids
                            .iter()
                            .map(|_| Err(collection_publication_interrupted()))
                            .collect()
                    }
                    ReadAdmission::WriterActive => notified.await,
                }
            };
            let result = self.get_documents_uncounted(ids).await;
            match self.collection_publication.validate_reader(token) {
                ReadAdmission::Admitted(_) => return result,
                ReadAdmission::Poisoned => {
                    return ids
                        .iter()
                        .map(|_| Err(collection_publication_interrupted()))
                        .collect()
                }
                ReadAdmission::WriterActive => continue,
            }
        }
    }

    /// One full pass: scan every live document, then embed and re-publish the
    /// ones that lack a vector. Returns how many documents it found pending and
    /// whether every one of them was handled (embedded, or skipped because a
    /// client wrote it meanwhile).
    async fn vector_backfill_pass(self: &Arc<Self>) -> (u64, bool) {
        let st = &self.vector_backfill;
        let specs = self.semantic_targets().await;
        if specs.is_empty() {
            st.state.store(STATE_COMPLETE, Ordering::Relaxed);
            return (0, true);
        }
        st.passes.fetch_add(1, Ordering::Relaxed);
        let pass_started = std::time::Instant::now();

        // ── scan ──
        st.state.store(STATE_SCANNING, Ordering::Relaxed);
        let ids = self.live_document_ids();
        let mut pending_ids: Vec<String> = Vec::new();
        let (mut semantic, mut with) = (0u64, 0u64);
        let has_skipped = !st.skipped_permanent.lock().is_empty();
        let mut kept_skipped: HashSet<String> = HashSet::new();
        let mut skipped_this_scan = 0u64;
        for page in ids.chunks(SCAN_PAGE) {
            let refs: Vec<&str> = page.iter().map(String::as_str).collect();
            let docs = self.backfill_read(&refs).await;
            {
                let mut skipped_guard = has_skipped.then(|| st.skipped_permanent.lock());
                for (id, doc) in page.iter().zip(docs) {
                    let Ok(Some(source)) = doc else { continue };
                    match needs_vector(&source, &specs) {
                        Some(true) => {
                            if let Some(skipped) = skipped_guard.as_mut() {
                                if let Some(skipped_seq) =
                                    skipped.get(id.as_str()).map(|e| e.seq_no)
                                {
                                    let current_seq = self
                                        .store
                                        .version_map
                                        .get(id)
                                        .filter(|e| !e.deleted)
                                        .map(|e| e.seq_no);
                                    if current_seq == Some(skipped_seq) {
                                        semantic += 1;
                                        skipped_this_scan += 1;
                                        kept_skipped.insert(id.clone());
                                        continue;
                                    }
                                    // Client updated or deleted the doc; prune quarantine entry.
                                    skipped.remove(id.as_str());
                                    if current_seq.is_none() {
                                        continue;
                                    }
                                }
                            }
                            semantic += 1;
                            pending_ids.push(id.clone());
                        }
                        Some(false) => {
                            semantic += 1;
                            with += 1;
                            if let Some(skipped) = skipped_guard.as_mut() {
                                skipped.remove(id.as_str());
                            }
                        }
                        None => {
                            if let Some(skipped) = skipped_guard.as_mut() {
                                skipped.remove(id.as_str());
                            }
                        }
                    }
                }
            }
            tokio::task::yield_now().await;
        }
        if has_skipped {
            st.skipped_permanent
                .lock()
                .retain(|id, _| kept_skipped.contains(id));
        }
        let found = pending_ids.len() as u64;
        st.semantic_docs.store(semantic, Ordering::Relaxed);
        st.with_vectors.store(with, Ordering::Relaxed);
        st.pending.store(found, Ordering::Relaxed);
        st.skipped_count.store(skipped_this_scan, Ordering::Relaxed);
        st.scanned.store(true, Ordering::Relaxed);
        info!(
            index = self.name.as_str(),
            semantic_docs = semantic,
            with_vectors = with,
            pending = found,
            skipped = skipped_this_scan,
            scan_ms = pass_started.elapsed().as_millis() as u64,
            "vector backfill: scan"
        );
        if found == 0 {
            st.state.store(STATE_COMPLETE, Ordering::Relaxed);
            *st.last_error.lock() = None;
            return (0, true);
        }

        // ── embed ──
        st.state.store(STATE_EMBEDDING, Ordering::Relaxed);
        let budget = backfill_threads() * PASSAGES_PER_THREAD;
        let mut failed_this_pass = 0u64;
        let mut cursor = 0usize;
        let mut failed_batches_in_a_row = 0u32;
        while cursor < pending_ids.len() {
            // A deleted index, or one that refuses every write (a block, the
            // flood stage), ends the pass; the next write or restart retries.
            if !self.data_dir.exists() || failed_batches_in_a_row >= 3 {
                break;
            }
            // Embedding a batch the index cannot take is CPU for nothing (a
            // flood-stage block once kept a pass embedding and failing every
            // batch): check write admission before the model runs.
            let refused = match self.write_block_reason().await {
                Some(block) => Some(format!("index.blocks.{block} is set")),
                None => self.governor_write_gate().err().map(|e| e.to_string()),
            };
            if let Some(reason) = refused {
                *st.last_error.lock() = Some(format!("paused, writes refused: {reason}"));
                failed_this_pass += 1;
                break;
            }
            // Let a running ingest finish first; a long one still makes
            // progress between its bursts.
            let quiet = quiet_period();
            while let Some(since) = st.since_last_note() {
                if since >= quiet {
                    break;
                }
                st.state.store(STATE_WAITING, Ordering::Relaxed);
                tokio::time::sleep(quiet - since).await;
            }
            st.state.store(STATE_EMBEDDING, Ordering::Relaxed);
            let Ok(_permit) = node_gate().acquire().await else {
                break;
            };
            // Read one batch: sources until the passage budget is used.
            let mut batch_ids: Vec<String> = Vec::new();
            let mut batch_seqs: Vec<u64> = Vec::new();
            let mut batch_paths: Vec<Option<String>> = Vec::new();
            let mut batch_sources: Vec<Value> = Vec::new();
            let mut passages = 0usize;
            while cursor < pending_ids.len() && passages < budget {
                let end = (cursor + 32).min(pending_ids.len());
                let page = &pending_ids[cursor..end];
                // Sequence numbers BEFORE the read: a write between the two
                // makes the re-publish a version conflict, never a lost update.
                let seqs: Vec<Option<u64>> = page
                    .iter()
                    .map(|id| {
                        self.store
                            .version_map
                            .get(id)
                            .filter(|e| !e.deleted)
                            .map(|e| e.seq_no)
                    })
                    .collect();
                let refs: Vec<&str> = page.iter().map(String::as_str).collect();
                let docs = self.backfill_read(&refs).await;
                let mut taken = 0;
                for ((id, seq), doc) in page.iter().zip(seqs).zip(docs) {
                    taken += 1;
                    let (Some(seq), Ok(Some(mut source))) = (seq, doc) else {
                        st.pending.fetch_sub(1, Ordering::Relaxed);
                        continue;
                    };
                    if needs_vector(&source, &specs) != Some(true) {
                        st.pending.fetch_sub(1, Ordering::Relaxed);
                        continue;
                    }
                    strip_internal_passage_metadata(&mut source);
                    let path_hint = source
                        .get("ax_path")
                        .or_else(|| source.get("path"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    passages += estimated_passages(&source, &specs);
                    batch_ids.push(id.clone());
                    batch_seqs.push(seq);
                    batch_paths.push(path_hint);
                    batch_sources.push(source);
                    if passages >= budget {
                        break;
                    }
                }
                cursor += taken;
            }
            if batch_sources.is_empty() {
                continue;
            }
            let prepared = self
                .apply_semantic_embeddings_batch_with(batch_sources, true)
                .await;
            let mut batch_ok = false;
            for (((id, seq), path_hint), prepared) in batch_ids
                .into_iter()
                .zip(batch_seqs)
                .zip(batch_paths)
                .zip(prepared)
            {
                let outcome = match prepared {
                    Ok(mut source) => {
                        if fit_backfill_source_within_limit(&mut source, &specs) {
                            info!(
                                index = self.name.as_str(),
                                doc = %id,
                                path = ?path_hint,
                                "vector backfill: trimmed passage chunks to stay within indexed document limit; keeping pooled vector"
                            );
                        }
                        let chunks = specs
                            .iter()
                            .map(|(_, target)| {
                                source
                                    .get(format!("{target}_chunks"))
                                    .and_then(Value::as_array)
                                    .map_or(1, Vec::len) as u64
                            })
                            .sum::<u64>();
                        self.index_document_with_version_inner(
                            Some(id.clone()),
                            source,
                            Some(seq),
                            None,
                            true,
                        )
                        .await
                        .map(|_| chunks)
                    }
                    Err(e) => Err(e),
                };
                st.pending.fetch_sub(1, Ordering::Relaxed);
                match outcome {
                    Ok(chunks) => {
                        batch_ok = true;
                        st.embedded.fetch_add(1, Ordering::Relaxed);
                        st.with_vectors.fetch_add(1, Ordering::Relaxed);
                        st.passages.fetch_add(chunks, Ordering::Relaxed);
                    }
                    Err(EngineError::Common(e)) if e.is_version_conflict() => {
                        batch_ok = true;
                        st.conflicts.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(ref e) if is_permanent_doc_error(e) => {
                        batch_ok = true;
                        let skipped_len = {
                            let mut skipped = st.skipped_permanent.lock();
                            skipped.insert(
                                id.clone(),
                                SkippedBackfillDoc {
                                    seq_no: seq,
                                    path: path_hint.clone(),
                                    reason: e.to_string(),
                                },
                            );
                            skipped.len() as u64
                        };
                        st.skipped_count.store(skipped_len, Ordering::Relaxed);
                        warn!(
                            index = self.name.as_str(),
                            doc = %id,
                            path = ?path_hint,
                            error = %e,
                            "vector backfill: skipping document permanently until updated"
                        );
                    }
                    Err(e) => {
                        failed_this_pass += 1;
                        st.failed.fetch_add(1, Ordering::Relaxed);
                        warn!(index = self.name.as_str(), doc = %id, error = %e, "vector backfill: document failed");
                        *st.last_error.lock() = Some(e.to_string());
                    }
                }
            }
            failed_batches_in_a_row = if batch_ok {
                0
            } else {
                failed_batches_in_a_row + 1
            };
        }
        let secs = st
            .first_pending_at
            .lock()
            .take()
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or_else(|| pass_started.elapsed().as_secs_f64());
        info!(
            index = self.name.as_str(),
            found,
            embedded = st.embedded.load(Ordering::Relaxed),
            skipped = st.skipped_count.load(Ordering::Relaxed),
            failed = failed_this_pass,
            pass_ms = pass_started.elapsed().as_millis() as u64,
            "vector backfill: pass done"
        );
        let complete = failed_this_pass == 0 && cursor >= pending_ids.len();
        if complete {
            *st.last_complete_secs.lock() = Some(secs);
            *st.last_error.lock() = None;
            st.state.store(STATE_COMPLETE, Ordering::Relaxed);
        } else {
            // Keep the clock running: completion time counts from the first
            // deferred write, across retries.
            st.first_pending_at.lock().get_or_insert_with(|| {
                std::time::Instant::now() - std::time::Duration::from_secs_f64(secs)
            });
            st.state.store(STATE_INCOMPLETE, Ordering::Relaxed);
        }
        (found, complete)
    }
}

/// The per-index worker: passes while there is work, then one settle re-scan,
/// then exit (a later deferred write starts a new worker).
async fn vector_backfill_worker(weak: std::sync::Weak<Index>) {
    let mut settle_done = false;
    let mut backoff = retry_backoff_min();
    loop {
        // Wait for the index to go quiet before the scan.
        loop {
            let Some(index) = weak.upgrade() else { return };
            let st = &index.vector_backfill;
            let quiet = quiet_period();
            match st.since_last_note() {
                Some(since) if since < quiet => {
                    st.state.store(STATE_WAITING, Ordering::Relaxed);
                    drop(index);
                    tokio::time::sleep(quiet - since).await;
                }
                _ => break,
            }
        }
        let Some(index) = weak.upgrade() else { return };
        index.vector_backfill.dirty.store(false, Ordering::SeqCst);
        let (found, complete) = index.vector_backfill_pass().await;
        let dirty = index.vector_backfill.dirty.load(Ordering::SeqCst);
        drop(index);
        if !complete {
            // Writes refused (a block, the flood stage) or documents failed:
            // retry later, not in a tight loop.
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(RETRY_BACKOFF_MAX);
            settle_done = false;
            continue;
        }
        backoff = retry_backoff_min();
        if found > 0 || dirty {
            settle_done = false;
            continue;
        }
        if !settle_done {
            settle_done = true;
            tokio::time::sleep(SETTLE_RESCAN).await;
            continue;
        }
        // Stop, unless a write slipped in between the check and the flag.
        let Some(index) = weak.upgrade() else { return };
        index.vector_backfill.running.store(false, Ordering::SeqCst);
        if !index.vector_backfill.dirty.load(Ordering::SeqCst)
            || index.vector_backfill.running.swap(true, Ordering::SeqCst)
        {
            return;
        }
        settle_done = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn setting_is_read_in_both_spellings() {
        assert!(settings_defer_vectors(
            &json!({"index": {"xerj_vectors": "deferred"}})
        ));
        assert!(settings_defer_vectors(
            &json!({"index.xerj_vectors": "Deferred"})
        ));
        assert!(!settings_defer_vectors(
            &json!({"index": {"xerj_vectors": "inline"}})
        ));
        assert!(!settings_defer_vectors(&json!({})));
    }

    #[test]
    fn pending_means_text_without_its_vector() {
        let specs = vec![("body".to_string(), "body_vector".to_string())];
        assert_eq!(
            needs_vector(&json!({"body": "fn a() {}"}), &specs),
            Some(true)
        );
        assert_eq!(
            needs_vector(&json!({"body": "fn a() {}", "body_vector": "AAAA"}), &specs),
            Some(false)
        );
        assert_eq!(needs_vector(&json!({"body": "  "}), &specs), None);
        assert_eq!(needs_vector(&json!({"title": "x"}), &specs), None);
    }

    #[test]
    fn coverage_is_floored() {
        let st = VectorBackfill::default();
        st.semantic_docs.store(1000, Ordering::Relaxed);
        st.with_vectors.store(996, Ordering::Relaxed);
        let s = st.status(true, "neural");
        assert_eq!(s["coverage_pct"], json!(99.6));
        st.with_vectors.store(999, Ordering::Relaxed);
        st.semantic_docs.store(1001, Ordering::Relaxed);
        assert_eq!(st.status(true, "neural")["coverage_pct"], json!(99.8));
    }

    #[test]
    fn fit_within_limit_drops_chunks_and_keeps_pooled_vector() {
        let specs = vec![("body".to_string(), "body_vector".to_string())];

        // Small document stays untouched.
        let mut small = json!({
            "body": "fn main() {}",
            "body_vector": "xerj:f32:AAAA",
            "body_vector_chunks": ["xerj:f32:BBBB", "xerj:f32:CCCC"],
            "__xerj_passage_meta__body_vector": {"field": "body", "chunks": [[0, 6], [6, 12]]},
        });
        assert!(!fit_backfill_source_within_limit(&mut small, &specs));
        assert!(small.get("body_vector_chunks").is_some());
        assert_eq!(small["body_vector"], json!("xerj:f32:AAAA"));

        // Large document whose `<target>_chunks` pushes it over 8 MiB drops
        // `<target>_chunks` while preserving the pooled `<target>` vector.
        let big_chunks: Vec<Value> = (0..2_600).map(|_| json!("c".repeat(3_100))).collect();
        let mut doc = json!({
            "body": "x".repeat(1_000_000),
            "body_vector": "xerj:f32:POOLED",
            "body_vector_chunks": big_chunks,
            "__xerj_passage_meta__body_vector": {"field": "body", "chunks": [[0, 512]]},
        });
        assert!(
            xerj_common::document_limit::json_value_exceeds_indexed_document_limit(&doc).is_some()
        );
        assert!(fit_backfill_source_within_limit(&mut doc, &specs));
        assert!(doc.get("body_vector_chunks").is_none());
        assert_eq!(doc["body_vector"], json!("xerj:f32:POOLED"));
        assert!(doc.get("__xerj_passage_meta__body_vector").is_some());
        assert!(
            xerj_common::document_limit::json_value_exceeds_indexed_document_limit(&doc).is_none()
        );

        // If still over 8 MiB after dropping `<target>_chunks`, passage
        // metadata is stripped too while still preserving `<target>`.
        let near_limit = xerj_common::document_limit::MAX_INDEXED_DOCUMENT_BYTES - 1_000;
        let mut tight = json!({
            "body": "x".repeat(near_limit),
            "body_vector": "xerj:f32:POOLED",
            "body_vector_chunks": ["c".repeat(4_000)],
            "__xerj_passage_meta__body_vector": "m".repeat(4_000),
        });
        assert!(
            xerj_common::document_limit::json_value_exceeds_indexed_document_limit(&tight)
                .is_some()
        );
        assert!(fit_backfill_source_within_limit(&mut tight, &specs));
        assert!(tight.get("body_vector_chunks").is_none());
        assert!(tight.get("__xerj_passage_meta__body_vector").is_none());
        assert_eq!(tight["body_vector"], json!("xerj:f32:POOLED"));
        assert!(
            xerj_common::document_limit::json_value_exceeds_indexed_document_limit(&tight)
                .is_none()
        );
    }

    #[test]
    fn permanent_doc_error_classification() {
        use xerj_common::XerjError;

        // Deterministic per-document rejections -> quarantine permanently.
        assert!(is_permanent_doc_error(&EngineError::Common(
            XerjError::invalid_document_json("document exceeds 8 MiB limit")
        )));
        assert!(is_permanent_doc_error(&EngineError::Common(
            XerjError::invalid_mapping("vector width mismatch")
        )));
        assert!(is_permanent_doc_error(&EngineError::Common(
            XerjError::serialization("failed to serialize source")
        )));

        // Transient / operational errors -> must retry.
        assert!(!is_permanent_doc_error(&EngineError::Common(
            XerjError::circuit_breaking("parent breaker tripped")
        )));
        assert!(!is_permanent_doc_error(&EngineError::Common(
            XerjError::storage("disk io error")
        )));
        assert!(!is_permanent_doc_error(&EngineError::Common(
            XerjError::wal("wal write failed")
        )));
        assert!(!is_permanent_doc_error(&EngineError::Common(
            XerjError::embedding("embedder timeout")
        )));
        assert!(!is_permanent_doc_error(&EngineError::Common(
            XerjError::index_blocked("ax-code", "write")
        )));
        assert!(!is_permanent_doc_error(&EngineError::Common(
            XerjError::resource_exhausted("queue full")
        )));
        assert!(!is_permanent_doc_error(&EngineError::Common(
            XerjError::service_unavailable("node busy")
        )));
        assert!(!is_permanent_doc_error(&EngineError::Common(
            XerjError::cluster_unavailable("no leader")
        )));
        assert!(!is_permanent_doc_error(&EngineError::Common(
            XerjError::version_conflict("doc-1", 1, 2)
        )));
        assert!(!is_permanent_doc_error(&EngineError::Io(
            std::io::Error::other("transient io")
        )));
    }

    #[test]
    fn status_reports_docs_skipped_and_caps_samples_at_twenty() {
        let st = VectorBackfill::default();
        let initial = st.status(true, "neural");
        assert_eq!(initial["docs_skipped"], json!(0));
        assert!(initial.get("skipped_samples").is_none());

        {
            let mut map = st.skipped_permanent.lock();
            for i in (0..25usize).rev() {
                let id = format!("doc-{i:02}");
                map.insert(
                    id.clone(),
                    SkippedBackfillDoc {
                        seq_no: i as u64 + 1,
                        path: if i == 0 {
                            None
                        } else {
                            Some(format!("src/file_{i:02}.go"))
                        },
                        reason: format!("document {id} over 8 MiB"),
                    },
                );
            }
        }
        st.skipped_count.store(25, Ordering::Relaxed);

        let status = st.status(true, "neural");
        assert_eq!(status["docs_skipped"], json!(25));
        let samples = status["skipped_samples"]
            .as_array()
            .expect("skipped_samples present when docs_skipped > 0");
        assert_eq!(samples.len(), SKIPPED_SAMPLES_LIMIT);
        assert_eq!(samples[0]["id"], json!("doc-00"));
        assert!(samples[0]["path"].is_null());
        assert_eq!(samples[0]["reason"], json!("document doc-00 over 8 MiB"));
        assert_eq!(samples[1]["id"], json!("doc-01"));
        assert_eq!(samples[1]["path"], json!("src/file_01.go"));
        assert_eq!(samples[19]["id"], json!("doc-19"));
        assert_eq!(samples[19]["path"], json!("src/file_19.go"));
    }
}
