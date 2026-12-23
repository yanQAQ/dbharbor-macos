//! 驱动层的统一值类型与数据传输对象。
//!
//! 前端、command 层和所有驱动之间只传这些类型；每种数据库驱动在自己内部与原生类型互转。
//! 结构体序列化成 camelCase，与前端 `lib/types.ts` 一一对应。

use serde::{Deserialize, Serialize};

use crate::error::{AppError, ErrorCode};

/// 单次查询允许的最大行数，防止一次把整张大表拉进内存。
pub const MAX_PAGE_SIZE: u64 = 2000;
/// 一次提交允许的最大语句数。超出视为误操作，直接拒绝；分级和阈值在 P3 的闸门里细化。
pub const MAX_STATEMENTS_PER_CHANGESET: usize = 1000;

/// 数据库里的一个值。
///
/// 数值、文本、二进制用原生类型承载；其余类型（精确小数、日期时间、JSON、UUID、区间、数组）
/// 保留数据库给出的**规范文本**——它们写回去时原样交给服务器解析，不经过任何中间转换，
/// 所以 `numeric(10,4)` 的 `1.2300`、带微秒的时间、数组的写法都不会在往返中走样。
#[derive(Debug, Clone, PartialEq)]
pub enum DbValue {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
    /// `kind` 只会是精确小数、JSON、UUID、日期、时间、日期时间、区间、数组这几种。
    Typed(CellKind, String),
}

/// 浮点数的最短可往返十进制文本。
pub(crate) fn format_f64(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    ryu::Buffer::new().format(value).to_string()
}

/// 单元格在线上的类型标记。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CellKind {
    Null,
    Bool,
    Int,
    Uint,
    Float,
    /// 精确小数（`DECIMAL` / `NUMERIC`），以十进制文本承载。
    Numeric,
    Text,
    Bytes,
    Json,
    Uuid,
    Date,
    Time,
    DateTime,
    /// 日期时间间隔（PostgreSQL `interval`）。
    Interval,
    /// 数组（PostgreSQL），值是数组的文本写法，例如 `{1,2,3}`。
    Array,
}

/// IPC 上的单元格值。
///
/// 数值也用字符串传输：64 位整数超过 2^53 时 JS 的 Number 会丢精度，而主键恰好常见 64 位整数。
/// 二进制用十六进制文本。前端把它当作不透明的值原样回传，只有 `kind` 需要理解（决定怎么渲染）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbCell {
    pub kind: CellKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

fn invalid_cell(reason: &str) -> AppError {
    AppError::new(ErrorCode::Validation, format!("单元格的值无效：{reason}"))
}

impl DbCell {
    /// 还原成数据库值。类型与值对不上一律拒绝，不猜测、不纠正。
    pub fn to_value(&self) -> Result<DbValue, AppError> {
        let text = match self.value.as_deref() {
            Some(text) => text,
            None => {
                return match self.kind {
                    CellKind::Null => Ok(DbValue::Null),
                    _ => Err(invalid_cell("类型与值不匹配")),
                };
            }
        };
        match self.kind {
            CellKind::Null => Err(invalid_cell("类型与值不匹配")),
            CellKind::Bool => parse_bool(text)
                .map(DbValue::Bool)
                .ok_or_else(|| invalid_cell("不是合法的布尔值（可写 true / false）")),
            CellKind::Int => text
                .parse::<i64>()
                .map(DbValue::Int)
                .map_err(|_| invalid_cell("不是合法的 64 位整数")),
            CellKind::Uint => text
                .parse::<u64>()
                .map(DbValue::UInt)
                .map_err(|_| invalid_cell("不是合法的无符号 64 位整数")),
            CellKind::Float => {
                let value: f64 = text
                    .trim()
                    .parse()
                    .map_err(|_| invalid_cell("不是合法的数值"))?;
                // NaN 能不能存由驱动决定：SQLite 会把它悄悄存成 NULL，MySQL 也不认；PostgreSQL 支持。
                Ok(DbValue::Float(value))
            }
            CellKind::Numeric => {
                if !is_decimal(text) {
                    return Err(invalid_cell("不是合法的十进制数"));
                }
                Ok(DbValue::Typed(CellKind::Numeric, text.trim().to_string()))
            }
            CellKind::Text => Ok(DbValue::Text(text.to_string())),
            CellKind::Bytes => hex_decode(text).map(DbValue::Bytes),
            CellKind::Json => serde_json::from_str::<serde_json::Value>(text)
                .map_err(|_| invalid_cell("不是合法的 JSON"))
                .map(|_| DbValue::Typed(CellKind::Json, text.to_string())),
            CellKind::Uuid => normalize_uuid(text)
                .map(|canonical| DbValue::Typed(CellKind::Uuid, canonical))
                .ok_or_else(|| invalid_cell("不是合法的 UUID")),
            CellKind::Date => {
                if is_infinity(text) || is_date(text) {
                    Ok(DbValue::Typed(CellKind::Date, text.to_string()))
                } else {
                    Err(invalid_cell("日期应写成 2026-12-31 这样的形式"))
                }
            }
            CellKind::Time => {
                if is_clock(split_time_zone(text).0) {
                    Ok(DbValue::Typed(CellKind::Time, text.to_string()))
                } else {
                    Err(invalid_cell("时间应写成 12:34:56 这样的形式"))
                }
            }
            CellKind::DateTime => {
                let ok = is_infinity(text)
                    || split_date_time(text)
                        .is_some_and(|(date, clock)| is_date(date) && is_clock(clock));
                if ok {
                    Ok(DbValue::Typed(CellKind::DateTime, text.to_string()))
                } else {
                    Err(invalid_cell(
                        "日期时间应写成 2026-12-31 23:59:59 这样的形式",
                    ))
                }
            }
            CellKind::Interval => {
                if text.trim().is_empty() {
                    Err(invalid_cell("区间不能为空"))
                } else {
                    Ok(DbValue::Typed(CellKind::Interval, text.to_string()))
                }
            }
            CellKind::Array => {
                if text.trim().is_empty() {
                    Err(invalid_cell("数组不能为空"))
                } else {
                    Ok(DbValue::Typed(CellKind::Array, text.to_string()))
                }
            }
        }
    }
}

