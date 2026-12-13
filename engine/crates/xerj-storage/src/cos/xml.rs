//! Tencent Cloud COS XML request builders and streaming `quick-xml` parsers.
//!
//! Uses `quick-xml` pull parsing (O(depth) memory) and properly reassembles
//! `Event::Text`, `Event::CData`, and `Event::GeneralRef` (`quick-xml >= 0.38`
//! emits XML entities like `&amp;` as separate `GeneralRef` events).

use std::time::{SystemTime, UNIX_EPOCH};

use quick_xml::events::Event;
use quick_xml::Reader;

use crate::backend::{BatchDeleteError, IncompleteUpload};
use crate::{Result, StorageError};

/// Parsed COS XML `<Error>` response body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CosXmlError {
    pub code: String,
    pub message: String,
    pub request_id: Option<String>,
}

/// Parsed COS `ListObjectsV2` (`GET /?list-type=2`) response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListObjectsV2Response {
    pub keys: Vec<String>,
    pub common_prefixes: Vec<String>,
    pub is_truncated: bool,
    pub next_continuation_token: Option<String>,
}

/// Outcome of parsing a `CompleteMultipartUpload` (`POST /<key>?uploadId=...`)
/// HTTP 200 response body.
///
/// COS (like S3) can send HTTP `200 OK` headers and then emit an XML `<Error>`
/// body if server-side assembly fails. Callers MUST handle the `Error` variant
/// as a failed/retryable upload, never as success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompleteMultipartOutcome {
    Success { etag: Option<String> },
    Error(CosXmlError),
}

/// Parsed COS `ListMultipartUploads` (`GET /?uploads`) response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListMultipartUploadsResponse {
    pub uploads: Vec<IncompleteUpload>,
    pub is_truncated: bool,
    pub next_key_marker: Option<String>,
    pub next_upload_id_marker: Option<String>,
}

fn resolve_general_ref(r: &quick_xml::events::BytesRef<'_>) -> Option<String> {
    let name = String::from_utf8_lossy(r.as_ref()).into_owned();
    if let Some(hexpart) = name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")) {
        return u32::from_str_radix(hexpart, 16)
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string());
    }
    if let Some(dec) = name.strip_prefix('#') {
        return dec
            .parse::<u32>()
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string());
    }
    quick_xml::escape::resolve_predefined_entity(&name).map(str::to_string)
}

fn push_text_event(ev: Event<'_>, buf: &mut String) {
    match ev {
        Event::Text(e) => {
            buf.push_str(&String::from_utf8_lossy(e.as_ref()));
        }
        Event::CData(e) => {
            buf.push_str(&String::from_utf8_lossy(e.as_ref()));
        }
        Event::GeneralRef(r) => {
            if let Some(ch) = resolve_general_ref(&r) {
                buf.push_str(&ch);
            }
        }
        _ => {}
    }
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Build the XML payload for `POST /<key>?uploadId=<id>` (`CompleteMultipartUpload`).
///
/// Parts MUST already be sorted in ascending `part_number` order.
pub fn build_complete_multipart_xml(parts: &[(u32, &str)]) -> Vec<u8> {
    let mut xml = String::from("<CompleteMultipartUpload>");
    for (part_number, etag) in parts {
        let clean = etag.trim_matches('"');
        xml.push_str("<Part><PartNumber>");
        xml.push_str(&part_number.to_string());
        xml.push_str("</PartNumber><ETag>\"");
        xml.push_str(&xml_escape(clean));
        xml.push_str("\"</ETag></Part>");
    }
    xml.push_str("</CompleteMultipartUpload>");
    xml.into_bytes()
}

/// Build the XML payload for `POST /?delete` (`DeleteMultipleObjects`).
///
/// Uses `<Quiet>true</Quiet>` so COS returns only `<Error>` entries (if any),
/// minimizing response size.
pub fn build_delete_objects_xml(keys: &[String]) -> Vec<u8> {
    let mut xml = String::from("<Delete><Quiet>true</Quiet>");
    for key in keys {
        xml.push_str("<Object><Key>");
        xml.push_str(&xml_escape(key));
        xml.push_str("</Key></Object>");
    }
    xml.push_str("</Delete>");
    xml.into_bytes()
}

/// Parse a COS XML `<Error>` body if the payload is an XML error document.
pub fn parse_error(xml: &[u8]) -> Option<CosXmlError> {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut in_error = false;
    let mut current_tag: Option<String> = None;
    let mut text = String::new();
    let mut code = String::new();
    let mut message = String::new();
    let mut request_id: Option<String> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                if !in_error {
                    if name == "Error" {
                        in_error = true;
                    } else {
                        return None;
                    }
                } else {
                    current_tag = Some(name);
                    text.clear();
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                if in_error {
                    if name == "Error" {
                        break;
                    }
                    if current_tag.as_deref() == Some(name.as_str()) {
                        match name.as_str() {
                            "Code" => code = text.trim().to_owned(),
                            "Message" => message = text.trim().to_owned(),
                            "RequestId" => {
                                let v = text.trim();
                                if !v.is_empty() {
                                    request_id = Some(v.to_owned());
                                }
                            }
                            _ => {}
                        }
                        current_tag = None;
                        text.clear();
                    }
                }
            }
            Ok(ev @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_)))
                if current_tag.is_some() =>
            {
                push_text_event(ev, &mut text);
            }
            Ok(Event::Eof) => break,
            Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }

    if in_error && (!code.is_empty() || !message.is_empty()) {
        Some(CosXmlError {
            code,
            message,
            request_id,
        })
    } else {
        None
    }
}

