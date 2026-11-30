//! Native Tencent Cloud Object Storage (COS) backend (`storage.backend = "cos"`).
//!
//! Talks directly to the Tencent Cloud COS XML REST API over HTTPS (`rustls` +
//! `ring`, zero OpenSSL / `aws-lc-rs` / C++ SDK dependencies) using pure-Rust
//! crates already resolved in `engine/Cargo.lock`.
//!
//! ## Key properties
//!
//! - **Virtual-hosted addressing by default**:
//!   - Public: `https://<bucket>-<appid>.cos.<region>.myqcloud.com/<key>`
//!   - VPC internal (`use_internal_endpoint = true`):
//!     `https://<bucket>-<appid>.cos-internal.<region>.tencentcos.cn/<key>`
//!   - Custom domain suffix: `{scheme}://<bucket>-<appid>.<suffix>/<key>`
//!   - Full URL override (`http://...` / `https://...`): path-style for local
//!     stubs or private gateways.
//! - **Exact wire-attempt billing**: retries live in [`CosBackend::run`],
//!   charging [`ObjectStoreOps`] before every attempt and emitting Prometheus
//!   metrics + structured `x-cos-request-id` logs.
//! - **Bounded-memory streaming**: [`StorageBackend::write_from_file`] switches
//!   to concurrent COS Multipart Upload above `multipart_threshold_bytes`,
//!   aborts on failure, and verifies combined CRC-64/XZ; [`StorageBackend::read_to_file`]
//!   streams chunks to disk through a 256 KiB buffer and verifies CRC-64/XZ on
//!   full `200 OK` responses (never on `206 Partial Content`).
//! - **Safe single-writer fencing**: defaults to Sequential Catalog
//!   (`uses_sequential_catalog() == true`), relying only on COS's universal
//!   `x-cos-forbid-overwrite: true` and `ListObjectsV2`.

pub mod auth;
pub mod crc64;
pub mod xml;

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine as _;
use bytes::Bytes;
use md5::{Digest as _, Md5};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Method, StatusCode};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _, AsyncWriteExt as _};
use tracing::{debug, instrument, warn};

use crate::backend::{
    BatchDeleteError, ConditionalWrite, FileMetadata, IncompleteUpload, ObjectStoreOps,
    ObjectStoreOpsSnapshot, OpBudget, OpClass, StorageBackend, WriteCondition,
};
use crate::s3::RetryPolicy;
use crate::{Result, StorageError};

pub use auth::{credentials_from_env, CosCredentials, CosCredentialsSource};

/// Minimum multipart part size enforced by COS (5 MiB).
pub const MIN_PART_SIZE_BYTES: u64 = 5 * 1024 * 1024;
/// Maximum multipart part size enforced by COS (5 GiB).
pub const MAX_PART_SIZE_BYTES: u64 = 5 * 1024 * 1024 * 1024;
/// Maximum number of parts per COS multipart upload.
pub const MAX_MULTIPART_PARTS: u64 = 10_000;
/// Maximum keys per `POST /?delete` batch request.
pub const MAX_DELETE_BATCH_KEYS: usize = 1_000;
/// Default page ceiling for `list()` and `list_incomplete_uploads()`.
const MAX_LIST_PAGES: u32 = 10_000;
/// Stream download buffer size (256 KiB).
const DOWNLOAD_BUF_BYTES: usize = 256 * 1024;

/// COS error codes worth retrying.
const RETRYABLE_COS_CODES: &[&str] = &[
    "SlowDown",
    "RequestTimeout",
    "InternalError",
    "ServiceUnavailable",
    "RequestTimeTooSkewed",
    "QpsLimitExceeded",
    "TooManyRequests",
    "BadDigest",
];

// ── CosConfig ────────────────────────────────────────────────────────────────

/// Configuration for [`CosBackend::connect`].
#[derive(Debug, Clone)]
pub struct CosConfig {
    /// COS bucket name (e.g. `"mybucket-1250000000"`, or bare `"mybucket"`
    /// paired with `appid`). XERJ never calls `PutBucket`.
    pub bucket: String,
    /// Optional Tencent Cloud APPID appended as `-{appid}` when `bucket` does
    /// not already end with it.
    pub appid: Option<String>,
    /// COS region, e.g. `"ap-guangzhou"` (required when `endpoint_override` is
    /// `None`).
    pub region: String,
    /// Key prefix prepended to every object path (e.g. `"xerj/indices/logs/"`).
    pub prefix: String,
    /// Optional custom endpoint suffix (e.g. `"cos.accelerate.myqcloud.com"`)
    /// or full URL with scheme (`"http://127.0.0.1:18080"` for stubs/private).
    pub endpoint_override: Option<String>,
    /// Use Tencent Cloud VPC internal endpoint
    /// (`cos-internal.<region>.tencentcos.cn`).
    pub use_internal_endpoint: bool,
    /// Use HTTPS for virtual-hosted endpoints (default `true`).
    pub use_https: bool,
    /// Optional storage class header (`x-cos-storage-class`).
    pub storage_class: Option<String>,
    /// Optional server-side encryption header (`x-cos-server-side-encryption`).
    pub server_side_encryption: Option<String>,
    /// Credentials source (`Env` default, or opt-in `CvmMetadata`).
    pub credentials_source: CosCredentialsSource,
    /// Single-PUT vs multipart upload threshold (default 64 MiB).
    pub multipart_threshold_bytes: u64,
    /// Multipart upload part size (default 16 MiB, minimum 5 MiB).
    pub multipart_part_size_bytes: u64,
    /// Concurrent multipart part uploads (default 4, range 1..=16).
    pub multipart_concurrency: usize,
    /// Verify end-to-end CRC-64/XZ (`x-cos-hash-crc64ecma`) on writes and full
    /// `200 OK` reads (default `true`).
    pub verify_crc64: bool,
    /// Use single-key `snapshot.json` + `If-Match` CAS instead of Sequential
    /// Catalog (default `false`).
    pub conditional_if_match: bool,
    /// TCP/TLS connect timeout (default 5 s).
    pub connect_timeout: Duration,
    /// Per-attempt timeout (default 30 s; scaled up automatically for large parts).
    pub attempt_timeout: Duration,
    /// Retry policy.
    pub retry: RetryPolicy,
    /// Process-lifetime operation circuit breaker.
    pub budget: OpBudget,
    /// Page ceiling on `list` / `list_incomplete_uploads`.
    pub max_list_pages: u32,
}

impl Default for CosConfig {
    fn default() -> Self {
        Self {
            bucket: String::new(),
            appid: None,
            region: String::new(),
            prefix: String::new(),
            endpoint_override: None,
            use_internal_endpoint: false,
            use_https: true,
            storage_class: Some("STANDARD".into()),
            server_side_encryption: None,
            credentials_source: CosCredentialsSource::Env,
            multipart_threshold_bytes: 64 * 1024 * 1024,
            multipart_part_size_bytes: 16 * 1024 * 1024,
            multipart_concurrency: 4,
            verify_crc64: true,
            conditional_if_match: false,
            connect_timeout: Duration::from_secs(5),
            attempt_timeout: Duration::from_secs(30),
            retry: RetryPolicy::default(),
            budget: OpBudget::unlimited(),
            max_list_pages: MAX_LIST_PAGES,
        }
    }
}

impl CosConfig {
    pub fn new(bucket: impl Into<String>, region: impl Into<String>) -> Self {
        Self {
            bucket: bucket.into(),
            region: region.into(),
            ..Default::default()
        }
    }

    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = prefix.into();
        self
    }

    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint_override = Some(endpoint.into());
        self
    }

    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    pub fn with_budget(mut self, budget: OpBudget) -> Self {
        self.budget = budget;
        self
    }

    pub fn with_max_list_pages(mut self, pages: u32) -> Self {
        self.max_list_pages = pages;
        self
    }

    /// Resolve effective bucket name (`<bucket>-<appid>` if `appid` is supplied
    /// and not already present as a suffix).
    pub fn effective_bucket(&self) -> String {
        let bucket = self.bucket.trim();
        match self
            .appid
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
        {
            Some(appid) if !bucket.ends_with(&format!("-{appid}")) => format!("{bucket}-{appid}"),
            _ => bucket.to_owned(),
        }
    }
}

// ── Endpoint routing ─────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct EndpointRouting {
    /// Base URL without trailing slash (e.g. `https://b-125.cos.ap-gz.myqcloud.com`
    /// or `http://127.0.0.1:18080`).
    base_url: String,
    /// `Host` header value signed in COS CAM auth.
    host_header: String,
    /// True when a full URL override is in use (path-style `/{bucket}/{key}`).
    path_style: bool,
    effective_bucket: String,
}

impl EndpointRouting {
    fn from_config(cfg: &CosConfig) -> Result<Self> {
        let effective_bucket = cfg.effective_bucket();
        if effective_bucket.is_empty() {
            return Err(StorageError::Backend(
                "COS misconfigured: bucket name is empty".into(),
            ));
        }
        let scheme = if cfg.use_https { "https" } else { "http" };

        if let Some(raw) = cfg
            .endpoint_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if raw.starts_with("http://") || raw.starts_with("https://") {
                let parsed = reqwest::Url::parse(raw).map_err(|e| {
                    StorageError::Backend(format!("invalid COS endpoint URL {raw:?}: {e}"))
                })?;
                let host = parsed.host_str().ok_or_else(|| {
                    StorageError::Backend(format!("COS endpoint URL {raw:?} has no host"))
                })?;
                let host_header = match parsed.port() {
                    Some(p) => format!("{host}:{p}"),
                    None => host.to_owned(),
                };
                return Ok(Self {
                    base_url: raw.trim_end_matches('/').to_owned(),
                    host_header,
                    path_style: true,
                    effective_bucket,
                });
            }
            // Custom endpoint suffix (e.g. "cos.accelerate.myqcloud.com")
            let suffix = raw.trim_matches('/');
            let host_header = format!("{effective_bucket}.{suffix}");
            return Ok(Self {
                base_url: format!("{scheme}://{host_header}"),
                host_header,
                path_style: false,
                effective_bucket,
            });
        }

        let region = cfg.region.trim();
        if region.is_empty() {
            return Err(StorageError::Backend(
                "COS misconfigured: region is required when endpoint_override is not set".into(),
            ));
        }
        let suffix = if cfg.use_internal_endpoint {
            format!("cos-internal.{region}.tencentcos.cn")
        } else {
            format!("cos.{region}.myqcloud.com")
        };
        let host_header = format!("{effective_bucket}.{suffix}");
        Ok(Self {
            base_url: format!("{scheme}://{host_header}"),
            host_header,
            path_style: false,
            effective_bucket,
        })
    }

    /// Build `(raw_uri_path_for_signing, full_request_url)` for an optional
    /// object key (`None` = bucket root) and query parameters.
    fn build_request_target(
        &self,
        key: Option<&str>,
        query_params: &[(String, String)],
    ) -> (String, String) {
        let raw_path = match (self.path_style, key) {
            (false, None) => "/".to_owned(),
            (false, Some(k)) => format!("/{}", k.trim_start_matches('/')),
            (true, None) => format!("/{}", self.effective_bucket),
            (true, Some(k)) => format!("/{}/{}", self.effective_bucket, k.trim_start_matches('/')),
        };
        let encoded_path = auth::encode_uri_path(&raw_path);
        let mut url = format!("{}{}", self.base_url, encoded_path);
        if !query_params.is_empty() {
            url.push('?');
            for (idx, (k, v)) in query_params.iter().enumerate() {
                if idx > 0 {
                    url.push('&');
                }
                url.push_str(&auth::rfc3986_encode(k));
                if !v.is_empty() {
                    url.push('=');
                    url.push_str(&auth::rfc3986_encode(v));
                }
            }
        }
        (raw_path, url)
    }
}

