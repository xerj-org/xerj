//! Where XERJ's in-process candle models run: the CPU on every target, or
//! Apple's GPU through Metal on macOS.
//!
//! Two models run in process on candle: the neural sentence embedder
//! ([`crate::neural`], `--embed-mode neural`) and the local decide head
//! ([`crate::decide`], `--decide-mode local`, which the rerank judge also
//! loads). Both used to hard-code `Device::Cpu`. macOS builds now also compile
//! candle's Metal backend (the `[target.'cfg(target_os = "macos")'.dependencies]`
//! table in this crate's `Cargo.toml`; no other target compiles it), and the
//! device is chosen once, when a model loads:
//!
//! | request | macOS | Linux, Windows, musl |
//! |---|---|---|
//! | `auto` | Metal when a device exists, the model loads on it and its probe agrees with the CPU; otherwise the CPU, after a `warn!` naming why | the CPU |
//! | `cpu` | the CPU | the CPU |
//! | `metal` | Metal, or a load error naming why | a load error: Metal is only built into macOS binaries |
//!
//! The embedder reads [`EMBED_DEVICE_ENV`] and defaults to `auto`. The decide
//! head reads [`DECIDE_DEVICE_ENV`] and defaults to `cpu`: it is a small,
//! latency-bound model whose published serving numbers (`docs/DECIDE_MODEL.md`)
//! are CPU measurements, and nobody has measured it on Metal. A value that is
//! not one of the three is an error, never a guess: a misspelt `metal` that
//! quietly ran on the CPU is the failure these variables exist to make visible.
//!
//! # The probe
//!
//! Metal is accepted only after the same probe input has gone through a CPU
//! copy and a Metal copy of the model and the two outputs agree
//! ([`MIN_PROBE_COSINE`] for embeddings, [`MAX_PROBE_ABS_DIFF`] for decide
//! probabilities). "It ran without an error" is not enough on its own: a
//! kernel that runs and returns wrong numbers would write silently wrong
//! vectors into an index, and nothing downstream compares a vector with
//! anything but other vectors. The CPU copy is the fallback when Metal is
//! refused and is dropped when Metal is accepted, so a Metal load briefly
//! holds two copies of the weights.
//!
//! The probe catches errors, not aborts. candle-core 0.11.1's Metal backend
//! `unwrap`s a few driver calls (`newFence`, command-encoder creation) that
//! return nil only when the GPU has no resources left, and the release profile
//! builds with `panic = "abort"`. The one such path a GPU-less Mac (a VM, a CI
//! runner) is certain to reach, indexing an empty device list, is checked
//! first, in the private `metal_device`. For anything else, `cpu` is the way
//! out.
//!
//! # Why the device is in no identity
//!
//! Metal and the CPU are not expected to produce bit-identical vectors: their
//! kernels sum in a different order. The embedder's execution identity
//! ([`crate::neural::asset_identity`], hashed into `identity_sha256`) covers
//! the model, tokenizer and config bytes and deliberately leaves the device
//! out, so an index built on one device opens, resumes and answers queries on
//! the other. That is safe because nothing that persists or compares
//! embeddings needs bit-equal output from this backend:
//!
//!   * the only bit-level vector comparison in storage (`same_bits` in
//!     `xerj-storage/src/stored_codec/derived_vectors.rs`) checks a stored
//!     vector against the *lexical* embedder's re-derivation before dropping
//!     it from `_source`; a neural vector from either device fails that check
//!     and is stored verbatim, exactly as before;
//!   * the lexical identity's output fingerprint
//!     (`lexical_algorithm_probe_sha256` in `xerj-engine/src/index.rs`)
//!     hashes lexical output, which candle never computes;
//!   * autoindex resume compares `identity_sha256` and the vector width, and
//!     its finalize-verify reads per-digest document counts, never vectors;
//!   * `/_memory` dedup compares a cosine score with a threshold (0.95 by
//!     default), and neural tests compare vectors by cosine.
//!
//! What a switch can change is the low-order bits of vectors written after
//! it. A Metal-embedded query scored against CPU-embedded documents moves
//! each cosine by at most the L2 distance between that query's Metal and CPU
//! embeddings. The probe checks that distance on two passages at every Metal
//! load and logs it, so only near-ties should reorder. None of this has been
//! measured on a Mac yet.

use std::ffi::OsString;
use std::fmt;

use anyhow::{anyhow, Context, Result};
use candle_core::Device;

