//! Unit tests (no network) plus a Pinecone run against a mock HTTP server.
//! Live-container tests for Qdrant, Chroma and pgvector are `#[ignore]`d and
//! read their endpoints from env (`XERJ_TEST_QDRANT`, `XERJ_TEST_CHROMA`,
//! `XERJ_TEST_PG`, plus `XERJ_TEST_URL` for the XERJ node).

use super::cli::{self, SourceSpec};
use super::*;

fn args(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_string).collect()
}

#[test]
fn routing_claims_only_vector_sources() {
    assert!(cli::looks_like_vector_source(&args("qdrant://h:6333/c")));
    assert!(cli::looks_like_vector_source(&args(
        "--url http://x chroma://h/c"
    )));
    assert!(cli::looks_like_vector_source(&args("pinecone://idx")));
    assert!(cli::looks_like_vector_source(&args(
        "postgres://u@h/db --pgvector-table items"
    )));
    assert!(!cli::looks_like_vector_source(&args("postgres://u@h/db")));
    assert!(!cli::looks_like_vector_source(&args("./docs")));
    assert!(!cli::looks_like_vector_source(&args("s3://bucket/p")));
}

#[test]
fn source_urls_parse() {
    assert_eq!(
        cli::parse_source("qdrant://localhost/docs", None).unwrap(),
        SourceSpec::Qdrant {
            base: "http://localhost:6333".into(),
            collection: "docs".into()
        }
    );
    assert_eq!(
        cli::parse_source("qdrants://q.example:443/docs", None).unwrap(),
        SourceSpec::Qdrant {
            base: "https://q.example:443".into(),
            collection: "docs".into()
        }
    );
    assert_eq!(
        cli::parse_source("chroma://h:8001/notes?tenant=t&database=d", None).unwrap(),
        SourceSpec::Chroma {
            base: "http://h:8001".into(),
            collection: "notes".into(),
            tenant: "t".into(),
            database: "d".into()
        }
    );
    assert_eq!(
        cli::parse_source("pinecone://prod?namespace=en", None).unwrap(),
        SourceSpec::Pinecone {
            index: "prod".into(),
            namespace: Some("en".into())
        }
    );
    assert!(cli::parse_source("qdrant://h/", None).is_err());
    assert!(cli::parse_source("qdrant://h/c?x=1", None).is_err());
    assert!(cli::parse_source("postgres://h/db", None).is_err());
    assert!(cli::parse_source("chroma://h/c", Some("t".into())).is_err());
}

#[test]
fn flags_that_do_not_apply_are_refused() {
    assert!(cli::parse(args("qdrant://h/c --id-column id")).is_err());
    assert!(cli::parse(args("chroma://h/c --vector-name v")).is_err());
    assert!(cli::parse(args("qdrant://h/c --prefix ax")).is_err());
    assert!(cli::parse(args("qdrant://h/c --dry-run --fresh")).is_err());
    assert!(cli::parse(args("qdrant://h/c --batch 0")).is_err());
    assert!(cli::parse(args("qdrant://h/c --similarity manhattan")).is_err());
    assert!(cli::parse(args("qdrant://h/c --vector-field document")).is_err());
    let c = cli::parse(args("qdrant://h/c --batch=50 --limit 7 --similarity dot"))
        .unwrap()
        .unwrap();
    assert_eq!(
        (c.batch, c.limit, c.similarity),
        (50, Some(7), Some(Similarity::MaxInnerProduct))
    );
}

#[test]
fn credentials_are_redacted_and_index_names_sanitized() {
    assert_eq!(
        cli::redact_url("postgres://u:secret@h:5432/db"),
        "postgres://***@h:5432/db"
    );
    assert_eq!(cli::default_index_name("My Docs.v2"), "vec-my-docs-v2");
}

