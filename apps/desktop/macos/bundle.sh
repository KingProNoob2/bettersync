#!/bin/sh
# Build BetterSync.app for trying the desktop app on macOS: notifications
# and LSUIElement need an app bundle. Unsigned; installers come from
# cargo-packager (scripts/package.sh).
#
#   apps/desktop/macos/bundle.sh [--release]   → target/<profile>/BetterSync.app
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
app="target/$profile/BetterSync.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS"
cp "target/$profile/bettersync" "$app/Contents/MacOS/bettersync"
sed "s/@VERSION@/$version/g" apps/desktop/macos/Info.plist > "$app/Contents/Info.plist"
echo "$app"