/// Selects the neural embedder's device: `auto` (default), `cpu` or `metal`.
pub const EMBED_DEVICE_ENV: &str = "XERJ_EMBED_DEVICE";

/// Selects the local decide head's device: `cpu` (default), `auto` or `metal`.
pub const DECIDE_DEVICE_ENV: &str = "XERJ_DECIDE_DEVICE";

/// `true` in builds that compile candle's Metal backend, which is macOS only.
pub const METAL_IN_BUILD: bool = cfg!(target_os = "macos");

/// Lowest cosine similarity a Metal probe embedding may have with the CPU
/// embedding of the same passage.
///
/// Rounding disagreement between two F32 forwards that sum in a different
/// order is expected to be orders of magnitude smaller than this margin (on
/// unit vectors 0.9999 is an L2 distance of 0.014), while a kernel that
/// computes the wrong thing lands far below it. This is a chosen floor, not a measured Metal
/// number; the agreement each Metal load actually measured is in its log line.
pub const MIN_PROBE_COSINE: f64 = 0.9999;

/// Largest absolute difference allowed between a decide probability computed
/// on Metal and the same probability computed on the CPU. A chosen ceiling,
/// for the reasons given on [`MIN_PROBE_COSINE`].
pub const MAX_PROBE_ABS_DIFF: f64 = 1e-3;

/// The device an operator asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceRequest {
    /// Metal when it is present and agrees with the CPU, the CPU otherwise.
    Auto,
    /// Always the CPU.
    Cpu,
    /// Metal, or an error saying why not.
    Metal,
}

impl DeviceRequest {
    /// Parse one value of `var`. Case and surrounding whitespace are ignored;
    /// an empty value is the same as an unset one and yields `default`.
    pub fn parse(var: &str, raw: &str, default: DeviceRequest) -> Result<Self> {
        let value = raw.trim();
        match value.to_ascii_lowercase().as_str() {
            "" => Ok(default),
            "auto" => Ok(Self::Auto),
            "cpu" => Ok(Self::Cpu),
            "metal" => Ok(Self::Metal),
            _ => Err(anyhow!(
                "{var}={value:?} is not a device; use auto, cpu or metal"
            )),
        }
    }

    /// Read `var` from the environment; unset yields `default`.
    pub fn from_env(var: &str, default: DeviceRequest) -> Result<Self> {
        Self::from_value(var, std::env::var_os(var), default)
    }

    fn from_value(var: &str, value: Option<OsString>, default: DeviceRequest) -> Result<Self> {
        match value {
            None => Ok(default),
            Some(raw) => match raw.into_string() {
                Ok(raw) => Self::parse(var, &raw, default),
                Err(raw) => Err(anyhow!(
                    "{var}={raw:?} is not valid UTF-8; use auto, cpu or metal"
                )),
            },
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Cpu => "cpu",
            Self::Metal => "metal",
        }
    }
}

/// The device a loaded model actually runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceKind {
    Cpu,
    Metal,
}

impl DeviceKind {
    pub fn of(device: &Device) -> Self {
        if device.is_metal() {
            Self::Metal
        } else {
            Self::Cpu
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Metal => "metal",
        }
    }
}

impl fmt::Display for DeviceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Refuse a request this build can never satisfy. Callers run this before
/// they resolve any model file, so `metal` on Linux costs no model download
/// before it is refused.
pub fn ensure_supported(var: &str, request: DeviceRequest) -> Result<()> {
    if request == DeviceRequest::Metal && !METAL_IN_BUILD {
        return Err(anyhow!(
            "{var}=metal, but Metal is only built into macOS binaries and this one targets {}. \
             Unset {var} or set it to auto or cpu to run on the CPU",
            std::env::consts::OS
        ));
    }
    Ok(())
}

