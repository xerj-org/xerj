//! Integration tests for `#1790` (`POST /v1/chat/completions` OpenAI-compatible schema-valid JSON)
//! and `#1797` (`POST /v1/extract` evidence-grounded structured extraction).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;
use xerj_api::schema_json::validate_instance;

async fn es_app() -> (axum::Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = xerj_common::config::Config::default();
    config.server.data_dir = dir.path().to_string_lossy().into_owned();
    config.storage.wal_sync = xerj_common::config::WalSync::Async;
    let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
    let engine = xerj_engine::Engine::new(config.clone()).expect("engine");
    let state = xerj_api::state::AppState::new(config, engine, metrics);
    (xerj_api::router::build_es_compat_router(state), dir)
}

async fn native_app() -> (axum::Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = xerj_common::config::Config::default();
    config.server.data_dir = dir.path().to_string_lossy().into_owned();
    config.storage.wal_sync = xerj_common::config::WalSync::Async;
    let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
    let engine = xerj_engine::Engine::new(config.clone()).expect("engine");
    let state = xerj_api::state::AppState::new(config, engine, metrics);
    (xerj_api::router::build_native_router(state), dir)
}

async fn json_req_with_auth(
    app: &axum::Router,
    method: &str,
    path: &str,
    body: Value,
    auth: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(hdr) = auth {
        builder = builder.header("authorization", hdr);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn json_req(
    app: &axum::Router,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    json_req_with_auth(app, method, path, body, None).await
}

fn vendor_nullable_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "apply_link": { "type": ["string", "null"], "description": "Affiliate or partner application URL" },
            "contact_email": { "type": ["string", "null"], "format": "email", "description": "Partner contact email" },
            "payment_terms": { "type": ["string", "null"], "description": "Payout or payment terms" },
            "starting_price_usd": { "type": ["number", "null"], "minimum": 0, "description": "Starting monthly price in USD" },
            "sla_uptime_pct": { "type": ["number", "null"], "minimum": 90, "maximum": 100, "description": "Guaranteed uptime SLA percentage" }
        },
        "required": [
            "apply_link",
            "contact_email",
            "payment_terms",
            "starting_price_usd",
            "sla_uptime_pct"
        ],
        "additionalProperties": false
    })
}

