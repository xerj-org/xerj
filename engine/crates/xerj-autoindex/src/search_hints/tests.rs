use super::*;
fn project() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}
fn install(p: &Path, dry: bool, remove: bool) -> Result<Vec<String>> {
    configure(
        Host::Claude,
        p,
        "http://127.0.0.1:9200",
        dry,
        remove,
        Path::new("/opt/xerj's bin/xerj"),
    )
}
fn event(p: &Path, sid: &str, tool: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({"hook_event_name":"PreToolUse","cwd":p.canonicalize().unwrap(), "session_id":sid,"tool_name":tool,"tool_input":{"pattern":"do not send or persist"}})).unwrap()
}
fn fire(p: &Path, sid: &str, tool: &str) -> Option<Value> {
    handle_with(Host::Claude, p, &event(p, sid, tool), |_| {
        Ok(Some("my-repo".into()))
    })
    .unwrap()
}
#[test]
fn dry_run_merge_reconfigure_remove_and_memory_coexistence() {
    let p = project();
    install(p.path(), true, false).unwrap();
    assert_eq!(fs::read_dir(p.path()).unwrap().count(), 0);
    fs::create_dir(p.path().join(".claude")).unwrap();
    let original = json!({"permissions":{"allow":["Read"]},"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[]}],"Stop":[{"hooks":[]}]}});
    let settings = p.path().join(SETTINGS);
    fs::write(&settings, encode(&original).unwrap()).unwrap();
    crate::session_memory::configure(
        p.path(),
        "http://127.0.0.1:9200",
        false,
        false,
        Path::new("/bin/xerj"),
    )
    .unwrap();
    let memory = fs::read(p.path().join(".claude/settings.local.json")).unwrap();
    install(p.path(), false, false).unwrap();
    let first = fs::read(&settings).unwrap();
    install(p.path(), false, false).unwrap();
    assert_eq!(first, fs::read(&settings).unwrap());
    let groups: Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(groups["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
    let cmd = groups["hooks"]["PreToolUse"][1]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(cmd.contains("'\\''"));
    configure(
        Host::Claude,
        p.path(),
        "http://127.0.0.1:9201",
        false,
        false,
        Path::new("/new/bin/xerj"),
    )
    .unwrap();
    let moved: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    assert!(moved["hooks"]["PreToolUse"][1]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .contains("/new/bin/xerj"));
    let backups = fs::read_dir(p.path().join(DIRECTORY))
        .unwrap()
        .filter_map(|e| {
            let p = e.unwrap().path();
            (p.extension().is_some_and(|s| s == "bak")).then_some(p)
        })
        .collect::<Vec<_>>();
    assert!(backups
        .iter()
        .any(|b| fs::read(b).unwrap() == encode(&original).unwrap()));
    install(p.path(), false, true).unwrap();
    install(p.path(), false, true).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&settings).unwrap()).unwrap(),
        original
    );
    assert_eq!(
        fs::read(p.path().join(".claude/settings.local.json")).unwrap(),
        memory
    );
    assert!(fire_after_removal(p.path()).is_err());
}
fn fire_after_removal(p: &Path) -> Result<Option<Value>> {
    handle_with(Host::Claude, p, &event(p, "x", "Grep"), |_| {
        panic!("disabled hook contacted node")
    })
}
#[test]
fn malformed_edited_duplicated_and_foreign_configuration_refuse_without_overwrite() {
    for bad in [
        json!([]),
        json!({"hooks":false}),
        json!({"hooks":{"PreToolUse":false}}),
    ] {
        let p = project();
        fs::create_dir(p.path().join(".claude")).unwrap();
        let path = p.path().join(SETTINGS);
        let bytes = encode(&bad).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert!(install(p.path(), false, false).is_err());
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert!(!p.path().join(DIRECTORY).exists());
    }
    for duplicated in [false, true] {
        let p = project();
        install(p.path(), false, false).unwrap();
        let path = p.path().join(SETTINGS);
        let mut settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        if duplicated {
            let group = settings["hooks"]["PreToolUse"][0].clone();
            settings["hooks"]["PreToolUse"]
                .as_array_mut()
                .unwrap()
                .push(group);
        } else {
            settings["hooks"]["PreToolUse"][0]["matcher"] = json!("Bash");
        }
        let bytes = encode(&settings).unwrap();
        fs::write(&path, &bytes).unwrap();
        let config = fs::read(p.path().join(DIRECTORY).join("config.json")).unwrap();
        assert!(install(p.path(), false, true).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(
            fs::read(p.path().join(DIRECTORY).join("config.json")).unwrap(),
            config
        );
        // Restore exactly the owned group, then the documented removal succeeds.
        let owned: Config = serde_json::from_slice(&config).unwrap();
        settings["hooks"]["PreToolUse"] = json!([owned.group]);
        fs::write(&path, encode(&settings).unwrap()).unwrap();
        install(p.path(), false, true).unwrap();
    }
    let p = project();
    fs::create_dir(p.path().join(".claude")).unwrap();
    let wanted = group(
        Host::Claude,
        &p.path().canonicalize().unwrap(),
        Path::new("/opt/xerj's bin/xerj"),
    )
    .unwrap();
    fs::write(
        p.path().join(SETTINGS),
        encode(&json!({"hooks":{"PreToolUse":[wanted]}})).unwrap(),
    )
    .unwrap();
    assert!(install(p.path(), false, false).is_err());
}
#[test]
fn rate_limit_and_read_threshold_survive_process_reloads_and_isolate_sessions() {
    let p = project();
    install(p.path(), false, false).unwrap();
    assert!(fire(p.path(), "a", "Read").is_none());
    assert!(fire(p.path(), "a", "Read").is_none());
    let output = fire(p.path(), "a", "Read").unwrap();
    let specific = &output["hookSpecificOutput"];
    assert_eq!(specific.as_object().unwrap().len(), 2);
    assert_eq!(specific["hookEventName"], "PreToolUse");
    assert!(specific["additionalContext"]
        .as_str()
        .unwrap()
        .contains("--prefix my-repo"));
    assert!(specific["additionalContext"]
        .as_str()
        .unwrap()
        .contains("--url 'http://127.0.0.1:9200'"));
    for _ in 0..9 {
        assert!(fire(p.path(), "a", "Grep").is_none());
    }
    assert!(fire(p.path(), "a", "Glob").is_some());
    assert!(fire(p.path(), "b", "Grep").is_some());
    let counters = fs::read_to_string(p.path().join(DIRECTORY).join("counters.json")).unwrap();
    assert!(!counters.contains("do not send or persist"));
    let parsed: Counters = serde_json::from_str(&counters).unwrap();
    assert_eq!(parsed.sessions.len(), 2);
    assert_eq!(parsed.sessions[0].calls, 13);
}
#[test]
fn bounded_sessions_and_counters_busy_or_corrupt_abstain() {
    let mut counters = Counters::default();
    for i in 0..1000 {
        counters.visit(&digest(i.to_string().as_bytes()), "Grep");
    }
    assert_eq!(counters.sessions.len(), MAX_SESSIONS);
    let p = project();
    install(p.path(), false, false).unwrap();
    let dir = p.path().join(DIRECTORY);
    let lease = lock(&dir.join("state.lock")).unwrap();
    assert!(handle_with(
        Host::Claude,
        p.path(),
        &event(p.path(), "x", "Grep"),
        |_| panic!("busy probe")
    )
    .is_err());
    drop(lease);
    fs::write(dir.join("counters.json"), b"{bad").unwrap();
    assert!(handle_with(
        Host::Claude,
        p.path(),
        &event(p.path(), "x", "Grep"),
        |_| panic!("corrupt probe")
    )
    .is_err());
}
#[test]
fn offline_and_unindexed_calls_are_silent_and_do_not_consume_hint_slot() {
    let p = project();
    install(p.path(), false, false).unwrap();
    let e = event(p.path(), "x", "Grep");
    assert!(
        handle_with(Host::Claude, p.path(), &e, |_| anyhow::bail!("offline"))
            .unwrap()
            .is_none()
    );
    assert!(handle_with(Host::Claude, p.path(), &e, |_| Ok(None))
        .unwrap()
        .is_none());
    assert!(fire(p.path(), "x", "Grep").is_some());
    for bad in [
        b"invalid".as_slice(),
        b"{}",
        &vec![b'x'; LIMIT as usize + 1],
    ] {
        assert!(handle_with(Host::Claude, p.path(), bad, |_| panic!("invalid probe")).is_err());
    }
    let mut e: Value = serde_json::from_slice(&e).unwrap();
    for (field, value) in [
        ("tool_name", json!("Bash")),
        ("hook_event_name", json!("PostToolUse")),
        ("cwd", json!("/")),
        ("session_id", json!("")),
    ] {
        let old = e[field].clone();
        e[field] = value;
        assert!(handle_with(
            Host::Claude,
            p.path(),
            &serde_json::to_vec(&e).unwrap(),
            |_| panic!("mismatched probe")
        )
        .is_err());
        e[field] = old;
    }
}
fn catalog(runs: Vec<Value>) -> Value {
    json!({"hits":{"total":{"value":runs.len(),"relation":"eq"},"hits":runs.into_iter().map(|s|json!({"_source":s})).collect::<Vec<_>>()}})
}
fn run(root: &str, prefix: &str, started: &str) -> Value {
    json!({"doc_kind":"run","root":root,"prefix":prefix,"started":started,"records_total":3})
}
#[test]
fn catalog_uses_latest_root_ownership_and_refuses_incomplete_or_injected_metadata() {
    let root = Path::new("/work");
    let a = run("/work", "project", "2026-01-01");
    assert_eq!(
        indexed_prefix(&catalog(vec![a.clone()]), root).as_deref(),
        Some("project")
    );
    assert!(indexed_prefix(
        &catalog(vec![run("/elsewhere", "project", "2026-01-01")]),
        root
    )
    .is_none());
    assert!(indexed_prefix(
        &catalog(vec![a.clone(), run("/elsewhere", "project", "2026-01-02")]),
        root
    )
    .is_none());
    assert!(indexed_prefix(
        &catalog(vec![a.clone(), run("/elsewhere", "project", "2026-01-01")]),
        root
    )
    .is_none());
    for prefix in ["bad;echo", "bad\n", "$(echo)", "*", "UPPER"] {
        assert!(indexed_prefix(&catalog(vec![run("/work", prefix, "2026-01-01")]), root).is_none());
    }
    let mut empty = run("/work", "project", "2026-01-02");
    empty["records_total"] = json!(0);
    assert!(indexed_prefix(&catalog(vec![a.clone(), empty]), root).is_none());
    for (pointer, value) in [
        ("/hits/total/value", json!(201)),
        ("/hits/total/relation", json!("gte")),
        ("/timed_out", json!(true)),
    ] {
        let mut v = catalog(vec![a.clone()]);
        if pointer == "/timed_out" {
            v["timed_out"] = value;
        } else {
            *v.pointer_mut(pointer).unwrap() = value;
        }
        assert!(indexed_prefix(&v, root).is_none());
    }
}
#[test]
fn remote_urls_and_symlinks_refuse_before_settings_changes() {
    let p = project();
    for url in [
        "https://example.com",
        "http://127.0.0.1:9200/path",
        "http://user:secret@127.0.0.1:9200",
        "http://127.0.0.1:9200/?key=x",
    ] {
        assert!(configure(
            Host::Claude,
            p.path(),
            url,
            false,
            false,
            Path::new("/bin/xerj")
        )
        .is_err());
        assert_eq!(fs::read_dir(p.path()).unwrap().count(), 0);
    }
    #[cfg(unix)]
    {
        fs::create_dir(p.path().join(".claude")).unwrap();
        let other = project();
        let file = other.path().join("settings");
        fs::write(&file, b"{}").unwrap();
        std::os::unix::fs::symlink(&file, p.path().join(SETTINGS)).unwrap();
        assert!(install(p.path(), false, false).is_err());
        assert_eq!(fs::read(file).unwrap(), b"{}");
    }
}

#[test]
fn http_probe_bounds_catalog_and_never_follows_redirects_or_sends_tool_input() {
    use std::io::{Read, Write};
    for shape in ["ok", "redirect", "oversize", "partial"] {
        let listener = crate::test_loopback::bind();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let body = match shape {
            "oversize" => "x".repeat(256 * 1024 + 1),
            "partial" => {
                json!({"hits":{"total":{"value":201,"relation":"eq"},"hits":[]}}).to_string()
            }
            _ => catalog(vec![run("/work", "fixture", "2026-01-01")]).to_string(),
        };
        let task = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 2048];
            loop {
                let n = stream.read(&mut buffer).unwrap();
                assert!(n > 0);
                request.extend_from_slice(&buffer[..n]);
                if let Some(i) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..i]).to_lowercase();
                    let len: usize = headers
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    if request.len() >= i + 4 + len {
                        break;
                    }
                }
            }
            let status = if shape == "redirect" {
                "302 Found\r\nLocation: http://127.0.0.1:1/never"
            } else {
                "200 OK"
            };
            let _ = write!(stream,"HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            String::from_utf8(request).unwrap()
        });
        let config = Config {
            version: 1,
            enabled: true,
            project: PathBuf::from("/work"),
            url,
            group: json!({}),
            groups: Vec::new(),
            mode: None,
            guard: false,
        };
        let got = probe(&config);
        if shape == "ok" {
            assert_eq!(got.unwrap().as_deref(), Some("fixture"));
        } else if shape == "partial" {
            assert!(got.unwrap().is_none());
        } else {
            assert!(got.is_err(), "{shape}");
        }
        let request = task.join().unwrap();
        assert!(request.starts_with("POST /autoindex-catalog/_search HTTP/1.1"));
        let body: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["query"], json!({"term":{"doc_kind":"run"}}));
        assert_eq!(body["size"], 200);
        assert!(
            !request.contains("PRIVATE_QUERY")
                && !request.contains("session_id")
                && !request.contains("tool_input")
        );
    }
}

