//! The staleness walk beside `xerj search` / `xerj def` must not compile the
//! tree-sitter grammars.
//!
//! From rc.100 to rc.105 one file an ignore rule discarded (a `.png`) made
//! the walk ask `is_code_ext`, which built the whole grammar registry:
//! ~350 ms of CPU on every CLI call. This file is its own test binary with
//! one test, so the registry starts cold the way it does in a CLI process.

use std::fs;
use std::time::{Duration, Instant, SystemTime};

use xerj_autoindex::extract::code::{grammar_registry_built, is_code_ext};
use xerj_autoindex::staleness::{changed_files, WalkLimits};

#[test]
fn stale_walk_over_an_ignored_png_compiles_no_grammar() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("docs/imgs")).unwrap();
    for i in 0..40 {
        fs::write(
            root.join(format!("src/mod_{i}.rs")),
            format!("pub fn alpha_beta_{i}() -> u32 {{ {i} }}\n"),
        )
        .unwrap();
    }
    fs::write(root.join("docs/imgs/graph.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    // A code file an ignore rule discards takes the same path and is the
    // case `is_code_ext` exists for.
    fs::write(root.join(".gitignore"), "generated.ts\n").unwrap();
    fs::write(root.join("generated.ts"), "export const a = 1;\n").unwrap();

    let limits = WalkLimits {
        wall: Duration::from_secs(30),
        ..WalkLimits::default()
    };
    let started = Instant::now();
    let scan = changed_files(root, SystemTime::now(), &limits, usize::MAX);
    let took = started.elapsed();

    assert!(scan.complete, "{scan:?}");
    assert!(scan.files.is_empty(), "{scan:?}");
    assert!(
        scan.stats >= 44,
        "the walk did not reach the files: {scan:?}"
    );
    assert!(!is_code_ext("png"));
    assert!(is_code_ext("ts"));
    assert!(is_code_ext("RS"));
    assert!(
        !grammar_registry_built(),
        "the staleness walk compiled the tree-sitter grammars"
    );
    assert!(
        took < Duration::from_millis(100),
        "walking 44 entries took {took:?}"
    );
}