/// Load one in-process model on the device `request` resolves to; see the
/// module docs for the rules.
///
/// `load` builds the model on a device, `probe` runs the probe input through a
/// loaded model, and `agree` compares a Metal probe output with the CPU one:
/// `Ok` carries a summary for the log line, `Err` the disagreement. `model` and
/// `var` only name things in log lines and errors.
pub(crate) fn place<M, P>(
    model: &'static str,
    var: &'static str,
    request: DeviceRequest,
    load: impl Fn(&Device) -> Result<M>,
    probe: impl Fn(&M) -> Result<P>,
    agree: impl Fn(&P, &P) -> std::result::Result<String, String>,
) -> Result<(M, DeviceKind)> {
    ensure_supported(var, request)?;
    if request == DeviceRequest::Cpu || !METAL_IN_BUILD {
        let loaded = load(&Device::Cpu)?;
        let reason = if request == DeviceRequest::Cpu {
            "requested"
        } else {
            "metal-not-built"
        };
        tracing::info!(
            model,
            device = "cpu",
            requested = request.as_str(),
            reason,
            "{model} runs on the CPU"
        );
        return Ok((loaded, DeviceKind::Cpu));
    }
    // macOS asked for `auto` or `metal`. The CPU copy is both the probe's
    // reference and the fallback; a model that cannot run the probe on the
    // CPU either is broken, and says so now instead of at the first request.
    let cpu = load(&Device::Cpu)?;
    let reference =
        probe(&cpu).with_context(|| format!("{model}: the device probe failed on the CPU"))?;
    let attempt = try_metal(&load, &probe, &agree, &reference);
    resolve(model, var, request, cpu, attempt)
}

/// How the Metal attempt went.
enum MetalAttempt<M> {
    /// The model loaded on Metal and its probe agreed with the CPU.
    Accepted { model: M, agreement: String },
    /// No device, a load or probe error, or a probe that disagreed.
    Refused(String),
}

fn try_metal<M, P>(
    load: &impl Fn(&Device) -> Result<M>,
    probe: &impl Fn(&M) -> Result<P>,
    agree: &impl Fn(&P, &P) -> std::result::Result<String, String>,
    reference: &P,
) -> MetalAttempt<M> {
    let device = match metal_device() {
        Ok(device) => device,
        Err(e) => return MetalAttempt::Refused(format!("{e:#}")),
    };
    let model = match load(&device) {
        Ok(model) => model,
        Err(e) => return MetalAttempt::Refused(format!("loading on Metal failed: {e:#}")),
    };
    let output = match probe(&model) {
        Ok(output) => output,
        Err(e) => return MetalAttempt::Refused(format!("the probe failed on Metal: {e:#}")),
    };
    match agree(reference, &output) {
        Ok(agreement) => MetalAttempt::Accepted { model, agreement },
        Err(why) => {
            MetalAttempt::Refused(format!("the probe on Metal disagrees with the CPU: {why}"))
        }
    }
}

/// Metal device 0, without letting candle panic on a Mac that has none.
///
/// candle-core 0.11.1's `MetalDevice::new` takes
/// `Device::all().swap_remove(ordinal)` (`src/metal_backend/mod.rs:2025`),
/// which panics on an empty device list, and in a `panic = "abort"` release
/// binary that panic is a crash rather than a fallback. Count first.
#[cfg(target_os = "macos")]
fn metal_device() -> Result<Device> {
    if candle_metal_kernels::metal::Device::all().is_empty() {
        return Err(anyhow!("no Metal device is available on this host"));
    }
    Device::new_metal(0).map_err(|e| anyhow!("could not open Metal device 0: {e}"))
}

#[cfg(not(target_os = "macos"))]
fn metal_device() -> Result<Device> {
    Err(anyhow!("Metal is only built into macOS binaries"))
}

/// The decision, kept apart from the platform glue so that every branch is
/// tested on machines without Metal.
fn resolve<M>(
    model: &'static str,
    var: &'static str,
    request: DeviceRequest,
    cpu: M,
    attempt: MetalAttempt<M>,
) -> Result<(M, DeviceKind)> {
    match attempt {
        MetalAttempt::Accepted {
            model: on_metal,
            agreement,
        } => {
            drop(cpu);
            tracing::info!(
                model,
                device = "metal",
                requested = request.as_str(),
                probe = %agreement,
                "{model} runs on Metal (Apple GPU)"
            );
            Ok((on_metal, DeviceKind::Metal))
        }
        MetalAttempt::Refused(why) if request == DeviceRequest::Metal => Err(anyhow!(
            "{var}=metal, but the {model} cannot run on Metal: {why}. Set {var}=cpu to run on \
             the CPU, or {var}=auto to use Metal when it works and the CPU otherwise"
        )),
        MetalAttempt::Refused(why) => {
            tracing::warn!(
                model,
                error = %why,
                "{model}: Metal is unavailable, falling back to the CPU ({var}={})",
                request.as_str()
            );
            tracing::info!(
                model,
                device = "cpu",
                requested = request.as_str(),
                reason = "metal-refused",
                "{model} runs on the CPU"
            );
            Ok((cpu, DeviceKind::Cpu))
        }
    }
}

