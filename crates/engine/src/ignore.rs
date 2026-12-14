//! Ignore rules, in the official client's `sync-exclude.lst` format, so a
//! list carried over from it means the same thing here.
//!
//! - One pattern per line. Empty lines and lines starting with `#` are
//!   skipped; write `\#` for a pattern that starts with `#`.
//! - A leading `]` marks the pattern *deletable*: such files don't keep
//!   their folder alive. When a folder is deleted on the other side and
//!   contains only deletable ignored files (`.DS_Store`, `Thumbs.db`, …),
//!   the folder may be deleted along with them.
//! - A trailing `/` matches directories only.
//! - A pattern without `/` matches a file or directory *name* at any depth.
//!   A pattern with `/` matches the *path* from the sync root (a leading `/`
//!   is optional).
//! - `*` matches within one name, `?` one character, `[abc]` a class. An
//!   ignored directory is ignored with everything inside it.
//! - On macOS and Windows matching ignores case, like their file systems.

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use sha1::{Digest, Sha1};
use sync_path::SyncPath;

/// What the rules say about an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Sync it.
    Keep,
    /// Leave it alone.
    Ignore {
        /// Every matching pattern was marked deletable with `]`.
        deletable: bool,
    },
}

/// A pattern that doesn't compile.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("ignore pattern on line {line} ({pattern:?}): {message}")]
pub struct PatternError {
    /// 1-based line in the pattern text.
    pub line: usize,
    /// The pattern as written.
    pub pattern: String,
    /// What's wrong with it.
    pub message: String,
}

/// Built-in rules, applied before the user's. Mostly the official client's
/// defaults: OS metadata, editor and office temp files, partial downloads,
/// and the state files of sync clients (including the official client's
/// journal, which sits inside the sync root).
///
/// Adapted from `sync-exclude.lst` of the Nextcloud desktop client
/// (<https://github.com/nextcloud/desktop>), SPDX-FileCopyrightText:
/// Nextcloud GmbH and Nextcloud contributors, ownCloud GmbH;
/// SPDX-License-Identifier: GPL-2.0-or-later. Used here under
/// GPL-3.0-or-later, as "or later" allows; credited in
/// `THIRD_PARTY_LICENSES.txt`.
pub const BUILTIN: &str = r"# OS metadata. Deletable: it never keeps a deleted folder alive.
].DS_Store
]._*
]Icon\r*
]Thumbs.db
]photothumb.db
]desktop.ini
].directory
].fuse_hidden*
].nfs*
].Trash-*
].Trashes
].TemporaryItems
].DocumentRevisions-V100
].Spotlight-V100
].fseventsd
].apdisk
]$RECYCLE.BIN
System Volume Information

# Office, editor and other application temp files
~$*
.~lock.*#
~*.tmp
]*.~*
*~
.*.sw?
.*.*sw?
\#*#
*.kate-swp
*.gnucash.tmp-*
*.textClipping
*.sb-*

# Partial downloads
*.part
*.filepart
*.crdownload

# Sync clients' state: BetterSync's own temp files, the official client's
# journal and logs, and other tools
.~bsync-*
.sync_*.db*
._sync_*.db*
.csync_journal.db*
.owncloudsync.log*
.nextcloudsync.log*
.sync-exclude.lst
# The official client's virtual file placeholders (suffix mode): no
# content, never uploaded. Deletable: they don't keep a folder alive.
]*.nextcloud
.synkron.*
.sync.ffs_db
.symform
.symform-store
*.unison

# Build output and tool caches, written and rewritten by the thousand:
# Swift Package Manager's .build (with Xcode's index store), Gradle's and
# Kotlin's caches, the Android NDK's native builds. Deletable: they can be
# built again, so they never keep a deleted folder alive. (A Rust project's
# `target` and a Gradle `build` folder are told by what's next to them:
# see `build_output`.)
].build/
].gradle/
].kotlin/
].cxx/
].externalNativeBuild/
";

