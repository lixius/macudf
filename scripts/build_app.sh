#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
export PATH="$HOME/.cargo/bin:$PATH"
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-15.0}"

VERSION="${MACUDF_VERSION:-0.4.2}"
BUILD_NUMBER="${MACUDF_BUILD_NUMBER:-10}"
BUNDLE_ID="${MACUDF_BUNDLE_ID:-io.github.lixius.MacUDF}"

echo "==> [1/4] Building Rust engine (macudf release, deployment target ${MACOSX_DEPLOYMENT_TARGET})..."
(cd "$ROOT_DIR" && cargo build --release --workspace)

echo "==> [2/4] Building SwiftUI menu bar app (MacUDFApp release)..."
(cd "$ROOT_DIR/app/MacUDFApp" && swift build -c release)

APP_DIR="$ROOT_DIR/build/MacUDF.app"
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp "$ROOT_DIR/app/MacUDFApp/.build/release/MacUDFApp" "$APP_DIR/Contents/MacOS/MacUDFApp"
cp "$ROOT_DIR/target/release/macudf" "$APP_DIR/Contents/MacOS/macudf"

if [ -f "$ROOT_DIR/assets/AppIcon.icns" ]; then
    cp "$ROOT_DIR/assets/AppIcon.icns" "$APP_DIR/Contents/Resources/AppIcon.icns"
fi

cat > "$APP_DIR/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>zh_CN</string>
    <key>CFBundleDisplayName</key>
    <string>MacUDF</string>
    <key>CFBundleExecutable</key>
    <string>MacUDFApp</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>${BUNDLE_ID}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>MacUDF</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${BUILD_NUMBER}</string>
    <key>LSMinimumSystemVersion</key>
    <string>${MACOSX_DEPLOYMENT_TARGET}</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSHumanReadableCopyright</key>
    <string>Copyright © 2026 lixius. MIT License.</string>
    <key>NSRemovableVolumesUsageDescription</key>
    <string>MacUDF 需要访问外置光驱与可移动卷以挂载并读写 UDF 2.01 光盘。</string>
</dict>
</plist>
PLIST

echo "==> [3/4] Ad-hoc signing $APP_DIR..."
codesign --force --deep --sign - "$APP_DIR"

if [ "${INSTALL_APPLICATIONS:-1}" = "1" ]; then
    echo "==> [4/4] Installing to /Applications/MacUDF.app..."
    rm -rf "/Applications/MacUDF.app"
    ditto "$APP_DIR" "/Applications/MacUDF.app"
    /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "/Applications/MacUDF.app" >/dev/null 2>&1 || true
else
    echo "==> [4/4] Skipping /Applications install (INSTALL_APPLICATIONS=0)"
fi

echo ""
echo "Build complete: $APP_DIR"
if [ "${INSTALL_APPLICATIONS:-1}" = "1" ]; then
    echo "Installed to:   /Applications/MacUDF.app"
    echo "Run with:       open \"/Applications/MacUDF.app\""
fi
