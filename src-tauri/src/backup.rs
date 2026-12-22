//! 外部备份入口：SQLite 原生在线热备 / `sqlite3 .dump`，以及 PostgreSQL（`pg_dump`）与
//! MySQL / MariaDB（`mysqldump` / `mariadb-dump`）外部备份命令构造与执行。
//!
//! 安全边界：
//! 1. **严格只读**：本模块只从数据库读取并导出到本地文件，绝不向数据库写入；因此只读与可写连接均可使用。
//!    恢复备份不在这里代劳（外部命令行直接写库会绕过安全闸门），界面给出官方命令行恢复指引。
//! 2. **凭据隔离**：密码绝不进入命令行参数（`argv`）、命令预览或报错信息。PostgreSQL 通过子进程环境变量
//!    `PGPASSWORD` 传递；MySQL / MariaDB 在 Windows 上使用子进程的 `MYSQL_PWD`，在 Unix 上通过本机临时目录内 `0700` 私有目录下的 `0600` 权限 `--defaults-file`
//!    （或同时含单双引号时退回 `--no-defaults` + `MYSQL_PWD`）传递并在结束时清零删除；子进程标准错误在返回前会再次脱敏密码原文。
//! 3. **原子落盘与权限**：在目标父目录下临时写入，再原子替换或硬链接到目标路径。Unix 使用 0700 目录和 0600 文件，Windows 继承目录权限；
//!    失败或超时立即清理临时目录，不留半截文件；禁止覆盖源 SQLite 数据库文件自身及其 WAL/SHM/Journal 文件。
//! 4. **零 shell 执行**：直接以参数数组启动可执行文件，绝不经过 `sh -c`；拒绝参数注入（如以 `-` 开头的库/表名）与非法路径。

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::Local;
use serde::{Deserialize, Serialize};

use crate::{
    copy::is_system_schema,
    drivers::{
        endpoint::{host_without_brackets, Secrets, ServerTarget, SslMode},
        net::tunnel::{Tunnel, TunnelSpec},
        DbDriver, Dialect, ObjectKind,
    },
    error::{AppError, ErrorCode},
    file_paths::{is_absolute_file_path, points_to_sqlite_source},
    vault::{ConnectionConfig, ConnectionService, ConnectionTarget},
};

/// 备份超时上下限（秒）。
pub const MIN_TIMEOUT_SECS: u64 = 10;
pub const MAX_TIMEOUT_SECS: u64 = 3_600;
pub const DEFAULT_TIMEOUT_SECS: u64 = 300;
/// 最多允许单次勾选这么多模式或表过滤，防止命令行过长。
const MAX_FILTER_ITEMS: usize = 200;
/// 子进程 stderr 截断上限（字节），防异常工具刷屏撑爆内存。
const MAX_STDERR_BYTES: usize = 64 * 1024;
/// 探测工具版本时的超时上限。
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// 备份引擎种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupEngine {
    /// SQLite 内置在线热备（`VACUUM INTO`，无需任何外部命令行工具）。
    SqliteBuiltin,
    /// 外部 `sqlite3` 命令行（`-readonly ... .dump` 导出 SQL 文本）。
    SqliteCli,
    /// PostgreSQL 官方 `pg_dump`。
    PgDump,
    /// MySQL 官方 `mysqldump`。
    #[serde(rename = "mysqldump")]
    MysqlDump,
    /// MariaDB 官方 `mariadb-dump`。
    MariadbDump,
}

/// 备份输出格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupFormat {
    /// SQLite 单文件热备（`.db`）。
    SqliteDb,
    /// 可移植 SQL 文本脚本（`.sql`）。
    Sql,
    /// PostgreSQL 自定义压缩归档（`pg_dump --format=custom`，`.dump`）。
    PgCustom,
}

/// 备份内容范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupContent {
    #[default]
    Both,
    SchemaOnly,
    DataOnly,
}

/// 探测到的本地可用工具。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedTool {
    pub engine: BackupEngine,
    pub name: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// 打开外部备份对话框时的环境探测与可选范围。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupEnvironment {
    pub dialect: String,
    pub connection_name: String,
    pub database_name: String,
    pub available_databases: Vec<String>,
    pub available_schemas: Vec<String>,
    pub available_tables: Vec<String>,
    pub detected_tools: Vec<DetectedTool>,
    pub recommended_engine: BackupEngine,
    pub default_file_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_hint: Option<String>,
    pub uses_ssh: bool,
    pub ssl_mode: String,
    pub warnings: Vec<String>,
}

/// 预览或执行外部备份的请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupRequest {
    pub connection_id: String,
    pub engine: BackupEngine,
    /// 用户手选的可执行文件绝对路径；留空时使用自动探测结果。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_path: Option<String>,
    pub format: BackupFormat,
    #[serde(default)]
    pub content: BackupContent,
    /// 服务型连接未固定默认库时，用户选定要备份的数据库名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// PostgreSQL 可选模式过滤。
    #[serde(default)]
    pub schemas: Vec<String>,
    /// 可选表过滤（PG / MySQL / MariaDB）。
    #[serde(default)]
    pub tables: Vec<String>,
    /// PostgreSQL：`--no-owner --no-privileges`。
    #[serde(default = "default_true")]
    pub no_owner: bool,
    /// MySQL / MariaDB：`--single-transaction`。
    #[serde(default = "default_true")]
    pub single_transaction: bool,
    /// MySQL / MariaDB：`--routines --triggers`。
    #[serde(default = "default_true")]
    pub include_routines: bool,
    /// 输出文件绝对路径（预览时可为空字符串，生成占位文件名）。
    #[serde(default)]
    pub output_path: String,
    /// 目标文件已存在时是否允许覆盖（需由保存对话框确认）。
    #[serde(default)]
    pub overwrite: bool,
    /// 超时秒数（默认 300，范围 10..=3600；用 i64 接收以便负数返回受控校验错误而非 Serde 英文报错）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<i64>,
}

fn default_true() -> bool {
    true
}

/// 备份命令预览（不写库、不写盘、不碰钥匙串）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupPreview {
    pub engine: BackupEngine,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_path: Option<String>,
    pub tool_available: bool,
    pub command_preview: String,
    pub secret_note: String,
    pub warnings: Vec<String>,
    pub suggested_extension: String,
}

/// 备份执行成功报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupReport {
    pub path: String,
    pub engine: BackupEngine,
    pub format: BackupFormat,
    pub bytes: u64,
    pub duration_ms: u64,
    pub command_preview: String,
    pub warnings: Vec<String>,
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

fn io_err(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Io, message)
}

/// PATH 和当前平台常用的工具目录（仅做只读 `stat`，绝不替用户安装）。
fn search_directories() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path_var).filter(|dir| dir.is_absolute()));
    }
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        dirs.extend(windows_tool_dirs(&root));
    }
    #[cfg(unix)]
    for extra in [
        "/opt/homebrew/bin",
        "/opt/homebrew/opt/libpq/bin",
        "/opt/homebrew/opt/postgresql@17/bin",
        "/opt/homebrew/opt/postgresql@16/bin",
        "/opt/homebrew/opt/postgresql@15/bin",
        "/opt/homebrew/opt/mysql-client/bin",
        "/opt/homebrew/opt/mariadb/bin",
        "/usr/local/bin",
        "/usr/local/opt/libpq/bin",
        "/usr/local/opt/mysql-client/bin",
        "/usr/local/mysql/bin",
        "/Applications/Postgres.app/Contents/Versions/latest/bin",
        "/usr/bin",
    ] {
        let candidate = PathBuf::from(extra);
        if !dirs.contains(&candidate) {
            dirs.push(candidate);
        }
    }
    dirs
}

// 常见安装包将版本号放在目录名中。限制在 Program Files 下的已知产品目录。
#[cfg(windows)]
fn windows_tool_dirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![root.join("SQLite")];
    for (parent, prefix) in [
        (root.join("PostgreSQL"), ""),
        (root.join("MySQL"), "MySQL Server "),
        (root.to_owned(), "MariaDB "),
    ] {
        let Ok(entries) = fs::read_dir(parent) else {
            continue;
        };
        let mut versions = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let version = name.to_str()?.strip_prefix(prefix)?;
                let parts = version
                    .split('.')
                    .map(str::parse::<u32>)
                    .collect::<Result<Vec<_>, _>>()
                    .ok()?;
                Some((parts, entry.path().join("bin")))
            })
            .collect::<Vec<_>>();
        versions.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        dirs.extend(versions.into_iter().map(|(_, dir)| dir));
    }
    dirs
}

/// 判断路径指向的是否是可执行普通文件。
pub(crate) fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(windows)]
    {
        // 批处理脚本会经 cmd.exe 解释，备份只允许直接执行 .exe。
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case(std::ffi::OsStr::new("exe")))
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// 在常用搜索目录里找给定可执行文件名。
fn find_in_search_dirs(binary_name: &str) -> Option<PathBuf> {
    let name = format!("{binary_name}{}", std::env::consts::EXE_SUFFIX);
    for dir in search_directories() {
        let candidate = dir.join(&name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// 终止子进程（在 Unix 上同时清理其整个进程组，防止孙进程继续持有管道或端口）。
fn kill_child_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id();
        let _ = Command::new("/bin/kill")
            .args(["-KILL", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Unix 使用独立进程组，Windows 避免探测和备份时弹出控制台。
fn configure_child_process(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(any(unix, windows)))]
    let _ = cmd;
}

/// 以极短超时探测外部工具的版本第一行（失败时静默返回 `None`，不阻断界面）。
/// 先起独立线程并行排空 stdout/stderr，避免 >64KB 管道缓冲死锁，且清理进程环境与进程组。
fn probe_version(path: &Path) -> Option<String> {
    let mut cmd = Command::new(path);
    clean_child_env(&mut cmd);
    configure_child_process(&mut cmd);
    let mut child = cmd
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let stdout_handle = child
        .stdout
        .take()
        .map(|r| std::thread::spawn(move || drain_capped(r, 4096)));
    let stderr_handle = child
        .stderr
        .take()
        .map(|r| std::thread::spawn(move || drain_capped(r, 4096)));

    let deadline = Instant::now() + VERSION_PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_child_tree(&mut child);
                    return None;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            Err(_) => {
                kill_child_tree(&mut child);
                return None;
            }
        }
    }
    let stdout_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stdout_text = String::from_utf8_lossy(&stdout_bytes);
    let source = if stdout_text.trim().is_empty() {
        String::from_utf8_lossy(&stderr_bytes)
    } else {
        stdout_text
    };
    source
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.chars().take(120).collect())
}

/// 探测某方言下可用的备份工具列表。
pub fn detect_tools(dialect: Dialect) -> Vec<DetectedTool> {
    let mut tools = Vec::new();
    match dialect {
        Dialect::Sqlite => {
            tools.push(DetectedTool {
                engine: BackupEngine::SqliteBuiltin,
                name: "内置在线热备（VACUUM INTO）".to_string(),
                path: "内置".to_string(),
                version: Some(format!("SQLite {}", rusqlite::version())),
            });
            if let Some(path) = find_in_search_dirs("sqlite3") {
                let version = probe_version(&path);
                tools.push(DetectedTool {
                    engine: BackupEngine::SqliteCli,
                    name: "sqlite3".to_string(),
                    path: path.to_string_lossy().into_owned(),
                    version,
                });
            }
        }
        Dialect::Postgres => {
            if let Some(path) = find_in_search_dirs("pg_dump") {
                let version = probe_version(&path);
                tools.push(DetectedTool {
                    engine: BackupEngine::PgDump,
                    name: "pg_dump".to_string(),
                    path: path.to_string_lossy().into_owned(),
                    version,
                });
            }
        }
        Dialect::Mysql => {
            if let Some(path) = find_in_search_dirs("mysqldump") {
                let version = probe_version(&path);
                tools.push(DetectedTool {
                    engine: BackupEngine::MysqlDump,
                    name: "mysqldump".to_string(),
                    path: path.to_string_lossy().into_owned(),
                    version,
                });
            }
            if let Some(path) = find_in_search_dirs("mariadb-dump") {
                let version = probe_version(&path);
                tools.push(DetectedTool {
                    engine: BackupEngine::MariadbDump,
                    name: "mariadb-dump".to_string(),
                    path: path.to_string_lossy().into_owned(),
                    version,
                });
            }
        }
        Dialect::Mssql => {}
    }
    tools
}

/// 校验用户手动指定的可执行文件路径。
pub fn validate_binary_path(raw: &str) -> Result<PathBuf, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid("请选择备份工具的可执行文件路径"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(invalid("可执行文件路径不能包含换行或控制字符"));
    }
    let path = Path::new(trimmed);
    if !is_absolute_file_path(path) {
        return Err(invalid("备份工具路径必须是绝对路径"));
    }
    if !path.exists() {
        return Err(invalid(format!("找不到指定的备份工具：{trimmed}")));
    }
    if path.is_dir() {
        return Err(invalid(format!(
            "「{trimmed}」是一个文件夹，不是可执行文件"
        )));
    }
    if !is_executable_file(path) {
        return Err(invalid(format!(
            "「{trimmed}」没有可执行权限，请选择正确的命令行工具"
        )));
    }
    Ok(path.to_path_buf())
}