#[tokio::test]
async fn openai_json_schema_strict_conformance_on_both_routers() {
    let schema = vendor_nullable_schema();
    let doc = "CloudForge Partner Program\n\
               Apply Link: https://partners.cloudforge.dev/apply\n\
               Contact Email: affiliates@cloudforge.dev\n\
               Payment Terms: Net-30\n\
               Starting Price: $24.00/mo\n\
               Uptime SLA: 99.99%\n";

    let req_body = json!({
        "model": "gpt-4o-mini",
        "temperature": 0.0,
        "max_tokens": 512,
        "messages": [
            { "role": "system", "content": "Extract structured partner metadata. Never guess." },
            { "role": "user", "content": doc }
        ],
        "response_format": {
            "type": "json_schema",
            "json_schema": {
                "name": "vendor_partner_info",
                "strict": true,
                "schema": schema
            }
        }
    });

    for (app, _dir) in [native_app().await, es_app().await] {
        let (status, body) = json_req(&app, "POST", "/v1/chat/completions", req_body.clone()).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");

        assert!(body["id"].as_str().unwrap().starts_with("chatcmpl-"));
        assert_eq!(body["object"], "chat.completion");
        assert!(body["created"].as_u64().unwrap() > 0);
        assert_eq!(body["model"], "xerj-deterministic-extract-1");
        assert_eq!(body["choices"][0]["index"], 0);
        assert_eq!(body["choices"][0]["message"]["role"], "assistant");
        assert_eq!(body["choices"][0]["finish_reason"], "stop");
        assert!(body["choices"][0]["message"]["refusal"].is_null());

        let prompt_toks = body["usage"]["prompt_tokens"].as_u64().unwrap();
        let comp_toks = body["usage"]["completion_tokens"].as_u64().unwrap();
        assert_eq!(
            body["usage"]["total_tokens"].as_u64().unwrap(),
            prompt_toks + comp_toks
        );

        let content_str = body["choices"][0]["message"]["content"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(content_str).expect("valid JSON content");
        validate_instance(&schema, &parsed).expect("0 schema violations");

        assert_eq!(
            parsed["apply_link"],
            "https://partners.cloudforge.dev/apply"
        );
        assert_eq!(parsed["contact_email"], "affiliates@cloudforge.dev");
        assert_eq!(parsed["payment_terms"], "Net-30");
        assert_eq!(parsed["starting_price_usd"], 24.0);
        assert_eq!(parsed["sla_uptime_pct"], 99.99);

        assert_eq!(body["xerj"]["requested_model"], "gpt-4o-mini");
        assert_eq!(
            body["xerj"]["engine_mode"],
            "deterministic_evidence_extract"
        );
        assert_eq!(body["xerj"]["schema_valid"], true);
        assert_eq!(body["xerj"]["abstain"], false);
        assert_eq!(body["xerj"]["escalate"], false);
        assert!(body["xerj"]["confidence"].as_f64().unwrap() > 0.85);
        assert_eq!(body["xerj"]["citations"].as_array().unwrap().len(), 5);
    }
}

#[tokio::test]
async fn openai_json_object_and_multipart_messages() {
    let (app, _dir) = native_app().await;
    let body = json!({
        "model": "xerj-extract",
        "messages": [
            {
                "role": "user",
                "content": [
                    { "type": "text", "text": "Vendor: HarborVPS\nRegion: eu-central-1" },
                    { "type": "text", "text": "Seats: 12\nVerified: true" }
                ]
            }
        ],
        "response_format": { "type": "json_object" }
    });
    let (status, resp) = json_req(&app, "POST", "/v1/chat/completions", body).await;
    assert_eq!(status, StatusCode::OK, "resp: {resp}");
    assert_eq!(resp["xerj"]["schema_valid"], true);
    assert_eq!(resp["xerj"]["abstain"], false);

    let parsed: Value =
        serde_json::from_str(resp["choices"][0]["message"]["content"].as_str().unwrap())
            .expect("json_object content must be valid JSON");
    assert!(parsed.is_object());
    assert_eq!(parsed["vendor"], "HarborVPS");
    assert_eq!(parsed["region"], "eu-central-1");
    assert_eq!(parsed["seats"], 12);
    assert_eq!(parsed["verified"], true);
}

#[tokio::test]
async fn nested_objects_arrays_enums_numbers_booleans_and_refs() {
    let (app, _dir) = native_app().await;
    let schema = json!({
        "$defs": {
            "Contact": {
                "type": "object",
                "properties": {
                    "email": { "type": "string", "pattern": "^[^@\\s]+@[^@\\s]+\\.[^@\\s]+$" },
                    "phone": { "type": "string" }
                },
                "required": ["email", "phone"],
                "additionalProperties": false
            }
        },
        "type": "object",
        "properties": {
            "vendor_code": { "type": "string", "pattern": "^VND-[0-9]{4}$" },
            "tier": { "type": "string", "enum": ["starter", "growth", "enterprise"] },
            "currency": { "const": "USD" },
            "cookie_days": { "type": "integer", "minimum": 1, "maximum": 365 },
            "monthly_price_usd": { "type": "number", "minimum": 1, "maximum": 5000 },
            "free_ssl": { "type": "boolean" },
            "soc2_certified": { "type": "boolean" },
            "regions": {
                "type": "array",
                "items": { "type": "string", "enum": ["us-east", "eu-west", "ap-south"] },
                "minItems": 1
            },
            "contact": { "$ref": "#/$defs/Contact" }
        },
        "required": [
            "vendor_code", "tier", "currency", "cookie_days",
            "monthly_price_usd", "free_ssl", "soc2_certified", "regions", "contact"
        ],
        "additionalProperties": false
    });

    let doc = "Partner Profile: VND-4821\n\
               Plan Tier: enterprise (billed in USD)\n\
               Cookie Days: 90\n\
               Monthly Price: $149.50/mo\n\
               Free SSL: Yes, included on all plans\n\
               SOC2 Certified: Not certified yet\n\
               Datacenter Regions: us-east, eu-west\n\
               Email: enterprise@stratahost.example\n\
               Phone: +1-415-555-0192\n";

    let (status, resp) = json_req(
        &app,
        "POST",
        "/v1/extract",
        json!({ "text": doc, "schema": schema, "strict": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "resp: {resp}");
    assert_eq!(resp["schema_valid"], true);
    assert_eq!(resp["abstain"], false);
    validate_instance(&schema, &resp["data"]).expect("complex schema must validate");

    assert_eq!(resp["data"]["vendor_code"], "VND-4821");
    assert_eq!(resp["data"]["tier"], "enterprise");
    assert_eq!(resp["data"]["currency"], "USD");
    assert_eq!(resp["data"]["cookie_days"], 90);
    assert_eq!(resp["data"]["monthly_price_usd"], 149.5);
    assert_eq!(resp["data"]["free_ssl"], true);
    assert_eq!(resp["data"]["soc2_certified"], false);
    assert_eq!(resp["data"]["regions"], json!(["us-east", "eu-west"]));
    assert_eq!(
        resp["data"]["contact"]["email"],
        "enterprise@stratahost.example"
    );
    assert_eq!(resp["data"]["contact"]["phone"], "+1-415-555-0192");

    // Verify 100% verbatim byte-span fidelity for every found leaf field.
    for (name, field) in resp["fields"].as_object().unwrap() {
        assert_eq!(field["status"], "found", "expected {name} found");
        let span = field["byte_span"].as_array().unwrap();
        let s = span[0].as_u64().unwrap() as usize;
        let e = span[1].as_u64().unwrap() as usize;
        assert_eq!(&doc[s..e], field["source_passage"].as_str().unwrap());
    }
}

#[tokio::test]
async fn malformed_schemas_and_invalid_inputs_return_400() {
    let (app, _dir) = native_app().await;

    // 1. Unknown type in /v1/extract
    let (st, _) = json_req(
        &app,
        "POST",
        "/v1/extract",
        json!({ "text": "hello", "schema": { "type": "not_a_type" } }),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 2. Invalid regex pattern in /v1/chat/completions
    let (st, body) = json_req(
        &app,
        "POST",
        "/v1/chat/completions",
        json!({
            "model": "test",
            "messages": [{ "role": "user", "content": "abc" }],
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "bad",
                    "strict": true,
                    "schema": {
                        "type": "object",
                        "properties": { "code": { "type": "string", "pattern": "[unclosed" } }
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "invalid_schema");

    // 3. minLength > maxLength
    let (st, _) = json_req(
        &app,
        "POST",
        "/v1/extract",
        json!({ "text": "abc", "schema": { "type": "string", "minLength": 10, "maxLength": 2 } }),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 4. Outbound URL fetch rejected (no SSRF / unregistered egress)
    let (st, body) = json_req(
        &app,
        "POST",
        "/v1/extract",
        json!({
            "url": "https://example.com/partners",
            "schema": { "type": "object", "properties": { "email": { "type": "string" } } }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["type"], "outbound_fetch_disabled");

    // 5. Empty messages rejected on /v1/chat/completions
    let (st, _) = json_req(
        &app,
        "POST",
        "/v1/chat/completions",
        json!({ "model": "test", "messages": [] }),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn long_input_24_documents_up_to_60kb_zero_violations_100pct_verbatim() {
    let (app, _dir) = native_app().await;
    let schema = vendor_nullable_schema();

    let filler_paragraph = "Distributed NVMe storage clusters across Tier-IV facilities — \
        redundant 100GbE uplinks, BGP anycast routing, automated snapshots, DDoS mitigation, \
        and hardware telemetry (€0 setup, 100% renewable grid credits). Follow updates at \
        https://status.example-noise.invalid or https://twitter.com/noisehost. For GDPR inquiries \
        write privacy@noise-footer.invalid or noreply@noise-footer.invalid.\n\n";

    let mut total_found_fields = 0usize;

    for i in 0..24usize {
        // Vary document lengths from ~6 KB up to ~62 KB (well past 50 KB).
        let repeat_before = 10 + i * 4;
        let repeat_after = 10 + i * 3;
        let has_sla = i % 4 != 3; // 6 documents intentionally omit SLA
        let has_apply = i % 5 != 4; // 5 documents intentionally omit apply link

        let mut doc = String::with_capacity(65_000);
        doc.push_str(&format!("# VendorHost-{i:02} Infrastructure Overview\n\n"));
        for _ in 0..repeat_before {
            doc.push_str(filler_paragraph);
        }

        let expected_email = format!("partners{i:02}@vendor{i:02}.example");
        let expected_price = 15.0 + (i as f64) * 2.5;
        let expected_terms = match i % 3 {
            0 => "Net-30",
            1 => "Net-45",
            _ => "Net-60",
        };
        let expected_apply = format!("https://partners.vendor{i:02}.example/apply");
        let expected_sla = if i % 2 == 0 { 99.95 } else { 99.99 };

        doc.push_str("## Partner & Commercial Summary\n");
        doc.push_str(&format!("| Contact Email | {expected_email} |\n"));
        if has_apply {
            doc.push_str(&format!("| Apply Link | {expected_apply} |\n"));
        } else {
            doc.push_str("| Apply Link | Invite-only |\n");
        }
        doc.push_str(&format!("| Payment Terms | {expected_terms} |\n"));
        doc.push_str(&format!("| Starting Price | ${expected_price:.2}/mo |\n"));
        if has_sla {
            doc.push_str(&format!("| Uptime SLA | {expected_sla:.2}% |\n"));
        } else {
            doc.push_str("| Uptime SLA | No SLA offered |\n");
        }
        doc.push('\n');

        for _ in 0..repeat_after {
            doc.push_str(filler_paragraph);
        }

        if i == 23 {
            assert!(
                doc.len() >= 50_000,
                "doc 23 should exceed 50 KB, got {}",
                doc.len()
            );
        }

        // Exercise /v1/extract
        let (st, ext) = json_req(
            &app,
            "POST",
            "/v1/extract",
            json!({ "text": doc, "schema": schema, "strict": true }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "doc {i} failed: {ext}");
        assert_eq!(
            ext["schema_valid"], true,
            "doc {i} must have 0 schema violations"
        );
        validate_instance(&schema, &ext["data"]).expect("doc data must strictly validate");

        assert_eq!(
            ext["data"]["contact_email"], expected_email,
            "doc {i} email"
        );
        assert_eq!(
            ext["data"]["payment_terms"], expected_terms,
            "doc {i} terms"
        );
        assert_eq!(
            ext["data"]["starting_price_usd"], expected_price,
            "doc {i} price"
        );

        if has_apply {
            assert_eq!(ext["data"]["apply_link"], expected_apply, "doc {i} apply");
        } else {
            assert!(
                ext["data"]["apply_link"].is_null(),
                "doc {i} missing apply must be null"
            );
            assert_eq!(ext["fields"]["apply_link"]["status"], "not_found");
        }
        if has_sla {
            assert_eq!(ext["data"]["sla_uptime_pct"], expected_sla, "doc {i} sla");
        } else {
            assert!(
                ext["data"]["sla_uptime_pct"].is_null(),
                "doc {i} missing sla must be null"
            );
            assert_eq!(ext["fields"]["sla_uptime_pct"]["status"], "not_found");
        }

        // Verify 100% verbatim byte-span fidelity across EVERY found field.
        for (fname, fobj) in ext["fields"].as_object().unwrap() {
            if fobj["status"] == "found" {
                total_found_fields += 1;
                let span = fobj["byte_span"].as_array().unwrap();
                let s = span[0].as_u64().unwrap() as usize;
                let e = span[1].as_u64().unwrap() as usize;
                let passage = fobj["source_passage"].as_str().unwrap();
                assert_eq!(
                    &doc[s..e],
                    passage,
                    "doc {i} field {fname} verbatim slice mismatch at [{s}, {e}]"
                );
            } else {
                assert!(fobj["source_passage"].is_null());
                assert!(fobj["byte_span"].is_null());
            }
        }

        // Also exercise /v1/chat/completions on every 4th document (including 50KB+ doc 23)
        if i % 4 == 3 || i == 0 {
            let (cst, chat) = json_req(
                &app,
                "POST",
                "/v1/chat/completions",
                json!({
                    "model": "gpt-4o",
                    "messages": [{ "role": "user", "content": doc }],
                    "response_format": {
                        "type": "json_schema",
                        "json_schema": { "name": "vendor", "strict": true, "schema": schema }
                    }
                }),
            )
            .await;
            assert_eq!(cst, StatusCode::OK);
            assert_eq!(chat["xerj"]["schema_valid"], true);
            let parsed: Value =
                serde_json::from_str(chat["choices"][0]["message"]["content"].as_str().unwrap())
                    .expect("valid json");
            validate_instance(&schema, &parsed)
                .expect("chat completion must have 0 schema violations");
        }
    }

    assert!(
        total_found_fields >= 100,
        "expected >=100 verified verbatim fields, got {total_found_fields}"
    );
}

#[tokio::test]
async fn negative_missing_fields_abstain_escalate_zero_hallucination() {
    let (app, _dir) = native_app().await;

    // Tricky page with zero valid values for our target schema, only decoys and absence markers.
    let decoy_doc = "StealthBareMetal Corp\n\
                     We run 100% NVMe clusters in Frankfurt.\n\
                     See our privacy notice at https://stealthbaremetal.example/privacy\n\
                     Follow us at https://twitter.com/stealthbaremetal\n\
                     Automated alerts come from noreply@stealthbaremetal.example\n\
                     Pricing: Contact sales for pricing\n\
                     Uptime SLA: No SLA offered on bare-metal tiers.\n\
                     Payment Terms: Not disclosed\n\
                     Affiliate Applications: Invite-only\n";

    // Case 1: Nullable schema -> null fills, schema_valid = true, abstain = true, escalate = true
    let nullable_schema = vendor_nullable_schema();
    let (st, ext) = json_req(
        &app,
        "POST",
        "/v1/extract",
        json!({ "text": decoy_doc, "schema": nullable_schema, "strict": true }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "ext: {ext}");
    assert_eq!(ext["schema_valid"], true);
    assert_eq!(ext["abstain"], true);
    assert_eq!(ext["escalate"], true);
    validate_instance(&nullable_schema, &ext["data"]).expect("nullable abstain must validate");
    for key in [
        "apply_link",
        "contact_email",
        "payment_terms",
        "starting_price_usd",
        "sla_uptime_pct",
    ] {
        assert_eq!(
            ext["fields"][key]["status"], "not_found",
            "field {key} must not hallucinate from decoys: {:?}",
            ext["fields"][key]
        );
        assert!(ext["data"][key].is_null());
    }
    assert_eq!(ext["missing_fields"].as_array().unwrap().len(), 5);

    // Case 2: Non-nullable strict schema -> abstains cleanly without emitting invalid/hallucinated object
    let non_null_schema = json!({
        "type": "object",
        "properties": {
            "apply_link": { "type": "string", "minLength": 10 },
            "contact_email": { "type": "string", "minLength": 5 }
        },
        "required": ["apply_link", "contact_email"],
        "additionalProperties": false
    });
    let (st2, chat) = json_req(
        &app,
        "POST",
        "/v1/chat/completions",
        json!({
            "model": "gpt-4o-mini",
            "messages": [{ "role": "user", "content": decoy_doc }],
            "response_format": {
                "type": "json_schema",
                "json_schema": { "name": "strict_vendor", "strict": true, "schema": non_null_schema }
            }
        }),
    )
    .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(chat["xerj"]["abstain"], true);
    assert_eq!(chat["xerj"]["escalate"], true);
    assert_eq!(chat["xerj"]["schema_valid"], false);
    assert!(chat["choices"][0]["message"]["refusal"].as_str().is_some());
    assert_eq!(
        chat["xerj"]["missing_fields"],
        json!(["apply_link", "contact_email"])
    );
}

#[tokio::test]
async fn index_grounded_extraction_and_auth_enforcement() {
    let (app, _dir) = es_app().await;

    // Seed a local index with a vendor document.
    let (st, _) = json_req(&app, "PUT", "/vendors", json!({})).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = json_req(
        &app,
        "PUT",
        "/vendors/_doc/host-1",
        json!({
            "title": "NordicCloud Hosting Partner Page",
            "body": "Contact Email: partners@nordiccloud.io\nApply Link: https://partners.nordiccloud.io/apply\nPayment Terms: Net-30\nStarting Price: $12.50/mo\nUptime SLA: 99.95%"
        }),
    )
    .await;
    assert!(st == StatusCode::CREATED || st == StatusCode::OK);
    let (st, _) = json_req(&app, "POST", "/vendors/_refresh", json!({})).await;
    assert_eq!(st, StatusCode::OK);

    let schema = vendor_nullable_schema();
    let (st, ext) = json_req(
        &app,
        "POST",
        "/v1/extract",
        json!({
            "index": "vendors",
            "query": "NordicCloud",
            "schema": schema
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "ext: {ext}");
    assert_eq!(ext["schema_valid"], true);
    assert_eq!(ext["data"]["contact_email"], "partners@nordiccloud.io");
    assert_eq!(
        ext["data"]["apply_link"],
        "https://partners.nordiccloud.io/apply"
    );
    assert_eq!(ext["data"]["starting_price_usd"], 12.5);
    assert_eq!(ext["data"]["sla_uptime_pct"], 99.95);
    let citations = ext["citations"].as_array().unwrap();
    assert!(!citations.is_empty());
    assert!(citations
        .iter()
        .all(|c| c["index"] == "vendors" && c["doc_id"] == "host-1"));

    // Verify auth middleware gates both routes when API key auth is configured.
    let dir2 = tempfile::tempdir().expect("tempdir");
    let mut cfg = xerj_common::config::Config::default();
    cfg.server.data_dir = dir2.path().to_string_lossy().into_owned();
    cfg.storage.wal_sync = xerj_common::config::WalSync::Async;
    cfg.auth.enabled = true;
    cfg.auth.admin_api_key = "secret-admin-key".to_string();
    let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
    let engine = xerj_engine::Engine::new(cfg.clone()).expect("engine");
    let state = xerj_api::state::AppState::new(cfg, engine, metrics);
    let authed_app = xerj_api::router::build_native_router(state);

    let (unauth_extract, _) = json_req(
        &authed_app,
        "POST",
        "/v1/extract",
        json!({ "text": "Contact Email: a@b.co", "schema": schema }),
    )
    .await;
    assert_eq!(unauth_extract, StatusCode::UNAUTHORIZED);

    let (unauth_chat, _) = json_req(
        &authed_app,
        "POST",
        "/v1/chat/completions",
        json!({ "model": "test", "messages": [{ "role": "user", "content": "hi" }] }),
    )
    .await;
    assert_eq!(unauth_chat, StatusCode::UNAUTHORIZED);

    let (ok_extract, _) = json_req_with_auth(
        &authed_app,
        "POST",
        "/v1/extract",
        json!({ "text": "Contact Email: a@b.co", "schema": schema }),
        Some("ApiKey secret-admin-key"),
    )
    .await;
    assert_eq!(ok_extract, StatusCode::OK);
}

#[tokio::test]
#[ignore = "Live loopback HTTP benchmark runner for benchmarks/schema-extract-1797/eval.py"]
async fn live_benchmark_1797_http_eval() {
    let (app, _dir) = es_app().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local_addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .expect("repo root");
    let eval_script = repo_root.join("benchmarks/schema-extract-1797/eval.py");
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "ci-test (opt-level=3)"
    };
    let output = tokio::process::Command::new("python3")
        .arg(&eval_script)
        .arg("--url")
        .arg(format!("http://{addr}"))
        .arg("--check-openai")
        .arg("--write-results")
        .arg("--build-profile")
        .arg(profile)
        .output()
        .await
        .expect("run eval.py");
    server.abort();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    println!("{stdout}");
    assert!(
        output.status.success(),
        "eval.py failed (status={}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
}