#[derive(Debug, Clone, Copy)]
struct Meta {
    deletable: bool,
    dir_only: bool,
}

/// Compiled rules. Cheap to share between scanner threads.
#[derive(Debug, Clone)]
pub struct IgnoreRules {
    names: GlobSet,
    name_meta: Vec<Meta>,
    paths: GlobSet,
    path_meta: Vec<Meta>,
    fingerprint: String,
}

impl IgnoreRules {
    /// The built-in rules plus `user` patterns, matching case-insensitively
    /// where the OS does (macOS, Windows).
    pub fn new(user: &str) -> Result<Self, PatternError> {
        Self::with_case(user, cfg!(any(target_os = "macos", target_os = "windows")))
    }

    /// Like [`new`](Self::new) with explicit case handling.
    pub fn with_case(user: &str, case_insensitive: bool) -> Result<Self, PatternError> {
        // Editors on Windows may start a UTF-8 file with a byte order mark,
        // which would otherwise be part of the first pattern.
        let user = user.strip_prefix('\u{feff}').unwrap_or(user);
        let mut names = GlobSetBuilder::new();
        let mut name_meta = Vec::new();
        let mut paths = GlobSetBuilder::new();
        let mut path_meta = Vec::new();
        let mut print = Sha1::new();
        print.update(if case_insensitive { b"i\n" } else { b"s\n" });
        // How build output is recognised (`build_output`): a change there
        // changes what is hidden too.
        print.update(b"build-output 1\n");
        for (text, is_builtin) in [(BUILTIN, true), (user, false)] {
            for (i, raw) in text.lines().enumerate() {
                let Some(p) = parse_line(raw) else { continue };
                for flag in [p.deletable, p.dir_only, p.is_path] {
                    print.update(if flag { b"1" } else { b"0" });
                }
                print.update(p.glob.as_bytes());
                print.update(b"\0");
                let glob = GlobBuilder::new(&p.glob)
                    .literal_separator(true)
                    .backslash_escape(true)
                    .case_insensitive(case_insensitive)
                    .build()
                    .map_err(|e| PatternError {
                        line: i + 1,
                        pattern: raw.to_owned(),
                        message: if is_builtin {
                            format!("built-in pattern is broken: {e}")
                        } else {
                            e.kind().to_string()
                        },
                    })?;
                let meta = Meta {
                    deletable: p.deletable,
                    dir_only: p.dir_only,
                };
                if p.is_path {
                    paths.add(glob);
                    path_meta.push(meta);
                } else {
                    names.add(glob);
                    name_meta.push(meta);
                }
            }
        }
        let build = |b: GlobSetBuilder| {
            b.build().map_err(|e| PatternError {
                line: 0,
                pattern: String::new(),
                message: e.to_string(),
            })
        };
        Ok(Self {
            names: build(names)?,
            name_meta,
            paths: build(paths)?,
            path_meta,
            fingerprint: hex::encode(print.finalize()),
        })
    }

    /// A short text that changes whenever the rules mean something else
    /// (the patterns, their flags, case handling). The engine keeps it in
    /// the journal to notice a change: what the old rules hid has no rows
    /// there, so folder ETags recorded under them can't be trusted.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// The built-in rules only.
    pub fn builtin() -> Self {
        Self::new("").expect("built-in ignore patterns compile")
    }

    /// Check `name` inside `parent`. Takes the raw name, not a `SyncPath`,
    /// so names that are not valid sync paths (like macOS's `Icon\r`) can
    /// still be matched and quietly skipped.
    pub fn check(&self, parent: &SyncPath, name: &str, is_dir: bool) -> Verdict {
        let mut hit = false;
        let mut deletable = true;
        let mut consider = |metas: &[Meta], idx: Vec<usize>| {
            for i in idx {
                let m = metas[i];
                if m.dir_only && !is_dir {
                    continue;
                }
                hit = true;
                deletable &= m.deletable;
            }
        };
        if self.names.is_match(name) {
            consider(&self.name_meta, self.names.matches(name));
        }
        if !self.paths.is_empty() {
            let full = if parent.is_root() {
                name.to_owned()
            } else {
                format!("{}/{name}", parent.as_str())
            };
            if self.paths.is_match(&full) {
                consider(&self.path_meta, self.paths.matches(&full));
            }
        }
        if hit {
            Verdict::Ignore { deletable }
        } else {
            Verdict::Keep
        }
    }
}

