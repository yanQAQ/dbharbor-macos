# Using DBHarbor on macOS and Windows

[Project home](../README.md) · [简体中文手册](USER_MANUAL.md) · [Contributing](../CONTRIBUTING.md)

## Installation and updates

### Windows 10/11 x64

1. Download `DBHarbor_1.2.0_x64-setup.exe` and `SHA256SUMS.txt` from the [Windows preview release](https://github.com/yanQAQ/dbharbor-macos/releases/tag/v1.2.0-windows.1) or [build from source](../CONTRIBUTING.md#desktop-development).
2. Open PowerShell in the download folder and run `Get-FileHash .\DBHarbor_1.2.0_x64-setup.exe -Algorithm SHA256`. Stop if the hash differs from the published checksum.
3. The installer is unsigned. If you trust the source, run it to install DBHarbor for your account. Setup needs internet access to download WebView2 if it is missing. Start with a test database.
4. For manual updates, open [Releases](https://github.com/yanQAQ/dbharbor-macos/releases) from **Settings → About**, download and verify the newer Windows installer, save your work and quit DBHarbor before running setup.

Use Ctrl for ⌘, Shift for ⇧ and Enter for ⏎ throughout this guide. For example, press `Ctrl+Enter` to run SQL and `Ctrl+Shift+F` to format it.

### macOS

The [v1.2.0 release](https://github.com/yanQAQ/dbharbor-macos/releases/tag/v1.2.0) targets Apple Silicon on macOS 11 or later. Intel users need to [build from source](../CONTRIBUTING.md#desktop-development).

1. Save the DMG and `SHA256SUMS.txt` in one folder. Open Terminal there and run `shasum -a 256 -c SHA256SUMS.txt`. Stop if the check fails. A match only verifies the file against the published checksum.
2. Save your work and quit any older copy. If you trust the source, open the DMG and drag DBHarbor to Applications. The build is ad hoc signed and has no Apple notarization. If macOS blocks it, review [Apple’s guidance](https://support.apple.com/102445) before proceeding.
3. From v1.1.1 onward, click the version in the lower-right corner to check for updates. Startup checks are off by default. Save pending changes, finish active jobs and confirm the download. Quit and reopen the app after installation. Older builds require a manual update.

## Choose a language

DBHarbor supports English, Simplified Chinese, Japanese, Spanish and French. It uses the first supported system language, falling back to English. A saved preference wins on the next launch.

Press `⌘,` or click the gear, open the first tab and choose **Interface Language**. In Chinese, follow **设置 → 外观与语言 → 界面语言**. Settings take effect immediately. In a browser that blocks storage, the choice lasts for the session.

## Run your first query

Use the [demo](https://yanqaq.github.io/dbharbor-macos/demo/) for a tour with simulated data. Never enter real credentials there. For an actual query in the desktop app, start with a disposable database.

1. Press `⌘N`, choose **SQLite**, name the connection and select **New database file**. Choose a new path and save. The empty database is created when you save.
2. Press `⌘3` to open the SQL editor. Create a query tab if needed, select your connection and enter the following statement.

   ```sql
   SELECT 42 AS answer;
   ```

3. Press `⌘⏎` to run the current statement or selection. Expect a single row with `42`. Use `⇧⌘⏎` for a whole script and `⇧⌘F` to format SQL.
4. Press `⌘K` to search commands, connections or objects in open connections. Use the arrow keys and Return to open one. Press `⌘R` to refresh, `⌘B` to expand the sidebar and `?` outside a text field for help.

For a server, enter its host, port and credentials. For SSH tunnels, use the database address as seen from the SSH server and verify the host fingerprint with your administrator. Review the encryption setting before connecting. **Preferred** may fall back to plaintext and does not verify certificates. Choose **Required** or **Custom CA** for verification. Use a read-only account and enable **Read-only connection** when browsing sensitive data.

| Source           | Default port | Where to start                         |
| ---------------- | ------------ | -------------------------------------- |
| SQLite           | Local file   | Tables, SQL, ER diagram                |
| PostgreSQL       | 5432         | SQL, schemas, pg_dump                  |
| MySQL or MariaDB | 3306         | SQL, schemas, dump tools               |
| SQL Server       | 1433         | SQL, objects, exports                  |
| Redis            | 6379         | Keys, TTL and restricted console       |
| MongoDB          | 27017        | Collections, documents and aggregation |

## Join two connections

In the SQL editor, choose **Join connections** (联合查询). Select two saved SQL connections. For example, read orders from PostgreSQL on the left and customers from MySQL on the right. Adapt the table names to your test data.

```sql
-- Left
SELECT id, customer_id, amount FROM orders WHERE amount > 0 ORDER BY id;
-- Right
SELECT id, name FROM customers ORDER BY id;
```

Enter `customer_id` on the left and `id` on the right. Choose **内连接** (inner) to keep matches or **左连接** (left) to retain every order. Keys are compared as text. NULL never matches and `01` differs from `1`.

The smaller result usually belongs on the right. DBHarbor indexes the entire right side even for a preview, and may use a local temporary file. The reads are independent. Export runs the queries again, so values may change. Use stable ordering when resuming a split CSV export.

## Review and recover changes

Some advanced dialogs and backend messages remain in Chinese. If the operation or its impact is unclear, cancel it. Keep an independent backup before changing important data.

| Label              | Meaning                                                                              |
| ------------------ | ------------------------------------------------------------------------------------ |
| 只读 / L0          | A read that can run automatically                                                    |
| 低风险写 / L1      | Inspect the affected rows before confirming                                          |
| 高风险写 / L2      | Review the target and requested confirmation text                                    |
| 灾难性 / 越权 / L3 | The operation may be refused or require stronger confirmation. AI cannot perform it. |
| 取消               | Cancel                                                                               |
| 执行               | Execute                                                                              |
| 撤销               | Undo                                                                                 |
| 恢复               | Restore                                                                              |

Open **Recovery** with `⌘5`. Eligible row changes have before and after records. Undo stops if the current data conflicts with the recorded state. Snapshot support depends on the engine and operation. Check the target before restoring. An unavailable audit database can block writes.

## Local data

Saved passwords live in macOS Keychain or Windows Credential Manager. On Windows, the default data folder is `%APPDATA%\com.yanqaq.dbharbor`. The app keeps local history in `harbor.db` and snapshots in `snapshots/`. Use **Settings → Storage** to check usage. SQL drafts, history and snippets may contain sensitive information. Keep local data files out of bug reports.

The optional SQL schema cache is off by default. When enabled, it stores object lists and default ER diagrams in plaintext, including table and column names, types and relationships. The cache excludes table rows, SQL text, DDL and credentials. Entries are reused for up to 24 hours, with a 32 MiB total limit. Reconnecting fetches fresh metadata alongside the preview. Disable the cache to clear it.

## Optional AI

Choose **Settings → AI providers** to configure an OpenAI-compatible endpoint, Anthropic, Gemini or Ollama. The assistant can send messages and selected schema information to the provider. Read-only tool results can return to the model even when sending sample rows is disabled. Generating INSERT statements from selected rows also sends their contents. Check permissions and provider terms before using real data. Use a limited database account, inspect every write proposal and monitor usage.

If you need help, [open an issue](https://github.com/yanQAQ/dbharbor-macos/issues/new/choose) with a minimal example and redacted screenshots.
