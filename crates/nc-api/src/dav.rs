//! WebDAV file operations under `/remote.php/dav/files/<user>/`.
//!
//! Paths are relative to the user's root, `/`-separated, without leading or
//! trailing `/` (`""` is the root). They are passed to the server as given;
//! Unicode normalization is the engine's job.

use std::fmt;
use std::str::FromStr;
use std::time::SystemTime;

use bytes::Bytes;
use futures::{Stream, TryStreamExt};
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Method, StatusCode};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio_util::io::StreamReader;

use crate::client::{Client, decode_path, normalize_path, split_path};
use crate::error::{self, Error, Result};
use crate::xml::{self, RawResponse};

/// PROPFIND depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    /// The item itself.
    Zero,
    /// The item and its direct children.
    One,
}

/// File or directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryKind {
    /// A regular file.
    File,
    /// A directory (collection).
    Dir,
}

/// One item on the server, as returned by PROPFIND.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Entry {
    /// Path relative to the user's root, decoded; `""` for the root.
    pub path: String,
    /// File or directory.
    pub kind: EntryKind,
    /// ETag without quotes. Changes whenever the item (or, for a
    /// directory, anything below it) changes.
    pub etag: String,
    /// Modification time, Unix seconds.
    pub mtime: Option<i64>,
    /// Size in bytes; for directories the total size of their contents.
    pub size: u64,
    /// `oc:fileid`: stable across renames and moves.
    pub file_id: Option<String>,
    /// What the user may do with the item.
    pub permissions: Permissions,
    /// Checksums the server has stored for the file.
    pub checksums: Vec<Checksum>,
    /// The MIME type the server reports (files only).
    pub content_type: Option<String>,
    /// Set if the file is locked (files_lock app).
    pub lock: Option<Lock>,
    /// Inside an end-to-end encrypted folder. BetterSync v1 skips these.
    pub is_encrypted: bool,
}

impl Entry {
    /// The last path segment (`""` for the root).
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or("")
    }

    /// Whether this is a directory.
    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Dir
    }

    /// The stored checksum of the given type (`"SHA1"`, `"MD5"`, …).
    pub fn checksum(&self, algorithm: &str) -> Option<&Checksum> {
        self.checksums
            .iter()
            .find(|c| c.algorithm.eq_ignore_ascii_case(algorithm))
    }

    pub(crate) fn from_raw(raw: RawResponse, prefix: &str) -> Result<Self> {
        let path = href_to_path(&raw.href, prefix)?;
        let p = raw.props;
        let kind = if p.is_collection {
            EntryKind::Dir
        } else {
            EntryKind::File
        };
        let etag = p
            .etag
            .as_deref()
            .map(unquote_etag)
            .ok_or_else(|| Error::InvalidResponse(format!("no ETag for {path:?}")))?;
        let parse_u64 = |v: &Option<String>| v.as_deref().and_then(|s| s.parse::<u64>().ok());
        let size = match kind {
            EntryKind::File => parse_u64(&p.content_length).or_else(|| parse_u64(&p.size)),
            EntryKind::Dir => parse_u64(&p.size),
        }
        .unwrap_or(0);
        let mtime = p
            .last_modified
            .as_deref()
            .and_then(|s| httpdate::parse_http_date(s).ok())
            .map(unix_seconds);
        let lock = (p.lock.as_deref() == Some("1")).then(|| Lock {
            owner: p.lock_owner.clone().unwrap_or_default(),
            owner_display_name: p.lock_owner_displayname.clone(),
            owner_type: match p.lock_owner_type.as_deref() {
                Some("1") => LockOwnerType::App,
                Some("2") => LockOwnerType::Token,
                _ => LockOwnerType::User,
            },
            editor: p.lock_owner_editor.clone().filter(|s| !s.is_empty()),
            time: p.lock_time.as_deref().and_then(|s| s.parse().ok()),
            timeout: p.lock_timeout.as_deref().and_then(|s| s.parse().ok()),
            token: p.lock_token.clone().filter(|s| !s.is_empty()),
        });
        Ok(Self {
            path,
            kind,
            etag,
            mtime,
            size,
            file_id: p.file_id.filter(|s| !s.is_empty()),
            permissions: Permissions(p.permissions.unwrap_or_default()),
            checksums: p.checksums.iter().filter_map(|c| c.parse().ok()).collect(),
            content_type: p.content_type.filter(|s| !s.is_empty()),
            lock,
            is_encrypted: p.is_encrypted.as_deref() == Some("1"),
        })
    }
}

