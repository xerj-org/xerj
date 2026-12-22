//! Latency gate for the lookups an agent runs on every question: `xerj
//! search`, `xerj def`, and the first `xerj_search` of an `xerj mcp` process.
//!
//! From rc.100 to rc.105 each of them took ~380 ms (rc.99: ~15 ms) as soon
//! as the indexed folder held one file an ignore rule discards: the
//! staleness walk beside the lookup compiled every tree-sitter grammar for
//! it, and the printed result waited for that. No test folder held such a
//! file, so nothing caught it. This one holds a `.png`.
//!
//! The result now waits for the check only until `HINT_DEADLINE` (50 ms),
//! so the grammar compile no longer shows in wall time: the timing half of
//! this gate covers the join wait, TLS roots and runtime start-up. The
//! grammar compile is caught by the second half: a page saved after the
//! index, beside the `.png`, must put the stale hint into every lookup. A
//! walk that compiles the grammars misses the deadline and loses the hint.
//!
//! Process-level: a real node on private ports with a throwaway HOME and
//! data dir, the real binary for every call. Nothing touches :9200.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Wall-clock ceiling for one lookup, process start to exit. The regression
/// was ~380 ms on an optimised build and the fixed path is ~15 ms, so 100 ms
/// separates them with room for a loaded 2-core runner. An unoptimised
/// `cargo test` build gets more because it starts slower. Neither limit sees
/// the grammar compile any more (the deadline drops it); the stale-hint
/// assertions do.
const LOOKUP_LIMIT: Duration = if cfg!(debug_assertions) {
    Duration::from_millis(400)
} else {
    Duration::from_millis(100)
};
const RUNS: usize = 7;

fn free_port_triple() -> u16 {
    xerj_common::loopback_test::free_port_triple().release()
}

fn http(port: u16, path: &str) -> Option<u16> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).ok()?;
    let mut out = String::new();
    s.read_to_string(&mut out).ok()?;
    out.split_whitespace().nth(1)?.parse().ok()
}

fn pid_in(text: &str) -> u32 {
    let at = text.find("(pid ").expect("a pid in the output") + 5;
    text[at..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap()
}

struct NodeGuard(u32);
impl Drop for NodeGuard {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.0 as i32, libc::SIGKILL);
        }
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn xerj(home: &Path, url: &str, cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_xerj"));
    cmd.env("HOME", home)
        .env("XERJ_URL", url)
        .env("XERJ_NO_AUTOSTART", "1")
        .env("XERJ_DISABLE_FEEDBACK", "true")
        .env_remove("XERJ_API_KEY")
        .current_dir(cwd)
        .stdin(Stdio::null());
    cmd
}

/// Fastest of [`RUNS`] runs and the last output. The fastest run is the
/// one a scheduler hiccup did not touch; the regression was a fixed cost on
/// every run, so it shows in the minimum too.
fn fastest(mut run: impl FnMut() -> Output) -> (Duration, Output) {
    let mut best = Duration::MAX;
    let mut last = None;
    for _ in 0..RUNS {
        let started = Instant::now();
        let out = run();
        best = best.min(started.elapsed());
        last = Some(out);
    }
    (best, last.unwrap())
}

/// Start `xerj mcp`, initialize, and time the first `xerj_search`.
fn first_mcp_search(home: &Path, url: &str, cwd: &Path) -> (Duration, String) {
    let mut mcp = xerj(home, url, cwd)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    let mut lines = BufReader::new(mcp.stdout.take().unwrap()).lines();
    let mut reply_to = |id: &str| -> String {
        for line in lines.by_ref() {
            let line = line.unwrap();
            if line.contains(&format!("\"id\":{id}")) {
                return line;
            }
        }
        panic!("xerj mcp closed stdout before reply {id}");
    };
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-06-18","capabilities":{{}},"clientInfo":{{"name":"t","version":"0"}}}}}}"#
    )
    .unwrap();
    reply_to("1");
    let started = Instant::now();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"xerj_search","arguments":{{"prefix":"lat","query":"alpha_beta_7"}}}}}}"#
    )
    .unwrap();
    let reply = reply_to("2");
    let took = started.elapsed();
    drop(stdin);
    let _ = mcp.wait();
    (took, reply)
}