/// Parse a COS `ListObjectsV2` (`ListBucketResult`) XML response.
pub fn parse_list_objects_v2(xml: &[u8]) -> Result<ListObjectsV2Response> {
    if let Some(err) = parse_error(xml) {
        return Err(StorageError::Backend(format!(
            "COS ListObjectsV2 XML error {}: {}",
            err.code, err.message
        )));
    }
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut keys = Vec::new();
    let mut common_prefixes = Vec::new();
    let mut is_truncated = false;
    let mut next_continuation_token: Option<String> = None;

    let mut in_contents = false;
    let mut in_common_prefixes = false;
    let mut current_tag: Option<String> = None;
    let mut text = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                if name == "Contents" {
                    in_contents = true;
                } else if name == "CommonPrefixes" {
                    in_common_prefixes = true;
                } else if (in_contents && name == "Key")
                    || (in_common_prefixes && name == "Prefix")
                    || (!in_contents
                        && !in_common_prefixes
                        && matches!(name.as_str(), "IsTruncated" | "NextContinuationToken"))
                {
                    current_tag = Some(name);
                    text.clear();
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                if name == "Contents" {
                    in_contents = false;
                } else if name == "CommonPrefixes" {
                    in_common_prefixes = false;
                } else if current_tag.as_deref() == Some(name.as_str()) {
                    match name.as_str() {
                        "Key" if in_contents => keys.push(text.clone()),
                        "Prefix" if in_common_prefixes => common_prefixes.push(text.clone()),
                        "IsTruncated" => is_truncated = text.trim().eq_ignore_ascii_case("true"),
                        "NextContinuationToken" => {
                            let v = text.trim();
                            if !v.is_empty() {
                                next_continuation_token = Some(v.to_owned());
                            }
                        }
                        _ => {}
                    }
                    current_tag = None;
                    text.clear();
                }
            }
            Ok(ev @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_)))
                if current_tag.is_some() =>
            {
                push_text_event(ev, &mut text);
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(StorageError::Backend(format!(
                    "failed to parse COS ListBucketResult XML: {e}"
                )));
            }
            _ => {}
        }
        buf.clear();
    }

    Ok(ListObjectsV2Response {
        keys,
        common_prefixes,
        is_truncated,
        next_continuation_token,
    })
}

