//! WebDAV XML: the PROPFIND request body and a streaming multistatus parser.
//!
//! The parser reads the response as it arrives, so a listing of a directory
//! with 100k entries never holds the whole body in memory. It resolves
//! namespaces properly (prefixes vary between servers and proxies).

use quick_xml::NsReader;
use quick_xml::Reader;
use quick_xml::events::Event;
use quick_xml::name::{Namespace, ResolveResult};
use tokio::io::AsyncBufRead;

use crate::error::{Error, Result};

const DAV: &[u8] = b"DAV:";
const OC: &[u8] = b"http://owncloud.org/ns";
const NC: &[u8] = b"http://nextcloud.org/ns";

/// Everything BetterSync asks for in a PROPFIND (docs/PLAN.md, Phase 1).
pub(crate) const PROPFIND_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns" xmlns:nc="http://nextcloud.org/ns">
  <d:prop>
    <d:resourcetype/>
    <d:getetag/>
    <d:getlastmodified/>
    <d:getcontentlength/>
    <d:getcontenttype/>
    <oc:fileid/>
    <oc:permissions/>
    <oc:size/>
    <oc:checksums/>
    <nc:is-encrypted/>
    <nc:lock/>
    <nc:lock-owner/>
    <nc:lock-owner-type/>
    <nc:lock-owner-displayname/>
    <nc:lock-owner-editor/>
    <nc:lock-time/>
    <nc:lock-timeout/>
    <nc:lock-token/>
  </d:prop>
</d:propfind>
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ns {
    Dav,
    Oc,
    Nc,
    Other,
}

fn ns_of(r: &ResolveResult<'_>) -> Ns {
    match r {
        ResolveResult::Bound(Namespace(n)) if *n == DAV => Ns::Dav,
        ResolveResult::Bound(Namespace(n)) if *n == OC => Ns::Oc,
        ResolveResult::Bound(Namespace(n)) if *n == NC => Ns::Nc,
        _ => Ns::Other,
    }
}

/// Raw property values of one `<d:response>`, taken only from propstats
/// with a 2xx status (properties the server doesn't have come back as 404).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Props {
    pub(crate) is_collection: bool,
    pub(crate) etag: Option<String>,
    pub(crate) last_modified: Option<String>,
    pub(crate) content_length: Option<String>,
    pub(crate) content_type: Option<String>,
    pub(crate) file_id: Option<String>,
    pub(crate) permissions: Option<String>,
    pub(crate) size: Option<String>,
    pub(crate) checksums: Vec<String>,
    pub(crate) is_encrypted: Option<String>,
    pub(crate) lock: Option<String>,
    pub(crate) lock_owner: Option<String>,
    pub(crate) lock_owner_type: Option<String>,
    pub(crate) lock_owner_displayname: Option<String>,
    pub(crate) lock_owner_editor: Option<String>,
    pub(crate) lock_time: Option<String>,
    pub(crate) lock_timeout: Option<String>,
    pub(crate) lock_token: Option<String>,
}

impl Props {
    fn slot(&mut self, ns: Ns, local: &str) -> Option<&mut Option<String>> {
        Some(match (ns, local) {
            (Ns::Dav, "getetag") => &mut self.etag,
            (Ns::Dav, "getlastmodified") => &mut self.last_modified,
            (Ns::Dav, "getcontentlength") => &mut self.content_length,
            (Ns::Dav, "getcontenttype") => &mut self.content_type,
            (Ns::Oc, "fileid") => &mut self.file_id,
            (Ns::Oc, "permissions") => &mut self.permissions,
            (Ns::Oc, "size") => &mut self.size,
            (Ns::Nc, "is-encrypted") => &mut self.is_encrypted,
            (Ns::Nc, "lock") => &mut self.lock,
            (Ns::Nc, "lock-owner") => &mut self.lock_owner,
            (Ns::Nc, "lock-owner-type") => &mut self.lock_owner_type,
            (Ns::Nc, "lock-owner-displayname") => &mut self.lock_owner_displayname,
            (Ns::Nc, "lock-owner-editor") => &mut self.lock_owner_editor,
            (Ns::Nc, "lock-time") => &mut self.lock_time,
            (Ns::Nc, "lock-timeout") => &mut self.lock_timeout,
            (Ns::Nc, "lock-token") => &mut self.lock_token,
            _ => return None,
        })
    }

