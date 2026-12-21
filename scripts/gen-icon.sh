#!/usr/bin/env bash
# 从带透明通道的浪纹 H 原稿导出 Dock、应用包和网页图标。
set -euo pipefail
cd "$(dirname "$0")/.."

OUT="src-tauri/icons"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

if ! command -v magick >/dev/null 2>&1; then
  echo "需要 ImageMagick，可用 brew install imagemagick 安装" >&2
  exit 1
fi

# 1254px 原稿中主体的边界为 1030×1029+102+122，按 macOS 网格居中为 824px。
# 保留半透明抗锯齿边缘，去除透明边距内极低透明度的噪点。
magick "$OUT/source.png" -crop 1080x1080+77+96 +repage \
  -channel A -level 4%,100% +channel -resize 864x864 \
  -gravity center -background none -extent 1024x1024 -strip PNG32:"$WORK/master.png"
pnpm tauri icon "$WORK/master.png" -o "$WORK/export"
for file in 32x32.png 64x64.png 128x128.png 128x128@2x.png icon.icns icon.ico icon.png; do
  cp "$WORK/export/$file" "$OUT/$file"
done
echo "已导出图标到 $OUT"
