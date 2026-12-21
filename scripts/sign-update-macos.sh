#!/usr/bin/env bash
# 在 release-macos.sh 完成签名后打包同一份 .app。密钥路径可由发布机指定，私钥不进入仓库。
set -euo pipefail
cd "$(dirname "$0")/.."
bundle=src-tauri/target/release/bundle
app="$bundle/macos/DBHarbor.app"
key="${TAURI_SIGNING_PRIVATE_KEY_PATH:-$HOME/.tauri/dbharbor.key}"
version="$(node -p "require('./package.json').version")"
plist="$app/Contents/Info.plist"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
[[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$plist")" == "$version" ]]
[[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$plist")" == "com.yanqaq.dbharbor" ]]
[[ "$(lipo -archs "$app/Contents/MacOS/dbharbor")" == arm64 ]]
[[ -f "$key" && -f "$key.pub" ]] || { echo '缺少更新密钥或配套的 .pub 文件' >&2; exit 1; }
[[ "$(cat "$key.pub")" == "$(node -p "require('./src-tauri/tauri.conf.json').plugins.updater.pubkey")" ]] ||
  { echo '发布公钥与客户端不一致' >&2; exit 1; }
codesign --verify --deep --strict "$app"
out="$bundle/updater"
mkdir -p "$out"
archive="DBHarbor_${version}_aarch64.app.tar.gz"
COPYFILE_DISABLE=1 tar -czf "$out/$archive" -C "$bundle/macos" DBHarbor.app
TAURI_SIGNING_PRIVATE_KEY_PASSWORD="${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:-}" \
  pnpm exec tauri signer sign --app-version "$version" -f "$key" "$out/$archive" >/dev/null
node --input-type=module - "$out" "$version" "$archive" <<'JS'
import { readFileSync, writeFileSync } from "node:fs";
const [out, version, archive] = process.argv.slice(2);
const signature = readFileSync(out + "/" + archive + ".sig", "utf8").trim();
const comment = Buffer.from(signature, "base64").toString().split("\n")[2] || "";
if (!comment.split("\t").includes("version:" + version)) throw Error("签名未绑定应用版本");
const manifest = {
  version,
  notes: process.env.UPDATE_NOTES || "DBHarbor v" + version,
  pub_date: new Date().toISOString(),
  platforms: {
    "darwin-aarch64": {
      signature,
      url: "https://github.com/yanQAQ/dbharbor-macos/releases/download/v" + version + "/" + archive,
    },
  },
};
writeFileSync(out + "/latest.json", JSON.stringify(manifest, null, 2) + "\n");
JS
echo "已生成 ${out}/${archive}、对应签名和 latest.json"