// ── Error classification ─────────────────────────────────────────────────────

enum OpError {
    Retryable {
        message: String,
        status: Option<u16>,
        code: Option<String>,
        request_id: Option<String>,
    },
    Permanent {
        message: String,
        status: Option<u16>,
        code: Option<String>,
        request_id: Option<String>,
    },
    NotFound,
}

fn classify_http_error(status: StatusCode, headers: &HeaderMap, body: &[u8]) -> OpError {
    let status_u16 = status.as_u16();
    let header_req_id = header_str(headers, "x-cos-request-id");
    let xml_err = xml::parse_error(body);
    let code = xml_err
        .as_ref()
        .map(|e| e.code.clone())
        .filter(|c| !c.is_empty());
    let request_id = header_req_id.or_else(|| xml_err.as_ref().and_then(|e| e.request_id.clone()));
    let detail = match &xml_err {
        Some(e) => format!("HTTP {status_u16} {} ({})", e.code, e.message),
        None => {
            let preview = String::from_utf8_lossy(&body[..body.len().min(256)]);
            if preview.trim().is_empty() {
                format!("HTTP {status_u16}")
            } else {
                format!("HTTP {status_u16}: {}", preview.trim())
            }
        }
    };
    let message = match &request_id {
        Some(rid) => format!("{detail} [x-cos-request-id={rid}]"),
        None => detail,
    };

    if let Some(c) = code.as_deref() {
        if matches!(c, "NoSuchKey" | "NotFound") {
            return OpError::NotFound;
        }
        if c == "NoSuchBucket" {
            return OpError::Permanent {
                message,
                status: Some(status_u16),
                code,
                request_id,
            };
        }
    }

    if status_u16 == 404 {
        return OpError::NotFound;
    }

    let retryable = status_u16 >= 500
        || status_u16 == 429
        || status_u16 == 408
        || code
            .as_deref()
            .is_some_and(|c| RETRYABLE_COS_CODES.contains(&c));

    if retryable {
        OpError::Retryable {
            message,
            status: Some(status_u16),
            code,
            request_id,
        }
    } else {
        OpError::Permanent {
            message,
            status: Some(status_u16),
            code,
            request_id,
        }
    }
}

fn is_forbid_overwrite_conflict(status: StatusCode, body: &[u8]) -> bool {
    if status == StatusCode::PRECONDITION_FAILED {
        return true;
    }
    if status == StatusCode::CONFLICT {
        return match xml::parse_error(body) {
            Some(err) => matches!(
                err.code.as_str(),
                "ObjectAlreadyExists" | "FileAlreadyExists" | "PreconditionFailed" | ""
            ),
            // Some gateways return bare 409 without XML on forbid-overwrite.
            None => true,
        };
    }
    false
}

fn header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_crc64_header(headers: &HeaderMap) -> Option<u64> {
    header_str(headers, "x-cos-hash-crc64ecma").and_then(|v| v.parse::<u64>().ok())
}

fn content_md5_base64(bytes: &[u8]) -> String {
    let digest = Md5::digest(bytes);
    base64::engine::general_purpose::STANDARD.encode(digest)
}

fn op_class_label(class: OpClass) -> &'static str {
    match class {
        OpClass::ClassA => "class_a",
        OpClass::ClassB => "class_b",
        OpClass::Free => "free",
    }
}

// ── CosBackend ───────────────────────────────────────────────────────────────

/// Native Tencent Cloud COS [`StorageBackend`].
///
/// Cheap to clone: shares the HTTP connection pool, credentials cache, and
/// operation counters.
#[derive(Debug, Clone)]
pub struct CosBackend {
    /// Pooled HTTP/1.1 client used on multi-thread Tokio runtimes (where hyper
    /// connection driver tasks keep running between requests).
    client: Client,
    /// Unpooled HTTP/1.1 client (`pool_max_idle_per_host(0)`) used when driven
    /// on a `current_thread` runtime (such as `IndexStore`'s off-runtime
    /// `object_io_runtime`). Sharing a pooled hyper client across a
    /// `current_thread` runtime and a `multi_thread` runtime causes an
    /// `attempt_timeout` stall when a worker borrows a pooled connection whose
    /// hyper driver task is parked on an idle `current_thread` runtime.
    unpooled_client: Client,
    cfg: Arc<CosConfig>,
    routing: Arc<EndpointRouting>,
    creds: Arc<auth::CosCredentialsProvider>,
    ops: Arc<ObjectStoreOps>,
    jitter_seq: Arc<AtomicU64>,
}

impl CosBackend {
    /// Construct a COS backend for `cfg`. Performs no network I/O (no
    /// `HeadBucket` probe on startup).
    pub fn connect(cfg: CosConfig) -> Result<Self> {
        if cfg.multipart_part_size_bytes < MIN_PART_SIZE_BYTES {
            return Err(StorageError::Backend(format!(
                "COS multipart_part_size_bytes ({}) must be >= {MIN_PART_SIZE_BYTES} (5 MiB)",
                cfg.multipart_part_size_bytes
            )));
        }
        if cfg.multipart_threshold_bytes < cfg.multipart_part_size_bytes {
            return Err(StorageError::Backend(format!(
                "COS multipart_threshold_bytes ({}) must be >= multipart_part_size_bytes ({})",
                cfg.multipart_threshold_bytes, cfg.multipart_part_size_bytes
            )));
        }
        if !(1..=16).contains(&cfg.multipart_concurrency) {
            return Err(StorageError::Backend(format!(
                "COS multipart_concurrency ({}) must be in 1..=16",
                cfg.multipart_concurrency
            )));
        }

        let routing = EndpointRouting::from_config(&cfg)?;
        let creds =
            auth::CosCredentialsProvider::new(cfg.credentials_source.clone(), cfg.connect_timeout)?;
        let user_agent = format!("xerj-cos/{}", env!("CARGO_PKG_VERSION"));
        let client = Client::builder()
            .http1_only()
            .connect_timeout(cfg.connect_timeout)
            .tcp_keepalive(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(15))
            .pool_max_idle_per_host(16)
            .user_agent(&user_agent)
            .build()
            .map_err(|e| StorageError::Backend(format!("failed to build COS HTTP client: {e}")))?;
        let unpooled_client = Client::builder()
            .http1_only()
            .connect_timeout(cfg.connect_timeout)
            .pool_max_idle_per_host(0)
            .user_agent(&user_agent)
            .build()
            .map_err(|e| {
                StorageError::Backend(format!("failed to build unpooled COS HTTP client: {e}"))
            })?;

        Ok(Self {
            client,
            unpooled_client,
            cfg: Arc::new(cfg),
            routing: Arc::new(routing),
            creds: Arc::new(creds),
            ops: Arc::new(ObjectStoreOps::default()),
            jitter_seq: Arc::new(AtomicU64::new(0)),
        })
    }

