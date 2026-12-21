//! 数据库对象管理（视图 / 触发器 / 函数 / 存储过程）的模板、编辑草稿、删除语句与校验。
//!
//! 这里是纯函数层，不碰数据库也不碰审计库：所有写操作仍然由 `SafetyService` 组装成提议、
//! 经确认卡片再由 `safety_confirm` 执行，不会绕过安全闸门。
//!
//! 浏览器预览的替身（`src/lib/mockObjects.ts`）与这里共享一组钉死的对账样例
//! （见底部测试 `parity_samples_are_shared_with_the_browser_preview` 与 `scripts/check-mock-parity.mjs`），
//! 保证模板、替换规则、删除语句和拒绝文案完全一致。

use serde::{Deserialize, Serialize};

use crate::{
    drivers::{DbObject, Dialect, ObjectKind},
    error::{AppError, ErrorCode},
    sql::{self, Analyzed, Level},
};

/// 对象管理支持的四类可编程对象。表与索引走各自专门入口。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedKind {
    View,
    Trigger,
    Function,
    Procedure,
}

impl ManagedKind {
    pub fn as_object_kind(self) -> ObjectKind {
        match self {
            Self::View => ObjectKind::View,
            Self::Trigger => ObjectKind::Trigger,
            Self::Function => ObjectKind::Function,
            Self::Procedure => ObjectKind::Procedure,
        }
    }

    pub fn from_object_kind(kind: ObjectKind) -> Option<Self> {
        match kind {
            ObjectKind::View => Some(Self::View),
            ObjectKind::Trigger => Some(Self::Trigger),
            ObjectKind::Function => Some(Self::Function),
            ObjectKind::Procedure => Some(Self::Procedure),
            ObjectKind::Table | ObjectKind::Index => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::View => "视图",
            Self::Trigger => "触发器",
            Self::Function => "函数",
            Self::Procedure => "存储过程",
        }
    }

    pub fn as_def_kind(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Trigger => "trigger",
            Self::Function => "function",
            Self::Procedure => "procedure",
        }
    }
}

/// 新建对象对话框的起始 SQL 模板。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectTemplate {
    pub kind: ManagedKind,
    pub sql: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// 编辑对象定义对话框的初始草稿。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectEditDraft {
    pub object: DbObject,
    /// 打开编辑时数据库里的原始定义：提交修改时原样带回，用于检测编辑期间的并发修改。
    pub current_ddl: String,
    /// 填入编辑器的起始 SQL（支持原子替换时自动补全 `CREATE OR REPLACE`）。
    pub editable_sql: String,
    /// 该数据库上这类对象是否支持经安全闸门原地替换。
    pub can_replace: bool,
    /// 原地替换的方式或不能原地替换的原因。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// 经过校验的原地替换执行计划。
#[derive(Debug, Clone)]
pub struct ReplacePlan {
    /// 实际要执行的语句：PG / MySQL 视图为 1 条 `CREATE OR REPLACE …`；SQLite 为同事务内 `[DROP, CREATE]`。
    pub statements: Vec<String>,
    /// 新的 CREATE 语句分析结果（供调用方继续做重载核对或审计归类）。
    pub analyzed: Analyzed,
    /// 至少 L2；命中黑名单函数 / 写法时升到 L3。
    pub level: Level,
    pub reasons: Vec<String>,
    pub blacklisted: Vec<String>,
    pub has_credentials: bool,
}

fn validation(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

fn blocked(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Blocked, message)
}

/// 校验对象类型是否在对象管理支持范围内，且当前方言支持该对象类型。
pub fn require_managed_kind(dialect: Dialect, kind: ObjectKind) -> Result<ManagedKind, AppError> {
    let managed = ManagedKind::from_object_kind(kind)
        .ok_or_else(|| validation("对象管理仅支持视图、触发器、函数与存储过程"))?;
    if dialect == Dialect::Sqlite
        && matches!(managed, ManagedKind::Function | ManagedKind::Procedure)
    {
        return Err(validation("SQLite 不支持存储函数或存储过程"));
    }
    Ok(managed)
}

/// 按方言引用一个对象名：SQLite 整体作为单个标识符；MySQL / PostgreSQL 若带 `schema.name` 则分段引用。
pub fn quote_object_name(dialect: Dialect, name: &str) -> String {
    if dialect == Dialect::Sqlite {
        return dialect.quote_ident(name);
    }
    match name.split_once('.') {
        Some((schema, ident)) => {
            format!(
                "{}.{}",
                dialect.quote_ident(schema),
                dialect.quote_ident(ident)
            )
        }
        None => dialect.quote_ident(name),
    }
}

/// 取不带库 / 模式前缀的短名（保留 SQLite 名称里可能自带的点）。
fn short_ident(dialect: Dialect, name: &str) -> &str {
    if dialect == Dialect::Sqlite {
        return name;
    }
    match name.split_once('.') {
        Some((_, ident)) => ident,
        None => name,
    }
}

