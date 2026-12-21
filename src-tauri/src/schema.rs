//! Schema 对比：两张表的结构差在哪里，以及把目标表改得和源表一样的语句。
//!
//! 只读。两边的结构都来自现有的内省（`table_structure`），这里不连数据库、不执行任何 SQL。
//! 生成的语句交给安全闸门去评估（与 SQL 编辑器里执行的语句同一条路），在确认卡片上逐句给人看过、由人确认。
//!
//! 拼不全的定义不拼。有的改法要把整列的定义重写一遍，而内省里只有类型、可空、默认值这三样
//! （默认值的原文、ON UPDATE、注释、自己的排序规则、外键的级联规则这些没有），照着拼会把没看到的东西弄丢。
//! 这些差异照样列出来，只是不生成语句，写明原因，让人自己在 SQL 编辑器里写。
//! MySQL / MariaDB 改列的类型、可空是例外：只带着类型、可空（和自增）的列可以放心重写（见 `mysql_can_rewrite`），
//! 内省把这一列另外带着什么记了下来（`TableColumn::extras`、默认值），带着的就照旧不拼。
//! 生成了的语句也只是"照源表的样子写出来"：写出来就一定被数据库拒绝的不生成（写明原因）；
//! 要看目标表上已有的数据才知的（比如加一个 NOT NULL 的列）由数据库说了算，任何一句被拒绝，闸门整体回滚。

use serde::{Deserialize, Serialize};

use crate::{
    drivers::{
        ColumnExtras, DbDriver, DbObject, Dialect, ForeignKey, ObjectKind, TableColumn, TableIndex,
        TableStructure,
    },
    error::{AppError, ErrorCode},
};

/// 对比的一边：哪条连接上的哪张表（对象树里的名字）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffSide {
    pub connection_id: String,
    pub table: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    /// 源表有、目标表没有：要加上。
    Add,
    /// 目标表有、源表没有：要去掉。
    Remove,
    /// 两边都有、定义不一样：要改。
    Modify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DiffObject {
    Column,
    Index,
    ForeignKey,
}

/// 这一处差异生成了什么样的语句。复核（`alter::reviewed`）拿它核对解析出来的形状：
/// 语句做的必须正是这一处差异说的事——多一个子句、换一个列名都不行。拼进语句的类型名、默认值可能是用户填的，
/// 写法刁钻时会多出别的东西来（类型名写成 `int DEFAULT 7`、`int, DROP COLUMN x`）。不发给前端。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Expected {
    /// 没有自己的语句（做不了，或者改动包含在前面的某一句里）。带着语句就是错的。
    #[default]
    Nothing,
    /// 没有自己的语句：它的改动包含在前面的某一句里（MySQL 上类型和可空一起改）。
    Covered,
    AddColumn {
        nullable: bool,
        default: bool,
    },
    DropColumn,
    AlterColumnType,
    AlterColumnNotNull,
    AlterColumnNullable,
    AlterColumnDefault,
    AlterColumnNoDefault,
    /// MySQL / MariaDB 重写整列的定义。
    ModifyColumn {
        auto_increment: bool,
    },
    /// SQL Server `ALTER TABLE … ALTER COLUMN <col> <type> NULL|NOT NULL`。
    MssqlAlterColumn,
    DropConstraint,
    /// MySQL / MariaDB 的写法：`ALTER TABLE … DROP INDEX`。
    DropIndexOnTable,
    /// SQL Server 的写法：`DROP INDEX <idx> ON <table>`。
    DropIndexWithTable,
    /// `DROP INDEX`。
    DropIndex,
    CreateIndex {
        unique: bool,
        columns: usize,
    },
    AddForeignKey,
}

/// 一处差异。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaChange {
    pub kind: ChangeKind,
    pub object: DiffObject,
    /// 列名、索引名，或者外键所在的列名。
    pub name: String,
    /// 源表上的样子。
    pub source: String,
    /// 目标表上的样子；目标表上没有这一样东西时是空串。
    pub target: String,
    /// 为了让目标表和源表一致要执行的语句。生成不了时是 `None`，原因见 `note`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statement: Option<String>,
    /// 生成不了语句的原因；或者生成得了、但有要注意的地方。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// 这条语句应该长什么样（见 [`Expected`]）。
    #[serde(skip)]
    pub(crate) expected: Expected,
}

/// 拼好一处差异的语句之后记下它应该长什么样。
fn expecting(mut one: SchemaChange, expected: Expected) -> SchemaChange {
    one.expected = expected;
    one
}

/// 两张表的差异。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaDiff {
    /// 目标表的方言，语句按它生成：`sqlite`、`mysql`、`postgres`。
    pub dialect: String,
    pub changes: Vec<SchemaChange>,
    /// 按执行的先后排好的语句：先删后加，删列之前先删依赖它的索引，最后才是外键。
    pub script: Vec<String>,
    /// 两边不是同一种数据库时的提醒：类型的写法没有翻译。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// `db.table`、`schema.table` 这样带点的名字逐段引用。
pub(crate) fn quote_qualified(dialect: Dialect, name: &str) -> String {
    name.split('.')
        .map(|part| dialect.quote_ident(part))
        .collect::<Vec<_>>()
        .join(".")
}

/// `schema.index`、`db.index` 这样带着前缀的名字，只取最后一段（PostgreSQL、MySQL 内省出来的索引名带前缀）。
pub(crate) fn short_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