    fn http_client_for_current_runtime(&self) -> &Client {
        match tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()) {
            Ok(tokio::runtime::RuntimeFlavor::MultiThread) => &self.client,
            _ => &self.unpooled_client,
        }
    }

    pub fn bucket(&self) -> &str {
        &self.routing.effective_bucket
    }

    pub fn prefix(&self) -> &str {
        &self.cfg.prefix
    }

    pub fn ops_handle(&self) -> Arc<ObjectStoreOps> {
        Arc::clone(&self.ops)
    }

    pub fn object_key(&self, path: &str) -> String {
        if self.cfg.prefix.is_empty() {
            path.trim_start_matches('/').to_owned()
        } else {
            format!(
                "{}/{}",
                self.cfg.prefix.trim_end_matches('/'),
                path.trim_start_matches('/')
            )
        }
    }

    fn strip_object_prefix(&self, key: &str) -> Option<String> {
        if self.cfg.prefix.is_empty() {
            return Some(key.to_owned());
        }
        let head = format!("{}/", self.cfg.prefix.trim_end_matches('/'));
        key.strip_prefix(&head).map(str::to_owned)
    }

    fn backoff(&self, attempt: u32) -> Duration {
        let policy = &self.cfg.retry;
        let base = policy
            .initial_backoff
            .saturating_mul(1u32 << attempt.saturating_sub(1).min(16))
            .min(policy.max_backoff);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64)
            .unwrap_or(0);
        let seq = self.jitter_seq.fetch_add(1, Ordering::Relaxed);
        let frac = ((nanos ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)) % 1000) as f64 / 1000.0;
        base.mul_f64(0.5 + 0.5 * frac)
    }

    /// Dynamically extend the per-attempt timeout for large uploads/downloads
    /// (allowing ~1 MiB/s floor beyond the configured baseline).
    fn timeout_for_bytes(&self, bytes: u64) -> Duration {
        let extra_secs = bytes / (1024 * 1024);
        self.cfg
            .attempt_timeout
            .saturating_add(Duration::from_secs(extra_secs))
    }

    /// Build, sign, and send a single COS HTTP request.
    async fn send_signed(
        &self,
        method: Method,
        key: Option<&str>,
        query_params: &[(String, String)],
        extra_headers: &[(String, String)],
        body: Option<Bytes>,
        timeout: Duration,
    ) -> std::result::Result<reqwest::Response, OpError> {
        let creds = self.creds.current().await.map_err(|e| OpError::Permanent {
            message: e.to_string(),
            status: None,
            code: None,
            request_id: None,
        })?;
        let (raw_path, url) = self.routing.build_request_target(key, query_params);

        let body_len = body.as_ref().map(|b| b.len() as u64);
        let mut sign_headers: Vec<(String, String)> = Vec::with_capacity(extra_headers.len() + 4);
        sign_headers.push(("host".into(), self.routing.host_header.clone()));
        if let Some(len) = body_len {
            sign_headers.push(("content-length".into(), len.to_string()));
        }
        if let Some(token) = &creds.session_token {
            sign_headers.push(("x-cos-security-token".into(), token.clone()));
        }
        for (k, v) in extra_headers {
            let lower = k.to_ascii_lowercase();
            // Sign content-md5, content-length, host, and all x-cos-* headers.
            if lower == "content-md5" || lower.starts_with("x-cos-") {
                sign_headers.push((lower, v.clone()));
            }
        }

        let auth_header = auth::sign_request(
            &creds,
            method.as_str(),
            &raw_path,
            query_params,
            &sign_headers,
        );

        let mut req = self
            .http_client_for_current_runtime()
            .request(method, &url)
            .timeout(timeout);
        // Do not manually set the `Host` header: reqwest derives `Host`
        // (HTTP/1.1) or `:authority` (HTTP/2) directly from `url`, which uses
        // `self.routing.host_header`, avoiding HTTP/2 protocol rejections or
        // duplicate `Host` headers while still signing `host` above.
        req = req.header("authorization", auth_header);
        if let Some(token) = &creds.session_token {
            req = req.header("x-cos-security-token", token);
        }
        for (k, v) in extra_headers {
            let hname = HeaderName::from_bytes(k.as_bytes()).map_err(|e| OpError::Permanent {
                message: format!("invalid header name {k:?}: {e}"),
                status: None,
                code: None,
                request_id: None,
            })?;
            let hval = HeaderValue::from_str(v).map_err(|e| OpError::Permanent {
                message: format!("invalid header value for {k:?}: {e}"),
                status: None,
                code: None,
                request_id: None,
            })?;
            req = req.header(hname, hval);
        }
        if let Some(payload) = body {
            req = req.header("content-length", payload.len().to_string());
            req = req.body(payload);
        }

        req.send().await.map_err(|e| OpError::Retryable {
            message: format!("COS HTTP transport error: {e}"),
            status: None,
            code: None,
            request_id: None,
        })
    }

    /// Execute one logical COS operation with exact per-attempt billing,
    /// Prometheus metrics, structured logging, and jittered exponential retry.
    async fn run<T, F, Fut>(&self, class: OpClass, op: &'static str, key: &str, f: F) -> Result<T>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = std::result::Result<T, OpError>>,
    {
        let mut attempt: u32 = 1;
        let class_lbl = op_class_label(class);
        loop {
            if let Err(err) = self.ops.charge(class, &self.cfg.budget) {
                if let Some(m) = xerj_common::metrics::global_metrics() {
                    m.record_object_store_request("cos", op, class_lbl, "refused", None);
                }
                return Err(err);
            }
            let started = Instant::now();
            match f().await {
                Ok(value) => {
                    if let Some(m) = xerj_common::metrics::global_metrics() {
                        m.record_object_store_request(
                            "cos",
                            op,
                            class_lbl,
                            "ok",
                            Some(started.elapsed().as_secs_f64()),
                        );
                    }
                    return Ok(value);
                }
                Err(OpError::NotFound) => {
                    if let Some(m) = xerj_common::metrics::global_metrics() {
                        m.record_object_store_request(
                            "cos",
                            op,
                            class_lbl,
                            "ok",
                            Some(started.elapsed().as_secs_f64()),
                        );
                    }
                    return Err(StorageError::Io(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("no such object: cos://{}/{key}", self.bucket()),
                    )));
                }
                Err(OpError::Permanent {
                    message,
                    status,
                    code,
                    request_id,
                }) => {
                    if let Some(m) = xerj_common::metrics::global_metrics() {
                        m.record_object_store_request(
                            "cos",
                            op,
                            class_lbl,
                            "error",
                            Some(started.elapsed().as_secs_f64()),
                        );
                    }
                    warn!(
                        op,
                        bucket = self.bucket(),
                        key,
                        attempt,
                        http_status = status,
                        cos_error_code = code.as_deref().unwrap_or(""),
                        cos_request_id = request_id.as_deref().unwrap_or(""),
                        error = %message,
                        "COS request failed permanently"
                    );
                    return Err(StorageError::Backend(format!(
                        "{op} cos://{}/{key} failed (not retryable): {message}",
                        self.bucket()
                    )));
                }
                Err(OpError::Retryable {
                    message,
                    status,
                    code,
                    request_id,
                }) => {
                    let elapsed = started.elapsed().as_secs_f64();
                    if attempt >= self.cfg.retry.max_attempts {
                        if let Some(m) = xerj_common::metrics::global_metrics() {
                            m.record_object_store_request(
                                "cos",
                                op,
                                class_lbl,
                                "error",
                                Some(elapsed),
                            );
                        }
                        warn!(
                            op,
                            bucket = self.bucket(),
                            key,
                            attempt,
                            http_status = status,
                            cos_error_code = code.as_deref().unwrap_or(""),
                            cos_request_id = request_id.as_deref().unwrap_or(""),
                            error = %message,
                            "COS request exhausted retries"
                        );
                        return Err(StorageError::Backend(format!(
                            "{op} cos://{}/{key} failed after {attempt} attempt(s): {message}",
                            self.bucket()
                        )));
                    }
                    if let Some(m) = xerj_common::metrics::global_metrics() {
                        m.record_object_store_request("cos", op, class_lbl, "retry", Some(elapsed));
                    }
                    let delay = self.backoff(attempt);
                    warn!(
                        op,
                        bucket = self.bucket(),
                        key,
                        attempt,
                        max_attempts = self.cfg.retry.max_attempts,
                        backoff_ms = delay.as_millis() as u64,
                        http_status = status,
                        cos_error_code = code.as_deref().unwrap_or(""),
                        cos_request_id = request_id.as_deref().unwrap_or(""),
                        error = %message,
                        "COS request failed, retrying"
                    );
                    self.ops.note_retry();
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
            }
        }
    }

    fn write_headers(&self, md5_b64: &str) -> Vec<(String, String)> {
        let mut headers = Vec::with_capacity(3);
        headers.push(("content-md5".into(), md5_b64.to_owned()));
        if let Some(sc) = self
            .cfg
            .storage_class
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            headers.push(("x-cos-storage-class".into(), sc.to_owned()));
        }
        if let Some(sse) = self
            .cfg
            .server_side_encryption
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            headers.push(("x-cos-server-side-encryption".into(), sse.to_owned()));
        }
        headers
    }

    fn range_header(offset: u64, length: u64) -> Option<String> {
        if length == u64::MAX {
            if offset == 0 {
                None
            } else {
                Some(format!("bytes={offset}-"))
            }
        } else {
            Some(format!(
                "bytes={}-{}",
                offset,
                offset.saturating_add(length).saturating_sub(1)
            ))
        }
    }

    fn verify_write_crc64(&self, key: &str, expected: u64, headers: &HeaderMap) -> Result<()> {
        if !self.cfg.verify_crc64 {
            return Ok(());
        }
        if let Some(remote) = parse_crc64_header(headers) {
            if remote != expected {
                if let Some(m) = xerj_common::metrics::global_metrics() {
                    m.record_object_store_crc64_mismatch("cos", "write");
                }
                return Err(StorageError::Backend(format!(
                    "COS write CRC64 mismatch for cos://{}/{key}: local={expected}, \
                     remote={remote} [x-cos-request-id={}]",
                    self.bucket(),
                    header_str(headers, "x-cos-request-id").unwrap_or_default()
                )));
            }
        }
        Ok(())
    }

    async fn best_effort_delete_corrupt(&self, path: &str) {
        if let Err(err) = self.delete(path).await {
            warn!(
                bucket = self.bucket(),
                path,
                error = %err,
                "failed to delete COS object after CRC64 mismatch"
            );
        }
    }

    async fn initiate_multipart_upload(&self, key: &str) -> Result<String> {
        let mut headers = Vec::new();
        if let Some(sc) = self
            .cfg
            .storage_class
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            headers.push(("x-cos-storage-class".into(), sc.to_owned()));
        }
        if let Some(sse) = self
            .cfg
            .server_side_encryption
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            headers.push(("x-cos-server-side-encryption".into(), sse.to_owned()));
        }
        let query = vec![("uploads".into(), String::new())];
        self.run(OpClass::ClassA, "InitiateMultipartUpload", key, || {
            let headers = headers.clone();
            let query = query.clone();
            async move {
                let resp = self
                    .send_signed(
                        Method::POST,
                        Some(key),
                        &query,
                        &headers,
                        Some(Bytes::new()),
                        self.cfg.attempt_timeout,
                    )
                    .await?;
                let status = resp.status();
                let resp_headers = resp.headers().clone();
                let body = resp.bytes().await.map_err(|e| OpError::Retryable {
                    message: format!("reading InitiateMultipartUpload body: {e}"),
                    status: Some(status.as_u16()),
                    code: None,
                    request_id: header_str(&resp_headers, "x-cos-request-id"),
                })?;
                if !status.is_success() {
                    return Err(classify_http_error(status, &resp_headers, &body));
                }
                xml::parse_initiate_multipart_upload(&body).map_err(|e| OpError::Retryable {
                    message: e.to_string(),
                    status: Some(status.as_u16()),
                    code: None,
                    request_id: header_str(&resp_headers, "x-cos-request-id"),
                })
            }
        })
        .await
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: u32,
        data: Bytes,
    ) -> Result<(String, u64)> {
        let md5_b64 = content_md5_base64(&data);
        let local_crc = crc64::crc64_xz(&data);
        let timeout = self.timeout_for_bytes(data.len() as u64);
        let query = vec![
            ("partNumber".into(), part_number.to_string()),
            ("uploadId".into(), upload_id.to_owned()),
        ];
        let headers = vec![("content-md5".into(), md5_b64)];

        let etag = self
            .run(OpClass::ClassA, "UploadPart", key, || {
                let query = query.clone();
                let headers = headers.clone();
                let payload = data.clone();
                async move {
                    let resp = self
                        .send_signed(
                            Method::PUT,
                            Some(key),
                            &query,
                            &headers,
                            Some(payload),
                            timeout,
                        )
                        .await?;
                    let status = resp.status();
                    let resp_headers = resp.headers().clone();
                    let body = resp.bytes().await.map_err(|e| OpError::Retryable {
                        message: format!("reading UploadPart body: {e}"),
                        status: Some(status.as_u16()),
                        code: None,
                        request_id: header_str(&resp_headers, "x-cos-request-id"),
                    })?;
                    if !status.is_success() {
                        return Err(classify_http_error(status, &resp_headers, &body));
                    }
                    if self.cfg.verify_crc64 {
                        if let Some(remote_crc) = parse_crc64_header(&resp_headers) {
                            if remote_crc != local_crc {
                                if let Some(m) = xerj_common::metrics::global_metrics() {
                                    m.record_object_store_crc64_mismatch("cos", "write");
                                }
                                return Err(OpError::Retryable {
                                    message: format!(
                                        "UploadPart #{part_number} CRC64 mismatch: \
                                         local={local_crc}, remote={remote_crc}"
                                    ),
                                    status: Some(status.as_u16()),
                                    code: Some("BadDigest".into()),
                                    request_id: header_str(&resp_headers, "x-cos-request-id"),
                                });
                            }
                        }
                    }
                    let etag = header_str(&resp_headers, "etag")
                        .map(|e| e.trim_matches('"').to_owned())
                        .filter(|e| !e.is_empty())
                        .ok_or_else(|| OpError::Retryable {
                            message: format!(
                                "UploadPart #{part_number} response missing ETag header"
                            ),
                            status: Some(status.as_u16()),
                            code: None,
                            request_id: header_str(&resp_headers, "x-cos-request-id"),
                        })?;
                    Ok(etag)
                }
            })
            .await?;

        Ok((etag, local_crc))
    }

    async fn complete_multipart_upload(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[(u32, String)],
    ) -> Result<HeaderMap> {
        let part_refs: Vec<(u32, &str)> = parts.iter().map(|(n, e)| (*n, e.as_str())).collect();
        let xml_body = Bytes::from(xml::build_complete_multipart_xml(&part_refs));
        let query = vec![("uploadId".into(), upload_id.to_owned())];
        let headers = vec![("content-type".into(), "application/xml".into())];

        self.run(OpClass::ClassA, "CompleteMultipartUpload", key, || {
            let query = query.clone();
            let headers = headers.clone();
            let payload = xml_body.clone();
            async move {
                let resp = self
                    .send_signed(
                        Method::POST,
                        Some(key),
                        &query,
                        &headers,
                        Some(payload),
                        self.cfg.attempt_timeout,
                    )
                    .await?;
                let status = resp.status();
                let resp_headers = resp.headers().clone();
                let body = resp.bytes().await.map_err(|e| OpError::Retryable {
                    message: format!("reading CompleteMultipartUpload body: {e}"),
                    status: Some(status.as_u16()),
                    code: None,
                    request_id: header_str(&resp_headers, "x-cos-request-id"),
                })?;
                if !status.is_success() {
                    return Err(classify_http_error(status, &resp_headers, &body));
                }
                match xml::parse_complete_multipart_upload(&body) {
                    Ok(xml::CompleteMultipartOutcome::Success { .. }) => Ok(resp_headers),
                    Ok(xml::CompleteMultipartOutcome::Error(err)) => {
                        // COS HTTP 200 + XML <Error> trap: classify as an error,
                        // never as a completed upload.
                        let retryable = RETRYABLE_COS_CODES.contains(&err.code.as_str());
                        let req_id = header_str(&resp_headers, "x-cos-request-id")
                            .or(err.request_id.clone());
                        let msg = format!(
                            "CompleteMultipartUpload HTTP 200 XML error {} ({})",
                            err.code, err.message
                        );
                        if retryable {
                            Err(OpError::Retryable {
                                message: msg,
                                status: Some(200),
                                code: Some(err.code),
                                request_id: req_id,
                            })
                        } else {
                            Err(OpError::Permanent {
                                message: msg,
                                status: Some(200),
                                code: Some(err.code),
                                request_id: req_id,
                            })
                        }
                    }
                    Err(e) => Err(OpError::Retryable {
                        message: e.to_string(),
                        status: Some(200),
                        code: None,
                        request_id: header_str(&resp_headers, "x-cos-request-id"),
                    }),
                }
            }
        })
        .await
    }

    async fn list_v2_pages(
        &self,
        prefix: &str,
        start_after: Option<&str>,
        max_keys_total: Option<usize>,
    ) -> Result<Vec<String>> {
        let full_prefix = self.object_key(prefix);
        let full_start_after = start_after.map(|s| self.object_key(s));
        let mut keys = Vec::new();
        let mut token: Option<String> = None;
        let mut pages: u32 = 0;
        let mut seen_tokens: HashSet<String> = HashSet::new();

        loop {
            let page_limit = match max_keys_total {
                Some(cap) => {
                    let rem = cap.saturating_sub(keys.len());
                    if rem == 0 {
                        break;
                    }
                    rem.min(1000)
                }
                None => 1000,
            };

            let mut query = vec![
                ("list-type".into(), "2".into()),
                ("max-keys".into(), page_limit.to_string()),
            ];
            if !full_prefix.is_empty() {
                query.push(("prefix".into(), full_prefix.clone()));
            }
            if token.is_none() {
                if let Some(sa) = &full_start_after {
                    query.push(("start-after".into(), sa.clone()));
                }
            }
            if let Some(tok) = &token {
                query.push(("continuation-token".into(), tok.clone()));
            }

            let page = self
                .run(OpClass::ClassA, "ListObjectsV2", &full_prefix, || {
                    let query = query.clone();
                    async move {
                        let resp = self
                            .send_signed(
                                Method::GET,
                                None,
                                &query,
                                &[],
                                None,
                                self.cfg.attempt_timeout,
                            )
                            .await?;
                        let status = resp.status();
                        let resp_headers = resp.headers().clone();
                        let body = resp.bytes().await.map_err(|e| OpError::Retryable {
                            message: format!("reading ListObjectsV2 body: {e}"),
                            status: Some(status.as_u16()),
                            code: None,
                            request_id: header_str(&resp_headers, "x-cos-request-id"),
                        })?;
                        if !status.is_success() {
                            return Err(classify_http_error(status, &resp_headers, &body));
                        }
                        xml::parse_list_objects_v2(&body).map_err(|e| OpError::Retryable {
                            message: e.to_string(),
                            status: Some(status.as_u16()),
                            code: None,
                            request_id: header_str(&resp_headers, "x-cos-request-id"),
                        })
                    }
                })
                .await?;
            pages += 1;

            for key in page.keys {
                if key.ends_with('/') {
                    continue;
                }
                if let Some(rel) = self.strip_object_prefix(&key) {
                    if let Some(sa) = start_after {
                        if rel.as_str() <= sa {
                            continue;
                        }
                    }
                    keys.push(rel);
                    if max_keys_total.is_some_and(|cap| keys.len() >= cap) {
                        return Ok(keys);
                    }
                }
            }

            let next = if page.is_truncated {
                page.next_continuation_token
            } else {
                None
            };
            if let Some(next_tok) = next.as_deref() {
                if !seen_tokens.insert(next_tok.to_owned()) {
                    return Err(StorageError::Backend(format!(
                        "ListObjectsV2 cos://{}/{full_prefix} returned a continuation token it \
                         had already used after {pages} page(s); refusing to cycle",
                        self.bucket()
                    )));
                }
                let cap = self.cfg.max_list_pages;
                if pages >= cap {
                    return Err(StorageError::Backend(format!(
                        "ListObjectsV2 cos://{}/{full_prefix} is still truncated after {cap} \
                         page(s); refusing to keep listing",
                        self.bucket()
                    )));
                }
            }
            token = next;
            if token.is_none() {
                break;
            }
        }

        debug!(
            prefix = %full_prefix,
            keys = keys.len(),
            class_a_ops = pages,
            "cos list complete"
        );
        Ok(keys)
    }
}