struct Parsed {
    glob: String,
    deletable: bool,
    dir_only: bool,
    is_path: bool,
}

fn parse_line(raw: &str) -> Option<Parsed> {
    // Spaces and tabs around a pattern don't count, as in the official
    // client (Qt's `trimmed()`), and neither does the \r of a \r\n line
    // end. A carriage return in a name (Icon\r) is written as the two
    // characters `\r`.
    let line = raw.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0B');
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (deletable, rest) = match line.strip_prefix(']') {
        Some(r) => (true, r),
        None => (false, line),
    };
    let (dir_only, rest) = match rest.strip_suffix('/') {
        Some(r) => (true, r),
        None => (false, rest),
    };
    let rest = rest.strip_prefix('/').map_or((false, rest), |r| (true, r));
    let (anchored, body) = rest;
    if body.is_empty() {
        return None;
    }
    // `\r` in a pattern means a carriage return (the official list writes
    // macOS's custom-icon file as `Icon\r`).
    let body = body.replace(r"\r", "\r");
    let is_path = anchored || body.contains('/');
    Some(Parsed {
        glob: body,
        deletable,
        dir_only,
        is_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> SyncPath {
        SyncPath::new(s).unwrap()
    }

    fn ignored(rules: &IgnoreRules, path: &str, is_dir: bool) -> bool {
        let sp = p(path);
        let parent = sp.parent().unwrap();
        rules.check(&parent, sp.name(), is_dir) != Verdict::Keep
    }

    #[test]
    fn the_fingerprint_changes_with_the_rules() {
        let a = IgnoreRules::with_case("*.pdf", false).unwrap();
        let b = IgnoreRules::with_case("*.pdf", false).unwrap();
        assert_eq!(a.fingerprint(), b.fingerprint());
        for other in ["", "]*.pdf", "*.pdf/", "/*.pdf", "*.PDF"] {
            let o = IgnoreRules::with_case(other, false).unwrap();
            assert_ne!(a.fingerprint(), o.fingerprint(), "{other:?}");
        }
        let ci = IgnoreRules::with_case("*.pdf", true).unwrap();
        assert_ne!(a.fingerprint(), ci.fingerprint());
        // Comments and blank lines don't change what the rules mean.
        let c = IgnoreRules::with_case("# taxes\n\n  *.pdf  ", false).unwrap();
        assert_eq!(a.fingerprint(), c.fingerprint());
    }

    #[test]
    fn builtin_rules() {
        let r = IgnoreRules::with_case("", false);
        let r = r.unwrap();
        for path in [
            ".DS_Store",
            "deep/dir/.DS_Store",
            "Thumbs.db",
            "docs/~$report.docx",
            "docs/.~lock.report.odt#",
            "x/file.part",
            ".sync_abc123.db",
            ".sync_abc123.db-wal",
            "._sync_abc.db",
            ".~bsync-42.part",
            ".owncloudsync.log",
            "notes.txt~",
            ".notes.txt.swp",
        ] {
            assert!(ignored(&r, path, false), "{path} should be ignored");
        }
        // SwiftPM's build folder, Gradle's and Kotlin's caches, the NDK's
        // builds, and everything in them.
        for dir in [".gradle", "app/.cxx", "app/.externalNativeBuild", ".kotlin"] {
            assert!(ignored(&r, dir, true), "{dir} should be ignored");
        }
        assert!(ignored(&r, "Packages/Kit/.build", true));
        assert!(ignored(&r, ".build", true));
        // A file of that name, and folders merely like it, are synced.
        assert!(!ignored(&r, "notes/.build", false));
        assert!(!ignored(&r, "src/build", true));
        assert!(!ignored(&r, "src/.builds", true));
        for path in [
            "readme.md",
            "partial.txt",
            "DS_Store",
            "my.sync_notes.db",
            "a/b/c.docx",
        ] {
            assert!(!ignored(&r, path, false), "{path} should be kept");
        }
        // Names that aren't valid SyncPaths are matched by raw name.
        assert_ne!(r.check(&SyncPath::root(), "Icon\r", false), Verdict::Keep);
    }

    #[test]
    fn deletable_marker() {
        let r = IgnoreRules::with_case("]*.bak\nkeepme*", false).unwrap();
        assert_eq!(
            r.check(&p("d"), ".DS_Store", false),
            Verdict::Ignore { deletable: true }
        );
        assert_eq!(
            r.check(&p("d"), "x.bak", false),
            Verdict::Ignore { deletable: true }
        );
        assert_eq!(
            r.check(&p("d"), "keepme.txt", false),
            Verdict::Ignore { deletable: false }
        );
        // A name matched by both a deletable and a non-deletable pattern
        // is not deletable.
        let r = IgnoreRules::with_case("]*.tmp\nimportant*", false).unwrap();
        assert_eq!(
            r.check(&p(""), "important.tmp", false),
            Verdict::Ignore { deletable: false }
        );
    }

    #[test]
    fn names_paths_and_dirs() {
        let r = IgnoreRules::with_case(
            "build/\n/top-only.txt\nnode_modules\nsrc/*.gen.rs\n\\#hash",
            false,
        )
        .unwrap();
        // trailing slash: directories only
        assert!(ignored(&r, "a/build", true));
        assert!(!ignored(&r, "a/build", false));
        // leading slash: anchored at the root
        assert!(ignored(&r, "top-only.txt", false));
        assert!(!ignored(&r, "sub/top-only.txt", false));
        // bare name: any depth
        assert!(ignored(&r, "x/y/node_modules", true));
        // path pattern: * doesn't cross /
        assert!(ignored(&r, "src/a.gen.rs", false));
        assert!(!ignored(&r, "src/sub/a.gen.rs", false));
        assert!(!ignored(&r, "other/src/a.gen.rs", false));
        // escaped #
        assert!(ignored(&r, "#hash", false));
    }

    #[test]
    fn comments_and_blank_lines() {
        let r = IgnoreRules::with_case("# comment\n\n   \n*.log\r\n", false).unwrap();
        assert!(ignored(&r, "a.log", false));
        assert!(!ignored(&r, "comment", false));
        // Spaces around a pattern don't count (the official client trims).
        let r = IgnoreRules::with_case("*.tmp \n\t build/\t\r\n  # note\n", false).unwrap();
        assert!(ignored(&r, "a.tmp", false));
        assert!(ignored(&r, "x/build", true));
        assert!(!ignored(&r, "note", false));
    }

    #[test]
    fn a_byte_order_mark_is_not_part_of_the_first_pattern() {
        let r = IgnoreRules::with_case("\u{feff}node_modules/\r\n*.log\r\n", false).unwrap();
        assert!(ignored(&r, "a/node_modules", true));
        assert!(ignored(&r, "x.log", false));
    }

    #[test]
    fn case_handling() {
        let ci = IgnoreRules::with_case("*.LOG", true).unwrap();
        assert!(ignored(&ci, "x.log", false));
        assert!(ignored(&ci, ".ds_store", false));
        let cs = IgnoreRules::with_case("*.LOG", false).unwrap();
        assert!(!ignored(&cs, "x.log", false));
    }

    #[test]
    fn bad_patterns_report_their_line() {
        let err = IgnoreRules::with_case("ok\n[unclosed", false).unwrap_err();
        assert_eq!(err.line, 2);
        assert_eq!(err.pattern, "[unclosed");
    }
}