#[test]
fn failed_settings_publication_rolls_back_config_and_allows_retry() {
    let p = project();
    install(p.path(), false, false).unwrap();
    let settings = fs::read(p.path().join(SETTINGS)).unwrap();
    let config = fs::read(p.path().join(DIRECTORY).join("config.json")).unwrap();
    let error = configure_with(
        Host::Claude,
        p.path(),
        "http://127.0.0.1:9200",
        (false, true),
        Path::new("/bin/xerj"),
        Modes::HINT,
        |_, _| anyhow::bail!("injected publication failure"),
    )
    .unwrap_err();
    assert!(error.to_string().contains("injected publication failure"));
    assert_eq!(fs::read(p.path().join(SETTINGS)).unwrap(), settings);
    assert_eq!(
        fs::read(p.path().join(DIRECTORY).join("config.json")).unwrap(),
        config
    );
    assert!(fire(p.path(), "after-failure", "Grep").is_some());
    install(p.path(), false, true).unwrap();
    assert!(fire_after_removal(p.path()).is_err());
}

#[test]
fn installing_into_near_limit_settings_refuses_before_creating_unreadable_state() {
    let p = project();
    fs::create_dir(p.path().join(".claude")).unwrap();
    let before = serde_json::to_vec(&json!({"padding":"x".repeat(1024*1024-100)})).unwrap();
    assert!(before.len() < 1024 * 1024);
    fs::write(p.path().join(SETTINGS), &before).unwrap();
    let error = install(p.path(), false, false).unwrap_err();
    assert!(error.to_string().contains("exceeds its read budget"));
    assert_eq!(fs::read(p.path().join(SETTINGS)).unwrap(), before);
    assert!(!p.path().join(DIRECTORY).exists());
}

