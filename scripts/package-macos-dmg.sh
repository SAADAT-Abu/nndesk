#!/usr/bin/env bash
# @author kongweiguang
# 构建 macOS arm64 / x86_64 标准 nnDesk.app、应用内更新归档 (.app.tar.gz) 与用户安装磁盘映像 (.dmg)。

set -euo pipefail

if [[ $# -lt 2 || $# -gt 3 ]]; then
    echo "Usage: $0 <version> <output-dir> [target-triple]" >&2
    exit 2
fi

VERSION="$1"
OUTPUT_DIR="$2"
if [[ $# -eq 3 ]]; then
    EXPLICIT_TARGET=1
    TARGET="$3"
else
    EXPLICIT_TARGET=0
    TARGET="aarch64-apple-darwin"
fi

case "$TARGET" in
    aarch64-apple-darwin)
        PLATFORM_KEY="macos-aarch64"
        EXPECTED_ARCH="arm64"
        ;;
    x86_64-apple-darwin)
        PLATFORM_KEY="macos-x86_64"
        EXPECTED_ARCH="x86_64"
        ;;
    *)
        echo "unsupported macOS target triple: $TARGET (expected aarch64-apple-darwin or x86_64-apple-darwin)" >&2
        exit 1
        ;;
esac

[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || {
    echo "version must be exact SemVer: $VERSION" >&2
    exit 1
}
[[ "$(uname -s)" == "Darwin" ]] || {
    echo "macOS packaging must run on macOS" >&2
    exit 1
}

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
mkdir -p "$OUTPUT_DIR"
OUT_DIR="$(cd "$OUTPUT_DIR" && pwd)"

# 显式传入 target 时严格限定 target/<triple>/release，避免回退误打宿主机旧架构产物。
RELEASE_DIR="$ROOT/target/$TARGET/release"
if [[ "$EXPLICIT_TARGET" -eq 0 && ! -f "$RELEASE_DIR/nndesk-desktop" && -f "$ROOT/target/release/nndesk-desktop" ]]; then
    RELEASE_DIR="$ROOT/target/release"
fi

DESKTOP_BIN="$RELEASE_DIR/nndesk-desktop"
HOST_BIN="$RELEASE_DIR/nndesk-host"
INFO_PLIST="$ROOT/resources/macos/Info.plist"
ICON_PNG="$ROOT/resources/icons/nndesk-256.png"

for required in "$DESKTOP_BIN" "$HOST_BIN" "$INFO_PLIST" "$ICON_PNG" "$ROOT/LICENSE" "$ROOT/README.md"; do
    [[ -f "$required" ]] || {
        echo "required packaging input is missing: $required" >&2
        exit 1
    }
done

# 强制精确匹配单架构切片，拒绝跨架构混包或 Universal Binary 绕过平台清单键。
verify_binary_arch() {
    local bin_path="$1"
    local actual_arch
    actual_arch="$(lipo -archs "$bin_path" | xargs)"
    if [[ "$actual_arch" != "$EXPECTED_ARCH" ]]; then
        echo "binary architecture mismatch for $bin_path: expected '$EXPECTED_ARCH', got '$actual_arch'" >&2
        exit 1
    fi
}
verify_binary_arch "$DESKTOP_BIN"
verify_binary_arch "$HOST_BIN"

STAGE="$OUT_DIR/${PLATFORM_KEY}-stage"
APP_ROOT="$STAGE/bundle"
APP_DIR="$APP_ROOT/nnDesk.app"
ICONSET_DIR="$STAGE/nndesk.iconset"
VOLUME_DIR="$STAGE/volume"
APPLE_VERSION="${VERSION%%-*}"
DMG_OUTPUT="$OUT_DIR/nnDesk-v${VERSION}-${PLATFORM_KEY}.dmg"
ARCHIVE_OUTPUT="$OUT_DIR/nnDesk-v${VERSION}-${PLATFORM_KEY}.app.tar.gz"

trap 'rm -rf "$STAGE"' EXIT
rm -rf "$STAGE"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources" "$ICONSET_DIR" "$VOLUME_DIR"

# runner 的 diskimages-helper/Spotlight 可能短暂占用镜像；每轮先删残片，最多五次并有界退避。
# 捕获完整输出以保持成功日志简洁，失败逐次输出诊断并保留最终退出码；仅使用 Bash 3.2 语法。
create_dmg() {
    local attempt output status=1
    for attempt in 1 2 3 4 5; do
        rm -f "$DMG_OUTPUT"
        if output="$(hdiutil create -fs HFS+ -volname "nnDesk" -srcfolder "$VOLUME_DIR" -format UDZO "$DMG_OUTPUT" 2>&1)"; then
            return 0
        else
            status=$?
        fi
        printf 'hdiutil create failed (%s/5, exit %s):\n%s\n' "$attempt" "$status" "$output" >&2
        if [[ $attempt -lt 5 ]]; then
            sleep $((attempt * 2))
        fi
    done
    rm -f "$DMG_OUTPUT"
    return "$status"
}

# 由源 PNG 合成标准 macOS 多分辨率 .icns 应用图标，避免手动维护二进制 .icns 失同步。
for size in 16 32 128 256; do
    sips -z "$size" "$size" "$ICON_PNG" --out "$ICONSET_DIR/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -z "$double" "$double" "$ICON_PNG" --out "$ICONSET_DIR/icon_${size}x${size}@2x.png" >/dev/null
done
sips -z 512 512 "$ICON_PNG" --out "$ICONSET_DIR/icon_512x512.png" >/dev/null
sips -z 1024 1024 "$ICON_PNG" --out "$ICONSET_DIR/icon_512x512@2x.png" >/dev/null
iconutil -c icns "$ICONSET_DIR" -o "$APP_DIR/Contents/Resources/nndesk.icns"

cp "$DESKTOP_BIN" "$APP_DIR/Contents/MacOS/nnDesk"
cp "$HOST_BIN" "$APP_DIR/Contents/MacOS/nndesk-host"
chmod 0755 "$APP_DIR/Contents/MacOS/nnDesk" "$APP_DIR/Contents/MacOS/nndesk-host"

cp "$INFO_PLIST" "$APP_DIR/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $APPLE_VERSION" "$APP_DIR/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleVersion $APPLE_VERSION" "$APP_DIR/Contents/Info.plist"
cp "$ROOT/LICENSE" "$APP_DIR/Contents/Resources/LICENSE"
cp "$ROOT/README.md" "$APP_DIR/Contents/Resources/README.md"

# 按 inside-out 顺序执行 ad-hoc 签名：先签嵌套 helper，再签外层 .app bundle；
# 签名命令禁止使用递归选项或放宽 designated requirement，保持与 TCC 身份校验严格一致。
codesign --force --sign - "$APP_DIR/Contents/MacOS/nndesk-host"
codesign --force --sign - "$APP_DIR"
codesign --verify --strict "$APP_DIR/Contents/MacOS/nndesk-host"
codesign --verify --deep --strict "$APP_DIR"

# 严禁 .app 内部残留任何符号链接，确保与客户端更新器的零符号链接安全边界一致。
if find "$APP_DIR" -type l -print -quit | grep -q .; then
    echo "unexpected symlink inside nnDesk.app bundle" >&2
    exit 1
fi

rm -f "$ARCHIVE_OUTPUT"
COPYFILE_DISABLE=1 tar -czf "$ARCHIVE_OUTPUT" -C "$APP_ROOT" nnDesk.app

cp -R "$APP_DIR" "$VOLUME_DIR/nnDesk.app"
ln -s /Applications "$VOLUME_DIR/Applications"
create_dmg

[[ -f "$DMG_OUTPUT" && -f "$ARCHIVE_OUTPUT" ]] || {
    echo "macOS release artifacts were not created" >&2
    exit 1
}

echo "macOS DMG and updater archive created: $DMG_OUTPUT, $ARCHIVE_OUTPUT"
