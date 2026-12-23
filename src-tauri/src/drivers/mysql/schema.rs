//! MySQL / MariaDB 的结构内省：对象列表、列 / 主键 / 索引 / 外键，以及 DDL（`SHOW CREATE`）。
//!
//! 对象名带库名（`shop.users`）。MySQL 的索引名只在表内唯一，所以对象列表里的索引名写成
//! `库.表.索引`。没有主键的表没法可靠地定位一行，当作不可编辑。

use mysql::{prelude::Queryable, Conn};

use super::{error::classify, text_column};
use crate::{
    drivers::{
        grid::{ColumnSql, RowLocator},
        session::OpError,
        CellKind, ColumnExtras, DbObject, DiagramColumn, DiagramTables, Dialect, ForeignKey,
        ObjectKind, SchemaEntry, TableColumn, TableIndex, TableStructure,
    },
    error::{AppError, ErrorCode},
};

/// 系统自带的库，不列出来。
const SYSTEM_SCHEMAS: &str = "('information_schema', 'mysql', 'performance_schema', 'sys')";

/// 列在 SQL 里怎么引用，以及怎么变成单元格。
pub(crate) struct TableColumns {
    /// 已经引用好的 `库.表`。
    pub qualified: String,
    pub sql: Vec<ColumnSql>,
    pub locator: RowLocator,
    /// 每个输出列的非空值是什么类型。
    pub kinds: Vec<CellKind>,
}

fn invalid(message: impl Into<String>) -> OpError {
    OpError::fatal(AppError::new(ErrorCode::Validation, message))
}

fn not_found(object: &DbObject) -> OpError {
    OpError::fatal(AppError::new(
        ErrorCode::NotFound,
        format!("找不到对象「{}」的定义", object.name),
    ))
}

/// 空间数据类型（读出来是 WKT 文本；写回要经过 `ST_GeomFromText`，网格暂不支持）。
pub(crate) fn is_spatial(data_type: &str) -> bool {
    matches!(
        data_type.to_ascii_lowercase().as_str(),
        "geometry"
            | "point"
            | "linestring"
            | "polygon"
            | "multipoint"
            | "multilinestring"
            | "multipolygon"
            | "geometrycollection"
    )
}

/// 把 `库.表` 拆开。名字的第一段是库，其余都是表名。
pub(crate) fn split_name(name: &str) -> Result<(&str, &str), OpError> {
    name.split_once('.')
        .ok_or_else(|| invalid(format!("请带上库名，例如 dbharbor.{name}")))
}

/// 引用好的 `库`.`表`。
pub(crate) fn quoted(name: &str) -> Result<String, OpError> {
    let (schema, table) = split_name(name)?;
    Ok(format!(
        "{}.{}",
        Dialect::Mysql.quote_ident(schema),
        Dialect::Mysql.quote_ident(table)
    ))
}

async fn rows<P>(conn: &mut Conn, sql: &str, params: P) -> Result<Vec<mysql::Row>, OpError>
where
    P: Into<mysql::Params> + Send,
{
    conn.exec(sql, params)
        .await
        .map_err(|err| classify(err, "读取结构"))
}

/// 兼容库可能把 DATA_TYPE 返回为数字或 NULL，此时从完整的列类型取基础类型名。
fn base_type<'a>(data_type: &'a str, column_type: &'a str) -> &'a str {
    let data_type = data_type.trim();
    if data_type.bytes().all(|b| b.is_ascii_digit()) {
        column_type
            .trim_start()
            .split(['(', ' '])
            .next()
            .unwrap_or_default()
    } else {
        data_type
    }
}

