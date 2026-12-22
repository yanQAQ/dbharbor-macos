//! 导入文件的解析：CSV / TSV、JSON（对象数组）、NDJSON（一行一个对象）。
//!
//! 只读文件，只产出"一行的文本值"，不碰数据库。这里不猜类型、也不改值：写进数据库时值以文本交给服务器，
//! 按目标列的类型解析与校验（见 `safety::load`）。数字照文件里的原文给出，不经浮点，不丢精度。

pub mod csv;
pub mod json;

#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    error::{AppError, ErrorCode},
    safety::load::LoadMode,
};

/// 导入文件最大这么多字节。能写进一个事务的数据远用不到这么大。
pub const MAX_FILE_BYTES: u64 = 1 << 30;
/// 一条记录最多这么多列。
pub const MAX_COLUMNS: usize = 4096;
/// 单个值最多这么多字节（与服务型数据库单条语句的上限同一个量级）。
pub const MAX_FIELD_BYTES: usize = 64 << 20;
/// 一条记录（JSON 的一个对象）最多这么多字节。
pub const MAX_RECORD_BYTES: usize = 64 << 20;
/// 预览给前这么多行。
pub const PREVIEW_ROWS: usize = 20;
/// 预览里每个值最多给前这么多字符。
pub const PREVIEW_CHARS: usize = 200;
/// 一次最多报出多少处对不上的地方。
pub const MAX_PROBLEMS: usize = 20;
/// 报错里引用的值最多这么长。
pub const PROBLEM_CHARS: usize = 120;

/// 文件的格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportFormat {
    Csv,
    Tsv,
    Json,
    NdJson,
}

/// 读文件的选项，由用户在导入向导里选。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportOptions {
    /// CSV：第一行是列名。
    #[serde(default = "yes")]
    pub header: bool,
    /// CSV：空字符串也当作 NULL。默认只有不带引号的空字段是 NULL，`""` 是空字符串。
    #[serde(default)]
    pub empty_is_null: bool,
    /// CSV：分隔符，一个字符；不给或为空时按第一行自动判断。
    #[serde(default)]
    pub delimiter: Option<String>,
}

fn yes() -> bool {
    true
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            header: true,
            empty_is_null: false,
            delimiter: None,
        }
    }
}

/// 预览一个文件：只读列名和前 [`PREVIEW_ROWS`] 行。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportPreviewRequest {
    /// 文件的绝对路径（系统的"打开"对话框给的）。
    pub path: String,
    /// 不给时按扩展名判断，认不出的扩展名按内容判断。
    pub format: Option<ImportFormat>,
    #[serde(default)]
    pub options: ImportOptions,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportPreview {
    /// 文件名（不含路径）。
    pub name: String,
    pub bytes: u64,
    /// 实际按哪种格式读出来的。
    pub format: ImportFormat,
    /// CSV 实际用的分隔符。
    pub delimiter: Option<String>,
    /// 文件的列：CSV 是列名那一行（没有列名时是 `column1`、`column2`…），JSON 是第一条记录的键。
    pub columns: Vec<String>,
    /// 前 [`PREVIEW_ROWS`] 行，与 `columns` 对齐；NULL 是 `None`，长值截到 [`PREVIEW_CHARS`] 个字符。
    pub sample: Vec<Vec<Option<String>>>,
}

/// 文件的哪一列写到目标表的哪一列。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportMapping {
    /// 文件里的列名，就是预览时看到的那个。评估时文件里这一列叫的不是这个名字，说明文件被改过：拒绝。
    pub from: String,
    /// 目标表的列（下标）；`None` 表示这一列不导入。
    pub to: Option<usize>,
}

/// 评估一次导入要用的东西。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportRequest {
    pub path: String,
    pub format: Option<ImportFormat>,
    #[serde(default)]
    pub options: ImportOptions,
    /// 目标表（对象树里的名字）。
    pub table: String,
    /// 与预览的 `columns` 一一对应。
    pub mapping: Vec<ImportMapping>,
    pub mode: LoadMode,
}

/// 文件里一处读不了、或者对不上目标列类型的地方。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportProblem {
    /// 第几行：CSV 是文件里的行号（列名那一行算第 1 行），JSON 是这条记录所在的行。
    pub row: u64,
    /// 出问题的列：文件里的列名，或者它要写进的目标列名；定位不到列时为空。
    pub column: String,
    /// 读到的值（截到 [`PROBLEM_CHARS`] 个字符）；NULL 是 `None`。
    pub value: Option<String>,
    pub reason: String,
}

