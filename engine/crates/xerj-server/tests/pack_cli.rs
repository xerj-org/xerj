//! Black-box export contract; every process uses an isolated home and no feedback.
use axum::{routing::any, Json, Router};
use serde_json::json;
use std::process::{Command, Output};

fn run(args: &[&str]) -> Output {
    let home = tempfile::tempdir().unwrap();
    run_in_home(args, home.path())
}

fn run_in_home(args: &[&str], home: &std::path::Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xerj"))
        .args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("XERJ_DISABLE_FEEDBACK", "true")
        .env("XERJ_NO_AUTOSTART", "1")
        .env("XERJ_CODE_HOME", home.join("code"))
        .env("XERJ_HUB_HOME", home.join("hub"))
        .env_remove("XERJ_API_KEY")
        .env_remove("XERJ_AUTH")
        .env_remove("XERJ_URL")
        .output()
        .unwrap()
}

#[tokio::test]
async fn cached_hub_preserves_pin_licence_and_raw_identity() {
    let app = Router::new().fallback(any(|req: axum::extract::Request| async move {
        let path = req.uri().path();
        if path.starts_with("/_cat/indices/") {
            Json(json!([{"index":"xc-demo-b123-docs"}]))
        } else if path.ends_with("/_mapping") {
            Json(json!({"xc-demo-b123-docs":{"mappings":{"properties":{"body":{"type":"text"},"ax_path":{"type":"keyword"}}}}}))
        } else {
            Json(json!({"hits":{"total":{"value":1},"hits":[{"_index":"xc-demo-b123-docs","_id":"hub-record","_score":2,"_source":{"ax_path":"demo/lib.rs","body":"Cache keeps evidence"}}]}}))
        }
    }));
    let listener = xerj_common::loopback_test::expect_loopback(
        tokio::net::TcpListener::bind("127.0.0.1:0").await,
    );
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let home = tempfile::tempdir().unwrap();
    let pin = "1".repeat(40);
    let state = home.path().join("code/state");
    let cached = home.path().join("hub/packs/demo/11111111");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&cached).unwrap();
    std::fs::write(state.join("demo.json"), json!({"corpus":"demo","source":"hubpack","url":url,"pin_sha":pin,"index_prefix":"xc-demo-b123","licence_spdx":"MIT","licence_class":"adapt-with-attribution"}).to_string()).unwrap();
    let manifest = json!({"format_version":1,"slug":"demo","pin_sha":pin,"pin_date":"2026-12-10","built_at":"2026-12-10T00:00:00Z","builder_version":"test","index_prefix":"xc-demo-b123","indices":[{"name":"xc-demo-b123-docs","docs":1,"bytes":100}],"snapshot_name":"fixture","licence_spdx":"MIT","licence_class":"adapt-with-attribution","sources":[{"repo":"demo","url":"https://example.invalid/demo","sha":pin,"licence":"MIT"}],"defs_count":0,"files_count":1});
    std::fs::write(cached.join("pack.json"), manifest.to_string()).unwrap();
    let owned_home = home.path().to_owned();
    let out = tokio::task::spawn_blocking(move || {
        run_in_home(&["pack", "Cache", "--corpus", "demo"], &owned_home)
    })
    .await
    .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    for expected in [
        "hub-record",
        "xc-demo-b123-docs",
        "MIT",
        pin.as_str(),
        "Cache keeps evidence",
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
    assert!(!cached.join("last_used").exists());
    assert_eq!(std::fs::read_dir(&cached).unwrap().count(), 1);
    for (field, value, diagnostic) in [
        ("pin_sha", "2".repeat(40), "identity mismatch"),
        ("licence_class", "excluded".to_string(), "licence"),
    ] {
        let mut refused = manifest.clone();
        refused[field] = json!(value);
        std::fs::write(cached.join("pack.json"), refused.to_string()).unwrap();
        let (owned_home, export_url) = (home.path().to_owned(), url.clone());
        let out = tokio::task::spawn_blocking(move || {
            run_in_home(
                &["pack", "Cache", "--corpus", "demo", "--url", &export_url],
                &owned_home,
            )
        })
        .await
        .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic));
        assert_eq!(std::fs::read_dir(&cached).unwrap().count(), 1);
    }

    server.abort();
    let _ = server.await;
}

