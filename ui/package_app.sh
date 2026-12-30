#!/usr/bin/env bash
# 将 agent-checkin-ui 打包为 macOS 应用包（dist/agent-checkin-ui.app），支持在访达中双击启动。
#
# 用法:
#   ./package_app.sh                    # 构建并打包；默认让 .app 使用项目 logs/ 作为状态目录
#   ./package_app.sh --no-state-dir     # 不写入 AGENT_CHECKIN_HOME，使用程序默认状态目录解析
#   ./package_app.sh --state-dir <dir>  # 指定 .app 双击启动时的状态目录
#   ./package_app.sh --skip-build       # 跳过 cargo build，直接使用现有 release 产物
#
# 环境变量:
#   CARGO_FLAGS   追加给 cargo build 的参数（例如 --offline）
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"        # ui/
REPO_ROOT="$(cd "$ROOT/.." && pwd)"           # 项目根目录
DIST_DIR="$REPO_ROOT/dist"
APP="$DIST_DIR/agent-checkin-ui.app"
BIN_NAME="agent-checkin-ui"
BUNDLE_ID="com.local.agent-checkin-ui"
APP_NAME="agent-checkin"
VERSION="0.1.0"
MIN_MACOS="11.0"

STATE_DIR="$REPO_ROOT/logs"
BAKE_STATE_DIR=1
SKIP_BUILD=0

usage() {
    sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//'
}

while [ $# -gt 0 ]; do
    case "$1" in
        --state-dir)
            [ $# -ge 2 ] || { echo "错误：--state-dir 需要目录路径" >&2; exit 2; }
            STATE_DIR="$2"
            BAKE_STATE_DIR=1
            shift 2
            ;;
        --no-state-dir)
            BAKE_STATE_DIR=0
            shift
            ;;
        --skip-build)
            SKIP_BUILD=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "错误：未知参数 $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

if [ "$SKIP_BUILD" -eq 0 ]; then
    echo "==> 构建 release 产物"
    # shellcheck disable=SC2086
    (cd "$ROOT" && cargo build --release ${CARGO_FLAGS:-})
fi

BIN="$ROOT/target/release/$BIN_NAME"
if [ ! -x "$BIN" ]; then
    echo "错误：未找到可执行文件 $BIN，请先执行 cargo build --release" >&2
    exit 1
fi

echo "==> 组装 $APP"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/$BIN_NAME"
chmod 755 "$APP/Contents/MacOS/$BIN_NAME"
printf 'APPL????' > "$APP/Contents/PkgInfo"

# 应用图标（矢量源 assets/logo.svg → assets/AppIcon.icns，由 rsvg-convert + iconutil 生成）
ICON_SRC="$REPO_ROOT/assets/AppIcon.icns"
if [ -f "$ICON_SRC" ]; then
    cp "$ICON_SRC" "$APP/Contents/Resources/AppIcon.icns"
else
    echo "提示：未找到 $ICON_SRC，.app 将使用系统默认图标" >&2
fi

xml_escape() {
    printf '%s' "$1" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g'
}

STATE_ENV=""
if [ "$BAKE_STATE_DIR" -eq 1 ]; then
    case "$STATE_DIR" in
        /*) ;;
        *) STATE_DIR="$(cd "$(dirname "$STATE_DIR")" 2>/dev/null && pwd)/$(basename "$STATE_DIR")" ;;
    esac
    STATE_ENV="    <key>LSEnvironment</key>
    <dict>
        <key>AGENT_CHECKIN_HOME</key>
        <string>$(xml_escape "$STATE_DIR")</string>
    </dict>
"
fi

cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>zh_CN</string>
    <key>CFBundleDisplayName</key>
    <string>$APP_NAME</string>
    <key>CFBundleName</key>
    <string>$APP_NAME</string>
    <key>CFBundleExecutable</key>
    <string>$BIN_NAME</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>$BUNDLE_ID</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$VERSION</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSMinimumSystemVersion</key>
    <string>$MIN_MACOS</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
${STATE_ENV}</dict>
</plist>
EOF

plutil -lint "$APP/Contents/Info.plist" >/dev/null

echo "==> 临时签名（ad-hoc）"
codesign --force --sign - "$APP" >/dev/null
codesign --verify --deep --strict "$APP"

echo "==> 完成: $APP"
if [ "$BAKE_STATE_DIR" -eq 1 ]; then
    echo "    双击启动时的状态目录 (AGENT_CHECKIN_HOME): $STATE_DIR"
else
    echo "    双击启动时使用默认状态目录解析（~/Library/Application Support/agent-checkin）"
fi
echo "    打开方式: open \"$APP\" 或直接在访达中双击"