#[test]
fn search_def_and_first_mcp_call_stay_fast_beside_an_ignored_png() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let data = dir.path().join("data");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join("docs/imgs")).unwrap();
    for i in 0..40 {
        std::fs::write(
            repo.join(format!("src/mod_{i}.rs")),
            format!(
                "/// Returns the alpha beta value number {i}.\npub fn alpha_beta_{i}() -> u32 {{\n    {i}\n}}\n"
            ),
        )
        .unwrap();
    }
    // The file the built-in ignore rules discard.
    std::fs::write(repo.join("docs/imgs/graph.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    let config = dir.path().join("xerj.toml");
    std::fs::write(&config, "[limits]\ndisk_flood_stage_percent = 0\n").unwrap();

    let port = free_port_triple();
    let url = format!("http://127.0.0.1:{port}");
    let boot = Command::new(env!("CARGO_BIN_EXE_xerj"))
        .args(["--detach", "--insecure", "--disable-feedback", "--config"])
        .arg(&config)
        .arg("--data-dir")
        .arg(&data)
        .args(["--port", &port.to_string()])
        .env("HOME", &home)
        .env("XERJ_DISABLE_FEEDBACK", "true")
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let (out, err) = (text(&boot.stdout), text(&boot.stderr));
    assert!(boot.status.success(), "stdout:\n{out}\nstderr:\n{err}");
    let _node = NodeGuard(pid_in(&out));
    assert_eq!(http(port, "/_cluster/health"), Some(200));

    let index = xerj(&home, &url, &repo)
        .args(["autoindex", ".", "--prefix", "lat", "--url", &url])
        .output()
        .unwrap();
    assert!(
        index.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        text(&index.stdout),
        text(&index.stderr)
    );

    let (took, out) = fastest(|| {
        xerj(&home, &url, &repo)
            .args(["search", "--prefix", "lat", "alpha_beta_7"])
            .output()
            .unwrap()
    });
    let shown = text(&out.stdout);
    assert!(out.status.success(), "{shown}\n{}", text(&out.stderr));
    assert!(shown.contains("mod_7.rs"), "{shown}");
    assert!(
        took < LOOKUP_LIMIT,
        "xerj search took {took:?} at best over {RUNS} runs (limit {LOOKUP_LIMIT:?})"
    );

    let (took, out) = fastest(|| {
        xerj(&home, &url, &repo)
            .args(["def", "--prefix", "lat", "alpha_beta_7"])
            .output()
            .unwrap()
    });
    let shown = text(&out.stdout);
    assert!(out.status.success(), "{shown}\n{}", text(&out.stderr));
    assert!(shown.contains("mod_7.rs"), "{shown}");
    assert!(
        took < LOOKUP_LIMIT,
        "xerj def took {took:?} at best over {RUNS} runs (limit {LOOKUP_LIMIT:?})"
    );

    // Each `xerj mcp` process pays any once-per-process cost on its first
    // tool call, so every run here is a fresh process.
    let mut best = Duration::MAX;
    let mut reply = String::new();
    for _ in 0..RUNS {
        let (took, line) = first_mcp_search(&home, &url, &repo);
        best = best.min(took);
        reply = line;
    }
    let v: serde_json::Value = serde_json::from_str(&reply).expect("a JSON-RPC reply");
    assert_eq!(v["result"]["isError"], false, "{reply}");
    assert!(reply.contains("mod_7.rs"), "{reply}");
    assert!(
        best < LOOKUP_LIMIT,
        "the first MCP xerj_search took {best:?} at best over {RUNS} processes (limit {LOOKUP_LIMIT:?})"
    );

    // A page saved after the index, one level below the `.png`. The walk
    // takes `src/` (newest) first, then `docs/imgs/`, where it meets the
    // ignored `.png` before it enters `late/`. Its mtime is set an hour
    // ahead so it clears the 2 s grace without a sleep. A Markdown page, so
    // `xerj def`'s correction of a stale prefix has no code to parse.
    std::fs::create_dir_all(repo.join("docs/imgs/late")).unwrap();
    let page = repo.join("docs/imgs/late/notes.md");
    std::fs::write(&page, "# Saved after the index\n").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&page)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(3600))
        .unwrap();
    let stale = "late/notes.md` is newer than that index";

    for command in ["search", "def"] {
        let mut carried = 0;
        let mut shown = String::new();
        for _ in 0..RUNS {
            let out = xerj(&home, &url, &repo)
                .args([command, "--prefix", "lat", "alpha_beta_7"])
                .output()
                .unwrap();
            shown = text(&out.stdout);
            assert!(out.status.success(), "{shown}\n{}", text(&out.stderr));
            carried += usize::from(shown.contains(stale) || shown.contains("index-stale"));
        }
        assert!(
            carried > 0,
            "xerj {command} lost the stale-index hint in {RUNS} of {RUNS} runs: the staleness check \
             did not finish inside its deadline (a walk that compiles the grammars does not)\n{shown}"
        );
    }

    let mut carried = 0;
    for _ in 0..RUNS {
        let (_, line) = first_mcp_search(&home, &url, &repo);
        // The compact reply names the state, the verbose one the page.
        carried += usize::from(
            line.contains("index-stale")
                || line.contains("index_stale")
                || line.contains("stale index:"),
        );
        reply = line;
    }
    assert!(
        carried > 0,
        "the first MCP xerj_search lost the stale-index hint in {RUNS} of {RUNS} processes\n{reply}"
    );
}
