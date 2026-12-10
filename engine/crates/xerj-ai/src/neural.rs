//! Built-in neural sentence embedder — pure-Rust BERT inference via `candle`.
//!
//! This is XERJ's optional *real* semantic embedder. It loads a
//! sentence-transformers BERT model (default `all-MiniLM-L6-v2`, 384-dim)
//! and produces genuine neural embeddings, in-process, with no Python and
//! no external service. It complements the two existing backends:
//!
//!   * [`crate::local::local_embed`] — zero-dependency lexical feature-hash
//!     (the honest default; fast, deterministic, but *not* semantic).
//!   * [`crate::embed::EmbeddingProxy`] — any external OpenAI-compatible
//!     `/v1/embeddings` provider (bring-your-own model).
//!
//! Model files are resolved when the embedder is loaded. The server does
//! that at startup when neural is requested (#1840): a blocked Hub or a
//! missing local directory refuses the process once, instead of failing
//! every later ingest. Air-gapped deployments point
//! [`NeuralConfig::local_dir`] at a directory holding `config.json`,
//! `tokenizer.json`, and the safetensors weights. A HuggingFace mirror is
//! `HF_ENDPOINT` (or [`NeuralConfig::hub_endpoint`]).
//!
//! The model runs on the CPU, or on Apple's GPU through Metal in macOS
//! builds: `XERJ_EMBED_DEVICE` = `auto` (default) | `cpu` | `metal`, decided
//! once at load by [`crate::device`] after a probe that must agree with the
//! CPU. The device is not part of [`asset_identity`].
//!
//! Compiled only under the `neural` cargo feature.

use crate::bert::BertModel;
use anyhow::{anyhow, Context, Result};
use candle_core::{DType, Device, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::bert::{Config, DTYPE};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokenizers::{Encoding, Tokenizer, TruncationParams};

use crate::device::{DeviceKind, DeviceRequest, EMBED_DEVICE_ENV};
use crate::microbatch::group_by_padded_cost;

/// Default sentence encoder: 6-layer MiniLM, 384-dim, ~90 MB.
pub const DEFAULT_MODEL_ID: &str = "sentence-transformers/all-MiniLM-L6-v2";

/// Cap on tokens per passage. MiniLM's positional table is 512; passages are
/// already chunked upstream, so this is a safety clamp, not the usual path.
///
/// Public because it is part of this backend's *output* contract: truncating
/// at a different length gives a different vector for a long passage, so it
/// travels in the execution identity ([`asset_identity`]'s callers).
pub const MAX_TOKENS: usize = 512;

/// Rows in one forward pass. Measured on CPU with MiniLM
/// (`examples/neural_throughput.rs`): throughput climbs steeply to 64 rows and
/// then flattens and falls back. Two runs of that sweep on this shared box
/// disagree on absolute throughput — 32/64/128/256 rows read 139/155/151/132
/// passages/s in one and 179.1/199.9/198.7/166.2 in the other (the second is
/// the run published with this change) — but agree on where the knee is. 64 is
/// also what the ONNX backend uses.
const MAX_BATCH_ROWS: usize = 64;

/// Ceiling on `rows × padded_sequence_length` for one forward pass. Bounds the
/// activation memory a single call can allocate (BERT's attention tensor grows
/// with `rows × heads × seq²`) and stops a long passage from being batched with
/// many others at its own length. 4096 leaves a full 64-row batch of ~64-token
/// passages intact; on real ingest chunks (512 *characters*, so roughly
/// 110–130 tokens of prose and up to ~400 for dense code) it is usually the
/// budget rather than the row cap that binds — about 32 rows for prose, ~9 for
/// code.
const PADDED_TOKEN_BUDGET: usize = 4_096;

/// BERT's `[PAD]` id. Padded positions carry attention-mask 0, so the id only
/// has to be a valid embedding-table index; 0 is what the tokenizer's own
/// `PaddingParams::default()` used before batches were planned here.
const PAD_TOKEN_ID: u32 = 0;

/// What [`NeuralEmbedder::load`] embeds on the CPU and on Metal before it
/// accepts Metal ([`crate::device`]). Two short passages of different token
/// lengths, so the probe is one padded, masked batch, the shape real calls
/// take, rather than a single row with nothing masked.
const DEVICE_PROBE_PASSAGES: [&str; 2] = [
    "XERJ checks that this device embeds a passage the way the CPU does.",
    "a short probe",
];

/// What one [`NeuralEmbedder::embed_blocking_stats`] call actually pushed
/// through the model. `padded_token_slots` equals `real_tokens` exactly when
/// every batch is length-homogeneous; the ratio between them is the padding
/// waste, which is what length-aware batching exists to keep near 1.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BatchStats {
    /// Forward passes run for this call.
    pub inference_calls: usize,
    /// `rows × padded_sequence_length`, summed over those forward passes.
    pub padded_token_slots: usize,
    /// Tokens the input actually contained, after truncation.
    pub real_tokens: usize,
}

/// How to obtain the model weights.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NeuralConfig {
    /// HuggingFace model id (e.g. `sentence-transformers/all-MiniLM-L6-v2`).
    pub model_id: String,
    /// Override the HuggingFace cache directory. `None` uses the default
    /// (`~/.cache/huggingface`).
    pub cache_dir: Option<PathBuf>,
    /// Air-gapped: load `config.json` / `tokenizer.json` / weights from this
    /// directory instead of downloading. Takes precedence over the hub.
    pub local_dir: Option<PathBuf>,
    /// Override the HuggingFace Hub base URL. `None` uses `HF_ENDPOINT` when
    /// that variable is set, otherwise `https://huggingface.co`. Tests point
    /// this at a closed local port so a blocked download never touches the
    /// network. `ApiBuilder::new()` does not read `HF_ENDPOINT` itself
    /// (hf-hub 0.4 only does that in `from_env`).
    pub hub_endpoint: Option<String>,
}

impl Default for NeuralConfig {
    fn default() -> Self {
        Self {
            model_id: DEFAULT_MODEL_ID.to_string(),
            cache_dir: None,
            local_dir: None,
            hub_endpoint: None,
        }
    }
}

/// Environment variable that sizes the CPU embedding workers
/// ([`embed_threads`]). Unset or `0` means one worker per available core.
pub const EMBED_THREADS_ENV: &str = "XERJ_EMBED_THREADS";

