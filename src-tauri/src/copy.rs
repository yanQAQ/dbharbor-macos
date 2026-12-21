//! 跨库复制与类型映射：纯规则模块（不碰数据库）。
//!
//! 职责：
//! 1. **类型映射**（[`map_column_type`]）：把源库列的声明类型按目标方言（SQLite / MySQL / PostgreSQL）
//!    翻译成合理、尽量无损的目标列类型，明确标出有损或需要留意的差异（例如 MySQL 主键列不能是无长度的
//!    TEXT/BLOB、SQLite 的 NUMERIC 会转 64 位浮点丢精度所以十进制映射为 TEXT、PostgreSQL 的 TIMESTAMPTZ
//!    在 MySQL 上默认按 VARCHAR(64) 保留时区偏移等）。
//! 2. **建表语句生成与复核**（[`build_create_plan`] / [`review_create_table_sql`]）：把用户确认或调整过
//!    的列映射拼成单条 `CREATE TABLE` 语句，再用 `sql::parse` 和 `sql::analyze` 逐项核对 AST 形状
//!    （表名、列数、列名、仅允许 `NOT NULL`、至多一个 `PRIMARY KEY`、无附加子句或第二条语句），防类型框注入。
//! 3. **已有表列对应与兼容性提示**（[`suggest_existing_mappings`]）。
//! 4. **跨库单元格值适配**（[`adapt_cell`]）：把从源表流式读出的单元格按目标方言与列类型安全转换并校验
//!    （例如 PostgreSQL `bool` ↔ MySQL / SQLite `0`/`1`、SQLite 保留原生 `BLOB` 并拦截 `NaN`、
//!    PostgreSQL 拦截 `\0`、MySQL `DATETIME` 拦截带时区偏移的值以防悄悄丢时区），校验通过后交给
//!    `safety::load::propose_load` 暂存与分批写入。

use serde::{Deserialize, Serialize};
use sqlparser::ast::{
    ColumnOption, CreateTableOptions, DataType, Expr, HiveDistributionStyle, ObjectNamePart,
    Statement, TableConstraint,
};

use crate::{
    drivers::{
        value::parse_bool, CellKind, DbCell, DbValue, Dialect, ObjectKind, TableColumn,
        TableStructure,
    },
    error::{AppError, ErrorCode},
    safety::load::{typed_cell, LoadMode},
    sql,
};

/// 一次建表最多允许这么多列。
pub const MAX_COPY_COLUMNS: usize = 500;
/// 自定义类型名的长度上限（字符）。
pub const MAX_TYPE_CHARS: usize = 120;

/// 跨库类型映射结果（纯计算）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedType {
    pub target_type: String,
    /// 目标类型是否无法完整表达源类型的全部语义或值域。
    pub lossy: bool,
    pub note: Option<String>,
}

/// 「新建目标表」模式下的单列映射（展示与预览用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnTypeMapping {
    pub source_name: String,
    pub source_type: String,
    pub source_nullable: bool,
    pub source_primary_key: bool,
    pub source_generated: bool,
    pub target_name: String,
    pub target_type: String,
    pub nullable: bool,
    pub primary_key: bool,
    pub include: bool,
    pub lossy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// 用户在「新建目标表」模式下提交的单列规格。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateColumnSpec {
    pub source_name: String,
    pub target_name: String,
    pub target_type: String,
    pub nullable: bool,
    pub primary_key: bool,
    pub include: bool,
}

/// 「新建目标表」预览 / 提议请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyCreateRequest {
    pub source_connection_id: String,
    pub source_table: String,
    pub target_connection_id: String,
    /// PostgreSQL 模式名或 MySQL / MariaDB 库名；SQLite 必须留空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_schema: Option<String>,
    /// 不带模式 / 库前缀的新表名。
    pub target_table: String,
    /// 首次预览传 `None` 由后端按类型映射自动生成；用户修改列映射后传 `Some(...)`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub columns: Option<Vec<CreateColumnSpec>>,
}

/// 「新建目标表」预览结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyCreatePreview {
    pub source_dialect: String,
    pub target_dialect: String,
    /// 目标库默认模式 / 库名（SQLite 为 None）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_schema: Option<String>,
    /// 目标库已有的可用模式 / 库名列表（供下拉选择，SQLite 为空）。
    pub available_schemas: Vec<String>,
    /// 拼好的目标表完整名（SQLite 为表名，PG / MySQL 为 `schema.table`）。
    pub target_table: String,
    pub target_exists: bool,
    pub source_rows: u64,
    pub columns: Vec<ColumnTypeMapping>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_sql: Option<String>,
    pub warnings: Vec<String>,
    pub sample_rows: Vec<Vec<DbCell>>,
}

/// 「写入已有表」模式下的单列自动对应结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExistingColumnMapping {
    pub source_name: String,
    pub source_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_type: Option<String>,
    pub compatible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// 「写入已有表」预览结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyExistingPreview {
    pub source_dialect: String,
    pub target_dialect: String,
    pub target_table: String,
    pub source_rows: u64,
    pub target_rows: u64,
    pub mappings: Vec<ExistingColumnMapping>,
    pub target_columns: Vec<TableColumn>,
    pub warnings: Vec<String>,
    pub sample_rows: Vec<Vec<DbCell>>,
}

/// 用户在「复制数据」时提交的一对列映射。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataColumnSpec {
    pub source_name: String,
    pub target_name: String,
}

/// 复制数据到已有目标表的请求（`propose_copy_data`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyDataRequest {
    pub source_connection_id: String,
    pub source_table: String,
    pub target_connection_id: String,
    /// 对象树里的目标表名（SQLite 为表名，PG / MySQL 为 `schema.table`）。
    pub target_table: String,
    pub mapping: Vec<DataColumnSpec>,
    pub mode: LoadMode,
}

/// 建表计划的内部结果。
#[derive(Debug, Clone)]
pub(crate) struct CreatePlan {
    pub qualified_name: String,
    pub quoted_table: String,
    pub columns: Vec<ColumnTypeMapping>,
    pub create_sql: String,
    pub warnings: Vec<String>,
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

pub(crate) fn dialect_str(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Sqlite => "sqlite",
        Dialect::Mysql => "mysql",
        Dialect::Postgres => "postgres",
        Dialect::Mssql => "mssql",
    }
}

/// 标识符校验（表名、模式名、列名）：与 `alter::check_name` 同口径。
pub(crate) fn check_identifier(dialect: Dialect, what: &str, name: &str) -> Result<(), AppError> {
    if name.is_empty() {
        return Err(invalid(format!("{what}不能为空")));
    }
    if name.trim() != name {
        return Err(invalid(format!("{what}首尾不能包含空白字符")));
    }
    if name.chars().any(char::is_control) {
        return Err(invalid(format!("{what}不能包含控制字符")));
    }
    let (length, limit) = match dialect {
        Dialect::Mysql => (name.chars().count(), 64),
        Dialect::Mssql => (name.chars().count(), 128),
        Dialect::Postgres => (name.len(), 63),
        Dialect::Sqlite => (name.len(), 255),
    };
    if length > limit {
        let unit = if matches!(dialect, Dialect::Mysql | Dialect::Mssql) {
            "个字符"
        } else {
            "字节"
        };
        return Err(invalid(format!(
            "{what}不能超过 {limit} {unit}（当前 {length}）"
        )));
    }
    Ok(())
}

/// 禁止写入的系统模式 / 系统库。PostgreSQL 拦截全部 `pg_*`（含 `pg_temp` 别名）与 `information_schema`。
pub(crate) fn is_system_schema(dialect: Dialect, schema: &str) -> bool {
    let lower = schema.to_ascii_lowercase();
    match dialect {
        Dialect::Postgres => lower == "information_schema" || lower.starts_with("pg_"),
        Dialect::Mysql => matches!(
            lower.as_str(),
            "information_schema" | "mysql" | "performance_schema" | "sys"
        ),
        Dialect::Mssql => matches!(
            lower.as_str(),
            "sys"
                | "information_schema"
                | "guest"
                | "db_owner"
                | "db_accessadmin"
                | "db_securityadmin"
                | "db_ddladmin"
                | "db_backupoperator"
                | "db_datareader"
                | "db_datawriter"
                | "db_denydatareader"
                | "db_denydatawriter"
        ),
        Dialect::Sqlite => lower == "sqlite_temp_master" || lower == "sqlite_master",
    }
}

/// 校验用户填的目标列类型名：无控制字符、无注释（含 MySQL `#`）或分号、有长度上限。
/// 真正的语法与防注入把关由 [`review_create_table_sql`] 的 AST 形状复核完成。
fn check_type_text(col_name: &str, raw: &str) -> Result<String, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid(format!("列「{col_name}」的目标类型不能为空")));
    }
    if trimmed.chars().count() > MAX_TYPE_CHARS {
        return Err(invalid(format!(
            "列「{col_name}」的目标类型不能超过 {MAX_TYPE_CHARS} 个字符"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(invalid(format!(
            "列「{col_name}」的目标类型不能包含换行或控制字符"
        )));
    }
    if trimmed.contains(';')
        || trimmed.contains('#')
        || trimmed.contains("--")
        || trimmed.contains("/*")
        || trimmed.contains("*/")
    {
        return Err(invalid(format!(
            "列「{col_name}」的目标类型不能包含分号或 SQL 注释"
        )));
    }
    Ok(trimmed.to_string())
}

// ---------------------------------------------------------------------------
// 类型解析与跨方言类型映射
// ---------------------------------------------------------------------------

/// 把数据库内省到的 `declared_type` 规范拆成（基础类型小写、括号内参数、是否 unsigned、是否数组）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedType {
    base: String,
    args: Option<String>,
    unsigned: bool,
    is_array: bool,
}

fn parse_declared_type(raw: &str) -> ParsedType {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ParsedType {
            base: String::new(),
            args: None,
            unsigned: false,
            is_array: false,
        };
    }
    let mut work = trimmed.to_ascii_lowercase();
    let is_array = work.ends_with("[]");
    while work.ends_with("[]") {
        work.truncate(work.len() - 2);
        work = work.trim_end().to_string();
    }
    let unsigned = work.split_whitespace().any(|w| w == "unsigned");
    // 去掉 unsigned / zerofill 修饰词
    let cleaned_tokens: Vec<&str> = work
        .split_whitespace()
        .filter(|w| !matches!(*w, "unsigned" | "zerofill" | "signed"))
        .collect();
    let cleaned = cleaned_tokens.join(" ");

    // 提取第一对括号里的参数，例如 decimal(10, 2) / varchar(64) / timestamp(6) with time zone
    let (base, args) = if let Some(open) = cleaned.find('(') {
        if let Some(rel_close) = cleaned[open + 1..].find(')') {
            let close = open + 1 + rel_close;
            let before = cleaned[..open].trim();
            let inside = cleaned[open + 1..close].trim();
            let after = cleaned[close + 1..].trim();
            let base = if after.is_empty() {
                before.to_string()
            } else {
                format!("{before} {after}")
            };
            let args = (!inside.is_empty()).then(|| inside.to_string());
            (base, args)
        } else {
            (cleaned, None)
        }
    } else {
        (cleaned, None)
    };

    ParsedType {
        base,
        args,
        unsigned,
        is_array,
    }
}

fn parse_single_len(args: Option<&str>) -> Option<u32> {
    args?.trim().parse::<u32>().ok().filter(|&n| n > 0)
}

fn parse_precision_scale(args: Option<&str>) -> Option<(u32, u32)> {
    let args = args?;
    let mut parts = args.split(',').map(str::trim);
    let p = parts.next()?.parse::<u32>().ok()?;
    let s = match parts.next() {
        Some(v) => v.parse::<u32>().ok()?,
        None => 0,
    };
    if parts.next().is_some() || p == 0 {
        return None;
    }
    Some((p, s))
}

fn mapped(
    target_type: impl Into<String>,
    lossy: bool,
    note: Option<impl Into<String>>,
) -> MappedType {
    MappedType {
        target_type: target_type.into(),
        lossy,
        note: note.map(Into::into),
    }
}

