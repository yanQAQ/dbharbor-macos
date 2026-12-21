//! 把查询结果或整张表 / 视图导出为本地文件：CSV、JSON、NDJSON、SQL（INSERT 语句）、XLSX（Excel 工作簿）。
//!
//! 安全边界：
//! 1. **严格只读**：`editor_export` 只把前端已取回的结果写盘，连数据库都不碰；`table_export` 仅通过
//!    驱动只读一致性快照（`snapshot_rows`）流式读出整张表 / 视图，只读连接与可写连接均可执行，绝不写库。
//! 2. **有界流式**：整表导出经有界通道交由后台阻塞线程边收边写（不把百万行堆进内存），严守 100 万行与
//!    1 GiB 体积硬上限；XLSX 另守 Excel 1,048,576 行 / 16,384 列 / 32,767 字符硬上限。
//! 3. **原子落盘与路径防护**：目标路径校验拒绝控制字符、目录、尾部斜杠、特殊文件（管道/设备/socket）及覆盖
//!    源 SQLite 数据库文件自身或侧车文件；先写入目标同目录 `0600` 权限临时文件，成功后以 `hard_link`
//!    （未确认覆盖，防 TOCTOU 误覆盖）或 `rename`（经保存对话框确认覆盖）原子落盘，任何失败即清理临时文件。

pub mod bulk;

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::xlsx::{StreamingXlsx, MAX_XLSX_CELL_UTF16};
use crate::{
    drivers::{guard::RowImage, CellKind, DbCell, Dialect, RawRows},
    error::{AppError, ErrorCode},
    vault::{ConnectionService, ConnectionTarget},
};

/// 单次导出行数硬上限（与批量写入通道一致）。
pub const MAX_EXPORT_ROWS: usize = 1_000_000;
/// 单次导出未压缩体积硬上限（1 GiB）。
pub const MAX_EXPORT_BYTES: u64 = 1024 * 1024 * 1024;
/// 表名最多这么长；再长的多半是误填。
const MAX_TABLE_CHARS: usize = 255;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    Csv,
    Json,
    Ndjson,
    Sql,
    Xlsx,
}

/// 导出查询结果（已取回的 `RawRows`）的请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportRequest {
    /// 目标文件的绝对路径。
    pub path: String,
    pub format: ExportFormat,
    /// SQL 格式要写进哪张表（可以带库或模式，例如 `public.orders`）；其余格式忽略。
    pub table: Option<String>,
    /// 按这条连接的方言生成 SQL 字面量（反斜杠、二进制、布尔值的写法）；不给时按 SQLite。
    pub connection_id: Option<String>,
    /// 目标文件已经存在时是否覆盖。界面上由"保存"对话框确认过才为真。
    #[serde(default)]
    pub overwrite: bool,
    /// 结果超过行数上限、只取回了一部分：在文件开头写明。
    #[serde(default)]
    pub truncated: bool,
    /// CSV / XLSX 是否包含首行表头（默认 true）。
    #[serde(default = "default_true")]
    pub include_header: bool,
    /// CSV 分隔符（`,` / `\t` / `;` / `|`，默认 `,`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delimiter: Option<String>,
    /// XLSX 工作表名（可选，默认 `"查询结果"`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet_name: Option<String>,
}

/// 整表 / 视图流式导出的请求（只读）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableExportRequest {
    pub connection_id: String,
    /// 对象树里的表或视图名（服务型带库 / 模式前缀，如 `public.orders`、`shop.orders`）。
    pub table: String,
    /// 目标文件的绝对路径。
    pub path: String,
    pub format: ExportFormat,
    /// 可选列子集（为空时按表结构顺序导出全部可见列；非空时按所选顺序导出）。
    #[serde(default)]
    pub columns: Vec<String>,
    /// CSV / XLSX 是否包含首行表头（默认 true）。
    #[serde(default = "default_true")]
    pub include_header: bool,
    /// CSV 分隔符（`,` / `\t` / `;` / `|`，默认 `,`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delimiter: Option<String>,
    /// 目标文件已经存在时是否覆盖（需由保存对话框确认）。
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportReport {
    pub path: String,
    pub rows: usize,
    pub columns: usize,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

fn io_err(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Io, message)
}

/// 校验并解析 CSV 分隔符（默认逗号）。
pub fn parse_delimiter(raw: Option<&str>) -> Result<char, AppError> {
    match raw {
        None | Some("") | Some(",") => Ok(','),
        Some("\t") | Some("tab") | Some("TAB") => Ok('\t'),
        Some(";") => Ok(';'),
        Some("|") => Ok('|'),
        Some(other) => Err(invalid(format!(
            "不支持的 CSV 分隔符「{other}」，仅支持逗号（,）、制表符（Tab）、分号（;）或竖线（|）"
        ))),
    }
}