/// Workers that run CPU forward passes, one batch at a time each.
///
/// Candle's CPU matmul fans every GEMM out over rayon (`gemm`'s
/// `Parallelism::Rayon(get_num_threads())`, candle-core 0.11.1
/// `src/cpu_backend/mod.rs:1482-1487`; `gemm-common` 0.19.0
/// `src/gemm.rs:164-171` is a plain `into_par_iter` over the current pool),
/// and MiniLM's matrices are small (`rows × seq` by 384), so one forward
/// pass split across every core spends most of its CPU on fan-out and
/// wake-ups instead of arithmetic. On this repository's aarch64 build host
/// (20 cores, shared, load 12-29) the `neural_cpu` example measured 211
/// CPU-ms per real code passage with candle's default of 20 matmul threads
/// and 59 CPU-ms with `RAYON_NUM_THREADS=1`: 3.6x the CPU for the same
/// vectors. Nesting the GEMMs into a dedicated rayon pool (work stealing)
/// still cost 134 CPU-ms.
///
/// So batches run *data-parallel* instead: each worker owns a one-thread
/// rayon pool and runs whole forward passes inside it, so a batch's GEMMs,
/// softmax and layer norms (candle-nn `ops.rs` uses `par_chunks`) execute on
/// that one thread without splitting. [`NeuralEmbedder::embed_blocking`]
/// queues its length-homogeneous batches here and waits for them, so one
/// call with several batches uses several cores, and every concurrent
/// `_bulk` request shares the same bounded queue instead of each driving its
/// own forward passes into rayon's global pool. This is the
/// TEI shape — a router queue cut into token-budgeted batches feeding a fixed
/// set of model workers (`text-embeddings-inference` `core/src/queue.rs:
/// 150-170`, approach only).
///
/// Worker count and placement do not change any vector (each batch is still
/// one forward pass over the same rows), so they stay out of
/// [`asset_identity`].
pub fn embed_threads() -> usize {
    embed_workers().threads
}

type EmbedJob = Box<dyn FnOnce() + Send + 'static>;

struct EmbedWorkers {
    queue: std::sync::Mutex<std::sync::mpsc::Sender<EmbedJob>>,
    threads: usize,
}

fn embed_workers() -> &'static EmbedWorkers {
    static WORKERS: std::sync::OnceLock<EmbedWorkers> = std::sync::OnceLock::new();
    WORKERS.get_or_init(|| {
        let threads = std::env::var(EMBED_THREADS_ENV)
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1)
            });
        let (tx, rx) = std::sync::mpsc::channel::<EmbedJob>();
        let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
        let mut started = 0;
        for i in 0..threads {
            let rx = rx.clone();
            // #1122: through xerj_common, never a std spawn, so a refused
            // thread costs one worker, not the node.
            let name = format!("xerj-embed-{i}");
            let spawned = xerj_common::thread_spawn::spawn_detached(&name, None, move || {
                // A one-thread rayon pool made of this thread itself
                // (`use_current_thread`, as `xerj-engine` pools.rs
                // `inline_install`): candle's GEMMs and candle-nn's
                // `par_chunks` see one thread and run here, unsplit, and
                // building it starts no thread.
                let solo = match rayon::ThreadPoolBuilder::new()
                    .num_threads(1)
                    .use_current_thread()
                    .build()
                {
                    Ok(pool) => Some(pool),
                    Err(e) => {
                        tracing::warn!(error = %e, "embed worker: no one-thread pool; running batches unpinned");
                        None
                    }
                };
                loop {
                    let job = {
                        let guard = rx.lock().unwrap_or_else(|p| p.into_inner());
                        guard.recv()
                    };
                    let Ok(job) = job else { return };
                    match &solo {
                        Some(pool) => pool.install(job),
                        None => job(),
                    }
                }
            });
            if spawned.is_ok() {
                started += 1;
            }
        }
        EmbedWorkers {
            queue: std::sync::Mutex::new(tx),
            // No worker thread at all: `run_batches` falls back to the
            // caller's thread.
            threads: started,
        }
    })
}

/// Environment variable that picks the precision the model's weights and
/// activations run in on the CPU: `f32` or `f16`. Unset means
/// [`default_weight_dtype`].
pub const NEURAL_DTYPE_ENV: &str = "XERJ_NEURAL_DTYPE";

/// Half precision where the CPU has native FP16 arithmetic (an aarch64 build
/// with the `fp16` target feature, which `gemm` uses for its f16 kernels),
/// single precision everywhere else, where f16 would be converted per
/// element and run slower than f32.
///
/// Measured with the `neural_cpu` example on this repository's aarch64 build
/// host, 512 real code passages, 8 concurrent callers: f32 102.8 / 103.8
/// CPU-ms per passage, f16 78.7 / 78.5. Against the f32 vectors of the same
/// 256 passages the f16 vectors have cosine >= 0.99997 (mean 0.999984); bf16
/// was slower (122.5 CPU-ms) and further off (min 0.998), so it is not
/// offered.
///
/// Like the device ([`crate::device`]), the dtype is not part of
/// [`asset_identity`]: Metal is accepted against the CPU at a probe cosine of
/// [`crate::device::MIN_PROBE_COSINE`] (0.9999) without changing the
/// identity, and f16 against f32 sits above that bar (0.99997 measured), so
/// an index embedded under either keeps resuming under the other.
pub fn default_weight_dtype() -> DType {
    if cfg!(all(target_arch = "aarch64", target_feature = "fp16")) {
        DType::F16
    } else {
        DTYPE
    }
}

/// The dtype this process loads the model in: [`NEURAL_DTYPE_ENV`] when it
/// names `f32` or `f16`, else [`default_weight_dtype`].
pub fn weight_dtype() -> DType {
    match std::env::var(NEURAL_DTYPE_ENV).as_deref().map(str::trim) {
        Ok("f32") => DType::F32,
        Ok("f16") => DType::F16,
        _ => default_weight_dtype(),
    }
}

/// One padded forward pass, owned, so it can cross to an embed worker.
struct ForwardJob {
    model: std::sync::Arc<BertModel>,
    device: Device,
    ids: Vec<u32>,
    mask: Vec<u32>,
    batch: usize,
    seq_len: usize,
}

/// A loaded BERT sentence embedder. Cheap to share behind an `Arc`; `embed`
/// takes `&self` and is safe to call from many threads.
pub struct NeuralEmbedder {
    model: std::sync::Arc<BertModel>,
    tokenizer: Tokenizer,
    device: Device,
    dims: usize,
}

