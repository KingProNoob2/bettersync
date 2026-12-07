//! The computer's name, as shown in names BetterSync makes (conflict
//! copies: `report (conflict MacBook 2026-12-07 101530).txt`).

/// This computer's name without a domain (`MacBook`, not
/// `MacBook.local`), or `this computer` if it can't be read. Characters
/// that can't be in a file name are replaced.
pub fn device_name() -> String {
    let raw = raw_name().unwrap_or_default();
    let short = raw.split('.').next().unwrap_or("").trim();
    let clean: String = short
        .chars()
        .map(|c| {
            if c.is_control() || "/\\:*?\"<>|".contains(c) {
                '-'
            } else {
                c
            }
        })
        .collect();
    if clean.is_empty() {
        "this computer".to_owned()
    } else {
        clean
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn raw_name() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for `buf.len()` bytes; gethostname writes
    // at most that many and we stop at the first NUL (or the end).
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Some(String::from_utf8_lossy(&buf[..end]).into_owned())
}

#[cfg(windows)]
fn raw_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_usable_name() {
        let n = device_name();
        assert!(!n.is_empty());
        assert!(!n.contains('/') && !n.contains('.'), "{n}");
    }
}
