//! Uploads that need more than a single `PUT`: chunked upload v2 for large
//! files and bulk upload for many small ones.

pub mod bulk;
pub mod chunked;

pub use bulk::{BULK_MAX_FILE_SIZE, BULK_MAX_FILES, BulkFile, BulkOutcome};
pub use chunked::{ChunkedUpload, DEFAULT_CHUNK_SIZE, FinishOptions, MAX_CHUNKS};
