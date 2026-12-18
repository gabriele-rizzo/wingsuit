#!/bin/bash
# Build Wingsuit.app for macOS: release build, Info.plist, icon, signature.
#
#   scripts/bundle-macos.sh            # -> <target>/release/Wingsuit.app
#   scripts/bundle-macos.sh --install  # ...and copy it to ~/Applications
#                                      # (a running Wingsuit is restarted)
#
# Signed ad hoc by default: macOS then ties the permissions (Accessibility,
# Screen Recording, ...) to this exact build, so a rebuilt app asks again.
# WINGSUIT_SIGN_IDENTITY="Apple Development: ..." signs with a real
# certificate instead, and the permissions survive rebuilds.
set -euo pipefail
cd "$(dirname "$0")/.."

install=0
for arg in "$@"; do
    case "$arg" in
        --install) install=1 ;;
        *) echo "usage: $0 [--install]" >&2; exit 2 ;;
    esac
done

cargo build --release -p wingsuit-app
target=$(cargo metadata --format-version 1 --no-deps | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

app="$target/release/Wingsuit.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$target/release/wingsuit-app" "$app/Contents/MacOS/Wingsuit"
cp crates/wingsuit-app/Info.plist "$app/Contents/Info.plist"
plutil -replace CFBundleShortVersionString -string "$version" "$app/Contents/Info.plist"
plutil -replace CFBundleVersion -string "$version" "$app/Contents/Info.plist"

# The icon, drawn by the app itself (no window: it writes PNGs and exits).
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
"$app/Contents/MacOS/Wingsuit" --write-iconset "$work/Wingsuit.iconset"
iconutil -c icns "$work/Wingsuit.iconset" -o "$app/Contents/Resources/Wingsuit.icns"

codesign --force --sign "${WINGSUIT_SIGN_IDENTITY:--}" --identifier dev.wingsuit.app "$app"
codesign --verify "$app"

if [[ $install == 1 ]]; then
    # A Wingsuit that's running keeps its old code: quit it now and open the
    # new one afterwards (it holds the menu-bar icon, the mic and the agent).
    running=0
    if pgrep -xq Wingsuit; then
        running=1
        osascript -e 'tell application id "dev.wingsuit.app" to quit' >/dev/null 2>&1 || true
        for _ in $(seq 1 30); do pgrep -xq Wingsuit || break; sleep 0.2; done
        pkill -x Wingsuit 2>/dev/null || true
    fi
    mkdir -p "$HOME/Applications"
    rm -rf "$HOME/Applications/Wingsuit.app"
    cp -R "$app" "$HOME/Applications/Wingsuit.app"
    app="$HOME/Applications/Wingsuit.app"
    if [[ $running == 1 ]]; then
        open "$app"
        echo "restarted Wingsuit"
    fi
fi
echo "$app"