    fn merge(&mut self, other: Props) {
        let Props {
            is_collection,
            etag,
            last_modified,
            content_length,
            content_type,
            file_id,
            permissions,
            size,
            checksums,
            is_encrypted,
            lock,
            lock_owner,
            lock_owner_type,
            lock_owner_displayname,
            lock_owner_editor,
            lock_time,
            lock_timeout,
            lock_token,
        } = other;
        self.is_collection |= is_collection;
        for (dst, src) in [
            (&mut self.etag, etag),
            (&mut self.last_modified, last_modified),
            (&mut self.content_length, content_length),
            (&mut self.content_type, content_type),
            (&mut self.file_id, file_id),
            (&mut self.permissions, permissions),
            (&mut self.size, size),
            (&mut self.is_encrypted, is_encrypted),
            (&mut self.lock, lock),
            (&mut self.lock_owner, lock_owner),
            (&mut self.lock_owner_type, lock_owner_type),
            (&mut self.lock_owner_displayname, lock_owner_displayname),
            (&mut self.lock_owner_editor, lock_owner_editor),
            (&mut self.lock_time, lock_time),
            (&mut self.lock_timeout, lock_timeout),
            (&mut self.lock_token, lock_token),
        ] {
            if src.is_some() {
                *dst = src;
            }
        }
        self.checksums.extend(checksums);
    }
}

/// One `<d:response>`: its (still percent-encoded) href and properties.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RawResponse {
    pub(crate) href: String,
    pub(crate) props: Props,
}

/// The multistatus state machine, fed with start/end/text events.
#[derive(Default)]
struct Multistatus {
    stack: Vec<(Ns, String)>,
    text: String,
    response: Option<RawResponse>,
    propstat: Props,
    status: String,
    out: Vec<RawResponse>,
    saw_root: bool,
}

impl Multistatus {
    fn start(&mut self, ns: Ns, local: &str) {
        self.text.clear();
        match (ns, local) {
            (Ns::Dav, "multistatus") if self.stack.is_empty() => self.saw_root = true,
            (Ns::Dav, "response") => self.response = Some(RawResponse::default()),
            (Ns::Dav, "propstat") => {
                self.propstat = Props::default();
                self.status.clear();
            }
            (Ns::Dav, "collection") if self.parent_is(Ns::Dav, "resourcetype", 0) => {
                self.propstat.is_collection = true;
            }
            _ => {}
        }
        self.stack.push((ns, local.to_owned()));
    }

    /// Whether the element `levels_up` above the current one is `(ns, local)`.
    fn parent_is(&self, ns: Ns, local: &str, levels_up: usize) -> bool {
        self.stack
            .len()
            .checked_sub(1 + levels_up)
            .and_then(|i| self.stack.get(i))
            .is_some_and(|(n, l)| *n == ns && l == local)
    }

    fn end(&mut self) {
        let Some((ns, local)) = self.stack.pop() else {
            return;
        };
        let text = std::mem::take(&mut self.text);
        match (ns, local.as_str()) {
            (Ns::Dav, "href") if self.parent_is(Ns::Dav, "response", 0) => {
                if let Some(r) = &mut self.response {
                    r.href = text.trim().to_owned();
                }
            }
            (Ns::Dav, "status") if self.parent_is(Ns::Dav, "propstat", 0) => {
                self.status = text.trim().to_owned();
            }
            (Ns::Dav, "propstat") => {
                // "HTTP/1.1 200 OK": take only successful propstats.
                let ok = self
                    .status
                    .split_whitespace()
                    .nth(1)
                    .is_some_and(|code| code.starts_with('2'));
                let props = std::mem::take(&mut self.propstat);
                if ok && let Some(r) = &mut self.response {
                    r.props.merge(props);
                }
            }
            (Ns::Dav, "response") => {
                if let Some(r) = self.response.take() {
                    self.out.push(r);
                }
            }
            (Ns::Oc, "checksum") if self.parent_is(Ns::Oc, "checksums", 0) => {
                self.propstat
                    .checksums
                    .extend(text.split_whitespace().map(str::to_owned));
            }
            (ns, local) if self.parent_is(Ns::Dav, "prop", 0) => {
                if let Some(slot) = self.propstat.slot(ns, local) {
                    *slot = Some(text.trim().to_owned());
                }
            }
            _ => {}
        }
    }
}

