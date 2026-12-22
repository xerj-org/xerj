//! Checks of the full FreeBSD data. They need the source history and the advisories, so they run on request:
//!
//! ```sh
//! XERJ_ADVISORY_WORK=<dir> cargo test --profile quick -p xerj-labels --test advisory_reference -- --ignored
//! ```
//!
//! `<dir>` holds `advisories/`, `patches/` and `src-dl/freebsd-src`. The example `advisory_parity` compares the same
//! build with a reference.

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;

use serde_json::Value;
use xerj_labels::advisory::{build, BuildInputs, Built, Lock};

fn text<'v>(record: &'v Value, field: &str) -> &'v str {
    record[field].as_str().unwrap_or_default()
}

fn strings<'v>(record: &'v Value, field: &str) -> Vec<&'v str> {
    record[field]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

struct Data {
    lock: Lock,
    classes: Vec<String>,
    built: Built,
}

impl Data {
    fn load() -> Data {
        let work = PathBuf::from(
            std::env::var_os("XERJ_ADVISORY_WORK").expect("XERJ_ADVISORY_WORK is not set"),
        );
        let rules = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("sources/freebsd-kernel");
        let json = |name: &str| -> Value {
            serde_json::from_str(&std::fs::read_to_string(rules.join(name)).unwrap()).unwrap()
        };
        let lock = Lock::load(&rules.join("advisories.lock.json")).unwrap();
        let class_rules = json("bug-classes.json");
        let built = build(&BuildInputs {
            src_git: &work.join("src-dl/freebsd-src"),
            advisories_dir: &work.join("advisories"),
            patches_dir: &work.join("patches"),
            lock: &lock,
            class_rules: &class_rules,
            c_rules: &xerj_labels::builtin::stack("freebsd-kernel")
                .unwrap()
                .c_rules(),
            cache_dir: &std::env::temp_dir(),
        })
        .unwrap();
        let classes = strings(&class_rules, "classes")
            .into_iter()
            .map(str::to_owned)
            .collect();
        Data {
            lock,
            classes,
            built,
        }
    }

    fn advisory(&self, id: &str) -> &Value {
        self.built
            .advisories
            .iter()
            .find(|a| a["_id"] == id)
            .unwrap()
    }

    fn bugs(&self, id: &str) -> Vec<&Value> {
        self.built
            .bugs
            .iter()
            .filter(|b| b["advisory"] == id)
            .collect()
    }

    fn bug(&self, id: &str, name: &str) -> &Value {
        self.bugs(id)
            .into_iter()
            .find(|b| b["name"] == name)
            .unwrap()
    }

    fn has_guard(&self, id: &str, part: &str) -> bool {
        self.bugs(id)
            .iter()
            .any(|b| strings(b, "added_guards").iter().any(|g| g.contains(part)))
    }
}

#[test]
#[ignore = "needs the FreeBSD history; see the file comment"]
fn freebsd_advisories() {
    let d = Data::load();
    every_record_is_complete(&d);
    records_agree_with_the_lock(&d);
    known_fixes_of_each_era(&d);
}

fn every_record_is_complete(d: &Data) {
    assert!(d.built.advisories.len() >= 760);
    assert_eq!(d.built.advisories.len(), d.lock.advisories.len());
    let iso = regex::Regex::new(r"^\d{4}-\d\d-\d\d$").unwrap();
    for a in &d.built.advisories {
        let id = text(a, "_id");
        for field in [
            "title",
            "category",
            "module",
            "announced",
            "affects",
            "problem",
            "impact",
            "bug_class",
            "bug_class_why",
            "url",
        ] {
            assert!(!text(a, field).is_empty(), "{id}: no {field}");
        }
        assert!(iso.is_match(text(a, "announced")), "{id}");
        let year = a["year"].as_i64().unwrap();
        assert!(
            (text(a, "announced")[..4].parse::<i64>().unwrap() - year).abs() <= 1,
            "{id}"
        );
        assert!(d.classes.iter().any(|c| c == text(a, "bug_class")), "{id}");
        // This one advisory is about firmware and has no table.
        assert!(
            year < 2009 || id == "SA-19:26.mcu" || !a["corrected"].as_array().unwrap().is_empty(),
            "{id}"
        );
        assert!(
            a["in_sys"] == false || !d.bugs(id).is_empty(),
            "{id}: a kernel advisory without code"
        );
    }
    let ids: HashSet<&str> = d.built.bugs.iter().map(|b| text(b, "_id")).collect();
    assert_eq!(ids.len(), d.built.bugs.len());
    for b in &d.built.bugs {
        let (id, before, after) = (
            text(b, "_id"),
            text(b, "code_before"),
            text(b, "code_after"),
        );
        assert!(text(b, "path").starts_with("sys/"), "{id}");
        if b["truncated"] == false {
            assert_ne!(before, after, "{id}");
            let code = if before.is_empty() { after } else { before };
            assert!(
                b["partial"] == true || code.trim_end().ends_with(['}', ')', ';']),
                "{id}"
            );
        }
    }
}