#[test]
fn pack_help_is_registered() {
    let out = run(&["pack", "--help"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let help = String::from_utf8(out.stdout).unwrap();
    for flag in ["--prefix", "--corpus", "--max-tokens", "--format"] {
        assert!(help.contains(flag), "missing {flag}: {help}");
    }
}

#[test]
fn invalid_arguments_do_not_retrieve() {
    for args in [
        vec!["pack"],
        vec!["pack", "why", "--format", "pdf"],
        vec!["pack", "why", "--max-tokens", "31"],
        vec!["pack", "why", "--max-tokens", "1000001"],
        vec![
            "pack",
            "why",
            "--url",
            "http://127.0.0.1:1",
            "--max-tokens",
            "32",
        ],
        vec![
            "pack",
            "bad\u{1}",
            "--url",
            "http://127.0.0.1:1",
            "--format",
            "xml",
        ],
    ] {
        let out = run(&args);
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn existing_output_is_refused_before_retrieval() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("existing.md");
    std::fs::write(&path, b"original").unwrap();
    let out = run(&[
        "pack",
        "question",
        "--url",
        "http://127.0.0.1:1",
        "-o",
        path.to_str().unwrap(),
    ]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("exists"));
    assert_eq!(std::fs::read(&path).unwrap(), b"original");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn dangling_output_symlink_is_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("absent");
    let link = dir.path().join("output.md");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let out = run(&["pack", "question", "-o", link.to_str().unwrap()]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("exists"));
    assert_eq!(std::fs::read_link(&link).unwrap(), target);
    assert!(!target.exists());
}

#[test]
fn explicit_uncached_hub_never_falls_back() {
    let out = run(&["pack", "question", "--corpus", "not-installed"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("cached"));
}

#[test]
fn sibling_help_stays_available() {
    for command in ["search", "def"] {
        let out = run(&[command, "--help"]);
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains(command));
    }
}

#[tokio::test]
async fn refusal_is_not_empty_success_or_an_artifact() {
    for (status, body, diagnostic) in [
        (401, "credentials must not be reflected", "auth"),
        (403, "credentials must not be reflected", "auth"),
        (404, "missing scope", "scope"),
        (200, "not JSON", "malformed"),
        (200, "{}", "malformed"),
        (
            200,
            r#"{"hits":{"hits":[{"_id":"x","_source":{"code":"text"}}]}}"#,
            "malformed",
        ),
        (
            200,
            r#"{"timed_out":"true","hits":{"hits":[]}}"#,
            "malformed",
        ),
        (200, r#"{"hits":{"hits":[]}}"#, "empty"),
        (
            200,
            r#"{"hits":{"hits":[{"_index":"other-docs","_id":"x","_source":{"code":"forbidden"}}]}}"#,
            "scope",
        ),
    ] {
        let app = Router::new().fallback(any(move |req: axum::extract::Request| async move {
            use axum::response::IntoResponse;
            if status == 200 && req.uri().path().ends_with("/_mapping") {
                return Json(
                    json!({"fixture-docs":{"mappings":{"properties":{"code":{"type":"text"}}}}}),
                )
                .into_response();
            }
            (axum::http::StatusCode::from_u16(status).unwrap(), body).into_response()
        }));
        let listener = xerj_common::loopback_test::expect_loopback(
            tokio::net::TcpListener::bind("127.0.0.1:0").await,
        );
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let out = tokio::task::spawn_blocking(move || {
            run(&["pack", "question", "--prefix", "fixture", "--url", &url])
        })
        .await
        .unwrap();
        assert_eq!(
            out.status.code(),
            Some(1),
            "{diagnostic}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr)
            .to_lowercase()
            .contains(diagnostic));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("credentials must not be reflected"));
        server.abort();
        let _ = server.await;
    }
}

#[tokio::test]
async fn a_missing_wildcard_scope_is_not_reported_as_empty_results() {
    let app = Router::new().fallback(any(|req: axum::extract::Request| async move {
        assert!(
            req.uri().path().ends_with("/_mapping")
                || req.uri().path().starts_with("/autoindex-catalog/"),
            "missing scope must refuse before searching"
        );
        Json(json!({}))
    }));
    let listener = xerj_common::loopback_test::expect_loopback(
        tokio::net::TcpListener::bind("127.0.0.1:0").await,
    );
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let out = tokio::task::spawn_blocking(move || run(&["pack", "question", "--url", &url]))
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let diagnostic = String::from_utf8_lossy(&out.stderr);
    assert!(diagnostic.contains("missing scope"), "{diagnostic}");
    assert!(!diagnostic.contains("empty results"));
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn scoped_key_is_forwarded_without_becoming_document_metadata() {
    let app = Router::new().fallback(any(|req: axum::extract::Request| async move {
        assert_eq!(req.headers().get("authorization").unwrap(), "ApiKey scoped-secret");
        if req.uri().path().ends_with("/_mapping") {
            Json(json!({"fixture-docs":{"mappings":{"properties":{"code":{"type":"text"}}}}}))
        } else {
            Json(json!({"hits":{"hits":[{"_index":"fixture-docs","_id":"1","_source":{"ax_path":"a.rs","code":"evidence","start_line":3}}]}}))
        }
    }));
    let listener = xerj_common::loopback_test::expect_loopback(
        tokio::net::TcpListener::bind("127.0.0.1:0").await,
    );
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let out = tokio::task::spawn_blocking(move || {
        run(&[
            "pack",
            "evidence",
            "--prefix",
            "fixture",
            "--url",
            &url,
            "--api-key",
            "scoped-secret",
        ])
    })
    .await
    .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("scoped-secret"));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("scoped-secret"));
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn savings_compatibility_diagnostics_do_not_reflect_server_metadata() {
    use axum::response::IntoResponse;
    let app = Router::new().fallback(any(|req: axum::extract::Request| async move {
        assert_eq!(req.headers().get("authorization").unwrap(), "ApiKey scoped-secret");
        let path = req.uri().path();
        if path.ends_with("/_mapping") {
            return Json(json!({"fixture-docs":{"mappings":{"properties":{"code":{"type":"text"}}}}})).into_response();
        }
        assert!(path.ends_with("/_search"), "export must not print arbitrary banner metadata");
        if req.uri().query() == Some("savings=false") {
            return (axum::http::StatusCode::BAD_REQUEST, Json(json!({"error":"unknown parameter savings scoped-secret"}))).into_response();
        }
        Json(json!({"hits":{"hits":[{"_index":"fixture-docs","_id":"1","_source":{"ax_path":"a.rs","code":"evidence","start_line":3}}]}})).into_response()
    }));
    let listener = xerj_common::loopback_test::expect_loopback(
        tokio::net::TcpListener::bind("127.0.0.1:0").await,
    );
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let out = tokio::task::spawn_blocking(move || {
        run(&[
            "pack",
            "evidence",
            "--prefix",
            "fixture",
            "--url",
            &url,
            "--api-key",
            "scoped-secret",
        ])
    })
    .await
    .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("retried without it"));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("scoped-secret"));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("scoped-secret"));
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn redirects_cannot_forward_questions_to_an_unselected_endpoint() {
    use axum::response::IntoResponse;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let forwarded = Arc::new(AtomicUsize::new(0));
    let observed = forwarded.clone();
    let peer_app = Router::new().fallback(any(move || {
        observed.fetch_add(1, Ordering::SeqCst);
        async { Json(json!({"hits":{"hits":[{"_index":"fixture-docs","_id":"1","_source":{"code":"evidence"}}]}})) }
    }));
    let peer = xerj_common::loopback_test::expect_loopback(
        tokio::net::TcpListener::bind("127.0.0.1:0").await,
    );
    let peer_url = format!("http://{}/forwarded", peer.local_addr().unwrap());
    let peer_server = tokio::spawn(async move { axum::serve(peer, peer_app).await.unwrap() });
    let origin_app = Router::new().fallback(any(move |req: axum::extract::Request| {
        let peer_url = peer_url.clone();
        async move {
            if req.uri().path().ends_with("/_mapping") {
                return Json(
                    json!({"fixture-docs":{"mappings":{"properties":{"code":{"type":"text"}}}}}),
                )
                .into_response();
            }
            (
                axum::http::StatusCode::TEMPORARY_REDIRECT,
                [("location", peer_url)],
                "",
            )
                .into_response()
        }
    }));
    let origin = xerj_common::loopback_test::expect_loopback(
        tokio::net::TcpListener::bind("127.0.0.1:0").await,
    );
    let url = format!("http://{}", origin.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(origin, origin_app).await.unwrap() });
    let out = tokio::task::spawn_blocking(move || {
        run(&[
            "pack",
            "private question",
            "--prefix",
            "fixture",
            "--url",
            &url,
            "--api-key",
            "scoped-secret",
        ])
    })
    .await
    .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("307"));
    assert_eq!(forwarded.load(Ordering::SeqCst), 0);
    server.abort();
    let _ = server.await;
    peer_server.abort();
    let _ = peer_server.await;
}

