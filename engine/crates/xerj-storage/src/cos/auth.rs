//! Tencent Cloud COS CAM request signing (`q-sign-algorithm=sha1`) and
//! credentials loading (`env` default, optional `cvm_metadata`).
//!
//! Pure Rust using `hmac` + `sha1` already present in `engine/Cargo.lock`.
//! No secrets are ever printed in `Debug` output or error messages.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use hmac::{Hmac, KeyInit as _, Mac as _};
use sha1::{Digest as _, Sha1};

use crate::{Result, StorageError};

type HmacSha1 = Hmac<Sha1>;

/// Static or temporary Tencent Cloud COS credentials.
#[derive(Clone, PartialEq, Eq)]
pub struct CosCredentials {
    pub secret_id: String,
    pub secret_key: String,
    pub session_token: Option<String>,
    /// Expiration timestamp for STS / CVM metadata credentials (`None` for
    /// static credentials from the environment).
    pub expires_at: Option<SystemTime>,
}

impl fmt::Debug for CosCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CosCredentials")
            .field("secret_id", &"<redacted>")
            .field("secret_key", &"<redacted>")
            .field("has_session_token", &self.session_token.is_some())
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Where [`CosCredentialsProvider`] obtains COS credentials.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum CosCredentialsSource {
    /// Static or STS credentials from environment variables only (default).
    #[default]
    Env,
    /// Temporary CAM role credentials from Tencent Cloud CVM/TKE instance
    /// metadata (`http://metadata.tencentyun.com/latest/meta-data/cam/security-credentials/`).
    /// Opt-in only: never probed unless explicitly configured.
    CvmMetadata {
        role: Option<String>,
        /// Optional base URL override (used by local tests).
        metadata_base_url: Option<String>,
    },
}

/// Read COS credentials from the environment.
///
/// Priority:
/// 1. `COS_SECRET_ID` + `COS_SECRET_KEY` (+ optional `COS_SESSION_TOKEN`)
/// 2. `TENCENTCLOUD_SECRET_ID` + `TENCENTCLOUD_SECRET_KEY` (+ optional `TENCENTCLOUD_SECURITY_TOKEN`)
///
/// Error messages name only the variable names, never any credential value.
pub fn credentials_from_env() -> Result<CosCredentials> {
    fn non_empty(var: &str) -> Option<String> {
        std::env::var(var).ok().filter(|v| !v.trim().is_empty())
    }

    let cos_id = non_empty("COS_SECRET_ID");
    let cos_key = non_empty("COS_SECRET_KEY");
    match (cos_id, cos_key) {
        (Some(secret_id), Some(secret_key)) => {
            return Ok(CosCredentials {
                secret_id,
                secret_key,
                session_token: non_empty("COS_SESSION_TOKEN"),
                expires_at: None,
            });
        }
        (Some(_), None) => {
            return Err(StorageError::Backend(
                "COS credentials incomplete: COS_SECRET_ID is set but COS_SECRET_KEY is not".into(),
            ));
        }
        (None, Some(_)) => {
            return Err(StorageError::Backend(
                "COS credentials incomplete: COS_SECRET_KEY is set but COS_SECRET_ID is not".into(),
            ));
        }
        (None, None) => {}
    }

    let tc_id = non_empty("TENCENTCLOUD_SECRET_ID");
    let tc_key = non_empty("TENCENTCLOUD_SECRET_KEY");
    match (tc_id, tc_key) {
        (Some(secret_id), Some(secret_key)) => Ok(CosCredentials {
            secret_id,
            secret_key,
            session_token: non_empty("TENCENTCLOUD_SECURITY_TOKEN"),
            expires_at: None,
        }),
        (Some(_), None) => Err(StorageError::Backend(
            "COS credentials incomplete: TENCENTCLOUD_SECRET_ID is set but \
             TENCENTCLOUD_SECRET_KEY is not"
                .into(),
        )),
        (None, Some(_)) => Err(StorageError::Backend(
            "COS credentials incomplete: TENCENTCLOUD_SECRET_KEY is set but \
             TENCENTCLOUD_SECRET_ID is not"
                .into(),
        )),
        (None, None) => Err(StorageError::Backend(
            "COS credentials missing: set COS_SECRET_ID and COS_SECRET_KEY \
             (or TENCENTCLOUD_SECRET_ID and TENCENTCLOUD_SECRET_KEY) in the environment"
                .into(),
        )),
    }
}

