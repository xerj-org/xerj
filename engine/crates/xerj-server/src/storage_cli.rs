//! `xerj storage gc` & `xerj storage purge` — bucket maintenance commands for
//! object-store indices (`storage.backend = "s3"` or `"cos"`).
//!
//! - `xerj storage gc`: removes orphan segment/vector bundles and stale
//!   incomplete multipart uploads older than the grace period (and optionally
//!   prunes old `catalogs/seq-*` files when `--prune-catalogs` is passed).
//! - `xerj storage purge`: safely removes an entire index's bucket namespace
//!   in strict visibility-first order: catalogs (`catalogs/*`, `snapshot.json`)
//!   FIRST, then `segments/*`, `vectors/*`, `meta/*`, and incomplete uploads.
//!
//! Both commands default to dry-run and delete nothing without `--yes`.

use std::path::PathBuf;
use std::time::Duration;

const USAGE: &str = "\
xerj storage gc --index <NAME> [--config <PATH>] [--grace-hours <N>]
                [--skip-incomplete-uploads] [--prune-catalogs]
                [--catalog-retain-days <N>] [--yes]

xerj storage purge --index <NAME> [--config <PATH>] [--yes]

SUBCOMMANDS:
    gc       List and collect orphan bundles, stale incomplete multipart
             uploads, and (optionally) old sequential catalogs for one index.
    purge    Safely delete an entire index's object-store namespace (catalogs
             first, then segments, vectors, meta, and incomplete uploads).

COMMON OPTIONS:
    --index <NAME>               the index whose bucket namespace to act on
    --config, -c <PATH>          node config file with the [storage] section
                                 (default: $XERJ_CONFIG, else built-in defaults)
    --yes                        apply deletions/aborts (default is dry run)

GC OPTIONS:
    --grace-hours <N>            keep unreferenced bundles and incomplete uploads
                                 younger than N hours (default 24)
    --skip-incomplete-uploads    do not list or abort incomplete multipart uploads
    --prune-catalogs             (COS Sequential Catalog) also prune old
                                 catalogs/seq-* files older than
                                 --catalog-retain-days AND outside the newest
                                 storage.cos_catalog_retain_generations window
    --catalog-retain-days <N>    minimum age in days before pruning sequential
                                 catalogs when --prune-catalogs is set (default 30)

Credentials come from the environment, as for the node
(AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY for S3;
 COS_SECRET_ID / COS_SECRET_KEY or TENCENTCLOUD_SECRET_ID / TENCENTCLOUD_SECRET_KEY
 for COS). Exit codes: 0 done, 1 error, 2 usage. See docs/OBJECT_STORAGE.md.
";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct GcArgs {
    pub index: String,
    pub config: Option<PathBuf>,
    pub grace: Duration,
    pub include_incomplete_uploads: bool,
    pub prune_catalogs: bool,
    pub catalog_retain_age: Duration,
    pub apply: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PurgeArgs {
    pub index: String,
    pub config: Option<PathBuf>,
    pub apply: bool,
}

/// What the argument parser decided.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Parsed {
    Gc(GcArgs),
    Purge(PurgeArgs),
    Help,
}

/// Parse the arguments after `xerj storage`.
pub(crate) fn parse(args: &[String]) -> Result<Parsed, String> {
    let mut it = args.iter();
    let sub = match it.next().map(String::as_str) {
        Some("gc") => "gc",
        Some("purge") => "purge",
        None | Some("--help") | Some("-h") | Some("help") => return Ok(Parsed::Help),
        Some(other) => return Err(format!("unknown storage subcommand {other:?}")),
    };
    let mut index = None;
    let mut config = None;
    let mut grace_hours: u64 = 24;
    let mut include_incomplete_uploads = true;
    let mut prune_catalogs = false;
    let mut catalog_retain_days: u64 = 30;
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
            "--grace-hours" if sub == "gc" => {
                let raw = value("--grace-hours")?;
                grace_hours = raw.parse().map_err(|_| {
                    format!("--grace-hours takes a whole number of hours, got {raw:?}")
                })?;
            }
            "--skip-incomplete-uploads" if sub == "gc" => include_incomplete_uploads = false,
            "--prune-catalogs" if sub == "gc" => prune_catalogs = true,
            "--catalog-retain-days" if sub == "gc" => {
                let raw = value("--catalog-retain-days")?;
                catalog_retain_days = raw.parse().map_err(|_| {
                    format!("--catalog-retain-days takes a whole number of days, got {raw:?}")
                })?;
            }
            "--yes" | "-y" => apply = true,
            "--help" | "-h" => return Ok(Parsed::Help),
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    let index = index.ok_or_else(|| "--index <NAME> is required".to_string())?;
    if sub == "purge" {
        Ok(Parsed::Purge(PurgeArgs {
            index,
            config,
            apply,
        }))
    } else {
        Ok(Parsed::Gc(GcArgs {
            index,
            config,
            grace: Duration::from_secs(grace_hours.saturating_mul(3600)),
            include_incomplete_uploads,
            prune_catalogs,
            catalog_retain_age: Duration::from_secs(catalog_retain_days.saturating_mul(24 * 3600)),
            apply,
        }))
    }
}

