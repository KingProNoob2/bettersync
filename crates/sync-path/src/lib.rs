//! [`SyncPath`]: a path inside a sync folder, as the journal and the engine
//! see it.
//!
//! - Relative to the sync root, `/`-separated, no leading or trailing `/`.
//!   The root itself is the empty path.
//! - Unicode NFC. macOS apps often write names in NFD; the same name in
//!   either form is one `SyncPath`, so it is not mistaken for a new file.
//! - Validated: no empty, `.` or `..` segments, no NUL, no `/` inside a
//!   name, no other control characters that no OS accepts in a file name.
//! - Ordered byte-wise (UTF-8), the same order SQLite's `BINARY` collation
//!   uses, so in-memory and journal orderings agree. In this order a
//!   directory sorts directly before its contents only for names that don't
//!   start with characters below `/` (`!`, `"`, …); use
//!   [`SyncPath::is_ancestor_of`] instead of relying on adjacency.
//!
//! Whether a name is *allowed on a given OS* (Windows reserved names, …) is a
//! separate question: see [`portable_name_problem`].

use std::ffi::OsStr;
use std::fmt;
use std::path::{Component, Path, PathBuf};

use unicode_normalization::{IsNormalized, UnicodeNormalization, is_nfc_quick};

/// Why a string or local path is not a valid [`SyncPath`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    /// An empty segment (`a//b`), or a leading/trailing `/` where not allowed.
    #[error("empty path segment in {0:?}")]
    EmptySegment(String),
    /// A `.` or `..` segment.
    #[error("relative segment ({0:?}) in path")]
    DotSegment(String),
    /// A NUL or other control character in a name.
    #[error("control character in {0:?}")]
    ControlChar(String),
    /// A local name that is not valid Unicode (possible on Linux).
    #[error("name is not valid Unicode: {0}")]
    NotUnicode(String),
    /// A local path that is not inside the sync root.
    #[error("{0} is not inside the sync root")]
    OutsideRoot(String),
    /// A single name that contains `/`.
    #[error("name contains '/': {0:?}")]
    Slash(String),
}

/// A normalized, validated path relative to a sync root. See the crate docs.
#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SyncPath(String);

impl SyncPath {
    /// The sync root.
    pub fn root() -> Self {
        Self(String::new())
    }

    /// Parse a `/`-separated relative path. Leading and trailing `/` are
    /// accepted and dropped (`"/a/b/"` is `a/b`); everything else must be
    /// valid. The result is NFC.
    pub fn new(s: &str) -> Result<Self, PathError> {
        if s.starts_with("//") || s.ends_with("//") {
            return Err(PathError::EmptySegment(s.to_owned()));
        }
        let trimmed = s.strip_prefix('/').unwrap_or(s);
        let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
        if trimmed.is_empty() {
            return Ok(Self::root());
        }
        for seg in trimmed.split('/') {
            check_name(seg).map_err(|e| match e {
                PathError::EmptySegment(_) => PathError::EmptySegment(s.to_owned()),
                other => other,
            })?;
        }
        Ok(Self(nfc(trimmed)))
    }

    /// The path of `local` relative to `root`. Both must use the same form
    /// (both absolute or both relative); `local` must be inside `root`.
    pub fn from_local(root: &Path, local: &Path) -> Result<Self, PathError> {
        let rel = local
            .strip_prefix(root)
            .map_err(|_| PathError::OutsideRoot(local.display().to_string()))?;
        let mut out = Self::root();
        for c in rel.components() {
            match c {
                Component::Normal(name) => out = out.join_os(name)?,
                Component::CurDir => {}
                _ => return Err(PathError::OutsideRoot(local.display().to_string())),
            }
        }
        Ok(out)
    }

    /// `self/name`, where `name` is one segment (no `/`).
    pub fn join(&self, name: &str) -> Result<Self, PathError> {
        check_name(name)?;
        let name = nfc(name);
        Ok(if self.0.is_empty() {
            Self(name)
        } else {
            Self(format!("{}/{name}", self.0))
        })
    }

    /// Like [`join`](Self::join), for a name read from the local file system.
    pub fn join_os(&self, name: &OsStr) -> Result<Self, PathError> {
        let name = name
            .to_str()
            .ok_or_else(|| PathError::NotUnicode(name.to_string_lossy().into_owned()))?;
        self.join(name)
    }