/// 新建对象的 SQL 模板。
pub fn template(
    dialect: Dialect,
    kind: ManagedKind,
    default_schema: Option<&str>,
    sample_table: Option<&str>,
) -> Result<ObjectTemplate, AppError> {
    require_managed_kind(dialect, kind.as_object_kind())?;
    let schema = match dialect {
        Dialect::Sqlite => None,
        Dialect::Mysql => Some(
            default_schema
                .filter(|s| !s.is_empty())
                .unwrap_or("your_db"),
        ),
        Dialect::Postgres => Some(default_schema.filter(|s| !s.is_empty()).unwrap_or("public")),
        Dialect::Mssql => Some(default_schema.filter(|s| !s.is_empty()).unwrap_or("dbo")),
    };
    let qual = |name: &str| match schema {
        Some(s) => format!("{}.{}", dialect.quote_ident(s), dialect.quote_ident(name)),
        None => dialect.quote_ident(name),
    };
    let table = sample_table
        .filter(|t| !t.trim().is_empty())
        .map(|t| quote_object_name(dialect, t.trim()))
        .unwrap_or_else(|| qual("your_table"));

    let (sql, note) = match (dialect, kind) {
        (Dialect::Sqlite, ManagedKind::View) => (
            format!("CREATE VIEW {} AS\nSELECT *\nFROM {table}\nLIMIT 100;", qual("new_view")),
            None,
        ),
        (Dialect::Mysql | Dialect::Postgres | Dialect::Mssql, ManagedKind::View) => (
            format!("CREATE VIEW {} AS\nSELECT *\nFROM {table};", qual("new_view")),
            None,
        ),
        (Dialect::Sqlite, ManagedKind::Trigger) => (
            format!(
                "CREATE TRIGGER {}\nAFTER INSERT ON {table}\nBEGIN\n  SELECT 1;\nEND;",
                qual("new_trigger")
            ),
            None,
        ),
        (Dialect::Mysql, ManagedKind::Trigger) => (
            format!(
                "CREATE TRIGGER {}\nAFTER INSERT ON {table}\nFOR EACH ROW\nBEGIN\n  SET @last_inserted = 1;\nEND;",
                qual("new_trigger")
            ),
            None,
        ),
        (Dialect::Postgres, ManagedKind::Trigger) => (
            format!(
                "-- PostgreSQL 触发器需绑定一个 RETURNS trigger 的触发器函数\nCREATE TRIGGER {}\nAFTER INSERT ON {table}\nFOR EACH ROW\nEXECUTE FUNCTION {}();",
                dialect.quote_ident("new_trigger"),
                qual("your_trigger_fn")
            ),
            Some("PostgreSQL 的触发器需要指向一个已存在的 RETURNS trigger 函数".to_string()),
        ),
        (Dialect::Mysql, ManagedKind::Function) => (
            format!(
                "CREATE FUNCTION {}(n INT)\nRETURNS INT\nDETERMINISTIC\nBEGIN\n  RETURN n + 1;\nEND;",
                qual("new_function")
            ),
            None,
        ),
        (Dialect::Postgres, ManagedKind::Function) => (
            format!(
                "CREATE FUNCTION {}(n integer)\nRETURNS integer\nLANGUAGE sql\nAS $$\n  SELECT n + 1;\n$$;",
                qual("new_function")
            ),
            None,
        ),
        (Dialect::Mysql, ManagedKind::Procedure) => (
            format!(
                "CREATE PROCEDURE {}(IN n INT)\nBEGIN\n  SELECT n;\nEND;",
                qual("new_procedure")
            ),
            None,
        ),
        (Dialect::Postgres, ManagedKind::Procedure) => (
            format!(
                "CREATE PROCEDURE {}(IN n integer)\nLANGUAGE plpgsql\nAS $$\nBEGIN\n  PERFORM n;\nEND;\n$$;",
                qual("new_procedure")
            ),
            None,
        ),
        (Dialect::Mssql, ManagedKind::Trigger) => (
            format!(
                "CREATE TRIGGER {}\nON {table}\nAFTER INSERT\nAS\nBEGIN\n  SET NOCOUNT ON;\n  SELECT 1;\nEND;",
                qual("new_trigger")
            ),
            None,
        ),
        (Dialect::Mssql, ManagedKind::Function) => (
            format!(
                "CREATE FUNCTION {}(@n INT)\nRETURNS INT\nAS\nBEGIN\n  RETURN @n + 1;\nEND;",
                qual("new_function")
            ),
            None,
        ),
        (Dialect::Mssql, ManagedKind::Procedure) => (
            format!(
                "CREATE PROCEDURE {}\n  @n INT\nAS\nBEGIN\n  SET NOCOUNT ON;\n  SELECT @n;\nEND;",
                qual("new_procedure")
            ),
            None,
        ),
        (Dialect::Sqlite, ManagedKind::Function | ManagedKind::Procedure) => unreachable!(),
    };

    Ok(ObjectTemplate { kind, sql, note })
}

/// 剥去前导空白、行注释（`--`）与块注释（`/* … */`），返回大写归一化后的前缀词用于判断物化视图 / 约束触发器形态。
fn leading_keywords(ddl: &str, count: usize) -> Vec<String> {
    let mut words = Vec::with_capacity(count);
    let bytes = ddl.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && words.len() < count {
        // 跳过空白
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // 跳过行注释 `-- …`
        if bytes.get(i..i + 2) == Some(b"--") {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // 跳过块注释 `/* … */`
        if bytes.get(i..i + 2) == Some(b"/*") {
            i += 2;
            while i + 1 < bytes.len() && bytes.get(i..i + 2) != Some(b"*/") {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes.get(i..i + 2) != Some(b"--")
            && bytes.get(i..i + 2) != Some(b"/*")
        {
            i += 1;
        }
        if i > start {
            words.push(ddl[start..i].to_ascii_uppercase());
        }
    }
    words
}

pub fn is_pg_materialized_view(ddl: &str) -> bool {
    let words = leading_keywords(ddl, 3);
    matches!(
        words.as_slice(),
        [a, b, c] if a == "CREATE" && b == "MATERIALIZED" && c == "VIEW"
    )
}

pub fn is_pg_constraint_trigger(ddl: &str) -> bool {
    let words = leading_keywords(ddl, 3);
    matches!(
        words.as_slice(),
        [a, b, c] if a == "CREATE" && b == "CONSTRAINT" && c == "TRIGGER"
    )
}

fn has_balanced_signature_parens(sig: &str) -> bool {
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = sig.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                } else {
                    in_single = false;
                }
            }
            continue;
        }
        if in_double {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                } else {
                    in_double = false;
                }
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            '-' if chars.peek() == Some(&'-') => return false,
            '/' if chars.peek() == Some(&'*') => return false,
            ';' => return false,
            _ => {}
        }
    }
    !in_single && !in_double && depth == 0
}

