//! Reading the official Nextcloud client's `nextcloud.cfg`, to offer its
//! accounts and folders for adoption. Passwords aren't in it (they are in
//! the OS keychain, and BetterSync logs in again anyway); selective-sync
//! lists aren't either (they are in each folder's journal, see
//! [`crate::adopt`]).
//!
//! The file is a Qt INI file. The parts read here look like this:
//!
//! ```ini
//! [Accounts]
//! 0\url=https://cloud.example.com
//! 0\dav_user=erik
//! 0\displayName=Erik
//! 0\Folders\1\localPath=/Users/erik/Nextcloud/
//! 0\Folders\1\targetPath=/
//! 0\Folders\1\paused=false
//! 0\Folders\1\journalPath=.sync_5da653c25d04.db
//! 0\Folders\1\virtualFilesMode=off
//! ```
//!
//! Where the file is: [`platform::official_config_candidates`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What the official client's config says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OfficialConfig {
    /// Its accounts, in the order of their numbers.
    pub accounts: Vec<OfficialAccount>,
}

/// One account of the official client.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OfficialAccount {
    /// Server address.
    pub url: String,
    /// User (the DAV user id, or the login name).
    pub user: Option<String>,
    /// Name shown for the account.
    pub display_name: Option<String>,
    /// Its sync folders.
    pub folders: Vec<OfficialFolder>,
}

/// One sync folder of the official client.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OfficialFolder {
    /// The local folder.
    pub local_path: PathBuf,
    /// The server folder, `/` for everything.
    pub remote_path: String,
    /// Paused in the official client.
    pub paused: bool,
    /// File name of its journal in the local folder.
    pub journal: Option<String>,
    /// Uses virtual files: most files aren't local, and adopting it
    /// downloads them.
    pub virtual_files: bool,
}

/// Read `path`.
pub fn load(path: &Path) -> std::io::Result<OfficialConfig> {
    Ok(parse(&std::fs::read_to_string(path)?))
}

/// Parse the text of a `nextcloud.cfg`. Anything it doesn't understand is
/// left out.
pub fn parse(text: &str) -> OfficialConfig {
    // account number → key below it → value
    let mut accounts: BTreeMap<u32, BTreeMap<String, String>> = BTreeMap::new();
    let mut section = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = unescape_key(name);
            continue;
        }
        if section != "Accounts" {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = unescape_key(key.trim());
        let Some((n, rest)) = key.split_once('\\') else {
            continue;
        };
        let Ok(n) = n.parse::<u32>() else { continue };
        accounts
            .entry(n)
            .or_default()
            .insert(rest.to_owned(), unescape_value(value.trim()));
    }
    OfficialConfig {
        accounts: accounts.into_values().filter_map(account).collect(),
    }
}

fn account(keys: BTreeMap<String, String>) -> Option<OfficialAccount> {
    let url = keys.get("url").filter(|u| !u.is_empty())?.clone();
    let get = |k: &str| keys.get(k).filter(|v| !v.is_empty()).cloned();
    let user = get("dav_user")
        .or_else(|| get("webflow_user"))
        .or_else(|| get("http_user"));
    // (group, folder number) → key → value
    let mut folders: BTreeMap<(String, String), BTreeMap<&str, &str>> = BTreeMap::new();
    for (k, v) in &keys {
        let mut parts = k.splitn(3, '\\');
        let (Some(group), Some(n), Some(field)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if group.starts_with("Folders") || group == "Multifolders" {
            folders
                .entry((group.to_owned(), n.to_owned()))
                .or_default()
                .insert(field, v);
        }
    }
    let folders = folders
        .into_iter()
        .filter_map(|((group, _), f)| {
            let local = f.get("localPath").filter(|p| !p.is_empty())?;
            let mode = f.get("virtualFilesMode").copied().unwrap_or("off");
            Some(OfficialFolder {
                local_path: PathBuf::from(local),
                remote_path: f
                    .get("targetPath")
                    .map_or_else(|| "/".to_owned(), |p| (*p).to_owned()),
                paused: f.get("paused").is_some_and(|p| *p == "true"),
                journal: f.get("journalPath").map(|p| (*p).to_owned()),
                virtual_files: group == "FoldersWithPlaceholders"
                    || !(mode.is_empty() || mode == "off"),
            })
        })
        .collect();
    Some(OfficialAccount {
        url,
        user,
        display_name: get("displayName"),
        folders,
    })
}

/// Qt escapes a key's unusual characters as `%XX` or `%UXXXX`.
fn unescape_key(key: &str) -> String {
    let mut out = String::new();
    let mut chars = key.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let wide = chars.peek() == Some(&'U');
        if wide {
            chars.next();
        }
        let n = if wide { 4 } else { 2 };
        let hex: String = chars.by_ref().take(n).collect();
        match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
            Some(ch) => out.push(ch),
            None => {
                out.push('%');
                out.push_str(&hex);
            }
        }
    }
    out
}