impl NeuralEmbedder {
    /// Output dimensionality (hidden size of the loaded model, e.g. 384).
    pub fn dims(&self) -> usize {
        self.dims
    }

    /// The device this embedder was placed on at load.
    pub fn device_kind(&self) -> DeviceKind {
        DeviceKind::of(&self.device)
    }

    /// Load the model, downloading from the HuggingFace Hub when it is not
    /// already cached (unless [`NeuralConfig::local_dir`] is set), on the
    /// device `XERJ_EMBED_DEVICE` selects (`auto` when unset; see
    /// [`crate::device`]). **Blocking** — the server runs this at startup,
    /// off the async executor (see [`crate::Embedder::preload_neural`]).
    pub fn load(cfg: &NeuralConfig) -> Result<Self> {
        Self::load_on(
            cfg,
            DeviceRequest::from_env(EMBED_DEVICE_ENV, DeviceRequest::Auto)?,
        )
    }

    /// [`Self::load`] with the device request given instead of read from the
    /// environment.
    pub fn load_on(cfg: &NeuralConfig, request: DeviceRequest) -> Result<Self> {
        Self::load_on_dtype(cfg, request, weight_dtype())
    }

    /// [`Self::load_on`] with the CPU dtype given instead of read from
    /// [`NEURAL_DTYPE_ENV`]. Metal always runs [`DTYPE`].
    pub fn load_on_dtype(
        cfg: &NeuralConfig,
        request: DeviceRequest,
        cpu_dtype: DType,
    ) -> Result<Self> {
        // Before any asset is resolved: a device this binary cannot provide
        // must not cost a model download before it is refused.
        crate::device::ensure_supported(EMBED_DEVICE_ENV, request)?;
        let (config_path, tokenizer_path, weights_path) = match &cfg.local_dir {
            Some(dir) => resolve_local(dir)?,
            None => resolve_from_hub(cfg)?,
        };

        let config_json = std::fs::read_to_string(&config_path)
            .with_context(|| format!("read model config {}", config_path.display()))?;
        let config: Config = serde_json::from_str(&config_json)
            .with_context(|| format!("parse model config {}", config_path.display()))?;
        let dims = config.hidden_size;

        let mut tokenizer = Tokenizer::from_file(&tokenizer_path)
            .map_err(|e| anyhow!("load tokenizer {}: {e}", tokenizer_path.display()))?;
        // Tokenize WITHOUT padding. Padding to the longest member of whatever
        // the caller handed us is exactly the cost this backend used to pay:
        // one long chunk in a window of short lines charged every short line
        // the long chunk's length. `embed_blocking` groups rows by length and
        // pads each group to its own longest row instead (see
        // [`crate::microbatch`]), so padding is applied here, per batch.
        tokenizer.with_padding(None);
        // Clamp over-long passages to the model's positional limit.
        tokenizer
            .with_truncation(Some(TruncationParams {
                max_length: MAX_TOKENS,
                ..Default::default()
            }))
            .map_err(|e| anyhow!("configure tokenizer truncation: {e}"))?;

        let build = |device: &Device| -> Result<Self> {
            // Safetensors is memory-mapped; the file must outlive the model,
            // which it does (candle copies tensors into the VarBuilder-backed
            // model, onto `device`).
            let vb = unsafe {
                VarBuilder::from_mmaped_safetensors(
                    std::slice::from_ref(&weights_path),
                    if matches!(device, Device::Cpu) {
                        cpu_dtype
                    } else {
                        DTYPE
                    },
                    device,
                )
                .with_context(|| format!("map weights {}", weights_path.display()))?
            };
            let model =
                BertModel::load(vb, &config).map_err(|e| anyhow!("load BERT model: {e}"))?;
            Ok(Self {
                model: std::sync::Arc::new(model),
                tokenizer: tokenizer.clone(),
                device: device.clone(),
                dims,
            })
        };
        let probe = DEVICE_PROBE_PASSAGES.map(str::to_string);
        let (embedder, _device) = crate::device::place(
            "neural embedder",
            EMBED_DEVICE_ENV,
            request,
            build,
            |embedder: &Self| embedder.embed_blocking(&probe),
            |cpu: &Vec<Vec<f32>>, metal: &Vec<Vec<f32>>| crate::device::vectors_agree(cpu, metal),
        )?;
        Ok(embedder)
    }

    /// Embed a batch of passages into L2-normalized sentence vectors using
    /// attention-masked mean pooling (the sentence-transformers convention).
    /// **Blocking** (compute-bound on the CPU, waits on the GPU under Metal)
    /// — call via `spawn_blocking`.
    ///
    /// Output order matches input order regardless of how the passages were
    /// grouped internally.
    pub fn embed_blocking(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.embed_blocking_stats(texts).map(|(vectors, _)| vectors)
    }

    /// Tokenized length of each passage, after truncation to [`MAX_TOKENS`].
    ///
    /// The cost of one forward pass is `rows × padded_sequence_length`, so
    /// these lengths are what any batching decision has to be made on; the
    /// throughput harness uses them to price a plan without running it.
    pub fn token_lengths(&self, texts: &[String]) -> Result<Vec<usize>> {
        Ok(self
            .tokenizer
            .encode_batch(texts.to_vec(), true)
            .map_err(|e| anyhow!("tokenize batch: {e}"))?
            .iter()
            .map(|enc| enc.get_ids().len().min(MAX_TOKENS))
            .collect())
    }

