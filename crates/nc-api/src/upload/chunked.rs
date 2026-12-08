//! Chunked upload v2 for large files.
//!
//! 1. `MKCOL /remote.php/dav/uploads/<user>/<id>` with `Destination`.
//! 2. `PUT …/<id>/<n>` for chunks `n` = 1‥10000, in any order, any number of
//!    times (a repeated chunk replaces the old one).
//! 3. `MOVE …/<id>/.file` to the destination; the server assembles the file.
//!
//! The session survives client restarts (the server keeps it for at least a
//! day), so after a crash [`ChunkedUpload::uploaded_chunks`] tells which
//! chunks are already there and only the rest is sent again.

use std::ops::Range;
use std::path::Path;

use bytes::Bytes;
use reqwest::header::HeaderValue;
use reqwest::{Method, StatusCode};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::client::{Client, normalize_path};
use crate::dav::{Checksum, PutResult, apply_write_headers, quote_etag};
use crate::error::{self, Error, Result};
use crate::retry::RetryPolicy;
use crate::xml;

/// Default chunk size: 10 MiB.
pub const DEFAULT_CHUNK_SIZE: u64 = 10 * 1024 * 1024;
/// The server accepts chunk numbers 1 to 10 000.
pub const MAX_CHUNKS: u64 = 10_000;

/// An upload session on the server. Persist `id`, `dest`, `total_len` and
/// `chunk_size` to resume it after a restart with
/// [`Client::resume_chunked_upload`].
#[derive(Debug, Clone)]
pub struct ChunkedUpload {
    client: Client,
    id: String,
    dest: String,
    total_len: u64,
    chunk_size: u64,
}

/// Options for [`ChunkedUpload::finish`].
#[derive(Debug, Clone, Default)]
pub struct FinishOptions {
    /// Modification time to store, Unix seconds.
    pub mtime: Option<i64>,
    /// Checksum of the whole file.
    pub checksum: Option<Checksum>,
    /// Only replace the destination if it still has this ETag. Sent as an
    /// `If: <destination> (["etag"])` header: an `If-Match` would be
    /// checked against the upload's `.file`, not the destination, and always
    /// fail.
    pub if_match: Option<String>,
    /// Fail with 412 if something is at the destination already
    /// (`Overwrite: F`). Ignored when `if_match` is set.
    pub create_only: bool,
}

impl Client {
    /// Start a chunked upload of `total_len` bytes to `dest`. The chunk size
    /// is raised if needed so the file fits in [`MAX_CHUNKS`] chunks.
    pub async fn chunked_upload(
        &self,
        dest: &str,
        total_len: u64,
        chunk_size: u64,
    ) -> Result<ChunkedUpload> {
        if total_len == 0 {
            return Err(Error::InvalidArgument(
                "chunked upload of an empty file; use put".into(),
            ));
        }
        let chunk_size = chunk_size.max(1).max(total_len.div_ceil(MAX_CHUNKS));
        let id = format!("bsync-{:016x}{:016x}", fastrand::u64(..), fastrand::u64(..));
        let upload = ChunkedUpload {
            client: self.clone(),
            id,
            dest: normalize_path(dest),
            total_len,
            chunk_size,
        };
        let resp = upload
            .request(Method::from_bytes(b"MKCOL").expect("valid method"), None)
            .send()
            .await
            .map_err(Error::Network)?;
        error::check("MKCOL", &upload.display(), resp).await?;
        tracing::debug!(id = %upload.id, dest = %upload.dest, total_len, chunk_size, "chunked upload started");
        Ok(upload)
    }

    /// Reattach to a session started earlier. Does no I/O; call
    /// [`ChunkedUpload::uploaded_chunks`] to see what the server has. A
    /// chunk size of 0 (a corrupt record) counts as 1.
    pub fn resume_chunked_upload(
        &self,
        id: &str,
        dest: &str,
        total_len: u64,
        chunk_size: u64,
    ) -> ChunkedUpload {
        ChunkedUpload {
            client: self.clone(),
            id: id.to_owned(),
            dest: normalize_path(dest),
            total_len,
            chunk_size: chunk_size.max(1),
        }
    }
}