impl ImportProblem {
    /// 给人看的一句话：`第 3 行的「price」不是合法的 64 位整数`，或者 `第 12 行：有字段的引号没有闭合`。
    pub fn describe(&self) -> String {
        if self.column.is_empty() {
            format!("第 {} 行：{}", self.row, self.reason)
        } else {
            format!("第 {} 行的「{}」{}", self.row, self.column, self.reason)
        }
    }
}

/// 把文件里的几处问题合成一个错误：一处时说明白是哪里，多了就逐处列出（最多 [`MAX_PROBLEMS`] 处）。
/// 详情在 `details.problems` 里，界面上逐条展示。
pub(crate) fn problems_error(problems: Vec<ImportProblem>) -> AppError {
    assert!(!problems.is_empty());
    let capped = problems.len() >= MAX_PROBLEMS;
    let message = match problems.as_slice() {
        [one] => format!("文件里有一处对不上：{}。没有执行任何操作", one.describe()),
        _ => format!(
            "文件里有 {} 处对不上{}。没有执行任何操作",
            problems.len(),
            if capped {
                "（只列出了前面几处）"
            } else {
                ""
            }
        ),
    };
    AppError::with_details(
        ErrorCode::Validation,
        message,
        serde_json::json!({ "problems": problems }),
    )
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

/// 截到前 `limit` 个字符；截掉了在末尾加省略号。
pub(crate) fn cut(text: &str, limit: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// 打开所选的文件。路径必须是绝对的；打开之后在文件本身上确认它是读得到的普通文件、且不超过 [`MAX_FILE_BYTES`]。
/// 路径两端的空白不替人去掉——文件名里本来就可以有空格。
///
/// 先打开、后确认（不是先查再打开）：查完再打开的话，中间被人换成管道就会卡在打开上，所以打开时不停等；
/// 确认的是已经打开的那个文件，之后读的也只会是它。
fn open_file(path: &str) -> Result<(PathBuf, BufReader<File>, u64), AppError> {
    if path.trim().is_empty() {
        return Err(invalid("请选择要导入的文件"));
    }
    let path = Path::new(path);
    if !crate::file_paths::is_absolute_file_path(path) {
        return Err(invalid("要导入的文件需要用绝对路径"));
    }
    let file = open_without_waiting(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => invalid("所选的文件已经不在了，请重新选择"),
        // Windows 打开文件夹时会直接返回 AccessDenied，不能等到读取句柄元数据时再判断。
        std::io::ErrorKind::PermissionDenied if path.is_dir() => {
            invalid("所选的不是普通文件，不能导入")
        }
        std::io::ErrorKind::PermissionDenied => invalid("没有权限读取所选的文件"),
        _ => AppError::new(ErrorCode::Io, format!("读不了所选的文件：{err}")),
    })?;
    let meta = file
        .metadata()
        .map_err(|err| AppError::new(ErrorCode::Io, format!("读不了所选的文件：{err}")))?;
    // 文件夹、设备、管道都不能当文件读
    if !meta.is_file() {
        return Err(invalid("所选的不是普通文件，不能导入"));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(invalid(format!(
            "文件太大（超过 {} MB）。请把数据拆成几个文件，分几次导入",
            MAX_FILE_BYTES >> 20
        )));
    }
    Ok((
        path.to_path_buf(),
        BufReader::with_capacity(64 << 10, file),
        meta.len(),
    ))
}

/// 打开一个文件来读，不停等。"不停等"只对管道这类东西有意义（打开一个没人写的管道会一直等到有人来写为止）；
/// 对普通文件没有影响。
#[cfg(unix)]
fn open_without_waiting(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
fn open_without_waiting(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

/// 按扩展名判断格式；认不出的返回 `None`，由调用方按内容判断。
fn format_by_name(path: &Path) -> Option<ImportFormat> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "csv" => Some(ImportFormat::Csv),
        "tsv" | "tab" => Some(ImportFormat::Tsv),
        "json" => Some(ImportFormat::Json),
        "ndjson" | "jsonl" => Some(ImportFormat::NdJson),
        _ => None,
    }
}

/// 按内容判断：第一个非空白字节是 `[` 或 `{` 就是 JSON，否则按 CSV。只看不动。
fn format_by_content(reader: &mut BufReader<File>) -> Result<ImportFormat, AppError> {
    loop {
        let buffer = reader
            .fill_buf()
            .map_err(|err| AppError::new(ErrorCode::Io, format!("读不了所选的文件：{err}")))?;
        let Some(byte) = buffer.iter().find(|byte| !byte.is_ascii_whitespace()) else {
            if buffer.is_empty() {
                // 空文件（或只有空白）：按 CSV 读，那边会报"文件是空的"
                return Ok(ImportFormat::Csv);
            }
            let length = buffer.len();
            reader.consume(length);
            continue;
        };
        return Ok(if matches!(byte, b'[' | b'{') {
            ImportFormat::Json
        } else {
            ImportFormat::Csv
        });
    }
}

/// 选项里的分隔符。只去掉首尾的空格——制表符本身可能就是分隔符，不能一起去掉。
/// 什么都没给（空串或只有空格）返回 `None`：按第一行自动判断。
fn delimiter_byte(text: &str) -> Result<Option<u8>, AppError> {
    let trimmed = text.trim_matches(' ');
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut chars = trimmed.chars();
    let delimiter = match (chars.next(), chars.next()) {
        (Some(one), None) => one,
        _ => return Err(invalid("分隔符只能是一个字符")),
    };
    if !delimiter.is_ascii() || matches!(delimiter, '"' | '\r' | '\n') {
        return Err(invalid("分隔符不能是引号或换行"));
    }
    Ok(Some(delimiter as u8))
}

fn csv_error(err: &csv::CsvError) -> AppError {
    AppError::new(
        ErrorCode::Validation,
        format!("读不了这个文件：第 {} 行{}", err.line, err.reason),
    )
}

fn csv_columns(first: &[csv::Field], header: bool) -> Vec<String> {
    if header {
        first
            .iter()
            .enumerate()
            .map(|(index, field)| {
                let name = field.text.trim();
                if name.is_empty() {
                    // 列名那一行空着的列按位置起名，界面上照样能对应
                    format!("column{}", index + 1)
                } else {
                    name.to_string()
                }
            })
            .collect()
    } else {
        (1..=first.len())
            .map(|index| format!("column{index}"))
            .collect()
    }
}

/// 一条 CSV 记录对齐到列上：短了的补 NULL，长了的报错。
fn csv_row(
    fields: Vec<csv::Field>,
    columns: &[String],
    empty_is_null: bool,
    line: u64,
) -> Result<Vec<Option<String>>, ImportProblem> {
    let extra = fields.len().saturating_sub(columns.len());
    if extra > 0 {
        return Err(ImportProblem {
            row: line,
            column: String::new(),
            value: None,
            reason: format!(
                "多出 {extra} 个字段（这一行有 {} 个，前面是 {} 个）",
                fields.len(),
                columns.len()
            ),
        });
    }
    let mut row: Vec<Option<String>> = fields
        .iter()
        .map(|field| field.value(empty_is_null))
        .collect();
    row.resize(columns.len(), None);
    Ok(row)
}

/// 一条 JSON 记录对齐到列上：第一条记录里没有的列报错，这条记录里缺的列是 NULL。
fn json_row(
    record: json::Record,
    columns: &[String],
    positions: &HashMap<String, usize>,
) -> Result<Vec<Option<String>>, ImportProblem> {
    let mut row = vec![None; columns.len()];
    for (key, value) in record.cells {
        let Some(&index) = positions.get(&key) else {
            return Err(ImportProblem {
                row: record.line,
                column: key,
                value: value.map(|text| cut(&text, PROBLEM_CHARS)),
                reason: "这一列在文件的第一条记录里没有".to_string(),
            });
        };
        row[index] = value;
    }
    Ok(row)
}

enum Rows {
    Csv {
        rows: csv::CsvRows,
        empty_is_null: bool,
    },
    Json {
        rows: json::JsonRows,
        positions: HashMap<String, usize>,
    },
}

/// 打开的一个导入文件：列名已经读出来，数据行可以逐条往外取。只读文件，不碰数据库。
pub struct ImportFile {
    name: String,
    bytes: u64,
    format: ImportFormat,
    delimiter: Option<String>,
    columns: Vec<String>,
    rows: Rows,
    pending: Option<Vec<Option<String>>>,
    line: u64,
}

impl ImportFile {
    pub fn open(
        path: &str,
        format: Option<ImportFormat>,
        options: &ImportOptions,
    ) -> Result<Self, AppError> {
        let (path, mut reader, bytes) = open_file(path)?;
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let format = match format.or_else(|| format_by_name(&path)) {
            Some(format) => format,
            None => format_by_content(&mut reader)?,
        };
        if matches!(format, ImportFormat::Json | ImportFormat::NdJson) {
            let mut rows = json::JsonRows::new(Box::new(reader))
                .map_err(|problem| problems_error(vec![problem]))?;
            let one = |problem| problems_error(vec![problem]);
            let first = rows
                .next()
                .map_err(one)?
                .ok_or_else(|| invalid("文件里没有记录"))?;
            // 第一条记录定下有哪些列
            if first.cells.len() > MAX_COLUMNS {
                return Err(invalid(format!("文件的列超过 {MAX_COLUMNS} 个")));
            }
            let columns: Vec<String> = first.cells.iter().map(|(key, _)| key.clone()).collect();
            let positions = columns
                .iter()
                .enumerate()
                .map(|(index, key)| (key.clone(), index))
                .collect();
            let line = first.line;
            let pending = Some(json_row(first, &columns, &positions).map_err(one)?);
            let format = if rows.is_array() {
                ImportFormat::Json
            } else {
                ImportFormat::NdJson
            };
            return Ok(Self {
                name,
                bytes,
                format,
                delimiter: None,
                columns,
                rows: Rows::Json { rows, positions },
                pending,
                line,
            });
        }
        // TSV 默认按制表符；给了别的分隔符就以它为准
        let delimiter = match (format, options.delimiter.as_deref()) {
            (ImportFormat::Tsv, None) => Some(b'\t'),
            (_, Some(text)) => delimiter_byte(text)?,
            (_, None) => None,
        };
        let mut rows = csv::CsvRows::new(reader, delimiter).map_err(|err| csv_error(&err))?;
        let first = rows
            .next()
            .map_err(|err| csv_error(&err))?
            .ok_or_else(|| invalid("文件是空的"))?;
        let columns = csv_columns(&first, options.header);
        let one = |problem| problems_error(vec![problem]);
        // 第一行是列名时它不是数据；没有列名时它就是第一条数据
        let (pending, line) = if options.header {
            (None, rows.line())
        } else {
            let line = rows.line();
            (
                Some(csv_row(first, &columns, options.empty_is_null, line).map_err(one)?),
                line,
            )
        };
        Ok(Self {
            name,
            bytes,
            format,
            delimiter: Some((rows.delimiter() as char).to_string()),
            columns,
            rows: Rows::Csv {
                rows,
                empty_is_null: options.empty_is_null,
            },
            pending,
            line,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn format(&self) -> ImportFormat {
        self.format
    }

    pub fn delimiter(&self) -> Option<&str> {
        self.delimiter.as_deref()
    }

    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// 刚交出的那一行在文件里的位置（行号）。
    pub fn line(&self) -> u64 {
        self.line
    }

    /// 下一条数据行，与 [`Self::columns`] 对齐；文件读完返回 `None`。
    pub fn next_row(&mut self) -> Result<Option<Vec<Option<String>>>, ImportProblem> {
        if let Some(row) = self.pending.take() {
            return Ok(Some(row));
        }
        match &mut self.rows {
            Rows::Csv {
                rows,
                empty_is_null,
            } => match rows.next().map_err(|err| ImportProblem {
                row: err.line,
                column: String::new(),
                value: None,
                reason: err.reason,
            })? {
                Some(fields) => {
                    self.line = rows.line();
                    csv_row(fields, &self.columns, *empty_is_null, self.line).map(Some)
                }
                None => Ok(None),
            },
            Rows::Json { rows, positions } => match rows.next()? {
                Some(record) => {
                    self.line = record.line;
                    json_row(record, &self.columns, positions).map(Some)
                }
                None => Ok(None),
            },
        }
    }
}

/// 预览：读出列名和前 [`PREVIEW_ROWS`] 行。文件读不下去时给出是哪一行、为什么。
pub fn preview(request: &ImportPreviewRequest) -> Result<ImportPreview, AppError> {
    let mut file = ImportFile::open(&request.path, request.format, &request.options)?;
    let mut sample = Vec::new();
    while sample.len() < PREVIEW_ROWS {
        let Some(row) = file
            .next_row()
            .map_err(|problem| problems_error(vec![problem]))?
        else {
            break;
        };
        sample.push(
            row.into_iter()
                .map(|value| value.map(|text| cut(&text, PREVIEW_CHARS)))
                .collect(),
        );
    }
    Ok(ImportPreview {
        name: file.name().to_string(),
        bytes: file.bytes(),
        format: file.format(),
        delimiter: file.delimiter().map(str::to_string),
        columns: file.columns().to_vec(),
        sample,
    })
}