/// 校验备份输出文件路径：必须是绝对路径、父目录存在、不是目录、未允许覆盖时不覆盖已有文件或符号链接，
/// 且绝不允许覆盖 SQLite 源数据库文件自身及其 WAL / SHM / Journal 伴随文件。
pub fn validate_output_path(
    raw: &str,
    overwrite: bool,
    source_sqlite_path: Option<&Path>,
) -> Result<PathBuf, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid("请选择备份文件的保存位置"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(invalid("保存路径不能包含换行或控制字符"));
    }
    if trimmed.ends_with('/') || trimmed.ends_with('\\') {
        return Err(invalid("保存位置是一个文件夹，请指定文件名"));
    }
    let path = Path::new(trimmed);
    if !is_absolute_file_path(path) {
        return Err(invalid("备份文件保存位置必须是绝对路径"));
    }
    let Some(file_name) = path.file_name().filter(|n| !n.is_empty()) else {
        return Err(invalid("保存位置不像一个有效的文件名"));
    };
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| invalid("保存位置缺少父目录"))?;
    if !parent.is_dir() {
        return Err(invalid("保存位置的文件夹不存在"));
    }
    if path.is_dir() {
        return Err(invalid("保存位置是一个文件夹，请指定文件名"));
    }
    // 用 symlink_metadata 同时拦住指向不存在目标的悬空符号链接与非普通特殊文件（FIFO/设备/套接字）
    if let Ok(meta) = path.symlink_metadata() {
        if !overwrite {
            return Err(invalid(
                "该位置已存在同名文件。若确认替换，请在保存对话框中重新确认",
            ));
        }
        let ft = meta.file_type();
        if !ft.is_file() && !ft.is_symlink() {
            return Err(invalid(
                "保存位置指向特殊文件（设备 / 管道 / 套接字），不能覆盖",
            ));
        }
    }

    if let Some(src) = source_sqlite_path {
        if points_to_sqlite_source(path, parent, file_name, src) {
            return Err(invalid(
                "备份文件不能保存到源 SQLite 数据库自身（或其 WAL / SHM / Journal 文件），请换一个文件名",
            ));
        }
    }

    Ok(path.to_path_buf())
}

/// 校验超时秒数。
pub fn validate_timeout(secs: Option<i64>) -> Result<Duration, AppError> {
    let value = secs.unwrap_or(DEFAULT_TIMEOUT_SECS as i64);
    let min = MIN_TIMEOUT_SECS as i64;
    let max = MAX_TIMEOUT_SECS as i64;
    if !(min..=max).contains(&value) {
        return Err(invalid(format!(
            "超时时间必须在 {MIN_TIMEOUT_SECS} 到 {MAX_TIMEOUT_SECS} 秒之间"
        )));
    }
    Ok(Duration::from_secs(value as u64))
}

/// 校验传给外部命令行工具的库名 / 模式名 / 表名：防参数注入（禁止 `-` 开头与控制字符）。
fn check_cli_name(what: &str, name: &str) -> Result<String, AppError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(invalid(format!("{what}不能为空")));
    }
    if trimmed.chars().count() > 255 {
        return Err(invalid(format!("{what}不能超过 255 个字符")));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(invalid(format!("{what}不能包含换行或控制字符")));
    }
    if trimmed.starts_with('-') {
        return Err(invalid(format!("{what}「{trimmed}」不能以短横线（-）开头")));
    }
    Ok(trimmed.to_string())
}

/// PostgreSQL `pg_dump` 的 `--schema` / `--table` 按模式名和表名精确双引号包裹，避免大小写折叠和通配符误匹配。
fn quote_pg_dump_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn validate_and_quote_pg_table(table: &str) -> Result<String, AppError> {
    match table.split_once('.') {
        Some((schema, name)) => {
            if schema.is_empty() || name.is_empty() {
                return Err(invalid(format!(
                    "表名「{table}」格式不完整（缺少模式名或表名）"
                )));
            }
            if is_system_schema(Dialect::Postgres, schema) {
                return Err(invalid(format!("不支持备份系统模式「{schema}」中的表")));
            }
            Ok(format!(
                "{}.{}",
                quote_pg_dump_ident(schema),
                quote_pg_dump_ident(name)
            ))
        }
        None => Ok(quote_pg_dump_ident(table)),
    }
}

/// SQL 单引号字符串字面量（用于 `VACUUM INTO '...'` 预览）。
fn sql_string_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// POSIX shell 安全引用，仅用于界面展示可复制的命令预览（实际执行不经过 shell）。
pub fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'/' | b'.' | b'_' | b'-' | b':' | b'=' | b'@' | b'+')
        })
    {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', "'\"'\"'"))
}

/// 脱敏子进程报错中的密码原文（同时脱敏转义后的写法），确保无论外部工具怎么回显都不泄漏密钥。
pub fn scrub_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "〈口令已隐藏〉");
        }
    }
    out
}

/// 生成默认建议文件名（仅保留安全字符，附带本地日期）。
pub fn default_backup_file_name(base: &str, ext: &str) -> String {
    let stem: String = base
        .trim()
        .trim_end_matches(".db")
        .trim_end_matches(".sqlite")
        .trim_end_matches(".sqlite3")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') || !c.is_ascii() {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let stem = if stem.is_empty() || stem.starts_with('.') {
        "backup".to_string()
    } else {
        stem
    };
    let date = Local::now().format("%Y%m%d");
    format!("{stem}-{date}.{ext}")
}

/// 校验引擎与连接方言、输出格式、内容范围的组合是否合法。
pub fn validate_request_shape(
    dialect: Dialect,
    req: &BackupRequest,
) -> Result<&'static str, AppError> {
    let _ = validate_timeout(req.timeout_secs)?;
    if req.schemas.len() > MAX_FILTER_ITEMS {
        return Err(invalid(format!("一次最多勾选 {MAX_FILTER_ITEMS} 个模式")));
    }
    if req.tables.len() > MAX_FILTER_ITEMS {
        return Err(invalid(format!("一次最多勾选 {MAX_FILTER_ITEMS} 张表")));
    }
    match (dialect, req.engine) {
        (Dialect::Sqlite, BackupEngine::SqliteBuiltin) => {
            if req.format != BackupFormat::SqliteDb {
                return Err(invalid("SQLite 内置在线热备只支持导出 .db 数据库文件格式"));
            }
            if req.content != BackupContent::Both {
                return Err(invalid(
                    "SQLite 内置在线热备始终备份完整数据库（含结构与数据）",
                ));
            }
            if !req.schemas.is_empty() || !req.tables.is_empty() {
                return Err(invalid("SQLite 内置在线热备只支持整库备份，不支持按表过滤"));
            }
            if req
                .binary_path
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            {
                return Err(invalid("内置在线热备不需要指定外部可执行文件路径"));
            }
            Ok("db")
        }
        (Dialect::Sqlite, BackupEngine::SqliteCli) => {
            if req.format != BackupFormat::Sql {
                return Err(invalid("sqlite3 命令行导出只支持 SQL 脚本（.sql）格式"));
            }
            if req.content != BackupContent::Both {
                return Err(invalid("sqlite3 .dump 始终导出完整数据库的结构与数据"));
            }
            if !req.schemas.is_empty() || !req.tables.is_empty() {
                return Err(invalid("sqlite3 .dump 只支持整库导出，不支持按表过滤"));
            }
            Ok("sql")
        }
        (Dialect::Postgres, BackupEngine::PgDump) => {
            let ext = match req.format {
                BackupFormat::Sql => "sql",
                BackupFormat::PgCustom => "dump",
                BackupFormat::SqliteDb => {
                    return Err(invalid(
                        "PostgreSQL 不支持 SQLite 文件格式，请选择 SQL 或自定义归档",
                    ));
                }
            };
            if !req.schemas.is_empty() && !req.tables.is_empty() {
                return Err(invalid("请单独按模式过滤或按表过滤，不要同时勾选两项"));
            }
            Ok(ext)
        }
        (Dialect::Mysql, BackupEngine::MysqlDump | BackupEngine::MariadbDump) => {
            if req.format != BackupFormat::Sql {
                return Err(invalid(
                    "MySQL / MariaDB 外部备份只支持 SQL 脚本（.sql）格式",
                ));
            }
            if !req.schemas.is_empty() {
                return Err(invalid(
                    "MySQL / MariaDB 请直接选择目标数据库或表，不使用模式过滤",
                ));
            }
            Ok("sql")
        }
        _ => Err(invalid("所选备份工具与当前连接的数据库类型不匹配")),
    }
}

/// 拼好可执行计划（纯函数，可用于预览与真实执行）。
///
/// `connect_endpoint`：实际连的 `(host, port)`；当走 SSH 隧道时为 `("127.0.0.1", local_port)`，
/// 而 PostgreSQL 会通过 `PGHOSTADDR=127.0.0.1` + `--host=<原主机>` 保留 TLS 主机名核对。
#[derive(Debug, Clone)]
pub(crate) struct BackupPlan {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// 当 `stdout_to_file` 为真时（如 `sqlite3 .dump`），由执行器把 stdout 写入目标临时文件。
    pub stdout_to_file: bool,
    /// MySQL / MariaDB 是否需要把 `--defaults-file`（或无密码/双引号冲突时的 `--no-defaults`）插在参数最前面。
    pub needs_mysql_defaults_file: bool,
    pub command_preview: String,
    pub secret_note: String,
    pub warnings: Vec<String>,
    pub suggested_extension: String,
}

/// 判断是否应按 MariaDB 风格拼 SSL 选项。
fn is_mariadb_flavor(engine: BackupEngine, binary: Option<&Path>, version: Option<&str>) -> bool {
    if engine == BackupEngine::MariadbDump {
        return true;
    }
    if let Some(name) = binary.and_then(|p| p.file_name()).and_then(|n| n.to_str()) {
        if name.to_ascii_lowercase().contains("mariadb") {
            return true;
        }
    }
    version.is_some_and(|v| v.to_ascii_lowercase().contains("mariadb"))
}

fn ssl_mode_label(mode: SslMode) -> &'static str {
    match mode {
        SslMode::Disabled => "disabled",
        SslMode::Preferred => "preferred",
        SslMode::Required => "required",
        SslMode::CustomCa => "custom_ca",
    }
}

fn install_hint_for(dialect: Dialect) -> Option<String> {
    match dialect {
        Dialect::Postgres if cfg!(windows) => Some("未检测到 pg_dump.exe。请安装 PostgreSQL 命令行工具，将 bin 目录加入 PATH 或点「选择程序…」指定文件。".into()),
        Dialect::Mysql if cfg!(windows) => Some("未检测到 mysqldump.exe 或 mariadb-dump.exe。请安装 MySQL 或 MariaDB 客户端，将 bin 目录加入 PATH 或点「选择程序…」指定文件。".into()),
        Dialect::Sqlite => None,
        Dialect::Postgres => Some(
            "未在系统 PATH 或常用 Homebrew 目录检测到 pg_dump。可使用 `brew install libpq`（安装后位于 /opt/homebrew/opt/libpq/bin/pg_dump）或安装 Postgres.app，再点「选择程序…」指定路径。"
                .to_string(),
        ),
        Dialect::Mysql => Some(
            "未在系统 PATH 或常用 Homebrew 目录检测到 mysqldump / mariadb-dump。可使用 `brew install mysql-client`（或 `brew install mariadb`）安装后点「选择程序…」指定路径。"
                .to_string(),
        ),
        Dialect::Mssql => None,
    }
}

fn backup_dialect(config: &ConnectionConfig) -> Result<Dialect, AppError> {
    match config.sql_dialect() {
        Some(Dialect::Mssql) => Err(invalid(
            "SQL Server 暂不支持通过外部命令行导出本地备份文件（请使用 T-SQL BACKUP DATABASE 或 sqlcmd / Azure Data Studio）",
        )),
        Some(dialect) => Ok(dialect),
        None => Err(invalid(format!(
            "外部备份目前仅支持 SQLite / MySQL / PostgreSQL，暂不支持 {}",
            config.kind_label()
        ))),
    }
}

