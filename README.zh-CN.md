<p align="center"><img width="90" alt="" src="src-tauri/icons/128x128.png"></p>
<h1 align="center">DBHarbor</h1>
<p align="center">支持 macOS 和 Windows 的开源数据库客户端。跨库查询、写入确认、变更恢复，可选 AI 助手。</p>
<p align="center">
  <a href="README.md" lang="en">English</a> ·
  <a href="README.zh-CN.md" lang="zh-CN">简体中文</a> ·
  <a href="README.ja-JP.md" lang="ja">日本語</a> ·
  <a href="README.es-ES.md" lang="es">Español</a> ·
  <a href="README.fr-FR.md" lang="fr">Français</a>
</p>
<p align="center">
  <a href="https://yanqaq.github.io/dbharbor-macos/">官网</a> ·
  <a href="https://github.com/yanQAQ/dbharbor-macos/releases/tag/v1.2.0">Mac v1.2.0</a> ·
  <a href="https://github.com/yanQAQ/dbharbor-macos/releases/tag/v1.2.0-windows.1">Windows x64 预览版</a> ·
  <a href="https://yanqaq.github.io/dbharbor-macos/demo/">在线体验</a> ·
  <a href="docs/USER_MANUAL.md">使用手册</a> ·
  <a href="LICENSE">MIT</a>
</p>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/workspace-dark.png">
  <img src="docs/workspace.png" alt="DBHarbor 工作台，展示六类示例连接和常用工具">
</picture>

## 在 Windows 上使用

