//! End-to-end test for `xerj ask <folder> "<question>"` (#1800): the real
//! binary boots a detached node, indexes a three-note folder with autoindex
//! and answers from it; a second question attaches to that node and reuses
//! the index without running autoindex again, a folder-less question asked
//! inside the folder is answered from that index, and an added file is
//! indexed before the next answer.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn write_fixture(dir: &Path) {
    fs::write(
        dir.join("release-checklist.md"),
        "# Release checklist\n\nBefore a release, run the conformance suite and tag the commit.\n",
    )
    .unwrap();
    fs::write(
        dir.join("garden.md"),
        "# Garden\n\nTomatoes need full sun and deep watering twice a week.\n",
    )
    .unwrap();
    fs::write(
        dir.join("travel.md"),
        "# Travel\n\nThe night train to Lisbon leaves at 07:40 from platform four.\n",
    )
    .unwrap();
}

/// A free (P, P+1, P+2) triple: es/rest/grpc for the booted node. See
/// `xerj_common::loopback_test::free_port_triple` for why bases come from
/// below the ephemeral range (`XERJ_TEST_PORT_BASE` confines them).
fn free_port_triple() -> u16 {
    xerj_common::loopback_test::free_port_triple().release()
}

/// Kills the node `xerj ask` booted, via its pid file.
struct ServerGuard {
    data_dir: PathBuf,
}
impl Drop for ServerGuard {
    fn drop(&mut self) {
        if let Ok(pid) = fs::read_to_string(self.data_dir.join("server.pid")) {
            if let Ok(pid) = pid.trim().parse::<i32>() {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }
}

fn run_ask(args: &[&str], home: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xerj"))
        .arg("ask")
        .args(args)
        .env("HOME", home)
        .env_remove("XERJ_URL")
        .env_remove("XERJ_API_KEY")
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The first line of a hit: `ok travel.md:3`, or `weak …` below the threshold.
fn is_hit(line: &str) -> bool {
    line.starts_with("ok ") || line.starts_with("weak ") || line.starts_with("───")
}

#[test]
fn ask_a_folder_boots_indexes_and_answers_then_reuses_the_index() {
    let root = tempfile::tempdir().unwrap();
    let notes = root.path().join("notes");
    let home = root.path().join("home");
    let data = root.path().join("node");
    fs::create_dir_all(&notes).unwrap();
    fs::create_dir_all(&home).unwrap();
    write_fixture(&notes);
    let port = free_port_triple();
    let url = format!("http://127.0.0.1:{port}");
    let _guard = ServerGuard {
        data_dir: data.clone(),
    };
    let folder = notes.to_string_lossy().to_string();
    let data_arg = data.to_string_lossy().to_string();

    let first = run_ask(
        &[
            &folder,
            "when does the night train to Lisbon leave",
            "--url",
            &url,
            "--data-dir",
            &data_arg,
        ],
        &home,
    );
    let (out, err) = (text(&first.stdout), text(&first.stderr));
    assert!(first.status.success(), "stdout:\n{out}\nstderr:\n{err}");
    assert!(err.contains("booted a xerj node"), "{err}");
    assert!(err.contains("time to first answer"), "{err}");
    let top = out.lines().find(|l| is_hit(l)).unwrap_or("");
    assert!(
        top.contains("travel.md"),
        "top hit is not travel.md:\n{out}"
    );
    // The autoindex summary goes to stderr; stdout is the answer only.
    assert!(!out.contains("xerj-done"), "{out}");

    let second = run_ask(
        &[
            &folder,
            "how often do tomatoes need watering",
            "--url",
            &url,
            "--data-dir",
            &data_arg,
        ],
        &home,
    );
    let (out, err) = (text(&second.stdout), text(&second.stderr));
    assert!(second.status.success(), "stdout:\n{out}\nstderr:\n{err}");
    assert!(!err.contains("booted a xerj node"), "{err}");
    let top = out.lines().find(|l| is_hit(l)).unwrap_or("");
    assert!(
        top.contains("garden.md"),
        "top hit is not garden.md:\n{out}"
    );
    // Nothing changed, so the autoindex pipeline is not run again (it took
    // 1.9 s on 2,244 files and 2.9 s on 7,091 per question, L5 2026-12-08).
    assert!(err.contains("is current; nothing to index"), "{err}");
    assert!(!err.contains("xerj-done"), "{err}");
    assert!(!err.contains("indexing "), "{err}");

    // `xerj ask "<question>"` with no folder, run inside the indexed folder:
    // the local passages first, then the hub is asked too. Here the hub
    // cannot be reached, so the local passages are the answer (exit 0) and
    // the last line names the pattern searched and the folder.
    let bare = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_xerj"))
            .arg("ask")
            .args(args)
            .args(["--url", &url])
            .current_dir(&notes)
            .env("HOME", &home)
            .env("XERJ_HUB_URL", "http://127.0.0.1:9")
            .env_remove("XERJ_URL")
            .env_remove("XERJ_API_KEY")
            .output()
            .unwrap()
    };
    let local = bare(&["when does the night train to Lisbon leave"]);
    let (out, err) = (text(&local.stdout), text(&local.stderr));
    assert!(local.status.success(), "stdout:\n{out}\nstderr:\n{err}");
    let top = out.lines().find(|l| is_hit(l)).unwrap_or("");
    assert!(
        top.contains("travel.md"),
        "top hit is not travel.md:\n{out}"
    );
    let last = out.lines().last().unwrap_or("");
    assert!(
        last.starts_with("answered from: local index ask-")
            && last.contains("-* (")
            && last.contains("notes"),
        "last line does not name the local index:\n{out}"
    );
    assert!(err.contains("the hub gave no answer"), "{err}");
    // `--json` is the hub alone: never the raw search response.
    let json = bare(&["--json", "when does the night train to Lisbon leave"]);
    let out = text(&json.stdout);
    assert!(!out.contains("_shards"), "{out}");
    assert!(!text(&json.stderr).contains("answered from: local index"));

    // A file added after the index is indexed before the answer, and the
    // question after that finds the index current again.
    fs::write(
        notes.join("bees.md"),
        "# Bees\n\nThe hive inspection is every second Saturday in spring.\n",
    )
    .unwrap();
    let ask_bees = || {
        run_ask(
            &[
                &folder,
                "when is the hive inspection",
                "--url",
                &url,
                "--data-dir",
                &data_arg,
            ],
            &home,
        )
    };
    let third = ask_bees();
    let (out, err) = (text(&third.stdout), text(&third.stderr));
    assert!(third.status.success(), "stdout:\n{out}\nstderr:\n{err}");
    assert!(err.contains("newer than the index"), "{err}");
    assert!(err.contains("xerj-done"), "{err}");
    let top = out.lines().find(|l| is_hit(l)).unwrap_or("");
    assert!(top.contains("bees.md"), "top hit is not bees.md:\n{out}");
    let fourth = ask_bees();
    let (out, err) = (text(&fourth.stdout), text(&fourth.stderr));
    assert!(fourth.status.success(), "stdout:\n{out}\nstderr:\n{err}");
    assert!(err.contains("is current; nothing to index"), "{err}");
    assert!(out.contains("bees.md"), "{out}");

    // Review B3: a removal while a hidden folder beside it changed too (as
    // `git rm f && git commit` does) is a change, and the removed file is
    // not answered from.
    let hidden = notes.join(".meta");
    fs::create_dir_all(&hidden).unwrap();
    fs::remove_file(notes.join("bees.md")).unwrap();
    fs::write(hidden.join("log"), "removed bees.md\n").unwrap();
    let fifth = ask_bees();
    let (out, err) = (text(&fifth.stdout), text(&fifth.stderr));
    assert!(err.contains("changed after the index"), "{err}");
    assert!(err.contains("xerj-done"), "{err}");
    assert!(!out.contains("bees.md"), "{out}");
}

#[test]
fn ask_a_folder_help_and_missing_question() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let folder = root.path().to_string_lossy().to_string();

    let help = run_ask(&[&folder, "--help"], &home);
    assert!(help.status.success());
    assert!(text(&help.stdout).contains("usage: xerj ask <source>"));

    let missing = run_ask(&[&folder], &home);
    assert_eq!(missing.status.code(), Some(2));
    assert!(text(&missing.stderr).contains("a question is required"));
}