/// Default Tencent Cloud CVM CAM metadata base URL.
const DEFAULT_CVM_METADATA_URL: &str =
    "http://metadata.tencentyun.com/latest/meta-data/cam/security-credentials/";

/// Refresh CVM temporary credentials when fewer than 5 minutes remain.
const CVM_REFRESH_LEAD_TIME: Duration = Duration::from_secs(5 * 60);

/// Thread-safe COS credentials provider supporting static env creds and
/// single-flight refreshing CVM metadata creds.
#[derive(Debug)]
pub struct CosCredentialsProvider {
    source: CosCredentialsSource,
    cached: ArcSwap<Option<CosCredentials>>,
    refresh_lock: tokio::sync::Mutex<()>,
    http: Option<reqwest::Client>,
}

impl CosCredentialsProvider {
    pub fn new(source: CosCredentialsSource, connect_timeout: Duration) -> Result<Self> {
        match &source {
            CosCredentialsSource::Env => {
                let creds = credentials_from_env()?;
                Ok(Self {
                    source,
                    cached: ArcSwap::from_pointee(Some(creds)),
                    refresh_lock: tokio::sync::Mutex::new(()),
                    http: None,
                })
            }
            CosCredentialsSource::CvmMetadata { .. } => {
                let http = reqwest::Client::builder()
                    .connect_timeout(connect_timeout)
                    .timeout(Duration::from_secs(5))
                    .no_proxy()
                    .build()
                    .map_err(|e| {
                        StorageError::Backend(format!(
                            "failed to construct COS CVM metadata HTTP client: {e}"
                        ))
                    })?;
                Ok(Self {
                    source,
                    cached: ArcSwap::from_pointee(None),
                    refresh_lock: tokio::sync::Mutex::new(()),
                    http: Some(http),
                })
            }
        }
    }

    /// Return currently valid credentials, refreshing via CVM metadata if
    /// configured and within [`CVM_REFRESH_LEAD_TIME`] of expiry.
    pub async fn current(&self) -> Result<CosCredentials> {
        let now = SystemTime::now();
        if let Some(creds) = self.cached.load().as_ref() {
            if !needs_refresh(creds, now) {
                return Ok(creds.clone());
            }
        }
        match &self.source {
            CosCredentialsSource::Env => {
                // Static env credentials never expire; reload only if absent.
                let creds = credentials_from_env()?;
                self.cached.store(Arc::new(Some(creds.clone())));
                Ok(creds)
            }
            CosCredentialsSource::CvmMetadata {
                role,
                metadata_base_url,
            } => {
                let _guard = self.refresh_lock.lock().await;
                let now = SystemTime::now();
                if let Some(creds) = self.cached.load().as_ref() {
                    if !needs_refresh(creds, now) {
                        return Ok(creds.clone());
                    }
                }
                let creds = self
                    .fetch_cvm_metadata(
                        role.as_deref(),
                        metadata_base_url
                            .as_deref()
                            .unwrap_or(DEFAULT_CVM_METADATA_URL),
                    )
                    .await?;
                self.cached.store(Arc::new(Some(creds.clone())));
                Ok(creds)
            }
        }
    }