#[test]
fn distances_map_to_xerj_similarities() {
    assert_eq!(qdrant::distance("Cosine").unwrap(), Similarity::Cosine);
    assert_eq!(
        qdrant::distance("Dot").unwrap(),
        Similarity::MaxInnerProduct
    );
    assert_eq!(qdrant::distance("Euclid").unwrap(), Similarity::L2);
    assert!(qdrant::distance("Manhattan").is_err());
    assert_eq!(chroma::space("ip").unwrap(), Similarity::MaxInnerProduct);
    assert_eq!(pinecone::metric("euclidean").unwrap(), Similarity::L2);
    assert_eq!(
        pgvector::opclass_similarity("vector_ip_ops"),
        Some(Similarity::MaxInnerProduct)
    );
    assert_eq!(pgvector::opclass_similarity("btree_ops"), None);
}

#[test]
fn pgvector_text_and_identifiers() {
    assert_eq!(
        pgvector::parse_vector_text("[1,2.5,-3]").unwrap(),
        vec![1.0, 2.5, -3.0]
    );
    assert!(pgvector::parse_vector_text("[1,x]").is_err());
    assert_eq!(
        pgvector::split_table("items").unwrap(),
        ("public".into(), "items".into())
    );
    assert!(pgvector::split_table("items; drop table x").is_err());
    assert!(pgvector::split_table("a\"b").is_err());
}

#[test]
fn documents_keep_payload_and_never_overwrite_the_vector() {
    let mut payload = Map::new();
    payload.insert("title".into(), json!("x"));
    payload.insert("vector".into(), json!("clash"));
    let p = Point {
        id: "7".into(),
        vector: vec![0.5, 1.0],
        payload,
        document: Some("text".into()),
    };
    let d = point_doc(&p, "vector");
    assert_eq!(d["title"], json!("x"));
    assert_eq!(d["payload_vector"], json!("clash"));
    assert_eq!(d["vector"], json!([0.5, 1.0]));
    assert_eq!(d["document"], json!("text"));
    let body = String::from_utf8(bulk_body("i", &[p], "vector")).unwrap();
    assert_eq!(body.lines().count(), 2);
    assert!(
        body.starts_with(r#"{"index":{"_id":"7","_index":"i"}}"#) || body.contains(r#""_id":"7""#)
    );
}

#[test]
fn perturbation_is_small_and_deterministic() {
    let v = vec![1.0f32; 64];
    let a = perturb(&v, 42);
    assert_eq!(a, perturb(&v, 42));
    assert_ne!(a, v);
    assert!(a.iter().all(|x| (x - 1.0).abs() <= 0.05 + 1e-6));
}

#[test]
fn reservoir_holds_at_most_its_cap() {
    let mut r = Reservoir::new(10);
    for i in 0..1000 {
        r.offer(&Point {
            id: i.to_string(),
            vector: vec![i as f32],
            payload: Map::new(),
            document: None,
        });
    }
    assert_eq!(r.items.len(), 10);
    assert_eq!(r.seen, 1000);
    assert!(
        r.items
            .iter()
            .any(|(id, _)| id.parse::<u32>().unwrap() >= 10),
        "later points must be sampled"
    );
}

#[test]
fn journal_round_trips_and_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = cli::parse(args("qdrant://h/c")).unwrap().unwrap();
    cfg.state_dir = Some(dir.path().to_path_buf());
    let p = journal::path_for(&cfg, "vec-c");
    assert!(journal::load(&p).unwrap().is_none());
    let s = journal::State {
        source: "s".into(),
        index: "vec-c".into(),
        cursor: Some("\"abc\"".into()),
        imported: 9,
    };
    journal::save(&p, &s).unwrap();
    assert_eq!(journal::load(&p).unwrap(), Some(s));
    journal::finish(&p).unwrap();
    assert!(journal::load(&p).unwrap().is_none());
}

// ---- Pinecone against a mock HTTP server --------------------------------

