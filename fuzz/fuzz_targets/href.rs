//! A PROPFIND href: either rejected, or a path inside the user's files
//! with no empty, `.` or `..` segments, that a valid `SyncPath` accepts
//! unless the name has a control character.
#![no_main]

use libfuzzer_sys::fuzz_target;
use sync_path::{PathError, SyncPath};

fuzz_target!(|href: &str| {
    let Ok(path) = nc_api::fuzz::href(href) else {
        return;
    };
    assert!(!path.starts_with('/') && !path.ends_with('/'), "{path:?}");
    if !path.is_empty() {
        for seg in path.split('/') {
            assert!(!seg.is_empty() && seg != "." && seg != "..", "{path:?}");
        }
    }
    match SyncPath::new(&path) {
        Ok(_) | Err(PathError::ControlChar(_)) => {}
        Err(e) => panic!("{href:?} -> {path:?}: {e}"),
    }
});
