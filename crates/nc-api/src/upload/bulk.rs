//! Bulk upload: many small files in one `POST /remote.php/dav/bulk`.
//!
//! The body is `multipart/related`; each part carries one file with
//! `X-File-Path` (relative to the user's root), `X-OC-Mtime`, `OC-Checksum`
//! and `Content-Length` headers. The server answers with a JSON object
//! keyed by path, reporting success (ETag, file id) or an error per file.
//! Bulk upload creates or replaces files without ETag checks, so the
//! engine uses it only for files that are new on the server.

use std::collections::HashMap;

use bytes::{BufMut, Bytes, BytesMut};
use reqwest::Method;
use serde::Deserialize;
use sha1::{Digest, Sha1};

use crate::client::{Client, normalize_path};
use crate::dav::{Checksum, PutResult, file_id_from_header, unquote_etag};
use crate::error::{self, Error, Result};

/// Largest file worth sending through bulk upload.
pub const BULK_MAX_FILE_SIZE: u64 = 1024 * 1024;
/// Most files per request (the official client uses the same limit).
pub const BULK_MAX_FILES: usize = 100;

/// One file for [`Client::bulk_upload`].
#[derive(Debug, Clone)]
pub struct BulkFile {
    /// Destination path relative to the user's root. The parent directory
    /// must exist.
    pub path: String,
    /// Modification time to store, Unix seconds.
    pub mtime: Option<i64>,
    /// File content.
    pub data: Bytes,
}

/// The server's answer for one file.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct BulkOutcome {
    /// The path as given in [`BulkFile::path`] (normalized).
    pub path: String,
    /// SHA1 of the content that was sent.
    pub checksum: Checksum,
    /// ETag and file id, or the server's error message.
    pub result: std::result::Result<PutResult, String>,
}

impl Client {
    /// Upload up to [`BULK_MAX_FILES`] small files in one request. Returns
    /// one outcome per file, in the same order. An `Err` means the whole
    /// request failed; per-file failures are in [`BulkOutcome::result`].
    pub async fn bulk_upload(&self, files: &[BulkFile]) -> Result<Vec<BulkOutcome>> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        if files.len() > BULK_MAX_FILES {
            return Err(Error::InvalidArgument(format!(
                "{} files in one bulk upload; at most {BULK_MAX_FILES}",
                files.len()
            )));
        }
        let boundary = format!("bsync-{:016x}{:016x}", fastrand::u64(..), fastrand::u64(..));
        let mut keys = Vec::with_capacity(files.len());
        let mut checksums = Vec::with_capacity(files.len());
        let size: usize = files
            .iter()
            .map(|f| f.data.len() + f.path.len() + 256)
            .sum();
        let mut body = BytesMut::with_capacity(size + boundary.len() + 8);
        for f in files {
            let key = format!("/{}", normalize_path(&f.path));
            if key.contains(['\r', '\n']) || key == "/" {
                return Err(Error::InvalidArgument(format!(
                    "bad bulk upload path {:?}",
                    f.path
                )));
            }
            let checksum = Checksum::new("SHA1", &Sha1::digest(&f.data));
            body.put_slice(format!("--{boundary}\r\n").as_bytes());
            body.put_slice(format!("X-File-Path: {key}\r\n").as_bytes());
            if let Some(m) = f.mtime {
                body.put_slice(format!("X-OC-Mtime: {m}\r\n").as_bytes());
            }
            body.put_slice(format!("OC-Checksum: {checksum}\r\n").as_bytes());
            body.put_slice(format!("Content-Length: {}\r\n\r\n", f.data.len()).as_bytes());
            body.put_slice(&f.data);
            body.put_slice(b"\r\n");
            keys.push(key);
            checksums.push(checksum);
        }
        body.put_slice(format!("--{boundary}--\r\n").as_bytes());

        let body = body.freeze();
        let resp = self
            .request(Method::POST, self.endpoint("remote.php/dav/bulk"))
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/related; boundary={boundary}"),
            )
            .header(reqwest::header::CONTENT_LENGTH, body.len())
            .body(body)
            .send()
            .await
            .map_err(Error::Network)?;
        let resp = error::check("POST", "/remote.php/dav/bulk", resp).await?;
        let bytes = resp.bytes().await.map_err(Error::Network)?;
        let mut answers = parse_response(&bytes)?;

        Ok(keys
            .into_iter()
            .zip(checksums)
            .map(|(key, checksum)| {
                let result = match answers.remove(&key) {
                    Some(Answer {
                        error: false,
                        etag,
                        fileid,
                        ..
                    }) => Ok(PutResult {
                        etag: etag.as_deref().map(unquote_etag),
                        // Same "00000042<instance>" format as the OC-FileId header.
                        file_id: fileid.and_then(|v| match v {
                            serde_json::Value::String(s) => file_id_from_header(&s),
                            serde_json::Value::Number(n) => Some(n.to_string()),
                            _ => None,
                        }),
                        mtime_accepted: true,
                    }),
                    Some(Answer { message, .. }) => {
                        Err(message.unwrap_or_else(|| "upload failed".into()))
                    }
                    None => Err("the server did not report on this file".into()),
                };
                BulkOutcome {
                    path: key.trim_start_matches('/').to_owned(),
                    checksum,
                    result,
                }
            })
            .collect())
    }
}

#[derive(Debug, Deserialize)]
struct Answer {
    #[serde(default)]
    error: bool,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    fileid: Option<serde_json::Value>,
}

fn parse_response(body: &[u8]) -> Result<HashMap<String, Answer>> {
    // PHP encodes an empty result as `[]`, not `{}`.
    if body
        .iter()
        .filter(|b| !b.is_ascii_whitespace())
        .eq(b"[]".iter())
    {
        return Ok(HashMap::new());
    }
    serde_json::from_slice(body)
        .map_err(|e| Error::InvalidResponse(format!("bulk upload response: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mixed_answers() {
        let body = br#"{"/a.txt":{"error":false,"etag":"\"e1\"","fileid":"00000042oc123","permissions":"RGDNVW"},
                        "/b.txt":{"error":true,"message":"Parent not found"}}"#;
        let m = parse_response(body).unwrap();
        assert!(!m["/a.txt"].error);
        assert_eq!(m["/b.txt"].message.as_deref(), Some("Parent not found"));
        assert!(parse_response(b"[]").unwrap().is_empty());
    }
}