mod pinecone_mock {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    /// A tiny single-threaded HTTP/1.1 server answering the four Pinecone
    /// calls the importer makes, over 250 vectors of 4 dims.
    pub fn serve() -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", l.local_addr().unwrap());
        let host = addr.clone();
        std::thread::spawn(move || {
            let vec_of =
                |i: usize| -> Vec<f32> { vec![i as f32, (i % 7) as f32, 1.0, -(i as f32) / 10.0] };
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                if r.read_line(&mut line).is_err() {
                    continue;
                }
                let target = line.split_whitespace().nth(1).unwrap_or("").to_string();
                let mut len = 0usize;
                let mut key_ok = false;
                loop {
                    let mut h = String::new();
                    r.read_line(&mut h).unwrap();
                    if h == "\r\n" || h.is_empty() {
                        break;
                    }
                    let lower = h.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    if lower.starts_with("api-key: test-key") {
                        key_ok = true;
                    }
                }
                let mut body = vec![0; len];
                r.read_exact(&mut body).unwrap();
                let (path, query) = target.split_once('?').unwrap_or((&target, ""));
                let params: Vec<(String, String)> = query
                    .split('&')
                    .filter(|x| !x.is_empty())
                    .map(|kv| {
                        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                        (k.to_string(), v.to_string())
                    })
                    .collect();
                let resp = if !key_ok {
                    (401, json!({"error": "no key"}))
                } else if path == "/indexes/prod" {
                    (
                        200,
                        json!({"dimension": 4, "metric": "euclidean", "host": host}),
                    )
                } else if path == "/describe_index_stats" {
                    (
                        200,
                        json!({"namespaces": {"en": {"vectorCount": 250}}, "totalVectorCount": 250}),
                    )
                } else if path == "/vectors/list" {
                    let lim: usize = params
                        .iter()
                        .find(|(k, _)| k == "limit")
                        .map(|(_, v)| v.parse().unwrap())
                        .unwrap_or(100);
                    let start: usize = params
                        .iter()
                        .find(|(k, _)| k == "paginationToken")
                        .map(|(_, v)| v.parse().unwrap())
                        .unwrap_or(0);
                    let end = (start + lim).min(250);
                    let ids: Vec<Value> = (start..end)
                        .map(|i| json!({"id": format!("v{i:03}")}))
                        .collect();
                    let mut v = json!({"vectors": ids, "namespace": "en"});
                    if end < 250 {
                        v["pagination"] = json!({"next": end.to_string()});
                    }
                    (200, v)
                } else if path == "/vectors/fetch" {
                    let mut m = serde_json::Map::new();
                    for (k, id) in &params {
                        if k != "ids" {
                            continue;
                        }
                        let i: usize = id[1..].parse().unwrap();
                        m.insert(id.clone(), json!({"id": id, "values": vec_of(i), "metadata": {"n": i, "even": i.is_multiple_of(2)}}));
                    }
                    (200, json!({"vectors": m}))
                } else if path == "/query" {
                    let b: Value = serde_json::from_slice(&body).unwrap();
                    let q = f32s(&b["vector"]).unwrap();
                    let best = (0..250)
                        .min_by(|&a, &c| {
                            let d = |i: usize| {
                                vec_of(i)
                                    .iter()
                                    .zip(&q)
                                    .map(|(x, y)| (x - y) * (x - y))
                                    .sum::<f32>()
                            };
                            d(a).partial_cmp(&d(c)).unwrap()
                        })
                        .unwrap();
                    (
                        200,
                        json!({"matches": [{"id": format!("v{best:03}"), "score": 0.0}]}),
                    )
                } else {
                    (404, json!({"error": path}))
                };
                let text = resp.1.to_string();
                let _ = write!(s, "HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", resp.0, text.len(), text);
                let _ = s.flush();
            }
        });
        addr
    }

    #[test]
    fn pinecone_source_lists_fetches_and_queries() {
        let addr = serve();
        let mut src = pinecone::Pinecone::new(
            "prod",
            Some("en".into()),
            Some("test-key".into()),
            None,
            Some(addr),
        )
        .unwrap();
        let info = src.describe().unwrap();
        assert_eq!(
            (info.dims, info.similarity, info.count),
            (4, Similarity::L2, Some(250))
        );
        let mut cursor: Option<String> = None;
        let mut all = Vec::new();
        loop {
            let p = src.page(cursor.as_deref(), 120).unwrap();
            all.extend(p.points);
            match p.next {
                Some(n) => cursor = Some(n),
                None => break,
            }
        }
        assert_eq!(all.len(), 250);
        assert_eq!(all[0].id, "v000");
        assert_eq!(all[249].payload["n"], json!(249));
        assert_eq!(
            src.top1(&[10.0, 3.0, 1.0, -1.0]).unwrap().as_deref(),
            Some("v010")
        );
    }

    #[test]
    fn pinecone_wrong_key_is_an_error_not_an_empty_index() {
        let addr = serve();
        let mut src =
            pinecone::Pinecone::new("prod", None, Some("bad".into()), None, Some(addr)).unwrap();
        let e = src.describe().unwrap_err().to_string();
        assert!(e.contains("401"), "{e}");
    }

    #[test]
    fn pinecone_end_to_end_run_imports_and_verifies_against_mock_xerj() {
        let pc_addr = serve();
        let stored = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<
            String,
            Vec<f32>,
        >::new()));
        let stored_srv = std::sync::Arc::clone(&stored);
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let xerj_addr = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                if r.read_line(&mut line).is_err() || line.is_empty() {
                    continue;
                }
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("").split('?').next().unwrap_or("");
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).is_err() || h == "\r\n" || h.is_empty() {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; len];
                if len > 0 && r.read_exact(&mut body).is_err() {
                    continue;
                }
                let (code, resp) = match (method, target) {
                    ("GET", "/") => (200, json!({"version": {"number": "8.0.0"}})),
                    ("HEAD", "/vec-prod") => (404, Value::Null),
                    ("PUT", "/vec-prod") => (200, json!({"acknowledged": true})),
                    ("POST", "/_bulk") => {
                        let text = String::from_utf8_lossy(&body);
                        let mut lines = text.lines();
                        let mut items = Vec::new();
                        let mut guard = stored_srv.lock().unwrap();
                        while let (Some(act), Some(doc)) = (lines.next(), lines.next()) {
                            let a: Value = serde_json::from_str(act).unwrap();
                            let d: Value = serde_json::from_str(doc).unwrap();
                            let id = a["index"]["_id"].as_str().unwrap().to_string();
                            let vec = f32s(&d["vector"]).unwrap();
                            guard.insert(id, vec);
                            items.push(json!({"index": {"status": 201}}));
                        }
                        (200, json!({"errors": false, "items": items}))
                    }
                    ("POST", "/vec-prod/_refresh") => (200, json!({})),
                    ("POST", "/vec-prod/_search") => {
                        let b: Value = serde_json::from_slice(&body).unwrap();
                        let q = f32s(&b["knn"]["query_vector"]).unwrap();
                        let guard = stored_srv.lock().unwrap();
                        let best = guard
                            .iter()
                            .min_by(|(_, a), (_, c)| {
                                let d = |v: &[f32]| {
                                    v.iter()
                                        .zip(&q)
                                        .map(|(x, y)| (x - y) * (x - y))
                                        .sum::<f32>()
                                };
                                d(a).partial_cmp(&d(c)).unwrap()
                            })
                            .map(|(id, _)| id.clone());
                        let hits = match best {
                            Some(id) => vec![json!({"_id": id})],
                            None => vec![],
                        };
                        (200, json!({"hits": {"hits": hits}}))
                    }
                    _ => (404, json!({"error": target})),
                };
                let text = if resp.is_null() {
                    String::new()
                } else {
                    resp.to_string()
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 {code} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                    text.len()
                );
                let _ = s.flush();
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cli::parse(args(&format!(
            "pinecone://prod?namespace=en --url {xerj_addr} --source-api-key test-key --batch 80 --workers 2 --verify 20 --fresh"
        )))
        .unwrap()
        .unwrap();
        cfg.state_dir = Some(dir.path().to_path_buf());
        cfg.pinecone_controller = Some(pc_addr);
        let report = run(&cfg).unwrap();
        assert_eq!(report.imported, 250);
        assert_eq!(report.refused, 0);
        assert_eq!(report.count_mismatch, None);
        assert_eq!(report.verified, 20);
        assert_eq!(report.self_hits, 20);
        assert_eq!(report.agree, 20);
        assert_eq!(stored.lock().unwrap().len(), 250);
    }
}