/// 把源方言的声明类型映射到目标方言。`is_pk` 为真时，会规避 MySQL 主键不能是无长度 TEXT / BLOB 的限制。
pub fn map_column_type(
    source_dialect: Dialect,
    target_dialect: Dialect,
    declared_type: &str,
    is_pk: bool,
) -> MappedType {
    let parsed = parse_declared_type(declared_type);

    // 1. PostgreSQL 数组类型（或带 [] 的声明）
    if parsed.is_array || parsed.base == "array" {
        return match target_dialect {
            Dialect::Postgres => {
                if source_dialect == Dialect::Postgres && !declared_type.trim().is_empty() {
                    mapped(declared_type.trim(), false, Option::<&str>::None)
                } else {
                    mapped("TEXT[]", true, Some("数组元素类型未明确，暂映射为 TEXT[]"))
                }
            }
            Dialect::Mysql => {
                let ty = if is_pk { "VARCHAR(255)" } else { "TEXT" };
                mapped(ty, true, Some("MySQL 没有原生数组类型，保留源数组文本写法"))
            }
            Dialect::Mssql => {
                let ty = if is_pk {
                    "NVARCHAR(255)"
                } else {
                    "NVARCHAR(MAX)"
                };
                mapped(
                    ty,
                    true,
                    Some("SQL Server 没有原生数组类型，按文本保留源数组原文"),
                )
            }
            Dialect::Sqlite => mapped(
                "TEXT",
                true,
                Some("SQLite 没有原生数组类型，按文本保留数组原文"),
            ),
        };
    }

    // 2. 空声明类型（常见于 SQLite 未声明类型的列）
    if parsed.base.is_empty() {
        return match target_dialect {
            Dialect::Sqlite => mapped("TEXT", false, Some("源列未声明类型，默认使用 TEXT")),
            Dialect::Postgres => mapped("TEXT", true, Some("源列未声明类型，默认映射为 TEXT")),
            Dialect::Mysql => {
                let ty = if is_pk { "VARCHAR(255)" } else { "TEXT" };
                mapped(ty, true, Some("源列未声明类型，默认映射为文本类型"))
            }
            Dialect::Mssql => {
                let ty = if is_pk {
                    "NVARCHAR(255)"
                } else {
                    "NVARCHAR(MAX)"
                };
                mapped(
                    ty,
                    true,
                    Some("源列未声明类型，默认映射为 Unicode 文本类型"),
                )
            }
        };
    }

    // 3. MySQL 有符号 TINYINT(1) 约定为布尔值；无符号 TINYINT(1) UNSIGNED 可存 0..255，按小整数处理
    if source_dialect == Dialect::Mysql
        && parsed.base == "tinyint"
        && parse_single_len(parsed.args.as_deref()) == Some(1)
    {
        if parsed.unsigned {
            return match target_dialect {
                Dialect::Mysql => mapped("TINYINT(1) UNSIGNED", false, Option::<&str>::None),
                Dialect::Postgres => mapped("SMALLINT", false, Option::<&str>::None),
                Dialect::Mssql => mapped("TINYINT", false, Option::<&str>::None),
                Dialect::Sqlite => mapped("INTEGER", false, Option::<&str>::None),
            };
        }
        return match target_dialect {
            Dialect::Mysql => mapped("TINYINT(1)", false, Option::<&str>::None),
            Dialect::Postgres => mapped(
                "BOOLEAN",
                false,
                Some("MySQL 的 tinyint(1) 通常作布尔值（0/1）；若含其他整数请改为 SMALLINT"),
            ),
            Dialect::Mssql => mapped(
                "BIT",
                false,
                Some("MySQL 的 tinyint(1) 通常作布尔值（0/1）；若含其他整数请改为 SMALLINT"),
            ),
            Dialect::Sqlite => mapped("INTEGER", false, Option::<&str>::None),
        };
    }

    // 4. 按类型族映射
    match parsed.base.as_str() {
        // ---- 布尔 ----
        "bool" | "boolean" => match target_dialect {
            Dialect::Postgres => mapped("BOOLEAN", false, Option::<&str>::None),
            Dialect::Mysql => mapped("TINYINT(1)", false, Option::<&str>::None),
            Dialect::Mssql => mapped("BIT", false, Option::<&str>::None),
            Dialect::Sqlite => mapped("INTEGER", false, Some("SQLite 无独立布尔类型，以 0 / 1 整数存储")),
        },

        // ---- 整数 ----
        "tinyint" => match target_dialect {
            Dialect::Mysql => mapped(
                if parsed.unsigned { "TINYINT UNSIGNED" } else { "TINYINT" },
                false,
                Option::<&str>::None,
            ),
            Dialect::Postgres => mapped("SMALLINT", false, Option::<&str>::None),
            Dialect::Mssql => {
                // SQL Server 的 TINYINT 是无符号 0..255，有符号 TINYINT 需要提升为 SMALLINT
                if parsed.unsigned || source_dialect == Dialect::Mssql {
                    mapped("TINYINT", false, Option::<&str>::None)
                } else {
                    mapped("SMALLINT", false, Option::<&str>::None)
                }
            }
            Dialect::Sqlite => mapped("INTEGER", false, Option::<&str>::None),
        },
        "smallint" | "int2" | "smallserial" => match target_dialect {
            Dialect::Mysql => mapped(
                if parsed.unsigned { "SMALLINT UNSIGNED" } else { "SMALLINT" },
                false,
                Option::<&str>::None,
            ),
            Dialect::Postgres => {
                if parsed.unsigned {
                    mapped(
                        "INTEGER",
                        false,
                        Some("SMALLINT UNSIGNED 范围超过 PostgreSQL 有符号 SMALLINT，已提升为 INTEGER"),
                    )
                } else {
                    mapped("SMALLINT", false, Option::<&str>::None)
                }
            }
            Dialect::Mssql => {
                if parsed.unsigned {
                    mapped(
                        "INT",
                        false,
                        Some("SMALLINT UNSIGNED 范围超过 SQL Server 有符号 SMALLINT，已提升为 INT"),
                    )
                } else {
                    mapped("SMALLINT", false, Option::<&str>::None)
                }
            }
            Dialect::Sqlite => mapped("INTEGER", false, Option::<&str>::None),
        },
        "mediumint" => match target_dialect {
            Dialect::Mysql => mapped(
                if parsed.unsigned { "MEDIUMINT UNSIGNED" } else { "MEDIUMINT" },
                false,
                Option::<&str>::None,
            ),
            Dialect::Postgres => mapped("INTEGER", false, Option::<&str>::None),
            Dialect::Mssql => mapped("INT", false, Option::<&str>::None),
            Dialect::Sqlite => mapped("INTEGER", false, Option::<&str>::None),
        },
        "int" | "integer" | "int4" | "serial" => match target_dialect {
            Dialect::Mysql => {
                // SQLite 的 INTEGER 可存完整 64 位整数，映射到 MySQL 默认用 BIGINT 防止溢出
                if source_dialect == Dialect::Sqlite {
                    mapped(
                        "BIGINT",
                        false,
                        Some("SQLite 的 INTEGER 最多存 64 位有符号整数，映射为 BIGINT 防溢出"),
                    )
                } else if parsed.unsigned {
                    mapped("INT UNSIGNED", false, Option::<&str>::None)
                } else {
                    mapped("INT", false, Option::<&str>::None)
                }
            }
            Dialect::Postgres => {
                if source_dialect == Dialect::Sqlite {
                    mapped(
                        "BIGINT",
                        false,
                        Some("SQLite 的 INTEGER 最多存 64 位有符号整数，映射为 BIGINT 防溢出"),
                    )
                } else if parsed.unsigned {
                    mapped(
                        "BIGINT",
                        false,
                        Some("INT UNSIGNED 范围超过 PostgreSQL 有符号 INTEGER，已提升为 BIGINT"),
                    )
                } else {
                    mapped("INTEGER", false, Option::<&str>::None)
                }
            }
            Dialect::Mssql => {
                if source_dialect == Dialect::Sqlite {
                    mapped(
                        "BIGINT",
                        false,
                        Some("SQLite 的 INTEGER 最多存 64 位有符号整数，映射为 BIGINT 防溢出"),
                    )
                } else if parsed.unsigned {
                    mapped(
                        "BIGINT",
                        false,
                        Some("INT UNSIGNED 范围超过 SQL Server 有符号 INT，已提升为 BIGINT"),
                    )
                } else {
                    mapped("INT", false, Option::<&str>::None)
                }
            }
            Dialect::Sqlite => mapped("INTEGER", false, Option::<&str>::None),
        },
        "bigint" | "int8" | "bigserial" => match target_dialect {
            Dialect::Mysql => mapped(
                if parsed.unsigned { "BIGINT UNSIGNED" } else { "BIGINT" },
                false,
                Option::<&str>::None,
            ),
            Dialect::Postgres => {
                if parsed.unsigned {
                    mapped(
                        "NUMERIC(20, 0)",
                        false,
                        Some("PostgreSQL 无无符号 64 位整数，映射为 NUMERIC(20, 0) 保留完整范围"),
                    )
                } else {
                    mapped("BIGINT", false, Option::<&str>::None)
                }
            }
            Dialect::Mssql => {
                if parsed.unsigned {
                    mapped(
                        "DECIMAL(20, 0)",
                        false,
                        Some("SQL Server 无无符号 64 位整数，映射为 DECIMAL(20, 0) 保留完整范围"),
                    )
                } else {
                    mapped("BIGINT", false, Option::<&str>::None)
                }
            }
            Dialect::Sqlite => {
                if parsed.unsigned {
                    mapped(
                        "TEXT",
                        false,
                        Some("BIGINT UNSIGNED 可能超过 SQLite 64 位有符号整数上限，映射为 TEXT 保精度"),
                    )
                } else {
                    mapped("INTEGER", false, Option::<&str>::None)
                }
            }
        },
        "year" => match target_dialect {
            Dialect::Mysql => mapped("YEAR", false, Option::<&str>::None),
            Dialect::Postgres | Dialect::Mssql => mapped("SMALLINT", false, Option::<&str>::None),
            Dialect::Sqlite => mapped("INTEGER", false, Option::<&str>::None),
        },
        "bit" | "bit varying" | "varbit" => {
            let len = parse_single_len(parsed.args.as_deref());
            if source_dialect == Dialect::Mssql {
                // SQL Server BIT 是标准布尔类型（0 / 1）
                match target_dialect {
                    Dialect::Mssql => mapped("BIT", false, Option::<&str>::None),
                    Dialect::Postgres => mapped("BOOLEAN", false, Option::<&str>::None),
                    Dialect::Mysql => mapped("TINYINT(1)", false, Option::<&str>::None),
                    Dialect::Sqlite => {
                        mapped("INTEGER", false, Some("SQLite 无独立布尔类型，以 0 / 1 整数存储"))
                    }
                }
            } else if source_dialect == Dialect::Postgres {
                // PostgreSQL BIT / VARBIT 以 '0101' 位串文本读出，不能当十进制整数写进 MySQL BIT 或 BIGINT
                let varying = matches!(parsed.base.as_str(), "bit varying" | "varbit");
                match target_dialect {
                    Dialect::Postgres => {
                        let base = if varying { "BIT VARYING" } else { "BIT" };
                        let ty = match len {
                            Some(n) => format!("{base}({n})"),
                            None => base.to_string(),
                        };
                        mapped(ty, false, Option::<&str>::None)
                    }
                    Dialect::Mysql => {
                        let ty = match len {
                            Some(n) if n <= 255 => format!("VARCHAR({n})"),
                            _ if is_pk => "VARCHAR(255)".to_string(),
                            _ => "TEXT".to_string(),
                        };
                        mapped(
                            ty,
                            true,
                            Some("PostgreSQL 的 BIT 位串按 '0101' 文本读出，映射为文本避免被按十进制误解析"),
                        )
                    }
                    Dialect::Mssql => {
                        let ty = match len {
                            Some(n) if n <= 255 => format!("NVARCHAR({n})"),
                            _ if is_pk => "NVARCHAR(255)".to_string(),
                            _ => "NVARCHAR(MAX)".to_string(),
                        };
                        mapped(
                            ty,
                            true,
                            Some("PostgreSQL 的 BIT 位串按 '0101' 文本读出，映射为文本原样保留"),
                        )
                    }
                    Dialect::Sqlite => mapped(
                        "TEXT",
                        true,
                        Some("PostgreSQL 的 BIT 位串按 '0101' 文本原样保留"),
                    ),
                }
            } else {
                // MySQL BIT(n) 按无符号整数读出；n > 63 可能超出有符号 64 位整数上限
                match target_dialect {
                    Dialect::Mysql => match len {
                        Some(n) if n <= 64 => {
                            mapped(format!("BIT({n})"), false, Option::<&str>::None)
                        }
                        _ => mapped("BIT(1)", false, Option::<&str>::None),
                    },
                    Dialect::Postgres => {
                        if len.is_some_and(|n| n > 63) {
                            mapped(
                                "NUMERIC(20, 0)",
                                false,
                                Some("MySQL 的 BIT(64) 可超出有符号 64 位整数，映射为 NUMERIC(20, 0) 保留完整范围"),
                            )
                        } else {
                            mapped(
                                "BIGINT",
                                false,
                                Some("MySQL 的 BIT 按无符号整数读出，映射为 BIGINT"),
                            )
                        }
                    }
                    Dialect::Mssql => {
                        if len == Some(1) {
                            mapped("BIT", false, Option::<&str>::None)
                        } else if len.is_some_and(|n| n > 63) {
                            mapped(
                                "DECIMAL(20, 0)",
                                false,
                                Some("MySQL 的 BIT(64) 可超出有符号 64 位整数，映射为 DECIMAL(20, 0) 保留完整范围"),
                            )
                        } else {
                            mapped(
                                "BIGINT",
                                false,
                                Some("MySQL 的多位 BIT 按无符号整数读出，映射为 BIGINT"),
                            )
                        }
                    }
                    Dialect::Sqlite => {
                        if len.is_some_and(|n| n > 63) {
                            mapped(
                                "TEXT",
                                false,
                                Some("MySQL 的 BIT(64) 可能超出 SQLite 有符号 64 位上限，映射为 TEXT 保精度"),
                            )
                        } else {
                            mapped("INTEGER", false, Option::<&str>::None)
                        }
                    }
                }
            }
        }

        // ---- 精确小数 ----
        "decimal" | "numeric" | "dec" | "fixed" | "money" | "smallmoney" => match target_dialect {
            Dialect::Postgres => match parse_precision_scale(parsed.args.as_deref()) {
                Some((p, s)) if p <= 1000 && s <= p => {
                    mapped(format!("NUMERIC({p}, {s})"), false, Option::<&str>::None)
                }
                _ if parsed.base == "money" => {
                    mapped("NUMERIC(19, 4)", false, Option::<&str>::None)
                }
                _ if parsed.base == "smallmoney" => {
                    mapped("NUMERIC(10, 4)", false, Option::<&str>::None)
                }
                _ => mapped("NUMERIC", false, Option::<&str>::None),
            },
            Dialect::Mysql => match parse_precision_scale(parsed.args.as_deref()) {
                Some((p, s)) if p <= 65 && s <= 30 && s <= p => {
                    mapped(format!("DECIMAL({p}, {s})"), false, Option::<&str>::None)
                }
                Some((p, s)) => mapped(
                    format!("DECIMAL({}, {})", p.min(65), s.min(30).min(p.min(65))),
                    true,
                    Some("精度超出 MySQL DECIMAL(65, 30) 上限，已按上限截断"),
                ),
                None if parsed.base == "money" => {
                    mapped("DECIMAL(19, 4)", false, Option::<&str>::None)
                }
                None if parsed.base == "smallmoney" => {
                    mapped("DECIMAL(10, 4)", false, Option::<&str>::None)
                }
                None => mapped(
                    "DECIMAL(38, 10)",
                    true,
                    Some("源列未指定精度，MySQL 默认映射为 DECIMAL(38, 10)，可按需调整"),
                ),
            },
            Dialect::Mssql => match parse_precision_scale(parsed.args.as_deref()) {
                Some((p, s)) if p <= 38 && s <= p => {
                    mapped(format!("DECIMAL({p}, {s})"), false, Option::<&str>::None)
                }
                Some((p, s)) => mapped(
                    format!("DECIMAL({}, {})", p.min(38), s.min(p.min(38))),
                    true,
                    Some("精度超出 SQL Server DECIMAL(38) 上限，已按上限截断"),
                ),
                None if parsed.base == "money" => {
                    mapped("DECIMAL(19, 4)", false, Option::<&str>::None)
                }
                None if parsed.base == "smallmoney" => {
                    mapped("DECIMAL(10, 4)", false, Option::<&str>::None)
                }
                None => mapped(
                    "DECIMAL(38, 10)",
                    true,
                    Some("源列未指定精度，SQL Server 默认映射为 DECIMAL(38, 10)，可按需调整"),
                ),
            },
            Dialect::Sqlite => mapped(
                "TEXT",
                false,
                Some("SQLite 的 NUMERIC 会转成 64 位浮点丢精度，映射为 TEXT 原样保留十进制小数"),
            ),
        },

        // ---- 浮点 ----
        "float" | "float4" | "real" => match target_dialect {
            Dialect::Postgres => {
                // SQLite 的 REAL 与 SQL Server 的 FLOAT(53) 都是 64 位 IEEE 754 浮点
                if source_dialect == Dialect::Sqlite
                    || (source_dialect == Dialect::Mssql && parsed.base == "float")
                {
                    mapped("DOUBLE PRECISION", false, Option::<&str>::None)
                } else {
                    mapped("REAL", false, Option::<&str>::None)
                }
            }
            Dialect::Mysql => {
                if source_dialect == Dialect::Sqlite
                    || (source_dialect == Dialect::Mssql && parsed.base == "float")
                {
                    mapped("DOUBLE", false, Option::<&str>::None)
                } else {
                    mapped("FLOAT", false, Option::<&str>::None)
                }
            }
            Dialect::Mssql => {
                if source_dialect == Dialect::Sqlite || parsed.base == "float" {
                    mapped("FLOAT", false, Option::<&str>::None)
                } else {
                    mapped("REAL", false, Option::<&str>::None)
                }
            }
            Dialect::Sqlite => mapped("REAL", false, Option::<&str>::None),
        },
        "double" | "double precision" | "float8" => match target_dialect {
            Dialect::Postgres => mapped("DOUBLE PRECISION", false, Option::<&str>::None),
            Dialect::Mysql => mapped("DOUBLE", false, Option::<&str>::None),
            Dialect::Mssql => mapped("FLOAT", false, Option::<&str>::None),
            Dialect::Sqlite => mapped("REAL", false, Option::<&str>::None),
        },

        // ---- 二进制 ----
        "bytea" | "blob" | "tinyblob" | "mediumblob" | "longblob" | "binary" | "varbinary"
        | "image" => match target_dialect {
            Dialect::Postgres => mapped("BYTEA", false, Option::<&str>::None),
            Dialect::Sqlite => mapped("BLOB", false, Option::<&str>::None),
            Dialect::Mssql => {
                if is_pk {
                    mapped(
                        "VARBINARY(255)",
                        true,
                        Some("SQL Server 主键不能使用 VARBINARY(MAX)，已映射为 VARBINARY(255)"),
                    )
                } else if parsed.base == "binary" {
                    match parse_single_len(parsed.args.as_deref()) {
                        Some(n) if n <= 8000 => {
                            mapped(format!("BINARY({n})"), false, Option::<&str>::None)
                        }
                        _ => mapped("VARBINARY(MAX)", false, Option::<&str>::None),
                    }
                } else if parsed.base == "varbinary" {
                    match parse_single_len(parsed.args.as_deref()) {
                        Some(n) if n <= 8000 => {
                            mapped(format!("VARBINARY({n})"), false, Option::<&str>::None)
                        }
                        _ => mapped("VARBINARY(MAX)", false, Option::<&str>::None),
                    }
                } else {
                    mapped("VARBINARY(MAX)", false, Option::<&str>::None)
                }
            }
            Dialect::Mysql => {
                if is_pk {
                    mapped(
                        "VARBINARY(255)",
                        true,
                        Some("MySQL 主键不能是无长度的 BLOB，已映射为 VARBINARY(255)"),
                    )
                } else if parsed.base == "binary" {
                    match parse_single_len(parsed.args.as_deref()) {
                        Some(n) if n <= 255 => {
                            mapped(format!("BINARY({n})"), false, Option::<&str>::None)
                        }
                        _ => mapped("LONGBLOB", false, Option::<&str>::None),
                    }
                } else if parsed.base == "varbinary" {
                    match parse_single_len(parsed.args.as_deref()) {
                        Some(n) if n <= 16383 => {
                            mapped(format!("VARBINARY({n})"), false, Option::<&str>::None)
                        }
                        _ => mapped("LONGBLOB", false, Option::<&str>::None),
                    }
                } else {
                    mapped("LONGBLOB", false, Option::<&str>::None)
                }
            }
        },

        // ---- JSON ----
        "json" | "jsonb" => match target_dialect {
            Dialect::Postgres => {
                let ty = if source_dialect == Dialect::Postgres && parsed.base == "json" {
                    "JSON"
                } else {
                    "JSONB"
                };
                mapped(ty, false, Option::<&str>::None)
            }
            Dialect::Mysql => {
                if is_pk {
                    mapped(
                        "VARCHAR(255)",
                        true,
                        Some("MySQL 的 JSON 列不能作主键，已映射为 VARCHAR(255)"),
                    )
                } else {
                    mapped("JSON", false, Option::<&str>::None)
                }
            }
            Dialect::Mssql => {
                let ty = if is_pk {
                    "NVARCHAR(255)"
                } else {
                    "NVARCHAR(MAX)"
                };
                mapped(ty, false, Some("SQL Server 以 NVARCHAR 存储 JSON 文本"))
            }
            Dialect::Sqlite => mapped("TEXT", false, Some("SQLite 以 TEXT 存储 JSON 文本")),
        },

        // ---- UUID ----
        "uuid" | "uniqueidentifier" => match target_dialect {
            Dialect::Postgres => mapped("UUID", false, Option::<&str>::None),
            Dialect::Mysql => mapped("CHAR(36)", false, Option::<&str>::None),
            Dialect::Mssql => mapped("UNIQUEIDENTIFIER", false, Option::<&str>::None),
            Dialect::Sqlite => mapped("TEXT", false, Option::<&str>::None),
        },

        // ---- 日期与时间 ----
        "date" => match target_dialect {
            Dialect::Postgres | Dialect::Mysql | Dialect::Mssql => {
                mapped("DATE", false, Option::<&str>::None)
            }
            Dialect::Sqlite => mapped("TEXT", false, Option::<&str>::None),
        },
        "time" | "time without time zone" => match target_dialect {
            Dialect::Postgres => {
                let note = (source_dialect == Dialect::Mysql)
                    .then_some("MySQL 的 TIME 允许负值或超过 24 小时，若包含此类值请改为 TEXT");
                mapped("TIME", source_dialect == Dialect::Mysql, note)
            }
            Dialect::Mysql => {
                if source_dialect == Dialect::Mysql {
                    match parse_single_len(parsed.args.as_deref()) {
                        Some(n) if n <= 6 => {
                            mapped(format!("TIME({n})"), false, Option::<&str>::None)
                        }
                        _ => mapped("TIME", false, Option::<&str>::None),
                    }
                } else {
                    mapped("TIME(6)", false, Option::<&str>::None)
                }
            }
            Dialect::Mssql => {
                let note = (source_dialect == Dialect::Mysql)
                    .then_some("MySQL 的 TIME 允许负值或超过 24 小时，若包含此类值请改为 NVARCHAR(32)");
                mapped("TIME(6)", source_dialect == Dialect::Mysql, note)
            }
            Dialect::Sqlite => mapped("TEXT", false, Option::<&str>::None),
        },
        "timetz" | "time with time zone" => match target_dialect {
            Dialect::Postgres => mapped("TIME WITH TIME ZONE", false, Option::<&str>::None),
            Dialect::Mysql => mapped(
                "VARCHAR(32)",
                true,
                Some("MySQL 的 TIME 不支持时区偏移，默认按 VARCHAR(32) 原样保留"),
            ),
            Dialect::Mssql => mapped(
                "NVARCHAR(32)",
                true,
                Some("SQL Server 的 TIME 不支持时区偏移，默认按 NVARCHAR(32) 原样保留"),
            ),
            Dialect::Sqlite => mapped("TEXT", false, Option::<&str>::None),
        },
        "timestamp" if source_dialect == Dialect::Mssql => match target_dialect {
            // SQL Server 的 timestamp 是 rowversion 别名（8 字节自动递增二进制版本号，不是日期时间）
            Dialect::Postgres => mapped("BYTEA", false, Some("SQL Server 的 timestamp 实际为 8 字节二进制 rowversion，已映射为 BYTEA")),
            Dialect::Mysql => mapped("VARBINARY(8)", false, Some("SQL Server 的 timestamp 实际为 8 字节二进制 rowversion，已映射为 VARBINARY(8)")),
            Dialect::Mssql => mapped("VARBINARY(8)", false, Some("SQL Server 的 timestamp/rowversion 不可显式写入，目标列已改为 VARBINARY(8) 保留原值")),
            Dialect::Sqlite => mapped("BLOB", false, Some("SQL Server 的 timestamp 实际为 8 字节二进制 rowversion，已映射为 BLOB")),
        },
        "rowversion" => match target_dialect {
            Dialect::Postgres => mapped("BYTEA", false, Option::<&str>::None),
            Dialect::Mysql => mapped("VARBINARY(8)", false, Option::<&str>::None),
            Dialect::Mssql => mapped(
                "VARBINARY(8)",
                false,
                Some("rowversion 不可显式写入，目标列已改为 VARBINARY(8)"),
            ),
            Dialect::Sqlite => mapped("BLOB", false, Option::<&str>::None),
        },
        "datetime" | "datetime2" | "smalldatetime" | "timestamp"
        | "timestamp without time zone" => match target_dialect {
            Dialect::Postgres => mapped("TIMESTAMP", false, Option::<&str>::None),
            Dialect::Mysql => mapped("DATETIME(6)", false, Option::<&str>::None),
            Dialect::Mssql => mapped("DATETIME2(6)", false, Option::<&str>::None),
            Dialect::Sqlite => mapped("TEXT", false, Option::<&str>::None),
        },
        "timestamptz" | "timestamp with time zone" | "datetimeoffset" => match target_dialect {
            Dialect::Postgres => mapped("TIMESTAMP WITH TIME ZONE", false, Option::<&str>::None),
            Dialect::Mysql => mapped(
                "VARCHAR(64)",
                true,
                Some("MySQL 的 DATETIME 不保存时区偏移、TIMESTAMP 仅支持到 2038 年，默认按 VARCHAR(64) 原样保留含时区的时间文本"),
            ),
            Dialect::Mssql => mapped("DATETIMEOFFSET(6)", false, Option::<&str>::None),
            Dialect::Sqlite => mapped("TEXT", false, Option::<&str>::None),
        },
        base if base == "interval" || base.starts_with("interval ") => match target_dialect {
            Dialect::Postgres => mapped("INTERVAL", false, Option::<&str>::None),
            Dialect::Mysql => mapped(
                "VARCHAR(128)",
                true,
                Some("MySQL 没有原生 INTERVAL 列类型，按文本保留"),
            ),
            Dialect::Mssql => mapped(
                "NVARCHAR(128)",
                true,
                Some("SQL Server 没有原生 INTERVAL 列类型，按文本保留"),
            ),
            Dialect::Sqlite => mapped("TEXT", true, Some("SQLite 没有原生 INTERVAL 类型，按文本保留")),
        },

        // ---- 字符串 ----
        "char" | "character" | "nchar" => {
            let len = parse_single_len(parsed.args.as_deref());
            match target_dialect {
                Dialect::Postgres => match len {
                    Some(n) => mapped(format!("CHAR({n})"), false, Option::<&str>::None),
                    None => mapped("TEXT", false, Option::<&str>::None),
                },
                Dialect::Mysql => match len {
                    Some(n) if n <= 255 => mapped(format!("CHAR({n})"), false, Option::<&str>::None),
                    Some(n) if n <= 16383 => {
                        mapped(format!("VARCHAR({n})"), false, Option::<&str>::None)
                    }
                    _ if is_pk => mapped("VARCHAR(255)", true, Some("MySQL 主键长度受限，已映射为 VARCHAR(255)")),
                    _ => mapped("LONGTEXT", false, Option::<&str>::None),
                },
                Dialect::Mssql => match len {
                    Some(n) if is_pk && n > 255 => mapped(
                        "NVARCHAR(255)",
                        true,
                        Some("SQL Server 主键索引长度受限（900 字节），已调整为 NVARCHAR(255)"),
                    ),
                    Some(n) if n <= 4000 => {
                        mapped(format!("NCHAR({n})"), false, Option::<&str>::None)
                    }
                    _ if is_pk => mapped(
                        "NVARCHAR(255)",
                        true,
                        Some("SQL Server 主键需要明确长度，已映射为 NVARCHAR(255)"),
                    ),
                    _ => mapped("NVARCHAR(MAX)", false, Option::<&str>::None),
                },
                Dialect::Sqlite => mapped("TEXT", false, Option::<&str>::None),
            }
        }
        "varchar" | "character varying" | "nvarchar" | "varying character" => {
            let len = parse_single_len(parsed.args.as_deref());
            match target_dialect {
                Dialect::Postgres => match len {
                    Some(n) => mapped(format!("VARCHAR({n})"), false, Option::<&str>::None),
                    None => mapped("TEXT", false, Option::<&str>::None),
                },
                Dialect::Mysql => match len {
                    Some(n) if is_pk && n > 255 => mapped(
                        "VARCHAR(255)",
                        true,
                        Some("MySQL utf8mb4 主键索引长度受限，已调整为 VARCHAR(255)"),
                    ),
                    Some(n) if n <= 4096 => {
                        mapped(format!("VARCHAR({n})"), false, Option::<&str>::None)
                    }
                    _ if is_pk => mapped(
                        "VARCHAR(255)",
                        true,
                        Some("MySQL 主键需要明确长度，已映射为 VARCHAR(255)"),
                    ),
                    _ => mapped("LONGTEXT", false, Option::<&str>::None),
                },
                Dialect::Mssql => match len {
                    Some(n) if is_pk && n > 255 => mapped(
                        "NVARCHAR(255)",
                        true,
                        Some("SQL Server 主键索引长度受限（900 字节），已调整为 NVARCHAR(255)"),
                    ),
                    Some(n) if n <= 4000 => {
                        mapped(format!("NVARCHAR({n})"), false, Option::<&str>::None)
                    }
                    _ if is_pk => mapped(
                        "NVARCHAR(255)",
                        true,
                        Some("SQL Server 主键需要明确长度，已映射为 NVARCHAR(255)"),
                    ),
                    _ => mapped("NVARCHAR(MAX)", false, Option::<&str>::None),
                },
                Dialect::Sqlite => mapped("TEXT", false, Option::<&str>::None),
            }
        }
        "text" | "ntext" | "tinytext" | "mediumtext" | "longtext" | "clob" | "citext" | "xml"
        | "name" => match target_dialect {
            Dialect::Postgres => mapped("TEXT", false, Option::<&str>::None),
            Dialect::Sqlite => mapped("TEXT", false, Option::<&str>::None),
            Dialect::Mysql => {
                if is_pk {
                    mapped(
                        "VARCHAR(255)",
                        true,
                        Some("MySQL 主键不能是无长度的 TEXT，已映射为 VARCHAR(255)"),
                    )
                } else {
                    mapped("LONGTEXT", false, Option::<&str>::None)
                }
            }
            Dialect::Mssql => {
                if is_pk {
                    mapped(
                        "NVARCHAR(255)",
                        true,
                        Some("SQL Server 主键不能使用 NVARCHAR(MAX)，已映射为 NVARCHAR(255)"),
                    )
                } else {
                    mapped("NVARCHAR(MAX)", false, Option::<&str>::None)
                }
            }
        },

        // ---- 枚举 / 集合 ----
        "enum" | "set" => match target_dialect {
            Dialect::Postgres => mapped(
                "TEXT",
                true,
                Some("源表的枚举 / 集合定义未迁移，映射为 TEXT 保留值"),
            ),
            Dialect::Sqlite => mapped(
                "TEXT",
                true,
                Some("SQLite 无枚举类型，映射为 TEXT 保留值"),
            ),
            Dialect::Mysql => {
                let ty = if is_pk { "VARCHAR(255)" } else { "TEXT" };
                mapped(
                    ty,
                    true,
                    Some("未自动迁移枚举值约束，映射为文本类型（可按需手动修改）"),
                )
            }
            Dialect::Mssql => {
                let ty = if is_pk {
                    "NVARCHAR(255)"
                } else {
                    "NVARCHAR(MAX)"
                };
                mapped(
                    ty,
                    true,
                    Some("SQL Server 无原生枚举类型，映射为 Unicode 文本保留值"),
                )
            }
        },

        // ---- 其余自定义 / 空间 / 网络类型等 ----
        _ => match target_dialect {
            Dialect::Postgres => mapped(
                "TEXT",
                true,
                Some(format!(
                    "类型「{}」无法直接映射，默认降级为 TEXT（可手动调整）",
                    declared_type.trim()
                )),
            ),
            Dialect::Sqlite => mapped(
                "TEXT",
                true,
                Some(format!(
                    "类型「{}」在 SQLite 中默认按 TEXT 保留原文",
                    declared_type.trim()
                )),
            ),
            Dialect::Mysql => {
                let ty = if is_pk { "VARCHAR(255)" } else { "TEXT" };
                mapped(
                    ty,
                    true,
                    Some(format!(
                        "类型「{}」无法直接映射，默认降级为 {ty}（可手动调整）",
                        declared_type.trim()
                    )),
                )
            }
            Dialect::Mssql => {
                let ty = if is_pk {
                    "NVARCHAR(255)"
                } else {
                    "NVARCHAR(MAX)"
                };
                mapped(
                    ty,
                    true,
                    Some(format!(
                        "类型「{}」无法直接映射，默认降级为 {ty}（可手动调整）",
                        declared_type.trim()
                    )),
                )
            }
        },
    }
}

