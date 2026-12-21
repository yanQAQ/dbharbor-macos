//! 可视化改表：界面上改的是"想要的结构"（加列、删列、改列、建索引、删索引、加外键这几种改动），
//! 每一条语句都由这里按**内省到的现状**拼出来，再交给安全闸门（`SafetyService::propose_schema` 那条路）
//! 评估、由人在确认卡片上逐句看过再确认。前端交上来的是"改了什么"，不是 SQL。
//!
//! 拼进语句的文字只有三类：名字（按方言引用）、类型名、默认值。后两类是用户照 SQL 填的，照原样拼进语句——
//! 所以拼完的每一条语句都再解析一遍、核对形状（[`reviewed`]）：恰好一句、恰好是预期的那一个子句、
//! 子句里没有多出别的东西。对不上就整体拒绝，一条都不执行。
//!
//! 做不了的改动（SQLite 改不了列的类型 / 可空 / 默认值、加不了外键……）照样列出来、写明原因，不生成语句，
//! 与 Schema 对比一样。语句本身复用 `schema` 模块那几个拼语句的函数：两个功能对"数据库做不做得到"的说法一致。
//! 评估之后别的会话动过这张表的话，确认时闸门会拒绝（见 `safety::service::SafetyService::run` 里的结构核对）。

use serde::{Deserialize, Serialize};
use sqlparser::{
    ast::{
        AlterColumnOperation, AlterTableOperation, ColumnOption, ColumnOptionDef, Expr,
        FunctionArg, FunctionArgExpr, FunctionArguments, Ident, ObjectName, ObjectNamePart,
        ObjectType, SetExpr, Statement, TableConstraint, TableFactor,
    },
    tokenizer::Token,
};

use crate::{
    drivers::{Dialect, ForeignKey, ObjectKind, TableColumn, TableIndex, TableStructure},
    error::{AppError, ErrorCode},
    schema::{self, Expected, NewDefault, SchemaChange},
    sql,
};

/// 一次最多做这么多处改动。
pub const MAX_OPS: usize = 100;
/// 一个索引最多几列（InnoDB 的上限；PostgreSQL、SQLite 的上限更高，取最小的那个）。
pub const MAX_INDEX_COLUMNS: usize = 16;
/// 类型名、默认值的长度上限（字符）。
pub const MAX_TYPE_CHARS: usize = 120;
pub const MAX_DEFAULT_CHARS: usize = 500;

/// 一次改动。线上是带标签的对象：`{"op": "add_column", "column": {…}}`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum AlterOp {
    /// 加一列。主键、唯一约束、生成列都不在这里加（只能加一个普通的列）。
    AddColumn { column: AlterColumn },
    /// 删一列。主键里的列、被索引或外键用到的列要先处理掉那些依赖。
    DropColumn { name: String },
    /// 改一列：类型、可空、默认值各改各的，没写的不动。
    ModifyColumn {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        declared_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nullable: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default: Option<DefaultChange>,
    },
    /// 建一个索引。名字留空时按表和列另起一个。
    AddIndex {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        unique: bool,
        columns: Vec<String>,
    },
    /// 删一个索引（对象树里的名字）。
    DropIndex { name: String },
    /// 加一个外键。只能引用这条连接上确实存在的表和列。
    AddForeignKey {
        column: String,
        references_table: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        references_column: Option<String>,
    },
}

/// 要加的一列。`defaultValue` 是照 SQL 填的原文（`0`、`'新'`、`now()`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlterColumn {
    pub name: String,
    pub declared_type: String,
    pub nullable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
}

/// 默认值怎么改：`"drop"` 是去掉，`{"set": "…"}` 是设成这个写法（照 SQL 填的原文）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultChange {
    Set(String),
    Drop,
}

/// 改表的计划：将要执行的语句与说明。`changes` 与 Schema 对比的结果同形——
/// 左边（`source`）是想要的样子，右边（`target`）是现在的样子。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlterPlan {
    /// 目标表的方言，语句按它生成：`sqlite`、`mysql`、`postgres`。
    pub dialect: String,
    pub changes: Vec<SchemaChange>,
    /// 按执行先后排好的全部语句。
    pub script: Vec<String>,
    /// 这一次交给闸门的语句：MySQL / MariaDB 上每条结构变更自己提交，一次只执行一条（排在最前面的那条）；
    /// 其余数据库上就是 `script`。
    pub batch: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// 拼计划要的、连接那边的情况（都来自内省）。
pub(crate) struct AlterContext<'a> {
    pub dialect: Dialect,
    /// 这张表现在（评估那一刻）的结构。
    pub structure: &'a TableStructure,
    /// 带引号的限定名。
    pub table: &'a str,
    /// 不带库、模式的名字。
    pub short_table: &'a str,
    /// 已经被占用的索引名（范围按方言划好了，见 `schema::names_to_avoid`）。
    pub taken: &'a [String],
    /// 外键要引用的那些表和它们的列：引用只能指向确实存在的表和列。
    pub catalog: &'a [(String, Vec<String>)],
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

fn same_name(one: &str, other: &str) -> bool {
    one.to_lowercase() == other.to_lowercase()
}

/// 名字（列名、索引名）的硬规定：不空、首尾不留空白、没有控制字符、不超过这种数据库认的长度——
/// PostgreSQL 是 63 字节，再长会被数据库悄悄截短；MySQL / MariaDB 是 64 个字符；SQLite 没有上限，这里收到 255 字节。
/// 名字里的别的字符不要紧：拼进语句时按方言加了引号。
fn check_name(dialect: Dialect, what: &str, name: &str) -> Result<(), AppError> {
    if name.is_empty() {
        return Err(invalid(format!("{what}不能是空的")));
    }
    if name.trim() != name {
        return Err(invalid(format!("{what}首尾不能带着空白")));
    }
    if name.chars().any(char::is_control) {
        return Err(invalid(format!("{what}里不能有控制字符")));
    }
    // MySQL / MariaDB 与 SQL Server 的上限按字符算，其余按字节算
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
            "{what}不能超过 {limit} {unit}（现在是 {length}）"
        )));
    }
    Ok(())
}

/// 用户照 SQL 填的一段文字（类型名、默认值）：不太长、没有控制字符。写法对不对由拼完之后的复核说了算——
/// 那一步看的是解析出来的整句，比在这里猜词法可靠。
fn check_text(what: &str, text: &str, limit: usize) -> Result<String, AppError> {
    if text.chars().count() > limit {
        return Err(invalid(format!("{what}不能超过 {limit} 个字符")));
    }
    if text.chars().any(char::is_control) {
        return Err(invalid(format!("{what}里不能有换行或控制字符")));
    }
    Ok(text.trim().to_string())
}

/// 一列要改什么（同一个列上的几处改动合成一份）。
#[derive(Debug, Clone, Default)]
struct Modification {
    declared_type: Option<String>,
    nullable: Option<bool>,
    default: Option<DefaultChange>,
}