/// 构造备份执行计划与命令预览（纯计算；不碰钥匙串、不写文件）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_backup_plan(
    config: &ConnectionConfig,
    active_database: Option<&str>,
    req: &BackupRequest,
    resolved_binary: Option<&Path>,
    binary_version: Option<&str>,
    output_display_path: &str,
    actual_output_path: &Path,
    tunnel_addr: Option<(&str, u16)>,
) -> Result<BackupPlan, AppError> {
    let dialect = backup_dialect(config)?;
    let ext = validate_request_shape(dialect, req)?;
    let mut warnings = Vec::new();

    match &config.target {
        ConnectionTarget::Redis(_) => Err(invalid("外部备份暂不支持 Redis 数据源")),
        ConnectionTarget::Mongo { .. } => Err(invalid("外部备份暂不支持 MongoDB 数据源")),
        ConnectionTarget::Mssql(_) => {
            Err(invalid("SQL Server 暂不支持通过外部命令行导出本地备份文件"))
        }
        ConnectionTarget::Sqlite { path: src_path } => {
            if req.engine == BackupEngine::SqliteBuiltin {
                let preview = format!(
                    "-- 内置 SQLite 在线热备（只读打开源库）\nVACUUM INTO {};",
                    sql_string_literal(output_display_path)
                );
                return Ok(BackupPlan {
                    program: PathBuf::new(),
                    args: Vec::new(),
                    env: Vec::new(),
                    stdout_to_file: false,
                    needs_mysql_defaults_file: false,
                    command_preview: preview,
                    secret_note: "SQLite 本地文件备份无需密码。".to_string(),
                    warnings,
                    suggested_extension: ext.to_string(),
                });
            }
            let bin = resolved_binary
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("sqlite3"));
            let args = vec![
                "-readonly".to_string(),
                src_path.clone(),
                ".dump".to_string(),
            ];
            let preview = format!(
                "{} -readonly {} .dump > {}",
                shell_quote(&bin.to_string_lossy()),
                shell_quote(src_path),
                shell_quote(output_display_path)
            );
            Ok(BackupPlan {
                program: bin,
                args,
                env: Vec::new(),
                stdout_to_file: true,
                needs_mysql_defaults_file: false,
                command_preview: preview,
                secret_note: "SQLite 本地文件备份无需密码。".to_string(),
                warnings,
                suggested_extension: ext.to_string(),
            })
        }
        ConnectionTarget::Postgres(server) => {
            let db = resolve_pg_database(server, active_database, req.database.as_deref())?;
            let bin = resolved_binary
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("pg_dump"));
            let real_host = host_without_brackets(&server.host);
            let mut args = Vec::new();
            let mut env = Vec::new();

            if let Some((local_host, local_port)) = tunnel_addr {
                // 通过 PGHOSTADDR 连本机 SSH 隧道端口，--host 保留远端主机名以维持 TLS verify-full 证书核对
                args.push(format!("--host={real_host}"));
                args.push(format!("--port={local_port}"));
                env.push(("PGHOSTADDR".to_string(), local_host.to_string()));
            } else {
                args.push(format!("--host={real_host}"));
                args.push(format!("--port={}", server.port));
            }
            if !server.user.trim().is_empty() {
                args.push(format!("--username={}", server.user.trim()));
            }
            args.push(match req.format {
                BackupFormat::Sql => "--format=plain".to_string(),
                BackupFormat::PgCustom => "--format=custom".to_string(),
                BackupFormat::SqliteDb => unreachable!("validate_request_shape 已拦截"),
            });
            match req.content {
                BackupContent::Both => {}
                BackupContent::SchemaOnly => args.push("--schema-only".to_string()),
                BackupContent::DataOnly => args.push("--data-only".to_string()),
            }
            if req.no_owner {
                args.push("--no-owner".to_string());
                args.push("--no-privileges".to_string());
            }
            for schema in &req.schemas {
                let clean = check_cli_name("模式名", schema)?;
                if is_system_schema(Dialect::Postgres, &clean) {
                    return Err(invalid(format!("不支持备份系统模式「{clean}」")));
                }
                args.push(format!("--schema={}", quote_pg_dump_ident(&clean)));
            }
            for table in &req.tables {
                let clean = check_cli_name("表名", table)?;
                args.push(format!("--table={}", validate_and_quote_pg_table(&clean)?));
            }
            args.push(format!("--dbname={db}"));

            // TLS 环境映射（与驱动 SslMode 同口径）
            let pg_sslmode = match server.ssl.mode {
                SslMode::Disabled => "disable",
                SslMode::Preferred => "prefer",
                SslMode::Required => "verify-full",
                SslMode::CustomCa => "verify-full",
            };
            env.push(("PGSSLMODE".to_string(), pg_sslmode.to_string()));
            let mut env_prefix = vec![format!("PGSSLMODE={pg_sslmode}")];
            if server.ssl.mode == SslMode::CustomCa {
                if let Some(ca) = server.ssl.ca_file.as_deref().filter(|s| !s.is_empty()) {
                    env.push(("PGSSLROOTCERT".to_string(), ca.to_string()));
                    env_prefix.push(format!("PGSSLROOTCERT={}", shell_quote(ca)));
                }
            }
            if server.ssh.is_some() && tunnel_addr.is_none() {
                warnings.push(
                    "该连接启用了 SSH 隧道：执行备份时应用会自动建立临时本地隧道并通过 PGHOSTADDR 转发，保留远端主机名用于 TLS 校验"
                        .to_string(),
                );
            }

            let mut preview_args = vec![shell_quote(&bin.to_string_lossy())];
            for a in &args {
                preview_args.push(shell_quote(a));
            }
            preview_args.push(shell_quote(&format!("--file={output_display_path}")));

            args.push(format!("--file={}", actual_output_path.to_string_lossy()));

            Ok(BackupPlan {
                program: bin,
                args,
                env,
                stdout_to_file: false,
                needs_mysql_defaults_file: false,
                command_preview: format!("{} {}", env_prefix.join(" "), preview_args.join(" ")),
                secret_note:
                    "数据库密码仅通过子进程环境变量 PGPASSWORD 传递，不进入命令行参数、预览或日志。"
                        .to_string(),
                warnings,
                suggested_extension: ext.to_string(),
            })
        }
        ConnectionTarget::Mysql(server) => {
            let db = resolve_mysql_database(server, active_database, req.database.as_deref())?;
            let default_name = if req.engine == BackupEngine::MariadbDump {
                "mariadb-dump"
            } else {
                "mysqldump"
            };
            let bin = resolved_binary
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from(default_name));
            let mariadb = is_mariadb_flavor(req.engine, resolved_binary, binary_version);

            let (connect_host, connect_port) = match tunnel_addr {
                Some((h, p)) => (h.to_string(), p),
                None => (host_without_brackets(&server.host).to_string(), server.port),
            };

            let mut args = vec![
                "--protocol=TCP".to_string(),
                format!("--host={connect_host}"),
                format!("--port={connect_port}"),
            ];
            if !server.user.trim().is_empty() {
                args.push(format!("--user={}", server.user.trim()));
            }
            args.push("--default-character-set=utf8mb4".to_string());
            args.push("--hex-blob".to_string());

            if req.single_transaction && req.content != BackupContent::SchemaOnly {
                args.push("--single-transaction".to_string());
            }
            match req.content {
                BackupContent::Both => {}
                BackupContent::SchemaOnly => args.push("--no-data".to_string()),
                BackupContent::DataOnly => args.push("--no-create-info".to_string()),
            }
            if req.include_routines
                && req.content != BackupContent::DataOnly
                && req.tables.is_empty()
            {
                args.push("--routines".to_string());
                args.push("--triggers".to_string());
            }

            // SSL 参数按 MySQL vs MariaDB 客户端各自写法
            if mariadb {
                match server.ssl.mode {
                    SslMode::Disabled => args.push("--skip-ssl".to_string()),
                    SslMode::Preferred => {
                        args.push("--ssl".to_string());
                        args.push("--ssl-verify-server-cert=0".to_string());
                    }
                    SslMode::Required => {
                        args.push("--ssl".to_string());
                        args.push("--ssl-verify-server-cert".to_string());
                    }
                    SslMode::CustomCa => {
                        args.push("--ssl".to_string());
                        args.push("--ssl-verify-server-cert".to_string());
                        if let Some(ca) = server.ssl.ca_file.as_deref().filter(|s| !s.is_empty()) {
                            args.push(format!("--ssl-ca={ca}"));
                        }
                    }
                }
            } else {
                match server.ssl.mode {
                    SslMode::Disabled => args.push("--ssl-mode=DISABLED".to_string()),
                    SslMode::Preferred => args.push("--ssl-mode=PREFERRED".to_string()),
                    SslMode::Required => args.push("--ssl-mode=VERIFY_IDENTITY".to_string()),
                    SslMode::CustomCa => {
                        args.push("--ssl-mode=VERIFY_IDENTITY".to_string());
                        if let Some(ca) = server.ssl.ca_file.as_deref().filter(|s| !s.is_empty()) {
                            args.push(format!("--ssl-ca={ca}"));
                        }
                    }
                }
            }

            if server.ssh.is_some() {
                if matches!(server.ssl.mode, SslMode::Required | SslMode::CustomCa) {
                    warnings.push(
                        "该连接同时启用了 SSH 隧道与严格 TLS 主机名校验：mysqldump / mariadb-dump 经本机 127.0.0.1 转发时无法单独指定 TLS 主机名，可能触发证书主机名不匹配（不会自动降级校验）"
                            .to_string(),
                    );
                } else if tunnel_addr.is_none() {
                    warnings.push(
                        "该连接启用了 SSH 隧道：执行备份时应用会自动建立临时本地隧道供备份工具连接"
                            .to_string(),
                    );
                }
            }

            let mut table_names = Vec::with_capacity(req.tables.len());
            for table in &req.tables {
                let clean = check_cli_name("表名", table)?;
                let short = match clean.split_once('.') {
                    Some((prefix, name)) => {
                        if !prefix.eq_ignore_ascii_case(&db) {
                            return Err(invalid(format!(
                                "表「{clean}」不属于当前备份数据库「{db}」，MySQL 一次只能备份单个数据库里的表"
                            )));
                        }
                        check_cli_name("表名", name)?
                    }
                    None => clean,
                };
                table_names.push(short);
            }

            let mut preview_args = vec![shell_quote(&bin.to_string_lossy())];
            for a in &args {
                preview_args.push(shell_quote(a));
            }
            preview_args.push(shell_quote(&format!("--result-file={output_display_path}")));
            preview_args.push("--".to_string());
            preview_args.push(shell_quote(&db));
            for t in &table_names {
                preview_args.push(shell_quote(t));
            }

            args.push(format!(
                "--result-file={}",
                actual_output_path.to_string_lossy()
            ));
            args.push("--".to_string());
            args.push(db);
            args.extend(table_names);

            Ok(BackupPlan {
                program: bin,
                args,
                env: Vec::new(),
                stdout_to_file: false,
                needs_mysql_defaults_file: true,
                command_preview: preview_args.join(" "),
                secret_note: if cfg!(windows) {
                    "数据库密码仅通过子进程环境变量 MYSQL_PWD 传递，不进入命令行参数、预览或日志。"
                } else {
                    "数据库密码通过本机临时目录中的 0600 私有凭据文件（--defaults-file，隔离 ~/.my.cnf）或子进程环境变量传递，结束时立即清零删除，不进入命令行参数、预览或日志。"
                }.to_string(),
                warnings,
                suggested_extension: ext.to_string(),
            })
        }
    }
}

fn resolve_pg_database(
    server: &ServerTarget,
    active_database: Option<&str>,
    requested: Option<&str>,
) -> Result<String, AppError> {
    let raw = requested
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let cfg = server.database.trim();
            (!cfg.is_empty()).then_some(cfg)
        })
        .or_else(|| active_database.map(str::trim).filter(|s| !s.is_empty()))
        .or_else(|| {
            let user = server.user.trim();
            (!user.is_empty()).then_some(user)
        })
        .ok_or_else(|| invalid("请先指定要备份的 PostgreSQL 数据库名"))?;
    let clean = check_cli_name("数据库名", raw)?;
    let lower = clean.to_ascii_lowercase();
    // libpq 的 expand_dbname 会在 --dbname 含 '=' 或以 postgres:// / postgresql:// 开头时把它按连接串解析，
    // 从而覆写 --host / --port / PGSSLMODE 并把 PGPASSWORD 发往别处；这里严格拦截。
    if clean.contains('=')
        || clean.chars().any(char::is_whitespace)
        || lower.starts_with("postgresql://")
        || lower.starts_with("postgres://")
    {
        return Err(invalid(
            "PostgreSQL 数据库名不能包含等号、空白字符或连接串前缀（postgres:// / postgresql://）",
        ));
    }
    Ok(clean)
}

fn resolve_mysql_database(
    server: &ServerTarget,
    active_database: Option<&str>,
    requested: Option<&str>,
) -> Result<String, AppError> {
    let raw = requested
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let cfg = server.database.trim();
            (!cfg.is_empty()).then_some(cfg)
        })
        .or_else(|| active_database.map(str::trim).filter(|s| !s.is_empty()))
        .ok_or_else(|| invalid("请先选择要备份的 MySQL / MariaDB 数据库"))?;
    let clean = check_cli_name("数据库名", raw)?;
    if is_system_schema(Dialect::Mysql, &clean) {
        return Err(invalid(format!("不支持直接备份系统库「{clean}」")));
    }
    Ok(clean)
}

// ---------------------------------------------------------------------------
// 临时工作目录、MySQL 凭据文件与原子落盘
// ---------------------------------------------------------------------------

/// `0700` 私有临时子目录的 RAII 清理守卫（退出时清零可选凭据文件并删掉整个目录）。
struct TempWorkDir {
    dir: PathBuf,
    secret_file: Option<PathBuf>,
}

impl TempWorkDir {
    fn create_in(parent: &Path) -> Result<Self, AppError> {
        let dir = parent.join(format!(
            ".dbharbor-backup-{}",
            uuid::Uuid::new_v4().simple()
        ));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .map_err(|err| io_err(format!("无法在保存位置创建临时目录：{err}")))?;
        }
        #[cfg(not(unix))]
        {
            fs::create_dir(&dir)
                .map_err(|err| io_err(format!("无法在保存位置创建临时目录：{err}")))?;
        }
        Ok(Self {
            dir,
            secret_file: None,
        })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// 写入本机 `0600` 权限的 MySQL `--defaults-file`（与用户输出目录隔离，绝不落入云盘/移动盘）。
    /// 返回 `(文件路径, 写入的转义密码)`；若密码同时含双引号和单引号，返回 `Ok(None)` 改走 `MYSQL_PWD`。
    fn write_mysql_defaults(
        &mut self,
        password: &str,
    ) -> Result<Option<(PathBuf, String)>, AppError> {
        if password.contains('\0') {
            return Err(invalid(
                "数据库密码包含空字符（\\0），无法传递给外部备份工具",
            ));
        }
        // Windows 未设置 Unix 的 0600 权限，复用仅向子进程传递口令的分支，避免明文临时文件。
        if cfg!(windows) {
            return Ok(None);
        }
        let escaped = escape_mysql_option_value(password);
        let quoted = if !escaped.contains('"') {
            format!("\"{escaped}\"")
        } else if !escaped.contains('\'') {
            format!("'{escaped}'")
        } else {
            // MySQL 选项文件不识别 \" 或 \' 转义：同时含双引号与单引号时退回子进程环境变量 MYSQL_PWD + --no-defaults
            return Ok(None);
        };
        let path = self.dir.join("client.cnf");
        let content = format!("[client]\npassword={quoted}\n");
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&path)
            .map_err(|err| io_err(format!("无法创建临时凭据文件：{err}")))?;
        // 打开即登记，哪怕 write_all 中途失败（如磁盘满）Drop 也会清零并删除
        self.secret_file = Some(path.clone());
        file.write_all(content.as_bytes())
            .and_then(|()| file.flush())
            .map_err(|err| io_err(format!("无法写入临时凭据文件：{err}")))?;
        Ok(Some((path, escaped)))
    }
}

