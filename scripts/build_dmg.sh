#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
VERSION="${MACUDF_VERSION:-0.2.0}"
ARCH="$(uname -m)"

INSTALL_APPLICATIONS=0 MACUDF_VERSION="$VERSION" "$ROOT_DIR/scripts/build_app.sh"

DIST_DIR="$ROOT_DIR/dist"
STAGE_DIR="$ROOT_DIR/build/dmg_stage"
DMG_NAME="MacUDF-${VERSION}-${ARCH}.dmg"
DMG_PATH="$DIST_DIR/$DMG_NAME"
ZIP_NAME="MacUDF-${VERSION}-${ARCH}.zip"
ZIP_PATH="$DIST_DIR/$ZIP_NAME"

rm -rf "$STAGE_DIR" "$DMG_PATH" "${DMG_PATH}.sha256" "$ZIP_PATH" "${ZIP_PATH}.sha256"
mkdir -p "$STAGE_DIR" "$DIST_DIR"

ditto "$ROOT_DIR/build/MacUDF.app" "$STAGE_DIR/MacUDF.app"
ln -s /Applications "$STAGE_DIR/Applications"

cat > "$STAGE_DIR/首次打开说明.txt" <<'NOTE'
MacUDF 安装说明
================

1. 将 MacUDF.app 拖拽到旁边的 Applications（应用程序）文件夹。
2. 由于本软件为个人开源免费项目、未经过付费 Apple Developer 公证，
   从网络下载后首次打开可能会弹出“已损坏”或“无法验证开发者”。
   请在「终端」中运行下面这一行命令解除隔离标记：

   xattr -cr /Applications/MacUDF.app

3. 之后在「应用程序」中双击打开 MacUDF，顶部菜单栏会出现光盘图标。
4. 软件内置零依赖 NFSv3 引擎，无需安装其他驱动即可直接读写 CD-R / DVD-R；
   如需更原生的 FSKit 体验，可在菜单栏中点击「一键安装 macFUSE 5」。

项目主页: https://github.com/lixius/macudf
NOTE

echo "==> Creating compressed DMG: $DMG_PATH..."
hdiutil create \
    -volname "MacUDF ${VERSION}" \
    -srcfolder "$STAGE_DIR" \
    -ov \
    -format UDZO \
    "$DMG_PATH" >/dev/null

echo "==> Creating ZIP archive: $ZIP_PATH..."
ditto -c -k --sequesterRsrc --keepParent "$ROOT_DIR/build/MacUDF.app" "$ZIP_PATH"

(cd "$DIST_DIR" && shasum -a 256 "$DMG_NAME" > "${DMG_NAME}.sha256")
(cd "$DIST_DIR" && shasum -a 256 "$ZIP_NAME" > "${ZIP_NAME}.sha256")
rm -rf "$STAGE_DIR"

echo ""
echo "Artifacts ready:"
ls -lh "$DMG_PATH" "$ZIP_PATH"
cat "${DMG_PATH}.sha256" "${ZIP_PATH}.sha256"