// ---- pgvector wire & TLS unit tests ------------------------------------

mod pgvector_wire_mock {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn pg_msg(tag: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(5 + payload.len());
        out.push(tag);
        out.extend_from_slice(&((payload.len() + 4) as u32).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn row_desc(cols: &[(&str, u32)]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&(cols.len() as u16).to_be_bytes());
        for (name, oid) in cols {
            body.extend_from_slice(name.as_bytes());
            body.push(0);
            body.extend_from_slice(&0u32.to_be_bytes()); // table oid
            body.extend_from_slice(&0i16.to_be_bytes()); // attnum
            body.extend_from_slice(&oid.to_be_bytes()); // type oid
            body.extend_from_slice(&(-1i16).to_be_bytes()); // typlen
            body.extend_from_slice(&(-1i32).to_be_bytes()); // typmod
            body.extend_from_slice(&0i16.to_be_bytes()); // format
        }
        pg_msg(b'T', &body)
    }

    fn data_row(cells: &[Option<&str>]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&(cells.len() as u16).to_be_bytes());
        for c in cells {
            match c {
                None => body.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(s) => {
                    body.extend_from_slice(&(s.len() as i32).to_be_bytes());
                    body.extend_from_slice(s.as_bytes());
                }
            }
        }
        pg_msg(b'D', &body)
    }