/// 校验并映射整表导出请求的列子集：为空返回全部可见列，否则逐一核对存在且不重复。
pub fn resolve_selected_columns(
    available: &[String],
    requested: &[String],
) -> Result<(Vec<String>, Vec<usize>), AppError> {
    if requested.is_empty() {
        return Ok((available.to_vec(), (0..available.len()).collect()));
    }
    let lookup: HashMap<&str, usize> = available
        .iter()
        .enumerate()
        .map(|(i, name)| (name.as_str(), i))
        .collect();
    let mut seen: HashSet<&str> = HashSet::with_capacity(requested.len());
    let mut names = Vec::with_capacity(requested.len());
    let mut indices = Vec::with_capacity(requested.len());
    for col in requested {
        if !seen.insert(col.as_str()) {
            return Err(invalid(format!("导出列清单里重复选择了列「{col}」")));
        }
        let Some(&idx) = lookup.get(col.as_str()) else {
            return Err(invalid(format!("表中不存在要导出的列「{col}」")));
        };
        names.push(col.clone());
        indices.push(idx);
    }
    Ok((names, indices))
}

/// 生成文本格式文件内容（纯函数，供单元测试与内存格式渲染；XLSX 为二进制格式请使用文件写出接口）。
#[cfg(test)]
pub fn render(
    format: ExportFormat,
    rows: &RawRows,
    table: Option<&str>,
    dialect: Dialect,
    truncated: bool,
) -> Result<String, AppError> {
    render_with_options(format, rows, table, dialect, truncated, true, ',')
}

#[cfg(test)]
pub fn render_with_options(
    format: ExportFormat,
    rows: &RawRows,
    table: Option<&str>,
    dialect: Dialect,
    truncated: bool,
    include_header: bool,
    delimiter: char,
) -> Result<String, AppError> {
    match format {
        ExportFormat::Csv => Ok(csv(rows, include_header, delimiter)),
        ExportFormat::Json => Ok(json(rows)),
        ExportFormat::Ndjson => Ok(ndjson(rows)),
        ExportFormat::Sql => sql(rows, table, dialect, truncated),
        ExportFormat::Xlsx => Err(invalid("XLSX 是二进制工作簿格式，请直接导出到文件")),
    }
}

#[cfg(test)]
fn columns(rows: &RawRows) -> Vec<&str> {
    rows.columns
        .iter()
        .map(|column| column.name.as_str())
        .collect()
}

// ---------------------------------------------------------------------------
// CSV
// ---------------------------------------------------------------------------

/// RFC 4180 的写法：带分隔符、引号、换行的字段加引号，里面的引号写成两个。
///
/// NULL 与空字符串要分得开：NULL 写成不带引号的空字段，空字符串写成 `""`
/// （PostgreSQL 的 `COPY … CSV` 也是这个约定）。行尾用 `\n`，不带 BOM。
#[cfg(test)]
fn csv(rows: &RawRows, include_header: bool, delimiter: char) -> String {
    let mut out = String::with_capacity(64 + rows.rows.len() * 32);
    let sep = delimiter.to_string();
    if include_header {
        let head: Vec<String> = columns(rows)
            .iter()
            .map(|name| csv_field_with(Some(name), delimiter))
            .collect();
        out.push_str(&head.join(&sep));
        out.push('\n');
    }
    for row in &rows.rows {
        write_csv_row(&mut out, row, delimiter);
    }
    out
}

fn write_csv_row(out: &mut String, row: &[DbCell], delimiter: char) {
    for (idx, cell) in row.iter().enumerate() {
        if idx > 0 {
            out.push(delimiter);
        }
        out.push_str(&csv_field_with(cell.value.as_deref(), delimiter));
    }
    out.push('\n');
}

