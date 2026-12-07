#!/usr/bin/env python3
"""Write the latest.json that BetterSync's updater reads (see
apps/desktop/src/update.rs and docs/RELEASING.md).

    scripts/latest_json.py DIR --version 0.1.0 --base-url URL [--notes TEXT]

DIR holds a release's files with their update signatures (.sig, made by
cargo-packager when CARGO_PACKAGER_SIGN_PRIVATE_KEY is set). URL is where the
release's files are downloaded from, e.g.
https://github.com/OWNER/REPO/releases/download/v0.1.0. Prints the JSON.
"""

import argparse
import datetime
import json
import pathlib
import sys

# (file name ending, updater format, platforms it serves). The macOS app is
# universal, so it serves both architectures.
UPDATES = [
    (".app.tar.gz", "app", ["macos-aarch64", "macos-x86_64"]),
    ("-setup.exe", "nsis", ["windows-x86_64"]),
    ("_x86_64.AppImage", "appimage", ["linux-x86_64"]),
]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("dir", type=pathlib.Path)
    ap.add_argument("--version", required=True)
    ap.add_argument("--base-url", required=True)
    ap.add_argument("--notes", default="")
    args = ap.parse_args()

    platforms = {}
    for ending, fmt, names in UPDATES:
        found = sorted(p for p in args.dir.iterdir() if p.name.endswith(ending))
        if not found:
            print(f"no *{ending} update: skipped", file=sys.stderr)
            continue
        if len(found) > 1:
            print(f"more than one *{ending}: {[p.name for p in found]}", file=sys.stderr)
            return 1
        update = found[0]
        sig = update.with_name(update.name + ".sig")
        if not sig.is_file():
            print(f"{update.name} has no signature ({sig.name})", file=sys.stderr)
            return 1
        entry = {
            "url": f"{args.base_url.rstrip('/')}/{update.name}",
            "signature": sig.read_text().strip(),
            "format": fmt,
        }
        for name in names:
            platforms[name] = entry

    if not platforms:
        print("no update files found", file=sys.stderr)
        return 1
    now = datetime.datetime.now(datetime.timezone.utc).replace(microsecond=0)
    json.dump(
        {
            "version": args.version,
            "notes": args.notes,
            "pub_date": now.isoformat().replace("+00:00", "Z"),
            "platforms": platforms,
        },
        sys.stdout,
        indent=2,
    )
    print()
    return 0


if __name__ == "__main__":
    sys.exit(main())