    fn ready() -> Vec<u8> {
        pg_msg(b'Z', b"I")
    }

    fn cmd_complete(tag: &str) -> Vec<u8> {
        let mut b = tag.as_bytes().to_vec();
        b.push(0);
        pg_msg(b'C', &b)
    }

    #[test]
    fn pgvector_sslmode_require_refuses_non_tls_server_without_downgrade() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = l.accept() {
                let mut req = [0u8; 8];
                let _ = s.read_exact(&mut req);
                let _ = s.write_all(b"N");
            }
        });
        let url = format!("postgres://app:pw@127.0.0.1:{port}/db?sslmode=require");
        let err = pgvector::PgVector::new(&url, "items", None, None)
            .err()
            .expect("must refuse plain TCP when sslmode=require")
            .to_string();
        assert!(err.contains("connecting to Postgres"), "{err}");
    }

    #[test]
    fn pgvector_sslmode_require_starts_tls_handshake_when_server_accepts() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = l.accept() {
                let mut req = [0u8; 8];
                let _ = s.read_exact(&mut req);
                let _ = s.write_all(b"S");
                let mut hello = [0u8; 2];
                let ok = s.read_exact(&mut hello).is_ok();
                let _ = tx.send((ok, hello));
            }
        });
        let url = format!("postgres://app@127.0.0.1:{port}/db?sslmode=require");
        assert!(pgvector::PgVector::new(&url, "items", None, None).is_err());
        let (ok, hello) = rx.recv().unwrap();
        assert!(ok);
        assert_eq!(hello[0], 0x16, "expected TLS ClientHello record");
    }

    #[test]
    fn pgvector_describe_pages_and_top1_over_pgconn() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let Ok((mut s, _)) = l.accept() else { return };
            // Read StartupMessage (length + body).
            let mut len_buf = [0u8; 4];
            if s.read_exact(&mut len_buf).is_err() {
                return;
            }
            let len = u32::from_be_bytes(len_buf) as usize;
            let mut startup = vec![0u8; len.saturating_sub(4)];
            let _ = s.read_exact(&mut startup);
            let _ = s.write_all(&pg_msg(b'R', &0u32.to_be_bytes()));
            let _ = s.write_all(&ready());

            loop {
                let mut hdr = [0u8; 5];
                if s.read_exact(&mut hdr).is_err() {
                    break;
                }
                let mlen = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
                let mut body = vec![0u8; mlen.saturating_sub(4)];
                if s.read_exact(&mut body).is_err() {
                    break;
                }
                if hdr[0] == b'X' {
                    break;
                }
                if hdr[0] != b'Q' {
                    continue;
                }
                let sql = String::from_utf8_lossy(&body)
                    .trim_end_matches('\0')
                    .to_string();
                let mut out = Vec::new();
                if sql.contains("FROM pg_attribute") {
                    out.extend(row_desc(&[
                        ("attname", 25),
                        ("format_type", 25),
                        ("typname", 25),
                        ("atttypmod", 23),
                    ]));
                    out.extend(data_row(&[
                        Some("id"),
                        Some("integer"),
                        Some("int4"),
                        Some("-1"),
                    ]));
                    out.extend(data_row(&[
                        Some("emb"),
                        Some("vector(3)"),
                        Some("vector"),
                        Some("3"),
                    ]));
                    out.extend(data_row(&[
                        Some("tag"),
                        Some("text"),
                        Some("text"),
                        Some("-1"),
                    ]));
                    out.extend(cmd_complete("SELECT 3"));
                } else if sql.contains("indisprimary") {
                    out.extend(row_desc(&[("attname", 25)]));
                    out.extend(data_row(&[Some("id")]));
                    out.extend(cmd_complete("SELECT 1"));
                } else if sql.contains("pg_opclass") {
                    out.extend(row_desc(&[("opcname", 25)]));
                    out.extend(data_row(&[Some("vector_l2_ops")]));
                    out.extend(cmd_complete("SELECT 1"));
                } else if sql.starts_with("SELECT count(*)") {
                    out.extend(row_desc(&[("count", 20)]));
                    out.extend(data_row(&[Some("3")]));
                    out.extend(cmd_complete("SELECT 1"));
                } else if sql.contains("row_to_json") && !sql.contains("WHERE") {
                    out.extend(row_desc(&[("k", 25), ("v", 25), ("j", 25)]));
                    out.extend(data_row(&[
                        Some("1"),
                        Some("[1,0,0]"),
                        Some(r#"{"id":1,"emb":[1,0,0],"tag":"a"}"#),
                    ]));
                    out.extend(data_row(&[
                        Some("2"),
                        Some("[0,1,0]"),
                        Some(r#"{"id":2,"emb":[0,1,0],"tag":"b"}"#),
                    ]));
                    out.extend(cmd_complete("SELECT 2"));
                } else if sql.contains("row_to_json")
                    && sql.contains("WHERE t.\"id\" > '2'::text::integer")
                {
                    out.extend(row_desc(&[("k", 25), ("v", 25), ("j", 25)]));
                    out.extend(data_row(&[
                        Some("10"),
                        Some("[0,0,1]"),
                        Some(r#"{"id":10,"emb":[0,0,1],"tag":"c"}"#),
                    ]));
                    out.extend(cmd_complete("SELECT 1"));
                } else if sql == "BEGIN" || sql == "COMMIT" || sql.starts_with("SET LOCAL") {
                    out.extend(cmd_complete("OK"));
                } else if sql.contains("ORDER BY \"emb\" <->") {
                    out.extend(row_desc(&[("id", 25)]));
                    out.extend(data_row(&[Some("10")]));
                    out.extend(cmd_complete("SELECT 1"));
                }
                out.extend(ready());
                let _ = s.write_all(&out);
            }
        });

        let url = format!("postgres://app:secret@127.0.0.1:{port}/app?sslmode=disable");
        let mut src = pgvector::PgVector::new(&url, "items", None, None).unwrap();
        let info = src.describe().unwrap();
        assert_eq!(info.dims, 3);
        assert_eq!(info.similarity, Similarity::L2);
        assert_eq!(info.count, Some(3));

        let p1 = src.page(None, 2).unwrap();
        assert_eq!(p1.points.len(), 2);
        assert_eq!(p1.points[0].id, "1");
        assert_eq!(p1.points[0].payload.get("tag"), Some(&json!("a")));
        assert!(!p1.points[0].payload.contains_key("emb"));
        assert!(!p1.points[0].payload.contains_key("id"));
        assert_eq!(p1.next.as_deref(), Some("2"));

        let p2 = src.page(p1.next.as_deref(), 2).unwrap();
        assert_eq!(p2.points.len(), 1);
        assert_eq!(p2.points[0].id, "10");
        assert_eq!(p2.next, None);

        assert_eq!(src.top1(&[0.0, 0.0, 1.0]).unwrap().as_deref(), Some("10"));
    }
}