/// [`place`]'s `agree` for embeddings: the same number of vectors of the same
/// width, every cosine finite, and every pair at or above
/// [`MIN_PROBE_COSINE`].
#[cfg_attr(not(feature = "neural"), allow(dead_code))]
pub(crate) fn vectors_agree(
    cpu: &[Vec<f32>],
    metal: &[Vec<f32>],
) -> std::result::Result<String, String> {
    if cpu.is_empty() || cpu.len() != metal.len() {
        return Err(format!(
            "{} vectors on Metal for {} on the CPU",
            metal.len(),
            cpu.len()
        ));
    }
    let mut worst = f64::INFINITY;
    let mut max_abs = 0.0f64;
    for (i, (a, b)) in cpu.iter().zip(metal).enumerate() {
        if a.is_empty() || a.len() != b.len() {
            return Err(format!(
                "probe passage {i}: {} dimensions on Metal, {} on the CPU",
                b.len(),
                a.len()
            ));
        }
        let (mut dot, mut aa, mut bb) = (0.0f64, 0.0f64, 0.0f64);
        for (&x, &y) in a.iter().zip(b) {
            let (x, y) = (f64::from(x), f64::from(y));
            dot += x * y;
            aa += x * x;
            bb += y * y;
            max_abs = max_abs.max((x - y).abs());
        }
        let cosine = dot / (aa.sqrt() * bb.sqrt());
        // A NaN or infinite component, or a zero vector, makes the cosine
        // non-finite; `f64::min` would silently skip a NaN, so check first.
        if !cosine.is_finite() {
            return Err(format!(
                "probe passage {i}: no finite cosine (a zero or non-finite vector)"
            ));
        }
        worst = worst.min(cosine);
    }
    if worst >= MIN_PROBE_COSINE {
        Ok(format!(
            "min cosine vs cpu {worst:.7} (1 - cosine = {:.1e}) over {} probe passages, \
             max |diff| {max_abs:.1e}",
            1.0 - worst,
            cpu.len()
        ))
    } else {
        Err(format!(
            "cosine {worst:.6} against the CPU, below the {MIN_PROBE_COSINE} floor \
             (max |diff| {max_abs:.1e})"
        ))
    }
}