    /// The path as a string (`""` for the root).
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this is the sync root.
    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    /// The last segment (`""` for the root).
    pub fn name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or("")
    }

    /// The parent directory; `None` for the root.
    pub fn parent(&self) -> Option<Self> {
        if self.0.is_empty() {
            return None;
        }
        Some(match self.0.rfind('/') {
            Some(i) => Self(self.0[..i].to_owned()),
            None => Self::root(),
        })
    }

    /// The segments, root first.
    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/').filter(|s| !s.is_empty())
    }

    /// Number of segments (0 for the root).
    pub fn depth(&self) -> usize {
        self.segments().count()
    }

    /// Whether `other` is strictly inside `self`.
    pub fn is_ancestor_of(&self, other: &SyncPath) -> bool {
        if self.0.is_empty() {
            return !other.0.is_empty();
        }
        other.0.len() > self.0.len()
            && other.0.starts_with(&self.0)
            && other.0.as_bytes()[self.0.len()] == b'/'
    }

    /// `self` with the prefix `from` replaced by `to` (for moves of a
    /// directory). `None` if `self` is not `from` or inside it.
    pub fn rebase(&self, from: &SyncPath, to: &SyncPath) -> Option<SyncPath> {
        if self == from {
            return Some(to.clone());
        }
        if !from.is_ancestor_of(self) {
            return None;
        }
        let rest = if from.0.is_empty() {
            &self.0[..]
        } else {
            &self.0[from.0.len() + 1..]
        };
        Some(if to.0.is_empty() {
            Self(rest.to_owned())
        } else {
            Self(format!("{}/{rest}", to.0))
        })
    }

    /// Key for detecting names that clash on case-insensitive file systems
    /// (APFS default, NTFS): two paths clash if their keys are equal.
    pub fn case_key(&self) -> String {
        case_fold(&self.0)
    }

    /// The local path under `root`, using these exact (NFC) names. When the
    /// name on disk differs (an NFD name on Linux, where file systems don't
    /// normalize), use the name recorded by the scanner instead.
    pub fn to_local(&self, root: &Path) -> PathBuf {
        let mut p = root.to_path_buf();
        p.extend(self.segments());
        p
    }

    /// Build a path from parts that are already known to be valid NFC
    /// (for example read back from the journal). Debug builds check.
    pub fn from_trusted(s: String) -> Self {
        debug_assert!(
            Self::new(&s).is_ok_and(|p| p.0 == s),
            "untrusted SyncPath {s:?}"
        );
        Self(s)
    }
}

impl fmt::Debug for SyncPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.0)
    }
}

impl fmt::Display for SyncPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "/{}", self.0)
    }
}

impl AsRef<str> for SyncPath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl TryFrom<&str> for SyncPath {
    type Error = PathError;
    fn try_from(s: &str) -> Result<Self, PathError> {
        Self::new(s)
    }
}

fn nfc(s: &str) -> String {
    if is_nfc_quick(s.chars()) == IsNormalized::Yes {
        s.to_owned()
    } else {
        s.nfc().collect()
    }
}

/// Whether `name` (one segment, any normalization) is already NFC.
pub fn is_nfc(name: &str) -> bool {
    match is_nfc_quick(name.chars()) {
        IsNormalized::Yes => true,
        IsNormalized::No => false,
        IsNormalized::Maybe => name.nfc().eq(name.chars()),
    }
}

/// Whether a local file name, as read from disk, differs from its NFC form.
/// The scanner keeps such names so it can find the file again on file
/// systems that don't normalize (ext4, NTFS).
pub fn needs_local_name(name: &OsStr) -> bool {
    name.to_str().is_some_and(|s| !is_nfc(s))
}

fn check_name(name: &str) -> Result<(), PathError> {
    if name.is_empty() {
        return Err(PathError::EmptySegment(name.to_owned()));
    }
    if name == "." || name == ".." {
        return Err(PathError::DotSegment(name.to_owned()));
    }
    if name.contains('/') {
        return Err(PathError::Slash(name.to_owned()));
    }
    // NUL is invalid everywhere; other C0 controls are rejected by Windows
    // and by the Nextcloud server, and only cause trouble elsewhere.
    if name.chars().any(|c| (c as u32) < 0x20 || c == '\u{7f}') {
        return Err(PathError::ControlChar(name.to_owned()));
    }
    Ok(())
}

/// A name in a form that equals the folded form of every name it clashes
/// with on a case-insensitive file system. Lowercasing alone isn't quite
/// that: a final sigma (`ς`) lowercases apart from `σ`, but they're the same
/// letter to APFS and NTFS.
pub fn case_fold(name: &str) -> String {
    name.to_lowercase().replace('ς', "σ")
}

