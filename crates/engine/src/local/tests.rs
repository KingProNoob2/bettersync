use std::fs;
use std::time::Instant;

use super::*;

fn p(s: &str) -> SyncPath {
    SyncPath::new(s).unwrap()
}

fn rules() -> IgnoreRules {
    IgnoreRules::new("node_modules/").unwrap()
}

fn scan_all(root: &Path) -> Snapshot {
    scan(root, &SyncPath::root(), &rules(), &ScanOptions::default()).unwrap()
}

fn paths(s: &Snapshot) -> Vec<&str> {
    s.entries.iter().map(|e| e.path.as_str()).collect()
}

fn write(root: &Path, rel: &str, data: &[u8]) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

#[test]
fn lists_a_tree_sorted() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "a.txt", b"hello");
    write(root, "b/c/d.txt", b"");
    write(root, "b/e.bin", &[0; 1000]);
    write(root, "a b/x", b"1");
    fs::create_dir(root.join("empty")).unwrap();

    let s = scan_all(root);
    assert_eq!(
        paths(&s),
        [
            "a b",
            "a b/x",
            "a.txt",
            "b",
            "b/c",
            "b/c/d.txt",
            "b/e.bin",
            "empty"
        ]
    );
    assert!(s.problems.is_empty(), "{:?}", s.problems);

    let a = s.get(&p("a.txt")).unwrap();
    assert_eq!((a.kind, a.size), (Kind::File, 5));
    assert_eq!(a.local_rel, None);
    assert_eq!(a.local_path(root), root.join("a.txt"));
    let meta = fs::metadata(root.join("a.txt")).unwrap();
    assert_eq!(a.mtime_ns, mtime_ns(&meta));
    let b = s.get(&p("b")).unwrap();
    assert_eq!((b.kind, b.size), (Kind::Dir, 0));
    assert_eq!(s.get(&p("b/e.bin")).unwrap().size, 1000);
    // Every entry has its own identity.
    let mut ids: Vec<_> = s.entries.iter().map(|e| (e.device, e.inode)).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), s.entries.len());
}

#[test]
fn subtree_scan() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "top.txt", b"");
    write(root, "sub/one.txt", b"");
    write(root, "sub/deeper/two.txt", b"");
    let s = scan(root, &p("sub"), &rules(), &ScanOptions::default()).unwrap();
    assert_eq!(
        paths(&s),
        ["sub/deeper", "sub/deeper/two.txt", "sub/one.txt"]
    );
}

#[test]
fn missing_or_wrong_start_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "file", b"");
    let opts = ScanOptions::default();
    assert!(matches!(
        scan(&root.join("gone"), &SyncPath::root(), &rules(), &opts),
        Err(ScanError::Root { .. })
    ));
    assert!(matches!(
        scan(root, &p("file"), &rules(), &opts),
        Err(ScanError::NotADirectory(_))
    ));
}

#[test]
fn ignored_items_are_skipped_and_not_entered() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "keep.txt", b"");
    write(root, ".DS_Store", b"");
    write(root, "docs/~$report.docx", b"");
    write(root, "app/node_modules/pkg/index.js", b"");
    write(root, "app/node_modules.txt", b"");
    let s = scan_all(root);
    assert_eq!(
        paths(&s),
        ["app", "app/node_modules.txt", "docs", "keep.txt"]
    );
    let mut ignored: Vec<_> = s
        .ignored
        .iter()
        .map(|i| {
            (
                i.parent.as_str().to_owned(),
                i.name.as_str(),
                i.is_dir,
                i.deletable,
            )
        })
        .collect();
    ignored.sort();
    assert_eq!(
        ignored,
        [
            (String::new(), ".DS_Store", false, true),
            ("app".to_owned(), "node_modules", true, false),
            ("docs".to_owned(), "~$report.docx", false, false),
        ]
    );
}

#[test]
fn non_nfc_names_keep_their_disk_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let nfd = "Cafe\u{301}"; // "Café" decomposed
    write(root, &format!("{nfd}/me\u{301}nu.txt"), b"x");
    write(root, &format!("{nfd}/plain.txt"), b"y");
    let s = scan_all(root);
    assert_eq!(paths(&s), ["Café", "Café/ménu.txt", "Café/plain.txt"]);
    for e in &s.entries {
        let rel = e.local_rel.as_ref().expect("on-disk path kept");
        assert!(rel.starts_with(nfd));
        assert!(e.local_path(root).exists(), "{}", rel.display());
    }
}

#[test]
fn non_nfc_names_are_found_by_their_nfc_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let nfd = "Cafe\u{301}"; // "Café" decomposed
    write(root, &format!("{nfd}/me\u{301}nu.txt"), b"x");
    let found = find_on_disk(root, &p("Café/ménu.txt"));
    assert_eq!(fs::read(&found).unwrap(), b"x");
    // Linux keeps the name as written; APFS finds either form anyway.
    #[cfg(target_os = "linux")]
    assert_eq!(found, root.join(nfd).join("me\u{301}nu.txt"));
    // Not there: as written, below what was found.
    let new = find_on_disk(root, &p("Café/new.txt"));
    assert_eq!(new.parent(), found.parent());
    assert_eq!(
        find_on_disk(root, &p("none/x")),
        root.join("none").join("x")
    );
}