pub fn csv_field_with(value: Option<&str>, delimiter: char) -> String {
    let Some(value) = value else {
        return String::new();
    };
    if value.is_empty() {
        return "\"\"".to_string();
    }
    if value.contains([delimiter, '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

// ---------------------------------------------------------------------------
// JSON & NDJSON
// ---------------------------------------------------------------------------

/// 一个对象数组，每行一个对象（带列名）。值尽量用 JSON 本来的类型：
/// 整数、小数是数字，布尔是 `true` / `false`，NULL 是 `null`，JSON 列原样嵌进去；
/// 表示不了的（`NaN`、`Infinity`、二进制、日期时间、区间、数组……）是字符串。
#[cfg(test)]
fn json(rows: &RawRows) -> String {
    let names = columns(rows);
    let mut out = String::with_capacity(4 + rows.rows.len() * 48);
    out.push_str("[\n");
    for (index, row) in rows.rows.iter().enumerate() {
        write_json_object(&mut out, &names, row);
        if index + 1 < rows.rows.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str("]\n");
    out
}

/// NDJSON：每行一个紧凑 JSON 对象（以 `\n` 结尾），与导入向导的 NDJSON 互为逆运算。
#[cfg(test)]
fn ndjson(rows: &RawRows) -> String {
    let names = columns(rows);
    let mut out = String::with_capacity(rows.rows.len() * 48);
    for row in &rows.rows {
        write_json_object(&mut out, &names, row);
        out.push('\n');
    }
    out
}

fn write_json_object<S: AsRef<str>>(out: &mut String, names: &[S], row: &[DbCell]) {
    out.push('{');
    for (col, cell) in row.iter().enumerate() {
        if col > 0 {
            out.push(',');
        }
        let name = names.get(col).map(AsRef::as_ref).unwrap_or("");
        out.push_str(&quoted(name));
        out.push(':');
        out.push_str(&json_value(cell));
    }
    out.push('}');
}

pub(crate) fn json_value(cell: &DbCell) -> String {
    let Some(text) = cell.value.as_deref() else {
        return "null".to_string();
    };
    match cell.kind {
        CellKind::Null => "null".to_string(),
        CellKind::Int | CellKind::Uint => {
            if looks_like_number(text)
                && (text.parse::<i64>().is_ok() || text.parse::<u64>().is_ok())
            {
                text.to_string()
            } else {
                quoted(text)
            }
        }
        CellKind::Float | CellKind::Numeric => {
            if looks_like_number(text) {
                text.to_string()
            } else {
                // NaN、Infinity 在 JSON 里不是合法的数字
                quoted(text)
            }
        }
        CellKind::Bool => match text.to_ascii_lowercase().as_str() {
            "t" | "true" | "1" | "y" | "yes" => "true".to_string(),
            "f" | "false" | "0" | "n" | "no" => "false".to_string(),
            _ => quoted(text),
        },
        CellKind::Json => {
            // JSON 列的文本本身就是 JSON：原样嵌进去，保持结构
            if serde_json::from_str::<serde_json::Value>(text).is_ok() {
                text.to_string()
            } else {
                quoted(text)
            }
        }
        _ => quoted(text),
    }
}

/// 文本是不是一个合法的 JSON 数字（`-12.5e-3` 这样；不允许 `007`、`.5`、`1.`）。
pub(crate) fn looks_like_number(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    if bytes.first() == Some(&b'-') {
        index += 1;
    }
    let digits_at = |from: usize| -> (bool, usize) {
        let mut end = from;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        (end > from, end)
    };
    let (has_integer, after_integer) = digits_at(index);
    if !has_integer || (bytes[index] == b'0' && after_integer - index > 1) {
        return false;
    }
    index = after_integer;
    if bytes.get(index) == Some(&b'.') {
        let (has_fraction, after_fraction) = digits_at(index + 1);
        if !has_fraction {
            return false;
        }
        index = after_fraction;
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        index += 1;
        if matches!(bytes.get(index), Some(b'+' | b'-')) {
            index += 1;
        }
        let (has_exponent, after_exponent) = digits_at(index);
        if !has_exponent {
            return false;
        }
        index = after_exponent;
    }
    index == bytes.len()
}

fn quoted(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string())
}

// ---------------------------------------------------------------------------
// SQL
// ---------------------------------------------------------------------------

fn validate_sql_table(table: Option<&str>, dialect: Dialect) -> Result<String, AppError> {
    let table = table
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| invalid("导出成 SQL 需要写明表名"))?;
    if table.chars().count() > MAX_TABLE_CHARS {
        return Err(invalid(format!("表名最多 {MAX_TABLE_CHARS} 个字符")));
    }
    if table.chars().any(char::is_control) {
        return Err(invalid("表名不能包含换行或控制字符"));
    }
    let parts: Vec<&str> = table.split('.').map(str::trim).collect();
    if parts.len() > 2 || parts.iter().any(|part| part.is_empty()) {
        return Err(invalid(
            "表名格式不合法（允许「表名」或「库/模式.表名」，且各段不能为空）",
        ));
    }
    Ok(parts
        .into_iter()
        .map(|part| dialect.quote_ident(part))
        .collect::<Vec<_>>()
        .join("."))
}

fn sql_insert_prefix<S: AsRef<str>>(
    quoted_table: &str,
    col_names: &[S],
    dialect: Dialect,
) -> String {
    format!(
        "INSERT INTO {quoted_table} ({}) VALUES ",
        col_names
            .iter()
            .map(|name| dialect.quote_ident(name.as_ref()))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn write_sql_row(out: &mut String, header: &str, row: &[DbCell], dialect: Dialect) {
    out.push_str(header);
    out.push('(');
    for (index, cell) in row.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        out.push_str(&literal(cell, dialect));
    }
    out.push_str(");\n");
}

#[cfg(test)]
fn sql(
    rows: &RawRows,
    table: Option<&str>,
    dialect: Dialect,
    truncated: bool,
) -> Result<String, AppError> {
    let quoted_table = validate_sql_table(table, dialect)?;
    let mut out = String::with_capacity(96 + rows.rows.len() * 48);
    out.push_str(&format!(
        "-- 由 DBHarbor 导出：{} 行，{} 列\n",
        rows.rows.len(),
        rows.columns.len()
    ));
    if truncated {
        out.push_str("-- 结果超过了查询行数上限：这里只有取回的前一部分\n");
    }
    let header = sql_insert_prefix(&quoted_table, &columns(rows), dialect);
    for row in &rows.rows {
        write_sql_row(&mut out, &header, row, dialect);
    }
    Ok(out)
}

/// 一个单元格的 SQL 字面量。宽容而不是严格：数据库给的文本看着不像这种类型的值时，按字符串写出，
/// 不会因为一个古怪的值让整次导出失败。
fn literal(cell: &DbCell, dialect: Dialect) -> String {
    let Some(text) = cell.value.as_deref() else {
        return "NULL".to_string();
    };
    match cell.kind {
        CellKind::Null => "NULL".to_string(),
        CellKind::Int | CellKind::Uint => {
            if looks_like_number(text)
                && (text.parse::<i64>().is_ok() || text.parse::<u64>().is_ok())
            {
                text.to_string()
            } else {
                string_literal(text, dialect)
            }
        }
        CellKind::Float | CellKind::Numeric => {
            if looks_like_number(text) {
                text.to_string()
            } else {
                string_literal(text, dialect)
            }
        }
        CellKind::Bool => {
            let truthy = matches!(
                text.to_ascii_lowercase().as_str(),
                "t" | "true" | "1" | "y" | "yes"
            );
            match dialect {
                Dialect::Postgres => if truthy { "TRUE" } else { "FALSE" }.to_string(),
                _ => if truthy { "1" } else { "0" }.to_string(),
            }
        }
        CellKind::Bytes => {
            // 严检十六进制文本（偶数位且全为 ASCII 十六进制字符），防前端/异常值借 Bytes 注入 SQL
            if text.len().is_multiple_of(2) && text.bytes().all(|b| b.is_ascii_hexdigit()) {
                match dialect {
                    Dialect::Postgres => format!("'\\x{}'::bytea", text.to_ascii_lowercase()),
                    Dialect::Mssql => format!("0x{}", text.to_ascii_lowercase()),
                    _ => format!("X'{}'", text.to_ascii_lowercase()),
                }
            } else {
                string_literal(text, dialect)
            }
        }
        _ => string_literal(text, dialect),
    }
}

fn string_literal(text: &str, dialect: Dialect) -> String {
    match dialect {
        // MySQL 默认把反斜杠当转义字符（sql_mode 不含 NO_BACKSLASH_ESCAPES）
        Dialect::Mysql => format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''")),
        Dialect::Mssql => format!("N'{}'", text.replace('\'', "''")),
        _ => format!("'{}'", text.replace('\'', "''")),
    }
}

// ---------------------------------------------------------------------------
// 目标路径校验与原子安全写盘（0600 临时文件 + hard_link / rename）
// ---------------------------------------------------------------------------

fn same_fs_path(a: &str, b: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        a.eq_ignore_ascii_case(b)
    }
    #[cfg(not(target_os = "macos"))]
    {
        a == b
    }
}

fn same_or_sidecar(dst_str: &str, src_str: &str) -> bool {
    if same_fs_path(dst_str, src_str) {
        return true;
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        if same_fs_path(dst_str, &format!("{src_str}{suffix}")) {
            return true;
        }
    }
    false
}

fn points_to_sqlite_source(dest: &Path, dest_parent: &Path, dest_name: &OsStr, src: &Path) -> bool {
    let Ok(canon_src) = fs::canonicalize(src) else {
        return same_or_sidecar(&dest.to_string_lossy(), &src.to_string_lossy());
    };
    let canon_dest = if dest.exists() {
        fs::canonicalize(dest).ok()
    } else {
        fs::canonicalize(dest_parent)
            .ok()
            .map(|p| p.join(dest_name))
    };
    let Some(canon_dest) = canon_dest else {
        return same_or_sidecar(&dest.to_string_lossy(), &src.to_string_lossy());
    };
    same_or_sidecar(&canon_dest.to_string_lossy(), &canon_src.to_string_lossy())
}

/// 校验目标位置：必须是绝对路径，所在目录必须存在，不能指向目录或特殊文件。
/// 已有同名文件时要调用方明确说可以覆盖。
#[cfg(test)]
pub fn check_target(path: &str, overwrite: bool) -> Result<PathBuf, AppError> {
    check_target_with_source(path, overwrite, None)
}

pub fn check_target_with_source(
    path: &str,
    overwrite: bool,
    source_sqlite: Option<&Path>,
) -> Result<PathBuf, AppError> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(invalid("请选择保存位置"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(invalid("保存位置不能包含换行或控制字符"));
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err(invalid("保存位置需要是绝对路径"));
    }
    // 尾部斜杠路径（如 `/tmp/dir/`）即使目录已存在也不是具体文件
    if trimmed.ends_with('/') || trimmed.ends_with('\\') {
        if path.is_dir() {
            return Err(invalid("保存位置是一个文件夹，请换成文件名"));
        }
        return Err(invalid("保存位置不像一个文件"));
    }
    let Some(file_name) = path.file_name().filter(|name| !name.is_empty()) else {
        return Err(invalid("保存位置不像一个文件"));
    };
    let parent = path.parent().unwrap_or(Path::new("/"));
    if !parent.is_dir() {
        return Err(invalid("保存位置的文件夹不存在"));
    }
    if path.is_dir() {
        return Err(invalid("保存位置是一个文件夹，请换成文件名"));
    }
    if let Ok(meta) = path.symlink_metadata() {
        if !meta.file_type().is_file() {
            return Err(invalid(
                "保存位置指向特殊文件或符号链接，请改选普通文件路径",
            ));
        }
        if !overwrite {
            return Err(invalid(
                "这个位置已经有同名文件了。要替换它，请在保存对话框里确认",
            ));
        }
    }
    if let Some(src) = source_sqlite {
        if points_to_sqlite_source(path, parent, file_name, src) {
            return Err(invalid(
                "导出文件不能覆盖源 SQLite 数据库文件自身（或其 WAL / SHM / Journal 文件），请换一个文件名",
            ));
        }
    }
    Ok(path.to_path_buf())
}

/// 临时文件 RAII 守卫：未完成原子落盘前提前退出（出错、超限、中止）时立即删除临时文件。
struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn create_in(dir: &Path) -> Result<(Self, File), AppError> {
        let path = dir.join(format!(
            ".dbharbor-export-{}.tmp",
            uuid::Uuid::new_v4().simple()
        ));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).read(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts
            .open(&path)
            .map_err(|err| io_err(format!("写不进文件：{err}。请检查这个位置能不能写")))?;
        Ok((Self { path, armed: true }, file))
    }

    fn finalize(mut self, dest: &Path, overwrite: bool) -> Result<u64, AppError> {
        let bytes = fs::metadata(&self.path)
            .map_err(|err| io_err(format!("读取导出文件大小失败：{err}")))?
            .len();
        if overwrite {
            fs::rename(&self.path, dest)
                .map_err(|err| io_err(format!("保存不到这个位置：{err}")))?;
        } else {
            // 未确认覆盖时优先使用 hard_link 原子拦截并发同名文件，仅文件系统不支持硬链接时回退 rename
            match fs::hard_link(&self.path, dest) {
                Ok(()) => {
                    let _ = fs::remove_file(&self.path);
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
                    fs::rename(&self.path, dest)
                        .map_err(|err| io_err(format!("保存不到这个位置：{err}")))?;
                }
                Err(err) => {
                    return Err(io_err(format!("保存不到这个位置：{err}")));
                }
            }
        }
        self.armed = false;
        Ok(bytes)
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// 把文本内容原子写进 `path`（保留既有公开签名供测试使用）。
#[cfg(test)]
pub fn write_atomically(path: &Path, text: &str) -> Result<usize, AppError> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| invalid("保存位置需要是绝对路径"))?;
    let (guard, mut file) = TempFileGuard::create_in(dir)?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.flush())
        .map_err(|err| io_err(format!("写不进文件：{err}。请检查这个位置能不能写")))?;
    drop(file);
    let _ = guard.finalize(path, true)?;
    Ok(text.len())
}