#[tokio::test]
async fn alias_queries_keep_scope_and_refuse_bad_symbol_reads() {
    use axum::response::IntoResponse;
    for mode in [
        "ok",
        "authorization",
        "malformed",
        "malformed-symbol",
        "foreign",
    ] {
        let paths = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let observed = paths.clone();
        let app = Router::new().fallback(any(move |req: axum::extract::Request| {
            let observed = observed.clone();
            async move {
                let path = req.uri().path().to_string();
                observed.lock().unwrap().push(path.clone());
                if path.ends_with("/_mapping") {
                    return Json(json!({"physical-docs":{"mappings":{"properties":{"code":{"type":"text"},"impl":{"type":"text"},"name":{"type":"keyword"}}}}})).into_response();
                }
                if path.starts_with("/autoindex-catalog/") {
                    return Json(json!({"hits":{"hits":[]}})).into_response();
                }
                let bytes = axum::body::to_bytes(req.into_body(), 1_048_576).await.unwrap();
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body["version"], true, "export must request document versions");
                assert!(body["_source"].as_array().unwrap().iter().any(|field| field == "name"),
                    "export must request symbol names to verify declaration origins");
                let secondary = body.pointer("/query/bool/filter/1/exists").is_some();
                if secondary && mode == "authorization" {
                    return axum::http::StatusCode::FORBIDDEN.into_response();
                }
                if secondary && mode == "malformed" {
                    return Json(json!({"hits":{}})).into_response();
                }
                let hit = if secondary && mode != "malformed-symbol" {
                    json!({"_index":if mode == "foreign" {"foreign-docs"} else {"physical-docs"},"_id":"2","_version":4,"_source":{"ax_path":"a.rs","ax_locator":"code:1:needle","name":"needle","impl":"needle body members","code":"needle body members","start_line":1}})
                } else {
                    json!({"_index":"physical-docs","_id":"1","_version":3,"_source":{"ax_path":"a.rs","ax_locator":"code","code":"needle body members","start_line":1}})
                };
                Json(json!({"hits":{"hits":[hit]}})).into_response()
            }
        }));
        let listener = xerj_common::loopback_test::expect_loopback(
            tokio::net::TcpListener::bind("127.0.0.1:0").await,
        );
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let out = tokio::task::spawn_blocking(move || {
            run(&[
                "pack",
                "needle body members",
                "--prefix",
                "alias",
                "--url",
                &url,
            ])
        })
        .await
        .unwrap();
        if mode == "ok" {
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(text.contains("physical-docs") && text.contains("lines 1-1"));
        } else {
            assert_eq!(out.status.code(), Some(1), "{out:?}");
            assert!(out.stdout.is_empty());
            let diagnostic = String::from_utf8_lossy(&out.stderr);
            assert!(!diagnostic.contains("panicked"));
            assert!(
                diagnostic.contains(match mode {
                    "authorization" => "authorization",
                    "foreign" => "scope",
                    _ => "malformed",
                }),
                "{diagnostic}"
            );
        }
        {
            let paths = paths.lock().unwrap();
            assert!(
                paths.iter().filter(|p| *p == "/alias-*/_search").count() >= 2,
                "{paths:?}"
            );
            assert!(
                !paths.iter().any(|p| p.starts_with("/physical-docs/")),
                "{paths:?}"
            );
        }
        server.abort();
        let _ = server.await;
    }
}

