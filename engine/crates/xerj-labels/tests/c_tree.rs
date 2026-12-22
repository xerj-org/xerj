//! Whole-tree analysis on a small source tree: entry points, reach and the records written from them.

mod c_common;
use c_common::rules;
use std::path::Path;
use xerj_labels::c::{analyze, Analysis, SourceFile};

const TABLE: &str = "; comment\n3\tAUE_READ\tSTD {\n\t\tssize_t read(\n\t\t    int fd\n\t\t);\n\t}\n4\tAUE_X\tNOPROTO { int hidden(void); }\n";

const CALLS: &str = "int
sys_read(struct thread *td, struct read_args *uap)
{
	return (kern_read(td, uap->fd));
}

int
sys_other(struct thread *td, struct other_args *uap)
{
	return (priv_check(td, 1));
}

static int
foo_ioctl(struct cdev *dev, u_long cmd, caddr_t data)
{
	return (0);
}

static struct cdevsw sw = { .d_ioctl = foo_ioctl };
";

const HELPER: &str = "int
kern_read(struct thread *td, int fd)
{
	char b[8];

	strcpy(b, td->name);
	return (0);
}
";

fn tree(dir: &Path) -> Vec<SourceFile> {
    let files = [
        ("sys/kern/syscalls.master", TABLE),
        ("sys/kern/b_calls.c", CALLS),
        ("sys/dev/foo/a.c", HELPER),
    ];
    for (rel, text) in files {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    // Not in path order, and one that does not exist.
    ["sys/kern/b_calls.c", "sys/dev/foo/a.c", "sys/kern/gone.c"]
        .map(|rel| SourceFile {
            rel: rel.into(),
            abs: dir.join(rel),
        })
        .to_vec()
}

fn run(want_ast: bool) -> Analysis {
    let dir = tempfile::tempdir().unwrap();
    let files = tree(dir.path());
    analyze(&files, dir.path(), rules(), want_ast).unwrap()
}

#[test]
fn records_know_how_functions_are_reached() {
    let a = run(true);
    let names: Vec<&str> = a.functions.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        names,
        ["kern_read", "sys_read", "sys_other", "foo_ioctl"],
        "path order"
    );
    assert_eq!(a.asts.len(), 4);

    let kern = &a.functions[0];
    assert_eq!(
        (kern.id.as_str(), kern.subsystem.as_str()),
        ("sys/dev/foo/a.c:1:kern_read", "dev/foo")
    );
    assert_eq!(kern.reach, ["syscall-reachable"]);
    assert_eq!(
        kern.reach_via.as_deref(),
        Some("syscall: sys_read > kern_read")
    );
    assert_eq!(kern.reach_depth, Some(1));

    let absent = |i: usize| a.functions[i].features.iter().any(|f| f == "no_priv_check");
    assert!(absent(1) && !absent(2) && absent(3));
    assert_eq!(a.functions[3].entry_kind, ["ioctl"]);

    let copy = &a.sinks[0];
    assert_eq!(
        (copy.callee.as_str(), copy.func_id.as_str()),
        ("strcpy", kern.id.as_str())
    );
    assert_eq!(copy.id, "sys/dev/foo/a.c:6:2:strcpy");
    assert_eq!(copy.features, ["strcpy_to_fixed"]);
    assert_eq!(copy.reach, kern.reach);
    assert!(!copy.cwe.is_empty() && copy.safe_alternative.is_some());

    assert_eq!(a.summary.unreadable.len(), 1);
    assert_eq!(a.summary.syscall_table_names_matched, 1);
}

#[test]
fn trees_are_optional_and_runs_repeat() {
    let (a, b) = (run(false), run(true));
    assert!(a.asts.is_empty());
    assert_eq!((a.functions, a.sinks), (b.functions, b.sinks));
}