Windows 10/11 x64 可下载[预览版安装程序](https://github.com/yanQAQ/dbharbor-macos/releases/download/v1.2.0-windows.1/DBHarbor_1.2.0_x64-setup.exe)和 [SHA256SUMS.txt](https://github.com/yanQAQ/dbharbor-macos/releases/download/v1.2.0-windows.1/SHA256SUMS.txt)。请在下载目录打开 PowerShell 运行以下命令。

```powershell
Get-FileHash .\DBHarbor_1.2.0_x64-setup.exe -Algorithm SHA256
```

安装包尚未签名。确认来源可信，且 Hash 与校验文件中的值一致后，双击安装程序，按提示安装到当前用户。缺少 WebView2 时需联网下载运行时。建议先用测试库试用。

密码、SSH 口令和 AI 密钥保存在 Windows 凭据管理器。按 `Ctrl+N` 新建连接，`Ctrl+K` 快速打开，`Ctrl+Enter` 执行 SQL。Windows 暂用手动更新，先保存工作并退出应用，再运行新版安装包。

## 在 Mac 上使用

[下载 Apple Silicon 版 DMG](https://github.com/yanQAQ/dbharbor-macos/releases/download/v1.2.0/DBHarbor_1.2.0_aarch64.dmg) 和 [SHA256SUMS.txt](https://github.com/yanQAQ/dbharbor-macos/releases/download/v1.2.0/SHA256SUMS.txt)。在下载目录运行 `shasum -a 256 -c SHA256SUMS.txt`。确认文件来源和校验结果后，打开 DMG，将 DBHarbor 拖入「应用程序」。

本版本仅使用本地签名，未经 Apple 公证，首次打开可能被 macOS 拦截。详见[安装说明](docs/USER_MANUAL.md#13-首次打开)。也可以先用浏览器里的模拟数据体验界面，请勿在演示中输入真实凭据。

v1.1.0 及更早版本请先手动安装一次。v1.1.1 起，点右下角版本号即可检查更新。启动时检查默认关闭，下载和安装需手动确认。[更新说明](docs/USER_MANUAL.md#14-检查更新)

## 界面语言

DBHarbor 支持简体中文、英语、日语、西班牙语和法语。按 `⌘,`（Windows 用 `Ctrl+,`），进入「外观与语言 → 界面语言」切换。主导航、工作台、快速打开、连接管理与配置、SQL 编辑器工具栏与结果、安全阈值、本地存储、更新和帮助已翻译。部分工具、写入确认与后端提示仍为中文。

## SQL 连接与结构缓存

切换 SQL 连接时保留对象树、表格和 ER 图的浏览位置。ER 图批量读取表结构，与对象树共享清单。「设置 → 本地存储」可开启跨启动的结构预览，默认关闭。[查看缓存范围和刷新方式](docs/USER_MANUAL.md#2-支持的-6-类数据源与连接配置)

## 能做什么

- **连接六类数据源**。SQLite、PostgreSQL、MySQL（含 MariaDB）、SQL Server、Redis 和 MongoDB。服务型数据源支持 TLS 和 SSH 跳板机。
- **跨库查数据**。例如在 PostgreSQL 查订单，在 MySQL 查客户，用 `customer_id` 和 `id` 在本机关联。支持内连接、左连接、复合键和后台 CSV 导出。两侧独立读取，不提供跨库一致快照。[操作示例](docs/USER_MANUAL.md#53-跨服务器与跨类型联合查询)
- **核对写入和恢复变更**。按风险展示确认信息。符合条件的行级变更可撤销，若记录已被其他人修改，撤销会停止。部分操作支持快照恢复。恢复范围取决于引擎和操作，请保留独立备份。
- **浏览、编辑和导出**。SQL 补全、执行计划、结构对比、ER 图、批量编辑、导入和导出。Redis 和 MongoDB 各有专用界面。
- **按需启用 AI**。可接入 OpenAI 兼容接口、Anthropic、Gemini 或本地 Ollama。写入需要确认。对话、表结构和工具查询结果可能发往所选模型服务，使用前请阅读[数据发送范围](docs/USER_MANUAL.md#62-对话工具与隐私边界)。

## 从源码运行

两个平台都需要 Node.js 20.13+、pnpm 10 和 Rust 1.94.1。

- macOS 需要 Xcode Command Line Tools。
- Windows x64 需要 Visual Studio 2022 Build Tools 的「使用 C++ 的桌面开发」工作负载（含 MSVC 与 Windows SDK）、WebView2 Runtime 和 MSVC 版 Rust。用 PowerShell 在 Windows 本机运行以下命令。

```bash
git clone https://github.com/yanQAQ/dbharbor-macos.git
cd dbharbor-macos
pnpm install --frozen-lockfile
pnpm tauri dev
```

只预览界面可运行 `pnpm dev`，此模式使用模拟数据。默认使用 crates.io。如需中科大镜像，可在项目根目录运行 `cp -n .cargo/ustc.toml .cargo/config.toml`。构建测试容器时可用 `APK_MIRROR=mirrors.ustc.edu.cn scripts/db-fixtures.sh up`。

### 测试与打包

在 Windows 上运行 `pnpm build:windows`，会自动构建前端并生成 NSIS 安装包。文件位于 `src-tauri/target/x86_64-pc-windows-msvc/release/bundle/nsis/`。可用 `cargo test --locked --manifest-path src-tauri/Cargo.toml` 运行后端测试。

在 macOS 上运行以下命令。

```bash
pnpm check
pnpm build
cargo fmt --manifest-path src-tauri/Cargo.toml --check
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path src-tauri/Cargo.toml
scripts/release-macos.sh
```

数据库集成测试依赖 Docker。运行 `scripts/db-fixtures.sh up` 启动测试服务，随后运行 `scripts/db-fixtures.sh run`，结束后用 `scripts/db-fixtures.sh down` 清理。

## 参与项目

欢迎用熟悉的语言提交问题、翻译或代码。查看[贡献指南](CONTRIBUTING.md)和[翻译流程](CONTRIBUTING.md#translations)。修改 [中文词条](src/locales/zh-CN.json) 后，用 `pnpm i18n:check` 检查词条与占位符，再用 `pnpm dev` 预览。

请在 [Issues](https://github.com/yanQAQ/dbharbor-macos/issues) 提供复现步骤、操作系统版本和数据库类型。请勿上传真实连接、密码、密钥或业务数据。

[性能测试记录](docs/PERFORMANCE.md) · [字标与图标](scripts/fonts/README.md) · [社区友链 LINUX DO](https://linux.do/)

## 许可证

[MIT](LICENSE) © 2026 yanQAQ