/// The longest name this computer's file systems take: 255 UTF-16 units on
/// macOS (APFS, HFS+) and Windows (NTFS), 255 bytes of UTF-8 on Linux and
/// the others (ext4, Btrfs, ...).
pub const MAX_NAME: usize = 255;

/// Whether names are measured in UTF-16 units here, not bytes.
const NAME_IN_UTF16: bool = cfg!(any(windows, target_os = "macos"));

/// Whether `name` is longer than local file systems allow ([`MAX_NAME`]).
pub fn name_too_long(name: &str) -> bool {
    if NAME_IN_UTF16 {
        name.encode_utf16().count() > MAX_NAME
    } else {
        name.len() > MAX_NAME
    }
}

/// Why a name can't be created on Windows (and, to keep folders portable,
/// is flagged on every OS when the engine is asked to), or here at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameProblem {
    /// One of `< > : " \ | ? *`.
    ReservedChar(char),
    /// `CON`, `PRN`, `AUX`, `NUL`, `COM0`–`COM9`, `LPT0`–`LPT9`, with or
    /// without an extension.
    ReservedName,
    /// Ends in a dot or a space, which Windows silently strips.
    TrailingDotOrSpace,
    /// Longer than this computer's file system allows ([`MAX_NAME`]).
    TooLong,
    /// A name the server refuses ([`ServerNames`]).
    ServerName,
    /// Contains a character the server refuses.
    ServerChar(char),
    /// Ends in an extension the server refuses.
    ServerExtension,
}

impl fmt::Display for NameProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReservedChar(c) => write!(f, "contains {c:?}, which Windows doesn't allow"),
            Self::ReservedName => f.write_str("is a name Windows reserves for devices"),
            Self::TrailingDotOrSpace => {
                f.write_str("ends in a dot or space, which Windows doesn't allow")
            }
            Self::ServerName => f.write_str("is a name the server doesn't allow"),
            Self::ServerChar(c) => write!(f, "contains {c:?}, which the server doesn't allow"),
            Self::ServerExtension => f.write_str("has an extension the server doesn't allow"),
            Self::TooLong => write!(
                f,
                "is longer than this computer's file system allows ({MAX_NAME} {})",
                if NAME_IN_UTF16 { "characters" } else { "bytes" }
            ),
        }
    }
}

/// The names a Nextcloud server refuses, from its capabilities
/// (`files.forbidden_filename*`, Nextcloud 30 and newer). Compared without
/// regard to case, as the server does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerNames {
    names: Vec<String>,
    basenames: Vec<String>,
    chars: Vec<char>,
    extensions: Vec<String>,
}

impl ServerNames {
    /// From the capability lists. `chars` holds one character per entry.
    pub fn new(
        names: &[String],
        basenames: &[String],
        chars: &[String],
        extensions: &[String],
    ) -> Self {
        let lower = |v: &[String]| -> Vec<String> {
            v.iter()
                .filter(|s| !s.is_empty())
                .map(|s| s.to_lowercase())
                .collect()
        };
        Self {
            names: lower(names),
            basenames: lower(basenames),
            chars: chars.iter().filter_map(|s| s.chars().next()).collect(),
            extensions: lower(extensions),
        }
    }

    /// Whether there are no rules.
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
            && self.basenames.is_empty()
            && self.chars.is_empty()
            && self.extensions.is_empty()
    }

    /// Why the server would refuse `name`, if it would.
    pub fn problem(&self, name: &str) -> Option<NameProblem> {
        if let Some(c) = name.chars().find(|c| self.chars.contains(c)) {
            return Some(NameProblem::ServerChar(c));
        }
        let lower = name.to_lowercase();
        if self.names.contains(&lower) {
            return Some(NameProblem::ServerName);
        }
        // The server's basename: up to the first dot that isn't the first
        // character.
        let base = match lower.char_indices().skip(1).find(|&(_, c)| c == '.') {
            Some((i, _)) => &lower[..i],
            None => lower.as_str(),
        };
        if self.basenames.iter().any(|b| b == base) {
            return Some(NameProblem::ServerName);
        }
        if self.extensions.iter().any(|e| lower.ends_with(e.as_str())) {
            return Some(NameProblem::ServerExtension);
        }
        None
    }
}