/// 按内省到的现状和要做的改动拼出计划。纯函数：同样的现状和改动永远得到同一份计划。
pub(crate) fn plan(context: &AlterContext<'_>, ops: &[AlterOp]) -> Result<AlterPlan, AppError> {
    let AlterContext {
        dialect,
        structure: current,
        table,
        short_table,
        taken,
        catalog,
    } = *context;
    if current.kind != ObjectKind::Table {
        return Err(invalid("只能修改表的结构：视图没有可以改的列"));
    }
    if ops.is_empty() {
        return Err(invalid("没有要做的改动"));
    }
    if ops.len() > MAX_OPS {
        return Err(invalid(format!("一次最多做 {MAX_OPS} 处改动，请分几次")));
    }
    let column_of = |name: &str| -> Result<&TableColumn, AppError> {
        current
            .columns
            .iter()
            .find(|column| column.name == name)
            .ok_or_else(|| {
                invalid(format!(
                    "「{name}」不是这张表的列（表的结构可能变过，请关掉对话框重新打开）"
                ))
            })
    };

    // 先把这一批里要删的索引、要删的列数出来（与书写的先后无关）：删列之前要看还有哪些索引留着
    let mut dropped_indexes: Vec<String> = Vec::new();
    let mut removed: Vec<String> = Vec::new();
    for op in ops {
        match op {
            AlterOp::DropIndex { name } => {
                let short = schema::short_name(name).to_string();
                if !dropped_indexes.contains(&short) {
                    dropped_indexes.push(short);
                }
            }
            AlterOp::DropColumn { name } => {
                if !removed.contains(name) {
                    removed.push(name.clone());
                }
            }
            _ => {}
        }
    }

    let mut columns_added: Vec<SchemaChange> = Vec::new();
    let mut columns_removed: Vec<SchemaChange> = Vec::new();
    let mut columns_modified: Vec<SchemaChange> = Vec::new();
    // 新加的、通过了校验的列
    let mut added: Vec<TableColumn> = Vec::new();
    // 同一个列上的几处改动合成一份，按第一次出现的先后
    let mut modifications: Vec<(String, Modification)> = Vec::new();
    for op in ops {
        match op {
            AlterOp::AddColumn { column } => {
                check_name(dialect, "列名", &column.name)?;
                // 改完之后这张表上的列：现有的减去要删的，加上新加的。名字不分大小写地比——PostgreSQL 的带引号名字
                // 分大小写，但只差大小写的两列太容易点错，一律不许
                let taken_name = current
                    .columns
                    .iter()
                    .filter(|existing| !removed.contains(&existing.name))
                    .chain(added.iter())
                    .any(|existing| same_name(&existing.name, &column.name));
                if taken_name {
                    return Err(invalid(format!("「{}」已经是这张表的列了", column.name)));
                }
                let declared_type = check_text("类型名", &column.declared_type, MAX_TYPE_CHARS)?;
                if declared_type.is_empty() {
                    return Err(invalid(format!(
                        "新列「{}」要写类型（SQLite 也写上，省得以后看不懂）",
                        column.name
                    )));
                }
                let default_value = match column.default_value.as_deref() {
                    Some(text) if !text.trim().is_empty() => {
                        Some(check_text("默认值", text, MAX_DEFAULT_CHARS)?)
                    }
                    _ => None,
                };
                let spec = TableColumn {
                    name: column.name.clone(),
                    declared_type,
                    nullable: column.nullable,
                    primary_key: false,
                    primary_key_position: 0,
                    default_value,
                    generated: false,
                    extras: None,
                };
                columns_added.push(schema::add_column(dialect, table, &spec));
                added.push(spec);
            }
            AlterOp::DropColumn { name } => {
                let times = ops
                    .iter()
                    .filter(
                        |other| matches!(other, AlterOp::DropColumn { name: that } if that == name),
                    )
                    .count();
                if times > 1 {
                    return Err(invalid(format!("「{name}」在这一批里删了两次")));
                }
                let column = column_of(name)?;
                if column.primary_key {
                    return Err(invalid(format!(
                        "「{name}」是主键里的列：主键的增删这里不做，请在 SQL 编辑器里自己写"
                    )));
                }
                // 还留着的索引用到了它：数据库会拒绝（MySQL / MariaDB 会悄悄把它从索引里摘掉），先删索引
                for index in current.indexes.iter().filter(|index| index.origin != "pk") {
                    let short = schema::short_name(&index.name);
                    if dropped_indexes.contains(&short.to_string()) {
                        continue;
                    }
                    if index
                        .columns
                        .iter()
                        .flatten()
                        .any(|indexed| indexed == name)
                    {
                        return Err(invalid(format!(
                            "索引「{short}」用到了「{name}」：要先删掉这个索引，再删这一列"
                        )));
                    }
                }
                if current.foreign_keys.iter().any(|key| key.column == *name) {
                    return Err(invalid(format!(
                        "「{name}」上有外键：这里删不了外键，也就删不了这一列；请在 SQL 编辑器里自己写"
                    )));
                }
                let mut change = schema::drop_column(dialect, table, column);
                if dialect == Dialect::Mysql {
                    change.note = Some(
                        "MySQL / MariaDB 不检查视图和触发器有没有用到这一列：用到了的话，之后那些视图 / 触发器会报错"
                            .to_string(),
                    );
                }
                columns_removed.push(change);
            }
            AlterOp::ModifyColumn {
                name,
                declared_type,
                nullable,
                default,
            } => {
                if removed.contains(name) {
                    return Err(invalid(format!("「{name}」在这一批里既要删又要改")));
                }
                let column = column_of(name)?;
                if column.generated {
                    return Err(invalid(format!(
                        "「{name}」是生成列：它的定义这里改不了，请在 SQL 编辑器里自己写"
                    )));
                }
                if declared_type.is_none() && nullable.is_none() && default.is_none() {
                    return Err(invalid(format!("没有写「{name}」要改什么")));
                }
                let at = match modifications.iter().position(|(one, _)| one == name) {
                    Some(at) => at,
                    None => {
                        modifications.push((name.clone(), Modification::default()));
                        modifications.len() - 1
                    }
                };
                let entry = &mut modifications[at].1;
                // 同一个列写了几处改动，后面的盖前面的
                if declared_type.is_some() {
                    entry.declared_type = declared_type.clone();
                }
                if nullable.is_some() {
                    entry.nullable = *nullable;
                }
                if default.is_some() {
                    entry.default = default.clone();
                }
            }
            AlterOp::AddIndex { .. }
            | AlterOp::DropIndex { .. }
            | AlterOp::AddForeignKey { .. } => {}
        }
    }
    for (name, modification) in &modifications {
        let column = column_of(name)?;
        let mut desired = column.clone();
        if let Some(declared_type) = &modification.declared_type {
            let declared_type = check_text("类型名", declared_type, MAX_TYPE_CHARS)?;
            if declared_type.is_empty() {
                return Err(invalid(format!("「{name}」的类型不能是空的")));
            }
            desired.declared_type = declared_type;
        }
        if let Some(nullable) = modification.nullable {
            desired.nullable = nullable;
        }
        columns_modified.extend(schema::modify_column(dialect, table, &desired, column));
        if let Some(change) = &modification.default {
            let typed = match change {
                DefaultChange::Set(text) => {
                    let text = check_text("默认值", text, MAX_DEFAULT_CHARS)?;
                    if text.is_empty() {
                        return Err(invalid(format!(
                            "「{name}」的默认值不能是空的：去掉默认值请选「没有默认值」"
                        )));
                    }
                    Some(text)
                }
                DefaultChange::Drop => None,
            };
            let new = typed.as_deref().map(NewDefault::Typed);
            let now = column
                .default_value
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty());
            let differs = match new {
                None => now.is_some(),
                Some(new) => now != Some(new.text()),
            };
            if differs {
                columns_modified.push(schema::default_change(dialect, table, column, new));
            }
        }
    }

    // 改完之后这张表上的列：现有的减去要删的，加上新加的
    let final_columns: Vec<String> = current
        .columns
        .iter()
        .filter(|column| !removed.contains(&column.name))
        .map(|column| column.name.clone())
        .chain(added.iter().map(|column| column.name.clone()))
        .collect();
    // 索引和外键只能指到改完之后还在的列上。这一批里要删的列单独说：它不是"不在表上"，是马上就没有了
    let column_exists = |name: &str| -> Result<(), AppError> {
        if final_columns.iter().any(|column| column == name) {
            Ok(())
        } else if removed.iter().any(|one| one == name) {
            Err(invalid(format!(
                "「{name}」在这一批里要删：删掉的列上加不了索引和外键"
            )))
        } else {
            Err(invalid(format!(
                "「{name}」不是这张表的列（新加的列要先在上面加进来）"
            )))
        }
    };

    let mut indexes_added: Vec<SchemaChange> = Vec::new();
    let mut indexes_removed: Vec<SchemaChange> = Vec::new();
    let mut foreign_keys_added: Vec<SchemaChange> = Vec::new();
    let mut gone: Vec<String> = Vec::new();
    let mut named: Vec<String> = Vec::new();
    // 这一批里已经加了外键的列
    let mut keyed: Vec<String> = Vec::new();
    for op in ops {
        match op {
            AlterOp::DropIndex { name } => {
                let index = current
                    .indexes
                    .iter()
                    .find(|index| {
                        index.name == *name || schema::short_name(&index.name) == name.as_str()
                    })
                    .ok_or_else(|| {
                        invalid(format!(
                            "这张表上没有叫「{name}」的索引（表的结构可能变过，请关掉对话框重新打开）"
                        ))
                    })?;
                let short = schema::short_name(&index.name).to_string();
                if index.origin == "pk" {
                    return Err(invalid(
                        "主键的索引这里删不了：主键的增删这里不做，请在 SQL 编辑器里自己写",
                    ));
                }
                if gone.contains(&short) {
                    return Err(invalid(format!("索引「{short}」在这一批里删了两次")));
                }
                gone.push(short);
                indexes_removed.push(schema::drop_index(dialect, table, index));
            }
            AlterOp::AddIndex {
                name,
                unique,
                columns,
            } => {
                if columns.is_empty() {
                    return Err(invalid("索引至少要有一列"));
                }
                if columns.len() > MAX_INDEX_COLUMNS {
                    return Err(invalid(format!("一个索引最多 {MAX_INDEX_COLUMNS} 列")));
                }
                for column in columns {
                    column_exists(column)?;
                    if columns.iter().filter(|one| *one == column).count() > 1 {
                        return Err(invalid(format!("索引里「{column}」出现了两次")));
                    }
                }
                // 这条连接上已经被占用的索引名：对象树里的、这张表现在有的（这一批里要删的不算）、这一批里新建的
                let occupied: Vec<String> = taken
                    .iter()
                    .cloned()
                    .chain(
                        current
                            .indexes
                            .iter()
                            .map(|index| schema::short_name(&index.name).to_string())
                            .filter(|short| !gone.contains(short)),
                    )
                    .chain(named.iter().cloned())
                    .collect();
                let wanted = match name.as_deref().map(str::trim) {
                    Some(name) if !name.is_empty() => {
                        check_name(dialect, "索引名", name)?;
                        name.to_string()
                    }
                    // 名字留空：按表和列另起一个，撞上了由拼语句的那一步接着往后数
                    _ => format!("{short_table}_{}_idx", columns.join("_")),
                };
                if occupied.iter().any(|one| same_name(one, &wanted)) {
                    return Err(invalid(format!(
                        "索引名「{wanted}」已经被占用了，换一个名字"
                    )));
                }
                named.push(wanted.clone());
                let index = TableIndex {
                    name: wanted,
                    unique: *unique,
                    origin: "c".to_string(),
                    columns: columns.iter().map(|column| Some(column.clone())).collect(),
                };
                indexes_added.push(schema::create_index(
                    dialect,
                    table,
                    short_table,
                    &index,
                    &occupied,
                ));
            }
            AlterOp::AddForeignKey {
                column,
                references_table,
                references_column,
            } => {
                column_exists(column)?;
                let (_, known) = catalog
                    .iter()
                    .find(|(table, _)| table == references_table)
                    .ok_or_else(|| {
                        invalid(format!("这条连接上没有叫「{references_table}」的表"))
                    })?;
                if let Some(referenced) = references_column {
                    if !known.contains(referenced) {
                        return Err(invalid(format!(
                            "「{references_table}」里没有叫「{referenced}」的列"
                        )));
                    }
                }
                // 一列上只能有一个外键：表上已有的、这一批里前面刚加的都算
                if keyed.iter().any(|one| same_name(one, column)) {
                    return Err(invalid(format!("「{column}」在这一批里加了两个外键")));
                }
                if current
                    .foreign_keys
                    .iter()
                    .any(|key| same_name(&key.column, column))
                {
                    return Err(invalid(format!("「{column}」上已经有外键了")));
                }
                keyed.push(column.clone());
                let mut change = schema::add_foreign_key(
                    dialect,
                    table,
                    short_table,
                    &ForeignKey {
                        column: column.clone(),
                        references_table: references_table.clone(),
                        references_column: references_column.clone(),
                    },
                );
                // 拼语句的那一步是给 Schema 对比写的说明（那边有源表）；这里没有源表，规则是没法选
                if change.statement.is_some() {
                    change.note = Some(
                        "外键的 ON DELETE / ON UPDATE 规则这里选不了，建出来的是默认的（不级联）；要级联或别的规则，请在 SQL 编辑器里自己写"
                            .to_string(),
                    );
                }
                foreign_keys_added.push(change);
            }
            AlterOp::AddColumn { .. }
            | AlterOp::DropColumn { .. }
            | AlterOp::ModifyColumn { .. } => {}
        }
    }

    // 执行的先后与 Schema 对比相同：先删依赖（索引），再删列，然后加列、改列，列都齐了再建索引，最后才是外键
    let script: Vec<String> = indexes_removed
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
    // 拼出来的每一句都要与它要做的事对得上：类型名、默认值是用户填的，写法刁钻时语句里会多出别的东西
    reviewed(dialect, table, &changes)?;
    let unsupported = changes
        .iter()
        .filter(|change| change.statement.is_none() && change.expected == Expected::Nothing)
        .count();
    let batch = match dialect {
        _ if script.is_empty() => Vec::new(),
        Dialect::Mysql => script[..1].to_vec(),
        _ => script.clone(),
    };
    let mut notes = Vec::new();
    if unsupported > 0 {
        notes.push(format!(
            "有 {unsupported} 处在这种数据库上做不了，不会执行（原因写在各处）：要改请在 SQL 编辑器里自己写"
        ));
    }
    if script.is_empty() {
        // 只有做不了的改动：预览照样把各处的原因列出来，评估那一步才拒绝
        notes.push("没有可以执行的语句".to_string());
    }
    if dialect == Dialect::Mysql && script.len() > 1 {
        notes.push(format!(
            "MySQL / MariaDB 上每一条结构变更都会自己提交，一次只执行一条：这一次是排在最前面的那一条，\
             执行完请关掉对话框重新打开，按新的结构再做下一条（共 {} 条）",
            script.len()
        ));
    }
    Ok(AlterPlan {
        dialect: match dialect {
            Dialect::Sqlite => "sqlite",
            Dialect::Mysql => "mysql",
            Dialect::Postgres => "postgres",
            Dialect::Mssql => "mssql",
        }
        .to_string(),
        changes,
        script,
        batch,
        note: (!notes.is_empty()).then(|| notes.join("；")),
    })
}

/// 读内省、拼计划。预览和评估都走这一段：评估时读到的是当下的结构，拼出来的语句针对的就是它。
/// 连同读到的结构一起交回去：确认执行之前，闸门要拿它核对表还是不是这个样子。
pub(crate) async fn assess(
    driver: &dyn crate::drivers::DbDriver,
    table: &str,
    ops: &[AlterOp],
) -> Result<(AlterPlan, TableStructure), AppError> {
    let structure = driver.table_structure(table).await?;
    if structure.kind != ObjectKind::Table {
        return Err(invalid(format!(
            "只能修改表的结构，「{}」不是表",
            schema::short_name(table)
        )));
    }
    let qualified = driver.image_table(table).await?.qualified;
    let short_table = schema::short_name(table).to_string();
    // 对象树只在用得上时读（表多的库上这一步要等）
    let wants_objects = ops
        .iter()
        .any(|op| matches!(op, AlterOp::AddIndex { .. } | AlterOp::AddForeignKey { .. }));
    let objects = if wants_objects {
        driver.list_objects().await?
    } else {
        Vec::new()
    };
    let taken = schema::names_to_avoid(driver.dialect(), table, &objects);
    let mut catalog: Vec<(String, Vec<String>)> = Vec::new();
    for op in ops {
        let AlterOp::AddForeignKey {
            references_table, ..
        } = op
        else {
            continue;
        };
        if catalog.iter().any(|(name, _)| name == references_table) {
            continue;
        }
        let is_table = objects
            .iter()
            .any(|object| object.kind == ObjectKind::Table && object.name == *references_table);
        // 不是表的（视图、不存在的名字）不记：拼计划的那一步按"没有叫这个名字的表"拒绝
        if !is_table {
            continue;
        }
        let columns = driver
            .table_structure(references_table)
            .await?
            .columns
            .into_iter()
            .map(|column| column.name)
            .collect();
        catalog.push((references_table.clone(), columns));
    }
    let context = AlterContext {
        dialect: driver.dialect(),
        structure: &structure,
        table: &qualified,
        short_table: &short_table,
        taken: &taken,
        catalog: &catalog,
    };
    let plan = plan(&context, ops)?;
    Ok((plan, structure))
}

// ---------------------------------------------------------------------------
// 复核拼出来的语句
// ---------------------------------------------------------------------------

/// 表达式是不是"一个值"：字面量、名字、函数调用（参数也是这样的值）、括号、一元 / 二元运算、类型转换、
/// 带类型的字面量（`date '2020-01-01'`）、区间。这是白名单——子查询、CASE、子字符串、窗口函数这些别的形状
/// 一律不算：给默认值用不着它们，写法少见的不冒那个险。
fn is_value(expr: &Expr) -> bool {
    match expr {
        Expr::Value(_) | Expr::Identifier(_) | Expr::TypedString(_) | Expr::Interval(_) => true,
        Expr::Nested(inner) => is_value(inner),
        Expr::UnaryOp { expr, .. } | Expr::Cast { expr, .. } => is_value(expr),
        Expr::AtTimeZone {
            timestamp,
            time_zone,
        } => is_value(timestamp) && is_value(time_zone),
        Expr::BinaryOp { left, right, .. } => is_value(left) && is_value(right),
        Expr::Function(function) => {
            // 普通的函数调用：没有窗口、过滤、排序这些子句，没有 DISTINCT，参数里没有子查询和通配符
            !function.uses_odbc_syntax
                && matches!(function.parameters, FunctionArguments::None)
                && function.within_group.is_empty()
                && function.filter.is_none()
                && function.null_treatment.is_none()
                && function.over.is_none()
                && match &function.args {
                    FunctionArguments::None => true,
                    FunctionArguments::List(list) => {
                        // MySQL / MariaDB 把 `count(DISTINCT id)` 的 DISTINCT 记成参数列表上的一个标记，不在子句里
                        list.duplicate_treatment.is_none()
                            && list.clauses.is_empty()
                            && list.args.iter().all(|argument| {
                                matches!(
                                    argument,
                                    FunctionArg::Unnamed(FunctionArgExpr::Expr(inner)) if is_value(inner)
                                )
                            })
                    }
                    FunctionArguments::Subquery(_) => false,
                }
        }
        _ => false,
    }
}