impl Drop for TempWorkDir {
    fn drop(&mut self) {
        if let Some(secret) = &self.secret_file {
            if let Ok(meta) = fs::metadata(secret) {
                let zeros = vec![0u8; usize::try_from(meta.len()).unwrap_or(0).min(4096)];
                if let Ok(mut f) = fs::OpenOptions::new().write(true).open(secret) {
                    let _ = f.write_all(&zeros);
                    let _ = f.flush();
                }
            }
            let _ = fs::remove_file(secret);
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// 按 MySQL 官方选项文件规则转义 5 个控制/反斜杠序列（MySQL 不识别 `\"` 或 `\'`，引号由外层选型规避）。
fn escape_mysql_option_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

/// 把临时目录里产出的备份文件设成 `0600` 并安全移到最终目标路径。
fn finalize_output_file(temp_file: &Path, dest: &Path, overwrite: bool) -> Result<u64, AppError> {
    let meta = fs::metadata(temp_file)
        .map_err(|err| io_err(format!("备份工具结束但未生成输出文件：{err}")))?;
    if !meta.is_file() {
        return Err(io_err("备份输出不是普通文件"));
    }
    let bytes = meta.len();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(temp_file, fs::Permissions::from_mode(0o600));
    }
    if overwrite {
        fs::rename(temp_file, dest)
            .map_err(|err| io_err(format!("无法保存备份文件到目标位置：{err}")))?;
    } else {
        // 先用 hard_link 原子阻止覆盖已有文件；仅当目标文件系统明确不支持硬链接（Unsupported）才做兜底
        match fs::hard_link(temp_file, dest) {
            Ok(()) => {
                let _ = fs::remove_file(temp_file);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(invalid(
                    "保存期间目标位置已出现同名文件，未覆盖它；请重新选择保存位置",
                ));
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::Unsupported
                    && dest.symlink_metadata().is_err() =>
            {
                fs::rename(temp_file, dest)
                    .map_err(|err| io_err(format!("无法保存备份文件到目标位置：{err}")))?;
            }
            Err(err) => {
                return Err(io_err(format!("无法保存备份文件到目标位置：{err}")));
            }
        }
    }
    Ok(bytes)
}

/// 核对 `sqlite3 .dump` 的输出尾部：`sqlite3` 遇到坏库或 I/O 错误时仍可能返回退出码 0 并写出
/// `ROLLBACK; -- due to errors`，绝不能把残缺文件搬到目标位置。
fn verify_sqlite_dump_output(temp_file: &Path, stderr_text: &str) -> Result<(), AppError> {
    if !stderr_text.is_empty() {
        return Err(AppError::new(
            ErrorCode::Database,
            format!(
                "sqlite3 导出过程中出现错误：{}",
                stderr_text.chars().take(600).collect::<String>()
            ),
        ));
    }
    let mut file = fs::File::open(temp_file)
        .map_err(|err| io_err(format!("读取 sqlite3 临时导出文件失败：{err}")))?;
    let len = file
        .metadata()
        .map_err(|err| io_err(format!("读取 sqlite3 临时导出文件失败：{err}")))?
        .len();
    let tail_start = len.saturating_sub(4096);
    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(tail_start))
        .map_err(|err| io_err(format!("读取 sqlite3 临时导出文件失败：{err}")))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)
        .map_err(|err| io_err(format!("读取 sqlite3 临时导出文件失败：{err}")))?;
    let tail = String::from_utf8_lossy(&buf);
    if tail.contains("ROLLBACK; -- due to errors")
        || tail.contains("/**** ERROR:")
        || !tail.trim_end().ends_with("COMMIT;")
    {
        return Err(AppError::new(
            ErrorCode::Database,
            "sqlite3 .dump 未正常提交（源库可能损坏、被加密或无法读取），已放弃保存以免写出残缺备份",
        ));
    }
    Ok(())
}

/// 用只读 SQLite 连接执行 `VACUUM INTO ?` 产出完整一致的 `.db` 备份文件，并遵守超时上限。
fn run_sqlite_builtin(
    source_path: &Path,
    dest_path: &Path,
    overwrite: bool,
    timeout: Duration,
) -> Result<u64, AppError> {
    let parent = dest_path
        .parent()
        .ok_or_else(|| invalid("保存位置缺少父目录"))?;
    let work = TempWorkDir::create_in(parent)?;
    let temp_out = work.path("backup.db");
    let temp_str = temp_out
        .to_str()
        .ok_or_else(|| invalid("保存路径包含无法编码的字符"))?;

    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut conn = rusqlite::Connection::open_with_flags(source_path, flags).map_err(|err| {
        AppError::new(
            ErrorCode::Database,
            format!("只读打开 SQLite 源库失败：{err}"),
        )
    })?;
    conn.busy_timeout(timeout.min(Duration::from_secs(10)))
        .map_err(|err| {
            AppError::new(
                ErrorCode::Database,
                format!("设置 SQLite 等待超时失败：{err}"),
            )
        })?;
    let deadline = Instant::now() + timeout;
    conn.progress_handler(1_000, Some(move || Instant::now() >= deadline))
        .map_err(|err| {
            AppError::new(
                ErrorCode::Database,
                format!("设置 SQLite 备份中断回调失败：{err}"),
            )
        })?;
    let exec_res = conn.execute("VACUUM INTO ?", [temp_str]);
    let _ = conn.progress_handler(0, None::<fn() -> bool>);
    if let Err(err) = exec_res {
        if matches!(
            err.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        ) {
            return Err(AppError::new(
                ErrorCode::Timeout,
                format!(
                    "SQLite 在线热备超过 {} 秒未完成，已中断并清理临时文件",
                    timeout.as_secs()
                ),
            ));
        }
        return Err(AppError::new(
            ErrorCode::Database,
            format!("SQLite 在线热备（VACUUM INTO）失败：{err}"),
        ));
    }
    drop(conn);

    finalize_output_file(&temp_out, dest_path, overwrite)
}

/// 构造干净的子进程最小环境，避免宿主机 shell 的 `PGPASSFILE` / `MYSQL_PWD` 等变量干扰。
fn clean_child_env(cmd: &mut Command) {
    cmd.env_clear();
    for key in [
        "PATH",
        "HOME",
        "TMPDIR",
        "TEMP",
        "TMP",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TZ",
        "USER",
        "LOGNAME",
        "SYSTEMROOT",
    ] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
}

/// 读取流直到 EOF，但只在内存里保留前 `limit` 字节，其余继续读完丢弃防管道写端阻塞。
fn drain_capped(mut reader: impl Read, limit: usize) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n) = reader.read(&mut buf) {
        if n == 0 {
            break;
        }
        if kept.len() < limit {
            let take = (limit - kept.len()).min(n);
            kept.extend_from_slice(&buf[..take]);
        }
    }
    kept
}

/// 在阻塞线程执行外部备份命令并严格实施超时、凭据隔离与原子落盘。
fn run_cli_backup(
    plan: &BackupPlan,
    secret_work: &mut TempWorkDir,
    temp_out: &Path,
    dest_path: &Path,
    overwrite: bool,
    timeout: Duration,
    password: Option<&str>,
) -> Result<u64, AppError> {
    let mut cmd = Command::new(&plan.program);
    clean_child_env(&mut cmd);
    configure_child_process(&mut cmd);

    let mut escaped_pw: Option<String> = None;
    if plan.needs_mysql_defaults_file {
        if let Some(pw) = password.filter(|p| !p.is_empty()) {
            match secret_work.write_mysql_defaults(pw)? {
                Some((cnf, esc)) => {
                    escaped_pw = Some(esc);
                    // MySQL / MariaDB 规定 --defaults-file 必须是第一个命令行选项；它同时隔离 ~/.my.cnf
                    cmd.arg(format!("--defaults-file={}", cnf.to_string_lossy()));
                }
                None => {
                    cmd.arg("--no-defaults");
                    cmd.env("MYSQL_PWD", pw);
                }
            }
        } else {
            // 无密码时显式 --no-defaults，避免 ~/.my.cnf / ~/.mylogin.cnf 里的陈旧凭据干扰
            cmd.arg("--no-defaults");
        }
    } else if !plan.stdout_to_file {
        // PostgreSQL：密码仅通过子进程环境变量传递
        if let Some(pw) = password.filter(|p| !p.is_empty()) {
            cmd.env("PGPASSWORD", pw);
        }
    }

    for (k, v) in &plan.env {
        cmd.env(k, v);
    }
    cmd.args(&plan.args);
    cmd.stdin(Stdio::null());
    cmd.stderr(Stdio::piped());

    if plan.stdout_to_file {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts
            .open(temp_out)
            .map_err(|err| io_err(format!("无法创建临时输出文件：{err}")))?;
        cmd.stdout(Stdio::from(file));
    } else {
        cmd.stdout(Stdio::null());
    }

    let mut child = cmd.spawn().map_err(|err| {
        io_err(format!(
            "启动备份工具「{}」失败：{err}",
            plan.program.display()
        ))
    })?;

    let stderr_handle = child
        .stderr
        .take()
        .map(|stderr| std::thread::spawn(move || drain_capped(stderr, MAX_STDERR_BYTES)));

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_child_tree(&mut child);
                    // 不无限阻塞在 stderr_handle.join()，防止异常孙进程阻塞隧道与临时目录清理
                    drop(stderr_handle);
                    return Err(AppError::new(
                        ErrorCode::Timeout,
                        format!(
                            "外部备份超过 {} 秒未完成，已终止子进程并清理临时文件",
                            timeout.as_secs()
                        ),
                    ));
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            Err(err) => {
                kill_child_tree(&mut child);
                drop(stderr_handle);
                return Err(io_err(format!("等待备份进程失败：{err}")));
            }
        }
    };

    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let mut to_scrub: Vec<&str> = Vec::new();
    if let Some(pw) = password {
        to_scrub.push(pw);
    }
    if let Some(esc) = escaped_pw.as_deref() {
        to_scrub.push(esc);
    }
    let stderr_text = scrub_secrets(String::from_utf8_lossy(&stderr_bytes).trim(), &to_scrub);

    if !status.success() {
        let code = status
            .code()
            .map(|c| format!("退出码 {c}"))
            .unwrap_or_else(|| "被信号终止".to_string());
        let detail = if stderr_text.is_empty() {
            String::new()
        } else {
            format!("：{}", stderr_text.chars().take(600).collect::<String>())
        };
        return Err(AppError::new(
            ErrorCode::Database,
            format!("外部备份失败（{code}）{detail}"),
        ));
    }

    if plan.stdout_to_file {
        verify_sqlite_dump_output(temp_out, &stderr_text)?;
    }

    finalize_output_file(temp_out, dest_path, overwrite)
}

// ---------------------------------------------------------------------------
// 面向 Tauri 命令的高层编排（只读内省、命令预览、执行备份）
// ---------------------------------------------------------------------------

async fn inspect_databases_and_schemas(
    session: &dyn DbDriver,
    config: &ConnectionConfig,
) -> Result<(String, Vec<String>, Vec<String>, Vec<String>), AppError> {
    let dialect = backup_dialect(config)?;
    let active_db = session.database_name().await.unwrap_or_default();
    let objects = session.list_objects().await?;
    let tables: Vec<String> = objects
        .into_iter()
        .filter(|o| o.kind == ObjectKind::Table)
        .map(|o| o.name)
        .collect();

    match dialect {
        Dialect::Sqlite => Ok((active_db, Vec::new(), Vec::new(), tables)),
        Dialect::Postgres => {
            let rows = session
                .read_raw(
                    "SELECT nspname FROM pg_namespace \
                     WHERE nspname NOT LIKE 'pg\\_%' ESCAPE '\\' AND nspname <> 'information_schema' \
                       AND has_schema_privilege(nspname, 'USAGE') \
                     ORDER BY nspname",
                    &[],
                    500,
                    false,
                )
                .await?;
            let schemas: Vec<String> = rows
                .rows
                .into_iter()
                .filter_map(|r| r.into_iter().next().and_then(|c| c.value))
                .collect();
            let dbs = if active_db.is_empty() {
                Vec::new()
            } else {
                vec![active_db.clone()]
            };
            Ok((active_db, dbs, schemas, tables))
        }
        Dialect::Mysql => {
            let rows = session.read_raw("SHOW DATABASES", &[], 500, false).await?;
            let dbs: Vec<String> = rows
                .rows
                .into_iter()
                .filter_map(|r| r.into_iter().next().and_then(|c| c.value))
                .filter(|name| !is_system_schema(Dialect::Mysql, name))
                .collect();
            Ok((active_db, dbs, Vec::new(), tables))
        }
        Dialect::Mssql => Err(invalid("SQL Server 暂不支持外部命令行备份")),
    }
}