/// Check one name against Windows' rules.
pub fn portable_name_problem(name: &str) -> Option<NameProblem> {
    if let Some(c) = name.chars().find(|c| r#"<>:"\|?*"#.contains(*c)) {
        return Some(NameProblem::ReservedChar(c));
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Some(NameProblem::TrailingDotOrSpace);
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    // COM and LPT take a digit, or a superscript ¹ ² ³ (Windows counts
    // those as digits too).
    let device_number = |rest: &str| {
        let mut c = rest.chars();
        matches!(
            (c.next(), c.next()),
            (Some('0'..='9' | '¹' | '²' | '³'), None)
        )
    };
    let reserved = matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
        .is_some_and(device_number);
    reserved.then_some(NameProblem::ReservedName)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> SyncPath {
        SyncPath::new(s).unwrap()
    }

    #[test]
    fn parses_and_trims() {
        assert_eq!(p("").as_str(), "");
        assert_eq!(p("/").as_str(), "");
        assert_eq!(p("/a/b/").as_str(), "a/b");
        assert!(p("").is_root());
        assert_eq!(p("a/b/c.txt").name(), "c.txt");
        assert_eq!(p("a/b/c.txt").depth(), 3);
        assert_eq!(p("a/b/c.txt").to_string(), "/a/b/c.txt");
    }

    #[test]
    fn rejects_invalid() {
        assert!(matches!(
            SyncPath::new("a//b"),
            Err(PathError::EmptySegment(_))
        ));
        assert!(matches!(
            SyncPath::new("//"),
            Err(PathError::EmptySegment(_))
        ));
        assert!(matches!(
            SyncPath::new("a/../b"),
            Err(PathError::DotSegment(_))
        ));
        assert!(matches!(
            SyncPath::new("./a"),
            Err(PathError::DotSegment(_))
        ));
        assert!(matches!(
            SyncPath::new("a\0b"),
            Err(PathError::ControlChar(_))
        ));
        assert!(matches!(
            SyncPath::new("a\nb"),
            Err(PathError::ControlChar(_))
        ));
        assert!(matches!(p("a").join("b/c"), Err(PathError::Slash(_))));
        // Dots inside names are fine.
        assert_eq!(p("...hidden/..x").as_str(), "...hidden/..x");
    }

    #[test]
    fn normalizes_to_nfc() {
        let nfd = "Z\u{030c}lut\u{030c}ouc\u{030c}ky\u{0301} ku\u{030a}n\u{030c}.txt";
        let nfc_ = "Žluťoučký kůň.txt";
        assert_ne!(nfd, nfc_);
        assert_eq!(p(nfd), p(nfc_));
        assert_eq!(p(nfd).as_str(), nfc_);
        assert!(needs_local_name(OsStr::new(nfd)));
        assert!(!needs_local_name(OsStr::new(nfc_)));
        assert_eq!(p("dir").join(nfd).unwrap().as_str(), format!("dir/{nfc_}"));
    }

    #[test]
    fn parents_and_ancestors() {
        assert_eq!(p("a/b/c").parent(), Some(p("a/b")));
        assert_eq!(p("a").parent(), Some(SyncPath::root()));
        assert_eq!(SyncPath::root().parent(), None);
        assert!(p("a").is_ancestor_of(&p("a/b")));
        assert!(!p("a").is_ancestor_of(&p("ab")));
        assert!(!p("a").is_ancestor_of(&p("a")));
        assert!(SyncPath::root().is_ancestor_of(&p("a")));
        assert!(!SyncPath::root().is_ancestor_of(&SyncPath::root()));
    }

    #[test]
    fn rebasing() {
        assert_eq!(p("a/b/c").rebase(&p("a/b"), &p("x")), Some(p("x/c")));
        assert_eq!(p("a/b").rebase(&p("a/b"), &p("x/y")), Some(p("x/y")));
        assert_eq!(p("a/bc").rebase(&p("a/b"), &p("x")), None);
        assert_eq!(
            p("a/b").rebase(&SyncPath::root(), &p("r")),
            Some(p("r/a/b"))
        );
        assert_eq!(p("r/a").rebase(&p("r"), &SyncPath::root()), Some(p("a")));
    }

    #[test]
    fn local_round_trip() {
        let root = Path::new("/sync/root");
        let sp = p("Docs/Ünï cödé.txt");
        let local = sp.to_local(root);
        assert_eq!(local, Path::new("/sync/root/Docs/Ünï cödé.txt"));
        assert_eq!(SyncPath::from_local(root, &local).unwrap(), sp);
        assert_eq!(SyncPath::from_local(root, root).unwrap(), SyncPath::root());
        assert!(SyncPath::from_local(root, Path::new("/elsewhere/x")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_local_names() {
        use std::os::unix::ffi::OsStrExt;
        let bad = OsStr::from_bytes(b"caf\xe9.txt");
        assert!(matches!(
            SyncPath::root().join_os(bad),
            Err(PathError::NotUnicode(_))
        ));
    }

    #[test]
    fn byte_order_matches_sqlite_binary() {
        let mut v = [p("a/b"), p("a"), p("a b"), p("a-b"), p("B"), p("a/a")];
        v.sort();
        let s: Vec<_> = v.iter().map(SyncPath::as_str).collect();
        assert_eq!(s, ["B", "a", "a b", "a-b", "a/a", "a/b"]);
    }

    #[test]
    fn case_keys() {
        assert_eq!(
            p("Docs/README.md").case_key(),
            p("docs/readme.md").case_key()
        );
        assert_ne!(p("a").case_key(), p("b").case_key());
        // Final and medial sigma are one letter to case-insensitive disks.
        assert_eq!(p("ΟΔΟΣ").case_key(), p("οδοσ").case_key());
        assert_eq!(p("οδος").case_key(), p("ΟΔΟΣ").case_key());
    }

    #[test]
    fn server_name_rules() {
        let v = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        // What Nextcloud 35 sends by default, and a stricter admin's lists.
        let rules = ServerNames::new(
            &v(&[".htaccess"]),
            &v(&["con", "desktop"]),
            &v(&["\\", "/", "\n", ":"]),
            &v(&[".filepart", ".part"]),
        );
        assert_eq!(rules.problem(".HTACCESS"), Some(NameProblem::ServerName));
        assert_eq!(rules.problem("Desktop.ini"), Some(NameProblem::ServerName));
        assert_eq!(rules.problem("con"), Some(NameProblem::ServerName));
        assert_eq!(rules.problem(".con"), None);
        assert_eq!(rules.problem("a:b"), Some(NameProblem::ServerChar(':')));
        assert_eq!(
            rules.problem("back\\slash"),
            Some(NameProblem::ServerChar('\\'))
        );
        assert_eq!(
            rules.problem("video.mp4.PART"),
            Some(NameProblem::ServerExtension)
        );
        assert_eq!(rules.problem("part"), None);
        assert_eq!(rules.problem("desktops.txt"), None);
        assert_eq!(rules.problem("normal.txt"), None);
        assert!(ServerNames::default().is_empty());
        assert_eq!(ServerNames::default().problem(".htaccess"), None);
    }

    #[test]
    fn name_lengths() {
        assert!(!name_too_long(&"a".repeat(255)));
        assert!(name_too_long(&"a".repeat(256)));
        // 100 characters, 300 bytes: fine on the server, too long on
        // Linux (bytes), fine on macOS and Windows (UTF-16 units).
        assert_eq!(name_too_long(&"字".repeat(100)), !NAME_IN_UTF16);
        assert_eq!(name_too_long(&"字".repeat(255)), !NAME_IN_UTF16);
        // Outside the BMP each is two UTF-16 units (and four bytes): 128
        // are too long everywhere, 127 fit macOS and Windows.
        assert!(name_too_long(&"😀".repeat(128)));
        assert_eq!(name_too_long(&"😀".repeat(127)), !NAME_IN_UTF16);
    }

    #[test]
    fn windows_name_rules() {
        assert_eq!(
            portable_name_problem("a:b"),
            Some(NameProblem::ReservedChar(':'))
        );
        assert_eq!(
            portable_name_problem("what?"),
            Some(NameProblem::ReservedChar('?'))
        );
        assert_eq!(
            portable_name_problem("CON"),
            Some(NameProblem::ReservedName)
        );
        assert_eq!(
            portable_name_problem("con.txt"),
            Some(NameProblem::ReservedName)
        );
        assert_eq!(
            portable_name_problem("Com1.tar.gz"),
            Some(NameProblem::ReservedName)
        );
        assert_eq!(
            portable_name_problem("lpt9"),
            Some(NameProblem::ReservedName)
        );
        assert_eq!(
            portable_name_problem("name."),
            Some(NameProblem::TrailingDotOrSpace)
        );
        assert_eq!(
            portable_name_problem("name "),
            Some(NameProblem::TrailingDotOrSpace)
        );
        assert_eq!(portable_name_problem("console.log"), None);
        assert_eq!(portable_name_problem("COM10"), None);
        for name in ["COM¹", "lpt².txt", "Com³", "CONIN$", "conout$.log"] {
            assert_eq!(
                portable_name_problem(name),
                Some(NameProblem::ReservedName),
                "{name}"
            );
        }
        assert_eq!(portable_name_problem("COM⁴"), None);
        assert_eq!(portable_name_problem("CONIN"), None);
        assert_eq!(portable_name_problem("normal file (1).txt"), None);
    }
}