#[async_trait]
impl StorageBackend for CosBackend {
    #[instrument(skip(self), fields(path, offset, length))]
    async fn read_range(&self, path: &str, offset: u64, length: u64) -> Result<Bytes> {
        if length == 0 {
            return Ok(Bytes::new());
        }
        let key = self.object_key(path);
        let range = Self::range_header(offset, length);

        let body = self
            .run(OpClass::ClassB, "GetObject", &key, || {
                let key = key.clone();
                let range = range.clone();
                async move {
                    let mut headers = Vec::new();
                    if let Some(r) = &range {
                        headers.push(("range".into(), r.clone()));
                    }
                    let resp = self
                        .send_signed(
                            Method::GET,
                            Some(&key),
                            &[],
                            &headers,
                            None,
                            self.cfg.attempt_timeout,
                        )
                        .await?;
                    let status = resp.status();
                    let resp_headers = resp.headers().clone();
                    let body = resp.bytes().await.map_err(|e| OpError::Retryable {
                        message: format!("reading GetObject body: {e}"),
                        status: Some(status.as_u16()),
                        code: None,
                        request_id: header_str(&resp_headers, "x-cos-request-id"),
                    })?;
                    if !status.is_success() {
                        return Err(classify_http_error(status, &resp_headers, &body));
                    }
                    // IMPORTANT: Only verify x-cos-hash-crc64ecma on HTTP 200 OK
                    // (whole-object read). COS returns the WHOLE-OBJECT CRC64 on
                    // 206 Partial Content responses, so checking it on 206 would
                    // falsely reject valid range reads.
                    if status == StatusCode::OK && self.cfg.verify_crc64 {
                        if let Some(remote_crc) = parse_crc64_header(&resp_headers) {
                            let local_crc = crc64::crc64_xz(&body);
                            if local_crc != remote_crc {
                                if let Some(m) = xerj_common::metrics::global_metrics() {
                                    m.record_object_store_crc64_mismatch("cos", "read");
                                }
                                return Err(OpError::Retryable {
                                    message: format!(
                                        "GetObject CRC64 mismatch: local={local_crc}, \
                                         remote={remote_crc}"
                                    ),
                                    status: Some(200),
                                    code: Some("BadDigest".into()),
                                    request_id: header_str(&resp_headers, "x-cos-request-id"),
                                });
                            }
                        }
                    }
                    Ok(body)
                }
            })
            .await?;

        self.ops.add_bytes_read(body.len() as u64);
        if let Some(m) = xerj_common::metrics::global_metrics() {
            m.record_object_store_bytes("cos", "read", body.len() as u64);
        }
        if length != u64::MAX && body.len() as u64 != length {
            return Err(StorageError::Backend(format!(
                "GetObject cos://{}/{key} range {}..+{length} returned {} bytes, expected {length}",
                self.bucket(),
                offset,
                body.len()
            )));
        }
        Ok(body)
    }

    async fn read_to_file(&self, path: &str, local_file: &Path) -> Result<()> {
        let key = self.object_key(path);
        let bytes_read = self
            .run(OpClass::ClassB, "GetObject", &key, || {
                let key = key.clone();
                let dest = local_file.to_path_buf();
                async move {
                    let mut resp = self
                        .send_signed(
                            Method::GET,
                            Some(&key),
                            &[],
                            &[],
                            None,
                            self.cfg.attempt_timeout,
                        )
                        .await?;
                    let status = resp.status();
                    let resp_headers = resp.headers().clone();
                    if !status.is_success() {
                        let body = resp.bytes().await.unwrap_or_default();
                        return Err(classify_http_error(status, &resp_headers, &body));
                    }
                    let req_id = header_str(&resp_headers, "x-cos-request-id");
                    if let Some(parent) = dest.parent() {
                        tokio::fs::create_dir_all(parent).await.map_err(|e| {
                            OpError::Permanent {
                                message: format!("creating parent dir {}: {e}", parent.display()),
                                status: None,
                                code: None,
                                request_id: req_id.clone(),
                            }
                        })?;
                    }
                    let file =
                        tokio::fs::File::create(&dest)
                            .await
                            .map_err(|e| OpError::Permanent {
                                message: format!("creating temp download {}: {e}", dest.display()),
                                status: None,
                                code: None,
                                request_id: req_id.clone(),
                            })?;
                    let mut writer = tokio::io::BufWriter::with_capacity(DOWNLOAD_BUF_BYTES, file);
                    let mut hasher = crc64::Crc64Hasher::new();
                    let mut total: u64 = 0;

                    loop {
                        match resp.chunk().await {
                            Ok(Some(chunk)) => {
                                hasher.update(&chunk);
                                total += chunk.len() as u64;
                                if let Err(e) = writer.write_all(&chunk).await {
                                    drop(writer);
                                    let _ = tokio::fs::remove_file(&dest).await;
                                    return Err(OpError::Permanent {
                                        message: format!(
                                            "writing downloaded chunk to {}: {e}",
                                            dest.display()
                                        ),
                                        status: None,
                                        code: None,
                                        request_id: req_id.clone(),
                                    });
                                }
                            }
                            Ok(None) => break,
                            Err(e) => {
                                drop(writer);
                                let _ = tokio::fs::remove_file(&dest).await;
                                return Err(OpError::Retryable {
                                    message: format!("streaming GetObject chunk failed: {e}"),
                                    status: Some(status.as_u16()),
                                    code: None,
                                    request_id: req_id.clone(),
                                });
                            }
                        }
                    }

                    if let Err(e) = writer.flush().await {
                        drop(writer);
                        let _ = tokio::fs::remove_file(&dest).await;
                        return Err(OpError::Permanent {
                            message: format!("flushing downloaded file {}: {e}", dest.display()),
                            status: None,
                            code: None,
                            request_id: req_id.clone(),
                        });
                    }
                    drop(writer);

                    if status == StatusCode::OK && self.cfg.verify_crc64 {
                        if let Some(remote_crc) = parse_crc64_header(&resp_headers) {
                            let local_crc = hasher.finalize();
                            if local_crc != remote_crc {
                                let _ = tokio::fs::remove_file(&dest).await;
                                if let Some(m) = xerj_common::metrics::global_metrics() {
                                    m.record_object_store_crc64_mismatch("cos", "read");
                                }
                                return Err(OpError::Retryable {
                                    message: format!(
                                        "streaming GetObject CRC64 mismatch: local={local_crc}, \
                                         remote={remote_crc}"
                                    ),
                                    status: Some(200),
                                    code: Some("BadDigest".into()),
                                    request_id: req_id,
                                });
                            }
                        }
                    }
                    Ok(total)
                }
            })
            .await?;

        self.ops.add_bytes_read(bytes_read);
        if let Some(m) = xerj_common::metrics::global_metrics() {
            m.record_object_store_bytes("cos", "read", bytes_read);
        }
        Ok(())
    }