/// 列定义里的选项：只认"NOT NULL"和"DEFAULT 值"，各出现了几次；有别的选项就不算。
fn column_options(options: &[ColumnOptionDef]) -> Option<(usize, usize)> {
    let mut not_null = 0;
    let mut default = 0;
    for option in options {
        if option.name.is_some() {
            return None;
        }
        match &option.option {
            ColumnOption::NotNull => not_null += 1,
            ColumnOption::Default(expr) if is_value(expr) => default += 1,
            _ => return None,
        }
    }
    Some((not_null, default))
}

/// MySQL / MariaDB 列定义里的 `AUTO_INCREMENT`（解析器把它记成方言特有的记号）。
fn is_auto_increment(option: &ColumnOption) -> bool {
    matches!(
        option,
        ColumnOption::DialectSpecific(tokens)
            if matches!(tokens.as_slice(), [Token::Word(word)] if word.value.eq_ignore_ascii_case("AUTO_INCREMENT"))
    )
}

/// 对象名的最后一段。
fn last_part(name: &ObjectName) -> Option<&Ident> {
    match name.0.last()? {
        ObjectNamePart::Identifier(ident) => Some(ident),
        ObjectNamePart::Function(_) => None,
    }
}

/// 一条语句做的，是不是 `expected` 说的那一件事：同一种子句、同一个列名 / 索引名 / 表名、同样多的选项。
fn shape_matches(
    statement: &Statement,
    expected: &Expected,
    name: &str,
    table: &ObjectName,
) -> bool {
    let short = schema::short_name(name);
    match statement {
        Statement::AlterTable(alter) => {
            if alter.if_exists || alter.only || alter.name != *table || alter.operations.len() != 1
            {
                return false;
            }
            match (&alter.operations[0], expected) {
                (
                    AlterTableOperation::AddColumn {
                        column_def,
                        if_not_exists,
                        column_position,
                        ..
                    },
                    Expected::AddColumn { nullable, default },
                ) => {
                    !*if_not_exists
                        && column_position.is_none()
                        && column_def.name.value == *name
                        // 该有的选项恰好各一个，不该有的一个都没有
                        && column_options(&column_def.options)
                            == Some((usize::from(!*nullable), usize::from(*default)))
                }
                (
                    AlterTableOperation::DropColumn {
                        column_names,
                        if_exists,
                        drop_behavior,
                        ..
                    },
                    Expected::DropColumn,
                ) => {
                    column_names.len() == 1
                        && column_names[0].value == *name
                        && !*if_exists
                        && drop_behavior.is_none()
                }
                (AlterTableOperation::AlterColumn { column_name, op }, _) => {
                    column_name.value == *name
                        && match (op, expected) {
                            (
                                AlterColumnOperation::SetDataType { using: None, .. },
                                Expected::AlterColumnType,
                            ) => true,
                            (AlterColumnOperation::SetNotNull, Expected::AlterColumnNotNull) => {
                                true
                            }
                            (AlterColumnOperation::DropNotNull, Expected::AlterColumnNullable) => {
                                true
                            }
                            (
                                AlterColumnOperation::SetDefault { value },
                                Expected::AlterColumnDefault,
                            ) => is_value(value),
                            (AlterColumnOperation::DropDefault, Expected::AlterColumnNoDefault) => {
                                true
                            }
                            _ => false,
                        }
                }
                (
                    AlterTableOperation::ModifyColumn {
                        col_name,
                        options,
                        column_position,
                        ..
                    },
                    Expected::ModifyColumn { auto_increment },
                ) => {
                    column_position.is_none() && col_name.value == *name && {
                        let null = options
                            .iter()
                            .filter(|option| {
                                matches!(option, ColumnOption::Null | ColumnOption::NotNull)
                            })
                            .count();
                        let auto = options
                            .iter()
                            .filter(|option| is_auto_increment(option))
                            .count();
                        null == 1
                            && auto == usize::from(*auto_increment)
                            && null + auto == options.len()
                    }
                }
                // 单列的外键、不带级联规则和别的附加子句
                (
                    AlterTableOperation::AddConstraint {
                        constraint: TableConstraint::ForeignKey(key),
                        not_valid: false,
                    },
                    Expected::AddForeignKey,
                ) => {
                    key.columns.len() == 1
                        && key.columns[0].value == *name
                        && key.index_name.is_none()
                        && key.on_delete.is_none()
                        && key.on_update.is_none()
                        && key.match_kind.is_none()
                        && key.characteristics.is_none()
                }
                (AlterTableOperation::AddConstraint { .. }, Expected::AddForeignKey) => false,
                (
                    AlterTableOperation::DropConstraint {
                        if_exists: false,
                        drop_behavior: None,
                        name: dropped,
                    },
                    Expected::DropConstraint,
                ) => dropped.value == short,
                (AlterTableOperation::DropIndex { name: dropped }, Expected::DropIndexOnTable) => {
                    dropped.value == short
                }
                _ => false,
            }
        }
        Statement::CreateIndex(create) => match expected {
            Expected::CreateIndex { unique, columns } => {
                create.unique == *unique
                    && create.columns.len() == *columns
                    && create.table_name == *table
                    && create
                        .name
                        .as_ref()
                        .and_then(last_part)
                        .is_some_and(|ident| ident.value == short)
                    && !create.if_not_exists
                    && !create.concurrently
                    && !create.r#async
                    && create.using.is_none()
                    && create.include.is_empty()
                    && create.nulls_distinct.is_none()
                    && create.with.is_empty()
                    && create.predicate.is_none()
                    && create.index_options.is_empty()
                    && create.alter_options.is_empty()
                    && create.columns.iter().all(|column| {
                        matches!(column.column.expr, Expr::Identifier(_))
                            && column.column.options.sort.is_none()
                            && column.column.options.nulls_first.is_none()
                            && column.column.with_fill.is_none()
                            && column.operator_class.is_none()
                    })
            }
            _ => false,
        },
        Statement::Drop {
            object_type,
            if_exists,
            names,
            cascade,
            restrict,
            purge,
            temporary,
            table: owner,
            ..
        } => match expected {
            Expected::DropIndex => {
                matches!(object_type, ObjectType::Index)
                    && !*if_exists
                    && names.len() == 1
                    && last_part(&names[0]).is_some_and(|ident| ident.value == short)
                    && !*cascade
                    && !*restrict
                    && !*purge
                    && !*temporary
                    && owner.is_none()
            }
            Expected::DropIndexWithTable => {
                matches!(object_type, ObjectType::Index)
                    && !*if_exists
                    && names.len() == 1
                    && last_part(&names[0]).is_some_and(|ident| ident.value == short)
                    && !*cascade
                    && !*restrict
                    && !*purge
                    && !*temporary
                    && owner.as_ref() == Some(table)
            }
            _ => false,
        },
        _ => false,
    }
}

/// 复核拼出来的每一处改动：有没有语句要与它记下的预期（`schema::Expected`）一致；有语句的，解析之后必须恰好一句，
/// 而且做的正是这一处改动说的事（见 [`shape_matches`]）。
///
/// 用户填的类型名、默认值都拼在这些语句里，写法刁钻时会多出别的东西来（类型名写成 `int DEFAULT 7`、
/// `int, DROP COLUMN x`，默认值写成 `(SELECT …)`），这里一律认不出来。对不上就是拼错了或者有人绕过了界面：
/// 一条都不执行。`table` 是这张表带引号的限定名。
pub(crate) fn reviewed(
    dialect: Dialect,
    table: &str,
    changes: &[SchemaChange],
) -> Result<(), AppError> {
    if unreviewed(dialect, table, changes)?.is_empty() {
        Ok(())
    } else {
        Err(mismatch())
    }
}

fn mismatch() -> AppError {
    AppError::new(
        ErrorCode::Validation,
        "这些改动拼出来的语句与要做的事对不上（多半是类型名或默认值的写法里带着别的东西），一条都不会执行",
    )
}

