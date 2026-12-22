# Contributing to DBHarbor

[English](README.md) · [简体中文](README.zh-CN.md) · [日本語](README.ja-JP.md) · [Español](README.es-ES.md) · [Français](README.fr-FR.md)

Use the language you are comfortable writing in. Bug reports, translations, documentation, tests and code are all welcome.

## Start with the browser preview

Fork the repository and clone your fork if you plan to open a pull request. For a local preview, the commands below work with Node.js 20.13+ and pnpm 10 (the repository pins 10.10.0).

```sh
git clone https://github.com/yanQAQ/dbharbor-macos.git
cd dbharbor-macos
pnpm install --frozen-lockfile
pnpm dev
```

Visit the URL printed by Vite. The preview uses mock IPC and sample data. Keep real credentials out of the preview, issues, screenshots and test fixtures. You can work on translations and React components without Rust, a database or a Mac.

| Area                                 | Start here                                                           |
| ------------------------------------ | -------------------------------------------------------------------- |
| Navigation and workspace             | [src/app](src/app), [src/features](src/features)                     |
| State and preferences                | [src/stores](src/stores)                                             |
| TypeScript IPC and browser mocks     | [src/lib/ipc.ts](src/lib/ipc.ts), [src/lib/mock.ts](src/lib/mock.ts) |
| Native commands and database drivers | [src-tauri/src](src-tauri/src), [drivers](src-tauri/src/drivers)     |
| Documentation and demo               | [docs](docs), [website](website)                                     |

## Translations

To fix wording, edit one UTF-8 JSON file. Each key identifies a message. The text on the right is what the user sees.

[English](src/locales/en-US.json) · [简体中文](src/locales/zh-CN.json) · [日本語](src/locales/ja-JP.json) · [Español](src/locales/es-ES.json) · [Français](src/locales/fr-FR.json)

1. Find the text or its key. Keep the key and named placeholders such as `{name}` intact. Move the placeholders to suit the sentence. Preserve SQL keywords, keyboard shortcuts and product names.
2. For new UI text, add the same key to each catalog. Use `const t = useTranslate()` from [useTranslate.ts](src/lib/useTranslate.ts) inside a component. For example, `t("connections.deleteTitle", { name: connection.name })` lets translators control punctuation and word order. Include tooltips, empty states and accessible labels. Keep database identifiers, user input and server output unchanged.
3. Run `pnpm i18n:check` for missing, extra or empty entries, placeholder differences and language selection tests. Run `pnpm dev`, open Settings (the gear), and switch languages in the first tab. Check narrow windows, keyboard navigation, long names and a reload.
4. To add a language, copy `en-US.json` to a new locale file, translate it, and register the import, locale code and native name in [i18n.ts](src/lib/i18n.ts). Add the matching README, update the language links and describe coverage in the guides. The picker uses the registry directly.

New contributors can start by reviewing the [connection form](src/features/connections/ConnectionForm.tsx) in their language. More complex tools still contain Chinese text. A pull request translating one complete dialog is useful.

## Desktop development

Use Rust 1.94.1 with rustfmt and Clippy in addition to Node.js and pnpm. Stop any preview on port 1420 before starting Tauri. Use disposable databases and test credentials.

- On macOS, install Xcode Command Line Tools. DBHarbor uses macOS Keychain.
- On Windows 10/11 x64, install Visual Studio 2022 Build Tools with Desktop development with C++, MSVC and the Windows SDK. Use the MSVC Rust toolchain and the Microsoft Edge WebView2 Runtime. Run the commands in PowerShell. DBHarbor uses Windows Credential Manager.

```sh
pnpm tauri dev
```

On Windows, run `pnpm build:windows` for a per-user NSIS installer in `src-tauri/target/x86_64-pc-windows-msvc/release/bundle/nsis/`. Setup downloads WebView2 if needed. The [Windows workflow](.github/workflows/windows.yml) runs native tests, checks the credential store with a disposable entry and uploads the unsigned installer as a build artifact.

Cargo uses the default registry for a fresh checkout. If you prefer the USTC mirror, run `cp -n .cargo/ustc.toml .cargo/config.toml` in the project root. The local override is ignored by Git. The SSH fixture uses Alpine’s CDN by default. To select a mirror, use `APK_MIRROR=mirrors.ustc.edu.cn scripts/db-fixtures.sh up`.

## Checks

For documentation changes, verify relative links and run Prettier on the files you edited. For frontend changes, run the following from the repository root.

```sh
pnpm check
pnpm build
```

For native changes, build the frontend first so Tauri can embed `dist`, then match the Rust checks in [CI](.github/workflows/ci.yml).

```sh
cargo fmt --manifest-path src-tauri/Cargo.toml --check
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path src-tauri/Cargo.toml
```

Database integration tests skip missing fixtures in a plain Cargo run. With Docker running, use the following commands to exercise the drivers and SSH tunnels. Run the last command to clean up even if a test fails.

```sh
scripts/db-fixtures.sh up
scripts/db-fixtures.sh run
scripts/db-fixtures.sh down
```

For website changes, use Node.js 22, run `node website/build.mjs` after the app build and preview with `pnpm exec vite preview --outDir dist/website`. The [website notes](website/README.md) cover publishing. Packaging on Apple Silicon uses `scripts/release-macos.sh`. Release keys are unnecessary for normal contributions.

## Send a change

- [Open an issue](https://github.com/yanQAQ/dbharbor-macos/issues/new/choose) with a minimal reproduction, expected and actual results, versions, language and desktop or preview mode. For wording, give the screen, existing text and suggested replacement.
- Create a branch on your fork and keep the pull request focused. Describe the user-visible change, how you tested it and any checks you could not run. For layout changes, a screenshot with mock data helps reviewers.
- Review the diff for private details, generated files and unrelated formatting. Exclude passwords, tokens, connection strings, customer data, database dumps and local audit logs.