/// 这一列在 SELECT / ORDER BY / 筛选里的表达式，以及单元格的类型。
///
/// 取值一律让服务器转成文本：普通类型 `CAST(col AS CHAR)`，二进制 `HEX(col)`，空间数据 `ST_AsText(col)`，
/// 与 mysql 客户端看到的一致，写回时也按这套文本解析。排序尽量用列本身（整数按数值次序），
/// 但文本写法与原生次序不一致的类型（JSON、ENUM、SET、空间数据）按文本排，游标比较才对得上。
fn column_exprs(column: &RawColumn) -> (CellKind, String, String, Option<String>) {
    let ident = Dialect::Mysql.quote_ident(&column.name);
    let cast = format!("CAST({ident} AS CHAR)");
    let unsigned = column.column_type.to_ascii_lowercase().contains("unsigned");
    // MariaDB 里 JSON 只是带 json_valid 检查的 LONGTEXT，DATA_TYPE 给的就是 longtext：按文本处理，与服务器自己的说法一致
    let data_type = base_type(&column.data_type, &column.column_type).to_ascii_lowercase();
    let (kind, select, order, text): (CellKind, String, String, Option<String>) = match data_type
        .as_str()
    {
        "binary" | "varbinary" | "blob" | "tinyblob" | "mediumblob" | "longblob" => {
            let hex = format!("HEX({ident})");
            (CellKind::Bytes, hex.clone(), ident.clone(), Some(hex))
        }
        // BIT 按整数取：CAST 成 CHAR 得到的是原始字节，不是数字
        "bit" => {
            let digits = format!("CAST({ident} AS UNSIGNED)");
            (CellKind::Uint, digits.clone(), ident.clone(), Some(digits))
        }
        "json" => (CellKind::Json, cast.clone(), cast.clone(), None),
        "enum" | "set" => (CellKind::Text, cast.clone(), cast.clone(), None),
        _ if is_spatial(&data_type) => {
            let wkt = format!("ST_AsText({ident})");
            (CellKind::Text, wkt.clone(), wkt.clone(), Some(wkt))
        }
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" => {
            let kind = if unsigned {
                CellKind::Uint
            } else {
                CellKind::Int
            };
            (kind, cast.clone(), ident.clone(), Some(cast))
        }
        "year" => (CellKind::Int, cast.clone(), ident.clone(), Some(cast)),
        "decimal" | "numeric" => (CellKind::Numeric, cast.clone(), ident.clone(), Some(cast)),
        "float" | "double" => (CellKind::Float, cast.clone(), ident.clone(), Some(cast)),
        "date" => (CellKind::Date, cast.clone(), ident.clone(), Some(cast)),
        // TIME 可以是负数，也可以超过 24 小时（838:59:59），按文本处理
        "time" => (CellKind::Text, cast.clone(), ident.clone(), Some(cast)),
        "datetime" | "timestamp" => (CellKind::DateTime, cast.clone(), ident.clone(), Some(cast)),
        _ => (CellKind::Text, ident.clone(), ident.clone(), None),
    };
    (kind, select, order, text)
}

struct RawColumn {
    name: String,
    default_value: Option<String>,
    nullable: bool,
    data_type: String,
    column_type: String,
    extra: String,
    comment: String,
    /// 列自己的排序规则；非文本的列是 `None`。
    collation: Option<String>,
}

struct RawIndex {
    name: String,
    unique: bool,
    columns: Vec<Option<String>>,
    ordered: bool,
}

impl RawIndex {
    // 目录按 SEQ_IN_INDEX 返回。不能拿异常序号当数组长度或下标，也不能用残缺的主键定位写入。
    fn push(&mut self, position: Option<&str>, column: Option<String>) {
        let position = position.and_then(|p| p.trim().parse::<usize>().ok());
        self.ordered &= position == Some(self.columns.len() + 1);
        self.columns.push(column.filter(|c| !c.is_empty()));
    }

    fn key_columns(&self) -> Option<Vec<String>> {
        if !self.unique || !self.ordered || self.columns.is_empty() {
            return None;
        }
        let mut seen = std::collections::HashSet::new();
        self.columns
            .iter()
            .map(|c| {
                c.as_ref()
                    .filter(|name| seen.insert(name.as_str()))
                    .cloned()
            })
            .collect()
    }
}

