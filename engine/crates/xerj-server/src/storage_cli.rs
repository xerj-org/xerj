//! `xerj storage gc` — orphan-bundle collection for an object-store index.
//!
//! An index on `storage.backend = "s3"` keeps one bundle object per segment
//! and a `snapshot.json` catalogue naming the live ones. A crash between a
//! bundle PUT and the catalogue PUT, or a retired merge input a crash saved
//! from deletion, leaves bundles nothing names. This command lists them and,
//! with `--yes`, deletes the ones older than the grace period. The rules
//! (list before reading the catalogue, grace period, refuse without a
//! catalogue) live in `xerj_storage::object_gc`.
//!
//! It talks to the bucket directly, with the same `[storage]` section and
//! the same per-index key namespace the node uses, so it needs the node's
//! config file and the same credentials in the environment. It does not
//! need the node to be running.

use std::path::PathBuf;
use std::time::Duration;

const USAGE: &str = "\
xerj storage gc --index <NAME> [--config <PATH>] [--grace-hours <N>] [--yes]

List the orphan segment bundles of one object-store index (storage.backend =
\"s3\"): bundle objects under the index's segments/ prefix that its
snapshot.json catalogue does not name and that are older than the grace
period. Without --yes nothing is deleted (a dry run); the JSON report on
stdout lists what would go.

OPTIONS:
    --index <NAME>        the index whose bucket namespace to collect
    --config, -c <PATH>   node config file with the [storage] section
                          (default: $XERJ_CONFIG, else built-in defaults)
    --grace-hours <N>     keep unreferenced bundles younger than N hours
                          (default 24). A live writer uploads a bundle
                          before the catalogue that names it, so set this
                          longer than any catalogue outage you expect.
    --yes                 delete the listed bundles

Credentials come from the environment, as for the node
(AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY). Exit codes: 0 done, 1 error,
2 usage. See docs/OBJECT_STORAGE.md.
";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct GcArgs {
    pub index: String,
    pub config: Option<PathBuf>,
    pub grace: Duration,
    pub apply: bool,
}

/// What the argument parser decided.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Parsed {
    Gc(GcArgs),
    Help,
}

/// Parse the arguments after `xerj storage`.
pub(crate) fn parse(args: &[String]) -> Result<Parsed, String> {
    let mut it = args.iter();
    match it.next().map(String::as_str) {
        Some("gc") => {}
        None | Some("--help") | Some("-h") | Some("help") => return Ok(Parsed::Help),
        Some(other) => return Err(format!("unknown storage subcommand {other:?}")),
    }
    let mut index = None;
    let mut config = None;
    let mut grace_hours: u64 = 24;
    let mut apply = false;
    while let Some(arg) = it.next() {
        let mut value = |flag: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match arg.as_str() {
            "--index" => index = Some(value("--index")?),
            "--config" | "-c" => config = Some(PathBuf::from(value("--config")?)),
            "--grace-hours" => {
                let raw = value("--grace-hours")?;
                grace_hours = raw.parse().map_err(|_| {
                    format!("--grace-hours takes a whole number of hours, got {raw:?}")
                })?;
            }
            "--yes" | "-y" => apply = true,
            "--help" | "-h" => return Ok(Parsed::Help),
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    let index = index.ok_or_else(|| "--index <NAME> is required".to_string())?;
    Ok(Parsed::Gc(GcArgs {
        index,
        config,
        grace: Duration::from_secs(grace_hours.saturating_mul(3600)),
        apply,
    }))
}

/// `xerj storage …` entry point. Returns the process exit code.
pub(crate) async fn run(args: &[String]) -> i32 {
    let gc = match parse(args) {
        Ok(Parsed::Help) => {
            print!("{USAGE}");
            return 0;
        }
        Ok(Parsed::Gc(gc)) => gc,
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            return 2;
        }
    };
    match run_gc(&gc).await {
        Ok(report) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())
            );
            let verb = if report.applied {
                "deleted"
            } else {
                "would be deleted (dry run; pass --yes to delete)"
            };
            eprintln!(
                "storage gc [{}]: catalogue generation {}, {} bundles listed, {} referenced, \
                 {} unreferenced ({} bytes) {}, {} kept as younger than the grace period",
                gc.index,
                report.catalog_generation,
                report.bundles_listed,
                report.referenced,
                report.deleted.len(),
                report.deleted_bytes,
                verb,
                report.kept_young.len()
            );
            0
        }
        Err(e) => {
            eprintln!("error: storage gc [{}]: {e}", gc.index);
            1
        }
    }
}