impl DbValue {
    pub fn to_cell(&self) -> DbCell {
        let (kind, value) = match self {
            DbValue::Null => (CellKind::Null, None),
            DbValue::Bool(v) => (CellKind::Bool, Some(v.to_string())),
            DbValue::Int(v) => (CellKind::Int, Some(v.to_string())),
            DbValue::UInt(v) => (CellKind::Uint, Some(v.to_string())),
            DbValue::Float(v) => (CellKind::Float, Some(format_f64(*v))),
            DbValue::Text(s) => (CellKind::Text, Some(s.clone())),
            DbValue::Bytes(b) => (CellKind::Bytes, Some(hex_encode(b))),
            DbValue::Typed(kind, text) => (*kind, Some(text.clone())),
        };
        DbCell { kind, value }
    }
}

/// 布尔值的宽松写法，与 PostgreSQL 接受的拼写一致。规范化成 `true` / `false`。
pub(crate) fn parse_bool(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "true" | "t" | "yes" | "on" | "1" => Some(true),
        "false" | "f" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

fn is_infinity(text: &str) -> bool {
    matches!(text.trim(), "infinity" | "-infinity")
}

pub(super) fn all_ascii_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

pub(super) fn is_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && all_ascii_digits(&text[0..4])
        && all_ascii_digits(&text[5..7])
        && all_ascii_digits(&text[8..10])
}

/// `HH:MM[:SS[.小数]]`。秒可以省略（MySQL 与 PostgreSQL 都接受 `12:34`）。
pub(super) fn is_clock(text: &str) -> bool {
    let bytes = text.as_bytes();
    if !text.is_ascii()
        || bytes.len() < 5
        || bytes[2] != b':'
        || !all_ascii_digits(&text[0..2])
        || !all_ascii_digits(&text[3..5])
    {
        return false;
    }
    if bytes.len() == 5 {
        return true;
    }
    if bytes[5] != b':' {
        return false;
    }
    let (seconds, fraction) = match text[6..].find('.') {
        Some(dot) => (&text[6..6 + dot], Some(&text[7 + dot..])),
        None => (&text[6..], None),
    };
    seconds.len() == 2
        && all_ascii_digits(seconds)
        && fraction.is_none_or(|digits| {
            !digits.is_empty() && digits.len() <= 9 && all_ascii_digits(digits)
        })
}

/// 把末尾的时区偏移（`Z`、`+08`、`+08:00`）切掉，返回（去掉时区的部分，时区）。
///
/// 时钟部分不含正负号，所以只在最后一个空格或 `T` 之后找，免得把日期里的 `-` 当成时区。
fn split_time_zone(text: &str) -> (&str, &str) {
    let text = text.trim();
    let clock_start = text.rfind([' ', 'T', 't']).map_or(0, |index| index + 1);
    let tail = &text[clock_start..];
    if let Some(stem) = tail.strip_suffix(['Z', 'z']) {
        return (&text[..clock_start + stem.len()], "Z");
    }
    if let Some(sign) = tail.find(['+', '-']) {
        let zone = &tail[sign..];
        if is_zone(zone) {
            return (&text[..clock_start + sign], zone);
        }
    }
    (text, "")
}

/// `+08`、`+08:00`、`+08:00:00`。
fn is_zone(zone: &str) -> bool {
    let parts: Vec<&str> = zone[1..].split(':').collect();
    matches!(parts.as_slice(), [_] | [_, _] | [_, _, _])
        && parts
            .iter()
            .all(|part| part.len() == 2 && all_ascii_digits(part))
}

fn split_date_time(text: &str) -> Option<(&str, &str)> {
    let (stem, _) = split_time_zone(text);
    let separator = stem.find([' ', 'T', 't'])?;
    Some((&stem[..separator], &stem[separator + 1..]))
}

/// 十进制数：`123`、`-1.5`、`.25`、`1e-8`，以及 PostgreSQL 数值类型支持的 `NaN`、`Infinity`。
pub(super) fn is_decimal(text: &str) -> bool {
    let text = text.trim();
    if matches!(text, "NaN" | "Infinity" | "-Infinity") {
        return true;
    }
    let body = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (mantissa, exponent) = match body.find(['e', 'E']) {
        Some(index) => (&body[..index], Some(&body[index + 1..])),
        None => (body, None),
    };
    let mantissa_ok = match mantissa.find('.') {
        Some(dot) => {
            let (whole, fraction) = (&mantissa[..dot], &mantissa[dot + 1..]);
            (!whole.is_empty() || !fraction.is_empty())
                && (whole.is_empty() || all_ascii_digits(whole))
                && (fraction.is_empty() || all_ascii_digits(fraction))
        }
        None => all_ascii_digits(mantissa),
    };
    mantissa_ok
        && exponent.is_none_or(|exponent| {
            let digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
            all_ascii_digits(digits)
        })
}

