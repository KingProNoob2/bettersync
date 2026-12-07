//! The body of an error response (Sabre XML or OCS JSON): never panics.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = nc_api::fuzz::error_body(data);
});
