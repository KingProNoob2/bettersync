//! A file name read from a local disk, as raw bytes (Linux allows any
//! bytes but `/` and NUL): either rejected, or a one-segment `SyncPath`
//! that finds the same name again.
#![no_main]

use libfuzzer_sys::fuzz_target;

#[cfg(unix)]
fuzz_target!(|bytes: &[u8]| {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use sync_path::{SyncPath, needs_local_name};

    let name = OsStr::from_bytes(bytes);
    let root = SyncPath::root();
    let Ok(p) = root.join_os(name) else {
        return;
    };
    assert_eq!(p.depth(), 1);
    let text = name.to_str().expect("join_os accepted a non-UTF-8 name");
    // The path keeps the NFC form; the scanner keeps the disk's name when
    // they differ.
    assert_eq!(needs_local_name(name), p.name() != text);
    let base = Path::new("/sync/root");
    assert_eq!(SyncPath::from_local(base, &base.join(name)).as_ref(), Ok(&p));
});

#[cfg(not(unix))]
fuzz_target!(|_bytes: &[u8]| {});
