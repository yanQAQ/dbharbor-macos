<p align="center"><img width="90" alt="" src="src-tauri/icons/128x128.png"></p>
<h1 align="center">DBHarbor</h1>
<p align="center">为 macOS 打造的开源数据库客户端。跨库查询、写入确认、变更恢复，可选 AI 助手。</p>
<p align="center">An open-source database client for macOS with cross-database joins, guarded writes and an optional AI assistant.</p>
<p align="center">
  <a href="https://yanqaq.github.io/dbharbor-macos/">官网</a> ·
  <a href="https://github.com/yanQAQ/dbharbor-macos/releases/tag/v1.1.2">下载 v1.1.2</a> ·
  <a href="https://yanqaq.github.io/dbharbor-macos/demo/">在线体验</a> ·
  <a href="docs/USER_MANUAL.md">使用手册</a> ·
  <a href="LICENSE">MIT</a>
</p>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/workspace-dark.png">
  <img src="docs/workspace.png" alt="DBHarbor 工作台，展示六类示例连接和常用工具">
</picture>

## 在 Mac 上使用

[下载 Apple Silicon 版 DMG](https://github.com/yanQAQ/dbharbor-macos/releases/download/v1.1.2/DBHarbor_1.1.2_aarch64.dmg) 和 [SHA256SUMS.txt](https://github.com/yanQAQ/dbharbor-macos/releases/download/v1.1.2/SHA256SUMS.txt)。在下载目录运行 `shasum -a 256 -c SHA256SUMS.txt`。确认文件来源和校验结果后，打开 DMG，将 DBHarbor 拖入「应用程序」。

本版本仅使用本地签名，未经 Apple 公证，首次打开可能被 macOS 拦截。详见[安装说明](docs/USER_MANUAL.md#13-首次打开)。也可以先用浏览器里的模拟数据体验界面，请勿在演示中输入真实凭据。

v1.1.0 及更早版本请先手动安装一次。v1.1.1 起，点右下角版本号即可检查更新。启动时检查默认关闭，下载和安装需手动确认。[更新说明](docs/USER_MANUAL.md#14-检查更新)

## v1.1.2 更新

切换 SQL 连接时保留对象树、表格和 ER 图的浏览位置。ER 图批量读取表结构，与对象树共享清单。「设置 → 本地存储」可开启跨启动的结构预览，默认关闭。[查看缓存范围和刷新方式](docs/USER_MANUAL.md#2-支持的-6-类数据源与连接配置)

## 能做什么

- **连接六类数据源**。SQLite、PostgreSQL、MySQL（含 MariaDB）、SQL Server、Redis 和 MongoDB。服务型数据源支持 TLS 和 SSH 跳板机。
- **跨库查数据**。例如在 PostgreSQL 查订单，在 MySQL 查客户，用 `customer_id` 和 `id` 在 Mac 上关联。支持内连接、左连接、复合键和后台 CSV 导出。两侧独立读取，不提供跨库一致快照。[操作示例](docs/USER_MANUAL.md#53-跨服务器与跨类型联合查询)
- **核对写入和恢复变更**。按风险展示确认信息。符合条件的行级变更可撤销，若记录已被其他人修改，撤销会停止。部分操作支持快照恢复。恢复范围取决于引擎和操作，请保留独立备份。
- **浏览、编辑和导出**。SQL 补全、执行计划、结构对比、ER 图、批量编辑、导入和导出。Redis 和 MongoDB 各有专用界面。
- **按需启用 AI**。可接入 OpenAI 兼容接口、Anthropic、Gemini 或本地 Ollama。写入需要确认。对话、表结构和工具查询结果可能发往所选模型服务，使用前请阅读[数据发送范围](docs/USER_MANUAL.md#62-对话工具与隐私边界)。

## 从源码运行

在 macOS 上准备 Xcode Command Line Tools、Node.js 20.13+、pnpm 10 和 Rust 1.94.1。桌面端使用 Tauri 2、Rust、React 和 TypeScript。

```bash
git clone https://github.com/yanQAQ/dbharbor-macos.git
cd dbharbor-macos
pnpm install --frozen-lockfile
pnpm tauri dev
```

只预览界面可运行 `pnpm dev`，此模式使用模拟数据。仓库的 `.cargo/config.toml` 默认使用中科大镜像。如需使用 crates.io，可在本地移走此配置。

### 测试与打包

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

请在 [Issues](https://github.com/yanQAQ/dbharbor-macos/issues) 提供复现步骤、macOS 版本和数据库类型。请勿上传真实连接、密码、密钥或业务数据。

[性能测试记录](docs/PERFORMANCE.md) · [字标与图标](scripts/fonts/README.md) · [社区友链 LINUX DO](https://linux.do/)

## 许可证

[MIT](LICENSE) © 2026 yanQAQ
