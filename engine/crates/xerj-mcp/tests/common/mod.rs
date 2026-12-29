use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::Value;

pub fn run_mcp(
    url: &str,
    extra_args: &[&str],
    env: &[(&str, &str)],
    requests: &[Value],
) -> (Option<i32>, Vec<Value>, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_xerj-mcp"));
    cmd.args(["--url", url, "--no-autostart", "--disable-feedback"])
        .args(extra_args)
        .env("XERJ_NO_AUTOSTART", "1")
        .env("XERJ_DISABLE_FEEDBACK", "true")
        .env_remove("XERJ_MCP_TOOLS")
        .env_remove("XERJ_AUTH")
        .env_remove("XERJ_RECIPE_DIR")
        .env_remove("XERJ_HUB_CACHE_DIR")
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().expect("spawn xerj-mcp");
    {
        let mut stdin = child.stdin.take().expect("stdin");
        for req in requests {
            if let Err(err) = writeln!(stdin, "{req}") {
                // A rejected configuration can exit before reading stdin.
                if err.kind() == std::io::ErrorKind::BrokenPipe {
                    break;
                }
                panic!("write request: {err}");
            }
        }
    }
    let out = child.wait_with_output().expect("wait xerj-mcp");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let replies = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).unwrap_or_else(|e| panic!("bad json `{l}`: {e}")))
        .collect();
    (
        out.status.code(),
        replies,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

pub fn reply_by_id(replies: &[Value], id: i64) -> &Value {
    replies
        .iter()
        .find(|r| r.get("id").and_then(Value::as_i64) == Some(id))
        .unwrap_or_else(|| panic!("missing reply id={id} in {replies:?}"))
}