fn squash(text: &str) -> String {
    text.trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn default_of(column: &TableColumn) -> Option<&str> {
    column
        .default_value
        .as_deref()
        .map(str::trim)
        .filter(|default| !default.is_empty())
}

/// 一列给人看的样子。
pub(crate) fn column_text(column: &TableColumn) -> String {
    let mut parts = vec![if column.declared_type.is_empty() {
        "（没有写类型）".to_string()
    } else {
        column.declared_type.clone()
    }];
    if column.primary_key {
        parts.push("主键".to_string());
    }
    if !column.nullable {
        parts.push("NOT NULL".to_string());
    }
    if let Some(default) = default_of(column) {
        parts.push(format!("DEFAULT {default}"));
    }
    if column.generated {
        parts.push("生成列".to_string());
    }
    parts.join("，")
}

fn index_text(index: &TableIndex) -> String {
    let columns = index
        .columns
        .iter()
        .map(|column| column.clone().unwrap_or_else(|| "〈表达式〉".to_string()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{} ({columns})",
        if index.unique { "UNIQUE" } else { "INDEX" }
    )
}

pub(crate) fn foreign_key_text(foreign_key: &ForeignKey) -> String {
    match &foreign_key.references_column {
        Some(column) => format!(
            "{} → {}({column})",
            foreign_key.column, foreign_key.references_table
        ),
        None => format!(
            "{} → {}（对方的主键）",
            foreign_key.column, foreign_key.references_table
        ),
    }
}

/// 要不要参与对比的索引：手动建的（`c`）和来自 UNIQUE 约束的（`u`）。主键自己的索引（`pk`）是主键的一部分，不算。
pub(crate) fn comparable(index: &TableIndex) -> bool {
    matches!(index.origin.as_str(), "c" | "u")
}

fn index_signature(index: &TableIndex) -> (bool, &[Option<String>]) {
    (index.unique, &index.columns)
}

fn foreign_key_signature(foreign_key: &ForeignKey) -> (&str, &str, Option<&str>) {
    (
        foreign_key.column.as_str(),
        foreign_key.references_table.as_str(),
        foreign_key.references_column.as_deref(),
    )
}

pub(crate) fn change(
    kind: ChangeKind,
    object: DiffObject,
    name: &str,
    source: String,
    target: String,
    statement: Option<String>,
    note: Option<String>,
) -> SchemaChange {
    SchemaChange {
        kind,
        object,
        name: name.to_string(),
        source,
        target,
        statement,
        note,
        expected: Expected::Nothing,
    }
}

/// 加一列。
pub(crate) fn add_column(dialect: Dialect, table: &str, column: &TableColumn) -> SchemaChange {
    let mut out = change(
        ChangeKind::Add,
        DiffObject::Column,
        &column.name,
        column_text(column),
        String::new(),
        None,
        None,
    );
    // SQLite 给已有的表加列有几条硬规定，违了不管表里有没有数据都会被拒绝：NOT NULL 的列必须带一个非 NULL 的默认值；
    // 默认值不能是 CURRENT_TIME 这类，也不能是括号里的表达式
    let fallback = default_of(column);
    let sqlite_default_is_null = dialect == Dialect::Sqlite
        && fallback.is_none_or(|default| default.eq_ignore_ascii_case("NULL"));
    let sqlite_default_forbidden = dialect == Dialect::Sqlite
        && fallback.is_some_and(|default| {
            default.starts_with('(')
                || ["CURRENT_TIME", "CURRENT_DATE", "CURRENT_TIMESTAMP"]
                    .iter()
                    .any(|word| default.eq_ignore_ascii_case(word))
        });
    if column.generated {
        out.note = Some("生成列的表达式内省里没有，拼不出来".to_string());
    } else if column.declared_type.trim().is_empty() && dialect != Dialect::Sqlite {
        out.note = Some("这一列没有写类型，别的数据库加不了没有类型的列".to_string());
    } else if !column.nullable && sqlite_default_is_null {
        out.note = Some(
            "SQLite 加 NOT NULL 的列必须同时给一个非 NULL 的默认值；请在 SQL 编辑器里自己写"
                .to_string(),
        );
    } else if sqlite_default_forbidden {
        out.note = Some(
            "SQLite 加列时默认值不能是 CURRENT_TIME 这类，也不能是括号里的表达式；请在 SQL 编辑器里自己写"
                .to_string(),
        );
    } else if dialect == Dialect::Sqlite && !sqlite_type_is_plain(column.declared_type.trim()) {
        out.note = Some(
            "这一列的类型名不是常见的写法（不是一串名字加一对括号里的数字），照着拼会拼出别的东西；请在 SQL 编辑器里自己写"
                .to_string(),
        );
    } else {
        let mut sql = if dialect == Dialect::Mssql {
            format!(
                "ALTER TABLE {table} ADD {}",
                dialect.quote_ident(&column.name)
            )
        } else {
            format!(
                "ALTER TABLE {table} ADD COLUMN {}",
                dialect.quote_ident(&column.name)
            )
        };
        if !column.declared_type.trim().is_empty() {
            sql.push(' ');
            sql.push_str(column.declared_type.trim());
        }
        if !column.nullable {
            sql.push_str(" NOT NULL");
        }
        if let Some(default) = fallback {
            sql.push_str(" DEFAULT ");
            sql.push_str(default);
        }
        out.statement = Some(sql);
        out.expected = Expected::AddColumn {
            nullable: column.nullable,
            default: fallback.is_some(),
        };
        if column.primary_key {
            out.note = Some(
                "这里只加列，主键约束加不上去；要让它当主键，请在 SQL 编辑器里自己写".to_string(),
            );
        }
    }
    out
}

/// SQLite 的类型名是一串名字，可以带一对括号里的数字（`VARCHAR(10)`、`decimal(10, 2)`、`timestamp with time zone`）。
/// SQLite 的列类型是自由文本，别的样子（带引号、逗号、分号）不往语句里拼：拼进去可能多出一个子句来。
fn sqlite_type_is_plain(text: &str) -> bool {
    if text.is_empty() {
        // SQLite 允许不写类型
        return true;
    }
    let (names, arguments) = match text.find('(') {
        None => (text, None),
        Some(open) => match text[open + 1..].strip_suffix(')') {
            Some(numbers) => (text[..open].trim(), Some(numbers)),
            None => return false,
        },
    };
    !names.is_empty()
        && names.split_whitespace().all(is_identifier)
        && arguments.is_none_or(|numbers| {
            !numbers.is_empty()
                && numbers.chars().all(|character| {
                    character.is_ascii_digit() || matches!(character, ',' | ' ' | '-')
                })
        })
}

fn is_identifier(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_alphabetic() || character == '_')
        && text
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
}

/// 删一列。
pub(crate) fn drop_column(dialect: Dialect, table: &str, column: &TableColumn) -> SchemaChange {
    let mut out = change(
        ChangeKind::Remove,
        DiffObject::Column,
        &column.name,
        String::new(),
        column_text(column),
        Some(format!(
            "ALTER TABLE {table} DROP COLUMN {}",
            dialect.quote_ident(&column.name)
        )),
        None,
    );
    out.expected = Expected::DropColumn;
    if column.primary_key {
        out.note = Some("删的是主键里的列，数据库多半会拒绝".to_string());
    }
    out
}

/// MySQL / MariaDB 上这一列的定义能不能重写（`MODIFY COLUMN` 会把整列的定义换掉）：
/// 只带着类型、可空（和自增）的才行。带默认值的不行——内省出来的默认值原文照着写回去不一定是同一个值
/// （字符串默认值读回来不带引号），不写回去又会被 `MODIFY COLUMN` 去掉（夹具上实测）；
/// 带 `ON UPDATE`、注释、自己的排序规则的一样写不全。
fn mysql_can_rewrite(column: &TableColumn) -> bool {
    default_of(column).is_none() && column.extras.as_ref().is_none_or(ColumnExtras::is_plain)
}

/// MySQL / MariaDB 上重写一列的定义：新的类型、要不要可空，自增照旧带着。
/// 只对 [`mysql_can_rewrite`] 认可的列调用（那些列除了这三样没有别的可丢）。
fn mysql_modify(
    dialect: Dialect,
    table: &str,
    column: &TableColumn,
    declared_type: &str,
    nullable: bool,
) -> String {
    let auto_increment = column
        .extras
        .as_ref()
        .is_some_and(|extras| extras.auto_increment);
    format!(
        "ALTER TABLE {table} MODIFY COLUMN {} {declared_type} {}{}",
        dialect.quote_ident(&column.name),
        if nullable { "NULL" } else { "NOT NULL" },
        if auto_increment {
            " AUTO_INCREMENT"
        } else {
            ""
        }
    )
}

/// 默认值的新写法从哪来：用户在改表的对话框里照 SQL 填的（原样拼进语句），
/// 还是从另一张表的内省结果里拿的（MySQL 内省出来的字符串默认值不带引号，要按列的类型补回去）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NewDefault<'a> {
    Typed(&'a str),
    Introspected(&'a str),
}

impl<'a> NewDefault<'a> {
    pub(crate) fn text(self) -> &'a str {
        match self {
            NewDefault::Typed(text) | NewDefault::Introspected(text) => text,
        }
    }
}

/// MySQL / MariaDB 内省出来的默认值原文，写成能拼进 `DEFAULT` 后面的样子。字符串类的类型读回来不带引号
/// （`DEFAULT 'new'` 读成 `new`），补回去；其余类型（数字、时间、`CURRENT_TIMESTAMP`、`0x01`）原文就是写法。
/// 文本里带反斜杠的不拼：它在字面量里是不是转义符取决于服务器的 `sql_mode`，照着拼可能变成别的值。
fn mysql_default_literal(declared_type: &str, text: &str) -> Result<String, &'static str> {
    // `COLUMN_TYPE` 的第一个词就是类型名（`varchar(20)`、`enum('a','b')`、`int unsigned`）
    let data_type = declared_type
        .split(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let textual = matches!(
        data_type.as_str(),
        "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" | "enum" | "set"
    );
    if !textual {
        return Ok(text.to_string());
    }
    if text.contains('\\') {
        return Err("默认值里带着反斜杠：它在字面量里是不是转义符取决于服务器的设置，照内省结果拼可能变成别的值");
    }
    Ok(format!("'{}'", text.replace('\'', "''")))
}

/// SQL Server 改列类型 / 可空性：`ALTER TABLE <table> ALTER COLUMN <col> <type> NULL|NOT NULL`。
fn mssql_alter_column(table: &str, name: &str, declared_type: &str, nullable: bool) -> String {
    format!(
        "ALTER TABLE {table} ALTER COLUMN {} {declared_type} {}",
        Dialect::Mssql.quote_ident(name),
        if nullable { "NULL" } else { "NOT NULL" }
    )
}

/// 改一列的默认值：`current` 是这一列现在的样子，`desired` 是新的默认值（`None` 是去掉）。
pub(crate) fn default_change(
    dialect: Dialect,
    table: &str,
    current: &TableColumn,
    desired: Option<NewDefault<'_>>,
) -> SchemaChange {
    let column = dialect.quote_ident(&current.name);
    let mut statement = None;
    let mut trouble = None;
    match desired {
        None => {
            if !matches!(dialect, Dialect::Sqlite | Dialect::Mssql) {
                statement = Some(format!(
                    "ALTER TABLE {table} ALTER COLUMN {column} DROP DEFAULT"
                ));
            }
        }
        Some(source) => {
            if !matches!(dialect, Dialect::Sqlite | Dialect::Mssql) {
                match (dialect, source) {
                    (Dialect::Mysql, NewDefault::Introspected(text)) => {
                        match mysql_default_literal(&current.declared_type, text) {
                            Ok(literal) => {
                                // 表达式默认值（括号里的）要 MySQL 8.0.13、MariaDB 10.2 起才支持；
                                // 更老的版本会报错，由闸门整体回滚
                                statement = Some(format!(
                                    "ALTER TABLE {table} ALTER COLUMN {column} SET DEFAULT {literal}"
                                ));
                            }
                            Err(reason) => trouble = Some(reason.to_string()),
                        }
                    }
                    (_, source) => {
                        statement = Some(format!(
                            "ALTER TABLE {table} ALTER COLUMN {column} SET DEFAULT {}",
                            source.text()
                        ));
                    }
                }
            }
        }
    }
    let note = if dialect == Dialect::Sqlite {
        Some("SQLite 不能直接改列的默认值（要重建表）；请在 SQL 编辑器里自己写".to_string())
    } else if dialect == Dialect::Mssql {
        Some(
            "SQL Server 的默认值是独立命名的 DEFAULT 约束，内省里没有约束名，无法直接生成修改或删除语句；请在 SQL 编辑器里用 ALTER TABLE … ADD DEFAULT / DROP CONSTRAINT 编写"
                .to_string(),
        )
    } else {
        trouble
    };
    let expected = match (&statement, desired) {
        (Some(_), Some(_)) => Expected::AlterColumnDefault,
        (Some(_), None) => Expected::AlterColumnNoDefault,
        (None, _) => Expected::Nothing,
    };
    expecting(
        change(
            ChangeKind::Modify,
            DiffObject::Column,
            &current.name,
            column_text(&TableColumn {
                default_value: desired.map(|source| source.text().to_string()),
                ..current.clone()
            }),
            column_text(current),
            statement,
            note,
        ),
        expected,
    )
}

/// 主键里的列要改成可空：数据库不会收，只列出来。
const PRIMARY_NOTE: &str = "主键里的列只能 NOT NULL，这一处不改";

/// 两边都有、定义不一样的一列：类型、可空、默认值各看各的，一样对不上算一处。
/// `source` 是想要的样子，`target` 是这一列现在的样子（MySQL / MariaDB 重写定义时要看它带着什么）。
pub(crate) fn modify_column(
    dialect: Dialect,
    table: &str,
    source: &TableColumn,
    target: &TableColumn,
) -> Vec<SchemaChange> {
    let mut out = Vec::new();
    let same_type = squash(&source.declared_type) == squash(&target.declared_type);
    let source_default = default_of(source);
    let target_default = default_of(target);
    let same_default = source_default == target_default;
    let whole =
        "要把整列的定义重写一遍，而内省里只有类型、可空、默认值（默认值的原文、ON UPDATE、注释、\
                 自己的排序规则这些写不全），照着拼会弄丢东西；请在 SQL 编辑器里自己写";
    let auto_increment = target
        .extras
        .as_ref()
        .is_some_and(|extras| extras.auto_increment);
    // 主键里的列只能 NOT NULL（三种数据库都这样）：要它可空的那一处只列出来，不拼一句注定被拒绝的语句
    let primary = target.primary_key;
    // 这一句改类型之后这一列可不可空：MySQL / MariaDB 重写定义时把可空一起写了（自增列、主键只能 NOT NULL）
    let nullable_after_type = source.nullable && !auto_increment && !primary;
    if !same_type {
        let statement = match dialect {
            Dialect::Postgres if !source.declared_type.trim().is_empty() => Some(format!(
                "ALTER TABLE {table} ALTER COLUMN {} TYPE {}",
                dialect.quote_ident(&target.name),
                source.declared_type.trim()
            )),
            Dialect::Mysql if mysql_can_rewrite(target) => Some(mysql_modify(
                dialect,
                table,
                target,
                source.declared_type.trim(),
                nullable_after_type,
            )),
            Dialect::Mssql if !source.declared_type.trim().is_empty() => Some(mssql_alter_column(
                table,
                &target.name,
                source.declared_type.trim(),
                nullable_after_type,
            )),
            _ => None,
        };
        let note = match dialect {
            Dialect::Postgres => Some(
                "这里只改类型：列里现有的数据转不成新类型时数据库会拒绝（整批回滚），需要显式转换（USING）的请在 SQL 编辑器里自己写；字符集和排序规则内省里没有，不会带过去"
                    .to_string(),
            ),
            Dialect::Sqlite => {
                Some("SQLite 不能直接改列的类型（要重建表）；请在 SQL 编辑器里自己写".to_string())
            }
            Dialect::Mysql if statement.is_some() => Some(format!(
                "这里把整列的定义重写了一遍（类型{}）：这一列除了类型、可空{}什么都没带，别的东西不会丢",
                if nullable_after_type == target.nullable {
                    ""
                } else if nullable_after_type {
                    "，改成允许为空"
                } else {
                    "，改成不许为空"
                },
                if auto_increment { "和自增" } else { "" }
            )),
            Dialect::Mysql => Some(whole.to_string()),
            Dialect::Mssql => Some(
                "SQL Server 的 ALTER COLUMN 会同时写入列类型与可空性；若该列上存在索引、外键或冲突的默认约束，数据库会拒绝并整体回滚"
                    .to_string(),
            ),
        };
        out.push(expecting(
            change(
                ChangeKind::Modify,
                DiffObject::Column,
                &target.name,
                column_text(source),
                column_text(target),
                statement.clone(),
                note,
            ),
            match (&statement, dialect) {
                (Some(_), Dialect::Mssql) => Expected::MssqlAlterColumn,
                (Some(sql), _) if sql.contains("MODIFY COLUMN") => {
                    Expected::ModifyColumn { auto_increment }
                }
                (Some(_), _) => Expected::AlterColumnType,
                (None, _) => Expected::Nothing,
            },
        ));
    }
    if source.nullable != target.nullable {
        // MySQL / SQL Server 上类型一起变时，上面那一句已经带着新的可空：这里只列出来，不再拼一句
        let covered = !same_type
            && !auto_increment
            && !primary
            && ((dialect == Dialect::Mysql && mysql_can_rewrite(target))
                || (dialect == Dialect::Mssql && !source.declared_type.trim().is_empty()));
        let statement = if covered || primary {
            None
        } else {
            match (dialect, source.nullable) {
                (Dialect::Postgres, false) => Some(format!(
                    "ALTER TABLE {table} ALTER COLUMN {} SET NOT NULL",
                    dialect.quote_ident(&target.name)
                )),
                (Dialect::Postgres, true) => Some(format!(
                    "ALTER TABLE {table} ALTER COLUMN {} DROP NOT NULL",
                    dialect.quote_ident(&target.name)
                )),
                (Dialect::Mysql, _) if !auto_increment && mysql_can_rewrite(target) => {
                    Some(mysql_modify(
                        dialect,
                        table,
                        target,
                        target.declared_type.trim(),
                        source.nullable,
                    ))
                }
                (Dialect::Mssql, _)
                    if !auto_increment && !target.declared_type.trim().is_empty() =>
                {
                    Some(mssql_alter_column(
                        table,
                        &target.name,
                        target.declared_type.trim(),
                        source.nullable,
                    ))
                }
                _ => None,
            }
        };
        let note = if dialect == Dialect::Postgres {
            primary.then(|| PRIMARY_NOTE.to_string())
        } else if dialect == Dialect::Sqlite {
            Some("SQLite 不能直接改列的可空（要重建表）；请在 SQL 编辑器里自己写".to_string())
        } else if covered {
            Some("可空跟着上面那一句改类型的语句一起改了".to_string())
        } else if auto_increment {
            Some("自增列只能 NOT NULL，这一处不改".to_string())
        } else if primary {
            Some(PRIMARY_NOTE.to_string())
        } else if dialect == Dialect::Mssql {
            Some(
                "SQL Server 修改可空性需使用 ALTER COLUMN 重复原列类型；若该列上有索引或外键依赖，数据库会拒绝并整体回滚"
                    .to_string(),
            )
        } else if statement.is_some() {
            Some("这里把整列的定义重写了一遍（类型照旧，只改可空）：这一列除了类型、可空什么都没带，别的东西不会丢".to_string())
        } else {
            Some(whole.to_string())
        };
        let expected = if covered {
            Expected::Covered
        } else {
            match (&statement, dialect) {
                (Some(_), Dialect::Mssql) => Expected::MssqlAlterColumn,
                (Some(sql), _) if sql.contains("MODIFY COLUMN") => Expected::ModifyColumn {
                    auto_increment: false,
                },
                (Some(sql), _) if sql.contains("SET NOT NULL") => Expected::AlterColumnNotNull,
                (Some(_), _) => Expected::AlterColumnNullable,
                (None, _) => Expected::Nothing,
            }
        };
        out.push(expecting(
            change(
                ChangeKind::Modify,
                DiffObject::Column,
                &target.name,
                column_text(source),
                column_text(target),
                statement,
                note,
            ),
            expected,
        ));
    }
    if !same_default {
        out.push(default_change(
            dialect,
            table,
            target,
            source_default.map(NewDefault::Introspected),
        ));
    }
    out
}

/// 建一个索引。`taken` 是目标这边已经被占着的索引名（按方言划范围，见 `compare`）；重名时按表和列另起一个。
pub(crate) fn create_index(
    dialect: Dialect,
    table: &str,
    short_table: &str,
    index: &TableIndex,
    taken: &[String],
) -> SchemaChange {
    let mut out = change(
        ChangeKind::Add,
        DiffObject::Index,
        &index.name,
        index_text(index),
        String::new(),
        None,
        None,
    );
    if index.columns.iter().any(Option::is_none) {
        out.note = Some("表达式索引的表达式内省里没有，拼不出来".to_string());
        return out;
    }
    let columns = index
        .columns
        .iter()
        .filter_map(|column| column.as_deref().map(|name| dialect.quote_ident(name)))
        .collect::<Vec<_>>()
        .join(", ");
    // 新索引的名字不能与已有的重复：SQLite 里索引名整个库唯一，PostgreSQL 里一个模式里唯一，MySQL / MariaDB 里一张表里唯一。
    // 源表的索引名可能带着源模式的前缀，这里只要最后一段
    let wanted = short_name(&index.name).to_string();
    let mut notes = Vec::new();
    let base = if taken.contains(&wanted) {
        notes.push(format!(
            "源表上的索引名「{wanted}」在目标这边已经被占用，这里换了一个名字"
        ));
        let plain = index
            .columns
            .iter()
            .filter_map(|column| column.as_deref())
            .collect::<Vec<_>>()
            .join("_");
        format!("{short_table}_{plain}_idx")
    } else {
        wanted.clone()
    };
    let mut name = base.clone();
    let mut serial = 1;
    while taken.contains(&name) {
        serial += 1;
        if serial >= 10_000 {
            // 另起的名字带着序号一路撞下去：不再编了，写明原因，让人自己起一个
            notes.push(format!(
                "索引名「{wanted}」已经被占用，按表和列另起的名字（{base}…）也都被占着；请自己在 SQL 编辑器里起一个名字"
            ));
            out.name = wanted;
            out.note = Some(notes.join("；"));
            return out;
        }
        name = format!("{base}{serial}");
    }
    out.name = name.clone();
    out.statement = Some(format!(
        "CREATE {}INDEX {} ON {table} ({columns})",
        if index.unique { "UNIQUE " } else { "" },
        dialect.quote_ident(&name)
    ));
    out.expected = Expected::CreateIndex {
        unique: index.unique,
        columns: index.columns.len(),
    };
    // PostgreSQL 里源表的 UNIQUE 约束过来之后是一个唯一索引：一样保证不重复，但别的表不能拿外键引用它
    if index.origin == "u" && dialect == Dialect::Postgres {
        notes.push(
            "源表上它来自 UNIQUE 约束，这里建的是唯一索引：一样保证不重复，但别的表不能拿外键引用它；需要约束的请在 SQL 编辑器里自己写"
                .to_string(),
        );
    }
    out.note = (!notes.is_empty()).then(|| notes.join("；"));
    out
}

/// 删一个索引。来自 UNIQUE 约束的索引（`u`）在 PostgreSQL 里是约束，要用 `DROP CONSTRAINT`；
/// SQLite 根本删不掉（要重建表）。
pub(crate) fn drop_index(dialect: Dialect, table: &str, index: &TableIndex) -> SchemaChange {
    let constraint = index.origin == "u";
    // 约束名属于表，不带模式；索引名在 PostgreSQL 里要带上模式才找得到
    let (statement, note) = match (dialect, constraint) {
        (Dialect::Sqlite, true) => (
            None,
            Some(
                "来自 UNIQUE 约束的索引，SQLite 不能直接删（要重建表）；请在 SQL 编辑器里自己写"
                    .to_string(),
            ),
        ),
        (Dialect::Postgres, true) => (
            Some(format!(
                "ALTER TABLE {table} DROP CONSTRAINT {}",
                dialect.quote_ident(short_name(&index.name))
            )),
            None,
        ),
        (Dialect::Postgres, false) => (
            Some(format!(
                "DROP INDEX {}",
                quote_qualified(dialect, &index.name)
            )),
            None,
        ),
        (Dialect::Mysql, _) => (
            Some(format!(
                "ALTER TABLE {table} DROP INDEX {}",
                dialect.quote_ident(short_name(&index.name))
            )),
            None,
        ),
        (Dialect::Sqlite, false) => (
            Some(format!(
                "DROP INDEX {}",
                dialect.quote_ident(short_name(&index.name))
            )),
            None,
        ),
        (Dialect::Mssql, true) => (
            Some(format!(
                "ALTER TABLE {table} DROP CONSTRAINT {}",
                dialect.quote_ident(short_name(&index.name))
            )),
            None,
        ),
        (Dialect::Mssql, false) => (
            Some(format!(
                "DROP INDEX {} ON {table}",
                dialect.quote_ident(short_name(&index.name))
            )),
            None,
        ),
    };
    let expected = match (&statement, dialect) {
        (None, _) => Expected::Nothing,
        (Some(_), Dialect::Postgres | Dialect::Mssql) if constraint => Expected::DropConstraint,
        (Some(_), Dialect::Mysql) => Expected::DropIndexOnTable,
        (Some(_), Dialect::Mssql) => Expected::DropIndexWithTable,
        (Some(_), _) => Expected::DropIndex,
    };
    expecting(
        change(
            ChangeKind::Remove,
            DiffObject::Index,
            short_name(&index.name),
            String::new(),
            index_text(index),
            statement,
            note,
        ),
        expected,
    )
}

/// 加一个外键。
pub(crate) fn add_foreign_key(
    dialect: Dialect,
    table: &str,
    short_table: &str,
    foreign_key: &ForeignKey,
) -> SchemaChange {
    let mut out = change(
        ChangeKind::Add,
        DiffObject::ForeignKey,
        &foreign_key.column,
        foreign_key_text(foreign_key),
        String::new(),
        None,
        None,
    );
    if dialect == Dialect::Sqlite {
        out.note =
            Some("SQLite 不能给已有的表加外键（要重建表）；请在 SQL 编辑器里自己写".to_string());
        return out;
    }
    let referenced = match &foreign_key.references_column {
        Some(column) => format!(
            "{} ({})",
            quote_qualified(dialect, &foreign_key.references_table),
            dialect.quote_ident(column)
        ),
        // 没写出列名就是对方的主键：数据库自己认
        None => quote_qualified(dialect, &foreign_key.references_table),
    };
    out.expected = Expected::AddForeignKey;
    out.statement = Some(format!(
        "ALTER TABLE {table} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {referenced}",
        dialect.quote_ident(&format!("{short_table}_{}_fkey", foreign_key.column)),
        dialect.quote_ident(&foreign_key.column),
    ));
    out.note = Some(
        "外键的 ON DELETE / ON UPDATE 规则内省里没有，这里是默认的（不级联）；源表上有级联的话请在 SQL 编辑器里自己写"
            .to_string(),
    );
    out
}

/// 对比两张表的结构，给出差异和让目标表变得和源表一样的语句。
///
/// `table` 是目标表带引号的限定名，`short_table` 是它不带库、模式的名字（给新索引、新约束起名用），
/// `same_engine` 说明两边是不是同一种数据库（不是的话类型的写法没有翻译）。
/// `taken` 是目标这边已经被占用的索引名，范围按方言来（见 `compare`）：新索引的名字不能与它们重复。
pub fn diff_structures(
    dialect: Dialect,
    source: &TableStructure,
    target: &TableStructure,
    table: &str,
    short_table: &str,
    same_engine: bool,
    taken: &[String],
) -> SchemaDiff {
    // 先删后加，最后才是外键；语句的先后以这个次序为准
    let mut indexes_removed: Vec<SchemaChange> = Vec::new();
    let mut indexes_added: Vec<SchemaChange> = Vec::new();
    let mut columns_removed: Vec<SchemaChange> = Vec::new();
    let mut columns_added: Vec<SchemaChange> = Vec::new();
    let mut columns_modified: Vec<SchemaChange> = Vec::new();
    let mut foreign_keys_added: Vec<SchemaChange> = Vec::new();
    let mut foreign_keys_removed: Vec<SchemaChange> = Vec::new();

    let mut taken: Vec<String> = taken.to_vec();
    for index in &target.indexes {
        let name = short_name(&index.name).to_string();
        if !taken.contains(&name) {
            taken.push(name);
        }
    }
    for index in target.indexes.iter().filter(|index| comparable(index)) {
        if !source
            .indexes
            .iter()
            .filter(|index| comparable(index))
            .any(|other| index_signature(other) == index_signature(index))
        {
            indexes_removed.push(drop_index(dialect, table, index));
        }
    }
    for index in source.indexes.iter().filter(|index| comparable(index)) {
        if !target
            .indexes
            .iter()
            .filter(|index| comparable(index))
            .any(|other| index_signature(other) == index_signature(index))
        {
            indexes_added.push(create_index(dialect, table, short_table, index, &taken));
        }
    }

    for column in &target.columns {
        if !source.columns.iter().any(|other| other.name == column.name) {
            columns_removed.push(drop_column(dialect, table, column));
        }
    }
    for column in &source.columns {
        match target
            .columns
            .iter()
            .find(|other| other.name == column.name)
        {
            None => columns_added.push(add_column(dialect, table, column)),
            Some(other) => columns_modified.extend(modify_column(dialect, table, column, other)),
        }
    }

    for foreign_key in &source.foreign_keys {
        if !target
            .foreign_keys
            .iter()
            .any(|other| foreign_key_signature(other) == foreign_key_signature(foreign_key))
        {
            foreign_keys_added.push(add_foreign_key(dialect, table, short_table, foreign_key));
        }
    }
    for foreign_key in &target.foreign_keys {
        if !source
            .foreign_keys
            .iter()
            .any(|other| foreign_key_signature(other) == foreign_key_signature(foreign_key))
        {
            foreign_keys_removed.push(change(
                ChangeKind::Remove,
                DiffObject::ForeignKey,
                &foreign_key.column,
                String::new(),
                foreign_key_text(foreign_key),
                None,
                Some("内省里没有外键约束的名字，删不了；请在 SQL 编辑器里自己写".to_string()),
            ));
        }
    }

    // 执行的先后：先删依赖（索引），再删列，然后才加列、改列，列都齐了再建索引，最后才是外键
    let script = indexes_removed
        .iter()
        .chain(&columns_removed)
        .chain(&columns_added)
        .chain(&columns_modified)
        .chain(&indexes_added)
        .chain(&foreign_keys_added)
        .filter_map(|change| change.statement.clone())
        .collect();
    // 给人看的次序：按对象分组，先是列
    let mut changes = Vec::new();
    changes.extend(columns_added);
    changes.extend(columns_modified);
    changes.extend(columns_removed);
    changes.extend(indexes_added);
    changes.extend(indexes_removed);
    changes.extend(foreign_keys_added);
    changes.extend(foreign_keys_removed);
    SchemaDiff {
        dialect: match dialect {
            Dialect::Sqlite => "sqlite",
            Dialect::Mysql => "mysql",
            Dialect::Postgres => "postgres",
            Dialect::Mssql => "mssql",
        }
        .to_string(),
        changes,
        script,
        note: (!same_engine).then(|| {
            "两边不是同一种数据库：类型和默认值的写法没有翻译，语句里照源表的写法原样给出。请逐句核对".to_string()
        }),
    }
}

/// 新索引要避开的名字：对象树里列出的索引，按方言划范围——SQLite 里索引名整个库唯一，全都要避开；
/// PostgreSQL 里一个模式里唯一，只避开目标表所在模式的（目标表没写模式名时不知道是哪个模式，都避开）；
/// MySQL / MariaDB 里一张表里唯一，目标表自己的索引在 `diff_structures` 里另算，这里没有要避开的。
///
/// PostgreSQL 的对象树不列 UNIQUE 约束背后的索引：仍然撞名时数据库会拒绝，闸门整批回滚。
pub(crate) fn names_to_avoid(
    dialect: Dialect,
    target_table: &str,
    objects: &[DbObject],
) -> Vec<String> {
    let scope = target_table
        .rsplit_once('.')
        .map(|(schema, _)| format!("{schema}."));
    objects
        .iter()
        .filter(|object| object.kind == ObjectKind::Index)
        .filter(|object| match dialect {
            Dialect::Mysql | Dialect::Mssql => false,
            Dialect::Postgres => scope
                .as_ref()
                .is_none_or(|prefix| object.name.starts_with(prefix)),
            Dialect::Sqlite => true,
        })
        .map(|object| short_name(&object.name).to_string())
        .collect()
}

/// 对比两张表（只读）。两边的结构都取自现有的内省；两张表可以在同一条连接上，也可以在不同的连接上。
pub async fn compare(
    source: &dyn DbDriver,
    source_table: &str,
    target: &dyn DbDriver,
    target_table: &str,
) -> Result<SchemaDiff, AppError> {
    let source_structure = source.table_structure(source_table).await?;
    let target_structure = target.table_structure(target_table).await?;
    for (name, structure) in [
        (source_table, &source_structure),
        (target_table, &target_structure),
    ] {
        if structure.kind != ObjectKind::Table {
            return Err(AppError::new(
                ErrorCode::Validation,
                format!("「{name}」不是表：视图没有可以迁移的结构"),
            ));
        }
    }
    let table = target.image_table(target_table).await?.qualified;
    let short_table = target_table
        .rsplit('.')
        .next()
        .unwrap_or(target_table)
        .to_string();
    let objects = target.list_objects().await?;
    let taken = names_to_avoid(target.dialect(), target_table, &objects);
    let diff = diff_structures(
        target.dialect(),
        &source_structure,
        &target_structure,
        &table,
        &short_table,
        source.dialect() == target.dialect(),
        &taken,
    );
    soften(target.dialect(), &table, diff)
}

/// 拼出来的每一句同样复核（与可视化改表共用拼语句的函数，那一句该长什么样两边一致）。对不上的多半是源表上
/// 这一处的类型或默认值写法少见（比如数组字面量）：对比不该因为一处拼不出语句就整次报错——这一处不生成语句、
/// 写明原因，别处的照常。`table` 是目标表带引号的限定名。
pub(crate) fn soften(
    dialect: Dialect,
    table: &str,
    mut diff: SchemaDiff,
) -> Result<SchemaDiff, AppError> {
    let unreviewed = crate::alter::unreviewed(dialect, table, &diff.changes)?;
    if unreviewed.is_empty() {
        return Ok(diff);
    }
    for at in unreviewed {
        let change = &mut diff.changes[at];
        change.statement = None;
        change.note = Some(
            "这一处的类型或默认值写法少见，拼出来的语句核对不了，不生成；请在 SQL 编辑器里自己写"
                .to_string(),
        );
    }
    // 按执行的先后排好的脚本里去掉这几句
    diff.script.retain(|statement| {
        diff.changes
            .iter()
            .any(|change| change.statement.as_deref() == Some(statement.as_str()))
    });
    Ok(diff)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(
        name: &str,
        declared_type: &str,
        nullable: bool,
        default: Option<&str>,
    ) -> TableColumn {
        TableColumn {
            name: name.to_string(),
            declared_type: declared_type.to_string(),
            nullable,
            primary_key: false,
            primary_key_position: 0,
            default_value: default.map(str::to_string),
            generated: false,
            extras: None,
        }
    }

    fn index(name: &str, unique: bool, origin: &str, columns: &[Option<&str>]) -> TableIndex {
        TableIndex {
            name: name.to_string(),
            unique,
            origin: origin.to_string(),
            columns: columns
                .iter()
                .map(|column| column.map(str::to_string))
                .collect(),
        }
    }

    fn structure(columns: Vec<TableColumn>, indexes: Vec<TableIndex>) -> TableStructure {
        TableStructure {
            kind: crate::drivers::ObjectKind::Table,
            columns,
            indexes,
            foreign_keys: Vec::new(),
            key_columns: None,
            editable: true,
            autoincrement: false,
        }
    }

    fn foreign_key(column: &str, table: &str, referenced: Option<&str>) -> ForeignKey {
        ForeignKey {
            column: column.to_string(),
            references_table: table.to_string(),
            references_column: referenced.map(str::to_string),
        }
    }

    /// 源表上一处的默认值写法少见（数组字面量）：拼出来的语句复核不了。对比不因此整次报错——
    /// 这一处不生成语句、写明原因，脚本里去掉这一句，别处的照常。
    #[test]
    fn a_change_whose_statement_cannot_be_reviewed_is_listed_without_one() {
        let source = structure(
            vec![
                column("tags", "text[]", true, Some("ARRAY['a','b']")),
                column("extra", "int", true, None),
            ],
            Vec::new(),
        );
        let target = structure(vec![column("tags", "text[]", true, None)], Vec::new());
        let diff = diff_structures(
            Dialect::Postgres,
            &source,
            &target,
            "\"public\".\"t\"",
            "t",
            true,
            &[],
        );
        assert_eq!(diff.script.len(), 2, "{diff:?}");
        let softened = soften(Dialect::Postgres, "\"public\".\"t\"", diff).unwrap();
        assert_eq!(
            softened.script,
            vec!["ALTER TABLE \"public\".\"t\" ADD COLUMN \"extra\" int"]
        );
        let tags = softened
            .changes
            .iter()
            .find(|change| change.name == "tags")
            .unwrap();
        assert!(tags.statement.is_none(), "{softened:?}");
        assert!(
            tags.note.as_deref().unwrap_or("").contains("核对不了"),
            "{softened:?}"
        );
        // 常见的写法照样过：同一张表，默认值换成字面量就都拼得出来
        let source = structure(
            vec![
                column("tags", "text[]", true, Some("'{a,b}'::text[]")),
                column("extra", "int", true, None),
            ],
            Vec::new(),
        );
        let diff = diff_structures(
            Dialect::Postgres,
            &source,
            &target,
            "\"public\".\"t\"",
            "t",
            true,
            &[],
        );
        let softened = soften(Dialect::Postgres, "\"public\".\"t\"", diff).unwrap();
        assert_eq!(softened.script.len(), 2, "{softened:?}");
    }

    /// 每一处差异的语句（没有的是空串），按给人看的次序。
    fn statements(diff: &SchemaDiff) -> Vec<&str> {
        diff.changes
            .iter()
            .map(|change| change.statement.as_deref().unwrap_or(""))
            .collect()
    }

    #[test]
    fn postgres_changes_each_attribute_on_its_own_and_the_script_runs_in_a_safe_order() {
        let mut source = structure(
            vec![
                column("id", "integer", false, None),
                column(
                    "name",
                    "character varying(100)",
                    false,
                    Some("''::character varying"),
                ),
                column("email", "text", true, None),
            ],
            vec![index("by_email", true, "u", &[Some("email")])],
        );
        source.foreign_keys = vec![foreign_key("id", "public.parents", Some("pid"))];
        let mut target = structure(
            vec![
                {
                    let mut id = column("id", "integer", false, None);
                    id.primary_key = true;
                    id
                },
                column("name", "character varying(50)", true, None),
                column("legacy", "text", true, None),
            ],
            vec![
                // 主键自己的索引不参与对比
                index("users_pkey", true, "pk", &[Some("id")]),
                index("by_legacy", false, "c", &[Some("legacy")]),
                // 来自 UNIQUE 约束的索引：在 PostgreSQL 里是约束
                index("users_legacy_key", true, "u", &[Some("legacy")]),
            ],
        );
        target.foreign_keys = vec![foreign_key("legacy", "old", None)];

        let diff = diff_structures(
            Dialect::Postgres,
            &source,
            &target,
            "\"public\".\"users\"",
            "users",
            true,
            &[],
        );

        assert_eq!(diff.dialect, "postgres");
        assert!(diff.note.is_none(), "{:?}", diff.note);
        assert_eq!(
            statements(&diff),
            vec![
                // 列：加 email；name 改类型、改可空、加默认值；删 legacy
                r#"ALTER TABLE "public"."users" ADD COLUMN "email" text"#,
                r#"ALTER TABLE "public"."users" ALTER COLUMN "name" TYPE character varying(100)"#,
                r#"ALTER TABLE "public"."users" ALTER COLUMN "name" SET NOT NULL"#,
                "ALTER TABLE \"public\".\"users\" ALTER COLUMN \"name\" SET DEFAULT ''::character varying",
                r#"ALTER TABLE "public"."users" DROP COLUMN "legacy""#,
                // 索引
                r#"CREATE UNIQUE INDEX "by_email" ON "public"."users" ("email")"#,
                r#"DROP INDEX "by_legacy""#,
                r#"ALTER TABLE "public"."users" DROP CONSTRAINT "users_legacy_key""#,
                // 外键：加一个；要删的那个没有约束名，只列出来
                r#"ALTER TABLE "public"."users" ADD CONSTRAINT "users_id_fkey" FOREIGN KEY ("id") REFERENCES "public"."parents" ("pid")"#,
                "",
            ]
        );
        // 执行的先后：先删依赖它的索引，再删列；加列、改列之后才建索引；最后才是外键
        assert_eq!(
            diff.script,
            vec![
                r#"DROP INDEX "by_legacy""#,
                r#"ALTER TABLE "public"."users" DROP CONSTRAINT "users_legacy_key""#,
                r#"ALTER TABLE "public"."users" DROP COLUMN "legacy""#,
                r#"ALTER TABLE "public"."users" ADD COLUMN "email" text"#,
                r#"ALTER TABLE "public"."users" ALTER COLUMN "name" TYPE character varying(100)"#,
                r#"ALTER TABLE "public"."users" ALTER COLUMN "name" SET NOT NULL"#,
                "ALTER TABLE \"public\".\"users\" ALTER COLUMN \"name\" SET DEFAULT ''::character varying",
                r#"CREATE UNIQUE INDEX "by_email" ON "public"."users" ("email")"#,
                r#"ALTER TABLE "public"."users" ADD CONSTRAINT "users_id_fkey" FOREIGN KEY ("id") REFERENCES "public"."parents" ("pid")"#,
            ]
        );
        let kinds: Vec<(DiffObject, ChangeKind)> = diff
            .changes
            .iter()
            .map(|change| (change.object, change.kind))
            .collect();
        assert_eq!(kinds.len(), 10);
        assert_eq!(kinds[0], (DiffObject::Column, ChangeKind::Add));
        assert_eq!(kinds[9], (DiffObject::ForeignKey, ChangeKind::Remove));
        let added_key = &diff.changes[8];
        assert!(
            added_key.note.as_deref().unwrap_or("").contains("不级联"),
            "加外键要提醒级联规则没有带过来：{:?}",
            added_key.note
        );
        let removed_key = &diff.changes[9];
        assert!(
            removed_key
                .note
                .as_deref()
                .unwrap_or("")
                .contains("没有外键约束的名字"),
            "{:?}",
            removed_key.note
        );
        assert_eq!(removed_key.target, "legacy → old（对方的主键）");
    }

    fn extras(
        auto_increment: bool,
        on_update: bool,
        default_generated: bool,
        comment: bool,
    ) -> Option<ColumnExtras> {
        Some(ColumnExtras {
            auto_increment,
            on_update,
            default_generated,
            comment,
            collation: None,
        })
    }

    /// MySQL / MariaDB 改列的类型、可空要把整列的定义重写一遍（`MODIFY COLUMN` 会把定义整个换掉，
    /// 没写回去的都跟着丢）。只带着类型、可空的列可以放心重写；内省把这一列另外带着什么记了下来，
    /// 带着默认值、ON UPDATE、注释、自己的排序规则的一律照旧不拼。
    #[test]
    fn mysql_rewrites_only_a_column_that_carries_nothing_else() {
        let source = structure(
            vec![
                column("price", "decimal(12,2)", false, Some("0.00")),
                column("note", "text", true, None),
                column("odd`name", "int", true, None),
            ],
            vec![
                // 目标表上已经有同名的另一个索引：另起一个名字
                index("t_idx", false, "c", &[Some("note")]),
                index("t_expr", false, "c", &[None]),
            ],
        );
        let target = structure(
            vec![
                column("price", "decimal(10,2)", true, None),
                column("old", "int", true, None),
            ],
            vec![index("t_idx", true, "c", &[Some("price")])],
        );

        let diff = diff_structures(
            Dialect::Mysql,
            &source,
            &target,
            "`shop`.`items`",
            "items",
            true,
            &[],
        );

        let notes: Vec<&str> = diff
            .changes
            .iter()
            .map(|change| change.note.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(
            statements(&diff),
            vec![
                "ALTER TABLE `shop`.`items` ADD COLUMN `note` text",
                "ALTER TABLE `shop`.`items` ADD COLUMN `odd``name` int",
                // price 除了类型、可空什么都没带：一句 MODIFY COLUMN 把类型和可空一起改了
                "ALTER TABLE `shop`.`items` MODIFY COLUMN `price` decimal(12,2) NOT NULL",
                "",
                "ALTER TABLE `shop`.`items` ALTER COLUMN `price` SET DEFAULT 0.00",
                "ALTER TABLE `shop`.`items` DROP COLUMN `old`",
                "CREATE INDEX `items_note_idx` ON `shop`.`items` (`note`)",
                // 表达式索引拼不出来
                "",
                // 目标表上同名的那个索引定义不同：删掉
                "ALTER TABLE `shop`.`items` DROP INDEX `t_idx`",
            ]
        );
        assert!(notes[2].contains("整列的定义重写了一遍"), "{notes:?}");
        assert!(notes[3].contains("跟着上面那一句"), "{notes:?}");
        assert!(notes[7].contains("表达式"), "{notes:?}");
        assert_eq!(
            diff.script,
            vec![
                "ALTER TABLE `shop`.`items` DROP INDEX `t_idx`",
                "ALTER TABLE `shop`.`items` DROP COLUMN `old`",
                "ALTER TABLE `shop`.`items` ADD COLUMN `note` text",
                "ALTER TABLE `shop`.`items` ADD COLUMN `odd``name` int",
                "ALTER TABLE `shop`.`items` MODIFY COLUMN `price` decimal(12,2) NOT NULL",
                "ALTER TABLE `shop`.`items` ALTER COLUMN `price` SET DEFAULT 0.00",
                "CREATE INDEX `items_note_idx` ON `shop`.`items` (`note`)",
            ]
        );

        // 现状里的列带着别的东西：不重写
        let carried = |current: TableColumn| {
            let mut source = structure(Vec::new(), Vec::new());
            source.columns = vec![column("c", "bigint", false, None)];
            let mut target = structure(Vec::new(), Vec::new());
            target.columns = vec![current];
            let diff = diff_structures(Dialect::Mysql, &source, &target, "`d`.`t`", "t", true, &[]);
            // 改类型、改可空各是一处，都不拼；默认值那一处（去掉默认值）照常拼
            assert!(
                diff.changes.iter().take(2).all(|change| change
                    .note
                    .as_deref()
                    .is_some_and(|note| note.contains("整列的定义"))),
                "{:?}",
                diff.changes
            );
            assert!(
                diff.changes
                    .iter()
                    .take(2)
                    .all(|change| change.statement.is_none()),
                "{:?}",
                diff.changes
            );
        };
        carried(column("c", "int", true, Some("0")));
        carried(column("c", "int", true, Some("CURRENT_TIMESTAMP")));
        let mut with_extras = column("c", "int", true, None);
        with_extras.extras = extras(false, true, false, false);
        carried(with_extras.clone());
        with_extras.extras = extras(false, false, true, false);
        carried(with_extras.clone());
        with_extras.extras = extras(false, false, false, true);
        carried(with_extras.clone());
        with_extras.extras = Some(ColumnExtras {
            auto_increment: false,
            on_update: false,
            default_generated: false,
            comment: false,
            collation: Some("utf8mb4_bin".to_string()),
        });
        carried(with_extras);

        // 自增列：定义重写时自增照旧带着；它只能 NOT NULL
        let mut source = structure(Vec::new(), Vec::new());
        source.columns = vec![column("id", "bigint", true, None)];
        let mut target = structure(Vec::new(), Vec::new());
        let mut id = column("id", "int", false, None);
        id.primary_key = true;
        id.extras = extras(true, false, false, false);
        target.columns = vec![id];
        let diff = diff_structures(Dialect::Mysql, &source, &target, "`d`.`t`", "t", true, &[]);
        assert_eq!(
            statements(&diff),
            vec![
                "ALTER TABLE `d`.`t` MODIFY COLUMN `id` bigint NOT NULL AUTO_INCREMENT",
                "",
            ],
            "{:?}",
            diff.changes
        );
        assert!(
            diff.changes[1]
                .note
                .as_deref()
                .unwrap_or("")
                .contains("自增列只能 NOT NULL"),
            "{:?}",
            diff.changes[1].note
        );

        // 内省出来的默认值原文：字符串类的类型读回来不带引号，拼回去时补上；带反斜杠的不拼
        let literal = |declared: &str, text: &str| {
            let mut source = structure(Vec::new(), Vec::new());
            source.columns = vec![column("c", declared, true, Some(text))];
            let mut target = structure(Vec::new(), Vec::new());
            target.columns = vec![column("c", declared, true, None)];
            diff_structures(Dialect::Mysql, &source, &target, "`d`.`t`", "t", true, &[])
        };
        assert_eq!(
            statements(&literal("varchar(20)", "new'est")),
            vec!["ALTER TABLE `d`.`t` ALTER COLUMN `c` SET DEFAULT 'new''est'"]
        );
        assert_eq!(
            statements(&literal("enum('a','b')", "b")),
            vec!["ALTER TABLE `d`.`t` ALTER COLUMN `c` SET DEFAULT 'b'"]
        );
        assert_eq!(
            statements(&literal("decimal(10,2)", "0.00")),
            vec!["ALTER TABLE `d`.`t` ALTER COLUMN `c` SET DEFAULT 0.00"]
        );
        assert_eq!(
            statements(&literal("timestamp", "CURRENT_TIMESTAMP")),
            vec!["ALTER TABLE `d`.`t` ALTER COLUMN `c` SET DEFAULT CURRENT_TIMESTAMP"]
        );
        let slash = literal("varchar(20)", "a\\b");
        assert_eq!(statements(&slash), vec![""], "{:?}", slash.changes);
        assert!(
            slash.changes[0]
                .note
                .as_deref()
                .unwrap_or("")
                .contains("反斜杠"),
            "{:?}",
            slash.changes[0].note
        );
        // 去掉默认值：与类型无关
        let mut source = structure(Vec::new(), Vec::new());
        source.columns = vec![column("c", "varchar(20)", true, None)];
        let mut target = structure(Vec::new(), Vec::new());
        target.columns = vec![column("c", "varchar(20)", true, Some("x"))];
        let diff = diff_structures(Dialect::Mysql, &source, &target, "`d`.`t`", "t", true, &[]);
        assert_eq!(
            statements(&diff),
            vec!["ALTER TABLE `d`.`t` ALTER COLUMN `c` DROP DEFAULT"]
        );
    }

    #[test]
    fn mysql_drops_an_index_through_the_table_and_adds_foreign_keys_without_a_column_list() {
        let mut source = structure(Vec::new(), Vec::new());
        source.foreign_keys = vec![foreign_key("parent_id", "shop.parents", None)];
        let target = structure(Vec::new(), vec![index("t_idx", false, "c", &[Some("a")])]);

        let diff = diff_structures(
            Dialect::Mysql,
            &source,
            &target,
            "`shop`.`items`",
            "items",
            true,
            &[],
        );

        // 给人看是按对象分组的（索引在先、外键在后）；这一次恰好与执行的先后一致
        assert_eq!(
            statements(&diff),
            vec![
                "ALTER TABLE `shop`.`items` DROP INDEX `t_idx`",
                "ALTER TABLE `shop`.`items` ADD CONSTRAINT `items_parent_id_fkey` FOREIGN KEY (`parent_id`) REFERENCES `shop`.`parents`",
            ]
        );
        assert_eq!(
            diff.script,
            vec![
                "ALTER TABLE `shop`.`items` DROP INDEX `t_idx`",
                "ALTER TABLE `shop`.`items` ADD CONSTRAINT `items_parent_id_fkey` FOREIGN KEY (`parent_id`) REFERENCES `shop`.`parents`",
            ]
        );
    }

    #[test]
    fn sqlite_adds_and_drops_but_never_rewrites() {
        let source = structure(
            vec![
                column("a", "INTEGER", false, Some("1")),
                column("b", "", true, None),
                {
                    let mut generated = column("c", "TEXT", true, None);
                    generated.generated = true;
                    generated
                },
                column("price", "decimal(10,2)", false, None),
            ],
            vec![index("t_idx", false, "c", &[Some("price")])],
        );
        let mut target = structure(
            vec![column("price", "decimal(8,2)", true, Some("0.00"))],
            // 同样在 price 上，但多了 UNIQUE：定义不一样，算两个索引；它来自 UNIQUE 约束，SQLite 删不掉
            vec![index("t_old", true, "u", &[Some("price")])],
        );
        target.foreign_keys = Vec::new();
        let mut source = source;
        source.foreign_keys = vec![foreign_key("a", "other", Some("id"))];

        let diff = diff_structures(
            Dialect::Sqlite,
            &source,
            &target,
            "\"main\".\"t\"",
            "t",
            true,
            &[],
        );

        assert_eq!(
            statements(&diff),
            vec![
                r#"ALTER TABLE "main"."t" ADD COLUMN "a" INTEGER NOT NULL DEFAULT 1"#,
                // SQLite 的列可以不写类型
                r#"ALTER TABLE "main"."t" ADD COLUMN "b""#,
                "",
                // 类型、可空、默认值都要重建表，不拼
                "",
                "",
                "",
                r#"CREATE INDEX "t_idx" ON "main"."t" ("price")"#,
                "",
                "",
            ]
        );
        assert_eq!(
            diff.script,
            vec![
                r#"ALTER TABLE "main"."t" ADD COLUMN "a" INTEGER NOT NULL DEFAULT 1"#,
                r#"ALTER TABLE "main"."t" ADD COLUMN "b""#,
                r#"CREATE INDEX "t_idx" ON "main"."t" ("price")"#,
            ]
        );
        let notes: Vec<&str> = diff
            .changes
            .iter()
            .map(|change| change.note.as_deref().unwrap_or(""))
            .collect();
        assert!(notes[2].contains("生成列"), "{notes:?}");
        assert!(notes[8].contains("加外键"), "{notes:?}");
        assert!(notes[7].contains("UNIQUE 约束"), "{notes:?}");
    }

    #[test]
    fn identical_structures_produce_no_changes_and_differences_across_engines_are_flagged() {
        let one = structure(
            vec![column("id", "INTEGER", false, None)],
            vec![index("t_pkey", true, "pk", &[Some("id")])],
        );
        // 类型的写法只差大小写和空格：算一样
        let mut two = structure(vec![column("id", "integer ", false, None)], vec![]);
        let same = diff_structures(Dialect::Sqlite, &one, &two, "t", "t", true, &[]);
        assert!(
            same.changes.is_empty() && same.script.is_empty(),
            "{same:?}"
        );

        two.columns[0].declared_type = "INT".to_string();
        let across = diff_structures(Dialect::Postgres, &one, &two, "t", "t", false, &[]);
        assert!(across
            .note
            .as_deref()
            .unwrap_or("")
            .contains("不是同一种数据库"));
        assert_eq!(across.changes.len(), 1);
    }

    #[test]
    fn a_primary_key_column_that_is_added_or_dropped_comes_with_a_warning() {
        let source = structure(
            vec![{
                let mut id = column("id", "integer", false, None);
                id.primary_key = true;
                id
            }],
            vec![],
        );
        let empty = structure(Vec::new(), vec![]);
        let add = diff_structures(Dialect::Postgres, &source, &empty, "t", "t", true, &[]);
        assert_eq!(add.changes.len(), 1);
        assert!(
            add.changes[0]
                .note
                .as_deref()
                .unwrap_or("")
                .contains("主键约束加不上去"),
            "{:?}",
            add.changes[0].note
        );
        let drop = diff_structures(Dialect::Postgres, &empty, &source, "t", "t", true, &[]);
        assert!(drop.changes[0]
            .note
            .as_deref()
            .unwrap_or("")
            .contains("主键里的列"));
    }

    #[test]
    fn new_index_names_dodge_every_name_taken_on_the_target_connection() {
        let source = structure(
            Vec::new(),
            vec![index("t_idx", false, "c", &[Some("note")])],
        );
        let target = structure(Vec::new(), vec![]);
        // 别的表占着的名字：源表自己的索引名、按表和列另起的名字、它加序号之后的名字
        let taken = vec![
            "t_idx".to_string(),
            "items_note_idx".to_string(),
            "items_note_idx2".to_string(),
        ];
        // 源表的索引名带着源模式的前缀：只要最后一段
        let mut source = source;
        source.indexes[0].name = "dev.t_idx".to_string();
        let diff = diff_structures(
            Dialect::Postgres,
            &source,
            &target,
            "\"public\".\"items\"",
            "items",
            true,
            &taken,
        );
        assert_eq!(diff.changes.len(), 1);
        assert_eq!(diff.changes[0].name, "items_note_idx3");
        assert_eq!(
            diff.changes[0].statement.as_deref(),
            Some("CREATE INDEX \"items_note_idx3\" ON \"public\".\"items\" (\"note\")")
        );
    }

    #[test]
    fn dropping_an_index_uses_the_name_the_database_knows_it_by() {
        let index = index("public.t_idx", false, "c", &[Some("a")]);
        let one = structure(Vec::new(), vec![index.clone()]);
        let empty = structure(Vec::new(), vec![]);
        // PostgreSQL：索引名带着模式才找得到；来自约束的用短名
        let drop = diff_structures(
            Dialect::Postgres,
            &empty,
            &one,
            "\"public\".\"t\"",
            "t",
            true,
            &[],
        );
        assert_eq!(
            drop.changes[0].statement.as_deref(),
            Some("DROP INDEX \"public\".\"t_idx\"")
        );
        let mut unique = index.clone();
        unique.origin = "u".to_string();
        let one = structure(Vec::new(), vec![unique]);
        let drop = diff_structures(
            Dialect::Postgres,
            &empty,
            &one,
            "\"public\".\"t\"",
            "t",
            true,
            &[],
        );
        assert_eq!(
            drop.changes[0].statement.as_deref(),
            Some("ALTER TABLE \"public\".\"t\" DROP CONSTRAINT \"t_idx\"")
        );
        // MySQL：索引名带着库名，语句里只要短名
        let one = structure(Vec::new(), vec![index]);
        let drop = diff_structures(Dialect::Mysql, &empty, &one, "`shop`.`t`", "t", true, &[]);
        assert_eq!(
            drop.changes[0].statement.as_deref(),
            Some("ALTER TABLE `shop`.`t` DROP INDEX `t_idx`")
        );
    }

    #[test]
    fn qualified_names_are_quoted_piece_by_piece() {
        assert_eq!(
            quote_qualified(Dialect::Postgres, "public.a\"b"),
            "\"public\".\"a\"\"b\""
        );
        assert_eq!(
            quote_qualified(Dialect::Mysql, "shop.items"),
            "`shop`.`items`"
        );
        assert_eq!(quote_qualified(Dialect::Sqlite, "t"), "\"t\"");
    }

    #[test]
    fn the_wire_shape_is_what_the_frontend_reads() {
        let diff = diff_structures(
            Dialect::Sqlite,
            &structure(vec![column("a", "int", false, Some("1"))], vec![]),
            &structure(Vec::new(), vec![]),
            "t",
            "t",
            false,
            &[],
        );
        let json = serde_json::to_value(&diff).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "dialect": "sqlite",
                "changes": [{
                    "kind": "add",
                    "object": "column",
                    "name": "a",
                    "source": "int，NOT NULL，DEFAULT 1",
                    "target": "",
                    "statement": "ALTER TABLE t ADD COLUMN \"a\" int NOT NULL DEFAULT 1",
                }],
                "script": ["ALTER TABLE t ADD COLUMN \"a\" int NOT NULL DEFAULT 1"],
                "note": "两边不是同一种数据库：类型和默认值的写法没有翻译，语句里照源表的写法原样给出。请逐句核对",
            })
        );
        let side: DiffSide = serde_json::from_value(serde_json::json!({
            "connectionId": "c1",
            "table": "public.t"
        }))
        .unwrap();
        assert_eq!(
            side,
            DiffSide {
                connection_id: "c1".to_string(),
                table: "public.t".to_string()
            }
        );
    }

    /// 索引和外键的差异在线上长什么样：前端的类型按 `index`、`foreignKey` 读，少一条下划线都会让对话框渲染成空白。
    #[test]
    fn index_and_foreign_key_changes_travel_under_the_names_the_frontend_reads() {
        let mut source = structure(Vec::new(), vec![index("by_a", false, "c", &[Some("a")])]);
        source.foreign_keys = vec![foreign_key("a", "other", Some("id"))];
        let mut target = structure(Vec::new(), vec![index("by_b", false, "c", &[Some("b")])]);
        target.foreign_keys = vec![foreign_key("b", "old", None)];
        let diff = diff_structures(
            Dialect::Postgres,
            &source,
            &target,
            "\"public\".\"t\"",
            "t",
            true,
            &[],
        );
        let shape: Vec<String> = diff
            .changes
            .iter()
            .map(|change| {
                let json = serde_json::to_value(change).unwrap();
                format!(
                    "{}/{}/{}",
                    json["object"].as_str().unwrap(),
                    json["kind"].as_str().unwrap(),
                    json["name"].as_str().unwrap()
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                "index/add/by_a",
                "index/remove/by_b",
                "foreignKey/add/a",
                "foreignKey/remove/b",
            ]
        );
        // 改动前的写法（snake_case）反序列化不回来：前端发来的只有 DiffSide，这里只是钉住枚举的线上值只有一种
        assert!(serde_json::from_str::<DiffObject>("\"foreign_key\"").is_err());
    }

    /// SQLite 给已有的表加列有几条硬规定：违了不管表里有没有数据都会被拒绝。这种语句不生成，写明原因；
    /// 同样的列在 PostgreSQL 上要不要拒绝看表里的数据，照常生成。
    #[test]
    fn sqlite_does_not_generate_a_column_it_is_certain_to_refuse() {
        let target = structure(Vec::new(), vec![]);
        let diff_of = |column: TableColumn| {
            let source = structure(vec![column], vec![]);
            let mut diff = diff_structures(Dialect::Sqlite, &source, &target, "t", "t", true, &[]);
            assert_eq!(diff.changes.len(), 1, "{:?}", diff.changes);
            diff.changes.remove(0)
        };
        let refused = [
            (
                column("a", "TEXT", false, None),
                "NOT NULL 的列必须同时给一个非 NULL 的默认值",
            ),
            (
                column("a", "TEXT", false, Some("NULL")),
                "NOT NULL 的列必须同时给一个非 NULL 的默认值",
            ),
            (
                column("a", "TEXT", true, Some("CURRENT_TIMESTAMP")),
                "CURRENT_TIME",
            ),
            (column("a", "INT", true, Some("(1 + 2)")), "CURRENT_TIME"),
        ];
        for (column, needle) in refused {
            let change = diff_of(column);
            assert_eq!(change.statement, None, "{change:?}");
            assert!(
                change.note.as_deref().unwrap_or("").contains(needle),
                "{change:?}"
            );
        }
        let fine = diff_of(column("a", "TEXT", false, Some("'x'")));
        assert_eq!(
            fine.statement.as_deref(),
            Some("ALTER TABLE t ADD COLUMN \"a\" TEXT NOT NULL DEFAULT 'x'")
        );
        assert!(fine.note.is_none(), "{fine:?}");
        // PostgreSQL 上同样的列：只有表里有数据、又给不出默认值时才会被拒绝，那是数据库说了算
        let source = structure(vec![column("a", "text", false, None)], vec![]);
        let diff = diff_structures(Dialect::Postgres, &source, &target, "t", "t", true, &[]);
        assert_eq!(
            diff.changes[0].statement.as_deref(),
            Some("ALTER TABLE t ADD COLUMN \"a\" text NOT NULL")
        );
    }

    /// 生成了语句、但有要知道的地方：PostgreSQL 改类型不带 USING，源表的 UNIQUE 约束过来是唯一索引，被占用的索引名换了名字。
    #[test]
    fn generated_statements_say_what_they_do_not_carry_over() {
        let source = structure(
            vec![column("a", "text", true, None)],
            vec![index("by_a", true, "u", &[Some("a")])],
        );
        let target = structure(vec![column("a", "integer", true, None)], vec![]);
        let diff = diff_structures(Dialect::Postgres, &source, &target, "t", "t", true, &[]);
        let notes: Vec<&str> = diff
            .changes
            .iter()
            .map(|change| change.note.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(diff.changes.len(), 2, "{:?}", diff.changes);
        assert!(diff.changes[0].statement.is_some());
        assert!(notes[0].contains("USING"), "{notes:?}");
        assert!(notes[1].contains("UNIQUE 约束"), "{notes:?}");

        // 别名表占着源表的索引名：换一个名字，并说明换了
        let source = structure(Vec::new(), vec![index("by_a", false, "c", &[Some("a")])]);
        let diff = diff_structures(
            Dialect::Sqlite,
            &source,
            &structure(Vec::new(), vec![]),
            "t",
            "t",
            true,
            &["by_a".to_string()],
        );
        assert_eq!(diff.changes[0].name, "t_a_idx");
        assert!(
            diff.changes[0]
                .note
                .as_deref()
                .unwrap_or("")
                .contains("换了一个名字"),
            "{:?}",
            diff.changes[0]
        );
    }

    /// 另起的名字带着序号一路撞下去（目标这边已经有一万个同名索引）：不编了，也不崩，写明原因。
    #[test]
    fn a_name_that_cannot_stop_colliding_is_reported_instead_of_panicking() {
        let source = structure(Vec::new(), vec![index("by_a", false, "c", &[Some("a")])]);
        let mut taken: Vec<String> = (0..10_000)
            .map(|serial| format!("t_a_idx{serial}"))
            .collect();
        taken.push("by_a".to_string());
        taken.push("t_a_idx".to_string());
        let diff = diff_structures(
            Dialect::Sqlite,
            &source,
            &structure(Vec::new(), vec![]),
            "t",
            "t",
            true,
            &taken,
        );
        assert_eq!(diff.changes.len(), 1);
        assert_eq!(diff.changes[0].statement, None, "{:?}", diff.changes);
        assert!(
            diff.changes[0]
                .note
                .as_deref()
                .unwrap_or("")
                .contains("请自己在 SQL 编辑器里起一个名字"),
            "{:?}",
            diff.changes[0]
        );
        assert!(diff.script.is_empty());
    }

    /// 新索引要避开哪些已占用的名字：按方言划范围，不多不少。
    #[test]
    fn index_names_are_avoided_only_where_they_have_to_be_unique() {
        let objects = [
            DbObject {
                kind: ObjectKind::Index,
                name: "public.by_email".to_string(),
                table: Some("public.users".to_string()),
                signature: None,
            },
            DbObject {
                kind: ObjectKind::Index,
                name: "archive.by_email".to_string(),
                table: Some("archive.users".to_string()),
                signature: None,
            },
            // 不是索引的不算
            DbObject {
                kind: ObjectKind::Trigger,
                name: "public.by_email".to_string(),
                table: Some("public.users".to_string()),
                signature: None,
            },
        ];
        // SQLite：索引名整个库唯一
        assert_eq!(
            names_to_avoid(Dialect::Sqlite, "users", &objects),
            vec!["by_email", "by_email"]
        );
        // PostgreSQL：一个模式里唯一，只避开目标表所在模式的
        assert_eq!(
            names_to_avoid(Dialect::Postgres, "public.users", &objects),
            vec!["by_email"]
        );
        assert_eq!(
            names_to_avoid(Dialect::Postgres, "archive.users", &objects),
            vec!["by_email"]
        );
        // 目标表没写模式名：不知道是哪个模式，都避开
        assert_eq!(
            names_to_avoid(Dialect::Postgres, "users", &objects),
            vec!["by_email", "by_email"]
        );
        // MySQL / MariaDB：一张表里唯一，这里没有要避开的
        assert!(names_to_avoid(Dialect::Mysql, "shop.users", &objects).is_empty());
    }

    /// SQLite 的列类型是自由文本：不是"一串名字加一对括号里的数字"的类型名不往语句里拼——拼进去可能多出一个子句来。
    #[test]
    fn a_strange_sqlite_type_name_is_not_spliced_into_a_statement() {
        for plain in [
            "",
            "int",
            "VARCHAR(10)",
            "decimal(10,2)",
            "decimal(10, 2)",
            "timestamp with time zone",
            "UNSIGNED BIG INT",
        ] {
            assert!(sqlite_type_is_plain(plain), "{plain:?}");
        }
        for strange in [
            "int, DROP COLUMN y",
            "\"int, x\"",
            "int; DROP TABLE t",
            "int)",
            "(10)",
            "varchar(10))",
            "varchar('a')",
            "1int",
        ] {
            assert!(!sqlite_type_is_plain(strange), "{strange:?}");
        }
        let source = structure(vec![column("a", "int, DROP COLUMN y", true, None)], vec![]);
        let diff = diff_structures(
            Dialect::Sqlite,
            &source,
            &structure(Vec::new(), vec![]),
            "t",
            "t",
            true,
            &[],
        );
        assert_eq!(diff.changes.len(), 1);
        assert_eq!(diff.changes[0].statement, None, "{:?}", diff.changes);
        assert!(
            diff.changes[0]
                .note
                .as_deref()
                .unwrap_or("")
                .contains("类型名不是常见的写法"),
            "{:?}",
            diff.changes[0]
        );
        assert!(diff.script.is_empty());
    }
}
