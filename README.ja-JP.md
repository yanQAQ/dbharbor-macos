<p align="center"><img width="90" alt="" src="src-tauri/icons/128x128.png"></p>
<h1 align="center">DBHarbor</h1>
<p align="center">
  <a href="README.md" lang="en">English</a> ·
  <a href="README.zh-CN.md" lang="zh-CN">简体中文</a> ·
  <a href="README.ja-JP.md" lang="ja">日本語</a> ·
  <a href="README.es-ES.md" lang="es">Español</a> ·
  <a href="README.fr-FR.md" lang="fr">Français</a>
</p>

DBHarbor は macOS と Windows 向けのオープンソースのデータベースクライアントです。異なるサーバーのデータを結合し、書き込み前に変更内容を確認できます。対応する操作では変更の取り消しやスナップショットからの復元も可能です。

[ダウンロード](https://github.com/yanQAQ/dbharbor-macos/releases/tag/v1.2.0) · [デモ](https://yanqaq.github.io/dbharbor-macos/demo/) · [英語ガイド](docs/GUIDE.md) · [コントリビューションガイド](CONTRIBUTING.md)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/workspace-ja-JP-dark.jpg">
  <img src="docs/workspace-ja-JP.jpg" alt="6 種類の接続例とよく使うツールが並ぶワークスペース">
</picture>

## 使い始める

ブラウザー版はサンプルデータを使用します。実際のパスワード、API キー、業務データは入力しないでください。

配布先は macOS 11 以降の Apple Silicon 搭載 Mac です。[リリースページ](https://github.com/yanQAQ/dbharbor-macos/releases/tag/v1.2.0)から DMG と `SHA256SUMS.txt` を同じフォルダーにダウンロードし、そこで `shasum -a 256 -c SHA256SUMS.txt` を実行します。入手元を信頼でき、結果が `OK` の場合に DMG を開き、DBHarbor を「アプリケーション」にドラッグします。アドホック署名のみで Apple の公証を受けていないため、macOS が起動をブロックすることがあります。

**バージョン 1.2.0**では日本語、英語、簡体字中国語、スペイン語、フランス語を選べます。初回はシステムの言語設定を参照します。`⌘,` →「外観と言語」→「表示言語」で変更できます。ナビゲーション、ワークスペース、クイックオープン、接続設定、SQL エディターのツールバーと結果、安全性のしきい値、ストレージ、更新、ヘルプに対応しています。一部のツール、書き込み確認、エラーは中国語で表示されます。

## 主な機能

- SQLite、PostgreSQL、MySQL（MariaDB を含む）、SQL Server、Redis、MongoDB に対応。サーバー接続には TLS と SSH トンネルを利用できます。
- SQL 補完、実行計画、ER 図、スキーマ比較、インポートとエクスポート。異なる接続の結果をローカルで内部結合または左外部結合できます。両側の読み取り時点は異なることがあります。
- 書き込み時にリスクと対象を確認します。取り消しや復元の可否は操作とデータベースによって異なります。別途バックアップを用意してください。
- AI アシスタントは任意です。OpenAI 互換 API、Anthropic、Gemini、Ollama に対応します。会話、スキーマ、クエリ結果が選択したサービスに送信される場合があります。

## 開発と参加

Node.js 20.13 以上と pnpm 10 でブラウザー版を試せます。

```sh
git clone https://github.com/yanQAQ/dbharbor-macos.git
cd dbharbor-macos
pnpm install --frozen-lockfile
pnpm dev
```

デスクトップ版には Rust 1.94.1 と、macOS では Xcode Command Line Tools、Windows 10/11 x64 では [MSVC と WebView2](CONTRIBUTING.md#desktop-development) が必要です。Windows では `pnpm build:windows` でインストーラーを作成し、手動で更新します。⌘ の代わりに Ctrl を使います。プレビューを停止して `pnpm tauri dev` を実行してください。

日本語での [Issue](https://github.com/yanQAQ/dbharbor-macos/issues/new/choose) やプルリクエストも歓迎します。不具合の報告には再現手順、アプリと OS のバージョン、データベースの種類を添え、個人情報や接続情報を除いてください。[日本語ファイル](src/locales/ja-JP.json)を編集したら、`pnpm i18n:check` で確認できます。コードの変更には `pnpm check` と `pnpm build` を実行してください。

[翻訳の手順](CONTRIBUTING.md#translations) · [MIT](LICENSE) © 2026 yanQAQ