/// 跳过开头的空白与 SQL 注释（`-- ...`、`/* ... */`），返回前导字节长度。
fn leading_trivia_len(sql: &str) -> usize {
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if bytes.get(i..i + 2) == Some(b"--") {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes.get(i..i + 2) == Some(b"/*") {
            i += 2;
            while i + 1 < bytes.len() && bytes.get(i..i + 2) != Some(b"*/") {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            break;
        }
    }
    i
}

/// 把开头 `CREATE ` 变成 `CREATE OR REPLACE `（跳过前导注释；若已有 `OR REPLACE` 则原样保留）。
fn ensure_or_replace(ddl: &str) -> String {
    let prefix_len = leading_trivia_len(ddl);
    let indent = &ddl[..prefix_len];
    let trimmed = &ddl[prefix_len..];
    let upper = trimmed.to_ascii_uppercase();
    if !upper.starts_with("CREATE") {
        return ddl.to_string();
    }
    let after_create = &trimmed["CREATE".len()..];
    // 必须紧跟空白，避免误伤 CREATE_... 之类的词
    if !after_create.starts_with(char::is_whitespace) {
        return ddl.to_string();
    }
    let rest = after_create.trim_start();
    let rest_upper = rest.to_ascii_uppercase();
    if let Some(after_or) = rest_upper.strip_prefix("OR") {
        if after_or.starts_with(char::is_whitespace)
            && after_or.trim_start().starts_with("REPLACE")
            && after_or
                .trim_start()
                .get("REPLACE".len()..)
                .is_some_and(|s| s.starts_with(char::is_whitespace))
        {
            return ddl.to_string();
        }
    }
    format!("{indent}CREATE OR REPLACE {rest}")
}

/// 把开头 `CREATE ` 变成 `CREATE OR ALTER `（跳过前导注释；SQL Server 2016 SP1+ 原子替换；若已有 `OR ALTER` 则原样保留）。
fn ensure_or_alter(ddl: &str) -> String {
    let prefix_len = leading_trivia_len(ddl);
    let indent = &ddl[..prefix_len];
    let trimmed = &ddl[prefix_len..];
    let upper = trimmed.to_ascii_uppercase();
    if !upper.starts_with("CREATE") {
        return ddl.to_string();
    }
    let after_create = &trimmed["CREATE".len()..];
    if !after_create.starts_with(char::is_whitespace) {
        return ddl.to_string();
    }
    let rest = after_create.trim_start();
    let rest_upper = rest.to_ascii_uppercase();
    if let Some(after_or) = rest_upper.strip_prefix("OR") {
        if after_or.starts_with(char::is_whitespace)
            && after_or.trim_start().starts_with("ALTER")
            && after_or
                .trim_start()
                .get("ALTER".len()..)
                .is_some_and(|s| s.starts_with(char::is_whitespace))
        {
            return ddl.to_string();
        }
    }
    format!("{indent}CREATE OR ALTER {rest}")
}

/// MySQL 的 `SHOW CREATE VIEW` 输出里视图名不带库名（`VIEW `v` AS …`）；编辑非当前库的视图时补上库名，
/// 免得 `CREATE OR REPLACE` 写进当前库。
fn qualify_mysql_view(ddl: &str, object_name: &str) -> String {
    let Some((schema, short)) = object_name.split_once('.') else {
        return ddl.to_string();
    };
    let quoted_short = Dialect::Mysql.quote_ident(short);
    let quoted_full = format!("{}.{quoted_short}", Dialect::Mysql.quote_ident(schema));
    let needle = format!("VIEW {quoted_short}");
    let upper = ddl.to_ascii_uppercase();
    let needle_upper = format!("VIEW {}", quoted_short.to_ascii_uppercase());
    let mut start = 0usize;
    while let Some(rel) = upper[start..].find(&needle_upper) {
        let pos = start + rel;
        let before_ok = pos == 0
            || ddl[..pos]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace);
        let end = pos + needle.len();
        let after_ok = ddl[end..]
            .chars()
            .next()
            .is_none_or(|c| c.is_whitespace() || c == '(');
        if before_ok && after_ok {
            return format!("{}VIEW {quoted_full}{}", &ddl[..pos], &ddl[end..]);
        }
        start = pos + 4;
    }
    ddl.to_string()
}