fn xml_err(e: impl std::fmt::Display) -> Error {
    Error::InvalidResponse(format!("bad XML: {e}"))
}

/// Parse a 207 multistatus body as it streams in.
pub(crate) async fn parse_multistatus<R: AsyncBufRead + Unpin>(
    input: R,
) -> Result<Vec<RawResponse>> {
    let mut reader = NsReader::from_reader(input);
    let mut buf = Vec::new();
    let mut ms = Multistatus::default();
    loop {
        buf.clear();
        let (resolved, event) = reader
            .read_resolved_event_into_async(&mut buf)
            .await
            .map_err(|e| match e {
                // The body stream failed: the connection dropped mid-listing.
                quick_xml::Error::Io(io) => Error::Interrupted(io.to_string()),
                other => xml_err(other),
            })?;
        match event {
            Event::Start(e) => {
                let local = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                ms.start(ns_of(&resolved), &local);
            }
            Event::Empty(e) => {
                let local = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                ms.start(ns_of(&resolved), &local);
                ms.end();
            }
            Event::End(_) => ms.end(),
            Event::Text(t) => ms.text.push_str(&t.decode().map_err(xml_err)?),
            Event::CData(t) => ms.text.push_str(&t.decode().map_err(xml_err)?),
            Event::GeneralRef(r) => push_ref(&mut ms.text, &r)?,
            Event::Eof => break,
            _ => {}
        }
    }
    // A cut-off body must never pass as a shorter listing: the engine
    // would read the missing entries as deleted.
    if !ms.stack.is_empty() {
        return Err(Error::InvalidResponse(
            "truncated multistatus response".into(),
        ));
    }
    if !ms.saw_root {
        return Err(Error::InvalidResponse(
            "expected a WebDAV multistatus response".into(),
        ));
    }
    Ok(ms.out)
}

fn push_ref(out: &mut String, r: &quick_xml::events::BytesRef<'_>) -> Result<()> {
    if let Some(c) = r.resolve_char_ref().map_err(xml_err)? {
        out.push(c);
        return Ok(());
    }
    let name = r.decode().map_err(xml_err)?;
    match quick_xml::escape::resolve_predefined_entity(&name) {
        Some(s) => out.push_str(s),
        None => return Err(xml_err(format!("unknown entity &{name};"))),
    }
    Ok(())
}