fn nullable(value: Option<&str>) -> bool {
    value.is_some_and(|s| {
        matches!(s.trim(), "1")
            || s.trim().eq_ignore_ascii_case("yes")
            || s.trim().eq_ignore_ascii_case("true")
    })
}

// MySQL 5.6 和 AnalyticDB 的 COLUMNS 没有 GENERATION_EXPRESSION。
// 网格只关心列是否由服务器生成，直接读 EXTRA 即可。
const COLUMN_SQL: &str =
    "SELECT COLUMN_NAME, COLUMN_DEFAULT, IS_NULLABLE, DATA_TYPE, COLUMN_TYPE, \
         EXTRA, COLUMN_COMMENT, COLLATION_NAME \
     FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
     ORDER BY ORDINAL_POSITION";

const INDEX_SQL: &str = "SELECT INDEX_NAME, NON_UNIQUE, SEQ_IN_INDEX, COLUMN_NAME \
     FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
     ORDER BY INDEX_NAME, SEQ_IN_INDEX";

const FOREIGN_KEY_SQL: &str = "SELECT COLUMN_NAME, REFERENCED_TABLE_SCHEMA, \
         REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME \
     FROM information_schema.KEY_COLUMN_USAGE \
     WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND REFERENCED_TABLE_NAME IS NOT NULL \
     ORDER BY CONSTRAINT_NAME, ORDINAL_POSITION";

pub(crate) async fn diagram_tables(
    conn: &mut Conn,
    names: &[String],
) -> Result<DiagramTables, OpError> {
    let mut tables = DiagramTables::new();
    let Some(first) = names.first() else {
        return Ok(tables);
    };
    let (schema, _) = split_name(first)?;
    // IN 中只有占位符，限定库名和表名可避免对整个 information_schema 做扫描。
    let mut params = vec![mysql::Value::from(schema)];
    for name in names {
        params.push(mysql::Value::from(split_name(name)?.1));
    }
    let slots = vec!["?"; names.len()].join(",");
    let columns = format!(
        "SELECT TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_KEY
         FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ? AND TABLE_NAME IN ({slots})
         ORDER BY TABLE_NAME, ORDINAL_POSITION"
    );
    for row in rows(conn, &columns, params.clone()).await? {
        let name = text_column(&row, 0)?.unwrap_or_default();
        tables
            .entry(format!("{schema}.{name}"))
            .or_default()
            .columns
            .push(DiagramColumn {
                name: text_column(&row, 1)?.unwrap_or_default(),
                declared_type: text_column(&row, 2)?.unwrap_or_default(),
                nullable: nullable(text_column(&row, 3)?.as_deref()),
                primary_key: text_column(&row, 4)?.as_deref() == Some("PRI"),
            });
    }
    let keys = format!(
        "SELECT TABLE_NAME, COLUMN_NAME, REFERENCED_TABLE_SCHEMA, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME
         FROM information_schema.KEY_COLUMN_USAGE
         WHERE TABLE_SCHEMA = ? AND TABLE_NAME IN ({slots}) AND REFERENCED_TABLE_NAME IS NOT NULL
         ORDER BY TABLE_NAME, CONSTRAINT_NAME, ORDINAL_POSITION"
    );
    for row in rows(conn, &keys, params).await? {
        let name = text_column(&row, 0)?.unwrap_or_default();
        if let Some(table) = tables.get_mut(&format!("{schema}.{name}")) {
            table.foreign_keys.push(ForeignKey {
                column: text_column(&row, 1)?.unwrap_or_default(),
                references_table: format!(
                    "{}.{}",
                    text_column(&row, 2)?.unwrap_or_default(),
                    text_column(&row, 3)?.unwrap_or_default()
                ),
                references_column: text_column(&row, 4)?,
            });
        }
    }
    Ok(tables)
}

