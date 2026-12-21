#!/usr/bin/env bash
# DBHarbor macOS 正式发布、签名与公证脚本。
#
# 用法：
#   scripts/release-macos.sh [--target aarch64-apple-darwin|x86_64-apple-darwin|universal-apple-darwin] [--skip-checks]
#
# 环境变量（全部可选；未提供证书时跳过正式签名与公证，产出 ad-hoc 签名的 .app 与 .dmg）：
#   APPLE_SIGNING_IDENTITY  Developer ID Application 签名身份名称或 SHA-1
#   APPLE_NOTARY_PROFILE    已通过 `xcrun notarytool store-credentials` 保存的钥匙串配置名（推荐）
#   APPLE_API_KEY_PATH      App Store Connect API 私钥文件（.p8，权限需为 0600，与下两项配合使用）
#   APPLE_API_KEY_ID        App Store Connect API Key ID
#   APPLE_API_ISSUER        App Store Connect API Issuer UUID
#
# 注意：为避免凭据经进程命令行（argv）暴露，本脚本拒绝明文 APPLE_PASSWORD 参数；请使用
#   `xcrun notarytool store-credentials` 存入钥匙串后通过 APPLE_NOTARY_PROFILE 传入，或改用 API Key。
#
# 输出目录：src-tauri/target/[<target>/]release/bundle/{macos/DBHarbor.app, dmg/DBHarbor_<ver>_<arch>.dmg}
# 并在 dmg/ 同目录生成 SHA256SUMS.txt（支持直接执行 `shasum -a 256 -c SHA256SUMS.txt`）。

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET=""
SKIP_CHECKS=0
STAGE_DIR=""

cleanup() {
  if [ -n "$STAGE_DIR" ] && [ -d "$STAGE_DIR" ]; then
    rm -rf "$STAGE_DIR"
  fi
}
trap cleanup EXIT

log() { printf '[release-macos] %s\n' "$*"; }
die() { printf '[release-macos] 错误：%s\n' "$*" >&2; exit 1; }

while [ "$#" -gt 0 ]; do
  case "$1" in
    --target)
      shift
      TARGET="${1:-}"
      case "$TARGET" in
        aarch64-apple-darwin|x86_64-apple-darwin|universal-apple-darwin) ;;
        *) die "不支持的 --target 值：${TARGET:-<空>}（仅允许 aarch64-apple-darwin / x86_64-apple-darwin / universal-apple-darwin）" ;;
      esac
      ;;
    --skip-checks)
      SKIP_CHECKS=1
      ;;
    -h|--help)
      sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      die "未知参数：$1"
      ;;
  esac
  shift
done

[ "$(uname -s)" = "Darwin" ] || die "此脚本仅支持在 macOS 上运行"
command -v pnpm >/dev/null 2>&1 || die "找不到 pnpm"
command -v cargo >/dev/null 2>&1 || die "找不到 cargo"
command -v codesign >/dev/null 2>&1 || die "找不到 codesign（请先安装 Xcode Command Line Tools）"
command -v hdiutil >/dev/null 2>&1 || die "找不到 hdiutil"
command -v ditto >/dev/null 2>&1 || die "找不到 ditto"

if [ -n "${APPLE_PASSWORD:-}" ]; then
  die '拒绝通过明文 APPLE_PASSWORD 传参给 notarytool（会在进程表中暴露）；请改用 `xcrun notarytool store-credentials` 配合 APPLE_NOTARY_PROFILE，或使用 APPLE_API_KEY_PATH/ID/ISSUER。'
fi

# 构建与检查阶段剥离全部 APPLE_* 签名/公证环境变量，避免向第三方构建脚本暴露或触发 Tauri 重复签名
run_without_apple_env() {
  env \
    -u APPLE_SIGNING_IDENTITY \
    -u APPLE_CERTIFICATE \
    -u APPLE_CERTIFICATE_PASSWORD \
    -u APPLE_ID \
    -u APPLE_PASSWORD \
    -u APPLE_TEAM_ID \
    -u APPLE_NOTARY_PROFILE \
    -u APPLE_API_KEY \
    -u APPLE_API_KEY_ID \
    -u APPLE_API_KEY_PATH \
    -u APPLE_API_ISSUER \
    "$@"
}

