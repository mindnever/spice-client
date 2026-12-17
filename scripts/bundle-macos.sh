#!/bin/bash
# Builds "SPICE Viewer.app" in target/bundle/.
#
#   scripts/bundle-macos.sh              release build for this Mac's architecture
#   scripts/bundle-macos.sh --universal  arm64 + x86_64 in one binary
#                                        (rustup target add aarch64-apple-darwin x86_64-apple-darwin)
#
# Env: BUNDLE_ID (default com.slopware.spice-viewer), SIGN_IDENTITY (default "-", ad-hoc signing).
set -euo pipefail

cd "$(dirname "$0")/.."
ROOT=$(pwd)

APP_NAME="SPICE Viewer"
BIN=spice-viewer
BUNDLE_ID=${BUNDLE_ID:-com.slopware.spice-viewer}
SIGN_IDENTITY=${SIGN_IDENTITY:--}
VERSION=$(cargo metadata --no-deps --format-version 1 |
    python3 -c 'import json,sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"]=="spice-viewer"))')
MIN_MACOS=11.0

universal=0
for arg in "$@"; do
    case $arg in
        --universal) universal=1 ;;
        -h | --help) sed -n '2,9p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown argument: $arg" >&2; exit 2 ;;
    esac
done

export MACOSX_DEPLOYMENT_TARGET=$MIN_MACOS
OUT=$ROOT/target/bundle
WORK=$OUT/work
mkdir -p "$WORK"

if [ $universal = 1 ]; then
    # Cross targets live in rustup toolchains; a Homebrew cargo earlier in PATH has none.
    CARGO=(cargo)
    if command -v rustup >/dev/null; then
        CARGO=("$(rustup which cargo)")
        export RUSTC=$(rustup which rustc)
    fi
    for t in aarch64-apple-darwin x86_64-apple-darwin; do
        "${CARGO[@]}" build --release -p spice-viewer --target $t
    done
    lipo -create -output "$WORK/$BIN" \
        target/aarch64-apple-darwin/release/$BIN target/x86_64-apple-darwin/release/$BIN
else
    cargo build --release -p spice-viewer
    cp target/release/$BIN "$WORK/$BIN"
fi

# Icon: draw it once, then cut the iconset sizes from it.
ICON_PNG=$WORK/AppIcon.png
if [ ! -f "$ICON_PNG" ] || [ scripts/make-icon.swift -nt "$ICON_PNG" ]; then
    swift scripts/make-icon.swift "$ICON_PNG"
fi
ICONSET=$WORK/AppIcon.iconset
rm -rf "$ICONSET"; mkdir "$ICONSET"
for s in 16 32 128 256 512; do
    sips -z $s $s "$ICON_PNG" --out "$ICONSET/icon_${s}x${s}.png" >/dev/null
    sips -z $((s * 2)) $((s * 2)) "$ICON_PNG" --out "$ICONSET/icon_${s}x${s}@2x.png" >/dev/null
done

APP=$OUT/$APP_NAME.app
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
# Named like the app: winit titles the app menu items (About, Hide, Quit) after the executable.
cp "$WORK/$BIN" "$APP/Contents/MacOS/$APP_NAME"
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/AppIcon.icns"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>$APP_NAME</string>
    <key>CFBundleDisplayName</key><string>$APP_NAME</string>
    <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
    <key>CFBundleExecutable</key><string>$APP_NAME</string>
    <key>CFBundleIconFile</key><string>AppIcon</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleVersion</key><string>$VERSION</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>LSMinimumSystemVersion</key><string>$MIN_MACOS</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.utilities</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
</dict>
</plist>
PLIST
plutil -lint "$APP/Contents/Info.plist" >/dev/null

codesign --force --sign "$SIGN_IDENTITY" --identifier "$BUNDLE_ID" "$APP"
codesign --verify --strict "$APP"

echo "$APP ($(lipo -archs "$APP/Contents/MacOS/$APP_NAME"), $VERSION)"