// ---- live containers (run with --ignored) -------------------------------

fn live_cfg(src: &str, extra: &str) -> Option<VecImportCfg> {
    let url = std::env::var("XERJ_TEST_URL").ok()?;
    let mut c = cli::parse(args(&format!(
        "{src} --url {url} --fresh --batch 200 --progress-interval 1 {extra}"
    )))
    .unwrap()
    .unwrap();
    c.state_dir = Some(std::env::temp_dir().join("xerj-vecimport-tests"));
    Some(c)
}

#[test]
#[ignore]
fn live_qdrant_import_and_verify() {
    let Some(q) = std::env::var("XERJ_TEST_QDRANT").ok() else {
        return;
    };
    let cfg = live_cfg(&format!("qdrant://{q}"), "--index vec-live-qdrant").unwrap();
    let r = run(&cfg).unwrap();
    assert!(r.imported > 0);
    assert_eq!(
        r.count_mismatch, None,
        "paging must cover the whole collection"
    );
    assert_eq!(r.refused, 0);
    assert_eq!(r.self_hits, r.verified);
    assert!(
        r.agree * 100 >= r.verified * 95,
        "agree {}/{}",
        r.agree,
        r.verified
    );
}

#[test]
#[ignore]
fn live_chroma_import_and_verify() {
    let Some(c) = std::env::var("XERJ_TEST_CHROMA").ok() else {
        return;
    };
    let cfg = live_cfg(&format!("chroma://{c}"), "--index vec-live-chroma").unwrap();
    let r = run(&cfg).unwrap();
    assert!(r.imported > 0);
    assert_eq!(
        r.count_mismatch, None,
        "paging must cover the whole collection"
    );
    assert_eq!(r.refused, 0);
    assert_eq!(r.self_hits, r.verified);
    assert!(
        r.agree * 100 >= r.verified * 95,
        "agree {}/{}",
        r.agree,
        r.verified
    );
}