// ---------------------------------------------------------------------------
// 有界流式写出器（CSV / JSON / NDJSON / SQL / XLSX 共用）
// ---------------------------------------------------------------------------

struct BoundedWriter<W: Write> {
    inner: W,
    written: u64,
    limit: u64,
}

impl<W: Write> BoundedWriter<W> {
    fn new(inner: W, limit: u64) -> Self {
        Self {
            inner,
            written: 0,
            limit,
        }
    }

    fn write_str(&mut self, s: &str) -> Result<(), AppError> {
        let next = self.written.saturating_add(s.len() as u64);
        if next > self.limit {
            return Err(invalid(
                "导出的内容超过了单次导出体积上限（1 GiB），请缩小导出范围或拆分成多次导出",
            ));
        }
        self.inner
            .write_all(s.as_bytes())
            .map_err(|err| io_err(format!("写不进文件：{err}。请检查这个位置能不能写")))?;
        self.written = next;
        Ok(())
    }

    fn flush(&mut self) -> Result<(), AppError> {
        self.inner
            .flush()
            .map_err(|err| io_err(format!("刷新导出文件失败：{err}")))
    }
}

struct StreamSpec {
    format: ExportFormat,
    columns: Vec<String>,
    dialect: Dialect,
    /// SQL 模式下已引用好的表名。
    sql_quoted_table: String,
    /// SQL 文件顶部的注释头。
    sql_banner: String,
    /// 是否在 SQL 文件尾追加 `-- 共导出 N 行`（整表流式导出用）。
    sql_footer_count: bool,
    include_header: bool,
    delimiter: char,
    sheet_name: String,
    col_widths: Option<Vec<f64>>,
}