pub(crate) async fn list_objects(conn: &mut Conn) -> Result<Vec<DbObject>, OpError> {
    let mut objects = Vec::new();

    let tables = rows(
        conn,
        &format!(
            "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA NOT IN {SYSTEM_SCHEMAS} AND TABLE_TYPE IN ('BASE TABLE', 'VIEW') \
             ORDER BY TABLE_SCHEMA, TABLE_NAME"
        ),
        (),
    )
    .await?;
    for row in &tables {
        let schema = text_column(row, 0)?.unwrap_or_default();
        let name = text_column(row, 1)?.unwrap_or_default();
        let kind = match text_column(row, 2)?.as_deref() {
            Some("VIEW") => ObjectKind::View,
            _ => ObjectKind::Table,
        };
        objects.push(DbObject {
            kind,
            name: format!("{schema}.{name}"),
            table: None,
            signature: None,
        });
    }

    // 系统表（mysql.user 这类）上也有索引，只列用户表上的
    let indexes = rows(
        conn,
        &format!(
            "SELECT s.TABLE_SCHEMA, s.TABLE_NAME, s.INDEX_NAME FROM information_schema.STATISTICS s \
             WHERE s.TABLE_SCHEMA NOT IN {SYSTEM_SCHEMAS} AND s.INDEX_NAME <> 'PRIMARY' \
               AND EXISTS (SELECT 1 FROM information_schema.TABLES t \
                           WHERE t.TABLE_SCHEMA = s.TABLE_SCHEMA AND t.TABLE_NAME = s.TABLE_NAME \
                             AND t.TABLE_TYPE = 'BASE TABLE') \
             GROUP BY s.TABLE_SCHEMA, s.TABLE_NAME, s.INDEX_NAME \
             ORDER BY s.TABLE_SCHEMA, s.TABLE_NAME, s.INDEX_NAME"
        ),
        (),
    )
    .await?;
    for row in &indexes {
        let schema = text_column(row, 0)?.unwrap_or_default();
        let table = text_column(row, 1)?.unwrap_or_default();
        let index = text_column(row, 2)?.unwrap_or_default();
        objects.push(DbObject {
            kind: ObjectKind::Index,
            name: format!("{schema}.{table}.{index}"),
            table: Some(format!("{schema}.{table}")),
            signature: None,
        });
    }

    let triggers = rows(
        conn,
        &format!(
            "SELECT TRIGGER_SCHEMA, TRIGGER_NAME, EVENT_OBJECT_TABLE FROM information_schema.TRIGGERS \
             WHERE TRIGGER_SCHEMA NOT IN {SYSTEM_SCHEMAS} \
             ORDER BY TRIGGER_SCHEMA, EVENT_OBJECT_TABLE, TRIGGER_NAME"
        ),
        (),
    )
    .await?;
    for row in &triggers {
        let schema = text_column(row, 0)?.unwrap_or_default();
        let trigger = text_column(row, 1)?.unwrap_or_default();
        let table = text_column(row, 2)?.unwrap_or_default();
        objects.push(DbObject {
            kind: ObjectKind::Trigger,
            name: format!("{schema}.{trigger}"),
            table: Some(format!("{schema}.{table}")),
            signature: None,
        });
    }

    let routines = rows(
        conn,
        &format!(
            "SELECT ROUTINE_SCHEMA, ROUTINE_NAME, ROUTINE_TYPE FROM information_schema.ROUTINES \
             WHERE ROUTINE_SCHEMA NOT IN {SYSTEM_SCHEMAS} \
               AND ROUTINE_TYPE IN ('FUNCTION', 'PROCEDURE') \
             ORDER BY ROUTINE_SCHEMA, ROUTINE_TYPE, ROUTINE_NAME"
        ),
        (),
    )
    .await?;
    for row in &routines {
        let schema = text_column(row, 0)?.unwrap_or_default();
        let name = text_column(row, 1)?.unwrap_or_default();
        let kind = match text_column(row, 2)?.as_deref() {
            Some("PROCEDURE") => ObjectKind::Procedure,
            _ => ObjectKind::Function,
        };
        objects.push(DbObject {
            kind,
            name: format!("{schema}.{name}"),
            table: None,
            signature: None,
        });
    }
    Ok(objects)
}