/// [`place`]'s `agree` for decide probabilities: the same shape, every value
/// finite, and no probability further than [`MAX_PROBE_ABS_DIFF`] from the
/// CPU's.
#[cfg_attr(not(feature = "decide-local"), allow(dead_code))]
pub(crate) fn probabilities_agree(
    cpu: &[Vec<f32>],
    metal: &[Vec<f32>],
) -> std::result::Result<String, String> {
    if cpu.is_empty() || cpu.len() != metal.len() {
        return Err(format!(
            "{} score vectors on Metal for {} on the CPU",
            metal.len(),
            cpu.len()
        ));
    }
    let mut max_abs = 0.0f64;
    let mut count = 0usize;
    for (i, (a, b)) in cpu.iter().zip(metal).enumerate() {
        if a.is_empty() || a.len() != b.len() {
            return Err(format!(
                "probe request {i}: {} probabilities on Metal, {} on the CPU",
                b.len(),
                a.len()
            ));
        }
        for (&x, &y) in a.iter().zip(b) {
            if !x.is_finite() || !y.is_finite() {
                return Err(format!("probe request {i}: a non-finite probability"));
            }
            max_abs = max_abs.max((f64::from(x) - f64::from(y)).abs());
            count += 1;
        }
    }
    if max_abs <= MAX_PROBE_ABS_DIFF {
        Ok(format!(
            "max |diff| vs cpu {max_abs:.1e} over {count} probabilities"
        ))
    } else {
        Err(format!(
            "a probability differs from the CPU's by {max_abs:.2e}, above the \
             {MAX_PROBE_ABS_DIFF:e} ceiling"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const VAR: &str = "XERJ_TEST_DEVICE";

    #[test]
    fn parse_accepts_the_three_values_in_any_case() {
        for (raw, want) in [
            ("auto", DeviceRequest::Auto),
            ("CPU", DeviceRequest::Cpu),
            (" Metal \n", DeviceRequest::Metal),
        ] {
            assert_eq!(
                DeviceRequest::parse(VAR, raw, DeviceRequest::Cpu).unwrap(),
                want,
                "{raw:?}"
            );
        }
    }

    #[test]
    fn empty_and_unset_mean_the_default_of_that_variable() {
        for default in [DeviceRequest::Auto, DeviceRequest::Cpu] {
            assert_eq!(DeviceRequest::parse(VAR, "", default).unwrap(), default);
            assert_eq!(DeviceRequest::parse(VAR, "  ", default).unwrap(), default);
            assert_eq!(
                DeviceRequest::from_value(VAR, None, default).unwrap(),
                default
            );
        }
    }

    /// A typo must not become a silent CPU run.
    #[test]
    fn an_unknown_value_is_an_error_naming_the_variable_and_the_choices() {
        for raw in ["gpu", "cuda", "mps", "metal2"] {
            let msg = format!(
                "{:#}",
                DeviceRequest::parse(VAR, raw, DeviceRequest::Auto).unwrap_err()
            );
            assert!(msg.contains(VAR), "{msg}");
            assert!(msg.contains(raw), "{msg}");
            assert!(msg.contains("auto, cpu or metal"), "{msg}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_non_utf8_value_is_an_error() {
        use std::os::unix::ffi::OsStringExt;
        let raw = OsString::from_vec(vec![b'm', 0xff]);
        let msg = format!(
            "{:#}",
            DeviceRequest::from_value(VAR, Some(raw), DeviceRequest::Auto).unwrap_err()
        );
        assert!(msg.contains("UTF-8"), "{msg}");
    }

    /// Off macOS an explicit `metal` is refused BEFORE `load` runs: the
    /// embedder resolves (and may download) its model inside `load`, and a
    /// device this binary cannot provide must not cost that first.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn metal_off_macos_is_refused_before_anything_loads() {
        let loads = Cell::new(0);
        let err = place(
            "test model",
            VAR,
            DeviceRequest::Metal,
            |_| {
                loads.set(loads.get() + 1);
                Ok(())
            },
            |_| Ok(()),
            |_, _| Ok(String::new()),
        )
        .expect_err("metal must be refused off macOS");
        let msg = format!("{err:#}");
        assert_eq!(loads.get(), 0, "nothing may load before the refusal");
        assert!(msg.contains(&format!("{VAR}=metal")), "{msg}");
        assert!(msg.contains("macOS"), "{msg}");
        assert!(msg.contains("auto or cpu"), "{msg}");
        assert!(ensure_supported(VAR, DeviceRequest::Metal).is_err());
    }

    /// Off macOS `auto` is the CPU: one load, on the CPU, and no probe (there
    /// is nothing to compare the CPU with).
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn auto_off_macos_loads_once_on_the_cpu_without_probing() {
        let loads = Cell::new(0);
        let probes = Cell::new(0);
        let (model, kind) = place(
            "test model",
            VAR,
            DeviceRequest::Auto,
            |device| {
                loads.set(loads.get() + 1);
                assert!(device.is_cpu());
                Ok("cpu copy")
            },
            |_| {
                probes.set(probes.get() + 1);
                Ok(())
            },
            |_, _| Ok(String::new()),
        )
        .unwrap();
        assert_eq!((model, kind), ("cpu copy", DeviceKind::Cpu));
        assert_eq!((loads.get(), probes.get()), (1, 0));
    }

    /// `cpu` is the CPU on every target, with no probe and no Metal attempt.
    #[test]
    fn cpu_loads_once_on_the_cpu_on_every_target() {
        let loads = Cell::new(0);
        let probes = Cell::new(0);
        let (_, kind) = place(
            "test model",
            VAR,
            DeviceRequest::Cpu,
            |device| {
                loads.set(loads.get() + 1);
                assert!(device.is_cpu(), "cpu must never touch another device");
                Ok(())
            },
            |_| {
                probes.set(probes.get() + 1);
                Ok(())
            },
            |_, _| Ok(String::new()),
        )
        .unwrap();
        assert_eq!(kind, DeviceKind::Cpu);
        assert_eq!((loads.get(), probes.get()), (1, 0));
        assert!(ensure_supported(VAR, DeviceRequest::Cpu).is_ok());
        assert!(ensure_supported(VAR, DeviceRequest::Auto).is_ok());
    }

    #[test]
    fn an_accepted_metal_attempt_wins_for_auto_and_metal() {
        for request in [DeviceRequest::Auto, DeviceRequest::Metal] {
            let attempt = MetalAttempt::Accepted {
                model: "metal copy",
                agreement: "min cosine vs cpu 1.0".into(),
            };
            let (model, kind) = resolve("test model", VAR, request, "cpu copy", attempt).unwrap();
            assert_eq!(
                (model, kind),
                ("metal copy", DeviceKind::Metal),
                "{request:?}"
            );
        }
    }

    #[test]
    fn a_refused_metal_attempt_falls_back_to_the_cpu_under_auto() {
        let attempt = MetalAttempt::Refused("no Metal device is available on this host".into());
        let (model, kind) =
            resolve("test model", VAR, DeviceRequest::Auto, "cpu copy", attempt).unwrap();
        assert_eq!((model, kind), ("cpu copy", DeviceKind::Cpu));
    }

    /// An explicit `metal` never degrades to the CPU in silence.
    #[test]
    fn a_refused_metal_attempt_is_an_error_when_metal_was_asked_for() {
        let attempt: MetalAttempt<&str> =
            MetalAttempt::Refused("the probe on Metal disagrees with the CPU: cosine 0.5".into());
        let msg = format!(
            "{:#}",
            resolve("test model", VAR, DeviceRequest::Metal, "cpu copy", attempt).unwrap_err()
        );
        assert!(msg.contains(&format!("{VAR}=metal")), "{msg}");
        assert!(msg.contains("cosine 0.5"), "the cause must be named: {msg}");
        assert!(msg.contains(&format!("{VAR}=cpu")), "{msg}");
        assert!(msg.contains(&format!("{VAR}=auto")), "{msg}");
    }

    fn unit(values: &[f32]) -> Vec<f32> {
        let norm = values.iter().map(|v| v * v).sum::<f32>().sqrt();
        values.iter().map(|v| v / norm).collect()
    }

    #[test]
    fn vectors_agree_accepts_rounding_level_differences() {
        let cpu = vec![unit(&[0.3, -0.2, 0.9, 0.1]), unit(&[0.5, 0.5, -0.5, 0.5])];
        assert!(vectors_agree(&cpu, &cpu).is_ok());
        let nudged: Vec<Vec<f32>> = cpu
            .iter()
            .map(|v| v.iter().map(|x| x + 1e-6).collect())
            .collect();
        let summary = vectors_agree(&cpu, &nudged).unwrap();
        assert!(summary.contains("min cosine vs cpu"), "{summary}");
    }

    #[test]
    fn vectors_agree_rejects_wrong_or_broken_output() {
        let cpu = vec![unit(&[0.3, -0.2, 0.9, 0.1])];
        let cases: Vec<(&str, Vec<Vec<f32>>)> = vec![
            ("different direction", vec![unit(&[0.9, 0.1, -0.3, 0.2])]),
            ("NaN", vec![vec![f32::NAN, 0.0, 0.0, 0.0]]),
            ("infinity", vec![vec![f32::INFINITY, 0.0, 0.0, 0.0]]),
            ("zero vector", vec![vec![0.0; 4]]),
            ("width", vec![unit(&[0.3, -0.2, 0.9])]),
            ("count", vec![]),
        ];
        for (case, metal) in cases {
            assert!(
                vectors_agree(&cpu, &metal).is_err(),
                "{case} must be refused"
            );
        }
        // Close (cosine 0.9988) but under the floor: a kernel bug, not rounding.
        let off = vec![unit(&[0.35, -0.2, 0.9, 0.1])];
        let why = vectors_agree(&cpu, &off).unwrap_err();
        assert!(why.contains("below the"), "{why}");
    }

    #[test]
    fn probabilities_agree_accepts_rounding_and_rejects_drift() {
        let cpu = vec![vec![0.7_f32, 0.3], vec![0.2, 0.5, 0.3]];
        assert!(probabilities_agree(&cpu, &cpu).is_ok());
        let rounded = vec![vec![0.700_001_f32, 0.299_999], vec![0.2, 0.5, 0.3]];
        assert!(probabilities_agree(&cpu, &rounded).is_ok());
        let drifted = vec![vec![0.69_f32, 0.31], vec![0.2, 0.5, 0.3]];
        assert!(probabilities_agree(&cpu, &drifted).is_err());
        let broken = vec![vec![f32::NAN, 0.3], vec![0.2, 0.5, 0.3]];
        assert!(probabilities_agree(&cpu, &broken).is_err());
        assert!(probabilities_agree(&cpu, &cpu[..1]).is_err());
    }
}