/// `oc:permissions`, a string of letters such as `RGDNVW`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Permissions(pub String);

impl Permissions {
    fn has(&self, c: char) -> bool {
        self.0.contains(c)
    }
    /// `W`: the file's content may be changed.
    pub fn can_write(&self) -> bool {
        self.has('W')
    }
    /// `D`: may be deleted.
    pub fn can_delete(&self) -> bool {
        self.has('D')
    }
    /// `N`: may be renamed.
    pub fn can_rename(&self) -> bool {
        self.has('N')
    }
    /// `V`: may be moved.
    pub fn can_move(&self) -> bool {
        self.has('V')
    }
    /// `C`: files may be created inside this directory.
    pub fn can_add_file(&self) -> bool {
        self.has('C')
    }
    /// `K`: directories may be created inside this directory.
    pub fn can_add_subdir(&self) -> bool {
        self.has('K')
    }
    /// `S`: shared with the user by someone else.
    pub fn is_shared(&self) -> bool {
        self.has('S')
    }
    /// `M`: an external or group-folder mount.
    pub fn is_mounted(&self) -> bool {
        self.has('M')
    }
}

/// A checksum such as `SHA1:2fd4…`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Checksum {
    /// Upper-case algorithm name: `SHA1`, `MD5`, `ADLER32`, `SHA256`, …
    pub algorithm: String,
    /// Lower-case hex digest.
    pub value: String,
}

impl Checksum {
    /// A checksum from an algorithm name and a raw digest.
    pub fn new(algorithm: &str, digest: &[u8]) -> Self {
        Self {
            algorithm: algorithm.to_ascii_uppercase(),
            value: hex::encode(digest),
        }
    }
}

impl fmt::Display for Checksum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.algorithm, self.value)
    }
}

impl FromStr for Checksum {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        let (algo, value) = s
            .split_once(':')
            .filter(|(a, v)| !a.is_empty() && !v.is_empty())
            .ok_or_else(|| Error::InvalidResponse(format!("bad checksum {s:?}")))?;
        Ok(Self {
            algorithm: algo.to_ascii_uppercase(),
            value: value.to_ascii_lowercase(),
        })
    }
}

/// A file lock held through the files_lock app.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Lock {
    /// User id (or app id) of the owner.
    pub owner: String,
    /// The owner's display name.
    pub owner_display_name: Option<String>,
    /// Who holds the lock.
    pub owner_type: LockOwnerType,
    /// For app locks: the editing app (for example `richdocuments`).
    pub editor: Option<String>,
    /// When the lock was taken, Unix seconds.
    pub time: Option<i64>,
    /// Lifetime in seconds (0: no timeout).
    pub timeout: Option<i64>,
    /// The lock token, for WebDAV locks.
    pub token: Option<String>,
}

impl Lock {
    /// Who holds it, for the user: "locked by Ann", or "open in Nextcloud
    /// Office by Ann" for a user who opened the file in an online editor,
    /// or "open in Nextcloud Office" for a lock the app itself holds.
    pub fn holder(&self) -> String {
        let display = self.owner_display_name.as_deref().filter(|n| !n.is_empty());
        let app_name = |id: &str| -> String {
            match id {
                "richdocuments" => "Nextcloud Office".into(),
                "onlyoffice" => "ONLYOFFICE".into(),
                "text" => "Nextcloud Text".into(),
                other => other.into(),
            }
        };
        match self.owner_type {
            LockOwnerType::App => {
                let app = display.map_or_else(|| app_name(&self.owner), str::to_owned);
                format!("open in {app}")
            }
            LockOwnerType::User | LockOwnerType::Token => {
                let who = display.unwrap_or(&self.owner);
                match self.editor.as_deref().filter(|e| !e.is_empty()) {
                    Some(editor) => format!("open in {} by {who}", app_name(editor)),
                    None => format!("locked by {who}"),
                }
            }
        }
    }
}

/// Who holds a [`Lock`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockOwnerType {
    /// Locked manually by a user.
    User,
    /// Locked by an app, for example an online editor.
    App,
    /// A WebDAV lock token.
    Token,
}

