//! A PROPFIND multistatus body, parsed as it streams in, then turned into
//! entries. It must never panic, and how the body is cut into network
//! chunks must not change the result.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&first, body)) = data.split_first() else {
        return;
    };
    let chunk = usize::from(first % 64) + 1;
    let whole = nc_api::fuzz::listing(body, body.len().max(1));
    let pieces = nc_api::fuzz::listing(body, chunk);
    match (&whole, &pieces) {
        (Ok(a), Ok(b)) => assert_eq!(a, b, "chunk size {chunk} changed the listing"),
        (Err(_), Err(_)) => {}
        _ => panic!("chunk size {chunk} changed the outcome: {whole:?} vs {pieces:?}"),
    }
    for e in whole.iter().flatten() {
        // Paths are relative, with no empty, `.` or `..` segments.
        if !e.path.is_empty() {
            for seg in e.path.split('/') {
                assert!(!seg.is_empty() && seg != "." && seg != "..", "{:?}", e.path);
            }
        }
    }
});