/// 按方言和对象当前 DDL 生成编辑草稿，并明确告知能否通过闸门原地替换。
pub fn edit_draft(
    dialect: Dialect,
    object: &DbObject,
    current_ddl: &str,
) -> Result<ObjectEditDraft, AppError> {
    let managed = require_managed_kind(dialect, object.kind)?;
    let (can_replace, editable_sql, notice) = match (dialect, managed) {
        (Dialect::Sqlite, ManagedKind::View) => (
            true,
            current_ddl.to_string(),
            Some(
                "SQLite 不支持 CREATE OR REPLACE VIEW：确认后将在同一事务内先 DROP 再 CREATE（失败自动回滚），执行前保留当前定义快照"
                    .to_string(),
            ),
        ),
        (Dialect::Sqlite, ManagedKind::Trigger) => (
            true,
            current_ddl.to_string(),
            Some(
                "SQLite 不支持 CREATE OR REPLACE TRIGGER：确认后将在同一事务内先 DROP 再 CREATE（失败自动回滚），执行前保留当前定义快照"
                    .to_string(),
            ),
        ),
        (Dialect::Mysql, ManagedKind::View) => (
            true,
            qualify_mysql_view(&ensure_or_replace(current_ddl), &object.name),
            Some("将通过 CREATE OR REPLACE VIEW 原地替换；执行前会自动保留当前定义快照".to_string()),
        ),
        (Dialect::Mysql, ManagedKind::Trigger | ManagedKind::Function | ManagedKind::Procedure) => {
            (
                false,
                current_ddl.to_string(),
                Some(format!(
                    "MySQL / MariaDB 的 DDL 会隐式提交，且不支持对{}原子执行 CREATE OR REPLACE；为避免删除后重建失败无法回滚，请复制定义后按需先删除再新建（删除前会自动保留定义快照）",
                    managed.label()
                )),
            )
        }
        (Dialect::Postgres, ManagedKind::View) => {
            if is_pg_materialized_view(current_ddl) {
                (
                    false,
                    current_ddl.to_string(),
                    Some(
                        "PostgreSQL 不支持 CREATE OR REPLACE MATERIALIZED VIEW：请新建物化视图或先删除后再重建（删除前会自动保留定义快照）"
                            .to_string(),
                    ),
                )
            } else {
                (
                    true,
                    ensure_or_replace(current_ddl),
                    Some(
                        "将通过 CREATE OR REPLACE VIEW 原地替换；执行前会自动保留当前定义快照（PostgreSQL 不允许删除已有列或改变已有列的类型）"
                            .to_string(),
                    ),
                )
            }
        }
        (Dialect::Postgres, ManagedKind::Trigger) => {
            if is_pg_constraint_trigger(current_ddl) {
                (
                    false,
                    current_ddl.to_string(),
                    Some(
                        "PostgreSQL 不支持 CREATE OR REPLACE CONSTRAINT TRIGGER：请先删除后再重建（删除前会自动保留定义快照）"
                            .to_string(),
                    ),
                )
            } else {
                (
                    true,
                    ensure_or_replace(current_ddl),
                    Some(
                        "将通过 CREATE OR REPLACE TRIGGER 原地替换（需 PostgreSQL 14+）；执行前会自动保留当前定义快照"
                            .to_string(),
                    ),
                )
            }
        }
        (Dialect::Postgres, ManagedKind::Function) => (
            true,
            ensure_or_replace(current_ddl),
            Some(
                "将通过 CREATE OR REPLACE FUNCTION 原地替换；执行前会自动保留当前定义快照（修改参数签名会变成重载函数，请保持原参数类型）"
                    .to_string(),
            ),
        ),
        (Dialect::Postgres, ManagedKind::Procedure) => (
            true,
            ensure_or_replace(current_ddl),
            Some(
                "将通过 CREATE OR REPLACE PROCEDURE 原地替换；执行前会自动保留当前定义快照（修改参数签名会变成重载过程，请保持原参数类型）"
                    .to_string(),
            ),
        ),
        (Dialect::Mssql, _) => (
            true,
            ensure_or_alter(current_ddl),
            Some(format!(
                "将通过 CREATE OR ALTER 原地替换{}（需 SQL Server 2016 SP1+）；执行前会自动保留当前定义快照",
                managed.label()
            )),
        ),
        (Dialect::Sqlite, ManagedKind::Function | ManagedKind::Procedure) => unreachable!(),
    };

    Ok(ObjectEditDraft {
        object: object.clone(),
        current_ddl: current_ddl.to_string(),
        editable_sql,
        can_replace,
        notice,
    })
}

/// 生成删除对象的标准 `DROP …` 语句，并经 SQL 分析器自检防止参数签名注入或夹带多语句。
pub fn drop_sql(
    dialect: Dialect,
    object: &DbObject,
    current_ddl: &str,
    cascade: bool,
) -> Result<String, AppError> {
    let managed = require_managed_kind(dialect, object.kind)?;
    if cascade && dialect != Dialect::Postgres {
        return Err(validation("只有 PostgreSQL 支持 DROP … CASCADE"));
    }
    let suffix = if cascade { " CASCADE" } else { "" };
    let sql = match (dialect, managed) {
        (Dialect::Sqlite, ManagedKind::View) => {
            format!("DROP VIEW {}", quote_object_name(dialect, &object.name))
        }
        (Dialect::Sqlite, ManagedKind::Trigger) => {
            format!("DROP TRIGGER {}", quote_object_name(dialect, &object.name))
        }
        (Dialect::Mysql | Dialect::Mssql, ManagedKind::View) => {
            format!("DROP VIEW {}", quote_object_name(dialect, &object.name))
        }
        (Dialect::Mysql | Dialect::Mssql, ManagedKind::Trigger) => {
            format!("DROP TRIGGER {}", quote_object_name(dialect, &object.name))
        }
        (Dialect::Mysql | Dialect::Mssql, ManagedKind::Function) => {
            format!("DROP FUNCTION {}", quote_object_name(dialect, &object.name))
        }
        (Dialect::Mysql | Dialect::Mssql, ManagedKind::Procedure) => {
            format!(
                "DROP PROCEDURE {}",
                quote_object_name(dialect, &object.name)
            )
        }
        (Dialect::Postgres, ManagedKind::View) => {
            let kw = if is_pg_materialized_view(current_ddl) {
                "MATERIALIZED VIEW"
            } else {
                "VIEW"
            };
            format!(
                "DROP {kw} {}{suffix}",
                quote_object_name(dialect, &object.name)
            )
        }
        (Dialect::Postgres, ManagedKind::Trigger) => {
            let table = object
                .table
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| validation("PostgreSQL 删除触发器需要指定所属表"))?;
            // PostgreSQL 的 DROP TRIGGER 不允许在触发器名上写模式前缀，模式由 ON 表决定
            let trigger = dialect.quote_ident(short_ident(dialect, &object.name));
            let qualified_table = quote_object_name(dialect, table);
            format!("DROP TRIGGER {trigger} ON {qualified_table}{suffix}")
        }
        (Dialect::Postgres, ManagedKind::Function | ManagedKind::Procedure) => {
            let sig = object
                .signature
                .as_deref()
                .ok_or_else(|| validation("PostgreSQL 删除函数或存储过程需要明确参数签名"))?;
            if !has_balanced_signature_parens(sig) {
                return Err(blocked(
                    "参数签名包含非法字符或未闭合括号，拒绝生成删除语句",
                ));
            }
            let kw = if managed == ManagedKind::Function {
                "FUNCTION"
            } else {
                "PROCEDURE"
            };
            format!(
                "DROP {kw} {}({sig}){suffix}",
                quote_object_name(dialect, &object.name)
            )
        }
        (Dialect::Sqlite, ManagedKind::Function | ManagedKind::Procedure) => unreachable!(),
    };

    // 自检：生成的 DROP 语句必须经分析器解析为恰好一条、仅针对单个同类对象且 CASCADE 标志一致的 DROP 语句
    let script = sql::analyze(dialect, &sql);
    if let Some(reason) = script.refused() {
        return Err(blocked(format!("无法安全生成删除语句：{reason}")));
    }
    let [analyzed] = script.statements.as_slice() else {
        return Err(blocked("无法安全生成单条删除语句"));
    };
    if analyzed.verb != "DROP"
        || !analyzed.blacklisted.is_empty()
        || analyzed.cascade != cascade
        || analyzed.definitions.len() != 1
        || analyzed.definitions[0].kind != managed.as_def_kind()
    {
        return Err(blocked("生成的删除语句未通过安全校验"));
    }
    Ok(sql)
}