/// Options for [`Client::put`].
#[derive(Debug, Clone, Default)]
pub struct PutOptions {
    /// Modification time to store, Unix seconds (`X-OC-Mtime`). Sent as
    /// [`server_mtime`] makes it.
    pub mtime: Option<i64>,
    /// Checksum of the content (`OC-Checksum`); the server stores it.
    pub checksum: Option<Checksum>,
    /// Only overwrite if the server still has this ETag. Without it a
    /// newer server version could be overwritten silently.
    pub if_match: Option<String>,
    /// Only create: fail with 412 if the file already exists.
    pub create_only: bool,
    /// Body length. Required for streamed bodies, so the server gets a
    /// `Content-Length` instead of chunked transfer encoding.
    pub content_length: Option<u64>,
}

/// What the server reports after a write.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PutResult {
    /// New ETag, without quotes.
    pub etag: Option<String>,
    /// File id (numeric part of `OC-FileId`).
    pub file_id: Option<String>,
    /// Whether the server accepted `X-OC-Mtime`.
    pub mtime_accepted: bool,
}

impl PutResult {
    pub(crate) fn from_headers(h: &HeaderMap) -> Self {
        let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok());
        Self {
            etag: get("OC-ETag").or_else(|| get("ETag")).map(unquote_etag),
            file_id: get("OC-FileId").and_then(file_id_from_header),
            mtime_accepted: get("X-OC-MTime") == Some("accepted"),
        }
    }
}

/// A download in progress: response metadata plus the body stream.
#[derive(Debug)]
pub struct Download {
    /// True for a 206 answer to a range request. False means the server
    /// ignored the range and sends the whole file from the start.
    pub partial: bool,
    /// Body length in bytes, if known.
    pub content_length: Option<u64>,
    /// ETag of the version being sent, without quotes.
    pub etag: Option<String>,
    /// Modification time, Unix seconds.
    pub mtime: Option<i64>,
    /// Checksum stored on the server (`OC-Checksum`), if any.
    pub checksum: Option<Checksum>,
    resp: reqwest::Response,
}

impl Download {
    /// The next piece of the body, or `None` at the end.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>> {
        self.resp.chunk().await.map_err(Error::Network)
    }

    /// The body as a stream.
    pub fn into_stream(self) -> impl Stream<Item = Result<Bytes>> + Send {
        self.resp.bytes_stream().map_err(Error::Network)
    }

    /// Copy the body into `out`; returns the number of bytes written.
    /// Fails if the connection ends before `content_length` bytes arrived.
    pub async fn write_to<W: AsyncWrite + Unpin>(mut self, out: &mut W) -> Result<u64> {
        let mut written = 0u64;
        while let Some(chunk) = self.chunk().await? {
            out.write_all(&chunk).await?;
            written += chunk.len() as u64;
        }
        out.flush().await?;
        if let Some(expected) = self.content_length
            && written != expected
        {
            return Err(Error::InvalidResponse(format!(
                "download ended after {written} of {expected} bytes"
            )));
        }
        Ok(written)
    }
}

