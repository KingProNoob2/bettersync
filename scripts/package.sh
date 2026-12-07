#!/bin/sh
# Build BetterSync's installers for this platform with cargo-packager
# (`cargo install cargo-packager --locked`). See docs/RELEASING.md.
#
#   scripts/package.sh [--universal] [--formats app,dmg]
#
# --universal (macOS): one app for Apple silicon and Intel; needs
#   `rustup target add aarch64-apple-darwin x86_64-apple-darwin`.
# --formats: cargo-packager's formats (default: those in
#   apps/desktop/Cargo.toml that this platform can build).
#
# Environment:
#   CARGO_PACKAGER_SIGN_PRIVATE_KEY[_PASSWORD]  sign the update artifacts
#     (.app.tar.gz, setup .exe, .AppImage); each gets a .sig next to it.
#   APPLE_SIGNING_IDENTITY  "Developer ID Application: …" instead of ad-hoc;
#     with APPLE_CERTIFICATE[_PASSWORD] (base64 .p12) in CI, and APPLE_ID,
#     APPLE_PASSWORD, APPLE_TEAM_ID for notarization.
#   WINDOWS_SIGN_COMMAND  sign the app and the installer, with %1 for the
#     file (e.g. Azure Trusted Signing's `trusted-signing-cli … %1`). No
#     single quotes in it.
#
# Output: target/packages/ (emptied first).
set -eu
cd "$(dirname "$0")/.."

universal=no
formats=""
while [ $# -gt 0 ]; do
    case "$1" in
        --universal) universal=yes ;;
        --formats) formats="$2"; shift ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
    shift
done

case "$(uname -s)" in
    Darwin) default_formats="app,dmg" ;;
    Linux) default_formats="deb,appimage" ;;
    *) default_formats="nsis" ;;
esac
formats=${formats:-$default_formats}

# Signing settings go into the manifest for this run only.
manifest=apps/desktop/Cargo.toml
if [ -n "${APPLE_SIGNING_IDENTITY:-}${WINDOWS_SIGN_COMMAND:-}" ]; then
    cp "$manifest" "$manifest.orig"
    trap 'mv "$manifest.orig" "$manifest"' EXIT INT TERM
fi
if [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
    # The Developer ID instead of ad-hoc.
    escaped=$(printf '%s' "$APPLE_SIGNING_IDENTITY" | sed 's/[\/&|]/\\&/g')
    sed "s|^signing-identity = \"-\"|signing-identity = \"$escaped\"|" "$manifest.orig" >"$manifest"
fi
if [ -n "${WINDOWS_SIGN_COMMAND:-}" ]; then
    case "$WINDOWS_SIGN_COMMAND" in
        *"'"*) echo "WINDOWS_SIGN_COMMAND can't contain single quotes" >&2; exit 2 ;;
    esac
    printf "\n[package.metadata.packager.windows]\nsign-command = '%s'\n" \
        "$WINDOWS_SIGN_COMMAND" >>"$manifest"
fi

if [ "$universal" = yes ]; then
    for t in aarch64-apple-darwin x86_64-apple-darwin; do
        cargo build --release --locked -p bettersync-desktop --target "$t"
    done
    out=target/universal-apple-darwin/release
    mkdir -p "$out"
    lipo -create -output "$out/bettersync" \
        target/aarch64-apple-darwin/release/bettersync \
        target/x86_64-apple-darwin/release/bettersync
    rm -rf target/packages
    cargo packager -p bettersync-desktop --release \
        --target universal-apple-darwin --formats "$formats" --out-dir "$PWD/target/packages"
else
    cargo build --release --locked -p bettersync-desktop
    rm -rf target/packages
    cargo packager -p bettersync-desktop --release --formats "$formats" \
        --out-dir "$PWD/target/packages"
fi