/// Only file systems that don't normalize can hold both forms of a name.
#[cfg(target_os = "linux")]
#[test]
fn normalization_clash_skips_both() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "Caf\u{e9}.txt", b"nfc");
    write(root, "Cafe\u{301}.txt", b"nfd");
    write(root, "other.txt", b"");
    let s = scan_all(root);
    assert_eq!(paths(&s), ["other.txt"]);
    assert_eq!(
        s.problems,
        [Problem::NormalizationClash {
            path: p("Café.txt")
        }]
    );
}

#[cfg(unix)]
#[test]
fn symlinks_and_special_files_are_reported_not_followed() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(outside.path(), "secret.txt", b"");
    write(root, "real.txt", b"");
    std::os::unix::fs::symlink(outside.path(), root.join("link-dir")).unwrap();
    std::os::unix::fs::symlink("real.txt", root.join("link-file")).unwrap();
    let fifo = std::process::Command::new("mkfifo")
        .arg(root.join("pipe"))
        .status()
        .unwrap();
    assert!(fifo.success());
    let s = scan_all(root);
    assert_eq!(paths(&s), ["real.txt"]);
    assert_eq!(
        s.problems,
        [
            Problem::Symlink {
                path: p("link-dir")
            },
            Problem::Symlink {
                path: p("link-file")
            },
            Problem::Special { path: p("pipe") },
        ]
    );
}

/// A scan that starts at a symbolic link, or below one, reports the link
/// and lists nothing: never the link's target as the folder's contents.
#[cfg(unix)]
#[test]
fn a_scan_starting_at_or_below_a_symlink_does_not_follow_it() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(outside.path(), "private.txt", b"secret");
    write(outside.path(), "sub/deep.txt", b"secret");
    write(root, "real/sub/kept.txt", b"");
    std::os::unix::fs::symlink(outside.path(), root.join("Work")).unwrap();
    std::os::unix::fs::symlink(root.join("real"), root.join("alias")).unwrap();
    let opts = ScanOptions::default();
    for (start, link) in [
        ("Work", "Work"),
        ("Work/sub", "Work"),
        ("alias/sub", "alias"),
    ] {
        let s = scan(root, &p(start), &rules(), &opts).unwrap();
        assert!(s.entries.is_empty(), "{start}: {:?}", s.entries);
        assert_eq!(s.problems, [Problem::Symlink { path: p(link) }], "{start}");
    }
    // Real folders on the way are scanned as before.
    let s = scan(root, &p("real/sub"), &rules(), &opts).unwrap();
    assert_eq!(paths(&s), ["real/sub/kept.txt"]);
    assert!(s.problems.is_empty());
    // A sync root that is itself a link is fine: only what's below counts.
    let linked_root = outside.path().join("root-link");
    std::os::unix::fs::symlink(root, &linked_root).unwrap();
    let s = scan(&linked_root, &p("real"), &rules(), &opts).unwrap();
    assert_eq!(paths(&s), ["real/sub", "real/sub/kept.txt"]);
}

#[cfg(unix)]
#[test]
fn invalid_names_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "bad\u{1}name", b"");
    write(root, "ok", b"");
    let s = scan_all(root);
    assert_eq!(paths(&s), ["ok"]);
    assert!(matches!(
        &s.problems[..],
        [Problem::InvalidName { name, error: PathError::ControlChar(_), .. }] if name == "bad\u{1}name"
    ));
}

#[cfg(unix)]
#[test]
fn unreadable_directory_is_reported_and_siblings_scanned() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "locked/inside.txt", b"");
    write(root, "open/fine.txt", b"");
    let locked = root.join("locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    // Root ignores permissions (CI containers): nothing to test then.
    let readable = fs::read_dir(&locked).is_ok();
    let s = scan_all(root);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    if readable {
        return;
    }
    assert_eq!(paths(&s), ["locked", "open", "open/fine.txt"]);
    assert_eq!(s.unreadable().collect::<Vec<_>>(), [&p("locked")]);
}

/// The Phase 2 benchmark: 100k files in 1,000 directories. Ignored by
/// default (creating the tree takes a while); run with
/// `cargo test --release -p engine -- --ignored --nocapture scan_100k`.
#[test]
#[ignore = "benchmark"]
fn scan_100k() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let t = Instant::now();
    for d in 0..1000 {
        let sub = root.join(format!("d{:02}/sub{d:04}", d % 37));
        fs::create_dir_all(&sub).unwrap();
        for f in 0..100 {
            fs::write(sub.join(format!("file-{f:03}.txt")), b"x").unwrap();
        }
    }
    let create = t.elapsed();
    // A first scan warms the OS caches; the second is the one that counts
    // for a client that rescans a folder it has seen before.
    let cold = scan_all(root);
    let warm = scan_all(root);
    assert_eq!(warm.entries.len(), 100_000 + 1000 + 37);
    assert_eq!(cold.entries, warm.entries);
    #[allow(clippy::print_stderr)]
    {
        eprintln!(
            "100k files: create {create:.2?}, first scan {:.2?}, second scan {:.2?} ({} threads)",
            cold.elapsed,
            warm.elapsed,
            ScanOptions::default().threads
        );
    }
}