    /// [`Self::embed_blocking`], additionally reporting how much work the call
    /// actually pushed through the model. Used by the throughput harness and
    /// by the padding regression test; behaviour is otherwise identical.
    pub fn embed_blocking_stats(&self, texts: &[String]) -> Result<(Vec<Vec<f32>>, BatchStats)> {
        if texts.is_empty() {
            return Ok((vec![], BatchStats::default()));
        }

        let encodings = self
            .tokenizer
            .encode_batch(texts.to_vec(), true)
            .map_err(|e| anyhow!("tokenize batch: {e}"))?;
        // The tokenizer truncates at MAX_TOKENS and no longer pads, so these
        // are the real per-passage lengths.
        let lengths = encodings
            .iter()
            .map(|enc| enc.get_ids().len().min(MAX_TOKENS))
            .collect::<Vec<_>>();

        let mut stats = BatchStats {
            real_tokens: lengths.iter().sum(),
            ..BatchStats::default()
        };
        let mut ordered = vec![Vec::new(); texts.len()];
        let mut planned = Vec::new();
        let mut jobs = Vec::new();
        for rows in group_by_padded_cost(&lengths, MAX_BATCH_ROWS, PADDED_TOKEN_BUDGET) {
            let seq_len = rows.iter().map(|&i| lengths[i]).max().unwrap_or(0);
            if seq_len == 0 {
                // All-empty group — zero vectors of the right width.
                for i in rows {
                    ordered[i] = vec![0.0; self.dims];
                }
                continue;
            }
            stats.inference_calls += 1;
            stats.padded_token_slots += rows.len() * seq_len;
            jobs.push(self.forward_job(&encodings, &rows, &lengths, seq_len));
            planned.push(rows);
        }
        for (rows, vectors) in planned.into_iter().zip(self.run_batches(jobs)) {
            for (i, vector) in rows.into_iter().zip(vectors?) {
                ordered[i] = vector;
            }
        }
        Ok((ordered, stats))
    }

    /// Run `jobs` and return their vectors in job order.
    ///
    /// A lone text (a query) runs on the caller's thread, where candle's
    /// default matmul threading gives the lowest latency on an idle machine,
    /// and it never waits behind an ingest batch in the worker queue. Metal
    /// serialises on the GPU, so it also stays on the caller. Everything else
    /// is queued to the [`embed_threads`] workers.
    fn run_batches(&self, jobs: Vec<ForwardJob>) -> Vec<Result<Vec<Vec<f32>>>> {
        let rows: usize = jobs.iter().map(|j| j.batch).sum();
        let workers = embed_workers();
        if rows <= 1 || workers.threads == 0 || !matches!(self.device, Device::Cpu) {
            return jobs.into_iter().map(ForwardJob::run).collect();
        }
        let count = jobs.len();
        let (tx, rx) = std::sync::mpsc::channel::<(usize, Result<Vec<Vec<f32>>>)>();
        let mut results: Vec<Option<Result<Vec<Vec<f32>>>>> = (0..count).map(|_| None).collect();
        {
            let queue = workers.queue.lock().unwrap_or_else(|p| p.into_inner());
            for (i, job) in jobs.into_iter().enumerate() {
                let tx = tx.clone();
                let task: EmbedJob = Box::new(move || {
                    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.run()))
                        .unwrap_or_else(|_| Err(anyhow!("neural forward pass panicked")));
                    let _ = tx.send((i, out));
                });
                if let Err(std::sync::mpsc::SendError(task)) = queue.send(task) {
                    // Every worker is gone; run it here.
                    task();
                }
            }
        }
        drop(tx);
        for (i, out) in rx.iter() {
            results[i] = Some(out);
        }
        results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| Err(anyhow!("neural forward pass lost its result"))))
            .collect()
    }

    /// Build one rectangular forward pass over `rows`, right-padding each
    /// row to `seq_len` with [`PAD_TOKEN_ID`] and attention-mask 0. Its
    /// vectors come back in `rows` order.
    fn forward_job(
        &self,
        encodings: &[Encoding],
        rows: &[usize],
        lengths: &[usize],
        seq_len: usize,
    ) -> ForwardJob {
        let batch = rows.len();
        let mut ids: Vec<u32> = Vec::with_capacity(batch * seq_len);
        let mut mask: Vec<u32> = Vec::with_capacity(batch * seq_len);
        for &row in rows {
            let len = lengths[row];
            ids.extend_from_slice(&encodings[row].get_ids()[..len]);
            ids.resize(ids.len() + (seq_len - len), PAD_TOKEN_ID);
            mask.extend_from_slice(&encodings[row].get_attention_mask()[..len]);
            mask.resize(mask.len() + (seq_len - len), 0);
        }
        ForwardJob {
            model: self.model.clone(),
            device: self.device.clone(),
            ids,
            mask,
            batch,
            seq_len,
        }
    }
}

impl ForwardJob {
    fn run(self) -> Result<Vec<Vec<f32>>> {
        let ForwardJob {
            model,
            device,
            ids,
            mask,
            batch,
            seq_len,
        } = self;
        let input_ids = Tensor::from_vec(ids, (batch, seq_len), &device)
            .map_err(|e| anyhow!("build input_ids tensor: {e}"))?;
        let attention_mask = Tensor::from_vec(mask, (batch, seq_len), &device)
            .map_err(|e| anyhow!("build attention_mask tensor: {e}"))?;
        let token_type_ids = input_ids
            .zeros_like()
            .map_err(|e| anyhow!("build token_type_ids: {e}"))?;

        // (batch, seq_len, hidden)
        let hidden = model
            .forward(&input_ids, &token_type_ids, Some(&attention_mask))
            .map_err(|e| anyhow!("bert forward: {e}"))?
            .to_dtype(DType::F32)
            .map_err(|e| anyhow!("hidden to f32: {e}"))?;

        // Attention-masked mean pooling: sum(token * mask) / sum(mask).
        let mask_f = attention_mask
            .to_dtype(DType::F32)
            .and_then(|m| m.unsqueeze(2)) // (batch, seq_len, 1)
            .map_err(|e| anyhow!("mask to f32: {e}"))?;
        let summed = hidden
            .broadcast_mul(&mask_f)
            .and_then(|h| h.sum(1)) // (batch, hidden)
            .map_err(|e| anyhow!("masked sum: {e}"))?;
        let counts = mask_f
            .sum(1) // (batch, 1)
            .and_then(|c| c.clamp(1e-9, f32::INFINITY))
            .map_err(|e| anyhow!("mask counts: {e}"))?;
        let mean = summed
            .broadcast_div(&counts)
            .map_err(|e| anyhow!("mean pool: {e}"))?;

        // L2 normalize each row.
        let norm = mean
            .sqr()
            .and_then(|s| s.sum_keepdim(1))
            .and_then(|s| s.sqrt())
            .and_then(|n| n.clamp(1e-12, f32::INFINITY))
            .map_err(|e| anyhow!("l2 norm: {e}"))?;
        let normed = mean
            .broadcast_div(&norm)
            .map_err(|e| anyhow!("normalize: {e}"))?;

        normed
            .to_vec2::<f32>()
            .map_err(|e| anyhow!("read embeddings: {e}"))
    }
}