/// 校验"新建对象"提交的 SQL：必须是恰好一条与所选类型一致的 `CREATE` 语句，且不能带占位符或被拒绝。
pub fn validate_create(
    dialect: Dialect,
    kind: ManagedKind,
    sql_text: &str,
) -> Result<Analyzed, AppError> {
    require_managed_kind(dialect, kind.as_object_kind())?;
    let trimmed = sql_text.trim();
    if trimmed.is_empty() {
        return Err(validation("请输入对象定义的 SQL 语句"));
    }
    let script = sql::analyze(dialect, trimmed);
    if let Some(reason) = script.refused() {
        return Err(blocked(reason.to_string()));
    }
    let [analyzed] = script.statements.as_slice() else {
        return Err(validation("对象管理一次只能执行一条单独的定义语句"));
    };
    if analyzed.placeholders > 0 {
        return Err(validation("对象定义语句不能包含未绑定的参数占位符"));
    }
    if analyzed.created != Some(kind.as_object_kind()) {
        return Err(blocked(format!(
            "当前选择新建「{}」，但输入的语句不是对应的 CREATE {} 语句；其他语句请在 SQL 编辑器里执行",
            kind.label(),
            kind.label()
        )));
    }
    Ok(analyzed.clone())
}

/// 比较"语句里写的对象名"与"现有对象树里的对象名"是否指向同一个对象。
///
/// 语句省略库 / 模式名时，只有当对象正好落在连接的 `default_schema` 里才算一致，
/// 防止编辑非当前库 / 模式的对象时漏写前缀而误建到当前库里。
fn matches_target_name(
    dialect: Dialect,
    existing: &str,
    written: &str,
    default_schema: Option<&str>,
) -> bool {
    let eq = |a: &str, b: &str| match dialect {
        Dialect::Postgres => a == b,
        Dialect::Sqlite | Dialect::Mysql | Dialect::Mssql => a.eq_ignore_ascii_case(b),
    };
    if dialect == Dialect::Sqlite {
        let bare = if written.len() > 5 && written[..5].eq_ignore_ascii_case("main.") {
            &written[5..]
        } else {
            written
        };
        return eq(existing, bare);
    }
    if written.contains('.') {
        return eq(existing, written);
    }
    // 语句没写库 / 模式名：必须与默认库 / 模式一致
    match (existing.split_once('.'), default_schema) {
        (Some((schema, short)), Some(default)) => eq(schema, default) && eq(short, written),
        (None, _) => eq(existing, written),
        _ => false,
    }
}