/// `xerj storage …` entry point. Returns the process exit code.
pub(crate) async fn run(args: &[String]) -> i32 {
    match parse(args) {
        Ok(Parsed::Help) => {
            print!("{USAGE}");
            0
        }
        Ok(Parsed::Gc(gc)) => match run_gc(&gc).await {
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
                let seq_info = match report.catalog_seq {
                    Some(seq) => format!(" (seq {seq})"),
                    None => String::new(),
                };
                eprintln!(
                    "storage gc [{}]: catalogue generation {}{}, {} bundles listed, {} referenced, \
                     {} unreferenced ({} bytes) {}, {} kept as younger than the grace period, \
                     {} stale multipart uploads, {} pruned catalogs",
                    gc.index,
                    report.catalog_generation,
                    seq_info,
                    report.bundles_listed,
                    report.referenced,
                    report.deleted.len(),
                    report.deleted_bytes,
                    verb,
                    report.kept_young.len(),
                    report.aborted_uploads.len(),
                    report.pruned_catalogs.len()
                );
                0
            }
            Err(e) => {
                eprintln!("error: storage gc [{}]: {e}", gc.index);
                1
            }
        },
        Ok(Parsed::Purge(purge)) => match run_purge(&purge).await {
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
                    "storage purge [{}]: {} catalog(s) and {} object(s) {}, {} multipart upload(s) aborted",
                    purge.index,
                    report.deleted_catalogs.len(),
                    report.deleted_objects.len(),
                    verb,
                    report.aborted_uploads.len()
                );
                0
            }
            Err(e) => {
                eprintln!("error: storage purge [{}]: {e}", purge.index);
                1
            }
        },
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            2
        }
    }
}

fn load_config_and_backend(
    config: &Option<PathBuf>,
    index: &str,
) -> anyhow::Result<(
    xerj_common::config::Config,
    std::sync::Arc<dyn xerj_storage::StorageBackend>,
)> {
    use anyhow::Context as _;
    let config_path = config.clone().or_else(|| {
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
    let mode = xerj_engine::storage_mode_from_config(&cfg.storage, index)?;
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
    Ok((cfg, backend))
}

async fn run_gc(gc: &GcArgs) -> anyhow::Result<xerj_storage::object_gc::GcReport> {
    let (cfg, backend) = load_config_and_backend(&gc.config, &gc.index)?;
    let opts = xerj_storage::object_gc::GcOptions {
        grace: gc.grace,
        apply: gc.apply,
        include_incomplete_uploads: gc.include_incomplete_uploads,
        prune_catalogs: gc.prune_catalogs,
        catalog_retain_generations: cfg.storage.cos_catalog_retain_generations,
        catalog_retain_age: gc.catalog_retain_age,
    };
    Ok(xerj_storage::object_gc::collect_with_options(&*backend, &opts).await?)
}

async fn run_purge(purge: &PurgeArgs) -> anyhow::Result<xerj_storage::object_gc::PurgeReport> {
    let (_cfg, backend) = load_config_and_backend(&purge.config, &purge.index)?;
    Ok(xerj_storage::object_gc::purge_index_namespace(&*backend, purge.apply).await?)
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
                include_incomplete_uploads: true,
                prune_catalogs: false,
                catalog_retain_age: Duration::from_secs(30 * 24 * 3600),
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
                "--skip-incomplete-uploads",
                "--prune-catalogs",
                "--catalog-retain-days",
                "45",
                "--yes",
            ]))
            .unwrap(),
            Parsed::Gc(GcArgs {
                index: "logs".into(),
                config: Some(PathBuf::from("/etc/xerj.toml")),
                grace: Duration::from_secs(2 * 3600),
                include_incomplete_uploads: false,
                prune_catalogs: true,
                catalog_retain_age: Duration::from_secs(45 * 24 * 3600),
                apply: true,
            })
        );
    }

    #[test]
    fn parses_purge_subcommand() {
        assert_eq!(
            parse(&args(&["purge", "--index", "logs", "-c", "/etc/cos.toml"])).unwrap(),
            Parsed::Purge(PurgeArgs {
                index: "logs".into(),
                config: Some(PathBuf::from("/etc/cos.toml")),
                apply: false,
            })
        );
        assert_eq!(
            parse(&args(&["purge", "--index", "logs", "--yes"])).unwrap(),
            Parsed::Purge(PurgeArgs {
                index: "logs".into(),
                config: None,
                apply: true,
            })
        );
        assert!(parse(&args(&["purge", "--index", "logs", "--prune-catalogs"])).is_err());
    }

    #[test]
    fn rejects_missing_index_bad_grace_and_unknown_input() {
        assert!(parse(&args(&["gc"])).unwrap_err().contains("--index"));
        assert!(parse(&args(&["purge"])).unwrap_err().contains("--index"));
        assert!(
            parse(&args(&["gc", "--index", "x", "--grace-hours", "soon"]))
                .unwrap_err()
                .contains("whole number")
        );
        assert!(parse(&args(&[
            "gc",
            "--index",
            "x",
            "--catalog-retain-days",
            "many"
        ]))
        .unwrap_err()
        .contains("whole number"));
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
            config: Some(path.clone()),
            grace: Duration::ZERO,
            include_incomplete_uploads: true,
            prune_catalogs: false,
            catalog_retain_age: Duration::from_secs(30 * 24 * 3600),
            apply: true,
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("no bucket to collect"), "{err}");

        let err2 = run_purge(&PurgeArgs {
            index: "logs".into(),
            config: Some(path),
            apply: true,
        })
        .await
        .unwrap_err();
        assert!(err2.to_string().contains("no bucket to collect"), "{err2}");
    }
}