fn gemini_event(p: &Path, sid: &str, tool: &str) -> Vec<u8> {
    serde_json::to_vec(
        &json!({"hook_event_name":"AfterTool", "cwd":p.canonicalize().unwrap(),
        "session_id":sid, "tool_name":tool, "tool_input":{"pattern":"PRIVATE_INPUT"},
        "tool_response":{"llmContent":"PRIVATE_RESULT"}}),
    )
    .unwrap()
}
fn gemini_install(p: &Path, dry: bool, remove: bool) -> Result<Vec<String>> {
    configure(
        Host::Gemini,
        p,
        "http://127.0.0.1:9200",
        dry,
        remove,
        Path::new("/opt/xerj's bin/xerj"),
    )
}
#[test]
fn gemini_install_uses_after_tool_and_milliseconds_and_preserves_both_hosts() {
    let p = project();
    gemini_install(p.path(), true, false).unwrap();
    assert_eq!(fs::read_dir(p.path()).unwrap().count(), 0);
    install(p.path(), false, false).unwrap();
    let claude = fs::read(p.path().join(SETTINGS)).unwrap();
    fs::create_dir(p.path().join(".gemini")).unwrap();
    let settings = p.path().join(Host::Gemini.settings());
    let dir = p.path().join(Host::Gemini.directory());
    let original = json!({"mcpServers":{"other":{"command":"other"}},"hooks":{
        "BeforeTool":[{"matcher":".*","hooks":[]}],
        "AfterTool":[{"matcher":"read_file","hooks":[]}]}});
    let original_bytes = encode(&original).unwrap();
    fs::write(&settings, &original_bytes).unwrap();
    gemini_install(p.path(), false, false).unwrap();
    let first = fs::read(&settings).unwrap();
    gemini_install(p.path(), false, false).unwrap();
    assert_eq!(first, fs::read(&settings).unwrap());
    let value: Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(
        value["hooks"]["BeforeTool"],
        original["hooks"]["BeforeTool"]
    );
    let group = &value["hooks"]["AfterTool"][1];
    assert_eq!(group["hooks"][0]["timeout"], 2000);
    let matcher = regex::Regex::new(group["matcher"].as_str().unwrap()).unwrap();
    for name in ["grep_search", "search_file_content", "glob", "read_file"] {
        assert!(matcher.is_match(name));
    }
    for name in [
        "mcp_other_grep_search",
        "read_file_extra",
        "read_many_files",
        "run_shell_command",
    ] {
        assert!(!matcher.is_match(name));
    }
    let cmd = group["hooks"][0]["command"].as_str().unwrap();
    assert!(cmd.ends_with(" --host gemini") && cmd.contains("'\\''"));
    assert_eq!(fs::read(p.path().join(SETTINGS)).unwrap(), claude);
    assert!(fs::read_dir(&dir)
        .unwrap()
        .any(|f| fs::read(f.unwrap().path()).ok().as_deref() == Some(original_bytes.as_slice())));
    configure(
        Host::Gemini,
        p.path(),
        "http://127.0.0.1:9201",
        false,
        false,
        Path::new("/new/xerj"),
    )
    .unwrap();
    let updated: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    assert_eq!(updated["hooks"]["AfterTool"].as_array().unwrap().len(), 2);
    assert!(updated["hooks"]["AfterTool"][1]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .contains("/new/xerj"));
    gemini_install(p.path(), false, true).unwrap();
    gemini_install(p.path(), false, true).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&settings).unwrap()).unwrap(),
        original
    );
    assert_eq!(fs::read(p.path().join(SETTINGS)).unwrap(), claude);
    assert!(fire(p.path(), "still-enabled", "Grep").is_some());
    assert!(handle_with(
        Host::Gemini,
        p.path(),
        &gemini_event(p.path(), "disabled", "glob"),
        |_| panic!("disabled probe")
    )
    .is_err());
}