fn records_agree_with_the_lock(d: &Data) {
    for (id, entry) in &d.lock.advisories {
        let names: BTreeSet<String> = d
            .bugs(&id.id)
            .iter()
            .map(|b| format!("{}:{}", text(b, "path"), text(b, "name")))
            .collect();
        assert!(
            names.iter().eq(&entry.functions),
            "{}: other functions than the lock lists",
            id.id
        );
    }
}

fn known_fixes_of_each_era(d: &Data) {
    // git hashes
    let id = "SA-26:103.ptrace";
    let a = d.advisory(id);
    assert_eq!(strings(a, "cve"), ["CVE-2026-127758"]);
    assert_eq!(
        (
            text(a, "announced"),
            text(a, "bug_class"),
            text(a, "fix_branch")
        ),
        ("2026-12-02", "use-after-free", "stable/15")
    );
    assert_eq!(a["corrected"].as_array().unwrap().len(), 6);
    assert!(strings(a, "fix_commits")[0].starts_with("913ba4afd290"));
    for name in ["issignal", "ptracestop", "ptrace_action", "cursig"] {
        d.bug(id, name);
    }
    for file in ["sys/kern/kern_sig.c", "sys/kern/sys_process.c"] {
        assert!(strings(a, "files").contains(&file));
    }
    assert!(d.has_guard(id, "TDB_INREMOTEREQ"));
    assert!(d.has_guard("SA-26:48.compat32", "zeroing"));
    // The listed commit was only half of the fix.
    let split = d
        .bugs("SA-24:02.tty")
        .iter()
        .any(|b| strings(b, "calls_added").contains(&"p_cansee"));
    assert!(split || d.has_guard("SA-24:02.tty", "p_cansee"));

    // Subversion revisions
    assert_eq!(
        text(d.advisory("SA-19:15.mqueuefs"), "bug_class"),
        "refcount"
    );
    assert_eq!(
        text(d.bugs("SA-19:15.mqueuefs")[0], "path"),
        "sys/kern/uipc_mqueue.c"
    );
    assert!(text(d.bug("SA-13:05.nfsserver", "nfsrvd_readdir"), "code_after").contains("VDIR"));
    assert!(d.has_guard("SA-13:05.nfsserver", "v_type != VDIR"));
    // One commit fixed both of these; only the second is about the kernel.
    assert_eq!(d.advisory("SA-11:04.compress")["in_sys"], false);
    assert_eq!(d.advisory("SA-11:05.unix")["in_sys"], true);

    // CVS dates
    let kqueue = d.bug("SA-02:37.kqueue", "pipe_kqfilter");
    assert!(strings(kqueue, "added_guards").contains(&"null-check: cpipe == NULL"));
    assert!(!text(kqueue, "code_before").contains("cpipe == NULL"));
    assert!(d.has_guard("SA-05:08.kmem", "zeroing"));

    // Patches printed in the advisory
    let ttcp = d.bug("SA-98:03.ttcp", "tcp_input");
    assert!(text(ttcp, "diff").contains("TF_NOPUSH") && text(ttcp, "code_before").len() > 10_000);
    assert!(strings(d.advisory("SA-99:04.core"), "files").contains(&"sys/kern/imgact_elf.c"));

    // Third-party software
    assert_eq!(text(d.advisory("SA-00:46.screen"), "fix_method"), "ports");
    assert!(d.bugs("SA-00:46.screen").is_empty());
}