struct StreamOutcome {
    rows: usize,
    truncated_cells: usize,
}

/// 按给定规格，从行迭代器把数据零拷贝流式写入打开的临时文件（支持全部 5 种格式）。
fn write_stream_to_file<I, B, R>(
    file: File,
    spec: &StreamSpec,
    mut batches: I,
) -> Result<StreamOutcome, AppError>
where
    I: Iterator<Item = Result<B, AppError>>,
    B: IntoIterator<Item = R>,
    R: AsRef<[DbCell]>,
{
    if spec.format == ExportFormat::Xlsx {
        let writer = BufWriter::with_capacity(64 * 1024, file);
        let xlsx = StreamingXlsx::new(
            writer,
            &spec.sheet_name,
            spec.columns.clone(),
            spec.col_widths.clone(),
            spec.include_header,
            MAX_EXPORT_BYTES,
        )?;
        let mut total_rows = 0usize;
        let finish = xlsx.write_with(|sink| {
            for batch in batches.by_ref() {
                for row in batch? {
                    if total_rows >= MAX_EXPORT_ROWS {
                        return Err(invalid(format!(
                            "导出的行数超过了单次导出上限（{MAX_EXPORT_ROWS} 行），请缩小导出范围或使用外部备份"
                        )));
                    }
                    sink.write_row(row.as_ref())?;
                    total_rows += 1;
                }
            }
            Ok(())
        })?;
        return Ok(StreamOutcome {
            rows: finish.rows,
            truncated_cells: finish.truncated_cells,
        });
    }

    let mut out = BoundedWriter::new(BufWriter::with_capacity(64 * 1024, file), MAX_EXPORT_BYTES);
    let mut line = String::with_capacity(512);
    let mut total_rows = 0usize;

    match spec.format {
        ExportFormat::Csv => {
            if spec.include_header {
                for (i, name) in spec.columns.iter().enumerate() {
                    if i > 0 {
                        line.push(spec.delimiter);
                    }
                    line.push_str(&csv_field_with(Some(name), spec.delimiter));
                }
                line.push('\n');
                out.write_str(&line)?;
            }
            for batch in batches {
                for row in batch? {
                    if total_rows >= MAX_EXPORT_ROWS {
                        return Err(invalid(format!(
                            "导出的行数超过了单次导出上限（{MAX_EXPORT_ROWS} 行），请缩小导出范围或使用外部备份"
                        )));
                    }
                    line.clear();
                    write_csv_row(&mut line, row.as_ref(), spec.delimiter);
                    out.write_str(&line)?;
                    total_rows += 1;
                }
            }
        }
        ExportFormat::Json => {
            out.write_str("[\n")?;
            let mut first = true;
            for batch in batches {
                for row in batch? {
                    if total_rows >= MAX_EXPORT_ROWS {
                        return Err(invalid(format!(
                            "导出的行数超过了单次导出上限（{MAX_EXPORT_ROWS} 行），请缩小导出范围或使用外部备份"
                        )));
                    }
                    line.clear();
                    if !first {
                        line.push_str(",\n");
                    }
                    first = false;
                    write_json_object(&mut line, &spec.columns, row.as_ref());
                    out.write_str(&line)?;
                    total_rows += 1;
                }
            }
            if !first {
                out.write_str("\n")?;
            }
            out.write_str("]\n")?;
        }
        ExportFormat::Ndjson => {
            for batch in batches {
                for row in batch? {
                    if total_rows >= MAX_EXPORT_ROWS {
                        return Err(invalid(format!(
                            "导出的行数超过了单次导出上限（{MAX_EXPORT_ROWS} 行），请缩小导出范围或使用外部备份"
                        )));
                    }
                    line.clear();
                    write_json_object(&mut line, &spec.columns, row.as_ref());
                    line.push('\n');
                    out.write_str(&line)?;
                    total_rows += 1;
                }
            }
        }
        ExportFormat::Sql => {
            out.write_str(&spec.sql_banner)?;
            let header = sql_insert_prefix(&spec.sql_quoted_table, &spec.columns, spec.dialect);
            for batch in batches {
                for row in batch? {
                    if total_rows >= MAX_EXPORT_ROWS {
                        return Err(invalid(format!(
                            "导出的行数超过了单次导出上限（{MAX_EXPORT_ROWS} 行），请缩小导出范围或使用外部备份"
                        )));
                    }
                    line.clear();
                    write_sql_row(&mut line, &header, row.as_ref(), spec.dialect);
                    out.write_str(&line)?;
                    total_rows += 1;
                }
            }
            if spec.sql_footer_count {
                out.write_str(&format!("-- 共导出 {total_rows} 行\n"))?;
            }
        }
        ExportFormat::Xlsx => unreachable!(),
    }

    out.flush()?;
    Ok(StreamOutcome {
        rows: total_rows,
        truncated_cells: 0,
    })
}

