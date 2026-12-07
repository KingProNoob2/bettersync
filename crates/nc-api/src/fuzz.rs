//! Entry points for the fuzz targets (`fuzz/` at the repository root),
//! behind the `fuzzing` feature. They reach the parsers that the rest of
//! the crate keeps private. Not a stable API.

use bytes::Bytes;
use futures::stream;
use tokio_util::io::StreamReader;

use crate::Result;
use crate::dav::Entry;

/// The prefix the hrefs of a listing must start with.
pub const PREFIX: &str = "/remote.php/dav/files/alice/";

/// Parse `body` as a PROPFIND multistatus that arrives in pieces of
/// `chunk` bytes (at least 1), as from the network, and turn each response
/// into an [`Entry`].
pub fn listing(body: &[u8], chunk: usize) -> Result<Vec<Entry>> {
    let pieces: Vec<std::io::Result<Bytes>> = body
        .chunks(chunk.max(1))
        .map(|c| Ok(Bytes::copy_from_slice(c)))
        .collect();
    let reader = tokio::io::BufReader::new(StreamReader::new(stream::iter(pieces)));
    // Everything is in memory, so the future never waits on anything.
    let raw = futures::executor::block_on(crate::xml::parse_multistatus(reader))?;
    raw.into_iter()
        .map(|r| Entry::from_raw(r, PREFIX))
        .collect()
}

/// The message and exception of an error response body.
pub fn error_body(body: &[u8]) -> (Option<String>, Option<String>) {
    crate::error::parse_error_body(body)
}

/// Decode a PROPFIND href into a path under [`PREFIX`].
pub fn href(href: &str) -> Result<String> {
    crate::dav::href_to_path(href, PREFIX)
}