impl Client {
    /// PROPFIND `path` with the given depth. The item itself comes first,
    /// followed by its children for [`Depth::One`].
    pub async fn propfind(&self, path: &str, depth: Depth) -> Result<Vec<Entry>> {
        let url = self.files_url(path);
        let display = format!("/{}", normalize_path(path));
        let resp = self
            .request(Method::from_bytes(b"PROPFIND").expect("valid method"), url)
            .header("Depth", if depth == Depth::Zero { "0" } else { "1" })
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/xml; charset=utf-8",
            )
            .body(xml::PROPFIND_BODY)
            .send()
            .await
            .map_err(Error::Network)?;
        let resp = error::expect("PROPFIND", &display, resp, &[StatusCode::MULTI_STATUS]).await?;
        let raw = parse_body(resp).await?;
        let prefix = self.files_prefix();
        let mut entries = raw
            .into_iter()
            .map(|r| Entry::from_raw(r, &prefix))
            .collect::<Result<Vec<_>>>()?;
        // Servers list the requested item first; make sure of it.
        let want = normalize_path(path);
        if let Some(i) = entries.iter().position(|e| e.path == want)
            && i != 0
        {
            let me = entries.remove(i);
            entries.insert(0, me);
        }
        if entries.first().is_none_or(|e| e.path != want) {
            return Err(Error::InvalidResponse(format!(
                "PROPFIND {display}: the item itself is missing from the response"
            )));
        }
        Ok(entries)
    }

    /// Properties of one item.
    pub async fn stat(&self, path: &str) -> Result<Entry> {
        let mut v = self.propfind(path, Depth::Zero).await?;
        Ok(v.swap_remove(0))
    }

    /// A directory and its direct children.
    pub async fn list(&self, path: &str) -> Result<(Entry, Vec<Entry>)> {
        let mut v = self.propfind(path, Depth::One).await?;
        let me = v.remove(0);
        Ok((me, v))
    }

    /// Start downloading a file. `range` gives the first byte to send (for
    /// resuming); check [`Download::partial`] to see whether the server
    /// honoured it.
    pub async fn get(&self, path: &str, range_start: Option<u64>) -> Result<Download> {
        let display = format!("/{}", normalize_path(path));
        let mut req = self.request(Method::GET, self.files_url(path));
        if let Some(start) = range_start.filter(|s| *s > 0) {
            req = req.header(reqwest::header::RANGE, format!("bytes={start}-"));
        }
        let resp = req.send().await.map_err(Error::Network)?;
        let resp = error::expect(
            "GET",
            &display,
            resp,
            &[StatusCode::OK, StatusCode::PARTIAL_CONTENT],
        )
        .await?;
        let h = resp.headers();
        let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok());
        Ok(Download {
            partial: resp.status() == StatusCode::PARTIAL_CONTENT,
            content_length: resp.content_length(),
            etag: get("OC-ETag").or_else(|| get("ETag")).map(unquote_etag),
            mtime: get("Last-Modified")
                .and_then(|s| httpdate::parse_http_date(s).ok())
                .map(unix_seconds),
            checksum: get("OC-Checksum").and_then(|s| s.parse().ok()),
            resp,
        })
    }

    /// Upload a whole file in one request. For large files use
    /// [`Client::chunked_upload`]; for many small ones [`Client::bulk_upload`].
    pub async fn put(
        &self,
        path: &str,
        body: impl Into<reqwest::Body>,
        opts: &PutOptions,
    ) -> Result<PutResult> {
        let display = format!("/{}", normalize_path(path));
        let mut req = self.request(Method::PUT, self.files_url(path)).body(body);
        req = apply_write_headers(req, opts.mtime, opts.checksum.as_ref());
        if let Some(etag) = &opts.if_match {
            req = req.header(reqwest::header::IF_MATCH, quote_etag(etag));
        }
        if opts.create_only {
            req = req.header(reqwest::header::IF_NONE_MATCH, "*");
        }
        if let Some(len) = opts.content_length {
            req = req.header(reqwest::header::CONTENT_LENGTH, len);
        }
        let resp = req.send().await.map_err(Error::Network)?;
        let resp = error::check("PUT", &display, resp).await?;
        Ok(PutResult::from_headers(resp.headers()))
    }

    /// Create a directory. Fails with 405 if something exists at `path`,
    /// and with 409 if the parent is missing.
    pub async fn mkcol(&self, path: &str) -> Result<PutResult> {
        let display = format!("/{}", normalize_path(path));
        let resp = self
            .request(
                Method::from_bytes(b"MKCOL").expect("valid method"),
                self.files_url(path),
            )
            .send()
            .await
            .map_err(Error::Network)?;
        let resp = error::check("MKCOL", &display, resp).await?;
        Ok(PutResult::from_headers(resp.headers()))
    }

    /// Move or rename. With `overwrite` false, fails with 412 if `to`
    /// exists. `if_match` guards against moving an item that changed.
    pub async fn move_item(
        &self,
        from: &str,
        to: &str,
        overwrite: bool,
        if_match: Option<&str>,
    ) -> Result<PutResult> {
        let display = format!("/{}", normalize_path(from));
        let mut req = self
            .request(
                Method::from_bytes(b"MOVE").expect("valid method"),
                self.files_url(from),
            )
            .header("Destination", self.files_url(to).as_str())
            .header("Overwrite", if overwrite { "T" } else { "F" });
        if let Some(etag) = if_match {
            req = req.header(reqwest::header::IF_MATCH, quote_etag(etag));
        }
        let resp = req.send().await.map_err(Error::Network)?;
        let resp = error::check("MOVE", &display, resp).await?;
        Ok(PutResult::from_headers(resp.headers()))
    }

    /// Delete a file or directory (into the server's trash bin, if enabled).
    pub async fn delete(&self, path: &str, if_match: Option<&str>) -> Result<()> {
        let display = format!("/{}", normalize_path(path));
        if normalize_path(path).is_empty() {
            return Err(Error::InvalidArgument("refusing to delete the root".into()));
        }
        let mut req = self.request(Method::DELETE, self.files_url(path));
        if let Some(etag) = if_match {
            req = req.header(reqwest::header::IF_MATCH, quote_etag(etag));
        }
        let resp = req.send().await.map_err(Error::Network)?;
        error::check("DELETE", &display, resp).await?;
        Ok(())
    }
}