impl ChunkedUpload {
    /// Session id (the upload directory's name).
    pub fn id(&self) -> &str {
        &self.id
    }
    /// Destination path.
    pub fn dest(&self) -> &str {
        &self.dest
    }
    /// Total file size.
    pub fn total_len(&self) -> u64 {
        self.total_len
    }
    /// Size of every chunk except possibly the last.
    pub fn chunk_size(&self) -> u64 {
        self.chunk_size
    }
    /// Number of chunks.
    pub fn chunk_count(&self) -> u32 {
        u32::try_from(self.total_len.div_ceil(self.chunk_size)).unwrap_or(u32::MAX)
    }

    /// Byte range of chunk `index` (1-based).
    pub fn chunk_range(&self, index: u32) -> Range<u64> {
        let start = u64::from(index.saturating_sub(1)) * self.chunk_size;
        start.min(self.total_len)..(start + self.chunk_size).min(self.total_len)
    }

    fn display(&self) -> String {
        format!("/uploads/{}", self.id)
    }

    fn request(&self, method: Method, chunk: Option<&str>) -> reqwest::RequestBuilder {
        self.client
            .request(method, self.client.uploads_url(&self.id, chunk))
            .header("Destination", self.client.files_url(&self.dest).as_str())
            .header("OC-Total-Length", self.total_len)
    }