/// 接受带或不带连字符的 UUID，统一成小写、带连字符的形式。
fn normalize_uuid(text: &str) -> Option<String> {
    let text = text.trim();
    let hex: String = if text.len() == 36 {
        let bytes = text.as_bytes();
        if bytes[8] != b'-' || bytes[13] != b'-' || bytes[18] != b'-' || bytes[23] != b'-' {
            return None;
        }
        text.chars().filter(|c| *c != '-').collect()
    } else if text.len() == 32 {
        text.to_string()
    } else {
        return None;
    };
    if hex.len() != 32 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let hex = hex.to_ascii_lowercase();
    Some(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[usize::from(byte >> 4)] as char);
        out.push(DIGITS[usize::from(byte & 0x0f)] as char);
    }
    out
}

fn hex_digit(byte: u8) -> Result<u8, AppError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(invalid_cell("二进制值不是合法的十六进制文本")),
    }
}

fn hex_decode(text: &str) -> Result<Vec<u8>, AppError> {
    if !text.is_ascii() || !text.len().is_multiple_of(2) {
        return Err(invalid_cell("二进制值不是合法的十六进制文本"));
    }
    text.as_bytes()
        .chunks(2)
        .map(|pair| Ok(hex_digit(pair[0])? << 4 | hex_digit(pair[1])?))
        .collect()
}

// ---------------------------------------------------------------------------
// 对象与结构
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectKind {
    Table,
    View,
    Index,
    Trigger,
    Function,
    Procedure,
}

/// 对象树里的一个节点。索引和触发器通过 `table` 挂在所属的表（或视图）下面；
/// PostgreSQL 的函数与存储过程允许按参数重载，通过 `signature`（`pg_get_function_identity_arguments`）区分。
///
/// 服务型数据库里对象名带所属的库或模式，例如 `public.users`、`shop.orders`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbObject {
    pub kind: ObjectKind,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    /// PostgreSQL 函数 / 存储过程的识别参数列表（例如 `a integer, b text` 或空串）。
    /// 其余对象（以及 SQLite / MySQL）不需要，为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

impl DbObject {
    /// 给人看的名字：带参数签名的函数 / 存储过程写成 `schema.name(args)`，其余就是 `name`。
    pub fn display_name(&self) -> String {
        match &self.signature {
            Some(args) => format!("{}({args})", self.name),
            None => self.name.clone(),
        }
    }
}

/// 补全用的一张表或视图：对象树里的名字，加上它全部可见列的名字。
///
/// 与 `list_objects` 里列出的表、视图一一对应：对象树里看得到的，补全里都补得出来。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaEntry {
    pub kind: ObjectKind,
    pub name: String,
    pub columns: Vec<String>,
}

/// MySQL / MariaDB 的一列在类型、可空、默认值之外还带着什么（`information_schema.COLUMNS` 的 `EXTRA`、注释、
/// 自己的排序规则）。改这一列的类型要把整列的定义重写一遍（`MODIFY COLUMN`），没照着写回去的都会跟着丢——
/// `MODIFY COLUMN c VARCHAR(30) NOT NULL` 会悄悄去掉 `DEFAULT`、`ON UPDATE`、注释和排序规则（夹具上实测）。
/// 所以记下这些：带着它们的列，可视化改表不动它。别的数据库改类型只动类型，用不着（为空）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnExtras {
    /// `AUTO_INCREMENT`。重写定义时写回去就行，不妨碍改类型。
    pub auto_increment: bool,
    /// `ON UPDATE CURRENT_TIMESTAMP`（或别的 ON UPDATE 表达式）。
    pub on_update: bool,
    /// 默认值是表达式或 `CURRENT_TIMESTAMP`（MySQL 8 的 `DEFAULT_GENERATED`）：内省出来的原文不一定能照着写回去。
    pub default_generated: bool,
    /// 有注释。
    pub comment: bool,
    /// 自己的排序规则（与表的不同）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collation: Option<String>,
}