/// Passages in one ingest-rate probe. 32 rows of 512 ASCII characters fit one
/// length-aware forward pass under [`PADDED_TOKEN_BUDGET`] for prose-like
/// text, which is the shape `semantic_text` chunks are cut to.
pub const INGEST_PROBE_PASSAGES: usize = 32;

/// Characters (and bytes — the probe is ASCII) in each probe passage.
pub const INGEST_PROBE_CHARS: usize = 512;

/// Time one batch of ingest-shaped passages.
///
/// One untimed warmup passage runs first, so the timed call is not the
/// process's first Candle forward (on Metal a first use of a kernel also
/// compiles it). The rate is that of the device the embedder was placed on.
/// Returns `None` when the call fails or the clock reports 0 ms — that is
/// "not measured", not a rate of infinity. The result is not part of
/// [`asset_identity`]: batching, device and wall time do not change what the
/// identity has to name.
pub fn measure_ingest_probe(
    embedder: &NeuralEmbedder,
) -> Option<xerj_common::config::NeuralIngestProbe> {
    let passage = ingest_probe_passage();
    debug_assert_eq!(passage.len(), INGEST_PROBE_CHARS);
    let warmup = embedder
        .embed_blocking(std::slice::from_ref(&passage))
        .ok()?;
    if warmup.len() != 1 {
        return None;
    }
    let texts = vec![passage; INGEST_PROBE_PASSAGES];
    let started = std::time::Instant::now();
    let vectors = embedder.embed_blocking(&texts).ok()?;
    let millis = u64::try_from(started.elapsed().as_millis()).ok()?;
    if millis == 0 || vectors.len() != INGEST_PROBE_PASSAGES {
        return None;
    }
    Some(xerj_common::config::NeuralIngestProbe {
        bytes: (INGEST_PROBE_CHARS * INGEST_PROBE_PASSAGES) as u64,
        passages: INGEST_PROBE_PASSAGES as u32,
        millis,
    })
}

fn ingest_probe_passage() -> String {
    let unit = "fn embed_passage(text: &str) -> Vec<f32> { hash_tokens(text) } ";
    let mut passage = String::with_capacity(INGEST_PROBE_CHARS);
    while passage.len() < INGEST_PROBE_CHARS {
        passage.push_str(unit);
    }
    passage.truncate(INGEST_PROBE_CHARS);
    passage
}

/// How [`NeuralEmbedder::embed_blocking`] turns per-token hidden states into
/// one vector. Part of the identity: the same weights pooled differently are a
/// different embedder.
pub const POOLING: &str = "attention-mask-mean+l2-normalize";

/// Content address of the three files a [`NeuralEmbedder`] is built from.
///
/// A *configured model id* cannot identify an embedder: `all-MiniLM-L6-v2`
/// names a mutable hub pointer, and [`NeuralConfig::local_dir`] names a
/// directory whose contents can be swapped underneath a running server. The
/// bytes can, which is how Lucene decides whether a replicated file may be
/// reused — `ReplicaNode.fileIsIdentical` compares length + header id +
/// checksum rather than trusting the name
/// (`lucene/replicator/src/java/org/apache/lucene/replicator/nrt/ReplicaNode.java:855`),
/// on top of `CodecUtil.checkIndexHeaderID` / `retrieveChecksum`
/// (`lucene/core/src/java/org/apache/lucene/codecs/CodecUtil.java:364`, `:526`).
/// APPROACH ONLY — nothing is copied; the digest below is our own.
///
/// # What is deliberately NOT in here
///
/// Only inputs that can move a vector belong in an execution identity; an
/// identity that moves without the vectors moving is exactly the false
/// "identity changed" this replaces (#487). So these are excluded on purpose:
///
///   * **the model id and the resolved file paths** — two hosts holding the
///     same bytes under different names or directories must be able to resume
///     each other's generation, and a path would also leak into the wire
///     identity, which is documented as privacy-safe;
///   * **`MAX_BATCH_ROWS` / `PADDED_TOKEN_BUDGET`** ([`crate::microbatch`]) —
///     they decide how rows are grouped into forward passes, not what any row
///     computes. Padded positions carry attention-mask 0 and are dropped by
///     the masked mean, so regrouping the same passages returns the same
///     vectors. #366 retuned this batching with no vector change, and an
///     identity that folded it in would have failed every resume across that
///     release for nothing;
///   * **thread count, device, host CPU features** — same reason, and they are
///     not stable across the machines that must agree on one corpus. The
///     device is the sharpest case since Metal ([`crate::device`]): Metal
///     kernels sum in a different order, so its vectors can differ from the
///     CPU's in the low-order bits, which the load-time probe bounds against the
///     CPU (cosine at or above [`crate::device::MIN_PROBE_COSINE`]). Folding
///     the device in here would refuse every resume and every index open
///     across a device switch over vectors that agree to that bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetIdentity {
    /// sha256 of `model.safetensors` — the weights.
    pub model_sha256: String,
    /// sha256 of `tokenizer.json` — the vocabulary and pre-tokenizer.
    pub tokenizer_sha256: String,
    /// sha256 of `config.json`. Hashed whole rather than field-by-field: it
    /// parameterises the architecture candle instantiates, and enumerating the
    /// fields that matter would silently miss any new one. The cost is that a
    /// whitespace-only edit to a hand-managed `local_model_dir` copy moves the
    /// identity even though the vectors do not — over-strict (fail-closed) on
    /// a file that is byte-stable when it comes from the hub cache.
    pub config_sha256: String,
    /// `hidden_size` from the resolved `config.json` — the width of every
    /// vector this embedder produces, and the same value
    /// [`NeuralEmbedder::dims`] reports, read here without loading the model.
    pub dimensions: usize,
}

/// Why a neural model could not be content-addressed, split in two on purpose.
///
/// `EmbeddingExecutionIdentity` is documented as never carrying model paths or
/// model names across the API boundary, and a resolution failure is precisely
/// where a filesystem path would otherwise escape into
/// `non_resumable_reason` — the failure text is the one part of the identity
/// that is not a digest. So the caller reports [`Self::asset`] on the wire and
/// logs [`Self::detail`] locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetIdentityError {
    /// What could not be read, as a bare asset name. Contains no path, no
    /// directory and no model id, so it is safe to return to a remote client.
    pub asset: &'static str,
    /// The same failure with everything useful for an operator in it —
    /// resolved paths, the configured model id, the underlying io error. For
    /// this server's own log, never for a response body.
    pub detail: String,
}