#[test]
#[ignore]
fn live_pgvector_import_and_verify() {
    let Some(pg) = std::env::var("XERJ_TEST_PG").ok() else {
        return;
    };
    let cfg = live_cfg(&pg, "--pgvector-table items --index vec-live-pg").unwrap();
    let r = run(&cfg).unwrap();
    assert!(r.imported > 0);
    assert_eq!(
        r.count_mismatch, None,
        "paging must cover the whole collection"
    );
    assert_eq!(r.refused, 0);
    assert_eq!(r.self_hits, r.verified);
    assert!(
        r.agree * 100 >= r.verified * 95,
        "agree {}/{}",
        r.agree,
        r.verified
    );
}

#[test]
#[ignore]
fn live_pgvector_pages_cover_the_table() {
    let Some(pg) = std::env::var("XERJ_TEST_PG").ok() else {
        return;
    };
    let mut s = pgvector::PgVector::new(&pg, "items", None, None).unwrap();
    let info = s.describe().unwrap();
    let mut cursor: Option<String> = None;
    let mut seen = std::collections::BTreeSet::new();
    loop {
        let p = s.page(cursor.as_deref(), 200).unwrap();
        eprintln!(
            "page from {:?}: {} points, next {:?}",
            cursor,
            p.points.len(),
            p.next
        );
        for x in &p.points {
            assert!(seen.insert(x.id.clone()), "dup {}", x.id);
        }
        match p.next {
            Some(n) => cursor = Some(n),
            None => break,
        }
    }
    assert_eq!(seen.len() as u64, info.count.unwrap());
}