impl ColumnExtras {
    /// 这一列除了类型、可空、默认值、自增之外什么都没带：重写定义时不会丢东西。
    /// 带不带默认值另算（`TableColumn::default_value`）：内省出来的默认值原文照着写回去不一定是同一个值
    /// （字符串默认值读回来不带引号），所以带默认值的列同样不改。
    pub fn is_plain(&self) -> bool {
        !self.on_update && !self.default_generated && !self.comment && self.collation.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableColumn {
    pub name: String,
    /// 建表时写的原始类型，例如 `INTEGER`、`VARCHAR(50)`；没有写类型时为空串。
    pub declared_type: String,
    pub nullable: bool,
    pub primary_key: bool,
    /// 在复合主键里的序号（从 1 开始）；不是主键时为 0。
    pub primary_key_position: i64,
    /// `DEFAULT` 后面的原文；没有默认值时为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
    /// 生成列（`GENERATED ALWAYS … AS`）：能看，不能写。
    pub generated: bool,
    /// 类型、可空、默认值之外还带着什么（只有 MySQL / MariaDB 有，见 [`ColumnExtras`]）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extras: Option<ColumnExtras>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableIndex {
    pub name: String,
    pub unique: bool,
    /// `c`：手动建的索引；`u`：来自 `UNIQUE` 约束；`pk`：来自主键约束。
    pub origin: String,
    /// 索引覆盖的列。表达式索引或隐式 rowid 列对应的位置是 `None`。
    pub columns: Vec<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForeignKey {
    pub column: String,
    pub references_table: String,
    /// 引用的是对方的主键但没有写出列名时为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references_column: Option<String>,
}

/// 一张表（或视图）的内省结果，也是"结构"标签页的数据来源。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableStructure {
    pub kind: ObjectKind,
    pub columns: Vec<TableColumn>,
    pub indexes: Vec<TableIndex>,
    pub foreign_keys: Vec<ForeignKey>,
    /// 定位一行所用的列：有主键就是主键列，否则是没有被同名列遮蔽的 `rowid`（PostgreSQL 为 `ctid`）。
    /// 为空表示无法唯一定位行（视图，或既无主键也没有行号），因此不可编辑。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_columns: Option<Vec<String>>,
    /// 当前连接上是否允许在这个对象上做网格编辑。
    pub editable: bool,
    /// 主键列是否带 `AUTOINCREMENT`（PostgreSQL 为 identity / 序列，MySQL 为 `AUTO_INCREMENT`）。
    pub autoincrement: bool,
}

// ---------------------------------------------------------------------------
// 查询
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SortSpec {
    pub column: String,
    pub desc: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterOp {
    Contains,
    Equals,
    IsNull,
    IsNotNull,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnFilter {
    pub column: String,
    pub op: FilterOp,
    #[serde(default)]
    pub value: String,
}

/// 游标分页的方向。值是边界行在各排序列上的取值，与 `ResultSet` 给出的 `nextCursor` /
/// `prevCursor` 同构，前端原样回传。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PageCursor {
    /// 从这一行**之后**继续（向后翻页）。
    After(Vec<DbCell>),
    /// 取这一行**之前**的一页（向前翻页）。
    Before(Vec<DbCell>),
}

impl PageCursor {
    /// 游标里各个排序列上的取值。
    pub fn values(&self) -> &[DbCell] {
        match self {
            PageCursor::After(values) | PageCursor::Before(values) => values,
        }
    }

    pub fn is_before(&self) -> bool {
        matches!(self, PageCursor::Before(_))
    }
}

/// 数据网格的一页请求。列名、排序、筛选都会在后端对照真实结构校验。
///
/// 默认按偏移量分页（可以跳页）。大表顺序翻页时前端带上 [`PageCursor`]，后端改用游标：
/// 从上一页的边界行接着取，不必扫描并丢弃偏移量之前的全部行，也不会因为中途有行被插入而重复或漏掉。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableQuery {
    pub table: String,
    pub offset: u64,
    pub limit: u64,
    #[serde(default)]
    pub sort: Vec<SortSpec>,
    #[serde(default)]
    pub filters: Vec<ColumnFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<PageCursor>,
    /// 浏览大表只需多取一行判断下一页，旧调用默认仍取精确总数。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip_count: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnMeta {
    pub name: String,
    pub declared_type: String,
    pub nullable: bool,
    pub primary_key: bool,
    /// 这一列非空值在线上使用的类型。新增行、清空后重填时前端按它决定值的类型，
    /// 不必自己解析各家数据库的类型名。
    pub cell_kind: CellKind,
}

/// 一行数据：`cells` 与 `columns` 一一对应；`key` 是定位这一行的主键值，原样回传即可。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GridRow {
    pub key: Vec<DbCell>,
    pub cells: Vec<DbCell>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultSet {
    pub columns: Vec<ColumnMeta>,
    pub key_columns: Vec<String>,
    pub rows: Vec<GridRow>,
    /// 满足筛选条件的总行数（不受分页影响）。
    pub total: u64,
    /// 为 false 时 total 仅表示已浏览到的位置，不能据此推断页数。
    pub total_exact: bool,
    pub offset: u64,
    pub limit: u64,
    /// 之后还有行时给出下一页的游标；已经是最后一页时为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<PageCursor>,
    /// 之前还有行时给出上一页的游标；已经是第一页时为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_cursor: Option<PageCursor>,
}

// ---------------------------------------------------------------------------
// 网格编辑
// ---------------------------------------------------------------------------

/// 对一个单元格的新值。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CellUpdate {
    pub column: String,
    pub value: DbCell,
}

/// 一次网格编辑的提交内容。
///
/// 这里只描述"改哪一行、哪一列、改成什么"，**不含 SQL 文本**：SQL 由后端根据真实表结构生成并绑定参数，
/// 所以前端没有机会往后端送一段任意 SQL。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableChangeset {
    pub table: String,
    #[serde(default)]
    pub updates: Vec<RowUpdate>,
    #[serde(default)]
    pub inserts: Vec<RowInsert>,
    #[serde(default)]
    pub deletes: Vec<RowDelete>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RowUpdate {
    pub key: Vec<DbCell>,
    pub set: Vec<CellUpdate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RowInsert {
    /// 只包含用户填了值的列；没填的列不写进 INSERT，让默认值生效。
    pub values: Vec<CellUpdate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RowDelete {
    pub key: Vec<DbCell>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatementKind {
    Update,
    Insert,
    Delete,
}

/// 一条生成好的语句：`sql` 带占位符，参数单独存放。`dialect` 决定预览时怎么把参数渲染回去。
#[derive(Debug, Clone, PartialEq)]
pub struct BuiltStatement {
    pub kind: StatementKind,
    pub sql: String,
    pub params: Vec<DbValue>,
    pub dialect: Dialect,
}

impl BuiltStatement {
    /// SQL 预览给用户看的文本：把参数按字面量渲染进占位符。
    ///
    /// 不能简单地逐个查找 `?` 再替换：参数文本或带引号的标识符里本身就可能有 `?`。
    /// 所以从头扫描，跳过 `"…"` 与 `` `…` `` 标识符，只在标识符之外遇到占位符时才取下一个参数。
    pub fn to_display_sql(&self) -> String {
        let mut out = String::with_capacity(self.sql.len() + 32);
        let mut params = self.params.iter();
        let mut chars = self.sql.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '"' | '`' => {
                    out.push(ch);
                    for quoted in chars.by_ref() {
                        out.push(quoted);
                        if quoted == ch {
                            break;
                        }
                    }
                }
                '[' if self.dialect == Dialect::Mssql => {
                    out.push(ch);
                    while let Some(quoted) = chars.next() {
                        out.push(quoted);
                        if quoted == ']' {
                            if chars.peek() == Some(&']') {
                                out.push(chars.next().unwrap_or_default());
                            } else {
                                break;
                            }
                        }
                    }
                }
                '\'' => {
                    out.push(ch);
                    while let Some(quoted) = chars.next() {
                        out.push(quoted);
                        if quoted == '\'' && chars.peek() != Some(&'\'') {
                            break;
                        }
                    }
                }
                '?' if self.dialect == Dialect::Sqlite || self.dialect == Dialect::Mysql => out
                    .push_str(&params.next().map_or("???".to_string(), |value| {
                        value.to_sql_literal(self.dialect)
                    })),
                '$' if self.dialect == Dialect::Postgres => {
                    let mut digits = String::new();
                    while chars.peek().is_some_and(char::is_ascii_digit) {
                        digits.push(chars.next().unwrap_or_default());
                    }
                    match digits.parse::<usize>() {
                        Ok(index) if !digits.is_empty() => {
                            let literal = self.params.get(index.saturating_sub(1)).map_or_else(
                                || "???".to_string(),
                                |value| value.to_sql_literal(self.dialect),
                            );
                            out.push_str(&literal);
                        }
                        _ => {
                            out.push('$');
                            out.push_str(&digits);
                        }
                    }
                }
                '@' if self.dialect == Dialect::Mssql => {
                    if matches!(chars.peek(), Some('P' | 'p')) {
                        let p_ch = chars.next().unwrap_or('P');
                        let mut digits = String::new();
                        while chars.peek().is_some_and(char::is_ascii_digit) {
                            digits.push(chars.next().unwrap_or_default());
                        }
                        match digits.parse::<usize>() {
                            Ok(index) if !digits.is_empty() => {
                                let literal = self.params.get(index.saturating_sub(1)).map_or_else(
                                    || "???".to_string(),
                                    |value| value.to_sql_literal(self.dialect),
                                );
                                out.push_str(&literal);
                            }
                            _ => {
                                out.push('@');
                                out.push(p_ch);
                                out.push_str(&digits);
                            }
                        }
                    } else {
                        out.push('@');
                    }
                }
                _ => out.push(ch),
            }
        }
        out
    }
}

impl DbValue {
    /// 生成只用于**展示**的 SQL 字面量（SQL 预览用）。真正执行时一律绑定参数，不拼接这个字符串。
    pub fn to_sql_literal(&self, dialect: Dialect) -> String {
        let string = |text: &str| match dialect {
            Dialect::Mysql => format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''")),
            Dialect::Mssql => format!("N'{}'", text.replace('\'', "''")),
            _ => format!("'{}'", text.replace('\'', "''")),
        };
        match self {
            DbValue::Null => "NULL".to_string(),
            DbValue::Bool(true) => {
                if dialect == Dialect::Mssql {
                    "1".to_string()
                } else {
                    "true".to_string()
                }
            }
            DbValue::Bool(false) => {
                if dialect == Dialect::Mssql {
                    "0".to_string()
                } else {
                    "false".to_string()
                }
            }
            DbValue::Int(v) => v.to_string(),
            DbValue::UInt(v) => v.to_string(),
            DbValue::Float(v) => format_f64(*v),
            DbValue::Text(s) => string(s),
            DbValue::Bytes(b) => match dialect {
                Dialect::Postgres => format!("'\\x{}'::bytea", hex_encode(b)),
                Dialect::Mssql => format!("0x{}", hex_encode(b)),
                _ => format!("X'{}'", hex_encode(b)),
            },
            DbValue::Typed(_, text) => match dialect {
                Dialect::Mssql => format!("'{}'", text.replace('\'', "''")),
                _ => string(text),
            },
        }
    }
}

/// SQL 方言：标识符引号、参数占位符、`LIKE` 的转义、NULL 安全相等、NULL 在排序中的位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Sqlite,
    Mysql,
    Postgres,
    Mssql,
}

impl Dialect {
    /// 占位符的写法：SQLite 与 MySQL 用 `?`（按位置），PostgreSQL 用 `$1`、`$2`…，SQL Server 用 `@P1`、`@P2`…。
    pub fn placeholder(self, index: usize) -> String {
        match self {
            Dialect::Postgres => format!("${}", index + 1),
            Dialect::Mssql => format!("@P{}", index + 1),
            _ => "?".to_string(),
        }
    }