async fn run_gc(gc: &GcArgs) -> anyhow::Result<xerj_storage::object_gc::GcReport> {
    use anyhow::Context as _;
    let config_path = gc.config.clone().or_else(|| {
        std::env::var("XERJ_CONFIG")
            .ok()
            .filter(|p| !p.trim().is_empty())
            .map(PathBuf::from)
    });
    let cfg = match &config_path {
        Some(path) => {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("read config {}", path.display()))?;
            xerj_common::config::Config::from_toml_str(&raw)
                .with_context(|| format!("parse config {}", path.display()))?
        }
        None => xerj_common::config::Config::default(),
    };
    let mode = xerj_engine::storage_mode_from_config(&cfg.storage, &gc.index)?;
    let backend = match mode {
        xerj_storage::StorageMode::ObjectStore { backend, .. } => backend,
        xerj_storage::StorageMode::Local => anyhow::bail!(
            "storage.backend is \"local\"{}: index segments live on the node's disk and \
             there is no bucket to collect. Pass the node's config with --config.",
            config_path
                .as_ref()
                .map(|p| format!(" in {}", p.display()))
                .unwrap_or_else(|| " (no config file given)".into())
        ),
    };
    Ok(xerj_storage::object_gc::collect_orphan_bundles(&*backend, gc.grace, gc.apply).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_gc_with_defaults_as_a_dry_run() {
        assert_eq!(
            parse(&args(&["gc", "--index", "logs"])).unwrap(),
            Parsed::Gc(GcArgs {
                index: "logs".into(),
                config: None,
                grace: Duration::from_secs(24 * 3600),
                apply: false,
            })
        );
    }

    #[test]
    fn parses_every_flag() {
        assert_eq!(
            parse(&args(&[
                "gc",
                "--index",
                "logs",
                "-c",
                "/etc/xerj.toml",
                "--grace-hours",
                "2",
                "--yes",
            ]))
            .unwrap(),
            Parsed::Gc(GcArgs {
                index: "logs".into(),
                config: Some(PathBuf::from("/etc/xerj.toml")),
                grace: Duration::from_secs(2 * 3600),
                apply: true,
            })
        );
    }

    #[test]
    fn rejects_missing_index_bad_grace_and_unknown_input() {
        assert!(parse(&args(&["gc"])).unwrap_err().contains("--index"));
        assert!(
            parse(&args(&["gc", "--index", "x", "--grace-hours", "soon"]))
                .unwrap_err()
                .contains("whole number")
        );
        assert!(parse(&args(&["gc", "--index"]))
            .unwrap_err()
            .contains("needs a value"));
        assert!(parse(&args(&["sweep"])).is_err());
        assert!(parse(&args(&["gc", "--index", "x", "--force"])).is_err());
        assert_eq!(parse(&args(&[])).unwrap(), Parsed::Help);
        assert_eq!(parse(&args(&["gc", "--help"])).unwrap(), Parsed::Help);
    }

    /// A local-storage config has no bucket: the command refuses rather than
    /// reporting an empty, successful collection.
    #[tokio::test]
    async fn refuses_a_local_storage_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("xerj.toml");
        std::fs::write(&path, "[storage]\nbackend = \"local\"\n").unwrap();
        let err = run_gc(&GcArgs {
            index: "logs".into(),
            config: Some(path),
            grace: Duration::ZERO,
            apply: true,
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("no bucket to collect"), "{err}");
    }
}