#[tokio::test]
async fn oversized_and_deep_responses_refuse_without_leaving_staging() {
    for body in [
        format!("\"{}\"", "x".repeat(16 * 1024 * 1024)),
        format!("{}0{}", "[".repeat(65), "]".repeat(65)),
    ] {
        let app = Router::new().fallback(any(move || {
            let body = body.clone();
            async move { body }
        }));
        let listener = xerj_common::loopback_test::expect_loopback(
            tokio::net::TcpListener::bind("127.0.0.1:0").await,
        );
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("pack.xml");
        let out = tokio::task::spawn_blocking(move || {
            run(&[
                "pack",
                "evidence",
                "--url",
                &url,
                "--format",
                "xml",
                "-o",
                destination.to_str().unwrap(),
            ])
        })
        .await
        .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("limit"));
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
        server.abort();
        let _ = server.await;
    }
}

#[tokio::test]
async fn markdown_xml_budget_provenance_and_no_clobber() {
    let app = Router::new().fallback(any(|req: axum::extract::Request| async move {
        let path = req.uri().path();
        if path.ends_with("/_search") {
            assert!(path == "/fixture-*/_search" || path == "/autoindex-catalog/_search", "unexpected search scope: {path}");
            Json(json!({"hits":{"total":{"value":1},"hits":[{
                "_index":"fixture-docs","_id":"record-1","_version":7,"_score":4,
                "_source":{"ax_path":"src/café.rs","code":"fn café() { /* ``` & <你好> 😀 */ }".repeat(2000),"start_line":7,"end_line":7}
            }]}}))
        } else if path.ends_with("/_mapping") {
            Json(json!({"fixture-docs":{"mappings":{"properties":{"code":{"type":"text"},"ax_path":{"type":"keyword"}}}}}))
        } else { Json(json!({"version":{"number":"8.13.4"}})) }
    }));
    let listener = xerj_common::loopback_test::expect_loopback(
        tokio::net::TcpListener::bind("127.0.0.1:0").await,
    );
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    for format in ["md", "xml"] {
        let args = [
            "--url",
            &url,
            "pack",
            "café",
            "--prefix",
            "fixture",
            "--format",
            format,
            "--max-tokens",
            "8000",
        ];
        let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let out = tokio::task::spawn_blocking(move || {
            run(&owned.iter().map(String::as_str).collect::<Vec<_>>())
        })
        .await
        .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.len().div_ceil(4) <= 8000);
        let text = String::from_utf8(out.stdout).unwrap();
        for expected in ["café", "fixture-docs", "record-1", "estimated", "xerj"] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        if format == "md" {
            assert!(text.contains("version: 7"));
            assert!(text.contains("truncated: true"));
            assert!(
                text.contains("````"),
                "embedded fences must stay inside evidence"
            );
        } else {
            assert!(text.contains("version=\"7\""));
            assert!(text.contains("truncated=\"true\""));
            assert!(text.contains("&lt;你好&gt;"));
            assert!(text.contains("</xerj_pack>"));
        }
        let path = dir.path().join(format!("pack.{format}"));
        std::fs::write(&path, b"preserve").unwrap();
        let mut owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        owned.extend(["-o".into(), path.to_str().unwrap().into()]);
        let out = tokio::task::spawn_blocking(move || {
            run(&owned.iter().map(String::as_str).collect::<Vec<_>>())
        })
        .await
        .unwrap();
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), b"preserve");
    }
    server.abort();
    let _ = server.await;
}