    /// 列名等标识符的引用形式。名字来自内省结果，这里只负责引用，不再校验。
    pub fn quote_ident(self, name: &str) -> String {
        match self {
            // 反引号在 MySQL 的所有 sql_mode 下都是标识符引号（包括 ANSI_QUOTES）
            Dialect::Mysql => format!("`{}`", name.replace('`', "``")),
            // 方括号在 SQL Server 所有 QUOTED_IDENTIFIER 设置下都是标识符引号
            Dialect::Mssql => format!("[{}]", name.replace(']', "]]")),
            _ => format!("\"{}\"", name.replace('"', "\"\"")),
        }
    }

    /// `a` 等于 `b`，且两个 NULL 也算相等。
    pub fn null_safe_eq(self, a: &str, b: &str) -> String {
        match self {
            Dialect::Sqlite => format!("{a} IS {b}"),
            Dialect::Mysql => format!("{a} <=> {b}"),
            Dialect::Postgres => format!("{a} IS NOT DISTINCT FROM {b}"),
            // `EXISTS (SELECT a INTERSECT SELECT b)` 兼容 SQL Server 2005–2025 与 Azure SQL Edge（含 NULL=NULL 且仅引用占位符一次）
            Dialect::Mssql => format!("EXISTS (SELECT {a} INTERSECT SELECT {b})"),
        }
    }