/// 全部表与视图的列名，补全用。与 `list_objects` 列出的是同一批表和视图。
pub(crate) async fn completion_schema(conn: &mut Conn) -> Result<Vec<SchemaEntry>, OpError> {
    let found = rows(
        conn,
        &format!(
            "SELECT t.TABLE_SCHEMA, t.TABLE_NAME, t.TABLE_TYPE, c.COLUMN_NAME \
             FROM information_schema.TABLES t \
             LEFT JOIN information_schema.COLUMNS c \
               ON c.TABLE_SCHEMA = t.TABLE_SCHEMA AND c.TABLE_NAME = t.TABLE_NAME \
             WHERE t.TABLE_SCHEMA NOT IN {SYSTEM_SCHEMAS} AND t.TABLE_TYPE IN ('BASE TABLE', 'VIEW') \
             ORDER BY t.TABLE_SCHEMA, t.TABLE_NAME, c.ORDINAL_POSITION"
        ),
        (),
    )
    .await?;
    let mut entries: Vec<SchemaEntry> = Vec::new();
    for row in &found {
        let schema = text_column(row, 0)?.unwrap_or_default();
        let name = format!("{schema}.{}", text_column(row, 1)?.unwrap_or_default());
        match entries.last_mut() {
            // 结果按表排好了：同一张表的列连在一起
            Some(entry) if entry.name == name => {}
            _ => entries.push(SchemaEntry {
                kind: match text_column(row, 2)?.as_deref() {
                    Some("VIEW") => ObjectKind::View,
                    _ => ObjectKind::Table,
                },
                name,
                columns: Vec::new(),
            }),
        }
        if let Some(column) = text_column(row, 3)? {
            entries
                .last_mut()
                .expect("上面刚推进去一张表")
                .columns
                .push(column);
        }
    }
    Ok(entries)
}

/// 当前库名：不带库名的表名默认在它下面（补全按它找表）。没有选中库时是 `None`。
pub(crate) async fn default_schema(conn: &mut Conn) -> Result<Option<String>, OpError> {
    let found = rows(conn, "SELECT DATABASE()", ()).await?;
    match found.first() {
        Some(row) => Ok(text_column(row, 0)?.filter(|name| !name.is_empty())),
        None => Ok(None),
    }
}