/// 检查连接的外部备份环境（只读，不碰钥匙串）。
pub async fn inspect(
    connections: &ConnectionService,
    connection_id: &str,
) -> Result<BackupEnvironment, AppError> {
    let config = connections.config_of(connection_id)?;
    let dialect = backup_dialect(&config)?;
    let session = connections.session(connection_id)?;
    let engine_label = session.engine_label();

    let (active_db, available_databases, available_schemas, available_tables) =
        inspect_databases_and_schemas(session.as_ref(), &config).await?;

    let detected_tools = tokio::task::spawn_blocking(move || detect_tools(dialect))
        .await
        .map_err(|_| AppError::internal("探测本地备份工具失败"))?;

    let is_mariadb_server = engine_label.to_ascii_lowercase().contains("mariadb");
    let recommended_engine = match dialect {
        Dialect::Sqlite => BackupEngine::SqliteBuiltin,
        Dialect::Postgres => BackupEngine::PgDump,
        Dialect::Mysql => {
            let has_mariadb = detected_tools
                .iter()
                .any(|t| t.engine == BackupEngine::MariadbDump);
            let has_mysql = detected_tools
                .iter()
                .any(|t| t.engine == BackupEngine::MysqlDump);
            if (is_mariadb_server && (has_mariadb || !has_mysql)) || (has_mariadb && !has_mysql) {
                BackupEngine::MariadbDump
            } else {
                BackupEngine::MysqlDump
            }
        }
        Dialect::Mssql => unreachable!("backup_dialect 已拦截 SQL Server"),
    };

    let (uses_ssh, ssl_mode, mut warnings) = match &config.target {
        ConnectionTarget::Sqlite { .. }
        | ConnectionTarget::Redis(_)
        | ConnectionTarget::Mongo { .. }
        | ConnectionTarget::Mssql(_) => (false, "disabled".to_string(), Vec::new()),
        ConnectionTarget::Postgres(s) | ConnectionTarget::Mysql(s) => {
            let mut w = Vec::new();
            if dialect == Dialect::Mysql
                && s.ssh.is_some()
                && matches!(s.ssl.mode, SslMode::Required | SslMode::CustomCa)
            {
                w.push(
                    "该 MySQL / MariaDB 连接同时启用了 SSH 隧道与严格 TLS 证书主机名校验：外部备份工具经本机端口转发时可能触发主机名不匹配"
                        .to_string(),
                );
            }
            (s.ssh.is_some(), ssl_mode_label(s.ssl.mode).to_string(), w)
        }
    };

    let has_external = detected_tools
        .iter()
        .any(|t| t.engine != BackupEngine::SqliteBuiltin);
    let install_hint = if dialect == Dialect::Sqlite || has_external {
        None
    } else {
        install_hint_for(dialect)
    };
    if dialect == Dialect::Mysql && active_db.is_empty() && available_databases.is_empty() {
        warnings.push("未检测到可备份的非系统数据库".to_string());
    }

    let base_name = if !active_db.is_empty() {
        active_db.as_str()
    } else if let Some(first) = available_databases.first() {
        first.as_str()
    } else {
        config.name.as_str()
    };
    let default_ext = if dialect == Dialect::Sqlite {
        "db"
    } else {
        "sql"
    };
    let default_file_name = default_backup_file_name(base_name, default_ext);

    Ok(BackupEnvironment {
        dialect: crate::copy::dialect_str(dialect).to_string(),
        connection_name: config.name,
        database_name: active_db,
        available_databases,
        available_schemas,
        available_tables,
        detected_tools,
        recommended_engine,
        default_file_name,
        install_hint,
        uses_ssh,
        ssl_mode,
        warnings,
    })
}

fn default_binary_name(engine: BackupEngine) -> Option<&'static str> {
    match engine {
        BackupEngine::SqliteBuiltin => None,
        BackupEngine::SqliteCli => Some("sqlite3"),
        BackupEngine::PgDump => Some("pg_dump"),
        BackupEngine::MysqlDump => Some("mysqldump"),
        BackupEngine::MariadbDump => Some("mariadb-dump"),
    }
}

/// 解析目标引擎对应的可执行路径。
///
/// `allow_version_probe` 在 `preview()` 中恒为 `false`：预览绝不因用户输入而自动执行任意可执行文件
/// （防敲击路径中途误执行外部程序），仅做 `stat` 与可执行权限校验；仅在真正 `run()` 时按需探测 MySQL/MariaDB 变体。
fn resolve_binary(
    req: &BackupRequest,
    allow_version_probe: bool,
) -> Result<(Option<PathBuf>, Option<String>, bool), AppError> {
    if req.engine == BackupEngine::SqliteBuiltin {
        return Ok((None, None, true));
    }
    if let Some(custom) = req
        .binary_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let valid = validate_binary_path(custom)?;
        let version = (allow_version_probe && req.engine == BackupEngine::MysqlDump)
            .then(|| probe_version(&valid))
            .flatten();
        return Ok((Some(valid), version, true));
    }
    if let Some(name) = default_binary_name(req.engine) {
        if let Some(found) = find_in_search_dirs(name) {
            let version = (allow_version_probe && req.engine == BackupEngine::MysqlDump)
                .then(|| probe_version(&found))
                .flatten();
            return Ok((Some(found), version, true));
        }
    }
    Ok((None, None, false))
}

/// 预览外部备份命令（只读，不碰钥匙串、不写磁盘、不执行任何外部进程）。
pub async fn preview(
    connections: &ConnectionService,
    req: BackupRequest,
) -> Result<BackupPreview, AppError> {
    let config = connections.config_of(&req.connection_id)?;
    let dialect = backup_dialect(&config)?;
    let session = connections.session(&req.connection_id)?;
    let ext = validate_request_shape(dialect, &req)?;
    let active_db = session.database_name().await.ok().filter(|s| !s.is_empty());

    let req_for_probe = req.clone();
    let (resolved_bin, version, tool_available) =
        tokio::task::spawn_blocking(move || resolve_binary(&req_for_probe, false))
            .await
            .map_err(|_| AppError::internal("检查备份工具失败"))??;

    let display_out = if req.output_path.trim().is_empty() {
        let base = active_db.as_deref().unwrap_or(&config.name);
        let folder = if cfg!(windows) {
            r"C:\Backups"
        } else {
            "/path/to"
        };
        Path::new(folder)
            .join(default_backup_file_name(base, ext))
            .to_string_lossy()
            .into_owned()
    } else {
        req.output_path.trim().to_string()
    };

    let plan = build_backup_plan(
        &config,
        active_db.as_deref(),
        &req,
        resolved_bin.as_deref(),
        version.as_deref(),
        &display_out,
        Path::new(&display_out),
        None,
    )?;

    Ok(BackupPreview {
        engine: req.engine,
        binary_path: resolved_bin.map(|p| p.to_string_lossy().into_owned()),
        tool_available,
        command_preview: plan.command_preview,
        secret_note: plan.secret_note,
        warnings: plan.warnings,
        suggested_extension: plan.suggested_extension,
    })
}

/// 执行外部备份：只读导出数据库内容到用户指定的本地文件。
pub async fn run(
    connections: &ConnectionService,
    req: BackupRequest,
) -> Result<BackupReport, AppError> {
    let started = Instant::now();
    let config = connections.config_of(&req.connection_id)?;
    let dialect = backup_dialect(&config)?;
    let session = connections.session(&req.connection_id)?;
    let _ = validate_request_shape(dialect, &req)?;
    let timeout = validate_timeout(req.timeout_secs)?;
    let active_db = session.database_name().await.ok().filter(|s| !s.is_empty());

    let source_sqlite = match &config.target {
        ConnectionTarget::Sqlite { path } => Some(PathBuf::from(path)),
        _ => None,
    };
    let dest_path =
        validate_output_path(&req.output_path, req.overwrite, source_sqlite.as_deref())?;

    // SQLite 内置在线热备：直接只读打开源库执行 VACUUM INTO，不碰钥匙串也不起外部进程
    if req.engine == BackupEngine::SqliteBuiltin {
        let src = source_sqlite.ok_or_else(|| invalid("该连接不是 SQLite 数据库"))?;
        let plan = build_backup_plan(
            &config,
            active_db.as_deref(),
            &req,
            None,
            None,
            &dest_path.to_string_lossy(),
            &dest_path,
            None,
        )?;
        let dest_clone = dest_path.clone();
        let overwrite = req.overwrite;
        let bytes = tokio::task::spawn_blocking(move || {
            run_sqlite_builtin(&src, &dest_clone, overwrite, timeout)
        })
        .await
        .map_err(|_| AppError::internal("SQLite 备份线程异常终止"))??;
        return Ok(BackupReport {
            path: dest_path.to_string_lossy().into_owned(),
            engine: req.engine,
            format: req.format,
            bytes,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            command_preview: plan.command_preview,
            warnings: plan.warnings,
        });
    }

    // 外部 CLI 工具路径校验
    let req_for_probe = req.clone();
    let (resolved_bin, version, tool_available) =
        tokio::task::spawn_blocking(move || resolve_binary(&req_for_probe, true))
            .await
            .map_err(|_| AppError::internal("检查备份工具失败"))??;
    let Some(binary) = resolved_bin.filter(|_| tool_available) else {
        let hint =
            install_hint_for(dialect).unwrap_or_else(|| "请先安装对应的命令行备份工具".to_string());
        return Err(AppError::new(ErrorCode::NotFound, hint));
    };

    // 仅服务型数据库需要读钥匙串与按需启动临时 SSH 隧道
    let secrets: Secrets = match &config.target {
        ConnectionTarget::Sqlite { .. }
        | ConnectionTarget::Redis(_)
        | ConnectionTarget::Mongo { .. }
        | ConnectionTarget::Mssql(_) => Secrets::default(),
        ConnectionTarget::Postgres(_) | ConnectionTarget::Mysql(_) => {
            connections.secrets_of(&req.connection_id)?
        }
    };

    let _tunnel: Option<Arc<Tunnel>> = match &config.target {
        ConnectionTarget::Postgres(server) | ConnectionTarget::Mysql(server)
            if server.ssh.is_some() =>
        {
            let spec = TunnelSpec::new(server, &secrets)?;
            Some(Tunnel::start(spec).await?)
        }
        _ => None,
    };
    let tunnel_addr = _tunnel.as_ref().map(|t| (t.local_host(), t.local_port()));

    let parent = dest_path
        .parent()
        .ok_or_else(|| invalid("保存位置缺少父目录"))?
        .to_path_buf();
    // 输出文件放目标同目录私有临时目录以保证原子 rename；凭据文件单独放本机 temp_dir，绝不落入云盘/移动盘
    let out_work = TempWorkDir::create_in(&parent)?;
    let mut secret_work = TempWorkDir::create_in(&std::env::temp_dir())?;
    let temp_out = out_work.path("backup.out");

    let plan = build_backup_plan(
        &config,
        active_db.as_deref(),
        &req,
        Some(&binary),
        version.as_deref(),
        &dest_path.to_string_lossy(),
        &temp_out,
        tunnel_addr.as_ref().map(|(h, p)| (h.as_str(), *p)),
    )?;
    let command_preview = plan.command_preview.clone();
    let warnings = plan.warnings.clone();
    let password = secrets.password.clone();
    let dest_clone = dest_path.clone();
    let overwrite = req.overwrite;

    let bytes = tokio::task::spawn_blocking(move || {
        // 保持 out_work 存活直到 run_cli_backup 完成并清理
        let _keep_out_work = out_work;
        run_cli_backup(
            &plan,
            &mut secret_work,
            &temp_out,
            &dest_clone,
            overwrite,
            timeout,
            password.as_deref(),
        )
    })
    .await
    .map_err(|_| AppError::internal("外部备份线程异常终止"))??;

    Ok(BackupReport {
        path: dest_path.to_string_lossy().into_owned(),
        engine: req.engine,
        format: req.format,
        bytes,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        command_preview,
        warnings,
    })
}

