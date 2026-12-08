//! BetterSync's own license and those of the software built into it, as
//! every copy of the app and of `bsync` carries them: Settings → Advanced
//! shows them, `bsync licenses` prints them.

/// Who holds the copyright on BetterSync itself.
pub const COPYRIGHT: &str = "Copyright (C) 2026 The BetterSync authors";

/// The copyright, the GPL and the third-party notices
/// (`THIRD_PARTY_LICENSES.txt`, written by `scripts/third_party_licenses.py`).
pub const TEXT: &str = concat!(
    "BetterSync\n",
    "Copyright (C) 2026 The BetterSync authors\n",
    "\n",
    "BetterSync is free software: you can redistribute it and/or modify it under\n",
    "the terms of the GNU General Public License as published by the Free\n",
    "Software Foundation, either version 3 of the License, or (at your option)\n",
    "any later version. It is distributed WITHOUT ANY WARRANTY; see the license\n",
    "below. Source: https://github.com/KingProNoob2/bettersync\n",
    "\n",
    "BetterSync is an independent project. It is not the official Nextcloud\n",
    "client, and it is not affiliated with or endorsed by Nextcloud GmbH.\n",
    "Nextcloud is a trademark of Nextcloud GmbH.\n",
    "\n\n",
    include_str!("../../../LICENSE"),
    "\n\n",
    include_str!("../../../THIRD_PARTY_LICENSES.txt"),
);

#[cfg(test)]
mod tests {
    #[test]
    fn holds_all_three() {
        assert!(super::TEXT.starts_with("BetterSync\nCopyright (C) 2026"));
        assert!(super::TEXT.contains(super::COPYRIGHT));
        assert!(super::TEXT.contains("GNU GENERAL PUBLIC LICENSE"));
        assert!(super::TEXT.contains("Third-party software in BetterSync"));
    }
}