/// 读出一张表（或视图）的结构，顺带算好网格里各列的引用方式。
pub(crate) async fn table_columns(
    conn: &mut Conn,
    table: &str,
) -> Result<(TableStructure, TableColumns), OpError> {
    let (schema, name) = split_name(table)?;
    let missing = || {
        OpError::fatal(AppError::new(
            ErrorCode::NotFound,
            format!("数据库里没有叫「{table}」的表或视图"),
        ))
    };
    let kind_row = rows(
        conn,
        "SELECT TABLE_TYPE, TABLE_COLLATION FROM information_schema.TABLES \
         WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?",
        (schema.to_string(), name.to_string()),
    )
    .await?;
    let kind = match kind_row.first() {
        Some(row) if text_column(row, 0)?.as_deref() == Some("VIEW") => ObjectKind::View,
        Some(_) => ObjectKind::Table,
        None => return Err(missing()),
    };
    // 表自己的排序规则：列的排序规则与它不同，说明列带着自己的（重写列的定义时不写回去就会丢）
    let table_collation = kind_row
        .first()
        .map(|row| text_column(row, 1))
        .transpose()?
        .flatten()
        .filter(|collation| !collation.is_empty());

    let params = (schema.to_string(), name.to_string());
    let column_rows = rows(conn, COLUMN_SQL, params.clone()).await?;
    if column_rows.is_empty() {
        return Err(missing());
    }
    let raw: Vec<RawColumn> = column_rows
        .iter()
        .map(|row| {
            Ok(RawColumn {
                name: text_column(row, 0)?.unwrap_or_default(),
                // MariaDB 把"默认值是 NULL"写成字符串 NULL；MySQL 给的是真正的 NULL
                default_value: text_column(row, 1)?.filter(|default| default != "NULL"),
                // AnalyticDB 也可能用 1 / 0 表示可空性。
                nullable: nullable(text_column(row, 2)?.as_deref()),
                data_type: text_column(row, 3)?.unwrap_or_default(),
                column_type: text_column(row, 4)?.unwrap_or_default(),
                extra: text_column(row, 5)?.unwrap_or_default(),
                comment: text_column(row, 6)?.unwrap_or_default(),
                collation: text_column(row, 7)?,
            })
        })
        .collect::<Result<_, OpError>>()?;

    // 索引：一行是"索引的一列"，按名字归并；次序就是列在索引里的次序
    let mut indexes: Vec<RawIndex> = Vec::new();
    for row in &rows(conn, INDEX_SQL, params.clone()).await? {
        let index_name = text_column(row, 0)?.unwrap_or_default();
        let unique = text_column(row, 1)?.as_deref() == Some("0");
        let position = text_column(row, 2)?;
        let column = text_column(row, 3)?;
        let index = match indexes
            .iter_mut()
            .position(|index| index.name == index_name)
        {
            Some(found) => &mut indexes[found],
            None => {
                indexes.push(RawIndex {
                    name: index_name,
                    unique,
                    columns: Vec::new(),
                    ordered: true,
                });
                indexes.last_mut().expect("刚放进去的索引")
            }
        };
        index.unique &= unique;
        index.push(position.as_deref(), column);
    }

    let primary_key = indexes
        .iter()
        .find(|index| index.name == "PRIMARY")
        .and_then(RawIndex::key_columns)
        .filter(|keys| {
            keys.iter()
                .all(|key| raw.iter().any(|col| &col.name == key))
        })
        .unwrap_or_default();

    let foreign_keys: Vec<ForeignKey> = rows(conn, FOREIGN_KEY_SQL, params.clone())
        .await?
        .iter()
        .map(|row| {
            let referenced_schema = text_column(row, 1)?.unwrap_or_default();
            let referenced_table = text_column(row, 2)?.unwrap_or_default();
            Ok(ForeignKey {
                column: text_column(row, 0)?.unwrap_or_default(),
                references_table: format!("{referenced_schema}.{referenced_table}"),
                references_column: text_column(row, 3)?,
            })
        })
        .collect::<Result<_, OpError>>()?;

    let is_table = kind == ObjectKind::Table;
    let key_columns = (!primary_key.is_empty()).then(|| primary_key.clone());
    let structure = TableStructure {
        kind,
        columns: raw
            .iter()
            .map(|column| {
                let mut meta = TableColumn {
                    name: column.name.clone(),
                    declared_type: column.column_type.clone(),
                    nullable: column.nullable,
                    primary_key: false,
                    primary_key_position: 0,
                    default_value: column.default_value.clone(),
                    generated: is_generated(&column.extra),
                    extras: column_extras(column, table_collation.as_deref()),
                };
                if let Some(position) = primary_key.iter().position(|key| *key == column.name) {
                    meta.primary_key = true;
                    meta.primary_key_position = position as i64 + 1;
                }
                meta
            })
            .collect(),
        indexes: indexes
            .iter()
            .filter(|_| is_table)
            .map(|index| TableIndex {
                name: index.name.clone(),
                unique: index.unique,
                origin: if index.name == "PRIMARY" {
                    "pk".to_string()
                } else if index.unique {
                    "u".to_string()
                } else {
                    "c".to_string()
                },
                columns: index.columns.clone(),
            })
            .collect(),
        foreign_keys,
        key_columns: key_columns.clone(),
        editable: key_columns.is_some(),
        autoincrement: raw
            .iter()
            .any(|column| column.extra.to_ascii_lowercase().contains("auto_increment")),
    };

    let mut sql = Vec::with_capacity(raw.len());
    let mut kinds = Vec::with_capacity(raw.len());
    for column in &raw {
        let (kind, select, order, text) = column_exprs(column);
        sql.push(ColumnSql {
            select,
            order,
            text,
        });
        kinds.push(kind);
    }
    let locator = match key_columns.as_deref() {
        Some(keys) => {
            let indexes = keys
                .iter()
                .map(|key| {
                    raw.iter()
                        .position(|column| &column.name == key)
                        .ok_or_else(|| invalid(format!("主键列「{key}」不在列清单里")))
                })
                .collect::<Result<Vec<_>, _>>()?;
            RowLocator::Key { columns: indexes }
        }
        None => RowLocator::None,
    };
    Ok((
        structure,
        TableColumns {
            qualified: quoted(table)?,
            sql,
            locator,
            kinds,
        },
    ))
}