fn truncation_warnings(truncated_cells: usize) -> Vec<String> {
    if truncated_cells == 0 {
        Vec::new()
    } else {
        vec![format!(
            "有 {truncated_cells} 个单元格超过 Excel 单个单元格 {MAX_XLSX_CELL_UTF16} 字符上限，已截断以免工作簿损坏；如需完整原文请改用 CSV / JSON / NDJSON"
        )]
    }
}

fn sample_xlsx_widths(columns: &[String], rows: &[Vec<DbCell>]) -> Vec<f64> {
    let mut widths: Vec<f64> = columns
        .iter()
        .map(|name| {
            let w: f64 = name
                .chars()
                .map(|c| if c.is_ascii() { 1.1 } else { 2.0 })
                .sum();
            w + 4.0
        })
        .collect();
    for row in rows.iter().take(200) {
        for (idx, cell) in row.iter().enumerate() {
            let Some(slot) = widths.get_mut(idx) else {
                break;
            };
            if let Some(val) = cell.value.as_deref() {
                let first_line = val.lines().next().unwrap_or("");
                let w: f64 = first_line
                    .chars()
                    .take(60)
                    .map(|c| if c.is_ascii() { 1.05 } else { 2.0 })
                    .sum();
                if w + 3.0 > *slot {
                    *slot = w + 3.0;
                }
            }
        }
    }
    for w in &mut widths {
        *w = w.clamp(10.0, 50.0);
    }
    widths
}