/// 校验"编辑对象定义"提交的 SQL，并返回要交给安全闸门的替换计划。
pub fn validate_replace(
    dialect: Dialect,
    object: &DbObject,
    current_ddl: &str,
    default_schema: Option<&str>,
    sql_text: &str,
) -> Result<ReplacePlan, AppError> {
    let draft = edit_draft(dialect, object, current_ddl)?;
    if !draft.can_replace {
        return Err(validation(draft.notice.unwrap_or_else(|| {
            "这种数据库上的这类对象不支持原地替换".to_string()
        })));
    }
    let managed = require_managed_kind(dialect, object.kind)?;
    let analyzed = validate_create(dialect, managed, sql_text)?;
    if analyzed.temporary {
        return Err(validation(
            "修改永久对象的定义时不能改成 TEMPORARY / TEMP 临时对象",
        ));
    }

    // 核对目标对象名（以及触发器的所属表），防止编辑 A 时不小心改写或新建了 B
    let def = analyzed
        .definitions
        .first()
        .ok_or_else(|| validation("无法识别定义语句里的对象名"))?;

    let same_name = if dialect == Dialect::Postgres && managed == ManagedKind::Trigger {
        // PostgreSQL 触发器名本身不带模式前缀，只比短名（若写了前缀则必须与原对象一致）
        if def.name.contains('.') {
            def.name == object.name
        } else {
            def.name == short_ident(dialect, &object.name)
        }
    } else {
        matches_target_name(dialect, &object.name, &def.name, default_schema)
    };
    if !same_name {
        return Err(validation(format!(
            "修改定义时不能改动对象名或所属库 / 模式（请保留「{}」）；如需新建同名或改名对象，请使用「新建对象」",
            object.name
        )));
    }
    if managed == ManagedKind::Trigger {
        if let Some(existing_table) = object.table.as_deref() {
            let same_table = def.owner.as_deref().is_some_and(|written| {
                matches_target_name(dialect, existing_table, written, default_schema)
            });
            if !same_table {
                return Err(validation(format!(
                    "修改触发器定义时不能更换所属表（原所属表为「{existing_table}」）"
                )));
            }
        }
    }

    let (statements, mut reasons) = match dialect {
        Dialect::Sqlite => {
            if analyzed.or_replace {
                return Err(validation("SQLite 不支持 CREATE OR REPLACE 语法"));
            }
            let drop_stmt = drop_sql(dialect, object, current_ddl, false)?;
            (
                vec![drop_stmt, analyzed.sql.clone()],
                vec![format!(
                    "在同一事务内重建{}「{}」（先 DROP 再 CREATE，失败整体回滚）",
                    managed.label(),
                    object.display_name()
                )],
            )
        }
        Dialect::Mysql | Dialect::Postgres => {
            if !analyzed.or_replace {
                return Err(validation(format!(
                    "原地替换{}需要包含 CREATE OR REPLACE（这样可由数据库原子替换，不会先删后建）",
                    managed.label()
                )));
            }
            (
                vec![analyzed.sql.clone()],
                vec![format!(
                    "原地替换{}「{}」（CREATE OR REPLACE）",
                    managed.label(),
                    object.display_name()
                )],
            )
        }
        Dialect::Mssql => {
            if !analyzed.or_replace {
                return Err(validation(format!(
                    "SQL Server 原地替换{}需要包含 CREATE OR ALTER（这样可由数据库原子替换，不会先删后建）",
                    managed.label()
                )));
            }
            (
                vec![analyzed.sql.clone()],
                vec![format!(
                    "原地替换{}「{}」（CREATE OR ALTER）",
                    managed.label(),
                    object.display_name()
                )],
            )
        }
    };

    let level = analyzed.level.max(Level::L2);
    for reason in &analyzed.reasons {
        if !reasons.contains(reason) && !reason.starts_with("新建") {
            reasons.push(reason.clone());
        }
    }

    Ok(ReplacePlan {
        statements,
        level,
        reasons,
        blacklisted: analyzed.blacklisted.clone(),
        has_credentials: analyzed.has_credentials,
        analyzed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(kind: ObjectKind, name: &str, table: Option<&str>, signature: Option<&str>) -> DbObject {
        DbObject {
            kind,
            name: name.to_string(),
            table: table.map(str::to_string),
            signature: signature.map(str::to_string),
        }
    }

    #[test]
    fn every_template_passes_validate_create() {
        let cases = [
            (Dialect::Sqlite, ManagedKind::View, None, Some("orders")),
            (Dialect::Sqlite, ManagedKind::Trigger, None, Some("orders")),
            (
                Dialect::Mysql,
                ManagedKind::View,
                Some("shop"),
                Some("shop.orders"),
            ),
            (
                Dialect::Mysql,
                ManagedKind::Trigger,
                Some("shop"),
                Some("shop.orders"),
            ),
            (Dialect::Mysql, ManagedKind::Function, Some("shop"), None),
            (Dialect::Mysql, ManagedKind::Procedure, Some("shop"), None),
            (
                Dialect::Postgres,
                ManagedKind::View,
                Some("public"),
                Some("public.orders"),
            ),
            (
                Dialect::Postgres,
                ManagedKind::Trigger,
                Some("public"),
                Some("public.orders"),
            ),
            (
                Dialect::Postgres,
                ManagedKind::Function,
                Some("public"),
                None,
            ),
            (
                Dialect::Postgres,
                ManagedKind::Procedure,
                Some("public"),
                None,
            ),
        ];
        for (dialect, kind, schema, table) in cases {
            let tpl = template(dialect, kind, schema, table).unwrap();
            let analyzed = validate_create(dialect, kind, &tpl.sql).unwrap_or_else(|err| {
                panic!("{dialect:?} {kind:?} 模板未通过校验：{err}\n{}", tpl.sql)
            });
            assert_eq!(analyzed.level, Level::L2, "{dialect:?} {kind:?}");
            assert_eq!(analyzed.created, Some(kind.as_object_kind()));
        }
    }

    #[test]
    fn sqlite_refuses_functions_and_procedures() {
        for kind in [ManagedKind::Function, ManagedKind::Procedure] {
            let err = template(Dialect::Sqlite, kind, None, None).unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation);
            assert!(err.message.contains("SQLite 不支持"), "{err}");
        }
    }

    #[test]
    fn validate_create_blocks_wrong_kind_smuggling_and_placeholders() {
        let wrong =
            validate_create(Dialect::Sqlite, ManagedKind::View, "DROP TABLE users").unwrap_err();
        assert_eq!(wrong.code, ErrorCode::Blocked);

        let mismatch = validate_create(
            Dialect::Postgres,
            ManagedKind::Function,
            "CREATE VIEW public.v AS SELECT 1",
        )
        .unwrap_err();
        assert_eq!(mismatch.code, ErrorCode::Blocked);

        let smuggled = validate_create(
            Dialect::Sqlite,
            ManagedKind::View,
            "CREATE VIEW v AS SELECT 1; DROP TABLE users",
        )
        .unwrap_err();
        assert_eq!(smuggled.code, ErrorCode::Validation);

        let placeholder = validate_create(
            Dialect::Postgres,
            ManagedKind::View,
            "CREATE VIEW public.v AS SELECT $1",
        )
        .unwrap_err();
        assert_eq!(placeholder.code, ErrorCode::Validation);

        // PostgreSQL 函数体里的 `$1` 是函数位置参数，不算未绑定占位符
        let pg_body = validate_create(
            Dialect::Postgres,
            ManagedKind::Function,
            "CREATE FUNCTION public.inc(int) RETURNS int LANGUAGE sql AS $$ SELECT $1 + 1 $$",
        )
        .unwrap();
        assert_eq!(pg_body.created, Some(ObjectKind::Function));
    }

    #[test]
    fn validate_replace_enforces_identity_or_replace_and_atomic_rules() {
        // SQLite 视图：生成同事务内的 [DROP VIEW, CREATE VIEW]
        let sq_view = obj(ObjectKind::View, "active_users", None, None);
        let plan = validate_replace(
            Dialect::Sqlite,
            &sq_view,
            "CREATE VIEW active_users AS SELECT 1",
            None,
            "CREATE VIEW active_users AS SELECT 2",
        )
        .unwrap();
        assert_eq!(
            plan.statements,
            vec![
                r#"DROP VIEW "active_users""#.to_string(),
                "CREATE VIEW active_users AS SELECT 2".to_string()
            ]
        );
        // SQLite 改名、带注释的 TEMP 视图都被拒；大写 MAIN. 前缀允许
        assert_eq!(
            validate_replace(
                Dialect::Sqlite,
                &sq_view,
                "CREATE VIEW active_users AS SELECT 1",
                None,
                "CREATE VIEW other_view AS SELECT 2",
            )
            .unwrap_err()
            .code,
            ErrorCode::Validation
        );
        for temp_sql in [
            "CREATE TEMP VIEW active_users AS SELECT 2",
            "/* comment */ CREATE TEMP VIEW active_users AS SELECT 2",
            "CREATE -- a b c\nTEMPORARY VIEW active_users AS SELECT 2",
        ] {
            assert_eq!(
                validate_replace(
                    Dialect::Sqlite,
                    &sq_view,
                    "CREATE VIEW active_users AS SELECT 1",
                    None,
                    temp_sql,
                )
                .unwrap_err()
                .code,
                ErrorCode::Validation,
                "{temp_sql}"
            );
        }
        assert!(validate_replace(
            Dialect::Sqlite,
            &sq_view,
            "CREATE VIEW active_users AS SELECT 1",
            None,
            "CREATE VIEW MAIN.active_users AS SELECT 2",
        )
        .is_ok());

        // PostgreSQL：带注释的 TEMPORARY 视图与去掉引号的混写大小写对象名都被拒
        let pg_mixed = obj(ObjectKind::View, "public.MyView", None, None);
        assert_eq!(
            validate_replace(
                Dialect::Postgres,
                &pg_mixed,
                r#"CREATE VIEW "public"."MyView" AS SELECT 1;"#,
                Some("public"),
                "/* c */ CREATE OR REPLACE TEMPORARY VIEW \"MyView\" AS SELECT 2",
            )
            .unwrap_err()
            .code,
            ErrorCode::Validation
        );
        assert_eq!(
            validate_replace(
                Dialect::Postgres,
                &pg_mixed,
                r#"CREATE VIEW "public"."MyView" AS SELECT 1;"#,
                Some("public"),
                "CREATE OR REPLACE VIEW public.MyView AS SELECT 2",
            )
            .unwrap_err()
            .code,
            ErrorCode::Validation
        );

        // MySQL 视图：必须带 OR REPLACE，且跨库未写前缀时拒绝
        let my_view = obj(ObjectKind::View, "analytics.active_users", None, None);
        let draft = edit_draft(
            Dialect::Mysql,
            &my_view,
            "CREATE ALGORITHM=UNDEFINED DEFINER=`root`@`%` SQL SECURITY DEFINER VIEW `active_users` AS select 1",
        )
        .unwrap();
        assert!(draft.can_replace);
        assert!(
            draft
                .editable_sql
                .contains("CREATE OR REPLACE ALGORITHM=UNDEFINED")
                && draft
                    .editable_sql
                    .contains("VIEW `analytics`.`active_users` AS"),
            "{}",
            draft.editable_sql
        );
        assert_eq!(
            validate_replace(
                Dialect::Mysql,
                &my_view,
                &draft.current_ddl,
                Some("shop"),
                "CREATE OR REPLACE VIEW `active_users` AS SELECT 2",
            )
            .unwrap_err()
            .code,
            ErrorCode::Validation
        );
        let ok = validate_replace(
            Dialect::Mysql,
            &my_view,
            &draft.current_ddl,
            Some("shop"),
            &draft.editable_sql,
        )
        .unwrap();
        assert_eq!(ok.statements.len(), 1);

        // MySQL 存储过程不支持原地替换
        let my_proc = obj(ObjectKind::Procedure, "shop.refresh", None, None);
        let err = validate_replace(
            Dialect::Mysql,
            &my_proc,
            "CREATE PROCEDURE refresh() BEGIN SELECT 1; END",
            Some("shop"),
            "CREATE PROCEDURE refresh() BEGIN SELECT 2; END",
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(err.message.contains("隐式提交"), "{err}");

        // PostgreSQL 触发器换表被拒；普通视图不写 OR REPLACE 被拒
        let pg_trg = obj(
            ObjectKind::Trigger,
            "public.log_ins",
            Some("public.orders"),
            None,
        );
        assert_eq!(
            validate_replace(
                Dialect::Postgres,
                &pg_trg,
                "CREATE TRIGGER log_ins AFTER INSERT ON public.orders FOR EACH ROW EXECUTE FUNCTION public.fn();",
                Some("public"),
                "CREATE OR REPLACE TRIGGER log_ins AFTER INSERT ON public.users FOR EACH ROW EXECUTE FUNCTION public.fn()",
            )
            .unwrap_err()
            .code,
            ErrorCode::Validation
        );
        let pg_view = obj(ObjectKind::View, "public.v", None, None);
        assert_eq!(
            validate_replace(
                Dialect::Postgres,
                &pg_view,
                r#"CREATE VIEW "public"."v" AS SELECT 1;"#,
                Some("public"),
                r#"CREATE VIEW "public"."v" AS SELECT 2"#,
            )
            .unwrap_err()
            .code,
            ErrorCode::Validation
        );
    }

    #[test]
    fn drop_sql_blocks_signature_injection_and_handles_all_engines() {
        for bad_sig in [
            "integer); DROP TABLE users; --",
            "integer), public.victim(integer",
            "integer) CASCADE --",
            "integer) /* comment */ CASCADE",
        ] {
            let evil = obj(ObjectKind::Function, "public.calc", None, Some(bad_sig));
            assert_eq!(
                drop_sql(Dialect::Postgres, &evil, "", false)
                    .unwrap_err()
                    .code,
                ErrorCode::Blocked,
                "{bad_sig:?}"
            );
        }

        let pg_mv = obj(ObjectKind::View, "public.mv_sales", None, None);
        assert_eq!(
            drop_sql(
                Dialect::Postgres,
                &pg_mv,
                r#"CREATE MATERIALIZED VIEW "public"."mv_sales" AS SELECT 1;"#,
                true,
            )
            .unwrap(),
            r#"DROP MATERIALIZED VIEW "public"."mv_sales" CASCADE"#
        );

        let pg_trg = obj(
            ObjectKind::Trigger,
            "public.trg_audit",
            Some("public.orders"),
            None,
        );
        assert_eq!(
            drop_sql(Dialect::Postgres, &pg_trg, "", true).unwrap(),
            r#"DROP TRIGGER "trg_audit" ON "public"."orders" CASCADE"#
        );

        assert_eq!(
            drop_sql(
                Dialect::Mysql,
                &obj(ObjectKind::View, "shop.v", None, None),
                "",
                true
            )
            .unwrap_err()
            .code,
            ErrorCode::Validation
        );
    }

    #[test]
    fn wire_format_uses_camel_case_and_snake_case() {
        let tpl = template(
            Dialect::Postgres,
            ManagedKind::Trigger,
            Some("public"),
            Some("public.orders"),
        )
        .unwrap();
        let json = serde_json::to_string(&tpl).unwrap();
        assert!(json.contains(r#""kind":"trigger""#), "{json}");
        assert!(json.contains(r#""note":"#), "{json}");

        let draft = edit_draft(
            Dialect::Postgres,
            &obj(ObjectKind::View, "public.v", None, None),
            r#"CREATE VIEW "public"."v" AS SELECT 1;"#,
        )
        .unwrap();
        let json = serde_json::to_string(&draft).unwrap();
        assert!(json.contains(r#""currentDdl":"#), "{json}");
        assert!(json.contains(r#""editableSql":"#), "{json}");
        assert!(json.contains(r#""canReplace":true"#), "{json}");
    }

    /// 与浏览器预览替身（`src/lib/mockObjects.ts`）共享的对账样例；
    /// 对应校验在 `scripts/check-mock-parity.mjs`，哪边改了模板、替换能力或删除语句，两边要同步。
    #[test]
    fn parity_samples_are_shared_with_the_browser_preview() {
        let pg_fn_tpl = template(
            Dialect::Postgres,
            ManagedKind::Function,
            Some("public"),
            None,
        )
        .unwrap();
        assert_eq!(
            pg_fn_tpl.sql,
            "CREATE FUNCTION \"public\".\"new_function\"(n integer)\nRETURNS integer\nLANGUAGE sql\nAS $$\n  SELECT n + 1;\n$$;"
        );

        let my_view_draft = edit_draft(
            Dialect::Mysql,
            &obj(ObjectKind::View, "shop.order_summary", None, None),
            "CREATE ALGORITHM=UNDEFINED DEFINER=`root`@`%` SQL SECURITY DEFINER VIEW `order_summary` AS select 1",
        )
        .unwrap();
        assert!(my_view_draft.can_replace);
        assert_eq!(
            my_view_draft.editable_sql,
            "CREATE OR REPLACE ALGORITHM=UNDEFINED DEFINER=`root`@`%` SQL SECURITY DEFINER VIEW `shop`.`order_summary` AS select 1"
        );

        let my_proc_draft = edit_draft(
            Dialect::Mysql,
            &obj(ObjectKind::Procedure, "shop.refresh_totals", None, None),
            "CREATE PROCEDURE `refresh_totals`() BEGIN SELECT 1; END",
        )
        .unwrap();
        assert!(!my_proc_draft.can_replace);
        assert_eq!(
            my_proc_draft.notice.as_deref(),
            Some("MySQL / MariaDB 的 DDL 会隐式提交，且不支持对存储过程原子执行 CREATE OR REPLACE；为避免删除后重建失败无法回滚，请复制定义后按需先删除再新建（删除前会自动保留定义快照）")
        );

        let pg_mv_draft = edit_draft(
            Dialect::Postgres,
            &obj(ObjectKind::View, "public.mv_daily", None, None),
            "CREATE MATERIALIZED VIEW \"public\".\"mv_daily\" AS\nSELECT 1;",
        )
        .unwrap();
        assert!(!pg_mv_draft.can_replace);
        assert_eq!(
            pg_mv_draft.notice.as_deref(),
            Some("PostgreSQL 不支持 CREATE OR REPLACE MATERIALIZED VIEW：请新建物化视图或先删除后再重建（删除前会自动保留定义快照）")
        );

        let sq_view_drop = drop_sql(
            Dialect::Sqlite,
            &obj(ObjectKind::View, "v_recent", None, None),
            "CREATE VIEW v_recent AS SELECT 1",
            false,
        )
        .unwrap();
        assert_eq!(sq_view_drop, r#"DROP VIEW "v_recent""#);

        let pg_fn_drop = drop_sql(
            Dialect::Postgres,
            &obj(
                ObjectKind::Function,
                "public.calc_total",
                None,
                Some("a integer, b text"),
            ),
            "CREATE OR REPLACE FUNCTION public.calc_total(a integer, b text) RETURNS text LANGUAGE sql AS $$ SELECT b $$;",
            true,
        )
        .unwrap();
        assert_eq!(
            pg_fn_drop,
            r#"DROP FUNCTION "public"."calc_total"(a integer, b text) CASCADE"#
        );

        let pg_trg_drop = drop_sql(
            Dialect::Postgres,
            &obj(
                ObjectKind::Trigger,
                "public.trg_touch",
                Some("public.orders"),
                None,
            ),
            "CREATE TRIGGER trg_touch AFTER INSERT ON public.orders FOR EACH ROW EXECUTE FUNCTION public.touch();",
            false,
        )
        .unwrap();
        assert_eq!(
            pg_trg_drop,
            r#"DROP TRIGGER "trg_touch" ON "public"."orders""#
        );

        let sqlite_fn_err =
            template(Dialect::Sqlite, ManagedKind::Function, None, None).unwrap_err();
        assert_eq!(sqlite_fn_err.message, "SQLite 不支持存储函数或存储过程");
    }
}