/// 逐处复核，返回对不上的那几处在 `changes` 里的序号（[`reviewed`] 是它的一条都不许的版本）。
/// 只有表名解析不了才报错。Schema 对比拿它把对不上的那一处改成"不生成语句、写明原因"（源表上的默认值写法少见时），
/// 不让一处拼不出语句的改动把整次对比搅黄。
pub(crate) fn unreviewed(
    dialect: Dialect,
    table: &str,
    changes: &[SchemaChange],
) -> Result<Vec<usize>, AppError> {
    // 语句里的表名要与这句里的一模一样：用同一种方言解析一句引用它的 SELECT，拿到规范化的对象名
    let table_name = sql::parse(dialect, &format!("SELECT * FROM {table}"))
        .and_then(|shapes| match shapes.into_iter().next()? {
            Statement::Query(query) => match *query.body {
                SetExpr::Select(select) => match &select.from.first()?.relation {
                    TableFactor::Table { name, .. } => Some(name.clone()),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        })
        .ok_or_else(mismatch)?;
    let mut bad = Vec::new();
    for (at, change) in changes.iter().enumerate() {
        // 有没有语句要与预期一致：预期没有语句的却带着语句、预期有语句的却没有，都不过
        let quiet = matches!(change.expected, Expected::Nothing | Expected::Covered);
        let Some(sql) = &change.statement else {
            if !quiet {
                bad.push(at);
            }
            continue;
        };
        // 预期没有语句的却带着语句（quiet）：下面按预期核对形状时自然对不上——预期里没有子句能与它配对
        // 有语句的，解析之后必须恰好一句，而且做的正是这一处改动说的事
        let okay = if dialect == Dialect::Mssql && change.expected == Expected::MssqlAlterColumn {
            sql::parse_mssql_alter_column(sql).is_some_and(|(parsed_table, col_name, col_def)| {
                parsed_table == table_name
                    && col_name == change.name
                    && col_def.options.len() == 1
                    && matches!(
                        col_def.options[0].option,
                        ColumnOption::Null | ColumnOption::NotNull
                    )
            })
        } else {
            let shapes = sql::parse(dialect, sql);
            matches!(shapes.as_deref(), Some([only]) if shape_matches(only, &change.expected, &change.name, &table_name))
        };
        if !okay {
            bad.push(at);
        }
    }
    Ok(bad)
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

    fn index(name: &str, unique: bool, origin: &str, columns: &[&str]) -> TableIndex {
        TableIndex {
            name: name.to_string(),
            unique,
            origin: origin.to_string(),
            columns: columns
                .iter()
                .map(|column| Some((*column).to_string()))
                .collect(),
        }
    }

    /// 样本表 `users`：主键 id（自增）、唯一的 name、普通的 score、可空的 note、带外键的 parent_id，一个手动建的索引。
    fn users() -> TableStructure {
        let mut id = column("id", "INT", false, None);
        id.primary_key = true;
        id.primary_key_position = 1;
        let mut name = column("name", "VARCHAR(50)", false, None);
        name.extras = Some(crate::drivers::ColumnExtras {
            auto_increment: false,
            on_update: false,
            default_generated: false,
            comment: false,
            collation: None,
        });
        TableStructure {
            kind: ObjectKind::Table,
            columns: vec![
                id,
                name,
                column("score", "INT", true, None),
                column("note", "TEXT", true, None),
                column("parent_id", "INT", true, None),
                column("legacy", "INT", true, None),
            ],
            indexes: vec![
                index("users_pkey", true, "pk", &["id"]),
                index("users_by_score", false, "c", &["score"]),
            ],
            foreign_keys: vec![],
            key_columns: Some(vec!["id".to_string()]),
            editable: true,
            autoincrement: true,
        }
    }

    fn context<'a>(
        dialect: Dialect,
        structure: &'a TableStructure,
        catalog: &'a [(String, Vec<String>)],
    ) -> AlterContext<'a> {
        AlterContext {
            dialect,
            structure,
            table: match dialect {
                Dialect::Mysql => "`shop`.`users`",
                Dialect::Postgres => "\"public\".\"users\"",
                Dialect::Mssql => "[dbo].[users]",
                Dialect::Sqlite => "\"users\"",
            },
            short_table: "users",
            taken: &[],
            catalog,
        }
    }

    fn add(name: &str, declared_type: &str, nullable: bool, default: Option<&str>) -> AlterOp {
        AlterOp::AddColumn {
            column: AlterColumn {
                name: name.to_string(),
                declared_type: declared_type.to_string(),
                nullable,
                default_value: default.map(str::to_string),
            },
        }
    }

    fn texts(lines: &[String]) -> Vec<&str> {
        lines.iter().map(String::as_str).collect()
    }

    fn refused(dialect: Dialect, structure: &TableStructure, ops: &[AlterOp], expected: &str) {
        let catalog: Vec<(String, Vec<String>)> = vec![(
            "shop.parents".to_string(),
            vec!["id".to_string(), "code".to_string()],
        )];
        let err = plan(&context(dialect, structure, &catalog), ops)
            .err()
            .unwrap_or_else(|| panic!("{dialect:?} {ops:?}：应当被拒"));
        assert_eq!(err.code, ErrorCode::Validation, "{dialect:?}: {err}");
        assert!(
            err.message.contains(expected),
            "{dialect:?}: {err} 里没有「{expected}」",
        );
    }

    /// 计划的简写：每一处是"对象 动作 名字 → 语句（没有语句时写原因的头几个字）"。
    fn outline(plan: &AlterPlan) -> Vec<String> {
        plan.changes
            .iter()
            .map(|change| {
                format!(
                    "{:?} {:?} {} => {}",
                    change.object,
                    change.kind,
                    change.name,
                    change
                        .statement
                        .clone()
                        .unwrap_or_else(|| format!("✗ {}", change.note.as_deref().unwrap_or("")))
                )
            })
            .collect()
    }

    /// 线上形状与前端读的一致：操作是带标签的对象，字段名驼峰，默认值的改动是 `"drop"` 或 `{"set": …}`；
    /// 计划的 `changes` 与 Schema 对比同形。
    #[test]
    fn the_wire_format_matches_the_frontend_types() {
        let ops = vec![
            add("c", "int", false, Some("0")),
            AlterOp::DropColumn {
                name: "old".to_string(),
            },
            AlterOp::ModifyColumn {
                name: "n".to_string(),
                declared_type: Some("bigint".to_string()),
                nullable: Some(false),
                default: Some(DefaultChange::Set("'x'".to_string())),
            },
            AlterOp::ModifyColumn {
                name: "m".to_string(),
                declared_type: None,
                nullable: None,
                default: Some(DefaultChange::Drop),
            },
            AlterOp::AddIndex {
                name: None,
                unique: true,
                columns: vec!["c".to_string()],
            },
            AlterOp::DropIndex {
                name: "i".to_string(),
            },
            AlterOp::AddForeignKey {
                column: "c".to_string(),
                references_table: "shop.parents".to_string(),
                references_column: None,
            },
        ];
        assert_eq!(
            serde_json::to_value(&ops).unwrap(),
            serde_json::json!([
                { "op": "add_column", "column": { "name": "c", "declaredType": "int", "nullable": false, "defaultValue": "0" } },
                { "op": "drop_column", "name": "old" },
                { "op": "modify_column", "name": "n", "declaredType": "bigint", "nullable": false, "default": { "set": "'x'" } },
                { "op": "modify_column", "name": "m", "default": "drop" },
                { "op": "add_index", "unique": true, "columns": ["c"] },
                { "op": "drop_index", "name": "i" },
                { "op": "add_foreign_key", "column": "c", "referencesTable": "shop.parents" },
            ])
        );
        let plan = AlterPlan {
            dialect: "postgres".to_string(),
            changes: vec![schema::add_column(
                Dialect::Postgres,
                "\"t\"",
                &column("c", "int", false, Some("0")),
            )],
            script: vec!["ALTER TABLE \"t\" ADD COLUMN \"c\" int NOT NULL DEFAULT 0".to_string()],
            batch: vec!["ALTER TABLE \"t\" ADD COLUMN \"c\" int NOT NULL DEFAULT 0".to_string()],
            note: None,
        };
        assert_eq!(
            serde_json::to_value(&plan).unwrap(),
            serde_json::json!({
                "dialect": "postgres",
                "changes": [{
                    "kind": "add", "object": "column", "name": "c",
                    "source": "int，NOT NULL，DEFAULT 0", "target": "",
                    "statement": "ALTER TABLE \"t\" ADD COLUMN \"c\" int NOT NULL DEFAULT 0"
                }],
                "script": ["ALTER TABLE \"t\" ADD COLUMN \"c\" int NOT NULL DEFAULT 0"],
                "batch": ["ALTER TABLE \"t\" ADD COLUMN \"c\" int NOT NULL DEFAULT 0"],
            })
        );
        // 不认识的标签、缺字段的操作都读不进来
        assert!(serde_json::from_str::<AlterOp>("{\"op\": \"rename_table\"}").is_err());
        assert!(serde_json::from_str::<AlterOp>("{\"op\": \"drop_column\"}").is_err());
    }

    /// PostgreSQL 上每种改动都做得到：语句、次序、这一次交给闸门的批次。
    #[test]
    fn postgres_does_every_kind_of_change() {
        let structure = users();
        let catalog = [("shop.parents".to_string(), vec!["id".to_string()])];
        let plan = plan(
            &context(Dialect::Postgres, &structure, &catalog),
            &[
                add("email", "varchar(255)", false, Some("'none'")),
                AlterOp::DropIndex {
                    name: "users_by_score".to_string(),
                },
                AlterOp::ModifyColumn {
                    name: "score".to_string(),
                    declared_type: Some("bigint".to_string()),
                    nullable: Some(false),
                    default: Some(DefaultChange::Set("0".to_string())),
                },
                AlterOp::ModifyColumn {
                    name: "note".to_string(),
                    declared_type: None,
                    nullable: None,
                    default: Some(DefaultChange::Drop),
                },
                AlterOp::AddIndex {
                    name: Some("by_email".to_string()),
                    unique: true,
                    columns: vec!["email".to_string()],
                },
                AlterOp::AddIndex {
                    name: None,
                    unique: false,
                    columns: vec!["score".to_string(), "parent_id".to_string()],
                },
                AlterOp::DropColumn {
                    name: "legacy".to_string(),
                },
                AlterOp::AddForeignKey {
                    column: "parent_id".to_string(),
                    references_table: "shop.parents".to_string(),
                    references_column: Some("id".to_string()),
                },
            ],
        )
        .unwrap();
        assert_eq!(
            outline(&plan),
            vec![
                "Column Add email => ALTER TABLE \"public\".\"users\" ADD COLUMN \"email\" varchar(255) NOT NULL DEFAULT 'none'",
                "Column Modify score => ALTER TABLE \"public\".\"users\" ALTER COLUMN \"score\" TYPE bigint",
                "Column Modify score => ALTER TABLE \"public\".\"users\" ALTER COLUMN \"score\" SET NOT NULL",
                "Column Modify score => ALTER TABLE \"public\".\"users\" ALTER COLUMN \"score\" SET DEFAULT 0",
                // note 现在没有默认值：去掉默认值不算改动
                "Column Remove legacy => ALTER TABLE \"public\".\"users\" DROP COLUMN \"legacy\"",
                "Index Add by_email => CREATE UNIQUE INDEX \"by_email\" ON \"public\".\"users\" (\"email\")",
                "Index Add users_score_parent_id_idx => CREATE INDEX \"users_score_parent_id_idx\" ON \"public\".\"users\" (\"score\", \"parent_id\")",
                "Index Remove users_by_score => DROP INDEX \"users_by_score\"",
                "ForeignKey Add parent_id => ALTER TABLE \"public\".\"users\" ADD CONSTRAINT \"users_parent_id_fkey\" FOREIGN KEY (\"parent_id\") REFERENCES \"shop\".\"parents\" (\"id\")",
            ]
        );
        assert_eq!(
            plan.script,
            vec![
                "DROP INDEX \"users_by_score\"",
                "ALTER TABLE \"public\".\"users\" DROP COLUMN \"legacy\"",
                "ALTER TABLE \"public\".\"users\" ADD COLUMN \"email\" varchar(255) NOT NULL DEFAULT 'none'",
                "ALTER TABLE \"public\".\"users\" ALTER COLUMN \"score\" TYPE bigint",
                "ALTER TABLE \"public\".\"users\" ALTER COLUMN \"score\" SET NOT NULL",
                "ALTER TABLE \"public\".\"users\" ALTER COLUMN \"score\" SET DEFAULT 0",
                "CREATE UNIQUE INDEX \"by_email\" ON \"public\".\"users\" (\"email\")",
                "CREATE INDEX \"users_score_parent_id_idx\" ON \"public\".\"users\" (\"score\", \"parent_id\")",
                "ALTER TABLE \"public\".\"users\" ADD CONSTRAINT \"users_parent_id_fkey\" FOREIGN KEY (\"parent_id\") REFERENCES \"shop\".\"parents\" (\"id\")",
            ]
        );
        assert_eq!(plan.batch, plan.script, "PostgreSQL 上全部语句一个事务");
        assert!(plan.note.is_none(), "{:?}", plan.note);
    }

    /// MySQL / MariaDB：只带着类型、可空的列用 `MODIFY COLUMN` 改；这一批只交第一条。
    #[test]
    fn mysql_rewrites_a_plain_column_and_proposes_one_statement_at_a_time() {
        let structure = users();
        let catalog: Vec<(String, Vec<String>)> =
            vec![("shop.parents".to_string(), vec!["id".to_string()])];
        let made = plan(
            &context(Dialect::Mysql, &structure, &catalog),
            &[
                add("email", "varchar(255)", false, None),
                AlterOp::ModifyColumn {
                    name: "score".to_string(),
                    declared_type: Some("bigint".to_string()),
                    nullable: Some(false),
                    default: None,
                },
                AlterOp::ModifyColumn {
                    name: "note".to_string(),
                    declared_type: None,
                    nullable: None,
                    default: Some(DefaultChange::Set("'x'".to_string())),
                },
                AlterOp::AddIndex {
                    name: None,
                    unique: true,
                    columns: vec!["email".to_string()],
                },
            ],
        )
        .unwrap();
        assert_eq!(
            made.script,
            vec![
                "ALTER TABLE `shop`.`users` ADD COLUMN `email` varchar(255) NOT NULL",
                "ALTER TABLE `shop`.`users` MODIFY COLUMN `score` bigint NOT NULL",
                "ALTER TABLE `shop`.`users` ALTER COLUMN `note` SET DEFAULT 'x'",
                "CREATE UNIQUE INDEX `users_email_idx` ON `shop`.`users` (`email`)",
            ]
        );
        assert_eq!(made.batch, made.script[..1], "MySQL 一次只执行第一条");
        assert_eq!(
            made.note.as_deref(),
            Some("MySQL / MariaDB 上每一条结构变更都会自己提交，一次只执行一条：这一次是排在最前面的那一条，执行完请关掉对话框重新打开，按新的结构再做下一条（共 4 条）")
        );
        // 一处改动与现状一样时不拼语句：没有可以执行的语句，预览是一份空计划（评估那一步才拒绝）
        let same = plan(
            &context(Dialect::Mysql, &structure, &catalog),
            &[AlterOp::ModifyColumn {
                name: "note".to_string(),
                declared_type: None,
                nullable: Some(true),
                default: None,
            }],
        );
        let same = same.unwrap();
        assert!(same.script.is_empty() && same.batch.is_empty(), "{same:?}");
        assert!(
            same.note
                .as_deref()
                .unwrap_or("")
                .contains("没有可以执行的语句"),
            "{:?}",
            same.note
        );
    }

    /// MySQL / MariaDB 的自增列改类型：定义重写时自增照旧带着，只能 NOT NULL（要它可空的那一处只列出来、不拼）。
    #[test]
    fn mysql_keeps_auto_increment_and_never_makes_that_column_nullable() {
        let mut structure = users();
        structure.columns[0].extras = Some(crate::drivers::ColumnExtras {
            auto_increment: true,
            on_update: false,
            default_generated: false,
            comment: false,
            collation: None,
        });
        let made = plan(
            &context(Dialect::Mysql, &structure, &[]),
            &[AlterOp::ModifyColumn {
                name: "id".to_string(),
                declared_type: Some("bigint".to_string()),
                nullable: Some(true),
                default: None,
            }],
        )
        .unwrap();
        assert_eq!(
            made.script,
            vec!["ALTER TABLE `shop`.`users` MODIFY COLUMN `id` bigint NOT NULL AUTO_INCREMENT"]
        );
        assert_eq!(
            outline(&made),
            vec![
                "Column Modify id => ALTER TABLE `shop`.`users` MODIFY COLUMN `id` bigint NOT NULL AUTO_INCREMENT",
                "Column Modify id => ✗ 自增列只能 NOT NULL，这一处不改",
            ]
        );
    }

    /// SQLite 上做不了的改动照样列出来、写明原因，不生成语句。
    #[test]
    fn sqlite_lists_what_it_cannot_do_without_a_statement() {
        let structure = users();
        let catalog: Vec<(String, Vec<String>)> =
            vec![("parents".to_string(), vec!["id".to_string()])];
        let plan = plan(
            &context(Dialect::Sqlite, &structure, &catalog),
            &[
                add("email", "TEXT", false, Some("''")),
                AlterOp::ModifyColumn {
                    name: "score".to_string(),
                    declared_type: Some("BIGINT".to_string()),
                    nullable: Some(false),
                    default: None,
                },
                AlterOp::AddForeignKey {
                    column: "parent_id".to_string(),
                    references_table: "parents".to_string(),
                    references_column: Some("id".to_string()),
                },
                AlterOp::DropColumn {
                    name: "note".to_string(),
                },
            ],
        )
        .unwrap();
        assert_eq!(
            outline(&plan),
            vec![
                "Column Add email => ALTER TABLE \"users\" ADD COLUMN \"email\" TEXT NOT NULL DEFAULT ''",
                "Column Modify score => ✗ SQLite 不能直接改列的类型（要重建表）；请在 SQL 编辑器里自己写",
                "Column Modify score => ✗ SQLite 不能直接改列的可空（要重建表）；请在 SQL 编辑器里自己写",
                "Column Remove note => ALTER TABLE \"users\" DROP COLUMN \"note\"",
                "ForeignKey Add parent_id => ✗ SQLite 不能给已有的表加外键（要重建表）；请在 SQL 编辑器里自己写",
            ]
        );
        assert_eq!(
            plan.script,
            vec![
                "ALTER TABLE \"users\" DROP COLUMN \"note\"",
                "ALTER TABLE \"users\" ADD COLUMN \"email\" TEXT NOT NULL DEFAULT ''",
            ]
        );
        assert_eq!(plan.batch, plan.script);
        assert!(
            plan.note
                .as_deref()
                .unwrap_or("")
                .contains("有 3 处在这种数据库上做不了"),
            "{:?}",
            plan.note
        );
    }

    /// 输入不对就在拼语句之前拒绝：名字、索引的列、依赖、外键、重复的操作、空的操作。
    #[test]
    fn bad_requests_are_refused_before_any_statement_is_built() {
        let structure = users();
        let check = |ops: &[AlterOp], expected: &str| {
            for dialect in [Dialect::Sqlite, Dialect::Mysql, Dialect::Postgres] {
                refused(dialect, &structure, ops, expected);
            }
        };
        check(&[], "没有要做的改动");
        let too_many = vec![add("c", "int", true, None); MAX_OPS + 1];
        check(&too_many, "一次最多做 100 处改动");
        // 名字
        check(&[add("", "int", true, None)], "列名不能是空的");
        check(&[add(" c ", "int", true, None)], "首尾不能带着空白");
        check(&[add("a\nb", "int", true, None)], "控制字符");
        check(&[add("NAME", "int", true, None)], "已经是这张表的列");
        check(
            &[add("c", "int", true, None), add("C", "int", true, None)],
            "已经是这张表的列",
        );
        refused(
            Dialect::Postgres,
            &structure,
            &[add(&"长".repeat(22), "int", true, None)],
            "列名不能超过 63 字节（现在是 66）",
        );
        refused(
            Dialect::Mysql,
            &structure,
            &[add(&"长".repeat(65), "int", true, None)],
            "列名不能超过 64 个字符（现在是 65）",
        );
        // 类型、默认值
        check(&[add("c", "   ", true, None)], "要写类型");
        check(
            &[add("c", &"a".repeat(MAX_TYPE_CHARS + 1), true, None)],
            "类型名不能超过 120",
        );
        check(
            &[add("c", "int", true, Some("0\n"))],
            "默认值里不能有换行或控制字符",
        );
        check(
            &[add(
                "c",
                "int",
                true,
                Some(&"x".repeat(MAX_DEFAULT_CHARS + 1)),
            )],
            "默认值不能超过 500 个字符",
        );
        // 删列
        check(
            &[AlterOp::DropColumn {
                name: "nope".to_string(),
            }],
            "不是这张表的列",
        );
        check(
            &[AlterOp::DropColumn {
                name: "id".to_string(),
            }],
            "主键里的列",
        );
        check(
            &[AlterOp::DropColumn {
                name: "score".to_string(),
            }],
            "索引「users_by_score」用到了「score」：要先删掉这个索引，再删这一列",
        );
        let with_key = TableStructure {
            foreign_keys: vec![ForeignKey {
                column: "parent_id".to_string(),
                references_table: "shop.parents".to_string(),
                references_column: None,
            }],
            ..users()
        };
        for dialect in [Dialect::Sqlite, Dialect::Mysql, Dialect::Postgres] {
            refused(
                dialect,
                &with_key,
                &[AlterOp::DropColumn {
                    name: "parent_id".to_string(),
                }],
                "上有外键：这里删不了外键，也就删不了这一列",
            );
        }
        // 先删索引再删列就行
        plan(
            &context(Dialect::Postgres, &structure, &[]),
            &[
                AlterOp::DropIndex {
                    name: "users_by_score".to_string(),
                },
                AlterOp::DropColumn {
                    name: "score".to_string(),
                },
            ],
        )
        .unwrap();
        // 改列
        let drop_note = AlterOp::DropColumn {
            name: "note".to_string(),
        };
        let modify = |name: &str, default: Option<DefaultChange>| AlterOp::ModifyColumn {
            name: name.to_string(),
            declared_type: None,
            nullable: None,
            default,
        };
        check(&[modify("score", None)], "没有写「score」要改什么");
        check(
            &[AlterOp::ModifyColumn {
                name: "score".to_string(),
                declared_type: Some("   ".to_string()),
                nullable: None,
                default: None,
            }],
            "「score」的类型不能是空的",
        );
        check(
            &[AlterOp::ModifyColumn {
                name: "score".to_string(),
                declared_type: Some("a".repeat(MAX_TYPE_CHARS + 1)),
                nullable: None,
                default: None,
            }],
            "类型名不能超过 120",
        );
        check(
            &[
                modify("score", Some(DefaultChange::Set("1".to_string()))),
                modify(
                    "score",
                    Some(DefaultChange::Set("x".repeat(MAX_DEFAULT_CHARS + 1))),
                ),
            ],
            "默认值不能超过 500 个字符",
        );
        check(
            &[modify("nope", Some(DefaultChange::Drop))],
            "不是这张表的列",
        );
        check(
            &[modify("score", Some(DefaultChange::Set("  ".to_string())))],
            "默认值不能是空的：去掉默认值请选「没有默认值」",
        );
        for dialect in [Dialect::Mysql, Dialect::Postgres] {
            refused(
                dialect,
                &structure,
                &[
                    modify(
                        "score",
                        Some(DefaultChange::Set("bigint, DROP COLUMN x".to_string())),
                    ),
                    drop_note.clone(),
                ],
                "对不上",
            );
        }
        let mut generated = users();
        generated.columns[3].generated = true;
        refused(
            Dialect::Postgres,
            &generated,
            &[modify("note", Some(DefaultChange::Drop))],
            "是生成列",
        );
        // 索引
        let new_index = |name: Option<&str>, columns: &[&str]| AlterOp::AddIndex {
            name: name.map(str::to_string),
            unique: false,
            columns: columns.iter().map(|one| (*one).to_string()).collect(),
        };
        check(&[new_index(None, &[])], "索引至少要有一列");
        check(&[new_index(None, &["nope"])], "「nope」不是这张表的列");
        check(
            &[new_index(Some("a\nb"), &["score"])],
            "索引名里不能有控制字符",
        );
        // 名字是空的或只有空白，等于没起：按表和列另起一个（与界面上把名字留空是同一回事）
        let auto = plan(
            &context(Dialect::Postgres, &structure, &[]),
            &[new_index(Some("  "), &["score"])],
        )
        .unwrap();
        assert_eq!(auto.changes[0].name, "users_score_idx", "{auto:?}");
        check(
            &[new_index(None, &["score", "score"])],
            "索引里「score」出现了两次",
        );
        let wide: Vec<String> = (0..MAX_INDEX_COLUMNS + 1)
            .map(|at| format!("c{at}"))
            .collect();
        let wide: Vec<&str> = wide.iter().map(String::as_str).collect();
        check(&[new_index(Some("too_wide"), &wide)], "一个索引最多 16 列");
        // 恰好 16 列可以（列都得在表上）
        let mut wide_table = users();
        wide_table.columns = (0..MAX_INDEX_COLUMNS)
            .map(|at| column(&format!("c{at}"), "int", true, None))
            .collect();
        plan(
            &context(Dialect::Postgres, &wide_table, &[]),
            &[new_index(Some("sixteen"), &wide[..MAX_INDEX_COLUMNS])],
        )
        .unwrap();
        check(
            &[new_index(Some("USERS_BY_SCORE"), &["score"])],
            "索引名「USERS_BY_SCORE」已经被占用了，换一个名字",
        );
        check(
            &[
                new_index(Some("new_one"), &["score"]),
                AlterOp::AddIndex {
                    name: Some("new_one".to_string()),
                    unique: true,
                    columns: vec!["note".to_string()],
                },
            ],
            "索引名「new_one」已经被占用了，换一个名字",
        );
        // 这一批里删掉的索引，名字可以接着用
        plan(
            &context(Dialect::Postgres, &structure, &[]),
            &[
                AlterOp::DropIndex {
                    name: "users_by_score".to_string(),
                },
                AlterOp::AddIndex {
                    name: Some("users_by_score".to_string()),
                    unique: true,
                    columns: vec!["score".to_string()],
                },
            ],
        )
        .unwrap();
        check(
            &[AlterOp::DropIndex {
                name: "users_pkey".to_string(),
            }],
            "主键的索引这里删不了",
        );
        check(
            &[AlterOp::DropIndex {
                name: "nope".to_string(),
            }],
            "没有叫「nope」的索引",
        );
        check(
            &[
                AlterOp::DropIndex {
                    name: "users_by_score".to_string(),
                },
                AlterOp::DropIndex {
                    name: "users_by_score".to_string(),
                },
            ],
            "索引「users_by_score」在这一批里删了两次",
        );
        // 外键
        let key = |table: &str, column: Option<&str>| AlterOp::AddForeignKey {
            column: "parent_id".to_string(),
            references_table: table.to_string(),
            references_column: column.map(str::to_string),
        };
        check(
            &[key("shop.nowhere", None)],
            "这条连接上没有叫「shop.nowhere」的表",
        );
        check(&[key("shop.parents", Some("nope"))], "里没有叫「nope」的列");
        check(
            &[AlterOp::AddForeignKey {
                column: "nope".to_string(),
                references_table: "shop.parents".to_string(),
                references_column: Some("id".to_string()),
            }],
            "「nope」不是这张表的列",
        );
        // 这一批里要删的列：索引、外键都不能再指到它上面（说清楚是要删，不是不在表上）
        let drop_note = AlterOp::DropColumn {
            name: "note".to_string(),
        };
        check(
            &[drop_note.clone(), new_index(Some("on_gone"), &["note"])],
            "「note」在这一批里要删：删掉的列上加不了索引和外键",
        );
        check(
            &[
                AlterOp::AddForeignKey {
                    column: "note".to_string(),
                    references_table: "shop.parents".to_string(),
                    references_column: Some("id".to_string()),
                },
                drop_note,
            ],
            "「note」在这一批里要删：删掉的列上加不了索引和外键",
        );
        refused(
            Dialect::Postgres,
            &with_key,
            &[key("shop.parents", Some("id"))],
            "「parent_id」上已经有外键了",
        );
        // 同一批里给一列加两个外键：拼出来是两句同名的约束，数据库会拒绝第二句，不如在这里就说清楚
        check(
            &[key("shop.parents", Some("id")), key("shop.parents", None)],
            "「parent_id」在这一批里加了两个外键",
        );
        // 同一批里互相矛盾的改动
        check(
            &[
                AlterOp::DropColumn {
                    name: "note".to_string(),
                },
                modify("note", Some(DefaultChange::Drop)),
            ],
            "在这一批里既要删又要改",
        );
        check(
            &[
                AlterOp::DropColumn {
                    name: "note".to_string(),
                },
                AlterOp::DropColumn {
                    name: "note".to_string(),
                },
            ],
            "在这一批里删了两次",
        );
        // 视图没有可以改的结构
        let view = TableStructure {
            kind: ObjectKind::View,
            ..users()
        };
        refused(
            Dialect::Postgres,
            &view,
            &[add("c", "int", true, None)],
            "只能修改表的结构",
        );
    }

    /// 一处改动连同它预期生成的语句（直接测复核用）。
    fn built(name: &str, statement: &str, expected: Expected) -> SchemaChange {
        SchemaChange {
            expected,
            ..schema::change(
                schema::ChangeKind::Modify,
                schema::DiffObject::Column,
                name,
                String::new(),
                String::new(),
                Some(statement.to_string()),
                None,
            )
        }
    }

    /// 拼出来的每一条语句都要过复核：恰好一句、恰好是那一个子句、与这一处改动说的事一模一样。
    /// 写法刁钻的类型名、默认值（多出一个子句、带上约束、夹一个默认值、带着子查询）在复核这一关被认出来，一条都不执行。
    #[test]
    fn statements_that_came_out_wrong_are_all_refused() {
        let structure = users();
        let review = "对不上";
        let build =
            |dialect: Dialect, ops: &[AlterOp]| plan(&context(dialect, &structure, &[]), ops);
        // 除了要试的那一处，再删一列：SQLite 上拼不出语句的改动只是列出来，得有别的语句才到得了复核这一关
        let drop_note = AlterOp::DropColumn {
            name: "note".to_string(),
        };
        for dialect in [Dialect::Mysql, Dialect::Postgres] {
            // 类型名里夹着别的东西
            for declared_type in [
                "int, DROP COLUMN score",
                "int UNIQUE",
                "int PRIMARY KEY",
                "int REFERENCES parents (id)",
                "int DEFAULT 7",
                "int DEFAULT (SELECT 1)",
                "int CHECK (1 = 1)",
                "int; DROP TABLE users",
                "int COLLATE \"C\"",
            ] {
                let ops = [add("c", declared_type, true, None), drop_note.clone()];
                let err = build(dialect, &ops).err().unwrap_or_else(|| {
                    panic!("{dialect:?} {declared_type:?}：这一条拼出来的语句不该通过复核")
                });
                assert!(
                    err.message.contains(review),
                    "{dialect:?} {declared_type:?}: {err}"
                );
            }
            // 类型名里夹着的东西恰好是一个默认值，而这一列本来就写了默认值：两个默认值，照样过不了
            let ops = [
                add("c", "int DEFAULT 7", false, Some("0")),
                drop_note.clone(),
            ];
            assert!(build(dialect, &ops).unwrap_err().message.contains(review));
            // 默认值里夹着别的东西
            for default in [
                "0) , DROP COLUMN score",
                "0; DROP TABLE users",
                "(SELECT 1)",
                "0, ADD COLUMN d int",
                "0) , DROP COLUMN score -- x",
                "1 IN (SELECT 1)",
                "EXISTS (SELECT 1)",
                // 函数、运算、转换里藏着子查询的，窗口函数，CASE：白名单只认参数也是值的普通函数调用
                "concat((SELECT 1), 'x')",
                "1 + (SELECT 1)",
                "CAST((SELECT 1) AS INT)",
                "row_number() OVER ()",
                "sum(id) FILTER (WHERE 1 = 1)",
                "count(DISTINCT id)",
                "count(id WHERE 1 = 1)",
                "(CASE WHEN 1 = 1 THEN 1 END)",
                "(1 IN (1, 2))",
                "CASE WHEN 1 = 1 THEN 1 ELSE 0 END",
            ] {
                let ops = [add("c", "int", true, Some(default)), drop_note.clone()];
                let err = build(dialect, &ops).err().unwrap_or_else(|| {
                    panic!("{dialect:?} {default:?}：这一条拼出来的语句不该通过复核")
                });
                assert!(
                    err.message.contains(review),
                    "{dialect:?} {default:?}: {err}"
                );
            }
            // 改类型、改默认值的语句同样复核
            for (declared_type, default) in [
                (Some("bigint, DROP COLUMN score".to_string()), None),
                (Some("bigint USING 1".to_string()), None),
                (
                    None,
                    Some(DefaultChange::Set("0) , DROP COLUMN score".to_string())),
                ),
                (None, Some(DefaultChange::Set("(SELECT 1)".to_string()))),
            ] {
                let ops = [
                    AlterOp::ModifyColumn {
                        name: "score".to_string(),
                        declared_type: declared_type.clone(),
                        nullable: None,
                        default: default.clone(),
                    },
                    drop_note.clone(),
                ];
                let err = build(dialect, &ops).err().unwrap_or_else(|| {
                    panic!("{dialect:?} {ops:?}：这一条拼出来的语句不该通过复核")
                });
                assert!(err.message.contains(review), "{dialect:?} {ops:?}: {err}");
            }
        }
        // MySQL 的可执行注释（`/*! … */`、带版本号的）：服务器会执行注释里的内容。解析器把它展开成真词元，
        // 夹在里面的东西复核照样看得见——卡片上的语句是什么、执行的就是什么
        for declared_type in ["int /*! DEFAULT 7 */", "int /*!50730 DEFAULT 7 */"] {
            let ops = [add("c", declared_type, true, None), drop_note.clone()];
            let err = build(Dialect::Mysql, &ops)
                .err()
                .unwrap_or_else(|| panic!("{declared_type:?}：这一条拼出来的语句不该通过复核"));
            assert!(err.message.contains(review), "{declared_type:?}: {err}");
        }
        // SQLite 的类型名是自由文本：拼语句那一步只认"一串名字加一对括号里的数字"的写法，别的不拼、只列出来；
        // 看着像类型名、其实是约束的（`int UNIQUE`、`int PRIMARY KEY`）拼了出来，由复核拦下
        for (declared_type, caught_by_review) in [
            ("int, DROP COLUMN score", false),
            ("int REFERENCES parents (id)", false),
            ("int DEFAULT 7", false),
            ("int DEFAULT (SELECT 1)", false),
            ("int CHECK (1 = 1)", false),
            ("int; DROP TABLE users", false),
            ("int COLLATE \"C\"", false),
            ("int UNIQUE", true),
            ("int PRIMARY KEY", true),
        ] {
            let ops = [add("c", declared_type, true, None), drop_note.clone()];
            let outcome = build(Dialect::Sqlite, &ops);
            if caught_by_review {
                let err = outcome.expect_err("该由复核拦下");
                assert!(err.message.contains(review), "{declared_type:?}: {err}");
            } else {
                let plan = outcome.unwrap();
                assert!(
                    plan.changes[0].statement.is_none() && plan.script.len() == 1,
                    "{declared_type:?}: {:?}",
                    plan.changes
                );
            }
        }
        // 括号套得比解析器肯解析的还深：解析不了，同样过不了
        let deep = format!("{}1{}", "(".repeat(40), ")".repeat(40));
        for dialect in [Dialect::Mysql, Dialect::Postgres] {
            let ops = [
                add("c", "int", true, Some(deep.as_str())),
                drop_note.clone(),
            ];
            let err = build(dialect, &ops)
                .err()
                .unwrap_or_else(|| panic!("{dialect:?}：括号嵌套太深的默认值不该通过复核"));
            assert!(err.message.contains(review), "{dialect:?}: {err}");
        }
        // SQLite 上默认值照样复核（默认值的原文不带引号地拼进去）
        for default in ["0) , DROP COLUMN score", "0) , DROP COLUMN score -- x"] {
            let ops = [add("c", "int", true, Some(default)), drop_note.clone()];
            let err = build(Dialect::Sqlite, &ops).expect_err("该由复核拦下");
            assert!(err.message.contains(review), "{default:?}: {err}");
        }

        // `reviewed` 自己：恰好一句、与预期的形状一模一样才通过
        let column = Expected::AddColumn {
            nullable: true,
            default: false,
        };
        let not_null = Expected::AddColumn {
            nullable: false,
            default: false,
        };
        let with_default = Expected::AddColumn {
            nullable: false,
            default: true,
        };
        for (dialect, table, name, sql, expected, okay) in [
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" int", column, true),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" int NOT NULL", not_null, true),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" int NOT NULL DEFAULT 0", with_default, true),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" int DEFAULT 0", with_default, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" int NOT NULL", with_default, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" int NOT NULL NOT NULL", not_null, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" int NOT NULL DEFAULT 0 DEFAULT 1", with_default, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" timestamp(6) with time zone NOT NULL DEFAULT now()", with_default, true),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" text[]", column, true),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" public.\"My Type\" NOT NULL", not_null, true),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" int DEFAULT ''::character varying", Expected::AddColumn { nullable: true, default: true }, true),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" int DEFAULT (SELECT 1)", Expected::AddColumn { nullable: true, default: true }, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" int UNIQUE", column, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" int CONSTRAINT x UNIQUE", column, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" int REFERENCES \"o\" (\"id\")", column, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" text COLLATE \"C\"", column, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" int, DROP COLUMN \"x\"", column, false),
            // 列名、表名与这一处改动说的不一样
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"d\" int", column, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"u\" ADD COLUMN \"c\" int", column, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"t\" ADD COLUMN \"c\" int", column, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ALTER COLUMN \"c\" TYPE bigint", Expected::AlterColumnType, true),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ALTER COLUMN \"c\" TYPE bigint USING 1", Expected::AlterColumnType, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ALTER COLUMN \"c\" SET NOT NULL", Expected::AlterColumnNotNull, true),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ALTER COLUMN \"c\" DROP NOT NULL", Expected::AlterColumnNullable, true),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ALTER COLUMN \"c\" DROP NOT NULL", Expected::AlterColumnNotNull, false),
            // 改的是别的列
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ALTER COLUMN \"d\" TYPE bigint", Expected::AlterColumnType, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ALTER COLUMN \"d\" SET NOT NULL", Expected::AlterColumnNotNull, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ALTER COLUMN \"d\" SET DEFAULT 'x'", Expected::AlterColumnDefault, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ALTER COLUMN \"d\" DROP DEFAULT", Expected::AlterColumnNoDefault, false),
            // 带着名字的约束 / 默认值
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD COLUMN \"c\" int CONSTRAINT \"x\" DEFAULT 7", Expected::AddColumn { nullable: true, default: true }, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ALTER COLUMN \"c\" SET DEFAULT 'x'", Expected::AlterColumnDefault, true),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ALTER COLUMN \"c\" SET DEFAULT ''::character varying", Expected::AlterColumnDefault, true),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ALTER COLUMN \"c\" DROP DEFAULT", Expected::AlterColumnNoDefault, true),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" DROP COLUMN \"c\"", Expected::DropColumn, true),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" DROP COLUMN \"c\" CASCADE", Expected::DropColumn, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" DROP COLUMN IF EXISTS \"c\"", Expected::DropColumn, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE IF EXISTS \"s\".\"t\" DROP COLUMN \"c\"", Expected::DropColumn, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE ONLY \"s\".\"t\" DROP COLUMN \"c\"", Expected::DropColumn, false),
            (Dialect::Postgres, "\"s\".\"t\"", "u", "ALTER TABLE \"s\".\"t\" DROP CONSTRAINT \"u\"", Expected::DropConstraint, true),
            (Dialect::Postgres, "\"s\".\"t\"", "u", "ALTER TABLE \"s\".\"t\" DROP CONSTRAINT \"v\"", Expected::DropConstraint, false),
            (Dialect::Postgres, "\"s\".\"t\"", "u", "ALTER TABLE \"s\".\"t\" DROP CONSTRAINT IF EXISTS \"u\"", Expected::DropConstraint, false),
            (Dialect::Postgres, "\"s\".\"t\"", "u", "ALTER TABLE \"s\".\"t\" DROP CONSTRAINT \"u\" CASCADE", Expected::DropConstraint, false),
            (Dialect::Postgres, "\"s\".\"t\"", "s.i", "DROP INDEX \"s\".\"i\"", Expected::DropIndex, true),
            (Dialect::Postgres, "\"s\".\"t\"", "s.i", "DROP INDEX IF EXISTS \"s\".\"i\"", Expected::DropIndex, false),
            (Dialect::Postgres, "\"s\".\"t\"", "s.i", "DROP INDEX \"s\".\"i\" CASCADE", Expected::DropIndex, false),
            (Dialect::Postgres, "\"s\".\"t\"", "s.i", "DROP INDEX \"s\".\"j\"", Expected::DropIndex, false),
            (Dialect::Postgres, "\"s\".\"t\"", "s.i", "DROP INDEX \"s\".\"i\" RESTRICT", Expected::DropIndex, false),
            (Dialect::Postgres, "\"s\".\"t\"", "s.i", "DROP INDEX \"s\".\"i\" PURGE", Expected::DropIndex, false),
            (Dialect::Postgres, "\"s\".\"t\"", "s.i", "DROP INDEX \"s\".\"i\", \"s\".\"j\"", Expected::DropIndex, false),
            (Dialect::Postgres, "\"s\".\"t\"", "s.i", "DROP TABLE \"s\".\"t\"", Expected::DropIndex, false),
            (Dialect::Postgres, "\"s\".\"t\"", "i", "CREATE UNIQUE INDEX \"i\" ON \"s\".\"t\" (\"a\", \"b\")", Expected::CreateIndex { unique: true, columns: 2 }, true),
            (Dialect::Postgres, "\"s\".\"t\"", "i", "CREATE INDEX \"i\" ON \"s\".\"t\" (\"a\", \"b\")", Expected::CreateIndex { unique: false, columns: 2 }, true),
            (Dialect::Postgres, "\"s\".\"t\"", "i", "CREATE INDEX \"i\" ON \"s\".\"t\" (\"a\", \"b\")", Expected::CreateIndex { unique: true, columns: 2 }, false),
            (Dialect::Postgres, "\"s\".\"t\"", "i", "CREATE UNIQUE INDEX \"i\" ON \"s\".\"t\" (\"a\")", Expected::CreateIndex { unique: true, columns: 2 }, false),
            (Dialect::Postgres, "\"s\".\"t\"", "i", "CREATE INDEX IF NOT EXISTS \"i\" ON \"s\".\"t\" (\"a\", \"b\")", Expected::CreateIndex { unique: false, columns: 2 }, false),
            (Dialect::Postgres, "\"s\".\"t\"", "i", "CREATE INDEX \"i\" ON \"s\".\"t\" (lower(\"a\"), \"b\")", Expected::CreateIndex { unique: false, columns: 2 }, false),
            (Dialect::Postgres, "\"s\".\"t\"", "i", "CREATE INDEX \"i\" ON \"s\".\"t\" (\"a\" DESC, \"b\")", Expected::CreateIndex { unique: false, columns: 2 }, false),
            (Dialect::Postgres, "\"s\".\"t\"", "i", "CREATE INDEX \"j\" ON \"s\".\"t\" (\"a\", \"b\")", Expected::CreateIndex { unique: false, columns: 2 }, false),
            (Dialect::Postgres, "\"s\".\"t\"", "i", "CREATE INDEX \"i\" ON \"s\".\"u\" (\"a\", \"b\")", Expected::CreateIndex { unique: false, columns: 2 }, false),
            (Dialect::Postgres, "\"s\".\"t\"", "i", "CREATE INDEX \"i\" ON \"s\".\"t\" (\"a\", \"b\") WHERE \"a\" > 1", Expected::CreateIndex { unique: false, columns: 2 }, false),
            (Dialect::Postgres, "\"s\".\"t\"", "i", "CREATE INDEX \"i\" ON \"s\".\"t\" (\"a\", \"b\") INCLUDE (\"c\")", Expected::CreateIndex { unique: false, columns: 2 }, false),
            (Dialect::Postgres, "\"s\".\"t\"", "i", "CREATE INDEX \"i\" ON \"s\".\"t\" (\"a\", \"b\") WITH (fillfactor = 70)", Expected::CreateIndex { unique: false, columns: 2 }, false),
            (Dialect::Postgres, "\"s\".\"t\"", "i", "CREATE INDEX CONCURRENTLY \"i\" ON \"s\".\"t\" (\"a\", \"b\")", Expected::CreateIndex { unique: false, columns: 2 }, false),
            (Dialect::Postgres, "\"s\".\"t\"", "i", "CREATE INDEX \"i\" ON \"s\".\"t\" (\"a\", \"b\") NULLS NOT DISTINCT", Expected::CreateIndex { unique: false, columns: 2 }, false),
            (Dialect::Postgres, "\"s\".\"t\"", "i", "CREATE INDEX \"i\" ON \"s\".\"t\" (\"a\" text_pattern_ops, \"b\")", Expected::CreateIndex { unique: false, columns: 2 }, false),
            (Dialect::Postgres, "\"s\".\"t\"", "i", "CREATE INDEX \"i\" ON \"s\".\"t\" (\"a\" NULLS FIRST, \"b\")", Expected::CreateIndex { unique: false, columns: 2 }, false),
            (Dialect::Postgres, "\"s\".\"t\"", "i", "CREATE INDEX \"i\" ON \"s\".\"t\" USING hash (\"a\", \"b\")", Expected::CreateIndex { unique: false, columns: 2 }, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD CONSTRAINT \"k\" FOREIGN KEY (\"c\") REFERENCES \"s\".\"o\" (\"id\")", Expected::AddForeignKey, true),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD CONSTRAINT \"k\" FOREIGN KEY (\"c\") REFERENCES \"s\".\"o\"", Expected::AddForeignKey, true),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD CONSTRAINT \"k\" FOREIGN KEY (\"c\") REFERENCES \"s\".\"o\" (\"id\") ON DELETE CASCADE", Expected::AddForeignKey, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD CONSTRAINT \"k\" FOREIGN KEY (\"c\", \"d\") REFERENCES \"s\".\"o\" (\"id\", \"x\")", Expected::AddForeignKey, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD CONSTRAINT \"k\" UNIQUE (\"c\")", Expected::AddForeignKey, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD CONSTRAINT \"k\" FOREIGN KEY (\"c\") REFERENCES \"s\".\"o\" (\"id\") NOT VALID", Expected::AddForeignKey, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD CONSTRAINT \"k\" FOREIGN KEY (\"c\") REFERENCES \"s\".\"o\" (\"id\") MATCH FULL", Expected::AddForeignKey, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD CONSTRAINT \"k\" FOREIGN KEY (\"c\") REFERENCES \"s\".\"o\" (\"id\") ON UPDATE CASCADE", Expected::AddForeignKey, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" ADD CONSTRAINT \"k\" FOREIGN KEY (\"c\") REFERENCES \"s\".\"o\" (\"id\") DEFERRABLE INITIALLY DEFERRED", Expected::AddForeignKey, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" RENAME TO \"u\"", Expected::AlterColumnType, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "DROP TABLE \"s\".\"t\"", Expected::DropColumn, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "SELECT 1", Expected::AlterColumnType, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "ALTER TABLE \"s\".\"t\" DROP COLUMN \"c\"; DROP TABLE \"s\".\"t\"", Expected::DropColumn, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "not sql at all", Expected::AlterColumnType, false),
            (Dialect::Postgres, "\"s\".\"t\"", "c", "", Expected::AlterColumnType, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ADD COLUMN `c` VARCHAR(10) NOT NULL DEFAULT 'a''b'", with_default, true),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ADD COLUMN `c` INT UNSIGNED", column, true),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ADD COLUMN `c` VARCHAR(10) DEFAULT 'a''b'", Expected::AddColumn { nullable: true, default: true }, true),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ADD COLUMN `c` INT DEFAULT '7'", Expected::AddColumn { nullable: true, default: true }, true),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ADD COLUMN `c` INT AFTER `x`", column, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ADD COLUMN `c` INT FIRST", column, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ADD COLUMN `c` INT AUTO_INCREMENT", column, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ADD COLUMN `c` INT UNIQUE", column, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ADD COLUMN `c` INT COMMENT 'x'", column, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ADD COLUMN `c` INT ON UPDATE CURRENT_TIMESTAMP", column, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ADD COLUMN `c` INT CHARACTER SET utf8mb4", column, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ADD COLUMN `c` INT REFERENCES `o`(`id`)", column, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ADD COLUMN `c` INT GENERATED ALWAYS AS (1+1)", column, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ADD COLUMN IF NOT EXISTS `c` INT", column, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE IF EXISTS `d`.`t` ADD COLUMN `c` INT", column, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ADD COLUMN `c` INT DEFAULT 0, DROP COLUMN `x`", with_default, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ADD COLUMN `c` INT DEFAULT 0", column, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` MODIFY COLUMN `c` BIGINT NOT NULL AUTO_INCREMENT", Expected::ModifyColumn { auto_increment: true }, true),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` MODIFY COLUMN `c` BIGINT NOT NULL", Expected::ModifyColumn { auto_increment: true }, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` MODIFY COLUMN `c` BIGINT UNSIGNED NULL", Expected::ModifyColumn { auto_increment: false }, true),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` MODIFY COLUMN `c` BIGINT NULL AUTO_INCREMENT", Expected::ModifyColumn { auto_increment: false }, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` MODIFY COLUMN `c` VARCHAR(20) NOT NULL DEFAULT 'x'", Expected::ModifyColumn { auto_increment: false }, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` MODIFY COLUMN `c` VARCHAR(20) NOT NULL COMMENT 'x'", Expected::ModifyColumn { auto_increment: false }, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` MODIFY COLUMN `c` VARCHAR(20) NULL NULL", Expected::ModifyColumn { auto_increment: false }, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` MODIFY COLUMN `c` VARCHAR(20) AUTO_INCREMENT", Expected::ModifyColumn { auto_increment: true }, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` MODIFY COLUMN `c` BIGINT NOT NULL AUTO_INCREMENT AUTO_INCREMENT", Expected::ModifyColumn { auto_increment: true }, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` MODIFY COLUMN `c` BIGINT NULL AFTER `x`", Expected::ModifyColumn { auto_increment: false }, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` MODIFY COLUMN `d` BIGINT NULL", Expected::ModifyColumn { auto_increment: false }, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ALTER COLUMN `d` SET DEFAULT 'x'", Expected::AlterColumnDefault, false),
            (Dialect::Mysql, "`d`.`t`", "i", "CREATE INDEX `i` ON `d`.`u` (`a`, `b`)", Expected::CreateIndex { unique: false, columns: 2 }, false),
            (Dialect::Mysql, "`d`.`t`", "i", "CREATE INDEX `i` ON `d`.`t` (`a`, `b`) USING HASH", Expected::CreateIndex { unique: false, columns: 2 }, false),
            (Dialect::Mysql, "`d`.`t`", "i", "CREATE INDEX `i` ON `d`.`t` (`a` DESC, `b`)", Expected::CreateIndex { unique: false, columns: 2 }, false),
            (Dialect::Mysql, "`d`.`t`", "i", "CREATE INDEX `i` ON `d`.`t` ((`a` + 1), `b`)", Expected::CreateIndex { unique: false, columns: 2 }, false),
            (Dialect::Mysql, "`d`.`t`", "i", "DROP INDEX `i` ON `d`.`t`", Expected::DropIndexOnTable, false),
            // MySQL 的 `DROP INDEX 名 ON 表` 是另一条语句：迁移脚本这条路只认不带表名的那一种
            (Dialect::Mysql, "`d`.`t`", "i", "DROP INDEX `i` ON `d`.`t`", Expected::DropIndex, false),
            (Dialect::Mysql, "`d`.`t`", "j", "DROP INDEX `i` ON `d`.`t`", Expected::DropIndex, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ALTER COLUMN `c` SET DEFAULT 'x'", Expected::AlterColumnDefault, true),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ALTER COLUMN `c` SET DEFAULT 'x'", Expected::AlterColumnType, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ALTER COLUMN `c` SET DEFAULT (uuid())", Expected::AlterColumnDefault, true),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ALTER COLUMN `c` DROP DEFAULT", Expected::AlterColumnNoDefault, true),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ALTER COLUMN `c` SET NOT NULL", Expected::AlterColumnNotNull, true),
            (Dialect::Mysql, "`d`.`t`", "i", "ALTER TABLE `d`.`t` DROP INDEX `i`", Expected::DropIndexOnTable, true),
            (Dialect::Mysql, "`d`.`t`", "i", "ALTER TABLE `d`.`t` DROP INDEX `j`", Expected::DropIndexOnTable, false),
            (Dialect::Mysql, "`d`.`t`", "i", "ALTER TABLE `d`.`t` DROP INDEX `i`", Expected::DropIndex, false),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` DROP COLUMN `c`", Expected::DropColumn, true),
            (Dialect::Mysql, "`d`.`t`", "c", "ALTER TABLE `d`.`t` ADD CONSTRAINT `k` FOREIGN KEY (`c`) REFERENCES `d`.`o` (`id`)", Expected::AddForeignKey, true),
            (Dialect::Mysql, "`d`.`t`", "i", "CREATE UNIQUE INDEX `i` ON `d`.`t` (`a`, `b`)", Expected::CreateIndex { unique: true, columns: 2 }, true),
            (Dialect::Mysql, "`d`.`t`", "i", "CREATE UNIQUE INDEX `i` ON `d`.`t` (`a`, `b`) USING BTREE", Expected::CreateIndex { unique: true, columns: 2 }, false),
            (Dialect::Sqlite, "\"t\"", "c", "ALTER TABLE \"t\" ADD COLUMN \"c\" TEXT NOT NULL DEFAULT 'n'", with_default, true),
            (Dialect::Sqlite, "\"t\"", "c", "ALTER TABLE \"t\" ADD COLUMN \"c\" TEXT NOT NULL DEFAULT (1 + 1)", with_default, true),
            (Dialect::Sqlite, "\"t\"", "c", "ALTER TABLE \"t\" ADD COLUMN \"c\" TEXT UNIQUE ON CONFLICT IGNORE", column, false),
            (Dialect::Sqlite, "\"t\"", "c", "ALTER TABLE \"t\" ADD COLUMN \"c\" TEXT NOT NULL ON CONFLICT IGNORE", not_null, false),
            (Dialect::Sqlite, "\"t\"", "c", "ALTER TABLE \"t\" DROP COLUMN \"c\"", Expected::DropColumn, true),
            (Dialect::Sqlite, "\"t\"", "c", "ALTER TABLE \"t\" RENAME COLUMN \"c\" TO \"d\"", Expected::DropColumn, false),
            (Dialect::Sqlite, "\"t\"", "i", "DROP INDEX \"i\"", Expected::DropIndex, true),
            (Dialect::Sqlite, "\"t\"", "i", "CREATE UNIQUE INDEX \"i\" ON \"t\" (\"a\", \"b\")", Expected::CreateIndex { unique: true, columns: 2 }, true),
            (Dialect::Sqlite, "\"t\"", "i", "CREATE UNIQUE INDEX IF NOT EXISTS \"i\" ON \"t\" (\"a\", \"b\")", Expected::CreateIndex { unique: true, columns: 2 }, false),
        ] {
            let outcome = reviewed(
                dialect,
                table,
                &[built(name, sql, expected)],
            );
            assert_eq!(outcome.is_ok(), okay, "{dialect:?} {sql:?} ({expected:?}): {outcome:?}");
        }
        // 有没有语句要与预期一致：预期没有语句的却带着语句、预期有语句的却没有，都不过
        let quiet = schema::change(
            schema::ChangeKind::Modify,
            schema::DiffObject::Column,
            "c",
            String::new(),
            String::new(),
            None,
            None,
        );
        assert!(reviewed(Dialect::Postgres, "\"t\"", std::slice::from_ref(&quiet)).is_ok());
        // 预期有语句的却没有、预期没有语句的却带着语句：都不过
        let bare = || {
            schema::change(
                schema::ChangeKind::Modify,
                schema::DiffObject::Column,
                "c",
                String::new(),
                String::new(),
                None,
                None,
            )
        };
        let missing = SchemaChange {
            expected: Expected::AlterColumnType,
            ..bare()
        };
        assert!(reviewed(Dialect::Postgres, "\"t\"", std::slice::from_ref(&missing)).is_err());
        let unexpected = SchemaChange {
            expected: Expected::Nothing,
            ..built(
                "c",
                "ALTER TABLE \"t\" DROP COLUMN \"c\"",
                Expected::Nothing,
            )
        };
        assert!(reviewed(
            Dialect::Postgres,
            "\"t\"",
            std::slice::from_ref(&unexpected)
        )
        .is_err());
        assert!(reviewed(
            Dialect::Postgres,
            "\"t\"",
            &[built(
                "c",
                "ALTER TABLE \"t\" DROP COLUMN \"c\"",
                Expected::Covered
            )]
        )
        .is_err());
        assert!(reviewed(
            Dialect::Postgres,
            "\"t\"",
            &[
                built(
                    "c",
                    "ALTER TABLE \"t\" DROP COLUMN \"c\"",
                    Expected::DropColumn
                ),
                built("i", "DROP INDEX \"i\"", Expected::DropIndex),
                quiet,
            ]
        )
        .is_ok());
        assert!(reviewed(
            Dialect::Postgres,
            "\"t\"",
            &[
                built(
                    "c",
                    "ALTER TABLE \"t\" DROP COLUMN \"c\"",
                    Expected::DropColumn
                ),
                built("t", "DROP TABLE \"t\"", Expected::DropIndex),
            ]
        )
        .is_err());
    }

    /// 自增但不是主键的列（MySQL / MariaDB 上唯一索引里的自增列）：同样照旧带着自增、只能 NOT NULL。
    #[test]
    fn an_auto_increment_column_outside_the_primary_key_is_never_made_nullable_either() {
        let mut structure = users();
        structure.columns[1].extras = Some(crate::drivers::ColumnExtras {
            auto_increment: true,
            on_update: false,
            default_generated: false,
            comment: false,
            collation: None,
        });
        let made = plan(
            &context(Dialect::Mysql, &structure, &[]),
            &[AlterOp::ModifyColumn {
                name: "name".to_string(),
                declared_type: Some("bigint".to_string()),
                nullable: Some(true),
                default: None,
            }],
        )
        .unwrap();
        assert_eq!(
            made.script,
            vec!["ALTER TABLE `shop`.`users` MODIFY COLUMN `name` bigint NOT NULL AUTO_INCREMENT"]
        );
        assert!(
            made.changes[1].statement.is_none()
                && made.changes[1]
                    .note
                    .as_deref()
                    .unwrap_or("")
                    .contains("自增列只能 NOT NULL"),
            "{made:?}"
        );
    }

    /// 主键里的列只能 NOT NULL：要它可空的那一处在三种数据库上都只列出来，不拼一句注定被数据库拒绝的语句；
    /// MySQL / MariaDB 上连类型一起改时，重写出来的定义照样是 NOT NULL。
    #[test]
    fn a_primary_key_column_is_never_made_nullable() {
        let structure = users();
        let widen = AlterOp::ModifyColumn {
            name: "id".to_string(),
            declared_type: Some("bigint".to_string()),
            nullable: Some(true),
            default: None,
        };
        let mysql = plan(
            &context(Dialect::Mysql, &structure, &[]),
            std::slice::from_ref(&widen),
        )
        .unwrap();
        assert_eq!(
            mysql.script,
            vec!["ALTER TABLE `shop`.`users` MODIFY COLUMN `id` bigint NOT NULL"]
        );
        assert!(
            mysql.changes[1].statement.is_none()
                && mysql.changes[1]
                    .note
                    .as_deref()
                    .unwrap_or("")
                    .contains("主键里的列只能 NOT NULL"),
            "{mysql:?}"
        );
        let postgres = plan(
            &context(Dialect::Postgres, &structure, &[]),
            std::slice::from_ref(&widen),
        )
        .unwrap();
        assert_eq!(
            postgres.script,
            vec!["ALTER TABLE \"public\".\"users\" ALTER COLUMN \"id\" TYPE bigint"]
        );
        assert!(
            postgres.changes[1].statement.is_none()
                && postgres.changes[1]
                    .note
                    .as_deref()
                    .unwrap_or("")
                    .contains("主键里的列只能 NOT NULL"),
            "{postgres:?}"
        );
        // 只要它可空、别的都不改：一句都没有（预览是一份空计划，评估那一步才拒绝）
        let only = AlterOp::ModifyColumn {
            name: "id".to_string(),
            declared_type: None,
            nullable: Some(true),
            default: None,
        };
        for dialect in [Dialect::Sqlite, Dialect::Mysql, Dialect::Postgres] {
            let made = plan(
                &context(dialect, &structure, &[]),
                std::slice::from_ref(&only),
            )
            .unwrap();
            assert!(
                made.script.is_empty() && made.batch.is_empty(),
                "{dialect:?} {made:?}"
            );
        }
    }

    /// 替身对账用的样例：`scripts/check-mock-parity.mjs` 拿这里的常量去比对浏览器预览的替身算出来的计划。
    /// 哪一边改了校验的规矩、语句的写法或者次序，这边或者那个脚本会变红——两边要一起改。
    #[test]
    fn parity_samples_are_shared_with_the_browser_preview() {
        let structure = users();
        let catalog = [("shop.parents".to_string(), vec!["id".to_string()])];
        let first = plan(
            &context(Dialect::Postgres, &structure, &catalog),
            &[
                add("email", "varchar(255)", false, Some("''")),
                AlterOp::ModifyColumn {
                    name: "score".to_string(),
                    declared_type: Some("bigint".to_string()),
                    nullable: Some(false),
                    default: None,
                },
                AlterOp::DropIndex {
                    name: "users_by_score".to_string(),
                },
                AlterOp::AddIndex {
                    name: None,
                    unique: true,
                    columns: vec!["email".to_string()],
                },
                AlterOp::AddForeignKey {
                    column: "parent_id".to_string(),
                    references_table: "shop.parents".to_string(),
                    references_column: Some("id".to_string()),
                },
            ],
        )
        .unwrap();
        assert_eq!(
            (texts(&first.script), texts(&outline(&first))),
            (
                vec![
                    "DROP INDEX \"users_by_score\"",
                    "ALTER TABLE \"public\".\"users\" ADD COLUMN \"email\" varchar(255) NOT NULL DEFAULT ''",
                    "ALTER TABLE \"public\".\"users\" ALTER COLUMN \"score\" TYPE bigint",
                    "ALTER TABLE \"public\".\"users\" ALTER COLUMN \"score\" SET NOT NULL",
                    "CREATE UNIQUE INDEX \"users_email_idx\" ON \"public\".\"users\" (\"email\")",
                    "ALTER TABLE \"public\".\"users\" ADD CONSTRAINT \"users_parent_id_fkey\" FOREIGN KEY (\"parent_id\") REFERENCES \"shop\".\"parents\" (\"id\")",
                ],
                vec![
                    "Column Add email => ALTER TABLE \"public\".\"users\" ADD COLUMN \"email\" varchar(255) NOT NULL DEFAULT ''",
                    "Column Modify score => ALTER TABLE \"public\".\"users\" ALTER COLUMN \"score\" TYPE bigint",
                    "Column Modify score => ALTER TABLE \"public\".\"users\" ALTER COLUMN \"score\" SET NOT NULL",
                    "Index Add users_email_idx => CREATE UNIQUE INDEX \"users_email_idx\" ON \"public\".\"users\" (\"email\")",
                    "Index Remove users_by_score => DROP INDEX \"users_by_score\"",
                    "ForeignKey Add parent_id => ALTER TABLE \"public\".\"users\" ADD CONSTRAINT \"users_parent_id_fkey\" FOREIGN KEY (\"parent_id\") REFERENCES \"shop\".\"parents\" (\"id\")",
                ],
            )
        );
        let second = plan(
            &context(Dialect::Sqlite, &structure, &catalog),
            &[
                add("email", "TEXT", false, Some("''")),
                AlterOp::DropColumn {
                    name: "note".to_string(),
                },
                AlterOp::DropIndex {
                    name: "users_by_score".to_string(),
                },
                AlterOp::AddIndex {
                    name: None,
                    unique: true,
                    columns: vec!["score".to_string()],
                },
            ],
        )
        .unwrap();
        assert_eq!(
            (texts(&second.script), texts(&outline(&second))),
            (
                vec![
                    "DROP INDEX \"users_by_score\"",
                    "ALTER TABLE \"users\" DROP COLUMN \"note\"",
                    "ALTER TABLE \"users\" ADD COLUMN \"email\" TEXT NOT NULL DEFAULT ''",
                    "CREATE UNIQUE INDEX \"users_score_idx\" ON \"users\" (\"score\")",
                ],
                vec![
                    "Column Add email => ALTER TABLE \"users\" ADD COLUMN \"email\" TEXT NOT NULL DEFAULT ''",
                    "Column Remove note => ALTER TABLE \"users\" DROP COLUMN \"note\"",
                    "Index Add users_score_idx => CREATE UNIQUE INDEX \"users_score_idx\" ON \"users\" (\"score\")",
                    "Index Remove users_by_score => DROP INDEX \"users_by_score\"",
                ],
            )
        );
        // 被拒的几处：报的是同一句话（替身照同一句报）
        for (ops, expected) in [
            (
                vec![add("NAME", "int", true, None)],
                "「NAME」已经是这张表的列了",
            ),
            (
                vec![AlterOp::DropColumn {
                    name: "score".to_string(),
                }],
                "索引「users_by_score」用到了「score」：要先删掉这个索引，再删这一列",
            ),
            (
                vec![AlterOp::AddIndex {
                    name: Some("users_by_score".to_string()),
                    unique: false,
                    columns: vec!["score".to_string()],
                }],
                "索引名「users_by_score」已经被占用了，换一个名字",
            ),
            (
                vec![
                    add("c", "int", true, None),
                    AlterOp::DropColumn {
                        name: "note".to_string(),
                    },
                    AlterOp::DropColumn {
                        name: "note".to_string(),
                    },
                ],
                "「note」在这一批里删了两次",
            ),
            (
                vec![
                    AlterOp::AddForeignKey {
                        column: "note".to_string(),
                        references_table: "shop.parents".to_string(),
                        references_column: Some("id".to_string()),
                    },
                    AlterOp::DropColumn {
                        name: "note".to_string(),
                    },
                ],
                "「note」在这一批里要删：删掉的列上加不了索引和外键",
            ),
        ] {
            for dialect in [Dialect::Sqlite, Dialect::Postgres] {
                refused(dialect, &structure, &ops, expected);
            }
        }
        // 两组样例都没有做不了的改动、也不是 MySQL：交给闸门语句就是全部语句，没有额外的话
        assert_eq!(first.batch, first.script);
        assert_eq!(second.batch, second.script);
        assert!(
            first.note.is_none() && second.note.is_none(),
            "{first:?} {second:?}"
        );
        // 类型名里夹着别的东西：PostgreSQL 上由复核拦下（SQLite 的类型名是自由文本，这一处在拼语句那一步就只列出来）
        refused(
            Dialect::Postgres,
            &structure,
            &[
                add("c", "int DEFAULT 7", true, None),
                AlterOp::DropColumn {
                    name: "note".to_string(),
                },
            ],
            "对不上",
        );
    }
}
