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

## 发布 Windows x64 预览版

从对应提交的 [Windows 工作流](../.github/workflows/windows.yml) 下载 `DBHarbor-windows-x64`。核对测试、凭据读写、安装和启动检查的结果。解压后在安装程序所在目录执行 `shasum -a 256 *-setup.exe > SHA256SUMS.txt`。

将安装程序和校验文件发布到该提交的独立预览版，例如 `v1.2.0-windows.1`。在 GitHub 勾选 Pre-release，保留 macOS 的 Latest 和 `latest.json`。确认文件可下载后，同步更新 `website/build.mjs` 中的 Windows 版本、标签和文件名，检查各语言 README、安装说明与官网分享图。

## 发布带签名的 macOS 客户端更新

在 Apple Silicon Mac 上，先执行 `scripts/release-macos.sh`，再执行
`UPDATE_NOTES="本次更新说明" scripts/sign-update-macos.sh`。签名脚本默认读取
`~/.tauri/dbharbor.key` 与对应的 `.pub`，也可通过 `TAURI_SIGNING_PRIVATE_KEY_PATH`
指定私钥路径。私钥应在仓库外保管并离线备份。已安装的客户端只接受受信任的密钥签发的包。

将 `src-tauri/target/release/bundle/updater/latest.json` 复制到 `website/latest.json` 并随版本提交。
为对应提交发布 `v<version>` 正式版，上传本次的 DMG、SHA256SUMS.txt、app.tar.gz、app.tar.gz.sig 和 latest.json。
检查官网清单与 Release 清单内容相同，并核对归档的下载地址、签名和版本。请勿覆盖已发布版本的包。
