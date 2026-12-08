#!/bin/sh
# Build BetterSync from this checkout: the desktop app and `bsync`.
#
#   scripts/build.sh             release build (optimized; a few minutes from scratch)
#   scripts/build.sh --debug     debug build (faster to build, slower to run)
#   scripts/build.sh --install   also put the app in /Applications (macOS) and
#                                `bsync` in ~/.cargo/bin
#
# The files land in Cargo's build folder (./target, or wherever
# build.target-dir in ~/.cargo/config.toml or CARGO_TARGET_DIR points):
#   macOS:  <build folder>/<profile>/BetterSync.app and .../bsync
#   others: <build folder>/<profile>/bettersync and .../bsync
#
# This is a plain build: unsigned, no installer, no self-updates. For the
# installers (DMG, setup.exe, AppImage), see scripts/package.sh.
set -eu
cd "$(dirname "$0")/.."

profile=release
install=no
for arg in "$@"; do
    case "$arg" in
        --debug) profile=debug ;;
        --install) install=yes ;;
        -h | --help)
            sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *) echo "unknown argument: $arg (see --help)" >&2; exit 2 ;;
    esac
done

command -v cargo >/dev/null 2>&1 || {
    echo "cargo isn't installed: get Rust from https://rustup.rs" >&2
    exit 1
}

# Cargo's build folder. Backslashes become slashes (Windows).
target=$(cargo metadata --format-version 1 --no-deps |
    sed -e 's/.*"target_directory":"\([^"]*\)".*/\1/' -e 's/\\\\/\//g')
[ -n "$target" ] || { echo "couldn't find Cargo's build folder" >&2; exit 1; }
# A build folder on a drive that isn't connected: say so, rather than let
# Cargo fail to create /Volumes/....
case "$target" in
    /Volumes/*/*)
        volume=$(printf '%s' "$target" | cut -d/ -f1-3)
        [ -d "$volume" ] || {
            echo "the build folder is on $volume, which isn't connected: connect it," >&2
            echo "or build elsewhere with CARGO_TARGET_DIR=... $0" >&2
            exit 1
        }
        ;;
esac

flag=""
[ "$profile" = release ] && flag="--release"
echo "Building BetterSync ($profile) into $target/$profile …"
cargo build $flag --locked -p bsync -p bettersync-desktop

out="$target/$profile"
if [ "$(uname -s)" = Darwin ]; then
    # Wrap the binary into an app bundle (notifications and the menu bar
    # icon without a Dock icon need one).
    if [ "$profile" = release ]; then
        app=$(apps/desktop/macos/bundle.sh --release | tail -n 1)
    else
        app=$(apps/desktop/macos/bundle.sh | tail -n 1)
    fi
else
    app="$out/bettersync"
fi

if [ "$install" = yes ]; then
    if [ "$(uname -s)" = Darwin ]; then
        if pgrep -xq bettersync; then
            echo "BetterSync is running: quit it from its menu, then run this again." >&2
            exit 1
        fi
        rm -rf /Applications/BetterSync.app
        cp -R "$app" /Applications/BetterSync.app
        app=/Applications/BetterSync.app
    fi
    mkdir -p "$HOME/.cargo/bin"
    cp "$out/bsync" "$HOME/.cargo/bin/bsync"
    bsync_at="$HOME/.cargo/bin/bsync"
else
    bsync_at="$out/bsync"
fi

echo
echo "Done."
echo "  App:   $app"
echo "  bsync: $bsync_at"
if [ "$(uname -s)" = Darwin ]; then
    echo
    echo "Start the app with:  open \"$app\""
fi