// ---------------------------------------------------------------------------
// 单元测试（含与前端浏览器预览替身对账的钉住样例 + 假外部工具脚本端到端测试）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        drivers::endpoint::{ServerTarget, SshAuth, SshHop, SslSettings},
        vault::{ConnectionInput, ConnectionSecrets, MemorySecrets, SettingsService},
    };

    fn pg_config(ssh: bool, ssl: SslMode) -> ConnectionConfig {
        ConnectionConfig {
            id: "pg1".to_string(),
            name: "PG 主库".to_string(),
            color: None,
            favorite: false,
            read_only: true,
            target: ConnectionTarget::Postgres(ServerTarget {
                host: "db.internal".to_string(),
                port: 5432,
                user: "readonly_app".to_string(),
                database: "shop".to_string(),
                ssl: SslSettings {
                    mode: ssl,
                    ca_file: (ssl == SslMode::CustomCa)
                        .then(|| "/etc/ssl/custom-ca.pem".to_string()),
                },
                ssh: ssh.then(|| SshHop {
                    host: "bastion.internal".to_string(),
                    port: 22,
                    user: "ops".to_string(),
                    auth: SshAuth::Password,
                    host_key: "SHA256:nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8".to_string(),
                    jump: None,
                }),
            }),
            created_at: 0,
        }
    }

    fn mysql_config(ssh: bool, ssl: SslMode) -> ConnectionConfig {
        ConnectionConfig {
            id: "my1".to_string(),
            name: "MySQL 主库".to_string(),
            color: None,
            favorite: false,
            read_only: false,
            target: ConnectionTarget::Mysql(ServerTarget {
                host: "mysql.internal".to_string(),
                port: 3306,
                user: "backup_user".to_string(),
                database: "shop".to_string(),
                ssl: SslSettings {
                    mode: ssl,
                    ca_file: (ssl == SslMode::CustomCa)
                        .then(|| "/etc/ssl/mysql-ca.pem".to_string()),
                },
                ssh: ssh.then(|| SshHop {
                    host: "bastion.internal".to_string(),
                    port: 22,
                    user: "ops".to_string(),
                    auth: SshAuth::Password,
                    host_key: "SHA256:nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8".to_string(),
                    jump: None,
                }),
            }),
            created_at: 0,
        }
    }

    fn sqlite_config(path: &str) -> ConnectionConfig {
        ConnectionConfig {
            id: "sq1".to_string(),
            name: "SQLite".to_string(),
            color: None,
            favorite: false,
            read_only: true,
            target: ConnectionTarget::Sqlite {
                path: path.to_string(),
            },
            created_at: 0,
        }
    }

    fn base_req(connection_id: &str, engine: BackupEngine, format: BackupFormat) -> BackupRequest {
        BackupRequest {
            connection_id: connection_id.to_string(),
            engine,
            binary_path: None,
            format,
            content: BackupContent::Both,
            database: None,
            schemas: Vec::new(),
            tables: Vec::new(),
            no_owner: true,
            single_transaction: true,
            include_routines: true,
            output_path: "/tmp/out.sql".to_string(),
            overwrite: false,
            timeout_secs: None,
        }
    }

    #[test]
    fn build_backup_plan_builds_safe_args_and_never_puts_passwords_in_argv() {
        // PG + SSH + CustomCa：PGHOSTADDR 转发隧道，--host 保持远端主机名
        let pg = pg_config(true, SslMode::CustomCa);
        let mut req = base_req("pg1", BackupEngine::PgDump, BackupFormat::PgCustom);
        req.tables = vec!["public.Orders".to_string()];
        let plan = build_backup_plan(
            &pg,
            Some("shop"),
            &req,
            Some(Path::new("/opt/homebrew/opt/libpq/bin/pg_dump")),
            Some("pg_dump (PostgreSQL) 16.4"),
            "/tmp/shop.dump",
            Path::new("/tmp/work/backup.out"),
            Some(("127.0.0.1", 55432)),
        )
        .unwrap();
        assert!(plan.args.contains(&"--host=db.internal".to_string()));
        assert!(plan.args.contains(&"--port=55432".to_string()));
        assert!(plan.args.contains(&"--format=custom".to_string()));
        assert!(plan
            .args
            .contains(&"--table=\"public\".\"Orders\"".to_string()));
        assert!(plan
            .env
            .contains(&("PGHOSTADDR".to_string(), "127.0.0.1".to_string())));
        assert!(plan
            .env
            .contains(&("PGSSLMODE".to_string(), "verify-full".to_string())));
        assert!(plan.env.contains(&(
            "PGSSLROOTCERT".to_string(),
            "/etc/ssl/custom-ca.pem".to_string()
        )));
        assert!(!plan.command_preview.contains("PGPASSWORD="));

        // MySQL mysqldump vs MariaDB mariadb-dump SSL 参数与 `--` 位置参数分隔
        let my = mysql_config(true, SslMode::Required);
        let mut mreq = base_req("my1", BackupEngine::MysqlDump, BackupFormat::Sql);
        mreq.tables = vec!["shop.orders".to_string()];
        let mplan = build_backup_plan(
            &my,
            Some("shop"),
            &mreq,
            Some(Path::new("/opt/homebrew/bin/mysqldump")),
            Some("mysqldump  Ver 8.0.40"),
            "/tmp/shop.sql",
            Path::new("/tmp/work/backup.out"),
            Some(("127.0.0.1", 53306)),
        )
        .unwrap();
        assert!(mplan.needs_mysql_defaults_file);
        assert!(mplan
            .args
            .contains(&"--ssl-mode=VERIFY_IDENTITY".to_string()));
        assert!(mplan.args.contains(&"--".to_string()));
        assert_eq!(mplan.args.last().map(String::as_str), Some("orders"));
        assert!(
            !mplan.warnings.is_empty(),
            "SSH + 严格 TLS 应提示主机名风险"
        );

        let mut mdreq = base_req("my1", BackupEngine::MariadbDump, BackupFormat::Sql);
        mdreq.content = BackupContent::SchemaOnly;
        let mdplan = build_backup_plan(
            &my,
            Some("shop"),
            &mdreq,
            Some(Path::new("/opt/homebrew/bin/mariadb-dump")),
            Some("mariadb-dump  Ver 10.19 Distrib 11.4.2-MariaDB"),
            "/tmp/schema.sql",
            Path::new("/tmp/work/backup.out"),
            None,
        )
        .unwrap();
        assert!(mdplan
            .args
            .contains(&"--ssl-verify-server-cert".to_string()));
        assert!(mdplan.args.contains(&"--no-data".to_string()));
        assert!(!mdplan.args.contains(&"--single-transaction".to_string()));
    }

    #[test]
    fn validation_blocks_argument_injection_bad_paths_and_self_overwrite() {
        let pg = pg_config(false, SslMode::Preferred);
        let mut req = base_req("pg1", BackupEngine::PgDump, BackupFormat::Sql);
        req.tables = vec!["--file=/etc/evil".to_string()];
        assert_eq!(
            build_backup_plan(
                &pg,
                Some("shop"),
                &req,
                None,
                None,
                "/tmp/a.sql",
                Path::new("/tmp/a.sql"),
                None
            )
            .unwrap_err()
            .code,
            ErrorCode::Validation
        );

        // PG 系统模式与模式/表同时勾选均拒绝
        let mut req_sys = base_req("pg1", BackupEngine::PgDump, BackupFormat::Sql);
        req_sys.schemas = vec!["pg_catalog".to_string()];
        assert!(build_backup_plan(
            &pg,
            Some("shop"),
            &req_sys,
            None,
            None,
            "/tmp/a.sql",
            Path::new("/tmp/a.sql"),
            None
        )
        .is_err());
        let mut req_both = base_req("pg1", BackupEngine::PgDump, BackupFormat::Sql);
        req_both.schemas = vec!["public".to_string()];
        req_both.tables = vec!["public.t".to_string()];
        assert!(validate_request_shape(Dialect::Postgres, &req_both).is_err());

        // MySQL 跨库表名与系统库拒绝
        let my = mysql_config(false, SslMode::Disabled);
        let mut mreq = base_req("my1", BackupEngine::MysqlDump, BackupFormat::Sql);
        mreq.tables = vec!["other_db.orders".to_string()];
        assert!(build_backup_plan(
            &my,
            Some("shop"),
            &mreq,
            None,
            None,
            "/tmp/a.sql",
            Path::new("/tmp/a.sql"),
            None
        )
        .is_err());
        let mut msys = base_req("my1", BackupEngine::MysqlDump, BackupFormat::Sql);
        msys.database = Some("mysql".to_string());
        assert!(build_backup_plan(
            &my,
            None,
            &msys,
            None,
            None,
            "/tmp/a.sql",
            Path::new("/tmp/a.sql"),
            None
        )
        .is_err());

        // 相对路径、不存在路径、目录、已有文件未确认覆盖、覆盖源 SQLite 库自身均拒绝
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("live.db");
        fs::write(&src, b"sqlite").unwrap();
        let existing = dir.path().join("exists.db");
        fs::write(&existing, b"old").unwrap();

        assert!(validate_output_path("relative.db", false, Some(&src)).is_err());
        assert!(validate_output_path(&dir.path().to_string_lossy(), true, Some(&src)).is_err());
        assert!(validate_output_path(&existing.to_string_lossy(), false, Some(&src)).is_err());
        assert!(validate_output_path(&existing.to_string_lossy(), true, Some(&src)).is_ok());
        assert!(validate_output_path(&src.to_string_lossy(), true, Some(&src)).is_err());
        assert!(
            validate_output_path(&format!("{}-wal", src.to_string_lossy()), true, Some(&src))
                .is_err()
        );
        assert!(validate_binary_path("pg_dump").is_err());
        assert!(validate_binary_path(&dir.path().to_string_lossy()).is_err());
        assert!(validate_timeout(Some(5)).is_err());
        assert!(validate_timeout(Some(9999)).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_backups_use_native_executables_and_no_password_file() {
        let root = tempfile::tempdir().unwrap();
        for dir in [
            "PostgreSQL/9/bin",
            "PostgreSQL/17/bin",
            "MySQL/MySQL Server 8.4/bin",
            "MariaDB 11.5/bin",
        ] {
            fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        let dirs = windows_tool_dirs(root.path());
        assert_eq!(dirs[1], root.path().join("PostgreSQL/17/bin"));
        assert_eq!(dirs.len(), 5);
        let tool = dirs[1].join("pg_dump.EXE");
        let script = dirs[1].join("pg_dump.cmd");
        fs::write(&tool, []).unwrap();
        fs::write(&script, []).unwrap();
        assert!(validate_binary_path(tool.to_str().unwrap()).is_ok());
        assert!(validate_binary_path(script.to_str().unwrap()).is_err());
        let mut work = TempWorkDir::create_in(root.path()).unwrap();
        assert!(work.write_mysql_defaults("sample").unwrap().is_none());
        assert!(fs::read_dir(&work.dir).unwrap().next().is_none());
    }

    #[tokio::test]
    async fn sqlite_builtin_hot_backup_works_on_readonly_wal_db_and_verifies_independently() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Arc::new(SettingsService::new(dir.path().join("config")));
        let connections = Arc::new(ConnectionService::new(
            dir.path().join("config"),
            Box::new(MemorySecrets::new()),
            Arc::clone(&settings),
        ));
        let src_path = dir.path().join("source.db");
        crate::drivers::sqlite::create_file(&src_path).unwrap();
        {
            let conn = rusqlite::Connection::open(&src_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE orders (id INTEGER PRIMARY KEY, item TEXT NOT NULL, raw BLOB);
                 INSERT INTO orders VALUES (1, '咖啡豆', X'DEADBEEF'), (2, '手冲壶', NULL);",
            )
            .unwrap();
        }
        // 只读连接同样允许备份
        let saved = connections
            .save(
                ConnectionInput {
                    id: None,
                    name: "只读测试库".to_string(),
                    color: None,
                    favorite: false,
                    read_only: true,
                    target: ConnectionTarget::Sqlite {
                        path: src_path.to_string_lossy().into_owned(),
                    },
                },
                None,
            )
            .unwrap();
        connections.connect(&saved.id).await.unwrap();

        let env = inspect(&connections, &saved.id).await.unwrap();
        assert_eq!(env.dialect, "sqlite");
        assert_eq!(env.recommended_engine, BackupEngine::SqliteBuiltin);
        assert!(env
            .detected_tools
            .iter()
            .any(|t| t.engine == BackupEngine::SqliteBuiltin));

        let out_path = dir.path().join("hot_copy.db");
        let mut req = base_req(
            &saved.id,
            BackupEngine::SqliteBuiltin,
            BackupFormat::SqliteDb,
        );
        req.output_path = out_path.to_string_lossy().into_owned();
        let report = run(&connections, req).await.unwrap();
        assert!(report.bytes > 0);
        assert_eq!(report.path, out_path.to_string_lossy());

        // 绕开驱动直接独立验证备份文件完整性与逐行数据
        let verify = rusqlite::Connection::open(&out_path).unwrap();
        let integrity: String = verify
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        let row: (i64, String, String) = verify
            .query_row(
                "SELECT id, item, hex(raw) FROM orders WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, (1, "咖啡豆".to_string(), "DEADBEEF".to_string()));

        // 同名文件未设 overwrite 时必须拒绝，不覆盖
        let mut req_no_ow = base_req(
            &saved.id,
            BackupEngine::SqliteBuiltin,
            BackupFormat::SqliteDb,
        );
        req_no_ow.output_path = out_path.to_string_lossy().into_owned();
        req_no_ow.overwrite = false;
        assert_eq!(
            run(&connections, req_no_ow).await.unwrap_err().code,
            ErrorCode::Validation
        );
    }

    #[cfg(unix)]
    #[test]
    fn external_cli_runner_passes_secrets_safely_scrubs_errors_and_enforces_timeout() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let secret = "Sup3rS3cret!\"\\Pass";

        // 1. 假 pg_dump 脚本：核对密码不在 argv 里、只在 PGPASSWORD 环境变量里，并写出输出文件
        let fake_pg = dir.path().join("fake_pg_dump.sh");
        fs::write(
            &fake_pg,
            r#"#!/bin/sh
set -eu
OUT=""
for arg in "$@"; do
  case "$arg" in
    --file=*) OUT="${arg#--file=}" ;;
  esac
done
printf 'ARGV=%s\nPGPASSWORD=%s\nPGSSLMODE=%s\n' "$*" "${PGPASSWORD:-}" "${PGSSLMODE:-}" > "$OUT"
"#,
        )
        .unwrap();
        fs::set_permissions(&fake_pg, fs::Permissions::from_mode(0o755)).unwrap();

        let pg = pg_config(false, SslMode::Required);
        let dest = dir.path().join("pg_dump.sql");
        let mut work = TempWorkDir::create_in(dir.path()).unwrap();
        let temp_out = work.path("backup.out");
        let req = base_req("pg1", BackupEngine::PgDump, BackupFormat::Sql);
        let plan = build_backup_plan(
            &pg,
            Some("shop"),
            &req,
            Some(&fake_pg),
            None,
            &dest.to_string_lossy(),
            &temp_out,
            None,
        )
        .unwrap();
        let bytes = run_cli_backup(
            &plan,
            &mut work,
            &temp_out,
            &dest,
            false,
            Duration::from_secs(10),
            Some(secret),
        )
        .unwrap();
        assert!(bytes > 0);
        let body = fs::read_to_string(&dest).unwrap();
        assert!(body.contains(&format!("PGPASSWORD={secret}")));
        assert!(body.contains("PGSSLMODE=verify-full"));
        let argv_line = body.lines().next().unwrap();
        assert!(!argv_line.contains(secret), "密码不得出现在命令行参数里");
        // 落盘文件权限应为 0600
        assert_eq!(
            fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // 2. 假 mysqldump 脚本：验证 --defaults-file 在第一位（隔离 ~/.my.cnf）、含 " 密码改用单引号不破坏解析、
        //    无密码时传 --no-defaults、同时含 " 与 ' 时走 MYSQL_PWD + --no-defaults，结束后临时凭据文件已销毁
        let fake_my = dir.path().join("fake_mysqldump.sh");
        fs::write(
            &fake_my,
            r#"#!/bin/sh
set -eu
FIRST="$1"
OUT=""
for arg in "$@"; do
  case "$arg" in
    --result-file=*) OUT="${arg#--result-file=}" ;;
  esac
done
case "$FIRST" in
  --defaults-file=*)
    CNF="${FIRST#--defaults-file=}"
    printf 'FIRST=%s\nCNF_CONTENT=%s\nMYSQL_PWD=%s\n' "$FIRST" "$(cat "$CNF")" "${MYSQL_PWD:-}" > "$OUT"
    ;;
  *)
    printf 'FIRST=%s\nMYSQL_PWD=%s\n' "$FIRST" "${MYSQL_PWD:-}" > "$OUT"
    ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&fake_my, fs::Permissions::from_mode(0o755)).unwrap();

        let my = mysql_config(false, SslMode::Preferred);
        let my_dest = dir.path().join("my_dump.sql");
        let cnf_path_seen;
        {
            let mut secret_work = TempWorkDir::create_in(&std::env::temp_dir()).unwrap();
            let out_work = TempWorkDir::create_in(dir.path()).unwrap();
            let mtemp = out_work.path("backup.out");
            let mreq = base_req("my1", BackupEngine::MysqlDump, BackupFormat::Sql);
            let mplan = build_backup_plan(
                &my,
                Some("shop"),
                &mreq,
                Some(&fake_my),
                Some("mysqldump Ver 8.0"),
                &my_dest.to_string_lossy(),
                &mtemp,
                None,
            )
            .unwrap();
            run_cli_backup(
                &mplan,
                &mut secret_work,
                &mtemp,
                &my_dest,
                false,
                Duration::from_secs(10),
                Some(secret),
            )
            .unwrap();
            cnf_path_seen = secret_work.secret_file.clone().unwrap();
            assert!(cnf_path_seen.exists());
            assert_ne!(
                cnf_path_seen.parent().and_then(|p| p.parent()),
                Some(dir.path()),
                "凭据文件绝不能写入用户输出目录"
            );
            assert_eq!(
                fs::metadata(&cnf_path_seen).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert!(
            !cnf_path_seen.exists(),
            "退出作用域后临时凭据文件必须已删除"
        );
        let my_body = fs::read_to_string(&my_dest).unwrap();
        assert!(my_body.starts_with("FIRST=--defaults-file="), "{my_body}");
        assert!(
            my_body.contains("password='Sup3rS3cret!\"\\\\Pass'"),
            "含双引号密码应使用单引号包裹且仅转义反斜杠：{my_body}"
        );

        // 2b. 同时含双引号与单引号的密码：改走 --no-defaults + MYSQL_PWD
        let both_quotes = "p\"a's\\s";
        let my_dest2 = dir.path().join("my_dump_both.sql");
        {
            let mut secret_work = TempWorkDir::create_in(&std::env::temp_dir()).unwrap();
            let out_work = TempWorkDir::create_in(dir.path()).unwrap();
            let mtemp = out_work.path("backup.out");
            let mreq = base_req("my1", BackupEngine::MysqlDump, BackupFormat::Sql);
            let mplan = build_backup_plan(
                &my,
                Some("shop"),
                &mreq,
                Some(&fake_my),
                Some("mysqldump Ver 8.0"),
                &my_dest2.to_string_lossy(),
                &mtemp,
                None,
            )
            .unwrap();
            run_cli_backup(
                &mplan,
                &mut secret_work,
                &mtemp,
                &my_dest2,
                false,
                Duration::from_secs(10),
                Some(both_quotes),
            )
            .unwrap();
            assert!(secret_work.secret_file.is_none());
        }
        let my_body2 = fs::read_to_string(&my_dest2).unwrap();
        assert!(my_body2.starts_with("FIRST=--no-defaults"), "{my_body2}");
        assert!(my_body2.contains(&format!("MYSQL_PWD={both_quotes}")));

        // 2c. 无密码时显式传 --no-defaults 隔离 ~/.my.cnf
        let my_dest3 = dir.path().join("my_dump_empty_pw.sql");
        {
            let mut secret_work = TempWorkDir::create_in(&std::env::temp_dir()).unwrap();
            let out_work = TempWorkDir::create_in(dir.path()).unwrap();
            let mtemp = out_work.path("backup.out");
            let mreq = base_req("my1", BackupEngine::MysqlDump, BackupFormat::Sql);
            let mplan = build_backup_plan(
                &my,
                Some("shop"),
                &mreq,
                Some(&fake_my),
                Some("mysqldump Ver 8.0"),
                &my_dest3.to_string_lossy(),
                &mtemp,
                None,
            )
            .unwrap();
            run_cli_backup(
                &mplan,
                &mut secret_work,
                &mtemp,
                &my_dest3,
                false,
                Duration::from_secs(10),
                None,
            )
            .unwrap();
        }
        let my_body3 = fs::read_to_string(&my_dest3).unwrap();
        assert!(my_body3.starts_with("FIRST=--no-defaults"), "{my_body3}");

        // 2d. 审核回归 #5：sqlite3 .dump 以退出码 0 写出 ROLLBACK 时必须被拦截，不写出残缺文件
        let fake_sq_rollback = dir.path().join("fake_sqlite_rollback.sh");
        fs::write(
            &fake_sq_rollback,
            "#!/bin/sh\nprintf 'PRAGMA foreign_keys=OFF;\\nBEGIN TRANSACTION;\\n/**** ERROR: (26) file is not a database *****/\\nROLLBACK; -- due to errors\\n'\nexit 0\n",
        )
        .unwrap();
        fs::set_permissions(&fake_sq_rollback, fs::Permissions::from_mode(0o755)).unwrap();
        let rb_dest = dir.path().join("never_rollback.sql");
        {
            let mut secret_work = TempWorkDir::create_in(&std::env::temp_dir()).unwrap();
            let out_work = TempWorkDir::create_in(dir.path()).unwrap();
            let rtemp = out_work.path("backup.out");
            let sq = sqlite_config("/tmp/corrupt.db");
            let sreq = base_req("sq1", BackupEngine::SqliteCli, BackupFormat::Sql);
            let splan = build_backup_plan(
                &sq,
                None,
                &sreq,
                Some(&fake_sq_rollback),
                None,
                &rb_dest.to_string_lossy(),
                &rtemp,
                None,
            )
            .unwrap();
            let rb_err = run_cli_backup(
                &splan,
                &mut secret_work,
                &rtemp,
                &rb_dest,
                false,
                Duration::from_secs(10),
                None,
            )
            .unwrap_err();
            assert_eq!(rb_err.code, ErrorCode::Database, "{rb_err}");
            assert!(!rb_dest.exists(), "ROLLBACK 输出不得落盘到目标文件");
        }

        // 3. 工具失败且在 stderr 回显密码时：必须脱敏且不留下目标文件
        let failing = dir.path().join("fail_dump.sh");
        fs::write(
            &failing,
            "#!/bin/sh\necho \"auth error for ${PGPASSWORD}\" >&2\nexit 2\n",
        )
        .unwrap();
        fs::set_permissions(&failing, fs::Permissions::from_mode(0o755)).unwrap();
        let fail_dest = dir.path().join("never_created.sql");
        let mut fwork = TempWorkDir::create_in(dir.path()).unwrap();
        let ftemp = fwork.path("backup.out");
        let fplan = build_backup_plan(
            &pg,
            Some("shop"),
            &req,
            Some(&failing),
            None,
            &fail_dest.to_string_lossy(),
            &ftemp,
            None,
        )
        .unwrap();
        let err = run_cli_backup(
            &fplan,
            &mut fwork,
            &ftemp,
            &fail_dest,
            false,
            Duration::from_secs(10),
            Some(secret),
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Database);
        assert!(!err.message.contains(secret), "报错不得泄漏密码：{err}");
        assert!(err.message.contains("〈口令已隐藏〉"), "{err}");
        assert!(!fail_dest.exists(), "失败时绝不留下目标文件");

        // 4. 超时必须终止子进程并返回 Timeout
        let slow = dir.path().join("slow_dump.sh");
        fs::write(&slow, "#!/bin/sh\nsleep 10\n").unwrap();
        fs::set_permissions(&slow, fs::Permissions::from_mode(0o755)).unwrap();
        let slow_dest = dir.path().join("slow.sql");
        let mut swork = TempWorkDir::create_in(dir.path()).unwrap();
        let stemp = swork.path("backup.out");
        let splan = build_backup_plan(
            &pg,
            Some("shop"),
            &req,
            Some(&slow),
            None,
            &slow_dest.to_string_lossy(),
            &stemp,
            None,
        )
        .unwrap();
        let err = run_cli_backup(
            &splan,
            &mut swork,
            &stemp,
            &slow_dest,
            false,
            Duration::from_millis(200),
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Timeout, "{err}");
        assert!(!slow_dest.exists());
    }

    #[test]
    fn wire_format_uses_camel_case_and_snake_case() {
        let req = BackupRequest {
            connection_id: "c1".to_string(),
            engine: BackupEngine::PgDump,
            binary_path: Some("/usr/local/bin/pg_dump".to_string()),
            format: BackupFormat::PgCustom,
            content: BackupContent::SchemaOnly,
            database: Some("shop".to_string()),
            schemas: vec!["public".to_string()],
            tables: Vec::new(),
            no_owner: true,
            single_transaction: true,
            include_routines: true,
            output_path: "/tmp/shop.dump".to_string(),
            overwrite: true,
            timeout_secs: Some(120),
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["connectionId"], "c1");
        assert_eq!(json["engine"], "pg_dump");
        assert_eq!(json["format"], "pg_custom");
        assert_eq!(json["content"], "schema_only");
        assert_eq!(json["noOwner"], true);
        assert_eq!(json["timeoutSecs"], 120);

        // 审核回归 #1：逐一钉住全部 5 个 BackupEngine 变体的线上枚举字符串，防 snake_case 漂移
        for (variant, expected) in [
            (BackupEngine::SqliteBuiltin, "sqlite_builtin"),
            (BackupEngine::SqliteCli, "sqlite_cli"),
            (BackupEngine::PgDump, "pg_dump"),
            (BackupEngine::MysqlDump, "mysqldump"),
            (BackupEngine::MariadbDump, "mariadb_dump"),
        ] {
            let v = serde_json::to_value(variant).unwrap();
            assert_eq!(v, expected, "{variant:?} 线上写法必须为 {expected}");
            let back: BackupEngine = serde_json::from_value(v).unwrap();
            assert_eq!(back, variant);
        }
    }

    /// 与浏览器预览替身（`src/lib/mockBackup.ts`、`scripts/check-mock-parity.mjs`）逐字对账的样例。
    #[test]
    fn parity_samples_are_shared_with_the_browser_preview() {
        // 1. PostgreSQL pg_dump 自定义归档命令预览
        let pg = pg_config(false, SslMode::Preferred);
        let mut pg_req = base_req("pg1", BackupEngine::PgDump, BackupFormat::PgCustom);
        pg_req.schemas = vec!["public".to_string()];
        let pg_plan = build_backup_plan(
            &pg,
            Some("shop"),
            &pg_req,
            Some(Path::new("/opt/homebrew/opt/libpq/bin/pg_dump")),
            None,
            "/tmp/shop.dump",
            Path::new("/tmp/shop.dump"),
            None,
        )
        .unwrap();
        assert_eq!(
            pg_plan.command_preview,
            "PGSSLMODE=prefer /opt/homebrew/opt/libpq/bin/pg_dump --host=db.internal --port=5432 --username=readonly_app --format=custom --no-owner --no-privileges '--schema=\"public\"' --dbname=shop --file=/tmp/shop.dump"
        );

        // 2. MySQL mysqldump SQL 备份命令预览
        let my = mysql_config(false, SslMode::Preferred);
        let my_req = base_req("my1", BackupEngine::MysqlDump, BackupFormat::Sql);
        let my_plan = build_backup_plan(
            &my,
            Some("shop"),
            &my_req,
            Some(Path::new("/opt/homebrew/bin/mysqldump")),
            Some("mysqldump Ver 8.0"),
            "/tmp/shop.sql",
            Path::new("/tmp/shop.sql"),
            None,
        )
        .unwrap();
        assert_eq!(
            my_plan.command_preview,
            "/opt/homebrew/bin/mysqldump --protocol=TCP --host=mysql.internal --port=3306 --user=backup_user --default-character-set=utf8mb4 --hex-blob --single-transaction --routines --triggers --ssl-mode=PREFERRED --result-file=/tmp/shop.sql -- shop"
        );

        // 3. SQLite sqlite3 命令行预览
        let sq = sqlite_config("/Users/demo/my db.sqlite");
        let sq_req = base_req("sq1", BackupEngine::SqliteCli, BackupFormat::Sql);
        let sq_plan = build_backup_plan(
            &sq,
            None,
            &sq_req,
            Some(Path::new("/usr/bin/sqlite3")),
            None,
            "/tmp/out.sql",
            Path::new("/tmp/out.sql"),
            None,
        )
        .unwrap();
        assert_eq!(
            sq_plan.command_preview,
            "/usr/bin/sqlite3 -readonly '/Users/demo/my db.sqlite' .dump > /tmp/out.sql"
        );

        // 4. 参数注入被拒文案
        let mut evil = base_req("pg1", BackupEngine::PgDump, BackupFormat::Sql);
        evil.tables = vec!["--file=/etc/passwd".to_string()];
        let err = build_backup_plan(
            &pg,
            Some("shop"),
            &evil,
            None,
            None,
            "/tmp/a.sql",
            Path::new("/tmp/a.sql"),
            None,
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            "表名「--file=/etc/passwd」不能以短横线（-）开头"
        );

        // 5. 系统模式被拒文案
        let mut sys = base_req("pg1", BackupEngine::PgDump, BackupFormat::Sql);
        sys.schemas = vec!["pg_catalog".to_string()];
        let sys_err = build_backup_plan(
            &pg,
            Some("shop"),
            &sys,
            None,
            None,
            "/tmp/a.sql",
            Path::new("/tmp/a.sql"),
            None,
        )
        .unwrap_err();
        assert_eq!(sys_err.message, "不支持备份系统模式「pg_catalog」");

        // 6. 审核回归 #2：PG --dbname 连接串 / URI 注入被拒文案
        let mut conninfo = base_req("pg1", BackupEngine::PgDump, BackupFormat::Sql);
        conninfo.database = Some("host=evil.example sslmode=disable dbname=x".to_string());
        let ci_err = build_backup_plan(
            &pg,
            Some("shop"),
            &conninfo,
            None,
            None,
            "/tmp/a.sql",
            Path::new("/tmp/a.sql"),
            None,
        )
        .unwrap_err();
        assert_eq!(
            ci_err.message,
            "PostgreSQL 数据库名不能包含等号、空白字符或连接串前缀（postgres:// / postgresql://）"
        );
        let mut uri = base_req("pg1", BackupEngine::PgDump, BackupFormat::Sql);
        uri.database = Some("postgresql://evil.example/db".to_string());
        assert!(build_backup_plan(
            &pg,
            Some("shop"),
            &uri,
            None,
            None,
            "/tmp/a.sql",
            Path::new("/tmp/a.sql"),
            None,
        )
        .is_err());

        // 7. 审核回归 #15 & #17：PG 系统表 / 空段拒绝、CustomCa PGSSLROOTCERT 与 SQLite VACUUM SQL 引号预览
        let mut bad_tbl = base_req("pg1", BackupEngine::PgDump, BackupFormat::Sql);
        bad_tbl.tables = vec!["pg_catalog.pg_class".to_string()];
        assert!(build_backup_plan(
            &pg,
            Some("shop"),
            &bad_tbl,
            None,
            None,
            "/tmp/a.sql",
            Path::new("/tmp/a.sql"),
            None,
        )
        .is_err());
        let mut dot_tbl = base_req("pg1", BackupEngine::PgDump, BackupFormat::Sql);
        dot_tbl.tables = vec![".users".to_string()];
        assert!(build_backup_plan(
            &pg,
            Some("shop"),
            &dot_tbl,
            None,
            None,
            "/tmp/a.sql",
            Path::new("/tmp/a.sql"),
            None,
        )
        .is_err());

        let pg_ca = pg_config(false, SslMode::CustomCa);
        let pg_ca_plan = build_backup_plan(
            &pg_ca,
            Some("shop"),
            &base_req("pg1", BackupEngine::PgDump, BackupFormat::Sql),
            Some(Path::new("/opt/homebrew/opt/libpq/bin/pg_dump")),
            None,
            "/tmp/shop.sql",
            Path::new("/tmp/shop.sql"),
            None,
        )
        .unwrap();
        assert!(
            pg_ca_plan
                .command_preview
                .starts_with("PGSSLMODE=verify-full PGSSLROOTCERT=/etc/ssl/custom-ca.pem "),
            "{}",
            pg_ca_plan.command_preview
        );

        let sq_builtin_plan = build_backup_plan(
            &sq,
            None,
            &base_req("sq1", BackupEngine::SqliteBuiltin, BackupFormat::SqliteDb),
            None,
            None,
            "/tmp/it's.db",
            Path::new("/tmp/it's.db"),
            None,
        )
        .unwrap();
        assert_eq!(
            sq_builtin_plan.command_preview,
            "-- 内置 SQLite 在线热备（只读打开源库）\nVACUUM INTO '/tmp/it''s.db';"
        );

        // 审核回归 #12 & #14：负超时与尾部斜杠、大小写侧车路径拦截
        assert_eq!(
            validate_timeout(Some(-5)).unwrap_err().code,
            ErrorCode::Validation
        );
        assert!(validate_output_path("/tmp/dir/", true, None).is_err());
        #[cfg(any(target_os = "macos", windows))]
        {
            let dir = tempfile::tempdir().unwrap();
            let live = dir.path().join("app.db");
            fs::write(&live, b"x").unwrap();
            let upper_wal = dir.path().join("APP.DB-WAL");
            assert!(validate_output_path(&upper_wal.to_string_lossy(), true, Some(&live)).is_err());
        }
    }

    // 也验证带密码的只读连接 Config + Secrets 加载不会泄漏到预览，且 preview 绝不执行用户手填的可执行文件
    #[tokio::test]
    async fn preview_does_not_touch_secrets_or_exec_binary_and_sqlite_cli_works() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Arc::new(SettingsService::new(dir.path().join("config")));
        let connections = Arc::new(ConnectionService::new(
            dir.path().join("config"),
            Box::new(MemorySecrets::new()),
            Arc::clone(&settings),
        ));
        let src = dir.path().join("cli_src.db");
        crate::drivers::sqlite::create_file(&src).unwrap();
        {
            let conn = rusqlite::Connection::open(&src).unwrap();
            conn.execute_batch(
                "CREATE TABLE t (id INT PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'ok');",
            )
            .unwrap();
        }
        let saved = connections
            .save(
                ConnectionInput {
                    id: None,
                    name: "cli-test".to_string(),
                    color: None,
                    favorite: false,
                    read_only: true,
                    target: ConnectionTarget::Sqlite {
                        path: src.to_string_lossy().into_owned(),
                    },
                },
                Some(ConnectionSecrets::default()),
            )
            .unwrap();
        connections.connect(&saved.id).await.unwrap();

        let prev = preview(
            &connections,
            base_req(
                &saved.id,
                BackupEngine::SqliteBuiltin,
                BackupFormat::SqliteDb,
            ),
        )
        .await
        .unwrap();
        assert!(prev.tool_available);
        assert!(prev.command_preview.contains("VACUUM INTO"));

        // 审核回归 #4：preview 收到用户手填的可执行文件时只校验不执行
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let marker = dir.path().join("should_never_exist");
            let trap = dir.path().join("trap_bin.sh");
            fs::write(
                &trap,
                format!("#!/bin/sh\ntouch '{}'\necho v1\n", marker.display()),
            )
            .unwrap();
            fs::set_permissions(&trap, fs::Permissions::from_mode(0o755)).unwrap();
            let mut req_trap = base_req(&saved.id, BackupEngine::SqliteCli, BackupFormat::Sql);
            req_trap.binary_path = Some(trap.to_string_lossy().into_owned());
            let prev_trap = preview(&connections, req_trap).await.unwrap();
            assert!(prev_trap.tool_available);
            assert!(
                !marker.exists(),
                "backup_preview 绝不能执行用户手填的可执行文件"
            );
        }

        if find_in_search_dirs("sqlite3").is_some() {
            let out = dir.path().join("cli_dump.sql");
            let mut req = base_req(&saved.id, BackupEngine::SqliteCli, BackupFormat::Sql);
            req.output_path = out.to_string_lossy().into_owned();
            let rep = run(&connections, req).await.unwrap();
            assert!(rep.bytes > 0);
            let sql = fs::read_to_string(&out).unwrap();
            assert!(sql.contains("CREATE TABLE t") && sql.contains("'ok'"));
        }
    }

    #[tokio::test]
    async fn backup_inspect_preview_and_ssh_tunnel_run_against_live_fixtures() {
        let Some(pg_fix) = crate::drivers::fixture::DbFixture::postgres() else {
            return;
        };
        let Some(my_fix) = crate::drivers::fixture::DbFixture::mysql() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let settings = Arc::new(SettingsService::new(dir.path().join("config")));
        let connections = Arc::new(ConnectionService::new(
            dir.path().join("config"),
            Box::new(MemorySecrets::new()),
            Arc::clone(&settings),
        ));

        let pg_conn = connections
            .save(
                ConnectionInput {
                    id: None,
                    name: "pg-backup-fix".to_string(),
                    color: None,
                    favorite: false,
                    read_only: true,
                    target: ConnectionTarget::Postgres(ServerTarget {
                        host: pg_fix.host.clone(),
                        port: pg_fix.port,
                        user: pg_fix.user.clone(),
                        database: pg_fix.database.clone(),
                        ssl: SslSettings {
                            mode: SslMode::Disabled,
                            ca_file: None,
                        },
                        ssh: None,
                    }),
                },
                Some(ConnectionSecrets {
                    password: Some(Some(pg_fix.password.clone())),
                    ..ConnectionSecrets::default()
                }),
            )
            .unwrap();
        let my_conn = connections
            .save(
                ConnectionInput {
                    id: None,
                    name: "my-backup-fix".to_string(),
                    color: None,
                    favorite: false,
                    read_only: true,
                    target: ConnectionTarget::Mysql(ServerTarget {
                        host: my_fix.host.clone(),
                        port: my_fix.port,
                        user: my_fix.user.clone(),
                        database: my_fix.database.clone(),
                        ssl: SslSettings {
                            mode: SslMode::Disabled,
                            ca_file: None,
                        },
                        ssh: None,
                    }),
                },
                Some(ConnectionSecrets {
                    password: Some(Some(my_fix.password.clone())),
                    ..ConnectionSecrets::default()
                }),
            )
            .unwrap();
        connections.connect(&pg_conn.id).await.unwrap();
        connections.connect(&my_conn.id).await.unwrap();

        let pg_env = inspect(&connections, &pg_conn.id).await.unwrap();
        assert_eq!(pg_env.dialect, "postgres");
        assert_eq!(pg_env.database_name, pg_fix.database);
        assert!(pg_env.available_schemas.contains(&"public".to_string()));
        let pg_prev = preview(
            &connections,
            base_req(&pg_conn.id, BackupEngine::PgDump, BackupFormat::Sql),
        )
        .await
        .unwrap();
        assert!(!pg_prev.command_preview.contains(&pg_fix.password));
        assert!(pg_prev
            .command_preview
            .contains(&format!("--dbname={}", pg_fix.database)));

        let my_env = inspect(&connections, &my_conn.id).await.unwrap();
        assert_eq!(my_env.dialect, "mysql");
        assert!(my_env.available_databases.contains(&my_fix.database));
        let my_prev = preview(
            &connections,
            base_req(&my_conn.id, BackupEngine::MysqlDump, BackupFormat::Sql),
        )
        .await
        .unwrap();
        assert!(!my_prev.command_preview.contains(&my_fix.password));
        assert!(my_prev.command_preview.contains("--single-transaction"));

        // 审核回归 #4：preview 收到用户手填的 mysqldump 可执行文件时只校验不执行（哪怕 engine == MysqlDump）
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let marker = dir.path().join("mysql_preview_should_never_exec");
            let trap = dir.path().join("trap_mysqldump.sh");
            fs::write(
                &trap,
                format!(
                    "#!/bin/sh\ntouch '{}'\necho mysqldump Ver 8.0\n",
                    marker.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&trap, fs::Permissions::from_mode(0o755)).unwrap();
            let mut trap_req = base_req(&my_conn.id, BackupEngine::MysqlDump, BackupFormat::Sql);
            trap_req.binary_path = Some(trap.to_string_lossy().into_owned());
            let trap_prev = preview(&connections, trap_req).await.unwrap();
            assert!(trap_prev.tool_available);
            assert!(
                !marker.exists(),
                "backup_preview 对 MysqlDump 也绝不能执行用户手填的可执行文件"
            );
        }

        // 真实双跳 SSH 隧道 + 假 pg_dump 脚本：确认 backup::run 真正起隧道并通过 PGHOSTADDR 传入本机转发端口
        #[cfg(unix)]
        if let Some(ssh) = &pg_fix.ssh {
            use std::os::unix::fs::PermissionsExt;
            let hop = SshHop {
                host: ssh.inner_host.clone(),
                port: ssh.inner_port,
                user: ssh.user.clone(),
                auth: SshAuth::PrivateKey {
                    file: ssh.key.to_string_lossy().into_owned(),
                },
                host_key: ssh.inner_fingerprint.clone(),
                jump: Some(Box::new(SshHop {
                    host: ssh.jump_host.clone(),
                    port: ssh.jump_port,
                    user: ssh.user.clone(),
                    auth: SshAuth::Password,
                    host_key: ssh.jump_fingerprint.clone(),
                    jump: None,
                })),
            };
            let pg_ssh = connections
                .save(
                    ConnectionInput {
                        id: None,
                        name: "pg-ssh-backup".to_string(),
                        color: None,
                        favorite: false,
                        read_only: true,
                        target: ConnectionTarget::Postgres(ServerTarget {
                            host: pg_fix.inner_host.clone(),
                            port: 5432,
                            user: pg_fix.user.clone(),
                            database: pg_fix.database.clone(),
                            ssl: SslSettings {
                                mode: SslMode::CustomCa,
                                ca_file: Some(pg_fix.ca_file.to_string_lossy().into_owned()),
                            },
                            ssh: Some(hop),
                        }),
                    },
                    Some(ConnectionSecrets {
                        password: Some(Some(pg_fix.password.clone())),
                        ssh_key_passphrase: Some(Some(ssh.key_passphrase.clone())),
                        jump_password: Some(Some(ssh.password.clone())),
                        ..ConnectionSecrets::default()
                    }),
                )
                .unwrap();
            connections.connect(&pg_ssh.id).await.unwrap();

            let shim = dir.path().join("ssh_pg_dump.sh");
            fs::write(
                &shim,
                r#"#!/bin/sh
set -eu
OUT=""
HOST=""
PORT=""
for arg in "$@"; do
  case "$arg" in
    --file=*) OUT="${arg#--file=}" ;;
    --host=*) HOST="${arg#--host=}" ;;
    --port=*) PORT="${arg#--port=}" ;;
  esac