/// 一列在类型、可空、默认值之外还带着什么（见 [`ColumnExtras`]）。`EXTRA` 的写法随版本不同：
/// MySQL 8 把 `CURRENT_TIMESTAMP` 的默认值记成 `DEFAULT_GENERATED`，5.7 和 MariaDB 不记；`ON UPDATE` 两家都写。
/// 列的排序规则与表的不同，就是列自己带着的。
fn column_extras(column: &RawColumn, table_collation: Option<&str>) -> Option<ColumnExtras> {
    let extra = column.extra.to_ascii_lowercase();
    Some(ColumnExtras {
        auto_increment: extra.contains("auto_increment"),
        on_update: extra.contains("on update"),
        default_generated: extra.contains("default_generated"),
        comment: !column.comment.is_empty(),
        collation: column
            .collation
            .clone()
            .filter(|collation| Some(collation.as_str()) != table_collation),
    })
}

/// VIRTUAL GENERATED 和 STORED GENERATED 是生成列；DEFAULT_GENERATED 只描述默认值。
fn is_generated(extra: &str) -> bool {
    extra
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .any(|word| word.eq_ignore_ascii_case("GENERATED"))
}

pub(crate) async fn load_structure(
    conn: &mut Conn,
    table: &str,
) -> Result<TableStructure, OpError> {
    Ok(table_columns(conn, table).await?.0)
}

/// `SHOW CREATE …` 的结果：对象不存在算"找不到"，别的错误（例如权限不够）原样给出。
async fn show_create(
    conn: &mut Conn,
    kind: &str,
    name: &str,
    object: &DbObject,
    column: usize,
) -> Result<String, OpError> {
    let row: Option<mysql::Row> = conn
        .query_first(format!("SHOW CREATE {kind} {}", quoted(name)?))
        .await
        .map_err(|err| {
            let op = classify(err, "读取对象定义");
            let missing = op
                .error
                .details
                .as_ref()
                .and_then(|details| details.get("mysql"))
                .and_then(|mysql| mysql.get("code"))
                .and_then(serde_json::Value::as_u64)
                .is_some_and(|code| matches!(code, 1146 | 1051 | 1305 | 1360));
            if missing {
                not_found(object)
            } else {
                op
            }
        })?;
    let row = row.ok_or_else(|| not_found(object))?;
    // 函数 / 存储过程存在但当前账号没有查看定义的权限时，MySQL 会返回一行、定义列为 NULL
    text_column(&row, column)?.ok_or_else(|| {
        OpError::fatal(AppError::new(
            ErrorCode::Database,
            format!(
                "无法读取对象「{}」的定义（当前账号可能缺少查看定义的权限）",
                object.name
            ),
        ))
    })
}