impl AssetIdentityError {
    fn new(asset: &'static str, detail: impl std::fmt::Display) -> Self {
        Self {
            asset,
            detail: detail.to_string(),
        }
    }
}

impl std::fmt::Display for AssetIdentityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for AssetIdentityError {}

/// Content-address the assets `cfg` resolves to.
///
/// Resolution takes exactly the path [`NeuralEmbedder::load`] takes (local
/// directory when set, hub cache otherwise), so a server that is able to embed
/// is always able to state what it embeds with, and one that cannot resolve its
/// assets reports *which asset* failed instead of a fabricated identity.
///
/// `ApiRepo::get` consults the local cache before the network (hf-hub 0.4
/// `api/sync.rs:709`), so a warm cache resolves offline; a cold one downloads
/// the same ~90 MB the first embed would have downloaded anyway.
///
/// Memoised per [`NeuralConfig`] for the process lifetime — the digest reads
/// ~90 MB and the caller is a request path (measured on this box: 71–77 ms on
/// the first call for MiniLM, 0 ms after). That memo is also what makes the
/// identity *stable within a process*: assets swapped under a running server
/// are not noticed until restart, which is the same bargain the ONNX arm makes
/// with its `runtime_onnx_assets` cell.
pub fn asset_identity(
    cfg: &NeuralConfig,
) -> std::result::Result<AssetIdentity, AssetIdentityError> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    type Memo = HashMap<NeuralConfig, std::result::Result<AssetIdentity, AssetIdentityError>>;
    static IDENTITIES: OnceLock<Mutex<Memo>> = OnceLock::new();

    let identities = IDENTITIES.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(cached) = identities
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(cfg)
    {
        return cached.clone();
    }
    // Computed outside the lock: hashing is seconds of I/O on a cold cache and
    // must not serialise every other configuration behind it. Two threads
    // racing the same config compute the same answer, so the double insert is
    // harmless.
    let computed = compute_asset_identity(cfg);
    identities
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(cfg.clone(), computed.clone());
    computed
}

fn compute_asset_identity(
    cfg: &NeuralConfig,
) -> std::result::Result<AssetIdentity, AssetIdentityError> {
    let (config_path, tokenizer_path, weights_path) = match &cfg.local_dir {
        Some(dir) => resolve_local_assets(dir)?,
        None => resolve_from_hub(cfg)
            // The hub error names the model id and the cache path; neither may
            // reach a client, so only the generic label travels.
            .map_err(|e| AssetIdentityError::new("the model download", format!("{e:#}")))?,
    };
    let config_json = std::fs::read(&config_path).map_err(|e| {
        AssetIdentityError::new(
            "config.json",
            format!("read model config {}: {e}", config_path.display()),
        )
    })?;
    let config: Config = serde_json::from_slice(&config_json).map_err(|e| {
        AssetIdentityError::new(
            "config.json",
            format!("parse model config {}: {e}", config_path.display()),
        )
    })?;
    Ok(AssetIdentity {
        model_sha256: file_sha256(&weights_path, "model.safetensors")?,
        tokenizer_sha256: file_sha256(&tokenizer_path, "tokenizer.json")?,
        config_sha256: format!("{:x}", Sha256::digest(&config_json)),
        dimensions: config.hidden_size,
    })
}