    #[instrument(skip(self, data), fields(path, bytes = data.len()))]
    async fn write(&self, path: &str, data: &[u8]) -> Result<()> {
        let key = self.object_key(path);
        let payload = Bytes::copy_from_slice(data);
        let md5_b64 = content_md5_base64(data);
        let local_crc = crc64::crc64_xz(data);
        let headers = self.write_headers(&md5_b64);
        let timeout = self.timeout_for_bytes(data.len() as u64);

        let resp_headers = self
            .run(OpClass::ClassA, "PutObject", &key, || {
                let key = key.clone();
                let headers = headers.clone();
                let payload = payload.clone();
                async move {
                    let resp = self
                        .send_signed(
                            Method::PUT,
                            Some(&key),
                            &[],
                            &headers,
                            Some(payload),
                            timeout,
                        )
                        .await?;
                    let status = resp.status();
                    let resp_headers = resp.headers().clone();
                    let body = resp.bytes().await.unwrap_or_default();
                    if !status.is_success() {
                        return Err(classify_http_error(status, &resp_headers, &body));
                    }
                    Ok(resp_headers)
                }
            })
            .await?;

        if let Err(err) = self.verify_write_crc64(&key, local_crc, &resp_headers) {
            self.best_effort_delete_corrupt(path).await;
            return Err(err);
        }

        self.ops.add_bytes_written(data.len() as u64);
        if let Some(m) = xerj_common::metrics::global_metrics() {
            m.record_object_store_bytes("cos", "write", data.len() as u64);
        }
        Ok(())
    }

