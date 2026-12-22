<p align="center"><img width="90" alt="" src="src-tauri/icons/128x128.png"></p>
<h1 align="center">DBHarbor</h1>
<p align="center">An open-source database client for macOS and Windows. Join data across servers, review writes and recover eligible changes.</p>
<p align="center">
  <a href="README.md" lang="en">English</a> ·
  <a href="README.zh-CN.md" lang="zh-CN">简体中文</a> ·
  <a href="README.ja-JP.md" lang="ja">日本語</a> ·
  <a href="README.es-ES.md" lang="es">Español</a> ·
  <a href="README.fr-FR.md" lang="fr">Français</a>
</p>
<p align="center">
  <a href="https://github.com/yanQAQ/dbharbor-macos/releases/tag/v1.2.0">Mac v1.2.0</a> ·
  <a href="https://github.com/yanQAQ/dbharbor-macos/releases/tag/v1.2.0-windows.1">Windows x64 preview</a> ·
  <a href="https://yanqaq.github.io/dbharbor-macos/demo/">Try the demo</a> ·
  <a href="docs/GUIDE.md">User guide</a> ·
  <a href="CONTRIBUTING.md">Contribute</a> ·
  <a href="https://yanqaq.github.io/dbharbor-macos/">Website (中文)</a>
</p>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/workspace-en-US-dark.jpg">
  <img src="docs/workspace-en-US.jpg" alt="DBHarbor workspace with six example connections and shortcuts">
</picture>

## Try DBHarbor

The [browser demo](https://yanqaq.github.io/dbharbor-macos/demo/) uses simulated data. Keep real credentials and business data out of it.

**Windows 10/11 x64** · Download the [preview installer](https://github.com/yanQAQ/dbharbor-macos/releases/download/v1.2.0-windows.1/DBHarbor_1.2.0_x64-setup.exe) and [SHA256SUMS.txt](https://github.com/yanQAQ/dbharbor-macos/releases/download/v1.2.0-windows.1/SHA256SUMS.txt). The installer is unsigned. [Verify the checksum in PowerShell](docs/GUIDE.md#windows-1011-x64) and check the source before running it. Setup installs WebView2 if needed. Updates are manual. Try the preview with a test database first.

**macOS 11+ on Apple Silicon** · Download the [DMG](https://github.com/yanQAQ/dbharbor-macos/releases/download/v1.2.0/DBHarbor_1.2.0_aarch64.dmg) and [SHA256SUMS.txt](https://github.com/yanQAQ/dbharbor-macos/releases/download/v1.2.0/SHA256SUMS.txt) into the same folder. Run `shasum -a 256 -c SHA256SUMS.txt` there. If the checksum matches and you trust the source, open the DMG and drag DBHarbor to Applications. The build is ad hoc signed and has no Apple notarization. macOS may block it. See [installation and updates](docs/GUIDE.md#installation-and-updates).

**Interface languages** include English, Simplified Chinese, Japanese, Spanish and French. Press `⌘,` on macOS or `Ctrl+,` on Windows and choose **Appearance & Language → Interface Language**. Navigation, the workspace, Quick Open, connection management, SQL editor controls and results, safety thresholds, storage, updates and help are translated. Some tools, write confirmations and backend messages still use Chinese.

## What you can do

- **Explore six data sources.** SQLite, PostgreSQL, MySQL (including MariaDB), SQL Server, Redis and MongoDB. Server connections support TLS and SSH tunnels.
- **Join results locally.** Match PostgreSQL orders to MySQL customers by ID. Preview an inner or left join, use composite keys or export to CSV. Each side is read separately, so the results can reflect different points in time. [Try an example](docs/GUIDE.md#join-two-connections).
- **Review writes.** Inspect the target and risk level before confirming. Undo checks for conflicting edits. Snapshot recovery depends on the operation and engine. Keep independent backups.
- **Work with schemas and data.** Use SQL completion, execution plans, ER diagrams, schema comparisons, bulk edits and import/export tools. Redis and MongoDB have dedicated views.
- **Connect an optional AI assistant.** Use OpenAI-compatible APIs, Anthropic, Gemini or local Ollama. Messages, schema details and query results can reach the selected provider. [Review the data flow](docs/GUIDE.md#optional-ai).

When you switch SQL connections, DBHarbor remembers where you were in the object tree, tables and ER diagrams. An optional local schema cache is off by default. [See what it stores](docs/GUIDE.md#local-data).

## Run from source

For UI and translation work, use Node.js 20.13+ and pnpm 10. The browser preview runs with mock data.

```sh
git clone https://github.com/yanQAQ/dbharbor-macos.git
cd dbharbor-macos
pnpm install --frozen-lockfile
pnpm dev
```

For the desktop app, install Rust 1.94.1 and the [platform prerequisites](CONTRIBUTING.md#desktop-development). Stop the preview and run `pnpm tauri dev`. On Windows, `pnpm build:windows` creates an x64 NSIS installer.

## Contribute

[Report a bug](https://github.com/yanQAQ/dbharbor-macos/issues/new/choose), improve a [translation](CONTRIBUTING.md#translations) or send a pull request in your preferred language. Include the app version, operating system version, database type and steps to reproduce. Remove credentials, connection strings, private data and identifying details from screenshots and logs.

[Development and testing](CONTRIBUTING.md) · [Chinese manual](docs/USER_MANUAL.md) · [Performance notes (中文)](docs/PERFORMANCE.md) · [Fonts and icons (中文)](scripts/fonts/README.md) · [LINUX DO](https://linux.do/)

[MIT](LICENSE) © 2026 yanQAQ