/// Parse `<InitiateMultipartUploadResult>` and return `<UploadId>`.
pub fn parse_initiate_multipart_upload(xml: &[u8]) -> Result<String> {
    if let Some(err) = parse_error(xml) {
        return Err(StorageError::Backend(format!(
            "COS InitiateMultipartUpload XML error {}: {}",
            err.code, err.message
        )));
    }
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut in_upload_id = false;
    let mut upload_id = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.local_name().as_ref() == b"UploadId" => {
                in_upload_id = true;
                upload_id.clear();
            }
            Ok(Event::End(e)) if e.local_name().as_ref() == b"UploadId" => {
                in_upload_id = false;
                if !upload_id.trim().is_empty() {
                    return Ok(upload_id.trim().to_owned());
                }
            }
            Ok(ev @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_))) if in_upload_id => {
                push_text_event(ev, &mut upload_id);
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(StorageError::Backend(format!(
                    "failed to parse COS InitiateMultipartUploadResult XML: {e}"
                )));
            }
            _ => {}
        }
        buf.clear();
    }

    Err(StorageError::Backend(
        "COS InitiateMultipartUploadResult XML missing UploadId".into(),
    ))
}

/// Parse a `CompleteMultipartUpload` HTTP 200 XML body.
///
/// Explicitly detects `<Error>` root elements inside HTTP 200 responses so
/// server-side assembly failures are never mistaken for completed uploads.
pub fn parse_complete_multipart_upload(xml: &[u8]) -> Result<CompleteMultipartOutcome> {
    if let Some(err) = parse_error(xml) {
        return Ok(CompleteMultipartOutcome::Error(err));
    }
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut saw_root = false;
    let mut in_etag = false;
    let mut etag_text = String::new();
    let mut etag: Option<String> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                if !saw_root {
                    if name != "CompleteMultipartUploadResult" {
                        return Err(StorageError::Backend(format!(
                            "unexpected COS CompleteMultipartUpload XML root <{name}>"
                        )));
                    }
                    saw_root = true;
                } else if name == "ETag" {
                    in_etag = true;
                    etag_text.clear();
                }
            }
            Ok(Event::End(e)) if e.local_name().as_ref() == b"ETag" && in_etag => {
                in_etag = false;
                let cleaned = etag_text.trim().trim_matches('"').to_owned();
                if !cleaned.is_empty() {
                    etag = Some(cleaned);
                }
            }
            Ok(ev @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_))) if in_etag => {
                push_text_event(ev, &mut etag_text);
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(StorageError::Backend(format!(
                    "failed to parse COS CompleteMultipartUploadResult XML: {e}"
                )));
            }
            _ => {}
        }
        buf.clear();
    }

    if !saw_root {
        return Err(StorageError::Backend(
            "COS CompleteMultipartUpload returned empty or non-XML response body".into(),
        ));
    }
    Ok(CompleteMultipartOutcome::Success { etag })
}

/// Parse `<ListMultipartUploadsResult>` into [`ListMultipartUploadsResponse`].
pub fn parse_list_multipart_uploads(xml: &[u8]) -> Result<ListMultipartUploadsResponse> {
    if let Some(err) = parse_error(xml) {
        return Err(StorageError::Backend(format!(
            "COS ListMultipartUploads XML error {}: {}",
            err.code, err.message
        )));
    }
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut uploads = Vec::new();
    let mut is_truncated = false;
    let mut next_key_marker: Option<String> = None;
    let mut next_upload_id_marker: Option<String> = None;

    let mut in_upload = false;
    let mut cur_key = String::new();
    let mut cur_upload_id = String::new();
    let mut cur_initiated = String::new();

    let mut current_tag: Option<String> = None;
    let mut text = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                if name == "Upload" {
                    in_upload = true;
                    cur_key.clear();
                    cur_upload_id.clear();
                    cur_initiated.clear();
                } else if (in_upload && matches!(name.as_str(), "Key" | "UploadId" | "Initiated"))
                    || (!in_upload
                        && matches!(
                            name.as_str(),
                            "IsTruncated" | "NextKeyMarker" | "NextUploadIdMarker"
                        ))
                {
                    current_tag = Some(name);
                    text.clear();
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                if name == "Upload" {
                    in_upload = false;
                    if !cur_key.is_empty() && !cur_upload_id.is_empty() {
                        let initiated = chrono::DateTime::parse_from_rfc3339(cur_initiated.trim())
                            .map(|dt| SystemTime::from(dt.with_timezone(&chrono::Utc)))
                            .unwrap_or(UNIX_EPOCH);
                        uploads.push(IncompleteUpload {
                            path: cur_key.clone(),
                            upload_id: cur_upload_id.clone(),
                            initiated,
                        });
                    }
                } else if current_tag.as_deref() == Some(name.as_str()) {
                    match name.as_str() {
                        "Key" if in_upload => cur_key = text.clone(),
                        "UploadId" if in_upload => cur_upload_id = text.trim().to_owned(),
                        "Initiated" if in_upload => cur_initiated = text.trim().to_owned(),
                        "IsTruncated" => is_truncated = text.trim().eq_ignore_ascii_case("true"),
                        "NextKeyMarker" => {
                            let v = text.trim();
                            if !v.is_empty() {
                                next_key_marker = Some(v.to_owned());
                            }
                        }
                        "NextUploadIdMarker" => {
                            let v = text.trim();
                            if !v.is_empty() {
                                next_upload_id_marker = Some(v.to_owned());
                            }
                        }
                        _ => {}
                    }
                    current_tag = None;
                    text.clear();
                }
            }
            Ok(ev @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_)))
                if current_tag.is_some() =>
            {
                push_text_event(ev, &mut text);
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(StorageError::Backend(format!(
                    "failed to parse COS ListMultipartUploadsResult XML: {e}"
                )));
            }
            _ => {}
        }
        buf.clear();
    }

    Ok(ListMultipartUploadsResponse {
        uploads,
        is_truncated,
        next_key_marker,
        next_upload_id_marker,
    })
}