/// Stream a multistatus body through the XML parser.
pub(crate) async fn parse_body(resp: reqwest::Response) -> Result<Vec<RawResponse>> {
    let stream = resp.bytes_stream().map_err(std::io::Error::other);
    let reader = tokio::io::BufReader::new(StreamReader::new(stream));
    xml::parse_multistatus(reader).await
}

/// The earliest modification time Nextcloud stores from `X-OC-Mtime`, Unix
/// seconds. Its `MtimeSanitizer` refuses a day after 1970 or anything
/// earlier ("must be a valid positive integer"), as a time zone shift could
/// make such a time negative: a `PUT` then fails after its content is
/// written, and so do a chunked upload's final `MOVE` and that file of a
/// bulk upload. Files from 1970 (`SOURCE_DATE_EPOCH=0` builds, the Nix
/// store) or before (some cameras, FAT images) have such times.
pub const MIN_MTIME: i64 = 24 * 60 * 60 + 1;

/// `mtime` as the server takes it: [`MIN_MTIME`] for anything earlier, so
/// such a file is still stored, as the oldest it can be. Every upload sends
/// its time through this.
pub fn server_mtime(mtime: i64) -> i64 {
    mtime.max(MIN_MTIME)
}

pub(crate) fn apply_write_headers(
    mut req: reqwest::RequestBuilder,
    mtime: Option<i64>,
    checksum: Option<&Checksum>,
) -> reqwest::RequestBuilder {
    if let Some(m) = mtime {
        req = req.header("X-OC-Mtime", server_mtime(m).to_string());
    }
    if let Some(c) = checksum {
        req = req.header("OC-Checksum", c.to_string());
    }
    req
}

/// Turn a PROPFIND href into a path relative to the user's root.
pub(crate) fn href_to_path(href: &str, prefix: &str) -> Result<String> {
    // Some proxies return absolute URLs.
    let path_part = match url::Url::parse(href) {
        Ok(u) => u.path().to_owned(),
        Err(_) => href.to_owned(),
    };
    // Decode each segment on its own: an encoded `/` (`%2F`) must not split
    // a name, and a `.` or `..` must not climb out of where the server put
    // the item. Nextcloud allows neither in a name.
    let outside = || {
        Error::InvalidResponse(format!(
            "href {href:?} is outside the user's files ({prefix:?})"
        ))
    };
    let mut segments = split_path(&path_part).map(decode_path);
    for want in split_path(prefix) {
        if segments.next().as_deref() != Some(want) {
            return Err(outside());
        }
    }
    let rest: Vec<String> = segments.collect();
    if let Some(bad) = rest
        .iter()
        .find(|s| s.contains('/') || *s == "." || *s == "..")
    {
        return Err(Error::InvalidResponse(format!(
            "href {href:?} has an invalid name: {bad:?}"
        )));
    }
    Ok(rest.join("/"))
}

/// ETags are quoted in headers and XML; store them without quotes.
pub(crate) fn unquote_etag(s: &str) -> String {
    let s = s.trim();
    let s = s.strip_prefix("W/").unwrap_or(s);
    s.trim_matches('"').to_owned()
}

pub(crate) fn quote_etag(etag: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("\"{}\"", etag.trim_matches('"')))
        .unwrap_or_else(|_| HeaderValue::from_static("\"\""))
}

/// `OC-FileId: 00000123ocabcdef` → `"123"`, matching `oc:fileid`.
pub(crate) fn file_id_from_header(v: &str) -> Option<String> {
    let digits: String = v.chars().take_while(|c| c.is_ascii_digit()).collect();
    let trimmed = digits.trim_start_matches('0');
    match (digits.is_empty(), trimmed.is_empty()) {
        (true, _) => None,
        (false, true) => Some("0".into()),
        (false, false) => Some(trimmed.to_owned()),
    }
}

