//! CPU-cost harness for the built-in Candle neural embedder.
//!
//! `neural_throughput` reports wall-clock passages/s, which on a shared host
//! measures the host's load as much as the model. This harness reports the
//! process CPU time spent per passage and per token as well, so two
//! configurations can be compared on a busy machine:
//!
//! ```sh
//! XERJ_NEURAL_CORPUS=/path/to/folder XERJ_NEURAL_PASSAGES=1024 \
//! XERJ_NEURAL_CONCURRENCY=1 XERJ_EMBED_THREADS=8 \
//!   cargo run --release -p xerj-ai --features neural --example neural_cpu
//! ```
//!
//! * `XERJ_NEURAL_CORPUS` — folder whose files are chunked exactly as ingest
//!   chunks a `semantic_text` field (512 characters, 64 overlap).
//! * `XERJ_NEURAL_PASSAGES` — passages taken from the corpus (default 1024).
//! * `XERJ_NEURAL_CONCURRENCY` — threads calling `embed_blocking` at once,
//!   each on its own 64-passage windows (default 1). This is the shape of
//!   several `_bulk` requests embedding on one node at the same time.
//! * `XERJ_EMBED_THREADS` — size of the embedding pool every forward pass
//!   runs on (`xerj_ai::neural::embed_threads`; default one per core).
//! * `RAYON_NUM_THREADS` — the split count candle hands `gemm`.
//! * `CANDLE_NUM_THREADS` — candle's elementwise pool; 1 unless set, as in
//!   the server (xerj-server `default_candle_threads`).
//!
//! CPU time is the process's `utime + stime` from `/proc/self/stat` (Linux);
//! elsewhere only wall time is printed.

use std::time::Instant;

use xerj_ai::neural::{NeuralConfig, NeuralEmbedder};
use xerj_ai::TextChunker;

fn process_cpu_secs() -> Option<f64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let rest = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let utime: f64 = fields.get(11)?.parse().ok()?;
    let stime: f64 = fields.get(12)?.parse().ok()?;
    // USER_HZ is 100 on every Linux this project ships for.
    Some((utime + stime) / 100.0)
}

fn corpus_passages(dir: &std::path::Path, want: usize) -> Vec<String> {
    let chunker = TextChunker::new(512, 64);
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    let mut passages = Vec::new();
    for path in files {
        if passages.len() >= want {
            break;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            if text.trim().is_empty() {
                continue;
            }
            passages.extend(chunker.chunk(&text, None).into_iter().map(|c| c.text));
        }
    }
    passages.truncate(want);
    passages
}

fn main() -> anyhow::Result<()> {
    // The server's default (xerj-server `default_candle_threads`), so a run
    // measures what a node does: candle's elementwise pool off unless set.
    if std::env::var_os("CANDLE_NUM_THREADS").is_none() {
        std::env::set_var("CANDLE_NUM_THREADS", "1");
    }
    let dir = std::env::var("XERJ_NEURAL_CORPUS")
        .map_err(|_| anyhow::anyhow!("set XERJ_NEURAL_CORPUS to a folder"))?;
    let want: usize = std::env::var("XERJ_NEURAL_PASSAGES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1024);
    let concurrency: usize = std::env::var("XERJ_NEURAL_CONCURRENCY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
        .max(1);
    let cfg = NeuralConfig {
        model_id: xerj_ai::neural::DEFAULT_MODEL_ID.to_string(),
        cache_dir: None,
        local_dir: std::env::var("XERJ_NEURAL_LOCAL_DIR").ok().map(Into::into),
        hub_endpoint: None,
    };
    let embedder = NeuralEmbedder::load(&cfg)?;
    let passages = corpus_passages(std::path::Path::new(&dir), want);
    let tokens: usize = embedder.token_lengths(&passages)?.iter().sum();
    // Warm up: first forward pays allocator and page-fault costs.
    embedder.embed_blocking(&passages[..passages.len().min(8)])?;

    if let Ok(path) = std::env::var("XERJ_NEURAL_DUMP") {
        // Write the vectors of the first 256 passages for a cross-run comparison.
        let n = passages.len().min(256);
        let v = embedder.embed_blocking(&passages[..n])?;
        let flat: Vec<String> = v
            .iter()
            .map(|r| {
                r.iter()
                    .map(|x| x.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect();
        std::fs::write(path, flat.join("\n"))?;
    }
    let windows: Vec<&[String]> = passages.chunks(64).collect();
    let cpu0 = process_cpu_secs();
    let started = Instant::now();
    let next = std::sync::atomic::AtomicUsize::new(0);
    xerj_common::thread_spawn::scope(|scope| {
        let (next, windows, embedder) = (&next, &windows, &embedder);
        for _ in 0..concurrency {
            scope
                .spawn("xerj-neural-cpu", move || loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(window) = windows.get(i) else {
                        break;
                    };
                    embedder.embed_blocking(window).expect("embed");
                })
                .expect("start a concurrent caller");
        }
    });
    let wall = started.elapsed().as_secs_f64();
    let cpu = match (cpu0, process_cpu_secs()) {
        (Some(a), Some(b)) => Some(b - a),
        _ => None,
    };
    let rayon = std::env::var("RAYON_NUM_THREADS").unwrap_or_else(|_| "default".into());
    let pool = xerj_ai::neural::embed_threads();
    print!(
        "passages={} tokens={} concurrency={concurrency} pool={pool} rayon={rayon} wall={wall:.2}s {:.1} passages/s",
        passages.len(),
        tokens,
        passages.len() as f64 / wall
    );
    if let Some(cpu) = cpu {
        print!(
            " cpu={cpu:.1}s {:.1} cpu-ms/passage {:.0} tokens/cpu-s cores-used={:.1}",
            cpu * 1000.0 / passages.len() as f64,
            tokens as f64 / cpu,
            cpu / wall
        );
    }
    println!();
    Ok(())
}
