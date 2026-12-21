# GitHub Pages 官网

在仓库根目录使用 Node.js 22 和 pnpm 10，执行以下命令。

```sh
pnpm install --frozen-lockfile
node website/build.mjs
pnpm exec vite preview --outDir dist/website
```

网页源码在本目录，静态产物输出到 `dist/website`。构建时从应用复用图标、字标和数据源标识，从 `package.json` 读取版本号。更新应用版本时，请同步创建对应的 Release、DMG 和校验文件，并更新首页的版本说明和分享图。

在线体验来自同一份 React 前端，只使用内置模拟数据。禁止在演示中输入真实连接或密钥。浏览器的内容安全策略限制了演示页面的网络请求。

`main` 的相关改动由 GitHub Actions 构建并部署至 GitHub Pages。只上传 `dist/website`，不发布仓库目录或桌面构建产物。

## 发布带签名的客户端更新

在 Apple Silicon Mac 上，先执行 `scripts/release-macos.sh`，再执行
`UPDATE_NOTES="本次更新说明" scripts/sign-update-macos.sh`。签名脚本默认读取
`~/.tauri/dbharbor.key` 与对应的 `.pub`，也可通过 `TAURI_SIGNING_PRIVATE_KEY_PATH`
指定私钥路径。私钥应在仓库外保管并离线备份。已安装的客户端只接受受信任的密钥签发的包。

将 `src-tauri/target/release/bundle/updater/latest.json` 复制到 `website/latest.json` 并随版本提交。
为对应提交发布 `v<version>` 正式版，上传本次的 DMG、SHA256SUMS.txt、app.tar.gz、app.tar.gz.sig 和 latest.json。
检查官网清单与 Release 清单内容相同，并核对归档的下载地址、签名和版本。请勿覆盖已发布版本的包。
