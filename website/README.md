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