/// 导出内存中的查询结果（`editor_export` 使用），支持 CSV / JSON / NDJSON / SQL / XLSX。
pub fn export_raw_rows_to_file(
    request: &ExportRequest,
    rows: &RawRows,
    dialect: Dialect,
    source_sqlite: Option<&Path>,
) -> Result<ExportReport, AppError> {
    let target = check_target_with_source(&request.path, request.overwrite, source_sqlite)?;
    let delimiter = parse_delimiter(request.delimiter.as_deref())?;
    let col_names: Vec<String> = rows.columns.iter().map(|c| c.name.clone()).collect();
    let sql_quoted_table = if request.format == ExportFormat::Sql {
        validate_sql_table(request.table.as_deref(), dialect)?
    } else {
        String::new()
    };
    let mut sql_banner = format!(
        "-- 由 DBHarbor 导出：{} 行，{} 列\n",
        rows.rows.len(),
        col_names.len()
    );
    if request.truncated {
        sql_banner.push_str("-- 结果超过了查询行数上限：这里只有取回的前一部分\n");
    }
    let sheet_name = request
        .sheet_name
        .as_deref()
        .or(request.table.as_deref())
        .unwrap_or("查询结果")
        .to_string();
    let col_widths =
        (request.format == ExportFormat::Xlsx).then(|| sample_xlsx_widths(&col_names, &rows.rows));
    let spec = StreamSpec {
        format: request.format,
        columns: col_names.clone(),
        dialect,
        sql_quoted_table,
        sql_banner,
        sql_footer_count: false,
        include_header: request.include_header,
        delimiter,
        sheet_name,
        col_widths,
    };

    let dir = target
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .ok_or_else(|| invalid("保存位置需要是绝对路径"))?;
    let (guard, file) = TempFileGuard::create_in(dir)?;
    let outcome = write_stream_to_file(file, &spec, std::iter::once(Ok(rows.rows.as_slice())))?;
    let bytes = guard.finalize(&target, request.overwrite)?;
    Ok(ExportReport {
        path: request.path.trim().to_string(),
        rows: outcome.rows,
        columns: col_names.len(),
        bytes,
        warnings: truncation_warnings(outcome.truncated_cells),
    })
}