/// 按源表结构生成「新建目标表」的默认列映射列表。
pub fn default_create_columns(
    source_dialect: Dialect,
    target_dialect: Dialect,
    source: &TableStructure,
) -> Vec<ColumnTypeMapping> {
    source
        .columns
        .iter()
        .map(|col| {
            let mapped = map_column_type(
                source_dialect,
                target_dialect,
                &col.declared_type,
                col.primary_key,
            );
            // MySQL / PostgreSQL 上主键列强制 NOT NULL
            let nullable = if col.primary_key && target_dialect != Dialect::Sqlite {
                false
            } else {
                col.nullable
            };
            let mut notes: Vec<String> = Vec::new();
            if let Some(note) = mapped.note {
                notes.push(note);
            }
            if col.generated {
                notes.push(
                    "源列是生成列：建表时按普通列创建，复制数据时写入计算后的结果值".to_string(),
                );
            }
            ColumnTypeMapping {
                source_name: col.name.clone(),
                source_type: col.declared_type.clone(),
                source_nullable: col.nullable,
                source_primary_key: col.primary_key,
                source_generated: col.generated,
                target_name: col.name.clone(),
                target_type: mapped.target_type,
                nullable,
                primary_key: col.primary_key,
                include: true,
                lossy: mapped.lossy,
                note: (!notes.is_empty()).then(|| notes.join("；")),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 建表 DDL 拼接与 AST 复核
// ---------------------------------------------------------------------------

/// 拼好目标表在对象树里的名字和 SQL 里带引号的限定名。
pub(crate) fn resolve_target_name(
    dialect: Dialect,
    schema: Option<&str>,
    table: &str,
) -> Result<(String, String, Option<String>), AppError> {
    check_identifier(dialect, "目标表名", table)?;
    match dialect {
        Dialect::Sqlite => {
            if let Some(s) = schema.filter(|s| !s.trim().is_empty()) {
                return Err(invalid(format!("SQLite 不支持指定模式名「{s}」，请留空")));
            }
            let quoted = dialect.quote_ident(table);
            Ok((table.to_string(), quoted, None))
        }
        Dialect::Postgres | Dialect::Mysql | Dialect::Mssql => {
            let schema = schema
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    invalid(if dialect == Dialect::Mysql {
                        "请选择目标数据库"
                    } else {
                        "请选择目标模式（schema）"
                    })
                })?;
            check_identifier(dialect, "目标模式 / 库名", schema)?;
            if schema.contains('.') {
                return Err(invalid("目标模式 / 库名不能包含点号（.）"));
            }
            if is_system_schema(dialect, schema) {
                return Err(invalid(format!("不能向系统模式 / 系统库「{schema}」建表")));
            }
            let qualified_name = format!("{schema}.{table}");
            let quoted = format!(
                "{}.{}",
                dialect.quote_ident(schema),
                dialect.quote_ident(table)
            );
            Ok((qualified_name, quoted, Some(schema.to_string())))
        }
    }
}

/// 按源表结构与（可选）用户编辑后的列规格生成并复核 `CREATE TABLE` 计划。
pub(crate) fn build_create_plan(
    source_dialect: Dialect,
    target_dialect: Dialect,
    source: &TableStructure,
    target_schema: Option<&str>,
    target_table: &str,
    user_columns: Option<&[CreateColumnSpec]>,
) -> Result<CreatePlan, AppError> {
    if source.kind != ObjectKind::Table {
        return Err(invalid("只能复制普通表，不能复制视图"));
    }
    if source.columns.is_empty() {
        return Err(invalid("源表没有任何列，无法建表"));
    }
    let (qualified_name, quoted_table, resolved_schema) =
        resolve_target_name(target_dialect, target_schema, target_table)?;

    let defaults = default_create_columns(source_dialect, target_dialect, source);
    let columns: Vec<ColumnTypeMapping> = match user_columns {
        None => defaults,
        Some(specs) => {
            if specs.len() > MAX_COPY_COLUMNS {
                return Err(invalid(format!("一次建表最多包含 {MAX_COPY_COLUMNS} 列")));
            }
            let mut out = Vec::with_capacity(specs.len());
            let mut seen_source: Vec<String> = Vec::with_capacity(specs.len());
            for spec in specs {
                if seen_source.iter().any(|s| s == &spec.source_name) {
                    return Err(invalid(format!("源列「{}」重复出现", spec.source_name)));
                }
                let Some(base) = defaults.iter().find(|d| d.source_name == spec.source_name) else {
                    return Err(invalid(format!(
                        "「{}」不是源表的列（源表结构可能已变化，请重新打开）",
                        spec.source_name
                    )));
                };
                seen_source.push(spec.source_name.clone());
                let mut entry = base.clone();
                let new_type = spec.target_type.trim().to_string();
                if new_type != entry.target_type {
                    entry.lossy = false;
                    entry.note = None;
                }
                entry.target_name = spec.target_name.clone();
                entry.target_type = new_type;
                entry.nullable = if spec.primary_key && target_dialect != Dialect::Sqlite {
                    false
                } else {
                    spec.nullable
                };
                entry.primary_key = spec.primary_key;
                entry.include = spec.include;
                out.push(entry);
            }
            out
        }
    };

    let included: Vec<&ColumnTypeMapping> = columns.iter().filter(|c| c.include).collect();
    if included.is_empty() {
        return Err(invalid("至少选择一列才能建表"));
    }
    if included.len() > MAX_COPY_COLUMNS {
        return Err(invalid(format!("一次建表最多包含 {MAX_COPY_COLUMNS} 列")));
    }

    let mut seen_target: Vec<String> = Vec::with_capacity(included.len());
    let mut col_defs: Vec<String> = Vec::with_capacity(included.len());
    let mut expected_cols: Vec<(String, bool)> = Vec::with_capacity(included.len());

    // 主键列按源表 `primary_key_position` 排序，新增勾选的主键排在后面
    let mut pk_cols: Vec<(i64, usize, String)> = Vec::new();

    for (idx, col) in included.iter().enumerate() {
        check_identifier(target_dialect, "目标列名", &col.target_name)?;
        let folded = col.target_name.to_lowercase();
        if seen_target.contains(&folded) {
            return Err(invalid(format!(
                "目标列名「{}」重复（不区分大小写）",
                col.target_name
            )));
        }
        seen_target.push(folded);
        let ty = check_type_text(&col.target_name, &col.target_type)?;
        if target_dialect == Dialect::Mysql && col.primary_key {
            let parsed_ty = parse_declared_type(&ty);
            if matches!(
                parsed_ty.base.as_str(),
                "text"
                    | "tinytext"
                    | "mediumtext"
                    | "longtext"
                    | "blob"
                    | "tinyblob"
                    | "mediumblob"
                    | "longblob"
                    | "json"
            ) {
                return Err(invalid(format!(
                    "MySQL 主键列「{}」不能使用 {} 类型，请改用 VARCHAR(255) 或 VARBINARY(255)",
                    col.target_name, ty
                )));
            }
        }
        if target_dialect == Dialect::Mssql && col.primary_key {
            let parsed_ty = parse_declared_type(&ty);
            let is_max = parsed_ty
                .args
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case("max"));
            if matches!(parsed_ty.base.as_str(), "text" | "ntext" | "image" | "xml")
                || (is_max
                    && matches!(
                        parsed_ty.base.as_str(),
                        "varchar" | "nvarchar" | "varbinary"
                    ))
            {
                return Err(invalid(format!(
                    "SQL Server 主键列「{}」不能使用 {} 类型，请改用 NVARCHAR(255) 或 VARBINARY(255)",
                    col.target_name, ty
                )));
            }
        }
        let mut def = format!("  {} {ty}", target_dialect.quote_ident(&col.target_name));
        if !col.nullable {
            def.push_str(" NOT NULL");
        }
        col_defs.push(def);
        expected_cols.push((col.target_name.clone(), col.nullable));

        if col.primary_key {
            let pos = source
                .columns
                .iter()
                .find(|s| s.name == col.source_name)
                .map(|s| s.primary_key_position)
                .filter(|&p| p > 0)
                .unwrap_or(i64::MAX);
            pk_cols.push((pos, idx, col.target_name.clone()));
        }
    }

    pk_cols.sort_by_key(|(pos, idx, _)| (*pos, *idx));
    let expected_pk: Vec<String> = pk_cols.into_iter().map(|(_, _, name)| name).collect();
    if !expected_pk.is_empty() {
        let pk_list = expected_pk
            .iter()
            .map(|name| target_dialect.quote_ident(name))
            .collect::<Vec<_>>()
            .join(", ");
        col_defs.push(format!("  PRIMARY KEY ({pk_list})"));
    }

    let create_sql = format!(
        "CREATE TABLE {quoted_table} (\n{}\n);",
        col_defs.join(",\n")
    );

    review_create_table_sql(
        target_dialect,
        &create_sql,
        resolved_schema.as_deref(),
        target_table,
        &expected_cols,
        &expected_pk,
    )?;

    let mut warnings = Vec::new();
    if source.autoincrement {
        warnings.push(
            "建表不会自动迁移自增序列与默认值表达式，复制数据时将保留源表原主键值；如需自增请建表后补充"
                .to_string(),
        );
    }
    if source.indexes.iter().any(|idx| idx.origin != "pk") || !source.foreign_keys.is_empty() {
        warnings.push("二级索引、外键约束与触发器不会随建表自动迁移".to_string());
    }
    if included.iter().any(|c| c.lossy) {
        warnings.push("部分列存在跨方言有损或降级类型映射，请在列映射表中核对".to_string());
    }

    Ok(CreatePlan {
        qualified_name,
        quoted_table,
        columns,
        create_sql,
        warnings,
    })
}

/// 复核列的数据类型 AST：拦截 `TABLE(...)` / `OBJECT(...)` / `NESTED(...)` / `UNSPECIFIED` 等容器类型，
/// 以及会在 SQLite / MySQL / PostgreSQL 上隐式展开成约束或序列的特殊关键字（如 `NOTNULL`、`SERIAL`）。
fn review_data_type(data_type: &DataType) -> bool {
    match data_type {
        DataType::Table(_)
        | DataType::Object(_)
        | DataType::Nested(_)
        | DataType::Unspecified
        | DataType::Trigger
        | DataType::Enum(_, _)
        | DataType::Set(_)
        | DataType::Struct(_, _)
        | DataType::Union(_) => false,
        DataType::Array(elem) => match elem {
            sqlparser::ast::ArrayElemTypeDef::AngleBracket(inner)
            | sqlparser::ast::ArrayElemTypeDef::SquareBracket(inner, _)
            | sqlparser::ast::ArrayElemTypeDef::Parenthesis(inner)
            | sqlparser::ast::ArrayElemTypeDef::ParenthesisNotNull(inner)
            | sqlparser::ast::ArrayElemTypeDef::Qualified(inner, _) => review_data_type(inner),
            sqlparser::ast::ArrayElemTypeDef::None => true,
        },
        DataType::Custom(name, modifiers) => {
            if !modifiers.is_empty() {
                return false;
            }
            let parts: Vec<String> = name
                .0
                .iter()
                .filter_map(|p| match p {
                    ObjectNamePart::Identifier(ident) => Some(ident.value.to_ascii_lowercase()),
                    ObjectNamePart::Function(_) => None,
                })
                .collect();
            if parts.len() != name.0.len() || parts.is_empty() || parts.len() > 2 {
                return false;
            }
            !parts.iter().any(|p| {
                matches!(
                    p.as_str(),
                    "notnull"
                        | "serial"
                        | "smallserial"
                        | "bigserial"
                        | "auto_increment"
                        | "autoincrement"
                        | "default"
                        | "check"
                        | "unique"
                        | "primary"
                        | "references"
                        | "generated"
                        | "constraint"
                        | "collate"
                )
            })
        }
        _ => true,
    }
}

/// 严格复核拼出来的 `CREATE TABLE` 语句：防用户在自定义类型名里夹带默认值、外键、检查约束或第二条语句。
pub(crate) fn review_create_table_sql(
    dialect: Dialect,
    sql_text: &str,
    expected_schema: Option<&str>,
    expected_table: &str,
    expected_columns: &[(String, bool)],
    expected_pk: &[String],
) -> Result<(), AppError> {
    let bad = || {
        invalid(
            "生成的建表语句未通过安全复核：请检查自定义类型名是否包含非法关键字、约束或多余子句",
        )
    };
    let statements = sql::parse(dialect, sql_text).ok_or_else(bad)?;
    let [Statement::CreateTable(create)] = statements.as_slice() else {
        return Err(bad());
    };
    if create.or_replace
        || create.temporary
        || create.unlogged
        || create.external
        || create.dynamic
        || create.global.is_some()
        || create.if_not_exists
        || create.transient
        || create.volatile
        || create.iceberg
        || create.snapshot
        || create.query.is_some()
        || create.like.is_some()
        || create.clone.is_some()
        || create.version.is_some()
        || create.inherits.is_some()
        || create.partition_of.is_some()
        || create.for_values.is_some()
        || create.comment.is_some()
        || create.on_commit.is_some()
        || create.on_cluster.is_some()
        || create.primary_key.is_some()
        || create.order_by.is_some()
        || create.partition_by.is_some()
        || create.cluster_by.is_some()
        || create.clustered_by.is_some()
        || create.location.is_some()
        || create.file_format.is_some()
        || create.hive_formats.is_some()
        || !matches!(create.hive_distribution, HiveDistributionStyle::NONE)
        || !create.sqlite_table_options.options.is_empty()
        || create.copy_grants
        || !matches!(create.table_options, CreateTableOptions::None)
    {
        return Err(bad());
    }

    // 核对表名与模式名
    let name_parts: Vec<&str> = create
        .name
        .0
        .iter()
        .map(|part| match part {
            ObjectNamePart::Identifier(ident) => Some(ident.value.as_str()),
            ObjectNamePart::Function(_) => None,
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(bad)?;
    match expected_schema {
        Some(schema) => {
            if name_parts.as_slice() != [schema, expected_table] {
                return Err(bad());
            }
        }
        None => {
            if name_parts.as_slice() != [expected_table] {
                return Err(bad());
            }
        }
    }

    // 核对列数、列名与选项：只允许空选项或唯一一个 NOT NULL
    if create.columns.len() != expected_columns.len() {
        return Err(bad());
    }
    for (col_def, (expected_name, nullable)) in create.columns.iter().zip(expected_columns) {
        if col_def.name.value != *expected_name {
            return Err(bad());
        }
        if !review_data_type(&col_def.data_type) {
            return Err(bad());
        }
        if *nullable {
            if !col_def.options.is_empty() {
                return Err(bad());
            }
        } else {
            let [opt] = col_def.options.as_slice() else {
                return Err(bad());
            };
            if opt.name.is_some() || !matches!(opt.option, ColumnOption::NotNull) {
                return Err(bad());
            }
        }
    }

    // 核对表级约束：无主键则空；有主键则恰好一个 PRIMARY KEY 且列清单逐一匹配
    if expected_pk.is_empty() {
        if !create.constraints.is_empty() {
            return Err(bad());
        }
    } else {
        let [TableConstraint::PrimaryKey(pk)] = create.constraints.as_slice() else {
            return Err(bad());
        };
        if pk.name.is_some()
            || pk.index_name.is_some()
            || pk.index_type.is_some()
            || !pk.include.is_empty()
            || !pk.index_options.is_empty()
            || pk.characteristics.is_some()
            || pk.columns.len() != expected_pk.len()
        {
            return Err(bad());
        }
        for (idx_col, expected_name) in pk.columns.iter().zip(expected_pk) {
            if idx_col.operator_class.is_some()
                || idx_col.column.options.sort.is_some()
                || idx_col.column.options.nulls_first.is_some()
                || idx_col.column.with_fill.is_some()
            {
                return Err(bad());
            }
            let Expr::Identifier(ident) = &idx_col.column.expr else {
                return Err(bad());
            };
            if ident.value != *expected_name {
                return Err(bad());
            }
        }
    }

    // 再过一遍安全分析器，保证闸门同样认它是干净的单条 CREATE TABLE
    let script = sql::analyze(dialect, sql_text);
    if script.refused().is_some() {
        return Err(bad());
    }
    let [analyzed] = script.statements.as_slice() else {
        return Err(bad());
    };
    if analyzed.verb != "CREATE TABLE" || !analyzed.blacklisted.is_empty() {
        return Err(bad());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 已有表自动列匹配与兼容性检查
// ---------------------------------------------------------------------------

/// 粗分一个列类型的语义大类，用于在「写入已有表」时提前标出潜在类型不兼容。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypeFamily {
    Int,
    Float,
    Decimal,
    Bool,
    Bytes,
    Text,
    Json,
    Date,
    Time,
    DateTime,
    Uuid,
    Other,
}

fn type_family(declared_type: &str) -> TypeFamily {
    let parsed = parse_declared_type(declared_type);
    if parsed.is_array || parsed.base == "array" {
        return TypeFamily::Other;
    }
    match parsed.base.as_str() {
        "bool" | "boolean" => TypeFamily::Bool,
        "tinyint" if parse_single_len(parsed.args.as_deref()) == Some(1) => TypeFamily::Bool,
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "int2" | "int4"
        | "int8" | "serial" | "smallserial" | "bigserial" | "year" | "bit" => TypeFamily::Int,
        "decimal" | "numeric" | "dec" | "fixed" | "money" | "smallmoney" => TypeFamily::Decimal,
        "float" | "float4" | "real" | "double" | "double precision" | "float8" => TypeFamily::Float,
        "bytea" | "blob" | "tinyblob" | "mediumblob" | "longblob" | "binary" | "varbinary"
        | "image" | "rowversion" => TypeFamily::Bytes,
        "json" | "jsonb" => TypeFamily::Json,
        "uuid" | "uniqueidentifier" => TypeFamily::Uuid,
        "date" => TypeFamily::Date,
        "time" | "timetz" | "time without time zone" | "time with time zone" => TypeFamily::Time,
        "datetime"
        | "datetime2"
        | "smalldatetime"
        | "datetimeoffset"
        | "timestamp"
        | "timestamptz"
        | "timestamp without time zone"
        | "timestamp with time zone" => TypeFamily::DateTime,
        "char" | "character" | "nchar" | "varchar" | "character varying" | "nvarchar" | "text"
        | "ntext" | "tinytext" | "mediumtext" | "longtext" | "clob" | "citext" | "xml" | "enum"
        | "set" | "" => TypeFamily::Text,
        _ => TypeFamily::Other,
    }
}

/// SQLite 列类型亲和性（按 SQLite 文档 3.1 规则）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SqliteAffinity {
    Integer,
    Text,
    Blob,
    Real,
    Numeric,
}

fn sqlite_affinity(declared_type: &str) -> SqliteAffinity {
    let upper = declared_type.to_ascii_uppercase();
    if upper.contains("INT") {
        SqliteAffinity::Integer
    } else if upper.contains("CHAR") || upper.contains("CLOB") || upper.contains("TEXT") {
        SqliteAffinity::Text
    } else if upper.is_empty() || upper.contains("BLOB") {
        SqliteAffinity::Blob
    } else if upper.contains("REAL") || upper.contains("FLOA") || upper.contains("DOUB") {
        SqliteAffinity::Real
    } else {
        SqliteAffinity::Numeric
    }
}

/// 判断一个十进制文本被 SQLite 数值亲和性转成 64 位浮点后会不会丢精度。
fn sqlite_numeric_loses_precision(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.parse::<i64>().is_ok() {
        return false;
    }
    let Ok(as_f64) = trimmed.parse::<f64>() else {
        return false;
    };
    if !as_f64.is_finite() {
        return true;
    }
    let formatted = DbValue::Float(as_f64).to_cell().value.unwrap_or_default();
    decimal_canonical(trimmed) != decimal_canonical(&formatted)
}

fn decimal_canonical(text: &str) -> Option<(bool, String, i32)> {
    let (negative, rest) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    let (mantissa, exp) = match rest.find(['e', 'E']) {
        Some(at) => (&rest[..at], rest[at + 1..].parse::<i32>().ok()?),
        None => (rest, 0),
    };
    let (whole, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if (whole.is_empty() && frac.is_empty())
        || !whole
            .bytes()
            .chain(frac.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut digits: String = whole.chars().chain(frac.chars()).collect();
    let mut power = exp.checked_sub(i32::try_from(frac.len()).ok()?)?;
    let leading = digits.len() - digits.trim_start_matches('0').len();
    digits.drain(..leading);
    while digits.ends_with('0') {
        digits.pop();
        power = power.checked_add(1)?;
    }
    if digits.is_empty() {
        return Some((false, String::new(), 0));
    }
    Some((negative, digits, power))
}

/// 判断源列类型写进已有目标列类型的兼容性与提示。
pub fn assess_existing_pair(
    source_type: &str,
    target_dialect: Dialect,
    target_type: &str,
) -> (bool, Option<String>) {
    let src_parsed = parse_declared_type(source_type);
    let dst_parsed = parse_declared_type(target_type);
    let src = type_family(source_type);
    let dst = type_family(target_type);

    if target_dialect == Dialect::Sqlite {
        let affinity = sqlite_affinity(target_type);
        if matches!(
            affinity,
            SqliteAffinity::Numeric | SqliteAffinity::Integer | SqliteAffinity::Real
        ) && (src == TypeFamily::Decimal || src_parsed.unsigned)
        {
            return (
                false,
                Some(
                    "SQLite 数值亲和性列会把超长小数或超大无符号整数转成 64 位浮点并丢失精度；建议使用 TEXT 列"
                        .to_string(),
                ),
            );
        }
        return (true, None);
    }

    if matches!(
        src_parsed.base.as_str(),
        "timestamptz" | "timestamp with time zone" | "datetimeoffset"
    ) && matches!(
        dst_parsed.base.as_str(),
        "datetime" | "datetime2" | "smalldatetime" | "timestamp" | "timestamp without time zone"
    ) {
        return (
            false,
            Some(
                "源列含时区偏移，目标列不保存时区，评估时会拦截带时区的值以防静默丢时区"
                    .to_string(),
            ),
        );
    }
    if matches!(src_parsed.base.as_str(), "timetz" | "time with time zone")
        && matches!(dst_parsed.base.as_str(), "time" | "time without time zone")
    {
        return (
            false,
            Some("源列含时区偏移，目标 TIME 列不保存时区，评估时会拦截带时区的值".to_string()),
        );
    }

    if src == dst || dst == TypeFamily::Text {
        if src == TypeFamily::Bytes && dst == TypeFamily::Text {
            return (
                false,
                Some(
                    "源列是二进制而目标列是文本：将按十六进制文本写入，请确认是否预期".to_string(),
                ),
            );
        }
        return (true, None);
    }
    match (src, dst) {
        (TypeFamily::Int, TypeFamily::Decimal | TypeFamily::Float | TypeFamily::Bool)
        | (TypeFamily::Bool, TypeFamily::Int)
        | (TypeFamily::Decimal, TypeFamily::Float)
        | (
            TypeFamily::Text,
            TypeFamily::Json
            | TypeFamily::Uuid
            | TypeFamily::Date
            | TypeFamily::Time
            | TypeFamily::DateTime
            | TypeFamily::Decimal
            | TypeFamily::Int
            | TypeFamily::Float
            | TypeFamily::Bool,
        ) => (
            true,
            Some("写入时将逐行按目标列类型校验，不合法的值会在碰目标库前报错".to_string()),
        ),
        (TypeFamily::Bytes, _) | (_, TypeFamily::Bytes) => (
            false,
            Some("二进制列与非二进制列类型不匹配，除非源值是合法十六进制".to_string()),
        ),
        _ => (
            false,
            Some("源列与目标列类型大类不同，评估时将按目标列严格校验每行值".to_string()),
        ),
    }
}

/// 按列名自动匹配源表和已有目标表（先精确匹配，再不分大小写唯一匹配；跳过目标生成列）。
pub fn suggest_existing_mappings(
    source: &TableStructure,
    target_dialect: Dialect,
    target: &TableStructure,
) -> Vec<ExistingColumnMapping> {
    let writable_targets: Vec<&TableColumn> =
        target.columns.iter().filter(|c| !c.generated).collect();
    let mut used: Vec<String> = Vec::new();
    source
        .columns
        .iter()
        .map(|src_col| {
            let matched = writable_targets
                .iter()
                .find(|t| t.name == src_col.name && !used.contains(&t.name))
                .copied()
                .or_else(|| {
                    let mut folded = writable_targets.iter().filter(|t| {
                        t.name.eq_ignore_ascii_case(&src_col.name) && !used.contains(&t.name)
                    });
                    let first = folded.next().copied()?;
                    folded.next().is_none().then_some(first)
                });
            match matched {
                Some(tgt) => {
                    used.push(tgt.name.clone());
                    let (compatible, note) = assess_existing_pair(
                        &src_col.declared_type,
                        target_dialect,
                        &tgt.declared_type,
                    );
                    ExistingColumnMapping {
                        source_name: src_col.name.clone(),
                        source_type: src_col.declared_type.clone(),
                        target_name: Some(tgt.name.clone()),
                        target_type: Some(tgt.declared_type.clone()),
                        compatible,
                        note,
                    }
                }
                None => ExistingColumnMapping {
                    source_name: src_col.name.clone(),
                    source_type: src_col.declared_type.clone(),
                    target_name: None,
                    target_type: None,
                    compatible: true,
                    note: None,
                },
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 跨库单元格值适配（写入暂存前逐格校验）
// ---------------------------------------------------------------------------

/// 把源表读出的一格适配并校验为目标表可写入的 [`DbCell`]。
///
/// 原则：不悄悄改坏数据。允许语义等价的跨方言表达转换（如 PostgreSQL `true`/`false` ↔ MySQL/SQLite `1`/`0`），
/// 但精度溢出、SQLite `NaN`、PostgreSQL 文本 `\0`、MySQL `DATETIME` 时区偏移等都会直接返回中文报错，
/// 由调用方汇总成行/列级问题列表在触碰目标库前拒绝。
pub fn adapt_cell(
    source: &DbCell,
    target_dialect: Dialect,
    target_kind: Option<CellKind>,
    target_declared_type: &str,
) -> Result<DbCell, String> {
    let Some(raw) = source.value.as_deref() else {
        return Ok(DbValue::Null.to_cell());
    };
    if source.kind == CellKind::Null {
        return Ok(DbValue::Null.to_cell());
    }

    let dst_parsed = parse_declared_type(target_declared_type);

    // 目标是 SQLite（无固定列类型，按原生存储类精确写入，并防范数值亲和性把高精度数静默转成 f64）
    if target_dialect == Dialect::Sqlite {
        let affinity = sqlite_affinity(target_declared_type);
        let numeric_affinity = matches!(
            affinity,
            SqliteAffinity::Integer | SqliteAffinity::Numeric | SqliteAffinity::Real
        );
        return match source.kind {
            CellKind::Bool => match parse_bool(raw) {
                Some(b) => Ok(DbCell {
                    kind: CellKind::Int,
                    value: Some(if b { "1" } else { "0" }.to_string()),
                }),
                None => Err("不是合法的布尔值".to_string()),
            },
            CellKind::Int => typed_cell(CellKind::Int, Some(raw)),
            CellKind::Uint => {
                if let Ok(v) = raw.trim().parse::<i64>() {
                    Ok(DbCell {
                        kind: CellKind::Int,
                        value: Some(v.to_string()),
                    })
                } else if numeric_affinity {
                    Err("超出 64 位有符号整数上限，写入 SQLite 数值列会被转成浮点并丢失精度；请将目标列改为 TEXT".to_string())
                } else {
                    Ok(DbCell {
                        kind: CellKind::Text,
                        value: Some(raw.to_string()),
                    })
                }
            }
            CellKind::Numeric => {
                if numeric_affinity && sqlite_numeric_loses_precision(raw) {
                    return Err(
                        "高精度十进制数写入 SQLite 数值列会被转成 64 位浮点并丢失精度；请将目标列改为 TEXT"
                            .to_string(),
                    );
                }
                Ok(DbCell {
                    kind: CellKind::Text,
                    value: Some(raw.to_string()),
                })
            }
            CellKind::Float => {
                let parsed: f64 = raw
                    .trim()
                    .parse()
                    .map_err(|_| "不是合法的浮点数".to_string())?;
                if parsed.is_nan() {
                    return Err("SQLite 不能保存 NaN（会被静默存成 NULL）".to_string());
                }
                Ok(DbCell {
                    kind: CellKind::Float,
                    value: Some(raw.trim().to_string()),
                })
            }
            CellKind::Bytes => typed_cell(CellKind::Bytes, Some(raw)),
            _ => Ok(DbCell {
                kind: CellKind::Text,
                value: Some(raw.to_string()),
            }),
        };
    }

    // 目标是 PostgreSQL 或 MySQL / MariaDB（强类型列）
    let dst_kind = match target_kind {
        Some(k) if k != CellKind::Null => k,
        _ => CellKind::Text,
    };

    if target_dialect == Dialect::Postgres && dst_kind != CellKind::Bytes && raw.contains('\0') {
        return Err("包含空字符（\\0），PostgreSQL 文本类列不接受它".to_string());
    }

    // 布尔 ↔ 整数显式适配（PG boolean ↔ MySQL tinyint(1) / integer）
    if source.kind == CellKind::Bool && matches!(dst_kind, CellKind::Int | CellKind::Uint) {
        let Some(b) = parse_bool(raw) else {
            return Err("不是合法的布尔值".to_string());
        };
        let digit = if b { "1" } else { "0" };
        return typed_cell(dst_kind, Some(digit));
    }

    // MySQL 与 SQL Server 数值 / 日期列不支持 PostgreSQL 的 NaN / Infinity / -Infinity
    if matches!(target_dialect, Dialect::Mysql | Dialect::Mssql) {
        let engine = if target_dialect == Dialect::Mysql {
            "MySQL"
        } else {
            "SQL Server"
        };
        let lower = raw.trim().to_ascii_lowercase();
        if dst_kind == CellKind::Float {
            let parsed: f64 = raw
                .trim()
                .parse()
                .map_err(|_| "不是合法的浮点数".to_string())?;
            if !parsed.is_finite() {
                return Err(format!("{engine} 浮点列不支持 NaN 或 Infinity"));
            }
        }
        if dst_kind == CellKind::Numeric
            && matches!(
                lower.as_str(),
                "nan" | "infinity" | "-infinity" | "+infinity"
            )
        {
            return Err(format!("{engine} DECIMAL 列不支持 NaN 或 Infinity"));
        }
        if matches!(dst_kind, CellKind::Date | CellKind::DateTime)
            && matches!(lower.as_str(), "infinity" | "-infinity")
        {
            return Err(format!("{engine} 日期时间列不支持 infinity / -infinity"));
        }
        if dst_parsed.base == "time" && has_time_only_tz(raw) {
            return Err(format!(
                "包含时区偏移，{engine} TIME 列不支持时区；请将目标列映射为文本类型"
            ));
        }
    }

    // 禁止带时区偏移的值写入不保存时区的 DATETIME / DATETIME2 / TIMESTAMP WITHOUT TIME ZONE / TIME WITHOUT TIME ZONE
    if dst_kind == CellKind::DateTime
        && matches!(
            dst_parsed.base.as_str(),
            "datetime"
                | "datetime2"
                | "smalldatetime"
                | "timestamp"
                | "timestamp without time zone"
        )
        && has_timezone_offset(raw)
    {
        return Err(
            "包含时区偏移，写入不带时区的日期时间列会丢失时区或被拒绝；请将目标列改为 TIMESTAMPTZ / DATETIMEOFFSET 或文本类型"
                .to_string(),
        );
    }
    if dst_kind == CellKind::Time
        && matches!(dst_parsed.base.as_str(), "time" | "time without time zone")
        && has_time_only_tz(raw)
    {
        return Err(
            "包含时区偏移，写入不带时区的 TIME 列会丢失时区；请将目标列改为 TIMETZ 或 VARCHAR(32)"
                .to_string(),
        );
    }

    typed_cell(dst_kind, Some(raw))
}

fn has_time_only_tz(text: &str) -> bool {
    let trimmed = text.trim();
    let body = trimmed.strip_prefix('-').unwrap_or(trimmed);
    body.ends_with(['Z', 'z']) || body.contains('+') || body.contains('-')
}

fn has_timezone_offset(text: &str) -> bool {
    let trimmed = text.trim();
    let Some(at) = trimmed.find([' ', 'T', 't']) else {
        return false;
    };
    let tail = &trimmed[at + 1..];
    tail.ends_with(['Z', 'z']) || tail.contains('+') || tail.contains('-')
}

// ---------------------------------------------------------------------------
// 单元测试（含与前端浏览器预览替身对账的钉住样例）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::{ColumnExtras, ForeignKey, TableIndex};

    fn col(name: &str, ty: &str, nullable: bool, pk: bool, pk_pos: i64) -> TableColumn {
        TableColumn {
            name: name.to_string(),
            declared_type: ty.to_string(),
            nullable,
            primary_key: pk,
            primary_key_position: pk_pos,
            default_value: None,
            generated: false,
            extras: None,
        }
    }

    fn sample_mysql_structure() -> TableStructure {
        TableStructure {
            kind: ObjectKind::Table,
            columns: vec![
                col("id", "bigint unsigned", false, true, 1),
                col("active", "tinyint(1)", false, false, 0),
                col("amount", "decimal(12,2)", false, false, 0),
                col("payload", "json", true, false, 0),
                col("raw", "longblob", true, false, 0),
                col("created_at", "datetime", false, false, 0),
                col("name", "varchar(120)", false, false, 0),
            ],
            indexes: vec![TableIndex {
                name: "idx_name".to_string(),
                unique: false,
                origin: "c".to_string(),
                columns: vec![Some("name".to_string())],
            }],
            foreign_keys: Vec::new(),
            key_columns: Some(vec!["id".to_string()]),
            editable: true,
            autoincrement: true,
        }
    }

    fn sample_pg_structure() -> TableStructure {
        TableStructure {
            kind: ObjectKind::Table,
            columns: vec![
                col("code", "text", false, true, 1),
                col("enabled", "boolean", false, false, 0),
                col("uid", "uuid", false, false, 0),
                col("updated_at", "timestamp with time zone", true, false, 0),
                col("meta", "jsonb", true, false, 0),
                col("tags", "text[]", true, false, 0),
                col("price", "numeric(10,2)", false, false, 0),
            ],
            indexes: Vec::new(),
            foreign_keys: vec![ForeignKey {
                column: "code".to_string(),
                references_table: "public.other".to_string(),
                references_column: Some("code".to_string()),
            }],
            key_columns: Some(vec!["code".to_string()]),
            editable: true,
            autoincrement: false,
        }
    }

    #[test]
    fn type_mapping_covers_cross_dialect_pairs_safely() {
        // MySQL → PostgreSQL
        assert_eq!(
            map_column_type(Dialect::Mysql, Dialect::Postgres, "bigint unsigned", true).target_type,
            "NUMERIC(20, 0)"
        );
        assert_eq!(
            map_column_type(Dialect::Mysql, Dialect::Postgres, "int unsigned", false).target_type,
            "BIGINT"
        );
        assert_eq!(
            map_column_type(Dialect::Mysql, Dialect::Postgres, "tinyint(1)", false).target_type,
            "BOOLEAN"
        );
        assert_eq!(
            map_column_type(Dialect::Mysql, Dialect::Postgres, "datetime", false).target_type,
            "TIMESTAMP"
        );
        assert_eq!(
            map_column_type(Dialect::Mysql, Dialect::Postgres, "longblob", false).target_type,
            "BYTEA"
        );
        assert_eq!(
            map_column_type(Dialect::Mysql, Dialect::Postgres, "json", false).target_type,
            "JSONB"
        );

        // PostgreSQL → MySQL（主键 TEXT → VARCHAR(255)，TIMESTAMPTZ → VARCHAR(64)）
        let pk_text = map_column_type(Dialect::Postgres, Dialect::Mysql, "text", true);
        assert_eq!(pk_text.target_type, "VARCHAR(255)");
        assert!(pk_text.lossy);
        assert_eq!(
            map_column_type(Dialect::Postgres, Dialect::Mysql, "boolean", false).target_type,
            "TINYINT(1)"
        );
        assert_eq!(
            map_column_type(Dialect::Postgres, Dialect::Mysql, "uuid", false).target_type,
            "CHAR(36)"
        );
        let tz = map_column_type(
            Dialect::Postgres,
            Dialect::Mysql,
            "timestamp with time zone",
            false,
        );
        assert_eq!(tz.target_type, "VARCHAR(64)");
        assert!(tz.lossy);
        assert_eq!(
            map_column_type(Dialect::Postgres, Dialect::Mysql, "bytea", false).target_type,
            "LONGBLOB"
        );
        assert_eq!(
            map_column_type(Dialect::Postgres, Dialect::Mysql, "bytea", true).target_type,
            "VARBINARY(255)"
        );

        // → SQLite（十进制保留 TEXT 防浮点舍入）
        assert_eq!(
            map_column_type(Dialect::Postgres, Dialect::Sqlite, "numeric(10,2)", false).target_type,
            "TEXT"
        );
        assert_eq!(
            map_column_type(Dialect::Mysql, Dialect::Sqlite, "bigint unsigned", false).target_type,
            "TEXT"
        );
        assert_eq!(
            map_column_type(Dialect::Postgres, Dialect::Sqlite, "bytea", false).target_type,
            "BLOB"
        );
        // SQLite INTEGER → PG / MySQL 64 位 BIGINT
        assert_eq!(
            map_column_type(Dialect::Sqlite, Dialect::Postgres, "INTEGER", true).target_type,
            "BIGINT"
        );
        assert_eq!(
            map_column_type(Dialect::Sqlite, Dialect::Mysql, "INTEGER", true).target_type,
            "BIGINT"
        );
    }

    #[test]
    fn build_create_plan_builds_and_reviews_clean_ddl_across_dialects() {
        let mysql_src = sample_mysql_structure();
        let pg_plan = build_create_plan(
            Dialect::Mysql,
            Dialect::Postgres,
            &mysql_src,
            Some("public"),
            "orders_copy",
            None,
        )
        .unwrap();
        assert_eq!(pg_plan.qualified_name, "public.orders_copy");
        assert!(pg_plan
            .create_sql
            .contains("CREATE TABLE \"public\".\"orders_copy\""));
        assert!(pg_plan
            .create_sql
            .contains("\"id\" NUMERIC(20, 0) NOT NULL"));
        assert!(pg_plan.create_sql.contains("\"active\" BOOLEAN NOT NULL"));
        assert!(pg_plan.create_sql.contains("PRIMARY KEY (\"id\")"));
        assert!(!pg_plan.warnings.is_empty());

        let pg_src = sample_pg_structure();
        let mysql_plan = build_create_plan(
            Dialect::Postgres,
            Dialect::Mysql,
            &pg_src,
            Some("shop"),
            "pg_copy",
            None,
        )
        .unwrap();
        assert_eq!(mysql_plan.qualified_name, "shop.pg_copy");
        assert!(mysql_plan
            .create_sql
            .contains("CREATE TABLE `shop`.`pg_copy`"));
        assert!(mysql_plan
            .create_sql
            .contains("`code` VARCHAR(255) NOT NULL"));
        assert!(mysql_plan.create_sql.contains("`updated_at` VARCHAR(64)"));
        assert!(mysql_plan.create_sql.contains("PRIMARY KEY (`code`)"));

        let sqlite_plan = build_create_plan(
            Dialect::Postgres,
            Dialect::Sqlite,
            &pg_src,
            None,
            "pg_local",
            None,
        )
        .unwrap();
        assert_eq!(sqlite_plan.qualified_name, "pg_local");
        assert!(sqlite_plan.create_sql.contains("CREATE TABLE \"pg_local\""));
        assert!(sqlite_plan.create_sql.contains("\"price\" TEXT NOT NULL"));
    }

    #[test]
    fn create_plan_blocks_type_injection_system_schemas_and_bad_requests() {
        let pg_src = sample_pg_structure();

        // 1. 禁止在类型名中夹带 DEFAULT / REFERENCES / CHECK / 注释 / 多句
        for malicious in [
            "INT DEFAULT 1",
            "INT REFERENCES public.other(id)",
            "INT CHECK (1 = 1)",
            "INT UNIQUE",
            "INT PRIMARY KEY",
            "INT); DROP TABLE users; --",
            "INT /* comment */",
            "INT /*! DEFAULT 1 */",
            "INT\nDEFAULT 1",
            "TEXT, evil INT",
        ] {
            let specs = vec![CreateColumnSpec {
                source_name: "code".to_string(),
                target_name: "code".to_string(),
                target_type: malicious.to_string(),
                nullable: false,
                primary_key: true,
                include: true,
            }];
            for dialect in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite] {
                let schema = (dialect != Dialect::Sqlite).then_some("app");
                let err = build_create_plan(
                    Dialect::Postgres,
                    dialect,
                    &pg_src,
                    schema,
                    "t_copy",
                    Some(&specs),
                )
                .unwrap_err();
                assert_eq!(
                    err.code,
                    ErrorCode::Validation,
                    "{dialect:?} 必须拦截恶意类型 {malicious:?}"
                );
            }
        }

        // 2. 系统模式 / SQLite 带模式名 / 重复目标列名 / 全不选 / 视图源
        assert!(build_create_plan(
            Dialect::Sqlite,
            Dialect::Postgres,
            &pg_src,
            Some("pg_catalog"),
            "x",
            None
        )
        .is_err());
        assert!(build_create_plan(
            Dialect::Sqlite,
            Dialect::Mysql,
            &pg_src,
            Some("mysql"),
            "x",
            None
        )
        .is_err());
        assert!(build_create_plan(
            Dialect::Postgres,
            Dialect::Sqlite,
            &pg_src,
            Some("main"),
            "x",
            None
        )
        .is_err());
        let dup_specs = vec![
            CreateColumnSpec {
                source_name: "code".to_string(),
                target_name: "dup".to_string(),
                target_type: "TEXT".to_string(),
                nullable: false,
                primary_key: false,
                include: true,
            },
            CreateColumnSpec {
                source_name: "enabled".to_string(),
                target_name: "DUP".to_string(),
                target_type: "BOOLEAN".to_string(),
                nullable: false,
                primary_key: false,
                include: true,
            },
        ];
        assert!(build_create_plan(
            Dialect::Postgres,
            Dialect::Postgres,
            &pg_src,
            Some("public"),
            "x",
            Some(&dup_specs)
        )
        .is_err());

        let mut view = pg_src.clone();
        view.kind = ObjectKind::View;
        assert!(
            build_create_plan(Dialect::Postgres, Dialect::Sqlite, &view, None, "x", None).is_err()
        );
    }

    #[test]
    fn adapt_cell_handles_cross_dialect_conversions_and_rejects_lossy_hazards() {
        // PG bool → MySQL int / SQLite int
        let pg_true = DbCell {
            kind: CellKind::Bool,
            value: Some("true".to_string()),
        };
        assert_eq!(
            adapt_cell(&pg_true, Dialect::Mysql, Some(CellKind::Int), "tinyint(1)").unwrap(),
            DbCell {
                kind: CellKind::Int,
                value: Some("1".to_string())
            }
        );
        assert_eq!(
            adapt_cell(&pg_true, Dialect::Sqlite, None, "INTEGER").unwrap(),
            DbCell {
                kind: CellKind::Int,
                value: Some("1".to_string())
            }
        );

        // MySQL tinyint(1) → PG boolean（0/1 通过，2 拒绝）
        let one = DbCell {
            kind: CellKind::Int,
            value: Some("1".to_string()),
        };
        assert_eq!(
            adapt_cell(&one, Dialect::Postgres, Some(CellKind::Bool), "boolean").unwrap(),
            DbCell {
                kind: CellKind::Bool,
                value: Some("1".to_string())
            }
        );
        let two = DbCell {
            kind: CellKind::Int,
            value: Some("2".to_string()),
        };
        assert!(adapt_cell(&two, Dialect::Postgres, Some(CellKind::Bool), "boolean").is_err());

        // SQLite 保留原生 BLOB、拦截 NaN、超大 u64 / 高精度小数写入 TEXT 允许但写入 NUMERIC 拒绝防丢精度
        let blob = DbCell {
            kind: CellKind::Bytes,
            value: Some("deadbeef".to_string()),
        };
        assert_eq!(
            adapt_cell(&blob, Dialect::Sqlite, None, "BLOB").unwrap(),
            DbCell {
                kind: CellKind::Bytes,
                value: Some("deadbeef".to_string())
            }
        );
        let nan = DbCell {
            kind: CellKind::Float,
            value: Some("NaN".to_string()),
        };
        assert!(adapt_cell(&nan, Dialect::Sqlite, None, "REAL").is_err());
        assert!(adapt_cell(&nan, Dialect::Mysql, Some(CellKind::Float), "double").is_err());

        let huge_u64 = DbCell {
            kind: CellKind::Uint,
            value: Some(u64::MAX.to_string()),
        };
        assert_eq!(
            adapt_cell(&huge_u64, Dialect::Sqlite, None, "TEXT").unwrap(),
            DbCell {
                kind: CellKind::Text,
                value: Some(u64::MAX.to_string())
            }
        );
        assert!(adapt_cell(&huge_u64, Dialect::Sqlite, None, "NUMERIC").is_err());
        let high_prec = DbCell {
            kind: CellKind::Numeric,
            value: Some("12345678901234567890.12345678".to_string()),
        };
        assert!(adapt_cell(&high_prec, Dialect::Sqlite, None, "NUMERIC").is_err());
        assert!(adapt_cell(&high_prec, Dialect::Sqlite, None, "TEXT").is_ok());

        // PG 文本拦截 \0
        let nul = DbCell {
            kind: CellKind::Text,
            value: Some("a\0b".to_string()),
        };
        assert!(adapt_cell(&nul, Dialect::Postgres, Some(CellKind::Text), "text").is_err());

        // MySQL DATETIME / PG TIMESTAMP(无时区) / MySQL TIME 拦截带时区偏移的值；MySQL DECIMAL 拦截 NaN / DATE 拦截 infinity
        let tz = DbCell {
            kind: CellKind::DateTime,
            value: Some("2026-12-19 12:00:00+08".to_string()),
        };
        assert!(adapt_cell(&tz, Dialect::Mysql, Some(CellKind::DateTime), "datetime").is_err());
        assert!(adapt_cell(
            &tz,
            Dialect::Postgres,
            Some(CellKind::DateTime),
            "timestamp without time zone"
        )
        .is_err());
        assert!(adapt_cell(
            &tz,
            Dialect::Postgres,
            Some(CellKind::DateTime),
            "timestamp with time zone"
        )
        .is_ok());
        assert_eq!(
            adapt_cell(&tz, Dialect::Mysql, Some(CellKind::Text), "varchar(64)").unwrap(),
            DbCell {
                kind: CellKind::Text,
                value: Some("2026-12-19 12:00:00+08".to_string())
            }
        );
        let timetz = DbCell {
            kind: CellKind::Time,
            value: Some("12:34:56+08".to_string()),
        };
        assert!(adapt_cell(&timetz, Dialect::Mysql, Some(CellKind::Text), "time(6)").is_err());
        let pg_nan_num = DbCell {
            kind: CellKind::Numeric,
            value: Some("NaN".to_string()),
        };
        assert!(adapt_cell(
            &pg_nan_num,
            Dialect::Mysql,
            Some(CellKind::Numeric),
            "decimal(10,2)"
        )
        .is_err());
        let pg_inf_dt = DbCell {
            kind: CellKind::DateTime,
            value: Some("infinity".to_string()),
        };
        assert!(adapt_cell(
            &pg_inf_dt,
            Dialect::Mysql,
            Some(CellKind::DateTime),
            "datetime"
        )
        .is_err());

        // 审核回归：拦截 NOTNULL / SERIAL / TABLE(...) / # 注释 / pg_temp / schema 含点 / PG BIT / MySQL BIT(64) / MySQL PK LONGTEXT
        let pg_src = sample_pg_structure();
        for bad_ty in [
            "NOTNULL",
            "SERIAL",
            "BIGSERIAL",
            "TABLE(a INT DEFAULT 1)",
            "INT # comment",
        ] {
            let specs = vec![CreateColumnSpec {
                source_name: "code".to_string(),
                target_name: "code".to_string(),
                target_type: bad_ty.to_string(),
                nullable: true,
                primary_key: false,
                include: true,
            }];
            for dialect in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite] {
                let schema = (dialect != Dialect::Sqlite).then_some("app");
                assert!(
                    build_create_plan(
                        Dialect::Postgres,
                        dialect,
                        &pg_src,
                        schema,
                        "t",
                        Some(&specs)
                    )
                    .is_err(),
                    "{dialect:?} 必须拦截 {bad_ty}"
                );
            }
        }
        assert!(build_create_plan(
            Dialect::Postgres,
            Dialect::Postgres,
            &pg_src,
            Some("pg_temp"),
            "t",
            None
        )
        .is_err());
        assert!(build_create_plan(
            Dialect::Postgres,
            Dialect::Postgres,
            &pg_src,
            Some("org.app"),
            "t",
            None
        )
        .is_err());
        assert_eq!(
            map_column_type(Dialect::Postgres, Dialect::Postgres, "bit(8)", false).target_type,
            "BIT(8)"
        );
        assert_eq!(
            map_column_type(Dialect::Postgres, Dialect::Mysql, "bit(8)", false).target_type,
            "VARCHAR(8)"
        );
        assert_eq!(
            map_column_type(Dialect::Mysql, Dialect::Postgres, "bit(64)", false).target_type,
            "NUMERIC(20, 0)"
        );
        assert_eq!(
            map_column_type(Dialect::Mysql, Dialect::Mysql, "tinyint(1) unsigned", false)
                .target_type,
            "TINYINT(1) UNSIGNED"
        );
        assert_eq!(
            map_column_type(Dialect::Mysql, Dialect::Mysql, "binary(300)", false).target_type,
            "LONGBLOB"
        );
        assert_eq!(
            map_column_type(
                Dialect::Postgres,
                Dialect::Postgres,
                "interval year to month",
                false
            )
            .target_type,
            "INTERVAL"
        );
        let bad_mysql_pk = vec![CreateColumnSpec {
            source_name: "code".to_string(),
            target_name: "code".to_string(),
            target_type: "LONGTEXT".to_string(),
            nullable: false,
            primary_key: true,
            include: true,
        }];
        assert!(build_create_plan(
            Dialect::Postgres,
            Dialect::Mysql,
            &pg_src,
            Some("shop"),
            "t",
            Some(&bad_mysql_pk)
        )
        .is_err());
    }

    #[test]
    fn suggest_existing_mappings_skips_generated_and_flags_incompatible() {
        let src = sample_pg_structure();
        let mut target_gen = col("meta", "json", true, false, 0);
        target_gen.generated = true;
        target_gen.extras = Some(ColumnExtras {
            auto_increment: false,
            on_update: false,
            default_generated: false,
            comment: false,
            collation: None,
        });
        let target = TableStructure {
            kind: ObjectKind::Table,
            columns: vec![
                col("CODE", "varchar(64)", false, true, 1),
                col("updated_at", "datetime", true, false, 0),
                target_gen,
            ],
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            key_columns: Some(vec!["CODE".to_string()]),
            editable: true,
            autoincrement: false,
        };
        let mappings = suggest_existing_mappings(&src, Dialect::Mysql, &target);
        let code_map = mappings.iter().find(|m| m.source_name == "code").unwrap();
        assert_eq!(code_map.target_name.as_deref(), Some("CODE"));
        assert!(code_map.compatible);
        let tz_map = mappings
            .iter()
            .find(|m| m.source_name == "updated_at")
            .unwrap();
        assert_eq!(tz_map.target_name.as_deref(), Some("updated_at"));
        assert!(!tz_map.compatible);
        let meta_map = mappings.iter().find(|m| m.source_name == "meta").unwrap();
        assert_eq!(meta_map.target_name, None, "目标生成列不得被自动映射");
    }

    #[test]
    fn wire_format_uses_camel_case_and_snake_case() {
        let req = CopyCreateRequest {
            source_connection_id: "c1".to_string(),
            source_table: "shop.orders".to_string(),
            target_connection_id: "c2".to_string(),
            target_schema: Some("public".to_string()),
            target_table: "orders_copy".to_string(),
            columns: Some(vec![CreateColumnSpec {
                source_name: "id".to_string(),
                target_name: "id".to_string(),
                target_type: "BIGINT".to_string(),
                nullable: false,
                primary_key: true,
                include: true,
            }]),
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["sourceConnectionId"], "c1");
        assert_eq!(json["targetSchema"], "public");
        assert_eq!(json["columns"][0]["primaryKey"], true);

        let data_req = CopyDataRequest {
            source_connection_id: "c1".to_string(),
            source_table: "shop.orders".to_string(),
            target_connection_id: "c2".to_string(),
            target_table: "public.orders_copy".to_string(),
            mapping: vec![DataColumnSpec {
                source_name: "id".to_string(),
                target_name: "id".to_string(),
            }],
            mode: LoadMode::Append,
        };
        let djson = serde_json::to_value(&data_req).unwrap();
        assert_eq!(djson["mode"], "append");
        assert_eq!(djson["mapping"][0]["sourceName"], "id");
    }

    /// 与浏览器预览替身（`src/lib/mockCopy.ts`、`scripts/check-mock-parity.mjs`）共用并逐字钉住的样例。
    #[test]
    fn parity_samples_are_shared_with_the_browser_preview() {
        // 1. MySQL → PostgreSQL 类型映射与建表 DDL
        let mysql_src = TableStructure {
            kind: ObjectKind::Table,
            columns: vec![
                col("id", "bigint unsigned", false, true, 1),
                col("is_vip", "tinyint(1)", false, false, 0),
                col("amount", "decimal(10,2)", false, false, 0),
                col("extra", "json", true, false, 0),
                col("created_at", "datetime", false, false, 0),
            ],
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            key_columns: Some(vec!["id".to_string()]),
            editable: true,
            autoincrement: true,
        };
        let pg_plan = build_create_plan(
            Dialect::Mysql,
            Dialect::Postgres,
            &mysql_src,
            Some("public"),
            "orders_pg",
            None,
        )
        .unwrap();
        assert_eq!(
            pg_plan.create_sql,
            "CREATE TABLE \"public\".\"orders_pg\" (\n  \"id\" NUMERIC(20, 0) NOT NULL,\n  \"is_vip\" BOOLEAN NOT NULL,\n  \"amount\" NUMERIC(10, 2) NOT NULL,\n  \"extra\" JSONB,\n  \"created_at\" TIMESTAMP NOT NULL,\n  PRIMARY KEY (\"id\")\n);"
        );

        // 2. PostgreSQL → MySQL 主键 TEXT 与 TIMESTAMPTZ 映射
        let pg_src = TableStructure {
            kind: ObjectKind::Table,
            columns: vec![
                col("code", "text", false, true, 1),
                col("enabled", "boolean", false, false, 0),
                col("uid", "uuid", false, false, 0),
                col("updated_at", "timestamp with time zone", true, false, 0),
                col("raw", "bytea", true, false, 0),
            ],
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            key_columns: Some(vec!["code".to_string()]),
            editable: true,
            autoincrement: false,
        };
        let my_plan = build_create_plan(
            Dialect::Postgres,
            Dialect::Mysql,
            &pg_src,
            Some("shop"),
            "items_mysql",
            None,
        )
        .unwrap();
        assert_eq!(
            my_plan.create_sql,
            "CREATE TABLE `shop`.`items_mysql` (\n  `code` VARCHAR(255) NOT NULL,\n  `enabled` TINYINT(1) NOT NULL,\n  `uid` CHAR(36) NOT NULL,\n  `updated_at` VARCHAR(64),\n  `raw` LONGBLOB,\n  PRIMARY KEY (`code`)\n);"
        );

        // 3. PostgreSQL → SQLite：十进制保 TEXT，UUID 保 TEXT，BYTEA 保 BLOB
        let sq_plan = build_create_plan(
            Dialect::Postgres,
            Dialect::Sqlite,
            &pg_src,
            None,
            "items_sqlite",
            None,
        )
        .unwrap();
        assert_eq!(
            sq_plan.create_sql,
            "CREATE TABLE \"items_sqlite\" (\n  \"code\" TEXT NOT NULL,\n  \"enabled\" INTEGER NOT NULL,\n  \"uid\" TEXT NOT NULL,\n  \"updated_at\" TEXT,\n  \"raw\" BLOB,\n  PRIMARY KEY (\"code\")\n);"
        );

        // 4. SQLite 传 schema 被拒文案
        let err = build_create_plan(
            Dialect::Postgres,
            Dialect::Sqlite,
            &pg_src,
            Some("main"),
            "items_sqlite",
            None,
        )
        .unwrap_err();
        assert_eq!(err.message, "SQLite 不支持指定模式名「main」，请留空");

        // 5. 系统模式被拒文案（含 pg_temp 别名）
        let sys_err = build_create_plan(
            Dialect::Sqlite,
            Dialect::Postgres,
            &pg_src,
            Some("pg_catalog"),
            "x",
            None,
        )
        .unwrap_err();
        assert_eq!(sys_err.message, "不能向系统模式 / 系统库「pg_catalog」建表");

        let temp_err = build_create_plan(
            Dialect::Sqlite,
            Dialect::Postgres,
            &pg_src,
            Some("pg_temp"),
            "x",
            None,
        )
        .unwrap_err();
        assert_eq!(temp_err.message, "不能向系统模式 / 系统库「pg_temp」建表");

        // 6. 模式名含点号被拒文案
        let dot_err = build_create_plan(
            Dialect::Sqlite,
            Dialect::Postgres,
            &pg_src,
            Some("org.app"),
            "x",
            None,
        )
        .unwrap_err();
        assert_eq!(dot_err.message, "目标模式 / 库名不能包含点号（.）");

        // 7. PG BIT(8) → MySQL 与 MySQL BIT(64) → PG 区分映射
        assert_eq!(
            map_column_type(Dialect::Postgres, Dialect::Mysql, "bit(8)", false).target_type,
            "VARCHAR(8)"
        );
        assert_eq!(
            map_column_type(Dialect::Mysql, Dialect::Postgres, "bit(64)", false).target_type,
            "NUMERIC(20, 0)"
        );
    }
}
