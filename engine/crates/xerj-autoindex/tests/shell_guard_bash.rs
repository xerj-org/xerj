//! The shell guard against real bash, the way Claude Code runs a command
//! (`bash -c "<command>"`). Its own test binary: forking children from the
//! lib test process would race the flock-based tests there (a forked child
//! holds a copy of a locked fd until it execs).
#![cfg(unix)]
use xerj_autoindex::shell_guard::{check, Guard};

#[test]
fn bash_original_loop_never_ends_rewritten_loop_ends_with_its_target() {
    use std::process::{Command, Stdio};
    let marker = format!("xerj-guard-rs-{}", std::process::id());
    let looped = format!(r#"while pgrep -f "{marker}" >/dev/null; do sleep 0.2; done; echo ended"#);
    let Some(Guard::Rewrite { command: fixed, .. }) = check(&looped) else {
        panic!("not rewritten")
    };
    let mut target = Command::new("bash")
        .args(["-c", &format!("sleep 1; : {marker}")])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let t0 = std::time::Instant::now();
    let after = Command::new("timeout")
        .args(["5", "bash", "-c", &fixed])
        .output()
        .unwrap();
    assert_eq!(after.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&after.stdout).trim(), "ended");
    assert!(t0.elapsed().as_millis() >= 500, "waited for the target");
    target.wait().unwrap();
    let before = Command::new("timeout")
        .args(["2", "bash", "-c", &looped])
        .output()
        .unwrap();
    assert_eq!(
        before.status.code(),
        Some(124),
        "the original found its own shell"
    );
}