/// A Qt INI value: maybe quoted, with C-like escapes (`\\`, `\"`, `\n`,
/// `\xHHHH` for non-ASCII characters in Qt 5 files), maybe wrapped in
/// `@ByteArray(…)`.
fn unescape_value(value: &str) -> String {
    let mut out = String::new();
    let mut chars = value.chars().peekable();
    let mut quoted = false;
    // `\xHHHH` escapes are UTF-16: Qt 5 writes a character outside the
    // BMP (an emoji) as two of them, a surrogate pair.
    let mut units: Vec<u16> = Vec::new();
    while let Some(c) = chars.next() {
        if !units.is_empty() && !(c == '\\' && chars.peek() == Some(&'x')) {
            out.extend(char::decode_utf16(units.drain(..)).filter_map(Result::ok));
        }
        match c {
            '"' => quoted = !quoted,
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('0') => out.push('\0'),
                Some('x') => {
                    let mut hex = String::new();
                    while hex.len() < 4 && chars.peek().is_some_and(char::is_ascii_hexdigit) {
                        hex.extend(chars.next());
                    }
                    if let Ok(unit) = u16::from_str_radix(&hex, 16) {
                        units.push(unit);
                    }
                    continue;
                }
                Some(other) => out.push(other),
                None => {}
            },
            ';' if !quoted => break,
            _ => out.push(c),
        }
    }
    out.extend(char::decode_utf16(units).filter_map(Result::ok));
    let out = out.trim().to_owned();
    match out
        .strip_prefix("@ByteArray(")
        .and_then(|s| s.strip_suffix(')'))
    {
        Some(inner) => inner.to_owned(),
        None if out.starts_with("@Invalid(") => String::new(),
        None => out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CFG: &str = r#"[General]
clientVersion=3.14.1

[Accounts]
0\Folders\1\ignoreHiddenFiles=false
0\Folders\1\journalPath=.sync_5da653c25d04.db
0\Folders\1\localPath=/Users/erik/Nextcloud/
0\Folders\1\paused=false
0\Folders\1\targetPath=/
0\Folders\1\virtualFilesMode=off
0\FoldersWithPlaceholders\2\localPath=/Users/erik/Fotky/
0\FoldersWithPlaceholders\2\targetPath=/Photos
0\FoldersWithPlaceholders\2\paused=true
0\authType=webflow
0\dav_user=erik
0\displayName="Erik \x10c\x65rnoch"
0\url=https://cloud.example.com
0\webflow_user=erik@example.com
1\url=https://other.example.org/nc
1\webflow_user=e
1\Folders\1\localPath="C:\\Users\\e\\Nextcloud"
1\Folders\1\targetPath=/Work
version=2
"#;

    #[test]
    fn reads_accounts_and_folders() {
        let cfg = parse(CFG);
        assert_eq!(cfg.accounts.len(), 2);
        let a = &cfg.accounts[0];
        assert_eq!(a.url, "https://cloud.example.com");
        assert_eq!(a.user.as_deref(), Some("erik"));
        assert_eq!(a.display_name.as_deref(), Some("Erik Černoch"));
        assert_eq!(
            a.folders,
            vec![
                OfficialFolder {
                    local_path: "/Users/erik/Nextcloud/".into(),
                    remote_path: "/".into(),
                    paused: false,
                    journal: Some(".sync_5da653c25d04.db".into()),
                    virtual_files: false,
                },
                OfficialFolder {
                    local_path: "/Users/erik/Fotky/".into(),
                    remote_path: "/Photos".into(),
                    paused: true,
                    journal: None,
                    virtual_files: true,
                },
            ]
        );
        let b = &cfg.accounts[1];
        assert_eq!(b.user.as_deref(), Some("e"));
        assert_eq!(
            b.folders[0].local_path,
            PathBuf::from(r"C:\Users\e\Nextcloud")
        );
        assert_eq!(b.folders[0].remote_path, "/Work");
    }

    #[test]
    fn values_and_keys() {
        assert_eq!(unescape_value("@ByteArray(abc)"), "abc");
        assert_eq!(unescape_value("@Invalid()"), "");
        assert_eq!(unescape_value(r#""a;b" ; comment"#), "a;b");
        // Qt 5: a non-BMP character as a surrogate pair.
        assert_eq!(
            unescape_value(r"/Users/e/Fotky \xd83d\xde00\x2014"),
            "/Users/e/Fotky \u{1F600}\u{2014}"
        );
        assert_eq!(unescape_value(r"a\xd83d"), "a");
        assert_eq!(unescape_key("a%20b%U010Dc"), "a bčc");
        assert_eq!(parse("[Accounts]\n0\\user=x\n"), OfficialConfig::default());
    }
}
