//! `SyncPath`: whatever it accepts is normalized, and the operations on it
//! agree with each other.
#![no_main]

use std::path::Path;

use libfuzzer_sys::fuzz_target;
use sync_path::{SyncPath, is_nfc, portable_name_problem};

fuzz_target!(|data: (&str, &str)| {
    let (a, b) = data;
    let Ok(p) = SyncPath::new(a) else {
        return;
    };
    let s = p.as_str();

    // Normalized: parsing it again gives the same path.
    assert_eq!(SyncPath::new(s).as_ref(), Ok(&p));
    assert!(is_nfc(s), "{s:?} is not NFC");
    assert!(!s.starts_with('/') && !s.ends_with('/') && !s.contains("//"));
    assert_eq!(p.to_string(), format!("/{s}"));
    assert!(SyncPath::new(&p.case_key()).is_ok(), "{s:?}");

    // Parent, name, depth and ancestry agree.
    let root = SyncPath::root();
    match p.parent() {
        None => assert!(p.is_root() && p.depth() == 0),
        Some(parent) => {
            assert_eq!(parent.join(p.name()).as_ref(), Ok(&p));
            assert!(parent.is_ancestor_of(&p));
            assert_eq!(parent.depth() + 1, p.depth());
            assert!(root.is_ancestor_of(&p));
            assert!(!p.is_ancestor_of(&parent));
        }
    }
    assert_eq!(p.rebase(&p, &root), Some(root.clone()));

    // A local round trip gives the path back.
    let base = Path::new("/sync/root");
    let local = p.to_local(base);
    assert_eq!(SyncPath::from_local(base, &local).as_ref(), Ok(&p));

    for name in p.segments() {
        let _ = portable_name_problem(name);
    }

    // Joining one more name, and moving between two paths.
    if let Ok(child) = p.join(b) {
        assert_eq!(child.parent().as_ref(), Some(&p));
        assert!(p.is_ancestor_of(&child));
        assert!(is_nfc(child.name()));
        let moved = SyncPath::new("moved").unwrap();
        let rebased = child.rebase(&p, &moved).unwrap();
        assert_eq!(rebased.parent(), Some(moved));
        assert_eq!(rebased.name(), child.name());
    }
    if let Ok(q) = SyncPath::new(b) {
        assert_eq!(p.is_ancestor_of(&q) && q.is_ancestor_of(&p), false);
        if p.is_ancestor_of(&q) {
            assert_eq!(q.rebase(&p, &p), Some(q.clone()));
        }
    }
});