// 只给读取器使用的投影。保留已核对的驱动列表达式和类型，不拼用户输入。
fn project(image: &mut crate::drivers::ImageTable, indices: &[usize]) {
    image.select = indices.iter().map(|&i| image.select[i].clone()).collect();
    if !image.kinds.is_empty() {
        image.kinds = indices.iter().map(|&i| image.kinds[i]).collect();
    }
    image.info.columns = indices
        .iter()
        .map(|&i| image.info.columns[i].clone())
        .collect();
}

/// 整表 / 视图只读流式导出（`table_export` 使用）。
pub async fn export_table_streaming(
    connections: &ConnectionService,
    request: TableExportRequest,
) -> Result<ExportReport, AppError> {
    let config = connections.config_of(&request.connection_id)?;
    let source_sqlite = match &config.target {
        ConnectionTarget::Sqlite { path } => Some(PathBuf::from(path)),
        _ => None,
    };
    let target =
        check_target_with_source(&request.path, request.overwrite, source_sqlite.as_deref())?;
    let delimiter = parse_delimiter(request.delimiter.as_deref())?;
    let session = connections.session(&request.connection_id)?;
    let dialect = session.dialect();

    let table_name = request.table.trim();
    if table_name.is_empty() {
        return Err(invalid("请指定要导出的表或视图名"));
    }
    let mut image = session.image_table(table_name).await?;
    let available_cols: Vec<String> = image.info.columns.iter().map(|c| c.name.clone()).collect();
    let (selected_cols, selected_indices) =
        resolve_selected_columns(&available_cols, &request.columns)?;

    let short_sheet = table_name
        .rsplit_once('.')
        .map(|(_, short)| short)
        .unwrap_or(table_name)
        .to_string();
    let sql_banner = format!(
        "-- 由 DBHarbor 整表导出：{}（{} 列）\n",
        table_name.replace(['\r', '\n'], " "),
        selected_cols.len()
    );
    let spec = StreamSpec {
        format: request.format,
        columns: selected_cols.clone(),
        dialect,
        sql_quoted_table: image.qualified.clone(),
        sql_banner,
        sql_footer_count: true,
        include_header: request.include_header,
        delimiter,
        sheet_name: short_sheet,
        col_widths: None,
    };

    let dir = target
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .ok_or_else(|| invalid("保存位置需要是绝对路径"))?
        .to_path_buf();
    let (guard, file) = TempFileGuard::create_in(&dir)?;

    // 异步有界通道（容量 4 批 = 2,000 行）：读端异步 .await 背压不阻塞 Tokio worker，
    // 写端放在阻塞线程池用 blocking_recv 顺序完成列投影、编码、Deflate 压缩与落盘
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<RowImage>>(4);
    project(&mut image, &selected_indices);
    let task = crate::jobs::current();
    let writer_handle = tokio::task::spawn_blocking(move || {
        let mut count = 0;
        let batches = std::iter::from_fn(move || rx.blocking_recv()).map(|batch| {
            if let Some(task) = &task {
                task.check()?;
                task.update(crate::jobs::Phase::Writing, count, 0, 0);
                count += batch.len() as u64;
            }
            Ok(batch)
        });
        write_stream_to_file(file, &spec, batches)
    });

    let stream_res = session.stream_table(&image, tx).await;

    let writer_res = writer_handle
        .await
        .map_err(|_| AppError::internal("导出写入线程异常终止"))?;

    // 若写线程先因上限 / 磁盘错误中止，优先返回写线程的具体原因（而非通道关闭内部错误）
    let outcome = match (writer_res, stream_res) {
        (Err(w_err), _) => return Err(w_err),
        (Ok(_), Err(s_err)) => return Err(s_err),
        (Ok(ok), Ok(_)) => ok,
    };

    if let Some(task) = crate::jobs::current() {
        task.finalize()?;
    }
    let bytes = guard.finalize(&target, request.overwrite)?;
    Ok(ExportReport {
        path: request.path.trim().to_string(),
        rows: outcome.rows,
        columns: selected_cols.len(),
        bytes,
        warnings: truncation_warnings(outcome.truncated_cells),
    })
}

#[cfg(test)]
#[path = "export_tests.rs"]
mod tests;