/// 对象的定义。MySQL 保存建表原文，`SHOW CREATE` 原样给出。
pub(crate) async fn object_ddl(conn: &mut Conn, object: &DbObject) -> Result<String, OpError> {
    match object.kind {
        // 表与视图都是第 2 列（第 1 列是名字）
        ObjectKind::Table | ObjectKind::View => {
            show_create(conn, "TABLE", &object.name, object, 1).await
        }
        // MySQL 与 MariaDB 都是第 3 列是触发器 / 函数 / 存储过程的原始语句（前面是名字和 sql_mode）
        ObjectKind::Trigger => show_create(conn, "TRIGGER", &object.name, object, 2).await,
        ObjectKind::Function => show_create(conn, "FUNCTION", &object.name, object, 2).await,
        ObjectKind::Procedure => show_create(conn, "PROCEDURE", &object.name, object, 2).await,
        ObjectKind::Index => {
            // 索引没有单独的"定义"，它写在所属表的建表语句里
            let table = object.table.as_deref().ok_or_else(|| not_found(object))?;
            let ddl = show_create(conn, "TABLE", table, object, 1).await?;
            let index = object
                .name
                .strip_prefix(&format!("{table}."))
                .unwrap_or(&object.name);
            Ok(format!(
                "-- 索引 {index} 的定义在它所属表的建表语句里。\n{ddl}"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broken_index_metadata_never_becomes_a_partial_write_key() {
        let new = || RawIndex {
            name: "PRIMARY".into(),
            unique: true,
            columns: Vec::new(),
            ordered: true,
        };
        for position in [
            None,
            Some("0"),
            Some("1"),
            Some("3"),
            Some("18446744073709551615"),
            Some("x"),
        ] {
            let mut index = new();
            index.push(Some("1"), Some("a".into()));
            index.push(position, Some("b".into()));
            assert_eq!(index.key_columns(), None);
            assert_eq!(index.columns.len(), 2);
        }
        let mut duplicate = new();
        duplicate.push(Some("1"), Some("a".into()));
        duplicate.push(Some("2"), Some("a".into()));
        assert_eq!(duplicate.key_columns(), None);
        let mut index = new();
        index.push(Some("1"), Some("a".into()));
        assert_eq!(index.key_columns(), Some(vec!["a".into()]));
        index.push(Some("2"), None);
        assert_eq!(index.columns[1], None);
        assert_eq!(index.key_columns(), None);
    }

    #[test]
    fn column_query_works_without_generation_expression() {
        // 用内存表模拟 MySQL 5.6 / AnalyticDB 的列清单，执行驱动实际使用的查询。
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "ATTACH ':memory:' AS information_schema;
             CREATE TABLE information_schema.COLUMNS (
                 TABLE_SCHEMA, TABLE_NAME, ORDINAL_POSITION, COLUMN_NAME, COLUMN_DEFAULT,
                 IS_NULLABLE, DATA_TYPE, COLUMN_TYPE, EXTRA, COLUMN_COMMENT, COLLATION_NAME
             );
             INSERT INTO information_schema.COLUMNS VALUES
                 ('shop', 'items', 1, 'title', NULL, 1, 'varchar', 'varchar(32)', '', '名称', 'utf8_bin');",
        )
        .unwrap();
        let row: (String, String, String) = db
            .query_row(COLUMN_SQL, ["shop", "items"], |row| {
                Ok((row.get(0)?, row.get(6)?, row.get(7)?))
            })
            .unwrap();
        assert_eq!(row, ("title".into(), "名称".into(), "utf8_bin".into()));
    }

    #[test]
    fn numeric_or_missing_type_codes_use_the_column_declaration() {
        assert_eq!(base_type(" 8 ", "  bigint unsigned"), "bigint");
        assert!(nullable(Some(" yes ")) && nullable(Some("true")) && !nullable(Some("NO")));
        assert_eq!(base_type("8", "bigint unsigned"), "bigint");
        assert_eq!(base_type("", "decimal(12,4)"), "decimal");
        assert_eq!(base_type("longtext", "json"), "longtext");
    }

    #[test]
    fn generated_columns_are_distinct_from_generated_defaults() {
        for extra in [
            "VIRTUAL GENERATED",
            "stored generated",
            "STORED GENERATED, INVISIBLE",
        ] {
            assert!(is_generated(extra), "{extra}");
        }
        for extra in [
            "",
            "auto_increment",
            "DEFAULT_GENERATED",
            "DEFAULT_GENERATED on update CURRENT_TIMESTAMP",
        ] {
            assert!(!is_generated(extra), "{extra}");
        }
    }
}