# 判定公证认证模式（绝不把任何明文密码放入 argv）
NOTARY_MODE="none"
if [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
  if [ -n "${APPLE_NOTARY_PROFILE:-}" ]; then
    NOTARY_MODE="profile"
  elif [ -n "${APPLE_API_KEY_PATH:-}" ] && [ -n "${APPLE_API_KEY_ID:-}" ] && [ -n "${APPLE_API_ISSUER:-}" ]; then
    [ -f "$APPLE_API_KEY_PATH" ] || die "找不到 APPLE_API_KEY_PATH 指定的文件：$APPLE_API_KEY_PATH"
    NOTARY_MODE="apikey"
  fi
fi

submit_notary() {
  local artifact="$1"
  case "$NOTARY_MODE" in
    profile)
      xcrun notarytool submit "$artifact" --keychain-profile "$APPLE_NOTARY_PROFILE" --wait
      ;;
    apikey)
      xcrun notarytool submit "$artifact" \
        --key "$APPLE_API_KEY_PATH" \
        --key-id "$APPLE_API_KEY_ID" \
        --issuer "$APPLE_API_ISSUER" \
        --wait
      ;;
    *)
      die "内部错误：未配置公证模式却调用了 submit_notary"
      ;;
  esac
}

# 逐个签署包内 Mach-O 与顶层 .app，避免使用 Apple 已弃用的 `codesign --deep` 签名选项
sign_app_bundle() {
  local app="$1"
  shift
  local sign_flags=("$@")
  # 先签嵌套可执行文件 / 动态库（当前仅 Contents/MacOS/dbharbor，兼容未来新增资源）
  while IFS= read -r -d '' bin; do
    codesign "${sign_flags[@]}" "$bin"
  done < <(find "$app/Contents/MacOS" -type f -perm -111 -print0)
  if [ -d "$app/Contents/Frameworks" ]; then
    while IFS= read -r -d '' fw; do
      codesign "${sign_flags[@]}" "$fw"
    done < <(find "$app/Contents/Frameworks" -maxdepth 2 \( -name '*.dylib' -o -name '*.framework' \) -print0)
  fi
  codesign "${sign_flags[@]}" "$app"
}

cd "$ROOT"

if [ "$SKIP_CHECKS" -eq 0 ]; then
  log "运行发布前静态检查（前端 typecheck/lint/format/mock:parity + Rust fmt/clippy）…"
  run_without_apple_env pnpm check
  run_without_apple_env cargo fmt --manifest-path src-tauri/Cargo.toml --check
  run_without_apple_env cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
fi

# 仅由 Tauri 产出 .app；由本脚本统一签名、（可选）公证并装订 .app 后，再经 hdiutil 封装确定性压缩 DMG，
# 保证无需 Finder AppleScript 权限且 DMG 内的 .app 已带离线公证票据并与外部 .app 逐字节一致。
BUILD_ARGS=(tauri build --bundles app)
if [ -n "$TARGET" ]; then
  BUILD_ARGS+=(--target "$TARGET")
fi

log "开始构建 Release .app：pnpm ${BUILD_ARGS[*]}"
run_without_apple_env pnpm "${BUILD_ARGS[@]}"

if [ -n "$TARGET" ]; then
  BUNDLE_DIR="$ROOT/src-tauri/target/$TARGET/release/bundle"
else
  BUNDLE_DIR="$ROOT/src-tauri/target/release/bundle"
fi

APP_PATH="$BUNDLE_DIR/macos/DBHarbor.app"
[ -d "$APP_PATH" ] || die "未找到构建产物：$APP_PATH"

APP_VERSION="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$APP_PATH/Contents/Info.plist" 2>/dev/null || true)"
[ -n "$APP_VERSION" ] || die "无法从 Info.plist 读取版本号"

case "${TARGET:-$(uname -m)}" in
  aarch64-apple-darwin|arm64) DMG_ARCH="aarch64" ;;
  x86_64-apple-darwin|x86_64) DMG_ARCH="x64" ;;
  universal-apple-darwin)     DMG_ARCH="universal" ;;
  *)                          die "无法映射当前架构：${TARGET:-$(uname -m)}" ;;
esac

STAGE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/dbharbor-release.XXXXXX")"