    async fn write_from_file(&self, path: &str, local_file: &Path) -> Result<()> {
        let meta = tokio::fs::metadata(local_file).await?;
        let total_bytes = meta.len();

        if total_bytes <= self.cfg.multipart_threshold_bytes {
            let data = tokio::fs::read(local_file).await?;
            return self.write(path, &data).await;
        }

        let key = self.object_key(path);
        let min_part_for_cap = total_bytes.div_ceil(MAX_MULTIPART_PARTS);
        let part_size = self
            .cfg
            .multipart_part_size_bytes
            .max(min_part_for_cap)
            .max(MIN_PART_SIZE_BYTES);
        if part_size > MAX_PART_SIZE_BYTES {
            return Err(StorageError::Backend(format!(
                "file {} ({total_bytes} bytes) exceeds COS multipart maximum ({} bytes)",
                local_file.display(),
                MAX_MULTIPART_PARTS * MAX_PART_SIZE_BYTES
            )));
        }

        let upload_id = self.initiate_multipart_upload(&key).await?;
        let part_count = total_bytes.div_ceil(part_size);
        let sem = Arc::new(tokio::sync::Semaphore::new(self.cfg.multipart_concurrency));
        let abort_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut join_set: tokio::task::JoinSet<Result<(u32, String, u64, u64)>> =
            tokio::task::JoinSet::new();

        for idx in 0..part_count {
            if abort_flag.load(Ordering::Acquire) {
                break;
            }
            let part_number = (idx + 1) as u32;
            let offset = idx * part_size;
            let len = (total_bytes - offset).min(part_size);
            let permit = sem.clone().acquire_owned().await.map_err(|_| {
                StorageError::Backend("COS multipart upload semaphore closed".into())
            })?;
            if abort_flag.load(Ordering::Acquire) {
                break;
            }
            let this = self.clone();
            let key_c = key.clone();
            let uid_c = upload_id.clone();
            let file_path = local_file.to_path_buf();
            let abort_c = Arc::clone(&abort_flag);

            join_set.spawn(async move {
                let _permit = permit;
                if abort_c.load(Ordering::Acquire) {
                    return Err(StorageError::Backend(
                        "COS multipart upload aborted due to earlier part failure".into(),
                    ));
                }
                let mut f = tokio::fs::File::open(&file_path).await?;
                f.seek(std::io::SeekFrom::Start(offset)).await?;
                let mut buf = vec![0u8; len as usize];
                f.read_exact(&mut buf).await?;
                match this
                    .upload_part(&key_c, &uid_c, part_number, Bytes::from(buf))
                    .await
                {
                    Ok((etag, part_crc)) => Ok((part_number, etag, part_crc, len)),
                    Err(e) => {
                        abort_c.store(true, Ordering::Release);
                        Err(e)
                    }
                }
            });
        }

        let mut completed_parts: Vec<(u32, String, u64, u64)> =
            Vec::with_capacity(part_count as usize);
        let mut first_err: Option<StorageError> = None;

        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok(Ok(part)) => completed_parts.push(part),
                Ok(Err(e)) => {
                    first_err = Some(e);
                    join_set.abort_all();
                    break;
                }
                Err(e) => {
                    first_err = Some(StorageError::Backend(format!(
                        "COS multipart part task failed: {e}"
                    )));
                    join_set.abort_all();
                    break;
                }
            }
        }

        if let Some(err) = first_err {
            if let Err(abort_err) = self.abort_incomplete_upload(path, &upload_id).await {
                warn!(
                    bucket = self.bucket(),
                    key = %key,
                    upload_id = %upload_id,
                    error = %abort_err,
                    "failed to abort COS multipart upload after part failure"
                );
            }
            if let Some(m) = xerj_common::metrics::global_metrics() {
                m.record_object_store_multipart("cos", "aborted");
            }
            return Err(err);
        }

        // Strict ascending part_number ordering before CompleteMultipartUpload.
        completed_parts.sort_unstable_by_key(|(num, _, _, _)| *num);
        let mut expected_total_crc = 0u64;
        for (_, _, part_crc, len) in &completed_parts {
            expected_total_crc = crc64::crc64_combine(expected_total_crc, *part_crc, *len);
        }
        let part_etags: Vec<(u32, String)> = completed_parts
            .iter()
            .map(|(num, etag, _, _)| (*num, etag.clone()))
            .collect();

        let resp_headers = match self
            .complete_multipart_upload(&key, &upload_id, &part_etags)
            .await
        {
            Ok(h) => h,
            Err(err) => {
                if let Err(abort_err) = self.abort_incomplete_upload(path, &upload_id).await {
                    warn!(
                        bucket = self.bucket(),
                        key = %key,
                        upload_id = %upload_id,
                        error = %abort_err,
                        "failed to abort COS multipart upload after Complete failure"
                    );
                }
                if let Some(m) = xerj_common::metrics::global_metrics() {
                    m.record_object_store_multipart("cos", "failed");
                }
                return Err(err);
            }
        };

        if let Err(err) = self.verify_write_crc64(&key, expected_total_crc, &resp_headers) {
            self.best_effort_delete_corrupt(path).await;
            if let Some(m) = xerj_common::metrics::global_metrics() {
                m.record_object_store_multipart("cos", "failed");
            }
            return Err(err);
        }

        self.ops.add_bytes_written(total_bytes);
        if let Some(m) = xerj_common::metrics::global_metrics() {
            m.record_object_store_bytes("cos", "write", total_bytes);
            m.record_object_store_multipart("cos", "completed");
        }
        Ok(())
    }

    fn uses_sequential_catalog(&self) -> bool {
        !self.cfg.conditional_if_match
    }

    fn supports_conditional_write(&self) -> bool {
        self.cfg.conditional_if_match
    }

    async fn read_with_etag(&self, path: &str) -> Result<(Bytes, Option<String>)> {
        let key = self.object_key(path);
        let (body, etag) = self
            .run(OpClass::ClassB, "GetObject", &key, || {
                let key = key.clone();
                async move {
                    let resp = self
                        .send_signed(
                            Method::GET,
                            Some(&key),
                            &[],
                            &[],
                            None,
                            self.cfg.attempt_timeout,
                        )
                        .await?;
                    let status = resp.status();
                    let resp_headers = resp.headers().clone();
                    let body = resp.bytes().await.map_err(|e| OpError::Retryable {
                        message: format!("reading GetObject body: {e}"),
                        status: Some(status.as_u16()),
                        code: None,
                        request_id: header_str(&resp_headers, "x-cos-request-id"),
                    })?;
                    if !status.is_success() {
                        return Err(classify_http_error(status, &resp_headers, &body));
                    }
                    if status == StatusCode::OK && self.cfg.verify_crc64 {
                        if let Some(remote_crc) = parse_crc64_header(&resp_headers) {
                            let local_crc = crc64::crc64_xz(&body);
                            if local_crc != remote_crc {
                                if let Some(m) = xerj_common::metrics::global_metrics() {
                                    m.record_object_store_crc64_mismatch("cos", "read");
                                }
                                return Err(OpError::Retryable {
                                    message: format!(
                                        "GetObject CRC64 mismatch: local={local_crc}, \
                                         remote={remote_crc}"
                                    ),
                                    status: Some(200),
                                    code: Some("BadDigest".into()),
                                    request_id: header_str(&resp_headers, "x-cos-request-id"),
                                });
                            }
                        }
                    }
                    let etag = header_str(&resp_headers, "etag")
                        .map(|e| e.trim_matches('"').to_owned())
                        .filter(|e| !e.is_empty());
                    Ok((body, etag))
                }
            })
            .await?;

        self.ops.add_bytes_read(body.len() as u64);
        if let Some(m) = xerj_common::metrics::global_metrics() {
            m.record_object_store_bytes("cos", "read", body.len() as u64);
        }
        Ok((body, etag))
    }

    async fn write_conditional(
        &self,
        path: &str,
        data: &[u8],
        condition: WriteCondition,
    ) -> Result<ConditionalWrite> {
        if matches!(condition, WriteCondition::IfMatch(_)) && !self.cfg.conditional_if_match {
            return Err(StorageError::Backend(format!(
                "COS IfMatch conditional write is disabled (cos_conditional_if_match = false; \
                 use Sequential Catalog instead) for path {path}"
            )));
        }

        let key = self.object_key(path);
        let payload = Bytes::copy_from_slice(data);
        let md5_b64 = content_md5_base64(data);
        let local_crc = crc64::crc64_xz(data);
        let mut headers = self.write_headers(&md5_b64);
        match &condition {
            WriteCondition::IfAbsent => {
                headers.push(("x-cos-forbid-overwrite".into(), "true".into()));
            }
            WriteCondition::IfMatch(etag) => {
                headers.push(("if-match".into(), format!("\"{}\"", etag.trim_matches('"'))));
            }
        }
        let timeout = self.timeout_for_bytes(data.len() as u64);

        let (outcome, resp_headers) = self
            .run(OpClass::ClassA, "PutObject", &key, || {
                let key = key.clone();
                let headers = headers.clone();
                let payload = payload.clone();
                let condition = condition.clone();
                async move {
                    let resp = self
                        .send_signed(
                            Method::PUT,
                            Some(&key),
                            &[],
                            &headers,
                            Some(payload),
                            timeout,
                        )
                        .await?;
                    let status = resp.status();
                    let resp_headers = resp.headers().clone();
                    let body = resp.bytes().await.unwrap_or_default();
                    if status.is_success() {
                        let etag = header_str(&resp_headers, "etag")
                            .map(|e| e.trim_matches('"').to_owned())
                            .filter(|e| !e.is_empty());
                        return Ok((ConditionalWrite::Written(etag), Some(resp_headers)));
                    }
                    let is_refusal = match condition {
                        WriteCondition::IfAbsent => is_forbid_overwrite_conflict(status, &body),
                        WriteCondition::IfMatch(_) => status == StatusCode::PRECONDITION_FAILED,
                    };
                    if is_refusal {
                        return Ok((ConditionalWrite::PreconditionFailed, None));
                    }
                    Err(classify_http_error(status, &resp_headers, &body))
                }
            })
            .await?;

        if matches!(outcome, ConditionalWrite::Written(_)) {
            if let Some(h) = resp_headers {
                if let Err(err) = self.verify_write_crc64(&key, local_crc, &h) {
                    self.best_effort_delete_corrupt(path).await;
                    return Err(err);
                }
            }
            self.ops.add_bytes_written(data.len() as u64);
            if let Some(m) = xerj_common::metrics::global_metrics() {
                m.record_object_store_bytes("cos", "write", data.len() as u64);
            }
        }
        Ok(outcome)
    }

    async fn delete(&self, path: &str) -> Result<()> {
        let key = self.object_key(path);
        match self
            .run(OpClass::Free, "DeleteObject", &key, || {
                let key = key.clone();
                async move {
                    let resp = self
                        .send_signed(
                            Method::DELETE,
                            Some(&key),
                            &[],
                            &[],
                            None,
                            self.cfg.attempt_timeout,
                        )
                        .await?;
                    let status = resp.status();
                    let resp_headers = resp.headers().clone();
                    if status.is_success() || status == StatusCode::NOT_FOUND {
                        return Ok(());
                    }
                    let body = resp.bytes().await.unwrap_or_default();
                    Err(classify_http_error(status, &resp_headers, &body))
                }
            })
            .await
        {
            Ok(()) => Ok(()),
            Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn delete_batch(&self, paths: &[String]) -> Result<Vec<BatchDeleteError>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let mut all_errors = Vec::new();
        for chunk in paths.chunks(MAX_DELETE_BATCH_KEYS) {
            let full_keys: Vec<String> = chunk.iter().map(|p| self.object_key(p)).collect();
            let xml_body = Bytes::from(xml::build_delete_objects_xml(&full_keys));
            let md5_b64 = content_md5_base64(&xml_body);
            let query = vec![("delete".into(), String::new())];
            let headers = vec![
                ("content-md5".into(), md5_b64),
                ("content-type".into(), "application/xml".into()),
            ];

            let errs = self
                .run(OpClass::Free, "DeleteMultipleObjects", "", || {
                    let query = query.clone();
                    let headers = headers.clone();
                    let payload = xml_body.clone();
                    async move {
                        let resp = self
                            .send_signed(
                                Method::POST,
                                None,
                                &query,
                                &headers,
                                Some(payload),
                                self.cfg.attempt_timeout,
                            )
                            .await?;
                        let status = resp.status();
                        let resp_headers = resp.headers().clone();
                        let body = resp.bytes().await.map_err(|e| OpError::Retryable {
                            message: format!("reading DeleteMultipleObjects body: {e}"),
                            status: Some(status.as_u16()),
                            code: None,
                            request_id: header_str(&resp_headers, "x-cos-request-id"),
                        })?;
                        if !status.is_success() {
                            return Err(classify_http_error(status, &resp_headers, &body));
                        }
                        if body.is_empty() {
                            return Ok(Vec::new());
                        }
                        xml::parse_delete_result(&body).map_err(|e| OpError::Retryable {
                            message: e.to_string(),
                            status: Some(status.as_u16()),
                            code: None,
                            request_id: header_str(&resp_headers, "x-cos-request-id"),
                        })
                    }
                })
                .await?;

            for mut err in errs {
                if let Some(rel) = self.strip_object_prefix(&err.path) {
                    err.path = rel;
                }
                all_errors.push(err);
            }
        }
        Ok(all_errors)
    }

    async fn exists(&self, path: &str) -> Result<bool> {
        match self.metadata(path).await {
            Ok(_) => Ok(true),
            Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        self.list_v2_pages(prefix, None, None).await
    }

    async fn list_after(
        &self,
        prefix: &str,
        start_after: &str,
        max_keys: usize,
    ) -> Result<Vec<String>> {
        if max_keys == 0 {
            return Ok(Vec::new());
        }
        self.list_v2_pages(prefix, Some(start_after), Some(max_keys))
            .await
    }

    async fn list_common_prefixes(&self, prefix: &str, delimiter: &str) -> Result<Vec<String>> {
        if delimiter.is_empty() {
            return Ok(Vec::new());
        }
        let full_prefix = self.object_key(prefix);
        let mut out = std::collections::BTreeSet::new();
        let mut token: Option<String> = None;
        let mut pages: u32 = 0;
        let mut seen_tokens: HashSet<String> = HashSet::new();

        loop {
            let mut query = vec![
                ("list-type".into(), "2".into()),
                ("delimiter".into(), delimiter.to_owned()),
                ("max-keys".into(), "1000".into()),
            ];
            if !full_prefix.is_empty() {
                query.push(("prefix".into(), full_prefix.clone()));
            }
            if let Some(tok) = &token {
                query.push(("continuation-token".into(), tok.clone()));
            }

            let page = self
                .run(OpClass::ClassA, "ListObjectsV2", &full_prefix, || {
                    let query = query.clone();
                    async move {
                        let resp = self
                            .send_signed(
                                Method::GET,
                                None,
                                &query,
                                &[],
                                None,
                                self.cfg.attempt_timeout,
                            )
                            .await?;
                        let status = resp.status();
                        let resp_headers = resp.headers().clone();
                        let body = resp.bytes().await.map_err(|e| OpError::Retryable {
                            message: format!("reading ListObjectsV2 body: {e}"),
                            status: Some(status.as_u16()),
                            code: None,
                            request_id: header_str(&resp_headers, "x-cos-request-id"),
                        })?;
                        if !status.is_success() {
                            return Err(classify_http_error(status, &resp_headers, &body));
                        }
                        xml::parse_list_objects_v2(&body).map_err(|e| OpError::Retryable {
                            message: e.to_string(),
                            status: Some(status.as_u16()),
                            code: None,
                            request_id: header_str(&resp_headers, "x-cos-request-id"),
                        })
                    }
                })
                .await?;
            pages += 1;

            for cp in page.common_prefixes {
                if let Some(rel) = self.strip_object_prefix(&cp) {
                    out.insert(rel);
                }
            }

            let next = if page.is_truncated {
                page.next_continuation_token
            } else {
                None
            };
            if let Some(next_tok) = next.as_deref() {
                if !seen_tokens.insert(next_tok.to_owned()) {
                    return Err(StorageError::Backend(format!(
                        "ListObjectsV2 (common_prefixes) cos://{}/{full_prefix} returned a \
                         repeated continuation token after {pages} page(s)",
                        self.bucket()
                    )));
                }
                let cap = self.cfg.max_list_pages;
                if pages >= cap {
                    return Err(StorageError::Backend(format!(
                        "ListObjectsV2 (common_prefixes) cos://{}/{full_prefix} still truncated \
                         after {cap} page(s)",
                        self.bucket()
                    )));
                }
            }
            token = next;
            if token.is_none() {
                break;
            }
        }

        Ok(out.into_iter().collect())
    }

    async fn metadata(&self, path: &str) -> Result<FileMetadata> {
        let key = self.object_key(path);
        let resp_headers = self
            .run(OpClass::ClassB, "HeadObject", &key, || {
                let key = key.clone();
                async move {
                    let resp = self
                        .send_signed(
                            Method::HEAD,
                            Some(&key),
                            &[],
                            &[],
                            None,
                            self.cfg.attempt_timeout,
                        )
                        .await?;
                    let status = resp.status();
                    let resp_headers = resp.headers().clone();
                    if !status.is_success() {
                        let body = resp.bytes().await.unwrap_or_default();
                        return Err(classify_http_error(status, &resp_headers, &body));
                    }
                    Ok(resp_headers)
                }
            })
            .await?;

        let size = header_str(&resp_headers, "content-length")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let modified = header_str(&resp_headers, "last-modified")
            .and_then(|s| httpdate::parse_http_date(&s).ok())
            .unwrap_or(UNIX_EPOCH);
        let etag = header_str(&resp_headers, "etag")
            .map(|e| e.trim_matches('"').to_owned())
            .filter(|e| !e.is_empty());
        let crc64ecma = parse_crc64_header(&resp_headers);

        Ok(FileMetadata {
            size,
            modified,
            created: None,
            etag,
            crc64ecma,
        })
    }

    async fn list_incomplete_uploads(&self, prefix: &str) -> Result<Vec<IncompleteUpload>> {
        let full_prefix = self.object_key(prefix);
        let mut uploads = Vec::new();
        let mut key_marker: Option<String> = None;
        let mut upload_id_marker: Option<String> = None;
        let mut pages: u32 = 0;
        let mut seen_markers: HashSet<(String, String)> = HashSet::new();

        loop {
            let mut query = vec![("uploads".into(), String::new())];
            if !full_prefix.is_empty() {
                query.push(("prefix".into(), full_prefix.clone()));
            }
            if let Some(km) = &key_marker {
                query.push(("key-marker".into(), km.clone()));
            }
            if let Some(um) = &upload_id_marker {
                query.push(("upload-id-marker".into(), um.clone()));
            }

            let page = self
                .run(
                    OpClass::ClassA,
                    "ListMultipartUploads",
                    &full_prefix,
                    || {
                        let query = query.clone();
                        async move {
                            let resp = self
                                .send_signed(
                                    Method::GET,
                                    None,
                                    &query,
                                    &[],
                                    None,
                                    self.cfg.attempt_timeout,
                                )
                                .await?;
                            let status = resp.status();
                            let resp_headers = resp.headers().clone();
                            let body = resp.bytes().await.map_err(|e| OpError::Retryable {
                                message: format!("reading ListMultipartUploads body: {e}"),
                                status: Some(status.as_u16()),
                                code: None,
                                request_id: header_str(&resp_headers, "x-cos-request-id"),
                            })?;
                            if !status.is_success() {
                                return Err(classify_http_error(status, &resp_headers, &body));
                            }
                            xml::parse_list_multipart_uploads(&body).map_err(|e| {
                                OpError::Retryable {
                                    message: e.to_string(),
                                    status: Some(status.as_u16()),
                                    code: None,
                                    request_id: header_str(&resp_headers, "x-cos-request-id"),
                                }
                            })
                        }
                    },
                )
                .await?;
            pages += 1;

            for mut u in page.uploads {
                if let Some(rel) = self.strip_object_prefix(&u.path) {
                    u.path = rel;
                    uploads.push(u);
                }
            }

            if !page.is_truncated {
                break;
            }
            let next_pair = (
                page.next_key_marker.clone().unwrap_or_default(),
                page.next_upload_id_marker.clone().unwrap_or_default(),
            );
            if next_pair.0.is_empty() && next_pair.1.is_empty() {
                break;
            }
            if !seen_markers.insert(next_pair.clone()) {
                return Err(StorageError::Backend(format!(
                    "ListMultipartUploads cos://{}/{full_prefix} returned duplicate markers after \
                     {pages} page(s); refusing to cycle",
                    self.bucket()
                )));
            }
            let cap = self.cfg.max_list_pages;
            if pages >= cap {
                return Err(StorageError::Backend(format!(
                    "ListMultipartUploads cos://{}/{full_prefix} is still truncated after {cap} \
                     page(s); refusing to keep listing",
                    self.bucket()
                )));
            }
            key_marker = page.next_key_marker;
            upload_id_marker = page.next_upload_id_marker;
        }

        Ok(uploads)
    }

    async fn abort_incomplete_upload(&self, path: &str, upload_id: &str) -> Result<()> {
        let key = self.object_key(path);
        let query = vec![("uploadId".into(), upload_id.to_owned())];
        match self
            .run(OpClass::Free, "AbortMultipartUpload", &key, || {
                let key = key.clone();
                let query = query.clone();
                async move {
                    let resp = self
                        .send_signed(
                            Method::DELETE,
                            Some(&key),
                            &query,
                            &[],
                            None,
                            self.cfg.attempt_timeout,
                        )
                        .await?;
                    let status = resp.status();
                    let resp_headers = resp.headers().clone();
                    if status.is_success() || status == StatusCode::NOT_FOUND {
                        return Ok(());
                    }
                    let body = resp.bytes().await.unwrap_or_default();
                    if xml::parse_error(&body).is_some_and(|e| e.code == "NoSuchUpload") {
                        return Ok(());
                    }
                    Err(classify_http_error(status, &resp_headers, &body))
                }
            })
            .await
        {
            Ok(()) => Ok(()),
            Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn ops(&self) -> Option<ObjectStoreOpsSnapshot> {
        Some(self.ops.snapshot())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read as _, Write as _};
    use std::sync::Mutex;

    fn connect_with_test_env(cfg: CosConfig) -> CosBackend {
        let _guard = auth::TEST_ENV_LOCK.lock().unwrap();
        let saved_id = std::env::var("COS_SECRET_ID").ok();
        let saved_key = std::env::var("COS_SECRET_KEY").ok();
        std::env::set_var("COS_SECRET_ID", "AKID_TEST");
        std::env::set_var("COS_SECRET_KEY", "SECRET_TEST");
        let backend = CosBackend::connect(cfg).expect("connect");
        match saved_id {
            Some(v) => std::env::set_var("COS_SECRET_ID", v),
            None => std::env::remove_var("COS_SECRET_ID"),
        }
        match saved_key {
            Some(v) => std::env::set_var("COS_SECRET_KEY", v),
            None => std::env::remove_var("COS_SECRET_KEY"),
        }
        backend
    }

    #[test]
    fn endpoint_routing_handles_public_internal_suffix_and_full_url() {
        let mut cfg = CosConfig::new("mybucket", "ap-guangzhou");
        cfg.appid = Some("1250000000".into());
        let r = EndpointRouting::from_config(&cfg).unwrap();
        assert_eq!(
            r.base_url,
            "https://mybucket-1250000000.cos.ap-guangzhou.myqcloud.com"
        );
        assert!(!r.path_style);

        cfg.use_internal_endpoint = true;
        let r = EndpointRouting::from_config(&cfg).unwrap();
        assert_eq!(
            r.base_url,
            "https://mybucket-1250000000.cos-internal.ap-guangzhou.tencentcos.cn"
        );

        cfg.endpoint_override = Some("cos.accelerate.myqcloud.com".into());
        let r = EndpointRouting::from_config(&cfg).unwrap();
        assert_eq!(
            r.base_url,
            "https://mybucket-1250000000.cos.accelerate.myqcloud.com"
        );
        assert!(!r.path_style);

        cfg.endpoint_override = Some("http://127.0.0.1:18080".into());
        let r = EndpointRouting::from_config(&cfg).unwrap();
        assert_eq!(r.base_url, "http://127.0.0.1:18080");
        assert_eq!(r.host_header, "127.0.0.1:18080");
        assert!(r.path_style);
        let (raw, url) = r.build_request_target(Some("xerj/a.bundle"), &[]);
        assert_eq!(raw, "/mybucket-1250000000/xerj/a.bundle");
        assert_eq!(
            url,
            "http://127.0.0.1:18080/mybucket-1250000000/xerj/a.bundle"
        );
    }

    #[test]
    fn empty_object_crc64_and_md5_constants() {
        assert_eq!(crc64::crc64_xz(b""), 0);
        assert_eq!(content_md5_base64(b""), "1B2M2Y8AsgTpgAmY7PhCfg==");
    }

    #[derive(Clone)]
    struct RecordedReq {
        method: String,
        target: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    struct ScriptedResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    struct CosHttpStub {
        url: String,
        requests: Arc<Mutex<Vec<RecordedReq>>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        addr: std::net::SocketAddr,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl CosHttpStub {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(&RecordedReq, usize) -> ScriptedResponse + Send + Sync + 'static,
        {
            let listener = xerj_common::loopback_test::expect_loopback(
                std::net::TcpListener::bind("127.0.0.1:0"),
            );
            let addr = listener.local_addr().unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let handler = Arc::new(handler);

            let thread = {
                let requests = Arc::clone(&requests);
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    let mut seq = 0usize;
                    for incoming in listener.incoming() {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let Ok(mut stream) = incoming else { continue };
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                            continue;
                        }
                        let mut parts = req_line.split_whitespace();
                        let method = parts.next().unwrap_or("").to_owned();
                        let target = parts.next().unwrap_or("").to_owned();
                        let mut headers = HashMap::new();
                        let mut content_len = 0usize;
                        loop {
                            let mut line = String::new();
                            match reader.read_line(&mut line) {
                                Ok(0) => break,
                                Ok(_) if line == "\r\n" || line == "\n" => break,
                                Ok(_) => {
                                    if let Some((k, v)) = line.split_once(':') {
                                        let lk = k.trim().to_ascii_lowercase();
                                        let lv = v.trim().to_owned();
                                        if lk == "content-length" {
                                            content_len = lv.parse().unwrap_or(0);
                                        }
                                        headers.insert(lk, lv);
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        let mut body = vec![0u8; content_len];
                        if content_len > 0 {
                            let _ = reader.read_exact(&mut body);
                        }
                        let rec = RecordedReq {
                            method,
                            target,
                            headers,
                            body,
                        };
                        let resp = handler(&rec, seq);
                        seq += 1;
                        requests.lock().unwrap().push(rec);

                        let reason = match resp.status {
                            200 => "OK",
                            204 => "No Content",
                            206 => "Partial Content",
                            404 => "Not Found",
                            409 => "Conflict",
                            412 => "Precondition Failed",
                            503 => "Service Unavailable",
                            _ => "Status",
                        };
                        let mut head = format!(
                            "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                            resp.status,
                            resp.body.len()
                        );
                        for (k, v) in &resp.headers {
                            head.push_str(&format!("{k}: {v}\r\n"));
                        }
                        head.push_str("\r\n");
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&resp.body);
                        let _ = stream.flush();
                    }
                })
            };

            Self {
                url: format!("http://{addr}"),
                requests,
                stop,
                addr,
                thread: Some(thread),
            }
        }
    }

    impl Drop for CosHttpStub {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = std::net::TcpStream::connect(self.addr);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    #[tokio::test]
    async fn list_v2_cycle_and_page_cap_are_enforced() {
        let stub = CosHttpStub::start(|_req, seq| {
            let tok = if seq % 2 == 0 { "TOK-A" } else { "TOK-B" };
            let body = format!(
                "<ListBucketResult><IsTruncated>true</IsTruncated>\
                 <NextContinuationToken>{tok}</NextContinuationToken></ListBucketResult>"
            );
            ScriptedResponse {
                status: 200,
                headers: vec![],
                body: body.into_bytes(),
            }
        });
        let backend = connect_with_test_env(
            CosConfig::new("b-125", "ap-guangzhou")
                .with_endpoint(&stub.url)
                .with_retry(RetryPolicy::none()),
        );
        let err = backend.list("").await.unwrap_err().to_string();
        assert!(err.contains("already used"), "{err}");
        assert_eq!(backend.ops().unwrap().class_a, 3);

        // Fresh tokens every page hit max_list_pages.
        let stub2 = CosHttpStub::start(|_req, seq| {
            let body = format!(
                "<ListBucketResult><IsTruncated>true</IsTruncated>\
                 <NextContinuationToken>fresh-{seq}</NextContinuationToken></ListBucketResult>"
            );
            ScriptedResponse {
                status: 200,
                headers: vec![],
                body: body.into_bytes(),
            }
        });
        let backend2 = connect_with_test_env(
            CosConfig::new("b-125", "ap-guangzhou")
                .with_endpoint(&stub2.url)
                .with_retry(RetryPolicy::none())
                .with_max_list_pages(3),
        );
        let err = backend2.list("").await.unwrap_err().to_string();
        assert!(err.contains("still truncated after 3 page(s)"), "{err}");
        assert_eq!(backend2.ops().unwrap().class_a, 3);
    }

    #[tokio::test]
    async fn retries_503_slowdown_and_counts_each_wire_attempt() {
        let stub = CosHttpStub::start(|_req, seq| {
            if seq < 2 {
                ScriptedResponse {
                    status: 503,
                    headers: vec![("x-cos-request-id".into(), format!("req-{seq}"))],
                    body: b"<Error><Code>SlowDown</Code><Message>slow</Message></Error>".to_vec(),
                }
            } else {
                let data = b"hello-cos";
                ScriptedResponse {
                    status: 200,
                    headers: vec![(
                        "x-cos-hash-crc64ecma".into(),
                        crc64::crc64_xz(data).to_string(),
                    )],
                    body: data.to_vec(),
                }
            }
        });
        let backend = connect_with_test_env(
            CosConfig::new("b-125", "ap-guangzhou")
                .with_endpoint(&stub.url)
                .with_retry(RetryPolicy {
                    max_attempts: 4,
                    initial_backoff: Duration::from_millis(5),
                    max_backoff: Duration::from_millis(20),
                }),
        );
        let got = backend.read_range("k", 0, u64::MAX).await.unwrap();
        assert_eq!(&got[..], b"hello-cos");
        let ops = backend.ops().unwrap();
        assert_eq!(ops.class_b, 3);
        assert_eq!(ops.retried, 2);
    }

    #[tokio::test]
    async fn range_206_does_not_reject_whole_object_crc64_while_200_detects_corruption() {
        let stub = CosHttpStub::start(|req, _| {
            if req.headers.contains_key("range") {
                // 206 Partial Content carries whole-object CRC64 (different from slice CRC64).
                ScriptedResponse {
                    status: 206,
                    headers: vec![("x-cos-hash-crc64ecma".into(), "999999999999".into())],
                    body: b"slice".to_vec(),
                }
            } else {
                // 200 OK with tampered CRC64 must be rejected.
                ScriptedResponse {
                    status: 200,
                    headers: vec![("x-cos-hash-crc64ecma".into(), "12345".into())],
                    body: b"corrupted-payload".to_vec(),
                }
            }
        });
        let backend = connect_with_test_env(
            CosConfig::new("b-125", "ap-guangzhou")
                .with_endpoint(&stub.url)
                .with_retry(RetryPolicy::none()),
        );
        // 206 succeeds without false CRC64 mismatch.
        let slice = backend.read_range("obj", 0, 5).await.unwrap();
        assert_eq!(&slice[..], b"slice");

        // 200 with bad CRC64 fails.
        let err = backend.read_range("obj", 0, u64::MAX).await.unwrap_err();
        assert!(err.to_string().contains("CRC64 mismatch"), "{err}");

        // Streaming read_to_file also fails and removes temp file.
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("dl.tmp");
        let err = backend.read_to_file("obj", &tmp).await.unwrap_err();
        assert!(err.to_string().contains("CRC64 mismatch"), "{err}");
        assert!(!tmp.exists(), "corrupt download temp file must be removed");
    }

    #[tokio::test]
    async fn forbid_overwrite_409_maps_to_precondition_failed() {
        let stub = CosHttpStub::start(|req, _| {
            assert_eq!(
                req.headers
                    .get("x-cos-forbid-overwrite")
                    .map(String::as_str),
                Some("true")
            );
            ScriptedResponse {
                status: 409,
                headers: vec![],
                body: b"<Error><Code>ObjectAlreadyExists</Code><Message>exists</Message></Error>"
                    .to_vec(),
            }
        });
        let backend = connect_with_test_env(
            CosConfig::new("b-125", "ap-guangzhou")
                .with_endpoint(&stub.url)
                .with_retry(RetryPolicy::none()),
        );
        let outcome = backend
            .write_conditional(
                "catalogs/seq-00000000000000000001.json",
                b"{}",
                WriteCondition::IfAbsent,
            )
            .await
            .unwrap();
        assert_eq!(outcome, ConditionalWrite::PreconditionFailed);
        assert_eq!(backend.ops().unwrap().class_a, 1);
    }

    #[tokio::test]
    async fn multipart_upload_aborts_on_part_failure() {
        let stub = CosHttpStub::start(|req, _| {
            if req.method == "POST" && req.target.contains("uploads") {
                ScriptedResponse {
                    status: 200,
                    headers: vec![],
                    body: b"<InitiateMultipartUploadResult><UploadId>up-42</UploadId></InitiateMultipartUploadResult>".to_vec(),
                }
            } else if req.method == "PUT" && req.target.contains("partNumber=1") {
                ScriptedResponse {
                    status: 200,
                    headers: vec![
                        ("etag".into(), "\"etag-p1\"".into()),
                        (
                            "x-cos-hash-crc64ecma".into(),
                            crc64::crc64_xz(&req.body).to_string(),
                        ),
                    ],
                    body: vec![],
                }
            } else if req.method == "PUT" && req.target.contains("partNumber=2") {
                ScriptedResponse {
                    status: 500,
                    headers: vec![],
                    body: b"<Error><Code>InternalError</Code><Message>boom</Message></Error>"
                        .to_vec(),
                }
            } else if req.method == "DELETE" && req.target.contains("uploadId=up-42") {
                ScriptedResponse {
                    status: 204,
                    headers: vec![],
                    body: vec![],
                }
            } else {
                ScriptedResponse {
                    status: 400,
                    headers: vec![],
                    body: vec![],
                }
            }
        });

        let mut cfg = CosConfig::new("b-125", "ap-guangzhou")
            .with_endpoint(&stub.url)
            .with_retry(RetryPolicy::none());
        cfg.multipart_part_size_bytes = MIN_PART_SIZE_BYTES;
        cfg.multipart_threshold_bytes = MIN_PART_SIZE_BYTES;
        cfg.multipart_concurrency = 1;
        let backend = connect_with_test_env(cfg);

        // Create a 6 MiB file -> 2 parts (5 MiB + 1 MiB).
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("big.bundle");
        std::fs::write(&file_path, vec![0xABu8; 6 * 1024 * 1024]).unwrap();

        let err = backend
            .write_from_file("segments/big.bundle", &file_path)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("InternalError"), "{err}");

        let reqs = stub.requests.lock().unwrap();
        assert!(
            reqs.iter()
                .any(|r| r.method == "DELETE" && r.target.contains("uploadId=up-42")),
            "failed multipart upload must send AbortMultipartUpload"
        );
    }

    #[tokio::test]
    async fn multipart_upload_succeeds_with_combined_crc64() {
        let payload = vec![0x5Au8; 6 * 1024 * 1024];
        let expected_whole_crc = crc64::crc64_xz(&payload);

        let stub = CosHttpStub::start(move |req, _| {
            if req.method == "POST" && req.target.contains("uploads") {
                ScriptedResponse {
                    status: 200,
                    headers: vec![],
                    body: b"<InitiateMultipartUploadResult><UploadId>up-99</UploadId></InitiateMultipartUploadResult>".to_vec(),
                }
            } else if req.method == "PUT" && req.target.contains("partNumber=") {
                ScriptedResponse {
                    status: 200,
                    headers: vec![
                        ("etag".into(), "\"etag-part\"".into()),
                        (
                            "x-cos-hash-crc64ecma".into(),
                            crc64::crc64_xz(&req.body).to_string(),
                        ),
                    ],
                    body: vec![],
                }
            } else if req.method == "POST" && req.target.contains("uploadId=up-99") {
                ScriptedResponse {
                    status: 200,
                    headers: vec![(
                        "x-cos-hash-crc64ecma".into(),
                        expected_whole_crc.to_string(),
                    )],
                    body: b"<CompleteMultipartUploadResult><ETag>\"final-2\"</ETag></CompleteMultipartUploadResult>".to_vec(),
                }
            } else {
                ScriptedResponse {
                    status: 400,
                    headers: vec![],
                    body: vec![],
                }
            }
        });

        let mut cfg = CosConfig::new("b-125", "ap-guangzhou")
            .with_endpoint(&stub.url)
            .with_retry(RetryPolicy::none());
        cfg.multipart_part_size_bytes = MIN_PART_SIZE_BYTES;
        cfg.multipart_threshold_bytes = MIN_PART_SIZE_BYTES;
        cfg.multipart_concurrency = 2;
        let backend = connect_with_test_env(cfg);

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("big-ok.bundle");
        std::fs::write(&file_path, &payload).unwrap();

        backend
            .write_from_file("segments/big-ok.bundle", &file_path)
            .await
            .unwrap();
        // 1 Initiate + 2 UploadPart + 1 Complete = 4 Class A ops.
        assert_eq!(backend.ops().unwrap().class_a, 4);
        assert_eq!(backend.ops().unwrap().bytes_written, payload.len() as u64);
    }

    #[tokio::test]
    async fn delete_batch_sends_content_md5_and_reports_partial_errors() {
        let stub = CosHttpStub::start(|req, _| {
            assert_eq!(req.method, "POST");
            assert!(req.target.contains("?delete"));
            let expected_md5 = content_md5_base64(&req.body);
            assert_eq!(
                req.headers.get("content-md5").map(String::as_str),
                Some(expected_md5.as_str())
            );
            ScriptedResponse {
                status: 200,
                headers: vec![],
                body: b"<DeleteResult><Error><Key>xerj/segments/bad.bundle</Key>\
                        <Code>AccessDenied</Code><Message>denied</Message></Error></DeleteResult>"
                    .to_vec(),
            }
        });
        let backend = connect_with_test_env(
            CosConfig::new("b-125", "ap-guangzhou")
                .with_prefix("xerj/")
                .with_endpoint(&stub.url)
                .with_retry(RetryPolicy::none()),
        );
        let errs = backend
            .delete_batch(&["segments/good.bundle".into(), "segments/bad.bundle".into()])
            .await
            .unwrap();
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].path, "segments/bad.bundle");
        assert_eq!(errs[0].code, "AccessDenied");
        assert_eq!(backend.ops().unwrap().free, 1);
    }

    #[tokio::test]
    async fn list_common_prefixes_discovers_index_namespaces() {
        let stub = CosHttpStub::start(|req, _| {
            assert_eq!(req.method, "GET");
            assert!(
                req.target.contains("delimiter=%2F"),
                "target={}",
                req.target
            );
            ScriptedResponse {
                status: 200,
                headers: vec![],
                body: b"<ListBucketResult><IsTruncated>false</IsTruncated>\
                        <CommonPrefixes><Prefix>xerj/indices/alpha/</Prefix></CommonPrefixes>\
                        <CommonPrefixes><Prefix>xerj/indices/beta/</Prefix></CommonPrefixes>\
                        </ListBucketResult>"
                    .to_vec(),
            }
        });
        let backend = connect_with_test_env(
            CosConfig::new("b-125", "ap-guangzhou")
                .with_prefix("xerj/")
                .with_endpoint(&stub.url)
                .with_retry(RetryPolicy::none()),
        );
        let prefixes = backend.list_common_prefixes("indices/", "/").await.unwrap();
        assert_eq!(prefixes, vec!["indices/alpha/", "indices/beta/"]);
        assert_eq!(backend.ops().unwrap().class_a, 1);
    }

    #[test]
    fn current_thread_request_does_not_poison_multi_thread_pool() {
        let stub = CosHttpStub::start(|_, _| {
            let body = b"ok";
            ScriptedResponse {
                status: 200,
                headers: vec![(
                    "x-cos-hash-crc64ecma".into(),
                    crc64::crc64_xz(body).to_string(),
                )],
                body: body.to_vec(),
            }
        });
        let mut cfg = CosConfig::new("b-125", "ap-guangzhou")
            .with_endpoint(&stub.url)
            .with_retry(RetryPolicy::none());
        cfg.attempt_timeout = Duration::from_secs(3);
        let backend = connect_with_test_env(cfg);

        // Request 1 runs on an intermittently-polled `current_thread` runtime
        // (simulating `object_io_runtime` on a `xerj-bg-*` thread), which then
        // sits idle without being dropped.
        let ct_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let got1 = ct_rt
            .block_on(backend.read_range("k", 0, u64::MAX))
            .unwrap();
        assert_eq!(&got1[..], b"ok");

        // Request 2 runs on a `multi_thread` runtime while `ct_rt` is idle.
        // Without the unpooled `current_thread` client split, Request 2 would
        // borrow the pooled connection parked on `ct_rt` and stall until timeout.
        let mt_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let started = Instant::now();
        let got2 = mt_rt
            .block_on(backend.read_range("k", 0, u64::MAX))
            .unwrap();
        assert_eq!(&got2[..], b"ok");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "multi_thread request stalled after current_thread request: {:?}",
            started.elapsed()
        );
        drop(ct_rt);
    }
}