    /// Chunks the server already has in full. Fails with 404 if the session
    /// is gone (expired or finished); start a new one then.
    pub async fn uploaded_chunks(&self) -> Result<Vec<u32>> {
        let resp = self
            .client
            .request(
                Method::from_bytes(b"PROPFIND").expect("valid method"),
                self.client.uploads_url(&self.id, None),
            )
            .header("Depth", "1")
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/xml; charset=utf-8",
            )
            .body(xml::PROPFIND_BODY)
            .send()
            .await
            .map_err(Error::Network)?;
        let resp = error::expect(
            "PROPFIND",
            &self.display(),
            resp,
            &[StatusCode::MULTI_STATUS],
        )
        .await?;
        let mut done = Vec::new();
        for r in crate::dav::parse_body(resp).await? {
            let name = r
                .href
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or("");
            let Ok(index) = name.parse::<u32>() else {
                continue;
            };
            let size = r
                .props
                .content_length
                .as_deref()
                .and_then(|s| s.parse::<u64>().ok());
            let want = self.chunk_range(index);
            if index >= 1 && index <= self.chunk_count() && size == Some(want.end - want.start) {
                done.push(index);
            }
        }
        done.sort_unstable();
        Ok(done)
    }

    /// Upload chunk `index` (1-based). `data` must be exactly
    /// [`chunk_range`](Self::chunk_range)`(index)` of the file.
    pub async fn put_chunk(&self, index: u32, data: Bytes) -> Result<()> {
        let range = self.chunk_range(index);
        if index == 0 || index > self.chunk_count() || data.len() as u64 != range.end - range.start
        {
            return Err(Error::InvalidArgument(format!(
                "chunk {index}: got {} bytes, expected {} (of {} chunks)",
                data.len(),
                range.end - range.start,
                self.chunk_count()
            )));
        }
        let name = format!("{index:05}");
        let len = data.len();
        let resp = self
            .request(Method::PUT, Some(&name))
            .header(reqwest::header::CONTENT_LENGTH, len)
            .body(data)
            .send()
            .await
            .map_err(Error::Network)?;
        error::check("PUT", &format!("{}/{name}", self.display()), resp).await?;
        Ok(())
    }

    /// Assemble the chunks into the destination file.
    pub async fn finish(&self, opts: &FinishOptions) -> Result<PutResult> {
        let mut req = self.request(
            Method::from_bytes(b"MOVE").expect("valid method"),
            Some(".file"),
        );
        req = apply_write_headers(req, opts.mtime, opts.checksum.as_ref());
        if let Some(etag) = &opts.if_match {
            let dest = self.client.files_url(&self.dest);
            let quoted = quote_etag(etag);
            let value = format!("<{dest}> ([{}])", quoted.to_str().unwrap_or("\"\""));
            req = req.header(
                "If",
                HeaderValue::from_str(&value).map_err(|e| Error::InvalidArgument(e.to_string()))?,
            );
        } else if opts.create_only {
            req = req.header("Overwrite", "F");
        }
        let resp = req.send().await.map_err(Error::Network)?;
        let resp = error::check("MOVE", &format!("{}/.file", self.display()), resp).await?;
        tracing::debug!(id = %self.id, dest = %self.dest, "chunked upload finished");
        Ok(PutResult::from_headers(resp.headers()))
    }

    /// Cancel the session and delete its chunks on the server.
    pub async fn abort(&self) -> Result<()> {
        let resp = self
            .client
            .request(Method::DELETE, self.client.uploads_url(&self.id, None))
            .send()
            .await
            .map_err(Error::Network)?;
        error::check("DELETE", &self.display(), resp).await?;
        Ok(())
    }

    /// Upload every chunk in `skip`'s complement from a local file, one at a
    /// time, retrying each with `policy`. `progress` gets the number of bytes
    /// the server has confirmed so far (including skipped chunks). Does not
    /// call [`finish`](Self::finish).
    ///
    /// The caller must make sure the file is not modified meanwhile (the
    /// engine checks size and mtime before and after, and the checksum).
    pub async fn send_file(
        &self,
        file: &Path,
        skip: &[u32],
        policy: RetryPolicy,
        mut progress: impl FnMut(u64),
    ) -> Result<()> {
        let mut f = tokio::fs::File::open(file).await?;
        let len = f.metadata().await?.len();
        if len != self.total_len {
            return Err(Error::InvalidArgument(format!(
                "{} is {len} bytes, the upload expects {}",
                file.display(),
                self.total_len
            )));
        }
        let mut confirmed: u64 = skip
            .iter()
            .map(|&i| {
                let r = self.chunk_range(i);
                r.end - r.start
            })
            .sum();
        progress(confirmed);
        for index in 1..=self.chunk_count() {
            if skip.contains(&index) {
                continue;
            }
            let range = self.chunk_range(index);
            let mut buf = vec![0u8; usize::try_from(range.end - range.start).unwrap_or(usize::MAX)];
            f.seek(std::io::SeekFrom::Start(range.start)).await?;
            f.read_exact(&mut buf).await?;
            let data = Bytes::from(buf);
            policy
                .run("chunk upload", || self.put_chunk(index, data.clone()))
                .await?;
            confirmed += range.end - range.start;
            progress(confirmed);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Credentials;

    fn upload(total: u64, chunk: u64) -> ChunkedUpload {
        let c = Client::new(
            &url::Url::parse("http://h/").unwrap(),
            Credentials {
                login_name: "u".into(),
                app_password: "p".into(),
            },
            "u",
        )
        .unwrap();
        c.resume_chunked_upload("x", "a/b", total, chunk)
    }

    #[test]
    fn chunk_ranges() {
        let u = upload(25, 10);
        assert_eq!(u.chunk_count(), 3);
        assert_eq!(u.chunk_range(1), 0..10);
        assert_eq!(u.chunk_range(3), 20..25);
        let u = upload(20, 10);
        assert_eq!(u.chunk_count(), 2);
        assert_eq!(u.chunk_range(2), 10..20);
    }

    #[test]
    fn a_resumed_chunk_size_of_zero_does_not_divide_by_zero() {
        let u = upload(3, 0);
        assert_eq!(u.chunk_size(), 1);
        assert_eq!(u.chunk_count(), 3);
    }
}