/// Streamed sha256 — the weights are ~90 MB and must not be held in memory
/// just to be digested.
fn file_sha256(
    path: &Path,
    asset: &'static str,
) -> std::result::Result<String, AssetIdentityError> {
    use std::io::Read;

    let fail = |e: std::io::Error| {
        AssetIdentityError::new(
            asset,
            format!("read embedding asset {}: {e}", path.display()),
        )
    };
    let mut file = std::fs::File::open(path).map_err(fail)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let read = file.read(&mut buf).map_err(fail)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Resolve the three model files from a local directory (air-gapped).
fn resolve_local(dir: &Path) -> Result<(PathBuf, PathBuf, PathBuf)> {
    // `load` wants the operator-facing text, paths and all; only the identity
    // endpoint has to keep the path off the wire.
    resolve_local_assets(dir).map_err(|e| anyhow!("{}", e.detail))
}

/// [`resolve_local`], keeping the failing asset separable from the path it was
/// looked for at — see [`AssetIdentityError`].
fn resolve_local_assets(
    dir: &Path,
) -> std::result::Result<(PathBuf, PathBuf, PathBuf), AssetIdentityError> {
    let config = dir.join("config.json");
    let tokenizer = dir.join("tokenizer.json");
    let weights = find_local_weights(dir)?;
    for (asset, p) in [("config.json", &config), ("tokenizer.json", &tokenizer)] {
        if !p.exists() {
            return Err(AssetIdentityError::new(
                asset,
                format!("local model dir {} is missing {asset}", dir.display()),
            ));
        }
    }
    Ok((config, tokenizer, weights))
}

/// Prefer `model.safetensors`; candle cannot read PyTorch `.bin` weights.
fn find_local_weights(dir: &Path) -> std::result::Result<PathBuf, AssetIdentityError> {
    let st = dir.join("model.safetensors");
    if st.exists() {
        return Ok(st);
    }
    Err(AssetIdentityError::new(
        "model.safetensors",
        format!(
            "local model dir {} has no model.safetensors (candle requires safetensors, \
             not pytorch_model.bin)",
            dir.display()
        ),
    ))
}

/// The single startup error for a neural model that cannot be loaded.
///
/// Callers that refuse to start (#1840) use this text so the operator sees
/// the cause once, plus the two ways out: lexical, or an offline / mirrored
/// model. Lexical is named as a different command, never as a silent swap —
/// those vectors are not comparable with neural vectors (#1189).
pub fn startup_failure_message(model_id: &str, error: &anyhow::Error) -> String {
    format!(
        "embedding.mode=neural failed to load model {model_id}: {error:#}. \
         Refusing to start. Lexical vectors are not comparable with neural vectors, \
         so this process will not switch to the lexical embedder or keep running and \
         fail every ingest. To index without a model, restart with: \
         xerj --embed-mode lexical. To keep neural offline, set \
         embedding.local_model_dir to a directory containing config.json, \
         tokenizer.json and model.safetensors. To use a HuggingFace mirror, set \
         HF_ENDPOINT to the mirror base URL and start again."
    )
}

/// Download (or read from cache) the model files from the HuggingFace Hub.
///
/// The server calls this at startup when `--embed-mode neural` is requested,
/// before it listens. The first start on a fresh machine pulls the weights
/// (~90 MB for MiniLM); every start after that is a cache hit. A progress bar
/// is shown (hf-hub writes it to stderr) so a download is not mistaken for a
/// hang.
fn resolve_from_hub(cfg: &NeuralConfig) -> Result<(PathBuf, PathBuf, PathBuf)> {
    use hf_hub::api::sync::ApiBuilder;

    let model_id = cfg.model_id.as_str();
    // `ApiBuilder::new()` does not read `HF_ENDPOINT` (hf-hub 0.4 reserved
    // that for `from_env`, which also relocates the cache via `HF_HOME`).
    // Keep the historical cache directory and apply only the mirror URL,
    // unless the caller set `model_cache_dir` / `hub_endpoint`.
    let mut builder = ApiBuilder::new().with_progress(true).with_retries(0);
    if let Some(dir) = &cfg.cache_dir {
        builder = builder.with_cache_dir(dir.clone());
    }
    if let Some(endpoint) = hub_endpoint_override(cfg) {
        builder = builder.with_endpoint(endpoint);
    }
    let api = builder
        .build()
        .with_context(|| "init HuggingFace hub client")?;
    let repo = api.model(model_id.to_string());

    // Small metadata first (fast), then the big weights file. If the weights
    // are not already cached, this is the one-time download.
    let config = repo
        .get("config.json")
        .with_context(|| format!("fetch config.json for {model_id}"))?;
    let tokenizer = repo
        .get("tokenizer.json")
        .with_context(|| format!("fetch tokenizer.json for {model_id}"))?;
    let cached = config
        .parent()
        .map(|d| d.join("model.safetensors").exists())
        .unwrap_or(false);
    if !cached {
        tracing::info!(
            model = %model_id,
            "neural embedder: downloading model weights from HuggingFace \
             (one-time, ~90 MB for MiniLM; cached for every later start)…"
        );
    }
    let weights = repo.get("model.safetensors").with_context(|| {
        format!(
            "fetch model.safetensors for {model_id} (candle requires safetensors weights). \
             If this host has no internet, pre-download the model and point \
             `embedding.local_model_dir` at the folder holding config.json / \
             tokenizer.json / model.safetensors."
        )
    })?;
    tracing::info!(model = %model_id, dtype = ?weight_dtype(), "neural embedder: model ready");
    Ok((config, tokenizer, weights))
}

/// Explicit [`NeuralConfig::hub_endpoint`], otherwise a non-empty `HF_ENDPOINT`.
fn hub_endpoint_override(cfg: &NeuralConfig) -> Option<String> {
    if let Some(endpoint) = cfg
        .hub_endpoint
        .as_deref()
        .map(str::trim)
        .filter(|endpoint| !endpoint.is_empty())
    {
        return Some(endpoint.to_string());
    }
    std::env::var("HF_ENDPOINT")
        .ok()
        .map(|endpoint| endpoint.trim().to_string())
        .filter(|endpoint| !endpoint.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cosine(a: &[f32], b: &[f32]) -> f32 {
        a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>()
    }

    /// Live test: downloads MiniLM on first run and checks that neural
    /// embeddings capture semantic similarity (paraphrase > unrelated),
    /// which the lexical feature-hash embedder cannot do. Network + ~90 MB
    /// download, so it is `#[ignore]`d — run explicitly:
    ///   cargo test -p xerj-ai --features neural -- --ignored --nocapture
    #[test]
    #[ignore]
    fn neural_captures_semantic_similarity() {
        let emb = NeuralEmbedder::load(&NeuralConfig::default()).expect("load MiniLM");
        assert_eq!(emb.dims(), 384, "MiniLM is 384-dim");

        let texts = vec![
            "A man is playing a guitar on stage.".to_string(),
            "A musician performs with his guitar at a concert.".to_string(),
            "The quarterly financial report shows rising interest rates.".to_string(),
        ];
        let vecs = emb.embed_blocking(&texts).expect("embed");
        assert_eq!(vecs.len(), 3);
        assert_eq!(vecs[0].len(), 384);

        // Each vector is L2-normalized, so cosine == dot product.
        let norm0 = cosine(&vecs[0], &vecs[0]).sqrt();
        assert!(
            (norm0 - 1.0).abs() < 1e-3,
            "vectors should be L2-normalized"
        );

        let sim_paraphrase = cosine(&vecs[0], &vecs[1]);
        let sim_unrelated = cosine(&vecs[0], &vecs[2]);
        eprintln!("paraphrase cos = {sim_paraphrase:.4}, unrelated cos = {sim_unrelated:.4}");
        assert!(
            sim_paraphrase > sim_unrelated + 0.15,
            "neural embedder must rank the paraphrase far above the unrelated \
             sentence (got paraphrase={sim_paraphrase:.3}, unrelated={sim_unrelated:.3})"
        );
    }

    /// The ~512-character chunk `TextChunker` emits for a long field.
    fn long_passage() -> String {
        let mut s = String::new();
        while s.len() < 512 {
            s.push_str(
                "the graph builder links each new node to its diverse neighbors and prunes the \
                 candidate list before the next level is entered. ",
            );
        }
        s.truncate(512);
        s
    }

    /// ~120 characters, the document shape measured in issue #366.
    fn short_passage(i: usize) -> String {
        format!(
            "method selectAndLinkDiverse{i} in HnswGraphBuilder.java. Select neighbors and \
                 return a mask of the ones kept."
        )
    }

    /// Regression for #366. A window that mixes one long chunk with many short
    /// lines must not charge the short lines the long chunk's length.
    ///
    /// Before length-aware batching this ran as ONE rectangular forward pass of
    /// 64 rows padded to the long chunk, i.e. `padded_token_slots` ≈ 3× the
    /// tokens the input actually held; measured wall time on the same box went
    /// 40 → 146 passages/s when this bound started holding.
    ///
    /// Live test (needs the MiniLM weights), so `#[ignore]`d:
    ///   cargo test -p xerj-ai --features neural -- --ignored --nocapture
    #[test]
    #[ignore]
    fn mixed_length_window_does_not_pad_short_passages_up_to_the_long_one() {
        let emb = NeuralEmbedder::load(&NeuralConfig::default()).expect("load MiniLM");

        let mut texts = vec![long_passage()];
        texts.extend((0..63).map(short_passage));
        let (vectors, stats) = emb.embed_blocking_stats(&texts).expect("embed");

        assert_eq!(vectors.len(), texts.len());
        eprintln!(
            "forwards={} padded_slots={} real_tokens={} ratio={:.2}",
            stats.inference_calls,
            stats.padded_token_slots,
            stats.real_tokens,
            stats.padded_token_slots as f64 / stats.real_tokens as f64
        );
        assert!(
            stats.padded_token_slots * 2 <= stats.real_tokens * 3,
            "padding waste must stay under 1.5×: {} padded slots for {} real tokens \
             ({} forward passes)",
            stats.padded_token_slots,
            stats.real_tokens,
            stats.inference_calls
        );
    }

    /// Off macOS, `metal` is refused before any asset is resolved: the error
    /// names the device and not the missing model directory, so a device this
    /// binary cannot provide never costs a model download first.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn metal_off_macos_is_refused_before_the_model_is_resolved() {
        let parent = tempfile::tempdir().expect("tempdir");
        let cfg = NeuralConfig {
            local_dir: Some(parent.path().join("no-such-model")),
            ..NeuralConfig::default()
        };
        // `NeuralEmbedder` is not `Debug`, so `expect_err` cannot name the Ok side.
        let metal = match NeuralEmbedder::load_on(&cfg, DeviceRequest::Metal) {
            Ok(_) => panic!("metal cannot load off macOS"),
            Err(e) => format!("{e:#}"),
        };
        assert!(metal.contains("XERJ_EMBED_DEVICE=metal"), "{metal}");
        assert!(metal.contains("macOS"), "{metal}");
        assert!(
            !metal.contains("no-such-model"),
            "the device must be refused before the model is looked up: {metal}"
        );
        // The same config on the CPU gets as far as the missing directory,
        // which is what shows the order above.
        let cpu = match NeuralEmbedder::load_on(&cfg, DeviceRequest::Cpu) {
            Ok(_) => panic!("there is no model to load"),
            Err(e) => format!("{e:#}"),
        };
        assert!(cpu.contains("no-such-model"), "{cpu}");
    }

    /// What `auto` picks must embed like the CPU: bit-identically where it
    /// picks the CPU (every non-macOS host, or a Mac whose Metal was
    /// refused), and within the probe's floor where it picks Metal. On a Mac
    /// this is the measurement [`crate::device::MIN_PROBE_COSINE`] was chosen
    /// without, over a real 64-passage mixed-length window. Live test (needs
    /// the MiniLM weights), so `#[ignore]`d:
    ///   cargo test -p xerj-ai --features neural -- --ignored --nocapture auto_device
    #[test]
    #[ignore]
    fn auto_device_embeds_like_the_cpu() {
        let cfg = NeuralConfig::default();
        let cpu = NeuralEmbedder::load_on(&cfg, DeviceRequest::Cpu).expect("load on the CPU");
        let auto = NeuralEmbedder::load_on(&cfg, DeviceRequest::Auto).expect("load under auto");
        assert_eq!(cpu.device_kind(), DeviceKind::Cpu);

        let mut texts = vec![long_passage()];
        texts.extend((0..63).map(short_passage));
        let on_cpu = cpu.embed_blocking(&texts).expect("embed on the CPU");
        let on_auto = auto.embed_blocking(&texts).expect("embed under auto");
        eprintln!("auto placed the embedder on {}", auto.device_kind());
        match auto.device_kind() {
            DeviceKind::Cpu => assert!(
                on_cpu == on_auto,
                "two CPU loads of the same model must embed bit-identically"
            ),
            DeviceKind::Metal => {
                let summary = crate::device::vectors_agree(&on_cpu, &on_auto)
                    .unwrap_or_else(|why| panic!("Metal disagrees with the CPU: {why}"));
                eprintln!("metal vs cpu over {} passages: {summary}", texts.len());
            }
        }
    }

    /// Half precision on the CPU must stay inside the bar Metal is held to
    /// against the CPU ([`crate::device::MIN_PROBE_COSINE`]), over the same
    /// mixed-length, padded window. Live test, so `#[ignore]`d:
    ///   cargo test -p xerj-ai --features neural -- --ignored f16_embeds_like_f32
    #[test]
    #[ignore]
    fn f16_embeds_like_f32() {
        let cfg = NeuralConfig::default();
        let f32_model =
            NeuralEmbedder::load_on_dtype(&cfg, DeviceRequest::Cpu, DType::F32).expect("load f32");
        let f16_model =
            NeuralEmbedder::load_on_dtype(&cfg, DeviceRequest::Cpu, DType::F16).expect("load f16");
        let mut texts = vec![long_passage()];
        texts.extend((0..63).map(short_passage));
        let a = f32_model.embed_blocking(&texts).expect("embed f32");
        let b = f16_model.embed_blocking(&texts).expect("embed f16");
        let summary = crate::device::vectors_agree(&a, &b)
            .unwrap_or_else(|why| panic!("f16 disagrees with f32: {why}"));
        eprintln!("f16 vs f32 over {} passages: {summary}", texts.len());
    }

    /// Grouping reorders rows internally; the vectors that come back must still
    /// line up with the inputs, and must match what each passage gets on its
    /// own. Live test, so `#[ignore]`d.
    #[test]
    #[ignore]
    fn grouping_preserves_input_order() {
        let emb = NeuralEmbedder::load(&NeuralConfig::default()).expect("load MiniLM");

        // Deliberately interleaved lengths so the length sort has to reorder.
        let texts = vec![
            long_passage(),
            short_passage(1),
            "a".to_string(),
            long_passage(),
            short_passage(2),
        ];
        let batched = emb.embed_blocking(&texts).expect("embed batch");
        assert_eq!(batched.len(), texts.len());
        for (i, text) in texts.iter().enumerate() {
            let alone = emb
                .embed_blocking(std::slice::from_ref(text))
                .expect("embed alone");
            let sim = cosine(&batched[i], &alone[0]);
            assert!(
                sim > 0.999,
                "row {i} came back out of order or altered: cosine {sim:.4} against the \
                 same passage embedded alone"
            );
        }
    }
}