    /// 排序方向固定之后，NULL 排在前面（`true`）还是后面。
    ///
    /// PostgreSQL：升序在末尾、降序在开头；SQLite 与 MySQL 相反：升序在开头、降序在末尾。
    /// 游标比较必须与 `ORDER BY` 的实际次序一致，否则翻页会重复或漏行。
    pub fn nulls_first(self, desc: bool) -> bool {
        match self {
            Dialect::Postgres => desc,
            _ => !desc,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(kind: CellKind, value: Option<&str>) -> DbCell {
        DbCell {
            kind,
            value: value.map(str::to_string),
        }
    }

    #[test]
    fn every_value_round_trips_through_the_wire_cell() {
        let values = [
            DbValue::Null,
            DbValue::Bool(true),
            DbValue::Bool(false),
            DbValue::Int(0),
            DbValue::Int(-9_223_372_036_854_775_808),
            DbValue::Int(42),
            DbValue::UInt(u64::MAX),
            DbValue::Float(1.5),
            DbValue::Float(0.1),
            DbValue::Float(1e300),
            DbValue::Float(f64::INFINITY),
            DbValue::Float(f64::NEG_INFINITY),
            DbValue::Text("你好'.\n".to_string()),
            DbValue::Text(String::new()),
            DbValue::Bytes(vec![0x00, 0xff, 0x10, 0xab]),
            DbValue::Bytes(Vec::new()),
            DbValue::Typed(CellKind::Numeric, "-12345.678900".to_string()),
            DbValue::Typed(CellKind::Json, r#"{"a":[1,null]}"#.to_string()),
            DbValue::Typed(
                CellKind::Uuid,
                "0e1c5f4e-3b0a-4a67-9a2f-1d2e3f4a5b6c".to_string(),
            ),
            DbValue::Typed(CellKind::Date, "2026-12-31".to_string()),
            DbValue::Typed(CellKind::Time, "23:59:59.123456".to_string()),
            DbValue::Typed(CellKind::DateTime, "2026-12-31 23:59:59.5+08".to_string()),
            DbValue::Typed(CellKind::Interval, "1 day 02:03:04".to_string()),
            DbValue::Typed(CellKind::Array, r#"{"a","b b",NULL}"#.to_string()),
        ];
        for value in values {
            let wire = serde_json::to_string(&value.to_cell()).unwrap();
            let parsed: DbCell = serde_json::from_str(&wire).unwrap();
            assert_eq!(parsed.to_value().unwrap(), value, "线上文本：{wire}");
        }
    }

    #[test]
    fn ints_travel_as_decimal_strings() {
        let wire = serde_json::to_string(&DbValue::Int(9_007_199_254_740_993).to_cell()).unwrap();
        assert_eq!(wire, r#"{"kind":"int","value":"9007199254740993"}"#);
        let big = serde_json::to_string(&DbValue::UInt(u64::MAX).to_cell()).unwrap();
        assert_eq!(big, r#"{"kind":"uint","value":"18446744073709551615"}"#);
    }

    #[test]
    fn null_cell_has_no_value_field() {
        assert_eq!(
            serde_json::to_string(&DbValue::Null.to_cell()).unwrap(),
            r#"{"kind":"null"}"#
        );
        let parsed: DbCell = serde_json::from_str(r#"{"kind":"null"}"#).unwrap();
        assert_eq!(parsed.to_value().unwrap(), DbValue::Null);
    }

    #[test]
    fn floats_use_the_shortest_round_trip_text() {
        assert_eq!(
            DbValue::Float(100.0).to_cell().value.as_deref(),
            Some("100.0")
        );
        assert_eq!(
            DbValue::Float(1e300).to_cell().value.as_deref(),
            Some("1e300")
        );
        assert_eq!(
            DbValue::Float(f64::NAN).to_cell().value.as_deref(),
            Some("NaN")
        );
        assert_eq!(
            DbValue::Float(f64::NEG_INFINITY).to_cell().value.as_deref(),
            Some("-Infinity")
        );
    }

    #[test]
    fn mismatched_or_malformed_cells_are_rejected() {
        let bad = [
            cell(CellKind::Null, Some("1")),
            cell(CellKind::Int, None),
            cell(CellKind::Int, Some("1.5")),
            cell(CellKind::Int, Some("99999999999999999999")),
            cell(CellKind::Int, Some(" 1")),
            cell(CellKind::Uint, Some("-1")),
            cell(CellKind::Float, Some("abc")),
            cell(CellKind::Text, None),
            cell(CellKind::Bytes, Some("abc")),
            cell(CellKind::Bytes, Some("zz")),
            cell(CellKind::Bytes, Some("é0")),
            cell(CellKind::Bool, Some("maybe")),
            cell(CellKind::Bool, None),
            cell(CellKind::Numeric, Some("1,000")),
            cell(CellKind::Numeric, Some("")),
            cell(CellKind::Numeric, Some("1e")),
            cell(CellKind::Json, Some("{")),
            cell(CellKind::Uuid, Some("abc")),
            cell(CellKind::Uuid, Some("12345678-1234-1234-1234-1234567890--")),
            cell(CellKind::Time, Some("12:3雪")),
            cell(CellKind::DateTime, Some("2026-02-02 12:3雪")),
            cell(CellKind::Uuid, Some("0e1c5f4e-3b0a-4a67-9a2f1d2e3f4a5b6c")),
            cell(CellKind::Date, Some("31/12/2026")),
            cell(CellKind::Date, Some("2026-13-01x")),
            cell(CellKind::Time, Some("12:60:00x")),
            cell(CellKind::Time, Some("12:34:56.")),
            cell(CellKind::Time, Some("12:34:56.1234567890")),
            cell(CellKind::DateTime, Some("2026-12-31")),
            cell(CellKind::DateTime, Some("2026-12-3112:00")),
            cell(CellKind::Interval, Some(" ")),
            cell(CellKind::Array, Some("")),
        ];
        for c in bad {
            let err = c.to_value().unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation, "{c:?}");
        }
    }

    #[test]
    fn typed_text_is_accepted_in_the_forms_the_servers_accept() {
        let ok = [
            (CellKind::Bool, " TRUE ", "true"),
            (CellKind::Bool, "f", "false"),
            (CellKind::Bool, "0", "false"),
            (CellKind::Numeric, "+1.5e-3", "+1.5e-3"),
            (CellKind::Numeric, "NaN", "NaN"),
            (CellKind::Numeric, ".25", ".25"),
            (
                CellKind::Uuid,
                "0E1C5F4E3B0A4A679A2F1D2E3F4A5B6C",
                "0e1c5f4e-3b0a-4a67-9a2f-1d2e3f4a5b6c",
            ),
            (CellKind::Date, "infinity", "infinity"),
            (CellKind::Time, "12:34", "12:34"),
            (CellKind::Time, "12:34:56.5+08:00", "12:34:56.5+08:00"),
            (CellKind::DateTime, "2026-12-31T23:59", "2026-12-31T23:59"),
            (
                CellKind::DateTime,
                "2026-12-31 23:59:59.123456Z",
                "2026-12-31 23:59:59.123456Z",
            ),
            (CellKind::DateTime, "-infinity", "-infinity"),
            (
                CellKind::DateTime,
                "0000-00-00 00:00:00",
                "0000-00-00 00:00:00",
            ),
        ];
        for (kind, text, expected) in ok {
            assert_eq!(
                cell(kind, Some(text)).to_value().unwrap().to_cell(),
                cell(kind, Some(expected)),
                "{kind:?} {text}"
            );
        }
    }

    #[test]
    fn sql_literals_are_for_display_only() {
        for dialect in [Dialect::Sqlite, Dialect::Postgres] {
            let cases = [
                (DbValue::Null, "NULL"),
                (DbValue::Bool(true), "true"),
                (DbValue::Int(-7), "-7"),
                (DbValue::Float(1.5), "1.5"),
                (DbValue::Text("it's".to_string()), "'it''s'"),
                (
                    DbValue::Typed(CellKind::Date, "2026-12-31".to_string()),
                    "'2026-12-31'",
                ),
            ];
            for (value, literal) in cases {
                assert_eq!(value.to_sql_literal(dialect), literal, "{dialect:?}");
            }
        }
        assert_eq!(
            DbValue::Bytes(vec![0xde, 0xad, 0xbe, 0xef]).to_sql_literal(Dialect::Sqlite),
            "X'deadbeef'"
        );
        assert_eq!(
            DbValue::Bytes(vec![0xde, 0xad]).to_sql_literal(Dialect::Postgres),
            "'\\xdead'::bytea"
        );
        // MySQL 的字符串字面量会把反斜杠当作转义，预览里也要照它的规则写
        assert_eq!(
            DbValue::Text("a\\n'".to_string()).to_sql_literal(Dialect::Mysql),
            "'a\\\\n'''"
        );
        assert_eq!(
            DbValue::Text("a\\n".to_string()).to_sql_literal(Dialect::Postgres),
            "'a\\n'"
        );
    }

    fn statement(dialect: Dialect, sql: &str, params: Vec<DbValue>) -> BuiltStatement {
        BuiltStatement {
            kind: StatementKind::Update,
            sql: sql.to_string(),
            params,
            dialect,
        }
    }

    #[test]
    fn display_sql_fills_question_mark_placeholders_in_order() {
        let stmt = statement(
            Dialect::Sqlite,
            "UPDATE \"t\" SET \"a\" = ?, \"b\" = ? WHERE \"id\" IS ?",
            vec![
                DbValue::Text("x?y".to_string()),
                DbValue::Null,
                DbValue::Int(3),
            ],
        );
        assert_eq!(
            stmt.to_display_sql(),
            "UPDATE \"t\" SET \"a\" = 'x?y', \"b\" = NULL WHERE \"id\" IS 3"
        );
    }

    #[test]
    fn display_sql_leaves_question_marks_inside_identifiers_alone() {
        let stmt = statement(
            Dialect::Sqlite,
            "INSERT INTO \"a?b\" (\"c\"\"?d\") VALUES (?, ?)",
            vec![DbValue::Int(1), DbValue::Text("?".to_string())],
        );
        assert_eq!(
            stmt.to_display_sql(),
            "INSERT INTO \"a?b\" (\"c\"\"?d\") VALUES (1, '?')"
        );
        let mysql = statement(Dialect::Mysql, "SELECT `a?b`, ?", vec![DbValue::Int(1)]);
        assert_eq!(mysql.to_display_sql(), "SELECT `a?b`, 1");
    }

    #[test]
    fn display_sql_marks_missing_params_visibly() {
        let stmt = statement(
            Dialect::Sqlite,
            "DELETE FROM \"t\" WHERE \"id\" IS ?",
            Vec::new(),
        );
        assert_eq!(
            stmt.to_display_sql(),
            "DELETE FROM \"t\" WHERE \"id\" IS ???"
        );

        let postgres = statement(
            Dialect::Postgres,
            "UPDATE \"t\" SET \"a\" = $1, \"b\" = $2 WHERE \"id\" = $3",
            vec![DbValue::Int(1), DbValue::Null],
        );
        assert_eq!(
            postgres.to_display_sql(),
            "UPDATE \"t\" SET \"a\" = 1, \"b\" = NULL WHERE \"id\" = ???"
        );
    }

    #[test]
    fn display_sql_numbers_postgres_params_by_position() {
        let stmt = statement(
            Dialect::Postgres,
            "DELETE FROM \"t\" WHERE \"id\" = $2 AND \"a\" = $1 AND \"$x\" = '$1'",
            vec![DbValue::Text("it's".to_string()), DbValue::Int(7)],
        );
        assert_eq!(
            stmt.to_display_sql(),
            "DELETE FROM \"t\" WHERE \"id\" = 7 AND \"a\" = 'it''s' AND \"$x\" = '$1'"
        );
    }

    #[test]
    fn dialects_quote_and_compare_in_their_own_syntax() {
        assert_eq!(Dialect::Mysql.quote_ident("a`b"), "`a``b`");
        assert_eq!(Dialect::Postgres.quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(Dialect::Sqlite.quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(Dialect::Postgres.placeholder(2), "$3");
        assert_eq!(Dialect::Mysql.placeholder(2), "?");
        assert_eq!(
            Dialect::Postgres.null_safe_eq("a", "$1"),
            "a IS NOT DISTINCT FROM $1"
        );
        assert_eq!(Dialect::Mysql.null_safe_eq("a", "?"), "a <=> ?");
        assert_eq!(Dialect::Sqlite.null_safe_eq("a", "?"), "a IS ?");
        // 升序时 NULL 的位置：PostgreSQL 在末尾，其余两家在开头
        assert!(!Dialect::Postgres.nulls_first(false) && Dialect::Postgres.nulls_first(true));
        assert!(Dialect::Sqlite.nulls_first(false) && !Dialect::Sqlite.nulls_first(true));
        assert!(Dialect::Mysql.nulls_first(false) && !Dialect::Mysql.nulls_first(true));
    }

    #[test]
    fn changeset_arrays_default_to_empty() {
        let parsed: TableChangeset = serde_json::from_str(r#"{"table":"t"}"#).unwrap();
        assert!(
            parsed.updates.is_empty() && parsed.inserts.is_empty() && parsed.deletes.is_empty()
        );
    }

    #[test]
    fn queries_without_a_cursor_keep_the_p1_shape_and_cursors_round_trip() {
        let plain: TableQuery =
            serde_json::from_str(r#"{"table":"t","offset":0,"limit":500,"sort":[],"filters":[]}"#)
                .unwrap();
        assert!(plain.cursor.is_none());
        assert!(!serde_json::to_string(&plain).unwrap().contains("cursor"));

        let paged: TableQuery = serde_json::from_str(
            r#"{"table":"t","offset":0,"limit":500,"sort":[],"filters":[],"cursor":{"after":[{"kind":"int","value":"3"}]}}"#,
        )
        .unwrap();
        assert_eq!(
            paged.cursor,
            Some(PageCursor::After(vec![DbValue::Int(3).to_cell()]))
        );
        assert_eq!(
            serde_json::to_string(&paged).unwrap(),
            r#"{"table":"t","offset":0,"limit":500,"sort":[],"filters":[],"cursor":{"after":[{"kind":"int","value":"3"}]}}"#
        );
    }
}
