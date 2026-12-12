#!/usr/bin/env bash
# Copyright (c) 2026 Niyredra All rights reserved.
#
# @date: 12/12/2026, 04:01 PM
# @author: Niyredra <Astroline_kamu@outlook.com>
#
# https://niyredra.com
#
# 在下Niyredra，全宇宙最凶狠的龙！
# 嗷～
#
# 将 who-ate-my-ssd 封装为原生 macOS WhoAteMySSD.app（并可选生成拖拽安装用 .dmg）。
# 用法：
#   ./scripts/bundle-macos.sh [--dmg] [--skip-build] [--target <rust-target-triple>]

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_NAME="WhoAteMySSD"
BIN_NAME="who-ate-my-ssd"
BUNDLE_ID="com.niyredra.who-ate-my-ssd"

MAKE_DMG=false
SKIP_BUILD=false
TARGET_TRIPLE=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dmg)
      MAKE_DMG=true
      shift
      ;;
    --skip-build)
      SKIP_BUILD=true
      shift
      ;;
    --target)
      TARGET_TRIPLE="${2:-}"
      if [[ -z "$TARGET_TRIPLE" ]]; then
        echo "错误：--target 需要提供 Rust target triple（例如 aarch64-apple-darwin）" >&2
        exit 1
      fi
      shift 2
      ;;
    -h|--help)
      echo "用法: $0 [--dmg] [--skip-build] [--target <triple>]"
      exit 0
      ;;
    *)
      echo "未知参数: $1" >&2
      exit 1
      ;;
  esac
done

# 从 Cargo.toml 解析当前版本号，避免手动同步遗漏
VERSION="$(awk -F'"' '/^version[[:space:]]*=/ { print $2; exit }' "$ROOT_DIR/Cargo.toml")"
VERSION="${VERSION:-0.1.0}"

if [[ -n "$TARGET_TRIPLE" ]]; then
  BIN_PATH="$ROOT_DIR/target/$TARGET_TRIPLE/release/$BIN_NAME"
  ARCH_LABEL="$TARGET_TRIPLE"
else
  BIN_PATH="$ROOT_DIR/target/release/$BIN_NAME"
  ARCH_LABEL="$(uname -m)-apple-darwin"
fi

if [[ "$SKIP_BUILD" != "true" ]]; then
  echo "==> 正在构建发布版二进制 ($ARCH_LABEL)..."
  if [[ -n "$TARGET_TRIPLE" ]]; then
    cargo build --release --target "$TARGET_TRIPLE" --manifest-path "$ROOT_DIR/Cargo.toml"
  else
    cargo build --release --manifest-path "$ROOT_DIR/Cargo.toml"
  fi
fi

if [[ ! -x "$BIN_PATH" ]]; then
  echo "错误：未找到可执行文件 $BIN_PATH" >&2
  exit 1
fi

DIST_DIR="$ROOT_DIR/dist"
APP_DIR="$DIST_DIR/$APP_NAME.app"
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp "$BIN_PATH" "$APP_DIR/Contents/MacOS/$BIN_NAME"
chmod +x "$APP_DIR/Contents/MacOS/$BIN_NAME"

# 生成标准 macOS Info.plist（开启 Retina 高分屏与双显卡自动切换）
cat > "$APP_DIR/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>${APP_NAME}</string>
    <key>CFBundleDisplayName</key>
    <string>${APP_NAME}</string>
    <key>CFBundleIdentifier</key>
    <string>${BUNDLE_ID}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleExecutable</key>
    <string>${BIN_NAME}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
    <key>NSHumanReadableCopyright</key>
    <string>Copyright © 2026 Niyredra. MIT License.</string>
</dict>
</plist>
EOF

# Apple Silicon 上执行 ad-hoc 签名，保证本地双击和完全磁盘访问授权正常生效
if command -v codesign >/dev/null 2>&1; then
  echo "==> 执行 ad-hoc 代码签名..."
  codesign --force --deep --sign - "$APP_DIR"
fi

echo "✓ 已生成原生应用包: $APP_DIR"

if [[ "$MAKE_DMG" == "true" ]]; then
  DMG_NAME="${APP_NAME}-v${VERSION}-${ARCH_LABEL}.dmg"
  DMG_PATH="$DIST_DIR/$DMG_NAME"
  STAGING_DIR="$(mktemp -d)"
  trap 'rm -rf "$STAGING_DIR"' EXIT

  cp -R "$APP_DIR" "$STAGING_DIR/"
  ln -s /Applications "$STAGING_DIR/Applications"

  rm -f "$DMG_PATH"
  echo "==> 正在打包压缩镜像: $DMG_PATH..."
  # macOS 上 Spotlight 索引刚拷贝完的目录时 hdiutil 偶发 Resource busy，加入轻量重试保障 CI 稳定
  DMG_OK=false
  for attempt in 1 2 3; do
    if hdiutil create \
      -volname "$APP_NAME" \
      -srcfolder "$STAGING_DIR" \
      -ov \
      -format UDZO \
      "$DMG_PATH" >/dev/null; then
      DMG_OK=true
      break
    fi
    echo "  hdiutil 第 $attempt 次尝试受忙，2 秒后重试..." >&2
    rm -f "$DMG_PATH"
    sleep 2
  done
  if [[ "$DMG_OK" != "true" ]]; then
    echo "错误：生成 DMG 失败" >&2
    exit 1
  fi

  echo "✓ 已生成安装镜像: $DMG_PATH"
fi