#[test]
fn gemini_advisory_quota_and_read_threshold_are_host_and_session_local() {
    let p = project();
    install(p.path(), false, false).unwrap();
    gemini_install(p.path(), false, false).unwrap();
    let fire_gemini = |sid, tool| {
        handle_with(
            Host::Gemini,
            p.path(),
            &gemini_event(p.path(), sid, tool),
            |_| Ok(Some("gemini-repo".into())),
        )
        .unwrap()
    };
    assert!(fire_gemini("same-session", "read_file").is_none());
    assert!(fire_gemini("same-session", "read_file").is_none());
    let value = fire_gemini("same-session", "read_file").unwrap();
    assert_eq!(value.as_object().unwrap().len(), 1);
    assert_eq!(value["hookSpecificOutput"].as_object().unwrap().len(), 2);
    assert_eq!(value["hookSpecificOutput"]["hookEventName"], "AfterTool");
    let hint = value["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(hint.contains("--prefix gemini-repo --url 'http://127.0.0.1:9200'"));
    for _ in 0..9 {
        assert!(fire_gemini("same-session", "grep_search").is_none());
    }
    assert!(fire_gemini("same-session", "glob").is_some());
    assert!(fire(p.path(), "same-session", "Grep").is_some());
    assert!(fire_gemini("other-session", "search_file_content").is_some());
    let e = gemini_event(p.path(), "offline", "grep_search");
    assert!(
        handle_with(Host::Gemini, p.path(), &e, |_| anyhow::bail!("offline"))
            .unwrap()
            .is_none()
    );
    assert!(fire_gemini("offline", "grep_search").is_some());
    let dir = p.path().join(Host::Gemini.directory());
    let counters = fs::read_to_string(dir.join("counters.json")).unwrap();
    for private in ["PRIVATE_INPUT", "PRIVATE_RESULT", "same-session"] {
        assert!(!counters.contains(private));
    }
    let before = counters.into_bytes();
    for (field, v) in [
        ("tool_name", json!("Grep")),
        ("tool_name", json!("mcp_other_grep_search")),
        ("hook_event_name", json!("BeforeTool")),
        ("hook_event_name", json!("PreToolUse")),
        ("cwd", json!("/")),
    ] {
        let mut bad: Value = serde_json::from_slice(&e).unwrap();
        bad[field] = v;
        assert!(
            handle_with(Host::Gemini, p.path(), &encode(&bad).unwrap(), |_| panic!(
                "wrong event probe"
            ))
            .is_err()
        );
        assert_eq!(fs::read(dir.join("counters.json")).unwrap(), before);
    }
    let lease = lock(&dir.join("state.lock")).unwrap();
    assert!(handle_with(Host::Gemini, p.path(), &e, |_| panic!("busy probe")).is_err());
    drop(lease);
    fs::write(dir.join("counters.json"), b"{bad").unwrap();
    assert!(handle_with(Host::Gemini, p.path(), &e, |_| panic!("corrupt probe")).is_err());
}

#[test]
fn gemini_refusals_preserve_settings_and_failed_publication_is_recoverable() {
    for bad in [
        json!([]),
        json!({"hooks":false}),
        json!({"hooks":{"AfterTool":false}}),
        json!({"hooksConfig":{"enabled":false}}),
    ] {
        let p = project();
        fs::create_dir(p.path().join(".gemini")).unwrap();
        let settings = p.path().join(Host::Gemini.settings());
        let bytes = encode(&bad).unwrap();
        fs::write(&settings, &bytes).unwrap();
        assert!(gemini_install(p.path(), false, false).is_err());
        assert_eq!(fs::read(settings).unwrap(), bytes);
        assert!(!p.path().join(Host::Gemini.directory()).exists());
    }
    let p = project();
    gemini_install(p.path(), false, false).unwrap();
    let settings = p.path().join(Host::Gemini.settings());
    let config_path = p.path().join(Host::Gemini.directory()).join("config.json");
    let config = fs::read(&config_path).unwrap();
    let first = fs::read(&settings).unwrap();
    let error = configure_with(
        Host::Gemini,
        p.path(),
        "http://127.0.0.1:9200",
        (false, true),
        Path::new("/bin/xerj"),
        Modes::HINT,
        |_, _| anyhow::bail!("injected failure"),
    )
    .unwrap_err();
    assert!(error.to_string().contains("injected failure"));
    assert_eq!(fs::read(&config_path).unwrap(), config);
    assert_eq!(fs::read(&settings).unwrap(), first);
    for duplicate in [false, true] {
        let mut changed: Value = serde_json::from_slice(&first).unwrap();
        if duplicate {
            let g = changed["hooks"]["AfterTool"][0].clone();
            changed["hooks"]["AfterTool"]
                .as_array_mut()
                .unwrap()
                .push(g);
        } else {
            changed["hooks"]["AfterTool"][0]["matcher"] = json!(".*");
        }
        let changed = encode(&changed).unwrap();
        fs::write(&settings, &changed).unwrap();
        assert!(gemini_install(p.path(), false, true).is_err());
        assert_eq!(fs::read(&settings).unwrap(), changed);
        assert_eq!(fs::read(&config_path).unwrap(), config);
    }
    fs::write(&settings, first).unwrap();
    gemini_install(p.path(), false, true).unwrap();
}

// --- the default since rc.106: prefetch + compact + shell guard -------------
fn install_default(p: &Path, remove: bool) -> Result<Vec<String>> {
    configure_hooks(
        Host::Claude,
        p,
        "http://127.0.0.1:9200",
        (false, remove),
        Path::new("/opt/xerj"),
        Modes::parse(Host::Claude, None, true).unwrap(),
    )
}
fn settings_of(p: &Path) -> Value {
    serde_json::from_slice(&fs::read(p.join(SETTINGS)).unwrap()).unwrap()
}
fn matchers(s: &Value, event: &str) -> Vec<Value> {
    s["hooks"][event]
        .as_array()
        .map(|a| a.iter().map(|g| g["matcher"].clone()).collect())
        .unwrap_or_default()
}

#[test]
fn modes_parse_like_the_npm_installer() {
    let d = Modes::parse(Host::Claude, None, true).unwrap();
    assert_eq!(
        (d.prefetch, d.compact, d.rewrite, d.hint, d.guard),
        (true, false, true, false, true)
    );
    assert_eq!(d.mode(), "prefetch,rewrite");
    assert_eq!(
        Modes::parse(Host::Claude, Some("compact,prefetch"), true)
            .unwrap()
            .mode(),
        "prefetch,compact"
    );
    assert_eq!(
        Modes::parse(Host::Claude, Some("hint"), false).unwrap(),
        Modes::HINT
    );
    assert!(
        Modes::parse(Host::Claude, Some("compact"), true)
            .unwrap()
            .compact
    );
    // Gemini: the advisory hint only, and no Bash guard.
    assert_eq!(Modes::parse(Host::Gemini, None, true).unwrap(), Modes::HINT);
    for bad in ["hint,compact", "redirect", ""] {
        assert!(
            Modes::parse(Host::Claude, Some(bad), true).is_err(),
            "{bad}"
        );
    }
    assert!(Modes::parse(Host::Gemini, Some("prefetch"), true).is_err());
}

#[test]
fn default_install_owns_three_groups_and_upgrades_or_removes_cleanly() {
    let p = project();
    fs::create_dir(p.path().join(".claude")).unwrap();
    let foreign = json!({"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"audit"}]}]}});
    fs::write(p.path().join(SETTINGS), encode(&foreign).unwrap()).unwrap();
    // An existing #2642 hint (version-1 config) is replaced, not duplicated.
    install(p.path(), false, false).unwrap();
    let lines = install_default(p.path(), false).unwrap();
    assert!(
        lines[0].contains("prefetch (UserPromptSubmit)")
            && lines[0].contains("rewrite (PostToolUse Grep and Bash)")
            && lines[0].contains("shell guard")
    );
    let s = settings_of(p.path());
    assert_eq!(
        matchers(&s, "PreToolUse"),
        vec![json!("Bash"), json!("Bash")]
    );
    assert_eq!(
        s["hooks"]["PreToolUse"][0],
        foreign["hooks"]["PreToolUse"][0]
    );
    assert_eq!(matchers(&s, "PostToolUse"), vec![json!("Grep|Bash")]);
    assert_eq!(s["hooks"]["UserPromptSubmit"].as_array().unwrap().len(), 1);
    assert_eq!(s["hooks"]["UserPromptSubmit"][0]["hooks"][0]["timeout"], 7);
    let cmd = s["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(
        cmd.ends_with(" init hook --project ".to_owned().as_str())
            || cmd.contains(" init hook --project ")
    );
    // No permission decision, redirect or input rewrite anywhere but the guard group.
    assert!(!s.to_string().contains("deny"));
    let config: Config =
        serde_json::from_slice(&fs::read(p.path().join(DIRECTORY).join("config.json")).unwrap())
            .unwrap();
    assert_eq!(
        (config.version, config.mode.as_deref(), config.guard),
        (2, Some("prefetch,rewrite"), true)
    );
    // Idempotent.
    let before = fs::read(p.path().join(SETTINGS)).unwrap();
    install_default(p.path(), false).unwrap();
    assert_eq!(fs::read(p.path().join(SETTINGS)).unwrap(), before);
    // An edited owned group refuses removal without touching settings.
    let mut edited = settings_of(p.path());
    edited["hooks"]["UserPromptSubmit"][0]["matcher"] = json!("x");
    fs::write(p.path().join(SETTINGS), encode(&edited).unwrap()).unwrap();
    assert!(install_default(p.path(), true).is_err());
    fs::write(p.path().join(SETTINGS), &before).unwrap();
    let removed = install_default(p.path(), true).unwrap();
    // A version-2 removal names hooks, not the v1 hint's single event.
    assert_eq!(
        removed[0],
        "disabled Claude Code search hooks (loopback only)"
    );
    assert_eq!(settings_of(p.path()), foreign);
}

/// prefetch,compact + guard: every runtime path enabled.
fn default_project() -> tempfile::TempDir {
    let p = project();
    configure_hooks(
        Host::Claude,
        p.path(),
        "http://127.0.0.1:9200",
        (false, false),
        Path::new("/opt/xerj"),
        Modes::parse(Host::Claude, Some("prefetch,compact"), true).unwrap(),
    )
    .unwrap();
    p
}
fn ev(p: &Path, value: Value) -> Vec<u8> {
    let mut v = value;
    v["cwd"] = json!(p.canonicalize().unwrap());
    v["session_id"] = json!("s");
    serde_json::to_vec(&v).unwrap()
}

#[test]
fn prefetch_runs_the_binary_with_the_prompt_and_budget_and_fails_open() {
    let p = default_project();
    let seen = std::cell::RefCell::new(Vec::new());
    let runner = |args: &[String], cwd: &Path, t: Duration, url: &str| -> Result<String> {
        seen.borrow_mut()
            .push((args.to_vec(), cwd.to_path_buf(), t, url.to_string()));
        Ok(
            "XERJ search (prefix my-repo)\nsrc/a.rs:12\n  12: fn flush() {}\nVerify with Read.\n"
                .into(),
        )
    };
    let e = ev(
        p.path(),
        json!({"hook_event_name":"UserPromptSubmit",
        "prompt":"Rules: be brief.\n\nQUESTION: where is   the WAL flushed?"}),
    );
    let out = handle_full(
        Host::Claude,
        p.path(),
        &e,
        |_| Ok(Some("my-repo".into())),
        &runner,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        out["hookSpecificOutput"]["hookEventName"],
        "UserPromptSubmit"
    );
    assert!(out["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .starts_with("XERJ search"));
    let (args, cwd, t, url) = seen.borrow()[0].clone();
    assert_eq!(
        args,
        [
            "prefetch",
            "--prefix",
            "my-repo",
            "--url",
            "http://127.0.0.1:9200",
            "--budget",
            "9700",
            "--timeout-ms",
            "4000",
            "--",
            "where is the WAL flushed?"
        ]
    );
    assert_eq!(cwd, p.path().canonicalize().unwrap());
    assert_eq!(
        (t, url.as_str()),
        (Duration::from_millis(4700), "http://127.0.0.1:9200")
    );
    // The question is kept for the searches of this session, and only there.
    let dir = p.path().join(Host::Claude.directory());
    let id = session_key(&json!({"session_id":"s"})).unwrap();
    assert_eq!(
        question_in(&dir, &id).as_deref(),
        Some("where is the WAL flushed?")
    );
    assert_eq!(question_in(&dir, "0123456789ab"), None);
    // Unindexed, a failing binary, an empty reply or a one-word prompt: nothing.
    assert!(
        handle_full(Host::Claude, p.path(), &e, |_| Ok(None), &runner)
            .unwrap()
            .is_none()
    );
    let fail = |_: &[String], _: &Path, _: Duration, _: &str| -> Result<String> {
        anyhow::bail!("timeout")
    };
    assert!(handle_full(Host::Claude, p.path(), &e, |_| Ok(Some("r".into())), &fail).is_err());
    let empty =
        |_: &[String], _: &Path, _: Duration, _: &str| -> Result<String> { Ok("\n".into()) };
    assert!(
        handle_full(Host::Claude, p.path(), &e, |_| Ok(Some("r".into())), &empty)
            .unwrap()
            .is_none()
    );
    let short = ev(
        p.path(),
        json!({"hook_event_name":"UserPromptSubmit", "prompt":"hi"}),
    );
    assert!(handle_full(
        Host::Claude,
        p.path(),
        &short,
        |_| panic!("probed"),
        &runner
    )
    .unwrap()
    .is_none());
    // A hint-only install never prefetches.
    let h = project();
    install(h.path(), false, false).unwrap();
    assert!(handle_full(
        Host::Claude,
        h.path(),
        &ev(
            h.path(),
            json!({"hook_event_name":"UserPromptSubmit","prompt":"where is the WAL flushed"})
        ),
        |_| panic!("probed"),
        &runner
    )
    .is_err());
}

#[test]
fn compact_replaces_a_large_grep_result_only_for_a_real_saving() {
    let p = default_project();
    let big = (0..200)
        .map(|i| format!("src/f{i}.rs:1:needle"))
        .collect::<Vec<_>>()
        .join("\n");
    let grep = |content: &str, extra: Value| {
        let mut input = json!({"pattern":"needle","output_mode":"content","-i":true,"glob":"*.rs"});
        for (k, v) in extra.as_object().unwrap() {
            input[k] = v.clone();
        }
        ev(
            p.path(),
            json!({"hook_event_name":"PostToolUse","tool_name":"Grep","tool_input":input,
            "tool_response":{"mode":"content","content":content,"numLines":200,"filenames":[]}}),
        )
    };
    let seen = std::cell::RefCell::new(Vec::new());
    let small = |args: &[String], _: &Path, _: Duration, _: &str| -> Result<String> {
        seen.borrow_mut().push(args.to_vec());
        Ok("src/f1.rs\n1: needle\n(+199 files: xerj rg --all needle)\n".into())
    };
    let out = handle_full(
        Host::Claude,
        p.path(),
        &grep(&big, json!({})),
        |_| Ok(Some("r".into())),
        &small,
    )
    .unwrap()
    .unwrap();
    let o = &out["hookSpecificOutput"];
    assert_eq!(o["hookEventName"], "PostToolUse");
    assert_eq!(
        o["updatedToolOutput"]["content"],
        "src/f1.rs\n1: needle\n(+199 files: xerj rg --all needle)"
    );
    assert_eq!(o["updatedToolOutput"]["numLines"], 3);
    assert!(o.get("permissionDecision").is_none() && o.get("updatedInput").is_none());
    assert_eq!(
        seen.borrow()[0],
        [
            "rg",
            "--budget",
            "8000",
            "--keep-top",
            "3",
            "--code",
            "6000",
            "-i",
            "-g",
            "*.rs",
            "-e",
            "needle"
        ]
    );
    // Counts, paged calls, unindexed roots, and a reply that neither saves nor
    // adds code: untouched.
    assert!(handle_full(
        Host::Claude,
        p.path(),
        &grep("a:1", json!({"output_mode":"count"})),
        |_| panic!("probed"),
        &small
    )
    .unwrap()
    .is_none());
    assert!(handle_full(
        Host::Claude,
        p.path(),
        &grep("a:1:needle", json!({})),
        |_| Ok(Some("r".into())),
        &small
    )
    .unwrap()
    .is_none());
    assert!(handle_full(
        Host::Claude,
        p.path(),
        &grep(&big, json!({"offset":20})),
        |_| panic!("probed"),
        &small
    )
    .unwrap()
    .is_none());
    assert!(handle_full(
        Host::Claude,
        p.path(),
        &grep(&big, json!({})),
        |_| Ok(None),
        &small
    )
    .unwrap()
    .is_none());
    let same = |_: &[String], _: &Path, _: Duration, _: &str| -> Result<String> { Ok(big.clone()) };
    assert!(handle_full(
        Host::Claude,
        p.path(),
        &grep(&big, json!({})),
        |_| Ok(Some("r".into())),
        &same
    )
    .unwrap()
    .is_none());
    assert!(handle_full(
        Host::Claude,
        p.path(),
        &grep(&big, json!({"multiline":true})),
        |_| Ok(Some("r".into())),
        &small
    )
    .unwrap()
    .is_none());
}

#[test]
fn grep_result_of_any_size_gets_the_code_around_its_matches() {
    let p = default_project();
    let root = p.path().canonicalize().unwrap();
    let ask = ev(
        p.path(),
        json!({"hook_event_name":"UserPromptSubmit", "prompt":"how does flush() handle errors?"}),
    );
    let quiet = |_: &[String], _: &Path, _: Duration, _: &str| -> Result<String> { Ok("".into()) };
    let probe = |_: &Config| Ok(Some("r".into()));
    handle_full(Host::Claude, p.path(), &ask, probe, &quiet).unwrap();
    let e = ev(
        p.path(),
        json!({"hook_event_name":"PostToolUse","tool_name":"Grep",
            "tool_input":{"pattern":"flush", "path": root.join("src")},
            "tool_response":{"mode":"files_with_matches","filenames":["src/a.rs"],"numFiles":1}}),
    );
    let seen = std::cell::RefCell::new(Vec::new());
    let with_code = |args: &[String], _: &Path, _: Duration, _: &str| -> Result<String> {
        seen.borrow_mut().push(args.to_vec());
        Ok(format!(
            "src/a.rs\n{}\nok src/a.rs (of 3 lines)\n1: fn flush() {{}}\n",
            crate::evidence::around::MARK
        ))
    };
    let out = handle_full(Host::Claude, p.path(), &e, probe, &with_code)
        .unwrap()
        .unwrap();
    let content = &out["hookSpecificOutput"]["updatedToolOutput"]["content"];
    assert!(content.as_str().unwrap().contains("1: fn flush() {}"));
    // The session's question ranks the code; a path in the folder is relative,
    // as the tool prints it.
    let tail = [
        "--code",
        "6000",
        "--question",
        "how does flush() handle errors?",
        "-l",
        "-e",
        "flush",
        "src",
    ];
    assert_eq!(seen.borrow()[0][5..], tail);
}

#[test]
fn words_are_split_as_the_shell_does_or_not_at_all() {
    let words = |c: &str| shell_words(c).map(|w| w.join("|"));
    for (cmd, want) in [
        (r#"rg -n "a b" 'c d' e\ f"#, "rg|-n|a b|c d|e f"),
        (r#"rg "fn foo\(" x"#, r"rg|fn foo\(|x"),
        (r#"rg "end$" x"#, "rg|end$|x"),
        (r#"rg 'a$b|c*' ''"#, "rg|a$b|c*|"),
        (r#"rg "\$HOME" x"#, "rg|$HOME|x"),
    ] {
        assert_eq!(words(cmd).as_deref(), Some(want), "{cmd}");
    }
    for cmd in [
        "rg x *.rs",
        "rg x src/{a,b}",
        "rg x ~/y",
        "rg $PAT src",
        r#"rg "$PAT" src"#,
        "rg x > out",
        "rg 'open",
        "rg x # y",
    ] {
        assert_eq!(words(cmd), None, "{cmd}");
    }
}

#[test]
fn only_a_command_that_is_nothing_but_searches_runs_again() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    fs::create_dir(root.join("src")).unwrap();
    let of = |c: &str| {
        searches_of(c, &root).map(|all| {
            all.into_iter()
                .map(|(args, at)| (args.join(" "), at))
                .collect::<Vec<_>>()
        })
    };
    let at = |args: &str, dir: &Path| (args.to_string(), dir.to_path_buf());
    let src = root.join("src");
    assert_eq!(
        of("rg -n 'a b' src 2>/dev/null | head -20"),
        Some(vec![at("rg --code 6000 --lines 20 -n a b src", &root)])
    );
    assert_eq!(
        of("cd src && grep -rn x . ; rg y"),
        Some(vec![
            at("grep --code 3000 -rn x .", &src),
            at("rg --code 3000 y", &src)
        ])
    );
    for other in [
        "ls && rg x",
        "rg x | wc -l",
        "rm -rf src; rg x",
        "cd nowhere && rg x",
        "cd src",
        "A=1 rg x",
        "rg x $(pwd)",
        "rg a; rg b; rg c; rg d",
    ] {
        assert_eq!(of(other), None, "{other}");
    }
}

#[test]
fn antigravity_events_become_the_page_and_the_code() {
    let p = project();
    let modes = Modes::parse(Host::Claude, Some("prefetch,rewrite"), true).unwrap();
    configure_hooks(
        Host::Claude,
        p.path(),
        "http://127.0.0.1:9200",
        (false, false),
        Path::new("/opt/xerj"),
        modes,
    )
    .unwrap();
    let root = p.path().canonicalize().unwrap();
    let base =
        json!({"conversationId":"c1", "cwd":root, "lastUserInput":"how is the WAL flushed?"});
    let with = |more: Value| {
        let mut e = base.clone();
        for (k, v) in more.as_object().unwrap() {
            e[k] = v.clone();
        }
        e
    };
    let seen = std::cell::RefCell::new(Vec::new());
    let ask = |e: Value| -> Value {
        let run = |args: &[String], _: &Path, _: Duration, _: &str| -> Result<String> {
            seen.borrow_mut().push(args.to_vec());
            Ok(format!("{} found it\n", args[0]))
        };
        let probe = |_: &Config| Ok(Some("r".to_string()));
        let out = agy::event(&e).and_then(|e| {
            let input = serde_json::to_vec(&e).unwrap();
            handle_full(Host::Claude, p.path(), &input, probe, &run).unwrap()
        });
        agy::answer(out.as_ref())
    };
    assert_eq!(
        ask(with(
            json!({"hookEventName":"PreInvocation", "invocationNum":0})
        )),
        json!({"injectSteps":[{"systemMessage":{"systemMessage":"prefetch found it"}}]})
    );
    // Later model calls of the same turn have no new request.
    let later = with(json!({"hookEventName":"PreInvocation", "invocationNum":1}));
    assert_eq!(ask(later), json!({}));
    let ran = |name: &str, command: &str| {
        with(json!({"hookEventName":"PostToolUse",
            "toolCall":{"name":name, "args":{"CommandLine":command, "Cwd":root}}}))
    };
    assert_eq!(
        ask(ran("run_command", "rg -n flush .")),
        json!({"overwriteResult":"Command exited with code 0.\n\nCommand output:\nrg found it\n"})
    );
    let last = seen.borrow().last().unwrap().join(" ");
    assert_eq!(
        last,
        "rg --question how is the WAL flushed? --code 6000 -n flush ."
    );
    assert_eq!(ask(ran("run_command", "cargo test")), json!({}));
    assert_eq!(ask(ran("read_file", "rg -n flush .")), json!({}));
}

#[test]
fn questions_are_bounded_and_the_last_one_of_a_session_counts() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().canonicalize().unwrap().join("hints");
    let of = |n: usize| json!({"session_id": format!("s{n}")});
    for n in 0..MAX_QUESTIONS + 3 {
        remember_question(&dir, &of(n), &format!("question {n}")).unwrap();
    }
    remember_question(&dir, &of(9), "a later question").unwrap();
    let get = |n: usize| question_in(&dir, &session_key(&of(n)).unwrap());
    assert_eq!(questions(&dir).sessions.len(), MAX_QUESTIONS);
    assert_eq!(get(0), None);
    assert_eq!(get(9).as_deref(), Some("a later question"));
    let newest = format!("question {}", MAX_QUESTIONS + 2);
    assert_eq!(get(MAX_QUESTIONS + 2), Some(newest));
    assert!(remember_question(&dir, &json!({"session_id":""}), "x").is_err());
}

#[test]
fn shell_guard_rewrites_or_denies_bash_and_needs_no_node() {
    let p = default_project();
    let bash = |command: &str| {
        ev(
            p.path(),
            json!({"hook_event_name":"PreToolUse","tool_name":"Bash",
            "tool_input":{"command":command,"description":"wait"}}),
        )
    };
    let no_probe = |_: &Config| -> Result<Option<String>> { panic!("the guard must not probe") };
    let out = handle_with(
        Host::Claude,
        p.path(),
        &bash(r#"while pgrep -f "run.sh --agent x" >/dev/null; do sleep 30; done"#),
        no_probe,
    )
    .unwrap()
    .unwrap();
    let o = &out["hookSpecificOutput"];
    assert_eq!(
        o["updatedInput"]["command"],
        r#"while pgrep -f "[r]un.sh --agent x" >/dev/null; do sleep 30; done"#
    );
    assert_eq!(o["updatedInput"]["description"], "wait");
    assert!(o.get("permissionDecision").is_none());
    let deny = handle_with(
        Host::Claude,
        p.path(),
        &bash(r#"while pgrep -f "make all" >/dev/null; do sleep 1; done; make all"#),
        no_probe,
    )
    .unwrap()
    .unwrap();
    assert_eq!(deny["hookSpecificOutput"]["permissionDecision"], "deny");
    assert!(handle_with(
        Host::Claude,
        p.path(),
        &bash("pgrep -af foo | wc -l"),
        no_probe
    )
    .unwrap()
    .is_none());
    // --no-shell-guard with --mode prefetch: Bash is not this hook's business.
    let off = project();
    configure_hooks(
        Host::Claude,
        off.path(),
        "http://127.0.0.1:9200",
        (false, false),
        Path::new("/opt/xerj"),
        Modes::parse(Host::Claude, Some("prefetch"), false).unwrap(),
    )
    .unwrap();
    assert!(matchers(&settings_of(off.path()), "PreToolUse").is_empty());
    let e = ev(
        off.path(),
        json!({"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"while pgrep -f \"x y\"; do sleep 1; done"}}),
    );
    assert!(handle_with(Host::Claude, off.path(), &e, no_probe).is_err());
    // --no-shell-guard with default (prefetch,rewrite): guard stays off (pgrep is untouched).
    let off_rw = project();
    configure_hooks(
        Host::Claude,
        off_rw.path(),
        "http://127.0.0.1:9200",
        (false, false),
        Path::new("/opt/xerj"),
        Modes::parse(Host::Claude, None, false).unwrap(),
    )
    .unwrap();
    let e_rw = ev(
        off_rw.path(),
        json!({"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"while pgrep -f \"x y\"; do sleep 1; done"}}),
    );
    assert!(settings_of(off_rw.path())["hooks"]
        .get("PreToolUse")
        .is_none());
    assert!(handle_with(Host::Claude, off_rw.path(), &e_rw, no_probe).is_err());
}

fn bash_event(p: &Path, sid: &str, command: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({"hook_event_name":"PreToolUse","cwd":p.canonicalize().unwrap(), "session_id":sid,"tool_name":"Bash","tool_input":{"command":command}})).unwrap()
}
/// Claude Code builds without a Grep tool search through Bash. The matcher
/// used to be `Grep|Glob|Read`, so the hint never fired there (0 hints in a
/// 3-run field check, 2026-12-08).
#[test]
fn bash_search_commands_are_recognised_by_their_command_word() {
    for yes in [
        "rg -n 'fn main' src",
        "grep -rn \"a|b\" .",
        "cd engine && grep -rn foo crates",
        "find . -name '*.rs' | head",
        "find . -name '*.rs' -exec grep -l foo {} +",
        "fd -e rs config",
        "git grep -n needle",
        "git --no-pager grep needle",
        "LC_ALL=C /usr/bin/rg needle",
        "ls; ag needle",
        "echo $(rg -l needle)",
        "ack needle\nls",
    ] {
        assert!(bash_searches(yes), "{yes}");
    }
    for no in [
        "",
        "cargo test 2>&1 | grep FAILED",
        "cat a.txt | grep -c x || true",
        "git status",
        "git log --grep fix",
        "ls -la",
        "xerj search \"grep\"",
        "echo 'rg; grep; find'",
        "sed -n 1,20p src/find.rs",
        "cargo build && ./target/release/app | rg warn",
    ] {
        assert!(!bash_searches(no), "{no}");
    }
}
#[test]
fn bash_matcher_hints_on_a_search_and_ignores_every_other_command() {
    let p = project();
    install(p.path(), false, false).unwrap();
    let settings: Value =
        serde_json::from_slice(&fs::read(p.path().join(SETTINGS)).unwrap()).unwrap();
    assert_eq!(
        settings["hooks"]["PreToolUse"][0]["matcher"],
        "Grep|Glob|Read|Bash"
    );
    let dir = p.path().join(DIRECTORY);
    for other in ["cargo build", "git status", "cargo test | grep ok"] {
        assert!(handle_with(
            Host::Claude,
            p.path(),
            &bash_event(p.path(), "s", other),
            |_| panic!("probe on a non-search command")
        )
        .is_err());
    }
    assert!(
        !dir.join("counters.json").exists(),
        "a non-search Bash call must leave before any state is written"
    );
    let output = handle_with(
        Host::Claude,
        p.path(),
        &bash_event(p.path(), "s", "rg -n 'secret pattern' src"),
        |_| Ok(Some("my-repo".into())),
    )
    .unwrap()
    .unwrap();
    let specific = output["hookSpecificOutput"].as_object().unwrap();
    assert_eq!(specific.len(), 2, "context only: no decision, no rewrite");
    let hint = specific["additionalContext"].as_str().unwrap();
    assert_eq!(hint.lines().count(), 1, "{hint}");
    assert!(hint.contains("xerj search --prefix my-repo"), "{hint}");
    assert!(hint.contains("grep is right for an exact string"), "{hint}");
    let counters = fs::read_to_string(dir.join("counters.json")).unwrap();
    assert!(!counters.contains("secret pattern"));
    for _ in 0..9 {
        assert!(handle_with(
            Host::Claude,
            p.path(),
            &bash_event(p.path(), "s", "grep -rn x ."),
            |_| Ok(Some("my-repo".into()))
        )
        .unwrap()
        .is_none());
    }
    // Gemini has no Bash matcher: its shell tool is not matched at all.
    let mut gemini: Value = serde_json::from_slice(&bash_event(p.path(), "s", "rg x")).unwrap();
    gemini["hook_event_name"] = json!("AfterTool");
    assert!(handle_with(
        Host::Gemini,
        p.path(),
        &serde_json::to_vec(&gemini).unwrap(),
        |_| panic!("gemini probe")
    )
    .is_err());
}

#[test]
fn rewrite_bash_rewrites_plain_rg_grep_chains_and_head_pipes() {
    let x = "/opt/x/xerj";
    assert_eq!(
        rewrite_bash(r#"rg -n "foo bar" engine"#, x, None).as_deref(),
        Some(r#"/opt/x/xerj rg -n "foo bar" engine"#)
    );
    assert_eq!(
        rewrite_bash("grep -rn foo . | head -20", x, None).as_deref(),
        Some("/opt/x/xerj grep -rn foo . | head -20")
    );
    assert_eq!(
        rewrite_bash("cd engine && rg -c x; rg -l y src", x, None).as_deref(),
        Some("cd engine && /opt/x/xerj rg -c x; /opt/x/xerj rg -l y src")
    );
    assert_eq!(
        rewrite_bash(r#"egrep -rn "a|b" src"#, x, None).as_deref(),
        Some(r#"/opt/x/xerj grep -E -rn "a|b" src"#)
    );
    assert_eq!(
        rewrite_bash("fgrep -rn needle src", x, None).as_deref(),
        Some("/opt/x/xerj grep -F -rn needle src")
    );
    assert_eq!(
        rewrite_bash("LC_ALL=C grep -rn foo src", x, None).as_deref(),
        Some("LC_ALL=C /opt/x/xerj grep -rn foo src")
    );
    assert_eq!(
        rewrite_bash("rg -n 'a|b' src 2>/dev/null | head", x, None).as_deref(),
        Some("/opt/x/xerj rg -n 'a|b' src 2>/dev/null | head")
    );
    // Quoted operators and redirect characters stay inside the pattern.
    assert_eq!(
        rewrite_bash(r#"rg "x && y | z > w" src"#, x, None).as_deref(),
        Some(r#"/opt/x/xerj rg "x && y | z > w" src"#)
    );
    // In a session, code is added: `| head -N` becomes --lines N so that it
    // does not cut the code, and the bytes are divided over the searches.
    let id = Some("0123456789ab");
    assert_eq!(
        rewrite_bash("grep -rn foo . | head -20", x, id).as_deref(),
        Some("/opt/x/xerj grep --code 6000 --session 0123456789ab --lines 20 -rn foo .")
    );
    assert_eq!(
        rewrite_bash("cd a && rg x; rg y | head -n 5 | head -3", x, id).as_deref(),
        Some(
            "cd a && /opt/x/xerj rg --code 3000 --session 0123456789ab x; \
             /opt/x/xerj rg y | head -n 5 | head -3"
        )
    );
    // Binary paths with spaces are single-quoted cleanly.
    assert_eq!(
        rewrite_bash("rg foo src", "/my dir/xerj", None).as_deref(),
        Some("'/my dir/xerj' rg foo src")
    );
}

#[test]
fn rewrite_bash_leaves_unsupported_commands_and_redirects_alone() {
    let x = "/opt/x/xerj";
    for cmd in [
        "",
        "   ",
        "ls -la",
        "rg foo | wc -l",
        "rg foo | sort",
        "cat f | grep x",
        "rg --files",
        "rg --json foo",
        "rg --type-list",
        "rg --passthru foo src",
        "rg --replace bar foo src",
        "echo $(rg foo)",
        "rg foo `pwd`",
        "rg -P \"(?<=a)b\"",
        "rg -U \"a\\nb\"",
        "grep -f pats.txt src",
        "rg \"unbalanced",
        "rg foo || echo none",
        "sed -n 1,5p f",
        "/opt/x/xerj rg foo",
        "xerj rg foo",
        "xerj grep foo",
        "rg foo > out.txt",
        "rg foo >> out.txt",
        "grep foo < in.txt",
        "rg foo <<EOF\nbar\nEOF",
        "rg foo\nls",
    ] {
        assert_eq!(rewrite_bash(cmd, x, None), None, "must not rewrite: {cmd}");
    }
}

#[test]
fn modes_parse_supports_rewrite_and_memory_combinations() {
    let rw = Modes::parse(Host::Claude, Some("prefetch,rewrite"), true).unwrap();
    assert_eq!(rw.mode(), "prefetch,rewrite");
    assert!(rw.prefetch && rw.rewrite && rw.guard && !rw.compact && !rw.memory);

    let all = Modes::parse(Host::Claude, Some("memory,rewrite,compact,prefetch"), false).unwrap();
    assert_eq!(all.mode(), "prefetch,compact,rewrite,memory");
    assert!(!all.guard);

    let mem = Modes::parse(Host::Claude, Some("memory"), true).unwrap();
    assert_eq!(mem.mode(), "memory");

    for bad in ["hint,rewrite", "hint,memory", "rewrite,hint", "unknown", ""] {
        assert!(
            Modes::parse(Host::Claude, Some(bad), true).is_err(),
            "{bad}"
        );
    }
    assert!(Modes::parse(Host::Gemini, Some("rewrite"), false).is_err());
    assert!(Modes::parse(Host::Gemini, Some("memory"), false).is_err());
}

#[test]
fn rewrite_mode_replaces_grep_and_bash_results_and_works_in_subdirectories() {
    let p = project();
    let sub = p.path().join("src/nested");
    fs::create_dir_all(&sub).unwrap();
    let modes = Modes::parse(Host::Claude, Some("prefetch,rewrite,memory"), true).unwrap();
    let lines = configure_hooks(
        Host::Claude,
        p.path(),
        "http://127.0.0.1:9200",
        (false, false),
        Path::new("/usr/local/bin/xerj"),
        modes,
    )
    .unwrap();
    assert!(lines[0].contains("rewrite"), "{lines:?}");
    assert!(lines[0].contains("memory"), "{lines:?}");

    let s = settings_of(p.path());
    assert_eq!(matchers(&s, "PreToolUse"), vec![json!("Bash")]);
    assert_eq!(
        matchers(&s, "PostToolUse"),
        vec![json!("Grep|Bash"), json!("Write|Edit|MultiEdit")]
    );
    assert_eq!(s["hooks"]["UserPromptSubmit"].as_array().unwrap().len(), 1);

    // 1. A Bash search runs as written; its result comes back from `xerj rg`.
    let bash = |event: &str| {
        serde_json::to_vec(&json!({
            "hook_event_name": event,
            "cwd": sub.canonicalize().unwrap(),
            "session_id": "s1",
            "tool_name": "Bash",
            "tool_input": {"command": "rg -n needle_fn src", "description": "search"},
            "tool_response": {"stdout": "src/a.rs:1:needle_fn", "stderr": "", "interrupted": false}
        }))
        .unwrap()
    };
    let before = handle_full(
        Host::Claude,
        p.path(),
        &bash("PreToolUse"),
        |_| panic!("nothing to look up before the command"),
        &|_, _, _, _| panic!("nothing to run before the command"),
    );
    assert_eq!(before.unwrap(), None);
    let after = |found: &str| {
        let run = |args: &[String], cwd: &Path, _: Duration, _: &str| -> Result<String> {
            assert_eq!(args, ["rg", "--code", "6000", "-n", "needle_fn", "src"]);
            assert_eq!(cwd, sub.canonicalize().unwrap());
            Ok(found.to_string())
        };
        let probe = |_: &Config| Ok(Some("my-repo".to_string()));
        handle_full(Host::Claude, p.path(), &bash("PostToolUse"), probe, &run).unwrap()
    };
    assert_eq!(
        after("src/a.rs\n 1: needle_fn\n").unwrap()["hookSpecificOutput"]["updatedToolOutput"],
        json!({"stdout": "src/a.rs\n 1: needle_fn", "stderr": "", "interrupted": false, "isImage": false})
    );
    assert_eq!(after("\n"), None, "nothing found: the result stays");

    // Hooks of an rc.107 init have no PostToolUse for Bash: they still rewrite.
    let config = p.path().join(DIRECTORY).join("config.json");
    let now = fs::read_to_string(&config).unwrap();
    fs::write(&config, now.replace("Grep|Bash", "Grep")).unwrap();
    let bash_sub = bash("PreToolUse");
    let out = handle_full(
        Host::Claude,
        p.path(),
        &bash_sub,
        |_| Ok(Some("my-repo".into())),
        &|_, _, _, _| panic!("rewrite does not spawn binary"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        out["hookSpecificOutput"]["hookEventName"],
        json!("PreToolUse")
    );
    assert_eq!(
        out["hookSpecificOutput"]["updatedInput"]["command"],
        json!(format!(
            "/opt/x/xerj rg --code 6000 --session {} -n needle_fn src",
            &digest(b"s1")[..12]
        ))
    );
    assert_eq!(
        out["hookSpecificOutput"]["updatedInput"]["description"],
        json!("search")
    );

    // Non-search Bash commands fail open before probing the node.
    let non_search = serde_json::to_vec(&json!({
        "hook_event_name": "PreToolUse",
        "cwd": sub.canonicalize().unwrap(),
        "session_id": "s1",
        "tool_name": "Bash",
        "tool_input": {"command": "cargo test -p xerj-autoindex"}
    }))
    .unwrap();
    assert_eq!(
        handle_full(
            Host::Claude,
            p.path(),
            &non_search,
            |_| panic!("must not probe on non-search bash"),
            &|_, _, _, _| panic!("must not spawn"),
        )
        .unwrap(),
        None
    );

    // Unindexed project fails open on rewrite.
    assert_eq!(
        handle_full(
            Host::Claude,
            p.path(),
            &bash_sub,
            |_| Ok(None),
            &|_, _, _, _| panic!("must not spawn"),
        )
        .unwrap(),
        None
    );

    // Unrelated cwd is rejected even with subdir support enabled.
    let outside = serde_json::to_vec(&json!({
        "hook_event_name": "PreToolUse",
        "cwd": "/",
        "session_id": "s1",
        "tool_name": "Bash",
        "tool_input": {"command": "rg -n needle_fn src"}
    }))
    .unwrap();
    assert!(handle_full(
        Host::Claude,
        p.path(),
        &outside,
        |_| panic!("must not probe outside project"),
        &|_, _, _, _| panic!("must not spawn"),
    )
    .is_err());

    // Restore the rc.108 config before continuing to PostToolUse and removal.
    fs::write(&config, &now).unwrap();

    // 2. PostToolUse Grep under `--mode rewrite` runs the compact renderer, even from a subdir.
    let big_content = "src/a.rs:1: matching line for needle_fn\n".repeat(120);
    let grep_sub = serde_json::to_vec(&json!({
        "hook_event_name": "PostToolUse",
        "cwd": sub.canonicalize().unwrap(),
        "session_id": "s1",
        "tool_name": "Grep",
        "tool_input": {"pattern": "needle_fn", "output_mode": "content"},
        "tool_response": {"mode": "content", "content": big_content, "numLines": 120, "filenames": []}
    }))
    .unwrap();
    let seen_cwd = std::cell::RefCell::new(None::<PathBuf>);
    let compact_out = handle_full(
        Host::Claude,
        p.path(),
        &grep_sub,
        |_| Ok(Some("my-repo".into())),
        &|args, cwd, _, _| {
            assert_eq!(args[0], "rg");
            assert!(args.windows(2).any(|w| w == ["--keep-top", "3"]));
            *seen_cwd.borrow_mut() = Some(cwd.to_path_buf());
            Ok("src/a.rs\n  1: matching line for needle_fn\n".into())
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        compact_out["hookSpecificOutput"]["hookEventName"],
        json!("PostToolUse")
    );
    assert!(
        compact_out["hookSpecificOutput"]["updatedToolOutput"]["content"]
            .as_str()
            .unwrap()
            .contains("src/a.rs")
    );
    assert_eq!(seen_cwd.into_inner().unwrap(), sub.canonicalize().unwrap());

    // Paged Grep (offset > 0) is skipped.
    let paged = serde_json::to_vec(&json!({
        "hook_event_name": "PostToolUse",
        "cwd": sub.canonicalize().unwrap(),
        "session_id": "s1",
        "tool_name": "Grep",
        "tool_input": {"pattern": "needle_fn", "output_mode": "content", "offset": 10},
        "tool_response": {"mode": "content", "content": big_content, "numLines": 120, "filenames": []}
    }))
    .unwrap();
    assert_eq!(
        handle_full(
            Host::Claude,
            p.path(),
            &paged,
            |_| panic!("must not probe paged grep"),
            &|_, _, _, _| panic!("must not spawn paged grep"),
        )
        .unwrap(),
        None
    );

    // Removal cleans up every group installed by prefetch,rewrite,memory.
    configure_hooks(
        Host::Claude,
        p.path(),
        "http://127.0.0.1:9200",
        (false, true),
        Path::new("/usr/local/bin/xerj"),
        modes,
    )
    .unwrap();
    assert!(settings_of(p.path()).get("hooks").is_none());
}