done
printf 'HOST=%s\nPORT=%s\nPGHOSTADDR=%s\nPGSSLMODE=%s\nHAS_PW=%s\n' \
  "$HOST" "$PORT" "${PGHOSTADDR:-}" "${PGSSLMODE:-}" "$([ -n "${PGPASSWORD:-}" ] && echo yes || echo no)" > "$OUT"
"#,
            )
            .unwrap();
            fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();

            let out = dir.path().join("ssh_out.sql");
            let mut req = base_req(&pg_ssh.id, BackupEngine::PgDump, BackupFormat::Sql);
            req.binary_path = Some(shim.to_string_lossy().into_owned());
            req.output_path = out.to_string_lossy().into_owned();
            let rep = run(&connections, req).await.unwrap();
            assert!(rep.bytes > 0);
            let body = fs::read_to_string(&out).unwrap();
            assert!(
                body.contains(&format!("HOST={}", pg_fix.inner_host)),
                "{body}"
            );
            assert!(body.contains("PGHOSTADDR=127.0.0.1"), "{body}");
            assert!(body.contains("PGSSLMODE=verify-full"), "{body}");
            assert!(body.contains("HAS_PW=yes"), "{body}");
            assert!(
                !body.contains("PORT=5432"),
                "应使用本机动态转发端口：{body}"
            );
        }
    }
}
