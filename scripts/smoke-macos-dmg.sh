#!/usr/bin/env bash
# @author kongweiguang
# 挂载校验 macOS DMG 与自更新 .app.tar.gz 结构、签名及版本输出，不触碰 /Applications。

set -euo pipefail

if [[ $# -lt 3 || $# -gt 4 ]]; then
    echo "Usage: $0 <installer.dmg> <updater.app.tar.gz> <expected-version> [expected-arch]" >&2
    exit 2
fi

DMG="$1"
ARCHIVE="$2"
EXPECTED="$3"
EXPECTED_ARCH="${4:-}"

if [[ -n "$EXPECTED_ARCH" ]]; then
    case "$EXPECTED_ARCH" in
        arm64|x86_64) ;;
        *)
            echo "invalid expected architecture: $EXPECTED_ARCH (expected arm64 or x86_64)" >&2
            exit 1
            ;;
    esac
else
    DMG_NAME="$(basename "$DMG")"
    case "$DMG_NAME" in
        *macos-aarch64*)
            EXPECTED_ARCH="arm64"
            ;;
        *macos-x86_64*)
            EXPECTED_ARCH="x86_64"
            ;;
        *)
            echo "warning: cannot infer expected arch from DMG filename '$DMG_NAME'; skipping arch check" >&2
            ;;
    esac
fi

[[ -f "$DMG" && -f "$ARCHIVE" ]] || {
    echo "macOS artifacts are missing: $DMG / $ARCHIVE" >&2
    exit 1
}
[[ "$(uname -s)" == "Darwin" ]] || {
    echo "macOS smoke must run on macOS" >&2
    exit 1
}

TEMP_ROOT="$(mktemp -d)"
MOUNT="$TEMP_ROOT/mount"
EXTRACT="$TEMP_ROOT/extract"

# 正常卸载仍被 helper 占用时强制卸载；退出清理允许挂载点尚未建立，避免覆盖原始失败原因。
cleanup() {
    hdiutil detach "$MOUNT" >/dev/null 2>&1 ||
        hdiutil detach "$MOUNT" -force >/dev/null 2>&1 || true
    rm -rf "$TEMP_ROOT"
}
trap cleanup EXIT

# attach 与 create 共享 runner 的瞬态占用风险；失败先清理半挂载，再以五次上限退避。
# 仅隐藏成功输出，逐次保留完整失败诊断与最终退出码，保持 macOS 自带 Bash 3.2 兼容。
attach_dmg() {
    local attempt output status=1
    for attempt in 1 2 3 4 5; do
        if output="$(hdiutil attach -nobrowse -readonly -mountpoint "$MOUNT" "$DMG" 2>&1)"; then
            return 0
        else
            status=$?
        fi
        printf 'hdiutil attach failed (%s/5, exit %s):\n%s\n' "$attempt" "$status" "$output" >&2
        hdiutil detach "$MOUNT" -force >/dev/null 2>&1 || true
        if [[ $attempt -lt 5 ]]; then
            sleep $((attempt * 2))
        fi
    done
    return "$status"
}

# 统一校验 DMG 挂载包与自更新归档解压包的结构、Info.plist 关键字段、单架构切片、签名与版本输出。
verify_app_bundle() {
    local app="$1"
    local label="$2"
    local required bundle_id min_os bin_path bin_arch version

    for required in \
        "$app/Contents/Info.plist" \
        "$app/Contents/MacOS/nnDesk" \
        "$app/Contents/MacOS/nndesk-host" \
        "$app/Contents/Resources/nndesk.icns" \
        "$app/Contents/Resources/LICENSE" \
        "$app/Contents/Resources/README.md"; do
        [[ -f "$required" ]] || {
            echo "$label missing required file: $required" >&2
            exit 1
        }
    done
    [[ -x "$app/Contents/MacOS/nnDesk" && -x "$app/Contents/MacOS/nndesk-host" ]] || {
        echo "$label executables are not executable" >&2
        exit 1
    }

    bundle_id="$(/usr/libexec/PlistBuddy -c "Print :CFBundleIdentifier" "$app/Contents/Info.plist")"
    [[ "$bundle_id" == "com.kongweiguang.nndesk" ]] || {
        echo "$label CFBundleIdentifier mismatch: expected 'com.kongweiguang.nndesk', got '$bundle_id'" >&2
        exit 1
    }
    min_os="$(/usr/libexec/PlistBuddy -c "Print :LSMinimumSystemVersion" "$app/Contents/Info.plist")"
    [[ "$min_os" == "13.0" ]] || {
        echo "$label LSMinimumSystemVersion mismatch: expected '13.0', got '$min_os'" >&2
        exit 1
    }

    if [[ -n "$EXPECTED_ARCH" ]]; then
        for bin_path in "$app/Contents/MacOS/nnDesk" "$app/Contents/MacOS/nndesk-host"; do
            bin_arch="$(lipo -archs "$bin_path" | xargs)"
            [[ "$bin_arch" == "$EXPECTED_ARCH" ]] || {
                echo "$label architecture mismatch for $bin_path: expected '$EXPECTED_ARCH', got '$bin_arch'" >&2
                exit 1
            }
        done
    fi

    codesign --verify --strict "$app/Contents/MacOS/nndesk-host"
    codesign --verify --deep --strict "$app"

    version="$("$app/Contents/MacOS/nnDesk" --version)"
    [[ "$version" == "nnDesk $EXPECTED" ]] || {
        echo "$label version mismatch: expected 'nnDesk $EXPECTED', got '$version'" >&2
        exit 1
    }
}

mkdir -p "$MOUNT" "$EXTRACT"
attach_dmg

verify_app_bundle "$MOUNT/nnDesk.app" "DMG bundle"

# 同时验证自更新归档顶层包含唯一 nnDesk.app 目录且内部零符号链接。
tar -xzf "$ARCHIVE" -C "$EXTRACT"
if find "$EXTRACT" -type l -print -quit | grep -q .; then
    echo "macOS updater archive contains forbidden symlink" >&2
    exit 1
fi
top_count="$(find "$EXTRACT" -mindepth 1 -maxdepth 1 | wc -l | tr -d ' ')"
if [[ "$top_count" -ne 1 || ! -d "$EXTRACT/nnDesk.app" || "$(basename "$(find "$EXTRACT" -mindepth 1 -maxdepth 1)")" != "nnDesk.app" ]]; then
    echo "macOS updater archive must contain exactly one top-level nnDesk.app directory (found $top_count)" >&2
    exit 1
fi
verify_app_bundle "$EXTRACT/nnDesk.app" "macOS updater archive"

echo "macOS DMG and updater archive smoke passed."
