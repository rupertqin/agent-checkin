#!/usr/bin/env bash
# 由矢量源重新生成图标位图资源（需要 rsvg-convert：brew install librsvg；iconutil 为 macOS 自带）。
#
#   assets/logo.svg                → assets/AppIcon.icns（打包进 .app 的图标）
#   assets/statusbar/status-*.svg  → assets/statusbar/status-*-18.png / -36.png（内嵌进 UI 二进制的状态项图标）
#   assets/statusbar/preview.svg   → assets/statusbar/preview.png（README 展示用）
set -euo pipefail

ASSETS="$(cd "$(dirname "$0")" && pwd)"

if ! command -v rsvg-convert >/dev/null 2>&1; then
    echo "错误：未找到 rsvg-convert，请先安装 librsvg（brew install librsvg）" >&2
    exit 1
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# 1. App 图标：SVG → iconset（10 个尺寸）→ .icns
ICONSET="$WORK/AppIcon.iconset"
mkdir -p "$ICONSET"
render_icon() {
    rsvg-convert -w "$1" -h "$1" "$ASSETS/logo.svg" -o "$ICONSET/$2.png"
}
render_icon 16 icon_16x16
render_icon 32 icon_16x16@2x
render_icon 32 icon_32x32
render_icon 64 icon_32x32@2x
render_icon 128 icon_128x128
render_icon 256 icon_128x128@2x
render_icon 256 icon_256x256
render_icon 512 icon_256x256@2x
render_icon 512 icon_512x512
render_icon 1024 icon_512x512@2x
iconutil -c icns "$ICONSET" -o "$ASSETS/AppIcon.icns"

# 2. 状态栏图标：18px（1x）与 36px（2x Retina，运行时按 18×18 pt 显示）
for name in idle done running; do
    for size in 18 36; do
        rsvg-convert -w "$size" -h "$size" \
            "$ASSETS/statusbar/status-$name.svg" \
            -o "$ASSETS/statusbar/status-$name-$size.png"
    done
done

# 3. 状态栏图标预览图（浅色 / 深色菜单栏）
rsvg-convert -w 1440 -h 600 \
    "$ASSETS/statusbar/preview.svg" \
    -o "$ASSETS/statusbar/preview.png"

echo "已更新: assets/AppIcon.icns、assets/statusbar/status-*-{18,36}.png、assets/statusbar/preview.png"