/// Text of the first element with this local name (any namespace), for
/// reading messages out of small error bodies.
pub(crate) fn first_element_text(body: &[u8], local: &str) -> Option<String> {
    let mut reader = Reader::from_reader(body);
    let mut buf = Vec::new();
    let mut inside = false;
    let mut text = String::new();
    loop {
        buf.clear();
        match reader.read_event_into(&mut buf).ok()? {
            Event::Start(e) if e.local_name().as_ref() == local.as_bytes() => inside = true,
            Event::End(e) if inside && e.local_name().as_ref() == local.as_bytes() => {
                let t = text.trim();
                return (!t.is_empty()).then(|| t.to_owned());
            }
            Event::Text(t) if inside => text.push_str(&t.decode().ok()?),
            Event::GeneralRef(r) if inside => push_ref(&mut text, &r).ok()?,
            Event::Eof => return None,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Shape of a real Nextcloud 35 response, with a different prefix for
    // DAV: to make sure prefixes are resolved, not matched literally.
    const LISTING: &str = r#"<?xml version="1.0"?>
<D:multistatus xmlns:D="DAV:" xmlns:s="http://sabredav.org/ns" xmlns:oc="http://owncloud.org/ns" xmlns:nc="http://nextcloud.org/ns">
 <D:response>
  <D:href>/remote.php/dav/files/alice/Spaces%20and%20(parens)/</D:href>
  <D:propstat>
   <D:prop>
    <D:resourcetype><D:collection/></D:resourcetype>
    <D:getetag>&quot;6929c4b0d0a6f&quot;</D:getetag>
    <D:getlastmodified>Fri, 04 Dec 2026 10:15:12 GMT</D:getlastmodified>
    <oc:fileid>42</oc:fileid>
    <oc:permissions>RGDNVCK</oc:permissions>
    <oc:size>1234</oc:size>
    <nc:is-encrypted>0</nc:is-encrypted>
   </D:prop>
   <D:status>HTTP/1.1 200 OK</D:status>
  </D:propstat>
  <D:propstat>
   <D:prop><D:getcontentlength/><oc:checksums/><nc:lock/></D:prop>
   <D:status>HTTP/1.1 404 Not Found</D:status>
  </D:propstat>
 </D:response>
 <D:response>
  <D:href>/remote.php/dav/files/alice/Spaces%20and%20(parens)/a%20%26%20b.txt</D:href>
  <D:propstat>
   <D:prop>
    <D:resourcetype/>
    <D:getetag>"e1"</D:getetag>
    <D:getcontentlength>5</D:getcontentlength>
    <oc:checksums><oc:checksum>SHA1:abc MD5:def</oc:checksum></oc:checksums>
    <nc:lock>1</nc:lock>
    <nc:lock-owner>bob</nc:lock-owner>
    <nc:lock-owner-displayname>Bob &amp; Co</nc:lock-owner-displayname>
   </D:prop>
   <D:status>HTTP/1.1 200 OK</D:status>
  </D:propstat>
 </D:response>
</D:multistatus>"#;

    #[tokio::test]
    async fn parses_listing() {
        let out = parse_multistatus(LISTING.as_bytes()).await.unwrap();
        assert_eq!(out.len(), 2);

        let dir = &out[0];
        assert_eq!(
            dir.href,
            "/remote.php/dav/files/alice/Spaces%20and%20(parens)/"
        );
        assert!(dir.props.is_collection);
        assert_eq!(dir.props.etag.as_deref(), Some("\"6929c4b0d0a6f\""));
        assert_eq!(dir.props.file_id.as_deref(), Some("42"));
        assert_eq!(dir.props.permissions.as_deref(), Some("RGDNVCK"));
        assert_eq!(dir.props.size.as_deref(), Some("1234"));
        // 404 propstat ignored
        assert_eq!(dir.props.content_length, None);
        assert_eq!(dir.props.lock, None);

        let file = &out[1];
        assert!(!file.props.is_collection);
        assert_eq!(file.props.content_length.as_deref(), Some("5"));
        assert_eq!(file.props.checksums, ["SHA1:abc", "MD5:def"]);
        assert_eq!(file.props.lock.as_deref(), Some("1"));
        assert_eq!(
            file.props.lock_owner_displayname.as_deref(),
            Some("Bob & Co")
        );
    }

    #[tokio::test]
    async fn rejects_garbage() {
        assert!(parse_multistatus(&b"<a><b></a>"[..]).await.is_err());
    }

    #[tokio::test]
    async fn truncated_body_is_an_error() {
        // Cut anywhere, including right after a complete <d:response>.
        let after_first = LISTING.find("</D:response>").unwrap() + "</D:response>".len();
        for cut in [LISTING.len() / 3, after_first, LISTING.len() - 2] {
            let r = parse_multistatus(&LISTING.as_bytes()[..cut]).await;
            assert!(r.is_err(), "cut at {cut} parsed as {r:?}");
        }
    }

    #[tokio::test]
    async fn not_a_multistatus() {
        assert!(
            parse_multistatus(&b"<html><body>login</body></html>"[..])
                .await
                .is_err()
        );
    }

    #[test]
    fn propfind_body_is_well_formed() {
        let mut r = Reader::from_str(PROPFIND_BODY);
        while r.read_event().unwrap() != Event::Eof {}
    }
}