    async fn fetch_cvm_metadata(
        &self,
        role: Option<&str>,
        base_url: &str,
    ) -> Result<CosCredentials> {
        let client = self.http.as_ref().ok_or_else(|| {
            StorageError::Backend("COS CVM metadata HTTP client not initialized".into())
        })?;
        let base = base_url.trim_end_matches('/');
        let role_name = match role.map(str::trim).filter(|r| !r.is_empty()) {
            Some(r) => r.to_owned(),
            None => {
                let resp = client.get(format!("{base}/")).send().await.map_err(|e| {
                    StorageError::Backend(format!(
                        "COS CVM metadata role lookup at {base}/ failed: {e}"
                    ))
                })?;
                if !resp.status().is_success() {
                    return Err(StorageError::Backend(format!(
                        "COS CVM metadata role lookup returned HTTP {}",
                        resp.status().as_u16()
                    )));
                }
                let body = resp.text().await.map_err(|e| {
                    StorageError::Backend(format!("reading COS CVM metadata role body: {e}"))
                })?;
                body.lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .ok_or_else(|| {
                        StorageError::Backend("COS CVM metadata returned no CAM role name".into())
                    })?
                    .to_owned()
            }
        };

        let url = format!("{base}/{}", rfc3986_encode(&role_name));
        let resp = client.get(&url).send().await.map_err(|e| {
            StorageError::Backend(format!(
                "COS CVM metadata credentials fetch for role {role_name:?} failed: {e}"
            ))
        })?;
        if !resp.status().is_success() {
            return Err(StorageError::Backend(format!(
                "COS CVM metadata credentials fetch for role {role_name:?} returned HTTP {}",
                resp.status().as_u16()
            )));
        }
        let payload: serde_json::Value = resp.json().await.map_err(|e| {
            StorageError::Backend(format!(
                "parsing COS CVM metadata JSON for role {role_name:?}: {e}"
            ))
        })?;
        if let Some(code) = payload.get("Code").and_then(|v| v.as_str()) {
            if code != "Success" {
                return Err(StorageError::Backend(format!(
                    "COS CVM metadata returned non-success Code {code:?} for role {role_name:?}"
                )));
            }
        }
        let secret_id = payload
            .get("TmpSecretId")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                StorageError::Backend("COS CVM metadata response missing TmpSecretId".into())
            })?
            .to_owned();
        let secret_key = payload
            .get("TmpSecretKey")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                StorageError::Backend("COS CVM metadata response missing TmpSecretKey".into())
            })?
            .to_owned();
        let session_token = payload
            .get("Token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let expires_at = payload
            .get("ExpiredTime")
            .and_then(|v| v.as_u64())
            .map(|secs| UNIX_EPOCH + Duration::from_secs(secs))
            .or_else(|| {
                payload
                    .get("Expiration")
                    .and_then(|v| v.as_str())
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|dt| SystemTime::from(dt.with_timezone(&chrono::Utc)))
            });

        Ok(CosCredentials {
            secret_id,
            secret_key,
            session_token,
            expires_at,
        })
    }
}

fn needs_refresh(creds: &CosCredentials, now: SystemTime) -> bool {
    match creds.expires_at {
        None => false,
        Some(exp) => match exp.duration_since(now) {
            Ok(remaining) => remaining <= CVM_REFRESH_LEAD_TIME,
            Err(_) => true,
        },
    }
}

// ── RFC 3986 percent encoding ────────────────────────────────────────────────

/// Percent-encode every byte outside RFC 3986 unreserved (`A-Za-z0-9-_.~`),
/// using uppercase hex (`%20` for space, never `+`).
pub fn rfc3986_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if is_unreserved(byte) {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX_UPPER[(byte >> 4) as usize] as char);
            out.push(HEX_UPPER[(byte & 0x0F) as usize] as char);
        }
    }
    out
}

/// Percent-encode a COS object URI path while keeping `/` path separators intact.
pub fn encode_uri_path(raw_path: &str) -> String {
    let mut out = String::with_capacity(raw_path.len() + 8);
    for byte in raw_path.bytes() {
        if is_unreserved(byte) || byte == b'/' {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX_UPPER[(byte >> 4) as usize] as char);
            out.push(HEX_UPPER[(byte & 0x0F) as usize] as char);
        }
    }
    out
}

const fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~')
}

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX_LOWER[(b >> 4) as usize] as char);
        s.push(HEX_LOWER[(b & 0x0F) as usize] as char);
    }
    s
}

fn hmac_sha1_hex(key: &[u8], data: &[u8]) -> String {
    let mut mac = HmacSha1::new_from_slice(key).expect("HMAC-SHA1 accepts any key length");
    mac.update(data);
    hex_lower(&mac.finalize().into_bytes())
}

// ── COS CAM Signature ────────────────────────────────────────────────────────

/// Compute the Tencent Cloud COS `Authorization` header value for a request
/// using the current wall clock (`[now - 60, now + 600]`).
///
/// - `method`: HTTP verb (`"GET"`, `"PUT"`, `"POST"`, `"DELETE"`, `"HEAD"`)
/// - `raw_uri_path`: **unencoded** canonical path starting with `'/'`
/// - `query_params`: raw `(key, value)` pairs (empty value for flag params like
///   `("uploads", "")` or `("delete", "")`)
/// - `headers`: `(name, value)` pairs to sign (`host`, `content-length`,
///   `content-md5`, and every `x-cos-*` header)
pub fn sign_request(
    creds: &CosCredentials,
    method: &str,
    raw_uri_path: &str,
    query_params: &[(String, String)],
    headers: &[(String, String)],
) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let start = now.saturating_sub(60);
    let end = now.saturating_add(600);
    sign_request_with_window(
        creds,
        method,
        raw_uri_path,
        query_params,
        headers,
        start,
        end,
    )
}

/// Deterministic [`sign_request`] with explicit `[start_ts, end_ts]` window.
pub fn sign_request_with_window(
    creds: &CosCredentials,
    method: &str,
    raw_uri_path: &str,
    query_params: &[(String, String)],
    headers: &[(String, String)],
    start_ts: u64,
    end_ts: u64,
) -> String {
    let key_time = format!("{start_ts};{end_ts}");
    let sign_key = hmac_sha1_hex(creds.secret_key.as_bytes(), key_time.as_bytes());

    let http_uri = if raw_uri_path.starts_with('/') {
        raw_uri_path.to_owned()
    } else {
        format!("/{raw_uri_path}")
    };

    // Canonical query parameters: lowercase key then RFC 3986 encode, sorted by key.
    let mut norm_params: Vec<(String, String)> = query_params
        .iter()
        .map(|(k, v)| (rfc3986_encode(&k.to_ascii_lowercase()), rfc3986_encode(v)))
        .collect();
    norm_params.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let url_param_list = norm_params
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let http_params = norm_params
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");

    // Canonical headers: lowercase name then RFC 3986 encode, trimmed value, sorted by name.
    let mut norm_headers: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| {
            (
                rfc3986_encode(&k.to_ascii_lowercase()),
                rfc3986_encode(v.trim()),
            )
        })
        .collect();
    norm_headers.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let header_list = norm_headers
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let http_headers = norm_headers
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");

    let http_string = format!(
        "{}\n{}\n{}\n{}\n",
        method.to_ascii_lowercase(),
        http_uri,
        http_params,
        http_headers
    );
    let sha1_http = hex_lower(&Sha1::digest(http_string.as_bytes()));
    let string_to_sign = format!("sha1\n{key_time}\n{sha1_http}\n");
    let signature = hmac_sha1_hex(sign_key.as_bytes(), string_to_sign.as_bytes());

    format!(
        "q-sign-algorithm=sha1&q-ak={}&q-sign-time={key_time}&q-key-time={key_time}\
         &q-header-list={header_list}&q-url-param-list={url_param_list}&q-signature={signature}",
        creds.secret_id
    )
}