/// Parse `<DeleteResult>` returned by `POST /?delete` and return any per-key
/// `<Error>` entries.
pub fn parse_delete_result(xml: &[u8]) -> Result<Vec<BatchDeleteError>> {
    if let Some(err) = parse_error(xml) {
        return Err(StorageError::Backend(format!(
            "COS DeleteMultipleObjects XML error {}: {}",
            err.code, err.message
        )));
    }
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut errors = Vec::new();

    let mut in_error = false;
    let mut cur_key = String::new();
    let mut cur_code = String::new();
    let mut cur_msg = String::new();
    let mut current_tag: Option<String> = None;
    let mut text = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                if name == "Error" {
                    in_error = true;
                    cur_key.clear();
                    cur_code.clear();
                    cur_msg.clear();
                } else if in_error && matches!(name.as_str(), "Key" | "Code" | "Message") {
                    current_tag = Some(name);
                    text.clear();
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                if name == "Error" {
                    in_error = false;
                    errors.push(BatchDeleteError {
                        path: cur_key.clone(),
                        code: cur_code.clone(),
                        message: cur_msg.clone(),
                    });
                } else if current_tag.as_deref() == Some(name.as_str()) {
                    match name.as_str() {
                        "Key" => cur_key = text.clone(),
                        "Code" => cur_code = text.trim().to_owned(),
                        "Message" => cur_msg = text.trim().to_owned(),
                        _ => {}
                    }
                    current_tag = None;
                    text.clear();
                }
            }
            Ok(ev @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_)))
                if current_tag.is_some() =>
            {
                push_text_event(ev, &mut text);
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(StorageError::Backend(format!(
                    "failed to parse COS DeleteResult XML: {e}"
                )));
            }
            _ => {}
        }
        buf.clear();
    }

    Ok(errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_objects_v2_restores_general_ref_entities() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
        <ListBucketResult>
            <Name>b-1250000000</Name>
            <Prefix>xerj/indices/</Prefix>
            <IsTruncated>true</IsTruncated>
            <NextContinuationToken>tok&amp;1</NextContinuationToken>
            <Contents><Key>xerj/a&amp;b&lt;c&gt;.bundle</Key></Contents>
            <Contents><Key>xerj/dir/</Key></Contents>
            <CommonPrefixes><Prefix>xerj/indices/logs/</Prefix></CommonPrefixes>
            <CommonPrefixes><Prefix>xerj/indices/docs&amp;v2/</Prefix></CommonPrefixes>
        </ListBucketResult>"#;
        let parsed = parse_list_objects_v2(xml).unwrap();
        assert!(parsed.is_truncated);
        assert_eq!(parsed.next_continuation_token.as_deref(), Some("tok&1"));
        assert_eq!(
            parsed.keys,
            vec!["xerj/a&b<c>.bundle".to_string(), "xerj/dir/".to_string()]
        );
        assert_eq!(
            parsed.common_prefixes,
            vec![
                "xerj/indices/logs/".to_string(),
                "xerj/indices/docs&v2/".to_string()
            ]
        );
    }

    #[test]
    fn complete_multipart_detects_http_200_error_body() {
        let ok_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
        <CompleteMultipartUploadResult>
            <ETag>"abc123-2"</ETag>
        </CompleteMultipartUploadResult>"#;
        assert_eq!(
            parse_complete_multipart_upload(ok_xml).unwrap(),
            CompleteMultipartOutcome::Success {
                etag: Some("abc123-2".into())
            }
        );

        let err_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
        <Error>
            <Code>InternalError</Code>
            <Message>We encountered an internal error. Please try again.</Message>
            <RequestId>req-12345</RequestId>
        </Error>"#;
        assert_eq!(
            parse_complete_multipart_upload(err_xml).unwrap(),
            CompleteMultipartOutcome::Error(CosXmlError {
                code: "InternalError".into(),
                message: "We encountered an internal error. Please try again.".into(),
                request_id: Some("req-12345".into()),
            })
        );
    }

    #[test]
    fn parse_errors_distinguish_no_such_key_bucket_and_already_exists() {
        for code in ["NoSuchKey", "NoSuchBucket", "ObjectAlreadyExists"] {
            let xml = format!(
                "<Error><Code>{code}</Code><Message>detail</Message><RequestId>r1</RequestId></Error>"
            );
            let parsed = parse_error(xml.as_bytes()).unwrap();
            assert_eq!(parsed.code, code);
            assert_eq!(parsed.request_id.as_deref(), Some("r1"));
        }
    }

    #[test]
    fn list_multipart_uploads_and_delete_result_roundtrip() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
        <ListMultipartUploadsResult>
            <IsTruncated>true</IsTruncated>
            <NextKeyMarker>segments/b.bundle</NextKeyMarker>
            <NextUploadIdMarker>uid-2</NextUploadIdMarker>
            <Upload>
                <Key>xerj/indices/i/segments/a&amp;1.bundle</Key>
                <UploadId>uid-1</UploadId>
                <Initiated>2026-01-02T03:04:05.000Z</Initiated>
            </Upload>
        </ListMultipartUploadsResult>"#;
        let parsed = parse_list_multipart_uploads(xml).unwrap();
        assert!(parsed.is_truncated);
        assert_eq!(parsed.next_key_marker.as_deref(), Some("segments/b.bundle"));
        assert_eq!(parsed.next_upload_id_marker.as_deref(), Some("uid-2"));
        assert_eq!(parsed.uploads.len(), 1);
        assert_eq!(parsed.uploads[0].path, "xerj/indices/i/segments/a&1.bundle");
        assert_eq!(parsed.uploads[0].upload_id, "uid-1");
        assert_ne!(parsed.uploads[0].initiated, UNIX_EPOCH);

        let del_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
        <DeleteResult>
            <Error>
                <Key>xerj/indices/i/segments/locked.bundle</Key>
                <Code>AccessDenied</Code>
                <Message>Access Denied</Message>
            </Error>
        </DeleteResult>"#;
        let errs = parse_delete_result(del_xml).unwrap();
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].path, "xerj/indices/i/segments/locked.bundle");
        assert_eq!(errs[0].code, "AccessDenied");
    }

    #[test]
    fn builders_escape_xml_characters() {
        let complete = String::from_utf8(build_complete_multipart_xml(&[
            (1, "\"etag1\""),
            (2, "etag2"),
        ]))
        .unwrap();
        assert_eq!(
            complete,
            "<CompleteMultipartUpload>\
             <Part><PartNumber>1</PartNumber><ETag>\"etag1\"</ETag></Part>\
             <Part><PartNumber>2</PartNumber><ETag>\"etag2\"</ETag></Part>\
             </CompleteMultipartUpload>"
        );

        let del = String::from_utf8(build_delete_objects_xml(&[
            "a/b&c.bundle".into(),
            "d/<e>.bundle".into(),
        ]))
        .unwrap();
        assert_eq!(
            del,
            "<Delete><Quiet>true</Quiet>\
             <Object><Key>a/b&amp;c.bundle</Key></Object>\
             <Object><Key>d/&lt;e&gt;.bundle</Key></Object>\
             </Delete>"
        );
    }
}
