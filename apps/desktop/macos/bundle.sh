#!/bin/sh
# Build BetterSync.app for trying the desktop app on macOS: notifications
# and LSUIElement need an app bundle. Unsigned; installers come from
# cargo-packager (scripts/package.sh).
#
#   apps/desktop/macos/bundle.sh [--release]   → <Cargo's build folder>/<profile>/BetterSync.app
set -eu
cd "$(dirname "$0")/../../.."
profile=debug
if [ "${1:-}" = "--release" ]; then
	profile=release
	cargo build -p bettersync-desktop --release
else
	cargo build -p bettersync-desktop
fi
version=$(sed -n 's/^version = "\(.*\)"/\1/p' apps/desktop/Cargo.toml | head -1)
[ -n "$version" ] || version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)
# Cargo's build folder: ./target unless Cargo is set up to build elsewhere
# (build.target-dir, CARGO_TARGET_DIR). Backslashes become slashes (Windows).
target=$(cargo metadata --format-version 1 --no-deps |
    sed -e 's/.*"target_directory":"\([^"]*\)".*/\1/' -e 's/\\\\/\//g')
[ -n "$target" ] || { echo "couldn't find Cargo's build folder" >&2; exit 1; }
app="$target/$profile/BetterSync.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$target/$profile/bettersync" "$app/Contents/MacOS/bettersync"
cp apps/desktop/icons/icon.icns "$app/Contents/Resources/icon.icns"
sed "s/@VERSION@/$version/g" apps/desktop/macos/Info.plist > "$app/Contents/Info.plist"
echo "$app"