#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    /// Official Tencent Cloud COS signature calculation test vector
    /// (https://cloud.tencent.com/document/product/436/7778).
    #[test]
    fn official_cos_signature_vector_matches() {
        let creds = CosCredentials {
            secret_id: "AKIDQjz3ltompjBvh5Sq3ifthdkbhDuH".into(),
            secret_key: "Gu5t9xGARNpq86cd98joQYCN3Cozk1qA".into(),
            session_token: None,
            expires_at: None,
        };
        let params = vec![
            ("prefix".into(), "example-folder/".into()),
            ("delimiter".into(), "/".into()),
            ("max-keys".into(), "10".into()),
        ];
        let headers = vec![
            (
                "Host".into(),
                "examplebucket-1250000000.cos.ap-shanghai.myqcloud.com".into(),
            ),
            ("Date".into(), "Thu, 16 May 2019 06:45:51 GMT".into()),
        ];

        // Verify intermediate steps and final Authorization header.
        let auth = sign_request_with_window(
            &creds, "GET", "/", &params, &headers, 1557989151, 1557996351,
        );

        let expected_sign_key =
            hmac_sha1_hex(creds.secret_key.as_bytes(), b"1557989151;1557996351");
        assert_eq!(
            expected_sign_key,
            "7d46929ae0bf905dba33aa489b7570118882520b"
        );
        assert!(
            auth.contains("q-header-list=date;host"),
            "headers must be lowercased and sorted: {auth}"
        );
        assert!(
            auth.contains("q-url-param-list=delimiter;max-keys;prefix"),
            "params must be lowercased and sorted: {auth}"
        );
        assert_eq!(
            auth,
            "q-sign-algorithm=sha1&q-ak=AKIDQjz3ltompjBvh5Sq3ifthdkbhDuH\
             &q-sign-time=1557989151;1557996351&q-key-time=1557989151;1557996351\
             &q-header-list=date;host&q-url-param-list=delimiter;max-keys;prefix\
             &q-signature=4ee21d86541fc4ef9aa9c33faf40fe4fa064c406"
        );
    }

    #[test]
    fn empty_flag_query_params_and_security_token_are_canonicalized() {
        let creds = CosCredentials {
            secret_id: "AKIDTEST".into(),
            secret_key: "SECRETKEY".into(),
            session_token: Some("tok+1/2=".into()),
            expires_at: None,
        };
        let params = vec![
            ("uploads".into(), String::new()),
            ("partNumber".into(), "2".into()),
            ("uploadId".into(), "up/123".into()),
        ];
        let headers = vec![
            (
                "host".into(),
                "b-1250000000.cos.ap-guangzhou.myqcloud.com".into(),
            ),
            ("x-cos-security-token".into(), "tok+1/2=".into()),
        ];
        let auth = sign_request_with_window(
            &creds,
            "POST",
            "/xerj/indices/logs/a b.bundle",
            &params,
            &headers,
            1_700_000_000,
            1_700_000_600,
        );
        assert!(
            auth.contains("q-url-param-list=partnumber;uploadid;uploads"),
            "got: {auth}"
        );
        assert!(
            auth.contains("q-header-list=host;x-cos-security-token"),
            "got: {auth}"
        );
        // Debug formatting must never leak credentials.
        let dbg = format!("{creds:?}");
        assert!(!dbg.contains("AKIDTEST"));
        assert!(!dbg.contains("SECRETKEY"));
        assert!(!dbg.contains("tok+1/2="));
    }

    #[test]
    fn env_credentials_precedence_and_errors_never_echo_secrets() {
        let _guard = TEST_ENV_LOCK.lock().unwrap();
        let vars = [
            "COS_SECRET_ID",
            "COS_SECRET_KEY",
            "COS_SESSION_TOKEN",
            "TENCENTCLOUD_SECRET_ID",
            "TENCENTCLOUD_SECRET_KEY",
            "TENCENTCLOUD_SECURITY_TOKEN",
        ];
        let saved: Vec<_> = vars.iter().map(|v| (*v, std::env::var(v).ok())).collect();
        for v in vars {
            std::env::remove_var(v);
        }

        // Missing both sets -> clear error listing variable names.
        let err = credentials_from_env().unwrap_err().to_string();
        assert!(err.contains("COS_SECRET_ID") && err.contains("COS_SECRET_KEY"));

        // Half-configured COS_SECRET_ID -> error without echoing value.
        std::env::set_var("COS_SECRET_ID", "SUPER_SECRET_ID_VALUE");
        let err = credentials_from_env().unwrap_err().to_string();
        assert!(err.contains("COS_SECRET_KEY"));
        assert!(!err.contains("SUPER_SECRET_ID_VALUE"));

        // Fallback to TENCENTCLOUD_* when COS_* absent.
        std::env::remove_var("COS_SECRET_ID");
        std::env::set_var("TENCENTCLOUD_SECRET_ID", "tc-id");
        std::env::set_var("TENCENTCLOUD_SECRET_KEY", "tc-key");
        std::env::set_var("TENCENTCLOUD_SECURITY_TOKEN", "tc-tok");
        let c = credentials_from_env().unwrap();
        assert_eq!(c.secret_id, "tc-id");
        assert_eq!(c.secret_key, "tc-key");
        assert_eq!(c.session_token.as_deref(), Some("tc-tok"));

        // COS_* wins over TENCENTCLOUD_*.
        std::env::set_var("COS_SECRET_ID", "cos-id");
        std::env::set_var("COS_SECRET_KEY", "cos-key");
        let c = credentials_from_env().unwrap();
        assert_eq!(c.secret_id, "cos-id");
        assert_eq!(c.secret_key, "cos-key");
        assert_eq!(c.session_token, None);

        for (v, val) in saved {
            match val {
                Some(val) => std::env::set_var(v, val),
                None => std::env::remove_var(v),
            }
        }
    }

    #[test]
    fn encode_uri_path_preserves_slashes_and_encodes_spaces() {
        assert_eq!(
            encode_uri_path("/xerj/indices/a b/c&d.bundle"),
            "/xerj/indices/a%20b/c%26d.bundle"
        );
    }

    #[tokio::test]
    async fn cvm_metadata_fetches_role_and_caches_temporary_credentials() {
        use std::io::{BufRead, BufReader, Write as _};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let exp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;

        let thread = {
            let hits = Arc::clone(&hits);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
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
                    loop {
                        let mut line = String::new();
                        match reader.read_line(&mut line) {
                            Ok(0) => break,
                            Ok(_) if line == "\r\n" || line == "\n" => break,
                            Ok(_) => continue,
                            Err(_) => break,
                        }
                    }
                    hits.fetch_add(1, Ordering::Relaxed);
                    let target = req_line.split_whitespace().nth(1).unwrap_or("");
                    let body = if target.ends_with("/security-credentials/") {
                        "xerj-cos-role\n".to_string()
                    } else if target.ends_with("/xerj-cos-role") {
                        format!(
                            r#"{{"Code":"Success","TmpSecretId":"TMP_ID","TmpSecretKey":"TMP_KEY","Token":"TMP_TOK","ExpiredTime":{exp}}}"#
                        )
                    } else {
                        String::new()
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(body.as_bytes());
                    let _ = stream.flush();
                }
            })
        };

        let provider = CosCredentialsProvider::new(
            CosCredentialsSource::CvmMetadata {
                role: None,
                metadata_base_url: Some(format!(
                    "http://{addr}/latest/meta-data/cam/security-credentials/"
                )),
            },
            Duration::from_secs(2),
        )
        .unwrap();

        let c1 = provider.current().await.unwrap();
        assert_eq!(c1.secret_id, "TMP_ID");
        assert_eq!(c1.secret_key, "TMP_KEY");
        assert_eq!(c1.session_token.as_deref(), Some("TMP_TOK"));
        assert_eq!(hits.load(Ordering::Relaxed), 2);

        // Second call within valid TTL hits cache (zero extra HTTP requests).
        let c2 = provider.current().await.unwrap();
        assert_eq!(c2, c1);
        assert_eq!(hits.load(Ordering::Relaxed), 2);

        stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(addr);
        let _ = thread.join();
    }
}