fn unix_seconds(t: SystemTime) -> i64 {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_secs()).unwrap_or(i64::MAX),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mtimes_the_server_refuses_are_raised() {
        let url = crate::Url::parse("http://localhost/").unwrap();
        let creds = crate::Credentials {
            login_name: "alice".into(),
            app_password: "secret".into(),
        };
        let client = Client::new(&url, creds, "alice").unwrap();
        let put = || client.request(Method::PUT, client.files_url("f"));
        let sent = |mtime| {
            apply_write_headers(put(), Some(mtime), None)
                .build()
                .unwrap()
                .headers()["X-OC-Mtime"]
                .to_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(sent(0), "86401");
        assert_eq!(sent(1), "86401");
        assert_eq!(sent(86_400), "86401");
        assert_eq!(sent(-1_000_000), "86401");
        assert_eq!(sent(i64::MIN), "86401");
        assert_eq!(sent(86_401), "86401");
        assert_eq!(sent(1_700_000_000), "1700000000");
        let none = apply_write_headers(put(), None, None).build().unwrap();
        assert!(none.headers().get("X-OC-Mtime").is_none());
    }

    #[test]
    fn lock_holders() {
        let lock = |owner: &str, display: Option<&str>, ty, editor: Option<&str>| Lock {
            owner: owner.into(),
            owner_display_name: display.map(Into::into),
            owner_type: ty,
            editor: editor.map(Into::into),
            time: None,
            timeout: None,
            token: None,
        };
        use LockOwnerType::{App, Token, User};
        assert_eq!(
            lock("ann", Some("Ann"), User, None).holder(),
            "locked by Ann"
        );
        assert_eq!(lock("ann", None, User, None).holder(), "locked by ann");
        assert_eq!(
            lock("ann", Some("Ann"), User, Some("richdocuments")).holder(),
            "open in Nextcloud Office by Ann"
        );
        assert_eq!(
            lock("richdocuments", None, App, None).holder(),
            "open in Nextcloud Office"
        );
        assert_eq!(
            lock("richdocuments", Some("Collabora"), App, None).holder(),
            "open in Collabora"
        );
        assert_eq!(
            lock("bob", Some("Bob"), Token, None).holder(),
            "locked by Bob"
        );
    }

    #[test]
    fn hrefs_to_paths() {
        let p = "/remote.php/dav/files/alice/";
        assert_eq!(href_to_path("/remote.php/dav/files/alice/", p).unwrap(), "");
        assert_eq!(href_to_path("/remote.php/dav/files/alice", p).unwrap(), "");
        assert_eq!(
            href_to_path(
                "/remote.php/dav/files/alice/Spaces%20and%20(parens)/a%23b.txt",
                p
            )
            .unwrap(),
            "Spaces and (parens)/a#b.txt"
        );
        assert_eq!(
            href_to_path("https://h/remote.php/dav/files/alice/Docs/", p).unwrap(),
            "Docs"
        );
        assert_eq!(
            href_to_path("/remote.php/dav/files/alice/%C3%9Cn%C3%AF", p).unwrap(),
            "Ünï"
        );
        assert!(href_to_path("/remote.php/dav/files/bob/x", p).is_err());
        assert!(href_to_path("/remote.php/dav/files/alicex/y", p).is_err());
        // Encoded slashes and dot names would put the item somewhere else.
        assert!(href_to_path("/remote.php/dav/files/alice/a%2Fb", p).is_err());
        assert!(href_to_path("/remote.php/dav/files/alice/%2E%2E/bob/x", p).is_err());
        assert!(href_to_path("/remote.php/dav/files/alice/a/%2e", p).is_err());
        assert!(href_to_path("/remote.php/dav/files/alice%2Fx/y", p).is_err());
    }

    #[test]
    fn etags_and_file_ids() {
        assert_eq!(unquote_etag("\"abc\""), "abc");
        assert_eq!(unquote_etag("W/\"abc\""), "abc");
        assert_eq!(quote_etag("abc"), "\"abc\"");
        assert_eq!(
            file_id_from_header("00000123ocx1y2z3").as_deref(),
            Some("123")
        );
        assert_eq!(file_id_from_header("oc").as_deref(), None);
    }

    #[test]
    fn checksums() {
        let c: Checksum = "sha1:ABC".parse().unwrap();
        assert_eq!(c.to_string(), "SHA1:abc");
        assert!("nope".parse::<Checksum>().is_err());
        assert_eq!(Checksum::new("md5", &[0xde, 0xad]).to_string(), "MD5:dead");
    }

    #[test]
    fn permissions() {
        let p = Permissions("RGDNVW".into());
        assert!(p.can_write() && p.can_delete() && p.can_rename() && p.can_move());
        assert!(!p.can_add_file() && !p.is_shared());
    }
}