if [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
  log "使用 Developer ID 进行 Hardened Runtime 签名与时间戳…"
  sign_app_bundle "$APP_PATH" --force --options runtime --timestamp --sign "$APPLE_SIGNING_IDENTITY"
  codesign --verify --deep --strict --verbose=2 "$APP_PATH"

  if [ "$NOTARY_MODE" != "none" ]; then
    log "打包 .app 并提交 Apple 公证（完成后装订票据至 .app，使 DMG 内副本自带离线票据）…"
    APP_ZIP="$STAGE_DIR/DBHarbor-app.zip"
    ditto -c -k --keepParent "$APP_PATH" "$APP_ZIP"
    submit_notary "$APP_ZIP"
    xcrun stapler staple "$APP_PATH"
    spctl --assess --type execute --verbose=2 "$APP_PATH"
    log ".app 公证与装订通过。"
  fi
else
  log "未设置 APPLE_SIGNING_IDENTITY：执行 ad-hoc 签名并跳过 Developer ID 签名与 Apple 公证。"
  sign_app_bundle "$APP_PATH" --force --sign -
  codesign --verify --deep --strict "$APP_PATH"
fi

# 先在临时目录组装并校验压缩 UDZO DMG，全部通过后再原子替换目标目录，失败不留半截产物
DMG_SRC="$STAGE_DIR/dmg-root"
mkdir -p "$DMG_SRC"
ditto "$APP_PATH" "$DMG_SRC/DBHarbor.app"
ln -s /Applications "$DMG_SRC/Applications"

DMG_NAME="DBHarbor_${APP_VERSION}_${DMG_ARCH}.dmg"
DMG_TMP="$STAGE_DIR/$DMG_NAME"

log "生成压缩 DMG：$DMG_NAME"
hdiutil create \
  -volname "DBHarbor ${APP_VERSION}" \
  -srcfolder "$DMG_SRC" \
  -ov \
  -format UDZO \
  -imagekey zlib-level=9 \
  "$DMG_TMP" >/dev/null

hdiutil verify "$DMG_TMP" >/dev/null
log "DMG 完整性校验（hdiutil verify）通过。"

if [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
  log "对 DMG 施加 Developer ID 签名与时间戳…"
  codesign --force --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$DMG_TMP"
  codesign --verify --verbose=2 "$DMG_TMP"

  if [ "$NOTARY_MODE" != "none" ]; then
    log "提交 DMG 公证并装订票据…"
    submit_notary "$DMG_TMP"
    xcrun stapler staple "$DMG_TMP"
    spctl --assess --type open --context context:primary-signature --verbose=2 "$DMG_TMP"
    log "DMG 签名、公证、装订与 Gatekeeper 评估全部通过。"
  else
    log "已完成 Developer ID 签名，但未提供公证凭据（APPLE_NOTARY_PROFILE 或 APPLE_API_KEY_*），已跳过公证。"
  fi
else
  log "Gatekeeper 提示：无 Developer ID 签名的 DMG 在其他 Mac 上首次打开时，系统会提示「无法验证开发者」；"
  log "  处理方式 1：系统设置 → 隐私与安全性 → 仍要打开"
  log "  处理方式 2：终端执行 xattr -cr /Applications/DBHarbor.app"
fi

DMG_DIR="$BUNDLE_DIR/dmg"
mkdir -p "$DMG_DIR"
rm -f "$DMG_DIR"/DBHarbor_*.dmg "$BUNDLE_DIR/SHA256SUMS.txt"
DMG_PATH="$DMG_DIR/$DMG_NAME"
mv -f "$DMG_TMP" "$DMG_PATH"

# 将 SHA256SUMS.txt 放在 dmg/ 同目录，保证直接执行 `shasum -a 256 -c SHA256SUMS.txt` 即可通过
SUMS_FILE="$DMG_DIR/SHA256SUMS.txt"
(
  cd "$DMG_DIR"
  shasum -a 256 "$DMG_NAME" > SHA256SUMS.txt
  shasum -a 256 -c SHA256SUMS.txt >/dev/null
)

APP_SIZE="$(du -sh "$APP_PATH" | awk '{print $1}')"
DMG_SIZE="$(du -sh "$DMG_PATH" | awk '{print $1}')"
log "构建产物就绪："
log "  .app : $APP_PATH ($APP_SIZE)"
log "  .dmg : $DMG_PATH ($DMG_SIZE)"
log "  校验 : $SUMS_FILE"
cat "$SUMS_FILE"
