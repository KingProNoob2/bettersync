//! Build output recognised by what is next to it, not by its name alone.
//!
//! `target` and `build` are ordinary folder names, so the ignore patterns
//! can't skip them. They are build output, and skipped like an ignored
//! folder marked deletable (`]`), only where a tool's marker says so:
//!
//! - `target` next to a `Cargo.toml` (Rust), or holding Cargo's
//!   `CACHEDIR.TAG` (a target folder moved away from its project);
//! - `build` next to a `build.gradle`, `build.gradle.kts`,
//!   `settings.gradle` or `settings.gradle.kts` (Gradle, Android).
//!
//! A folder recognised on one side (this computer, the server, the
//! journal) is hidden on all of them, as an ignored folder is: hidden on
//! one side only, it would look deleted there, and be deleted on the
//! other. Being deletable, it doesn't keep a deleted project folder alive.

use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

use sync_path::SyncPath;

/// The start of a valid `CACHEDIR.TAG` (<https://bford.info/cachedir/>).
const CACHEDIR_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// The files that make a folder of this name build output when they are
/// next to it.
fn markers(name: &str) -> &'static [&'static str] {
    match name {
        "target" => &["Cargo.toml"],
        "build" => &[
            "build.gradle",
            "build.gradle.kts",
            "settings.gradle",
            "settings.gradle.kts",
        ],
        _ => &[],
    }
}

/// Whether a folder of this name can be build output at all. Cheap: only
/// such folders are looked at further.
pub fn candidate(name: &str) -> bool {
    !markers(name).is_empty()
}

/// Whether the folder `name` is build output, given whether a file of a
/// given name is next to it.
pub fn by_siblings(name: &str, has_file: impl Fn(&str) -> bool) -> bool {
    markers(name).iter().any(|m| has_file(m))
}

/// Whether the folder `dir` of the sync folder at `root` is build output,
/// by what is on disk.
pub fn on_disk(root: &Path, dir: &SyncPath) -> bool {
    if dir.is_root() || !candidate(dir.name()) {
        return false;
    }
    let local = dir.to_local(root);
    let Some(parent) = local.parent() else {
        return false;
    };
    by_siblings(dir.name(), |m| parent.join(m).is_file())
        || (dir.name() == "target" && has_cache_tag(&local))
}

/// The build output folder that `path` is inside (or is, when `self_too`),
/// by what is on disk. Only folders with a candidate name are examined, so
/// this costs nothing for most paths.
pub fn containing_on_disk(root: &Path, path: &SyncPath, self_too: bool) -> Option<SyncPath> {
    let mut dir = SyncPath::root();
    let segments: Vec<&str> = path.segments().collect();
    for (i, name) in segments.iter().enumerate() {
        if i + 1 == segments.len() && !self_too {
            break;
        }
        dir = dir.join(name).ok()?;
        if candidate(name) && on_disk(root, &dir) {
            return Some(dir);
        }
    }
    None
}

/// Whether the folder at `dir` holds a valid `CACHEDIR.TAG`.
pub fn has_cache_tag(dir: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(dir.join("CACHEDIR.TAG")) else {
        return false;
    };
    let mut head = [0u8; CACHEDIR_SIGNATURE.len()];
    f.read_exact(&mut head).is_ok() && head == CACHEDIR_SIGNATURE
}

/// The build output folders among `items` (path, is a folder), from every
/// side at once: a folder is build output when its marker is next to it
/// on any side.
pub fn find<'a>(items: impl Iterator<Item = (&'a SyncPath, bool)>) -> HashSet<SyncPath> {
    let mut files: HashSet<&str> = HashSet::new();
    let mut dirs: Vec<&SyncPath> = Vec::new();
    for (path, is_dir) in items {
        if is_dir {
            if candidate(path.name()) {
                dirs.push(path);
            }
        } else {
            files.insert(path.as_str());
        }
    }
    dirs.into_iter()
        .filter(|d| {
            let parent = d.parent().unwrap_or_default();
            by_siblings(d.name(), |m| {
                let p = if parent.is_root() {
                    m.to_owned()
                } else {
                    format!("{}/{m}", parent.as_str())
                };
                files.contains(p.as_str())
            })
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> SyncPath {
        SyncPath::new(s).unwrap()
    }

    #[test]
    fn markers_next_to_the_folder_decide() {
        let items = [
            (p("rust"), true),
            (p("rust/Cargo.toml"), false),
            (p("rust/target"), true),
            (p("app/build"), true),
            (p("app/build.gradle.kts"), false),
            (p("Cargo.toml"), false),
            (p("target"), true),
            // No marker next to these.
            (p("docs/build"), true),
            (p("photos/target"), true),
            (p("rust/src/target"), true),
            // A file named like a marker folder isn't one.
            (p("other/Cargo.toml"), false),
            (p("other/target"), false),
        ];
        let found = find(items.iter().map(|(p, d)| (p, *d)));
        let mut found: Vec<&str> = found.iter().map(SyncPath::as_str).collect();
        found.sort_unstable();
        assert_eq!(found, ["app/build", "rust/target", "target"]);
    }

    #[test]
    fn on_disk_by_marker_or_cache_tag() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mk = |s: &str| std::fs::create_dir_all(root.join(s)).unwrap();
        let touch = |s: &str, data: &[u8]| std::fs::write(root.join(s), data).unwrap();
        mk("proj/target/debug");
        touch("proj/Cargo.toml", b"[package]");
        mk("moved/target");
        touch(
            "moved/target/CACHEDIR.TAG",
            b"Signature: 8a477f597d28d172789f06886806bc55\n# cargo",
        );
        mk("fake/target");
        touch("fake/target/CACHEDIR.TAG", b"not a tag");
        mk("plain/build");

        assert!(on_disk(root, &p("proj/target")));
        assert!(on_disk(root, &p("moved/target")));
        assert!(!on_disk(root, &p("fake/target")));
        assert!(!on_disk(root, &p("plain/build")));
        assert!(!on_disk(root, &p("proj")));

        let inside = |s: &str, self_too| containing_on_disk(root, &p(s), self_too);
        assert_eq!(inside("proj/target/debug", false), Some(p("proj/target")));
        assert_eq!(inside("proj/target", true), Some(p("proj/target")));
        assert_eq!(inside("proj/target", false), None);
        assert_eq!(inside("plain/build/x", true), None);
    }
}
