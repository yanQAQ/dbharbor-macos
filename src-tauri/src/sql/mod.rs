//! SQL 分类与风险分级（计划书 4.3）。
//!
//! 所有要经过闸门的 SQL 文本都先在这里按方言解析、逐条分类分级。这里不碰数据库，只看语句本身
//! 能确定的事：类别、涉及的表、有没有 WHERE、有没有被拉黑的函数……需要数据库才能确定的事
//! （表有没有主键、实际会命中多少行）由 `safety` 在执行前补上。
//!
//! 失败即关闭：解析不了、太长、嵌套太深、认不出来的语句一律判为最高风险并拒绝执行。

use serde::{Deserialize, Serialize};
use sqlparser::{
    ast::{
        self, AssignmentTarget, ObjectName, ObjectNamePart, Query, SetExpr, Statement, TableFactor,
        TableWithJoins,
    },
    dialect::{
        Dialect as SqlDialect, MsSqlDialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect,
    },
    keywords::Keyword,
    parser::Parser,
    tokenizer::{Token, Tokenizer},
};

use crate::drivers::{Dialect, ObjectKind};

mod split;
pub use split::{split, Part};

/// 一段 SQL 文本的最大长度。超出的不当语句处理：解析它本身就可能很慢。
pub const MAX_SQL_BYTES: usize = 1 << 20;
/// 词元数上限，同上。
const MAX_TOKENS: usize = 200_000;
/// 括号嵌套深度上限。sqlparser 自带递归保护，但它的上限取决于线程栈大小（测试里大约四十层），
/// 这里定得比它低一点：太深的嵌套得到的是"嵌套太深"的明确拒绝，而不是一句"无法解析"。
const MAX_PAREN_DEPTH: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Read,
    Dml,
    Ddl,
    Admin,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    L0,
    L1,
    L2,
    L3,
}

impl Level {
    pub fn label(self) -> &'static str {
        match self {
            Level::L0 => "只读",
            Level::L1 => "低风险写",
            Level::L2 => "高风险写",
            Level::L3 => "灾难性 / 越权",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteKind {
    Insert,
    Update,
    Delete,
}

/// 写语句的形状：`safety` 按它来安排镜像读取。只有单表、结构简单的 DML 才有。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteShape {
    pub kind: WriteKind,
    pub table: String,
    /// UPDATE / DELETE 的 WHERE 条件原文，占位符原样保留。
    pub predicate: String,
    /// UPDATE 里被赋值的列，按出现次序。
    pub set_columns: Vec<String>,
    /// 与 `set_columns` 对应的赋值表达式原文（占位符保留）：用来对出每个新值的参数位置。
    pub set_exprs: Vec<String>,
    /// INSERT 写明了哪些列；为空表示没写列清单（按表的全部列）。
    pub insert_columns: Vec<String>,
}

/// 一条语句的分析结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Analyzed {
    /// 语句原文（去掉首尾空白和结尾的分号）。
    pub sql: String,
    pub verb: &'static str,
    pub category: Category,
    pub level: Level,
    /// 为什么是这个等级：确认卡片上逐条展示。
    pub reasons: Vec<String>,
    /// 涉及的表，按语句里写的样子。
    pub tables: Vec<String>,
    /// 语句点到、但不是表的对象（视图、索引、触发器、函数、存储过程）：执行前要把它们的定义留下来。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub definitions: Vec<Definition>,
    /// `DROP … CASCADE`：数据库会连带删掉依赖它的对象（PostgreSQL 里建立在表上的视图、调用函数的触发器等）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cascade: bool,
    /// 写操作的目标表。
    pub target: Option<String>,
    /// 查询类语句：可以包一层行数上限。
    pub is_query: bool,
    /// 命中的黑名单函数及其类别。
    pub blacklisted: Vec<String>,
    /// 占位符的个数。
    pub placeholders: usize,
    /// 不允许任何来源执行的语句，这里是原因。
    pub refused: Option<String>,
    /// 语句里带着口令之类的凭据：审计与历史里存脱敏后的文本。
    pub has_credentials: bool,
    /// 写语句的结构（不发给前端）。
    #[serde(skip)]
    pub shape: Option<WriteShape>,
    /// `CREATE [OR REPLACE] VIEW / TRIGGER / FUNCTION / PROCEDURE` 创建或替换的对象种类（不发给前端）。
    #[serde(skip)]
    pub created: Option<ObjectKind>,
    /// 是否是 `CREATE OR REPLACE`（不发给前端）。
    #[serde(skip)]
    pub or_replace: bool,
    /// 是否是 `CREATE TEMP / TEMPORARY …`（不发给前端）。
    #[serde(skip)]
    pub temporary: bool,
}

/// 语句点到的一个非表对象。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Definition {
    /// `view` / `index` / `trigger` / `function` / `procedure`。
    pub kind: &'static str,
    /// 按语句里写的样子。
    pub name: String,
    /// 所属的表（`DROP TRIGGER 名字 ON 表`）：触发器、索引按它来区分同名对象。
    pub owner: Option<String>,
    /// 输入参数的类型列表（PostgreSQL `DROP / CREATE FUNCTION f(int, text)` 等）：
    /// 用来区分同名重载，没有写括号时为 `None`（空括号 `()` 是 `Some("")`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<String>,
}

/// 一段 SQL 文本的分析结果：可能是一句，也可能是多句组成的脚本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Script {
    pub statements: Vec<Analyzed>,
}

impl Script {
    /// 整个脚本的最高等级；空脚本按只读算。
    pub fn level(&self) -> Level {
        self.statements
            .iter()
            .map(|statement| statement.level)
            .max()
            .unwrap_or(Level::L0)
    }

    /// 每一句都是读：可以不经过确认直接执行。
    pub fn is_read_only(&self) -> bool {
        !self.statements.is_empty()
            && self.statements.iter().all(|statement| {
                statement.category == Category::Read && statement.level == Level::L0
            })
    }

    /// 第一条不允许执行的语句的原因。
    pub fn refused(&self) -> Option<&str> {
        self.statements
            .iter()
            .find_map(|statement| statement.refused.as_deref())
    }
}

const UNKEPT_DEFINITION: &str =
    "这类对象的定义（序列、类型、域、规则……）DBHarbor 取不到，删掉之后没法从这里恢复。\
                              需要执行的话，请先在别的工具里导出它的定义";

fn parser_dialect(dialect: Dialect) -> Box<dyn SqlDialect> {
    match dialect {
        Dialect::Sqlite => Box::new(SQLiteDialect {}),
        Dialect::Mysql => Box::new(MySqlDialect {}),
        Dialect::Postgres => Box::new(PostgreSqlDialect {}),
        Dialect::Mssql => Box::new(MsSqlDialect {}),
    }
}

fn refused(sql: &str, reason: &str, blacklisted: Vec<String>) -> Script {
    Script {
        statements: vec![Analyzed {
            sql: sql.to_string(),
            verb: "无法解析",
            category: Category::Unknown,
            level: Level::L3,
            reasons: vec![reason.to_string()],
            tables: Vec::new(),
            definitions: Vec::new(),
            cascade: false,
            target: None,
            is_query: false,
            blacklisted,
            placeholders: 0,
            refused: Some(reason.to_string()),
            // 解析不了的语句照样可能带着口令：标记上，免得原文进审计
            has_credentials: has_credentials(sql),
            shape: None,
            created: None,
            or_replace: false,
            temporary: false,
        }],
    }
}

/// SQLite 的 `PRAGMA 名字(参数)`：sqlparser 解析不了这种写法，而它只有这一种形状，直接看词元。
/// 词元不是这个形状时返回 `None`，照常交给解析器（多半会以"无法解析"拒绝）。
fn pragma(tokens: &[Token], sql: &str, blacklisted: &[String]) -> Option<Analyzed> {
    let word = |index: usize| match tokens.get(index)? {
        Token::Word(word) => Some(word.value.to_ascii_lowercase()),
        _ => None,
    };
    if word(0).as_deref() != Some("pragma") {
        return None;
    }
    // 名字：`名字` 或 `模式.名字`
    let (name, mut index) = match (word(1), tokens.get(2)) {
        (Some(name), None) => (name, 2),
        (Some(schema), Some(Token::Period)) if word(3).is_some() => {
            (format!("{schema}.{}", word(3).unwrap_or_default()), 4)
        }
        (Some(name), _) => (name, 2),
        _ => return None,
    };
    let mut arguments = false;
    if matches!(tokens.get(index), Some(Token::LParen)) {
        // 括号里只能是名字、字符串、数字和逗号
        index += 1;
        loop {
            match tokens.get(index)? {
                Token::Comma => index += 1,
                Token::RParen => {
                    index += 1;
                    break;
                }
                Token::Word(_)
                | Token::SingleQuotedString(_)
                | Token::Number(..)
                | Token::DoubleQuotedString(_) => index += 1,
                _ => return None,
            }
        }
        arguments = true;
    }
    let mut assigned = false;
    if matches!(tokens.get(index), Some(Token::Eq)) {
        index += 1;
        // 赋的值：一个（可以带负号的）字面量或名字
        if matches!(tokens.get(index), Some(Token::Plus | Token::Minus)) {
            index += 1;
        }
        match tokens.get(index)? {
            Token::Word(_) | Token::SingleQuotedString(_) | Token::Number(..) => index += 1,
            _ => return None,
        }
        assigned = true;
    }
    if !matches!(
        tokens.get(index),
        None | Some(Token::SemiColon | Token::EOF)
    ) {
        return None;
    }
    // 由 DBHarbor 管理的开关：改了等于拆掉保护，或者干脆不会生效
    if assigned {
        let reason = match name.as_str() {
            "foreign_keys" | "defer_foreign_keys" => Some(concat!(
                "外键开关由 DBHarbor 管理：SQLite 不允许在事务里改它，而 DBHarbor 的写入都在事务里执行，",
                "这条语句不会生效；安全闸门按\"外键检查开着\"评估级联改动，连接打开时总把它打开"
            )),
            "query_only" => Some("查询只读模式由 DBHarbor 管理：读数据时它开着，写入时闸门自己关"),
            _ => None,
        };
        if let Some(reason) = reason {
            let mut analyzed = refused(sql, reason, blacklisted.to_vec())
                .statements
                .remove(0);
            analyzed.verb = "PRAGMA";
            return Some(analyzed);
        }
    }
    let bare = !arguments && !assigned;
    let table_valued = TABLE_VALUED_PRAGMAS.contains(&name.as_str());
    let reading = bare || (table_valued && !assigned);
    let (category, level, reason) =
        if reading && (bare && READ_ONLY_PRAGMAS.contains(&name.as_str()) || table_valued) {
            (
                Category::Read,
                Level::L0,
                "只读的 PRAGMA：只读出信息，不改任何设置",
            )
        } else if reading {
            (
                Category::Admin,
                Level::L2,
                "这条 PRAGMA 可能有副作用，不在只读清单里",
            )
        } else {
            (
                Category::Admin,
                Level::L2,
                "PRAGMA 会修改数据库或连接的设置",
            )
        };
    let mut reasons = vec![reason.to_string()];
    if !blacklisted.is_empty() {
        reasons.push(format!(
            "用到了黑名单里的函数或写法：{}",
            blacklisted.join("、")
        ));
    }
    Some(Analyzed {
        sql: sql.strip_suffix(';').unwrap_or(sql).to_string(),
        verb: "PRAGMA",
        category,
        level,
        reasons,
        tables: Vec::new(),
        definitions: Vec::new(),
        cascade: false,
        target: None,
        is_query: false,
        blacklisted: blacklisted.to_vec(),
        placeholders: 0,
        refused: None,
        has_credentials: false,
        shape: None,
        created: None,
        or_replace: false,
        temporary: false,
    })
}

/// 解析并逐条分类分级。空文本得到空脚本。
pub fn analyze(dialect: Dialect, sql: &str) -> Script {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return Script {
            statements: Vec::new(),
        };
    }
    if trimmed.len() > MAX_SQL_BYTES {
        return refused(trimmed, "语句太长，不予处理", Vec::new());
    }
    let parser_dialect = parser_dialect(dialect);
    // 分词器把空白也当成词元留着；这里只关心词与符号，空白全部去掉，相邻的词元才是真正相邻
    let tokens = match Tokenizer::new(parser_dialect.as_ref(), trimmed).tokenize() {
        Ok(tokens) => tokens
            .into_iter()
            .filter(|token| !matches!(token, Token::Whitespace(_)))
            .collect::<Vec<_>>(),
        Err(_) => {
            return refused(
                trimmed,
                "无法解析这段 SQL：它不是当前方言下的合法语句",
                Vec::new(),
            )
        }
    };
    if tokens.len() > MAX_TOKENS {
        return refused(
            trimmed,
            "语句太复杂，不予处理",
            scan_blacklist(dialect, &tokens),
        );
    }
    if dialect == Dialect::Sqlite {
        if let Some(analyzed) = pragma(&tokens, trimmed, &scan_blacklist(dialect, &tokens)) {
            return Script {
                statements: vec![analyzed],
            };
        }
    }
    let mut depth = 0usize;
    for token in &tokens {
        match token {
            Token::LParen | Token::LBracket => {
                depth += 1;
                if depth > MAX_PAREN_DEPTH {
                    return refused(
                        trimmed,
                        "语句嵌套太深，不予处理",
                        scan_blacklist(dialect, &tokens),
                    );
                }
            }
            Token::RParen | Token::RBracket => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    let blacklisted = scan_blacklist(dialect, &tokens);
    let placeholders = count_placeholders(dialect, &tokens);
    let words: Vec<String> = tokens
        .iter()
        .filter_map(|token| match token {
            Token::Word(word) => Some(word.value.to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    let unparsable = || {
        refused(
            trimmed,
            "无法解析这段 SQL：它不是当前方言下的合法语句",
            blacklisted.clone(),
        )
    };
    let parsed = match Parser::new(parser_dialect.as_ref()).try_with_sql(trimmed) {
        Err(_) => {
            if let Some(analyzed) =
                fallback_ddl(dialect, &tokens, trimmed, &blacklisted, placeholders)
            {
                return Script {
                    statements: vec![analyzed],
                };
            }
            return unparsable();
        }
        Ok(mut parser) => match parser.parse_statements() {
            Ok(statements) => statements,
            Err(_) => {
                if let Some(analyzed) =
                    fallback_ddl(dialect, &tokens, trimmed, &blacklisted, placeholders)
                {
                    return Script {
                        statements: vec![analyzed],
                    };
                }
                return unparsable();
            }
        },
    };
    let multiple = parsed.len() > 1;
    let statements = parsed
        .into_iter()
        .map(|statement| {
            // 只有一句时保留原文；多句时拿不到每句在原文里的起止，只能用解析器重新生成的文本
            // （语义等价，关键字与空白被规范化）
            let text = if multiple {
                statement.to_string()
            } else {
                trimmed
                    .strip_suffix(';')
                    .unwrap_or(trimmed)
                    .trim()
                    .to_string()
            };
            let mut grader = Grader::new(text, &words, &blacklisted, placeholders, dialect);
            if multiple && !matches!(statement, Statement::Query(_)) {
                grader.at_least(Level::L2, "多语句脚本：一次执行多句，无法逐句确认影响");
            }
            grader.statement(&statement);
            if dialect == Dialect::Mssql && has_mssql_lock_hint(&tokens) {
                grader.at_least(
                    Level::L2,
                    "查询带表级加锁提示（UPDLOCK / XLOCK / TABLOCK 等），会挡住别的会话的写入",
                );
            }
            // 逐行留底只保证得了语句自己写的那张表：函数（尤其是用户自定义的）可能连带改动别的表，
            // 那种写法按高风险处理。子查询只读别的表，不在此列
            if grader.level == Level::L1 && grader.shape.is_some() && calls_any_function(&tokens) {
                grader.shape = None;
                grader.at_least(
                    Level::L2,
                    "语句里用到了函数：它可能连带改动别的表，那些改动留不了底；\
                     执行前的快照只覆盖语句点名的表",
                );
            }
            Analyzed {
                sql: grader.text,
                verb: grader.verb,
                category: grader.category,
                level: grader.level,
                reasons: grader.reasons,
                tables: grader.tables,
                definitions: grader.definitions,
                cascade: grader.cascade,
                target: grader.target,
                is_query: grader.is_query,
                blacklisted: grader.blacklisted,
                placeholders: grader.placeholders,
                refused: grader.refused,
                has_credentials: grader.has_credentials,
                shape: grader.shape,
                created: grader.created,
                or_replace: grader.or_replace,
                temporary: grader.temporary,
            }
        })
        .collect();
    Script { statements }
}

/// 只解析、不分级：给应用自己拼出来的语句复核形状用（见 `alter::reviewed`）。
/// 解析不了得到 `None`；空文本得到空的向量。
pub(crate) fn parse(dialect: Dialect, sql: &str) -> Option<Vec<Statement>> {
    if sql.len() > MAX_SQL_BYTES {
        return None;
    }
    let parser_dialect = parser_dialect(dialect);
    let tokens = Tokenizer::new(parser_dialect.as_ref(), sql)
        .tokenize()
        .ok()?
        .into_iter()
        .filter(|token| !matches!(token, Token::Whitespace(_)))
        .collect::<Vec<_>>();
    // 与 `analyze` 同样的上限：解析是递归的，词太多、括号（方括号）嵌套太深的不解析
    if tokens.len() > MAX_TOKENS {
        return None;
    }
    let mut depth = 0usize;
    for token in &tokens {
        match token {
            Token::LParen | Token::LBracket => {
                depth += 1;
                if depth > MAX_PAREN_DEPTH {
                    return None;
                }
            }
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    let mut parser = Parser::new(parser_dialect.as_ref())
        .try_with_sql(sql)
        .ok()?;
    parser.parse_statements().ok()
}

/// 把口令从语句里抹掉：`PASSWORD '…'`、`IDENTIFIED BY '…'` 之后的字符串字面量换成占位说明。
pub fn mask_credentials(sql: &str) -> String {
    let lower = sql.to_ascii_lowercase();
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    let mut rest_lower = lower.as_str();
    while let Some(at) = ["password", "identified"]
        .iter()
        .filter_map(|needle| rest_lower.find(needle))
        .min()
    {
        let (head, tail) = rest.split_at(at);
        let (_, tail_lower) = rest_lower.split_at(at);
        out.push_str(head);
        // 关键字后面第一个字符串字面量就是口令
        match tail.find('\'') {
            Some(start) => {
                let literal = &tail[start..];
                let mut chars = literal.char_indices().skip(1).peekable();
                let mut end = None;
                while let Some((index, ch)) = chars.next() {
                    if ch == '\'' {
                        if chars.peek().is_some_and(|(_, next)| *next == '\'') {
                            chars.next();
                        } else {
                            end = Some(index + 1);
                            break;
                        }
                    }
                }
                match end {
                    Some(end) => {
                        out.push_str(&tail[..start]);
                        out.push_str("'〈口令已隐藏〉'");
                        rest = &tail[start + end..];
                        rest_lower = &tail_lower[start + end..];
                    }
                    None => {
                        out.push_str(tail);
                        return out;
                    }
                }
            }
            None => {
                out.push_str(tail);
                return out;
            }
        }
    }
    out.push_str(rest);
    out
}

fn has_credentials(sql: &str) -> bool {
    mask_credentials(sql) != sql
}

/// PostgreSQL：一条语句的参数里，WHERE 条件没有引用到的 `$n` 编号。
///
/// 条件单独拿出来执行时整条语句的参数照样都要给，而没被引用的参数服务器定不出类型。
/// 分不出词元、或者条件引用了不存在的编号时返回 `None`。
pub fn unreferenced_placeholders(predicate: &str, params: usize) -> Option<Vec<usize>> {
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, predicate)
        .tokenize()
        .ok()?;
    let mut used = Vec::new();
    for token in tokens {
        if let Token::Placeholder(place) = token {
            let number = place.strip_prefix('$')?.parse::<usize>().ok()?;
            if number == 0 || number > params {
                return None;
            }
            if !used.contains(&number) {
                used.push(number);
            }
        }
    }
    Some(
        (1..=params)
            .filter(|number| !used.contains(number))
            .collect(),
    )
}

/// 一段表达式里按位置绑定的占位符（`?`）个数；分不出词元时返回 `None`。
///
/// 不能直接数字符：字符串字面量、注释里也可能有 `?`，分词器知道哪些是真的占位符。
pub fn positional_placeholders(text: &str) -> Option<usize> {
    let tokens = Tokenizer::new(&MySqlDialect {}, text).tokenize().ok()?;
    Some(
        tokens
            .iter()
            .filter(|token| matches!(token, Token::Placeholder(place) if !place.starts_with('$')))
            .count(),
    )
}

/// 黑名单函数的类别。
const SLEEP_OR_STRESS: &[&str] = &[
    "pg_sleep",
    "pg_sleep_for",
    "pg_sleep_until",
    "sleep",
    "benchmark",
    "waitfor",
    "randomblob",
    "zeroblob",
];
/// 拿锁的函数：会把别的会话挡在外面，或者把自己卡住。
const LOCKS: &[&str] = &[
    "get_lock",
    "release_lock",
    "is_free_lock",
    "is_used_lock",
    "pg_advisory_lock",
    "pg_advisory_lock_shared",
    "pg_advisory_xact_lock",
    "pg_advisory_xact_lock_shared",
    "pg_try_advisory_lock",
    "pg_try_advisory_lock_shared",
    "pg_try_advisory_xact_lock",
    "pg_try_advisory_xact_lock_shared",
    "sp_getapplock",
    "sp_releaseapplock",
];
/// 读写文件、加载代码、操作别的会话：越过数据库的边界。
const FILE_OR_SYSTEM: &[&str] = &[
    "pg_read_file",
    "pg_read_binary_file",
    "pg_stat_file",
    "pg_ls_dir",
    "pg_ls_logdir",
    "pg_ls_waldir",
    "pg_ls_archive_statusdir",
    "pg_ls_tmpdir",
    "lo_import",
    "lo_export",
    "lo_unlink",
    "load_file",
    "load_extension",
    "readfile",
    "writefile",
    "sys_exec",
    "sys_eval",
    "xp_cmdshell",
    "xp_dirtree",
    "xp_regread",
    "xp_regwrite",
    "xp_regdeletekey",
    "xp_regdeletevalue",
    "xp_regenumkeys",
    "xp_regenumvalues",
    "xp_fileexist",
    "xp_subdirs",
    "xp_fixeddrives",
    "xp_servicecontrol",
    "xp_delete_file",
    "xp_create_subdir",
    "xp_availablemedia",
    "sp_oacreate",
    "sp_oamethod",
    "sp_oagetproperty",
    "sp_oasetproperty",
    "sp_oadestroy",
    "sp_configure",
    "sp_addextendedproc",
    "sp_execute_external_script",
    "sp_executesql",
    "fn_xe_file_target_read_file",
    "fn_get_audit_file",
    "openrowset",
    "opendatasource",
    "openquery",
    "bulkinsert",
    "pg_terminate_backend",
    "pg_cancel_backend",
    "pg_reload_conf",
    "pg_rotate_logfile",
    "pg_switch_wal",
    "pg_file_write",
    "pg_file_rename",
    "pg_file_unlink",
];

/// SQL Server 中可不带括号直接调用的危险存储过程 / 表值关键字（如 `EXEC xp_cmdshell 'whoami'`、`WAITFOR DELAY ...`）。
const BARE_MSSQL_DANGEROUS: &[&str] = &[
    "xp_cmdshell",
    "xp_dirtree",
    "xp_regread",
    "xp_regwrite",
    "xp_regdeletekey",
    "xp_regdeletevalue",
    "xp_regenumkeys",
    "xp_regenumvalues",
    "xp_fileexist",
    "xp_subdirs",
    "xp_fixeddrives",
    "xp_servicecontrol",
    "xp_delete_file",
    "xp_create_subdir",
    "xp_availablemedia",
    "sp_oacreate",
    "sp_oamethod",
    "sp_oagetproperty",
    "sp_oasetproperty",
    "sp_oadestroy",
    "sp_configure",
    "sp_addextendedproc",
    "sp_execute_external_script",
    "sp_executesql",
    "sp_getapplock",
    "sp_releaseapplock",
    "fn_xe_file_target_read_file",
    "fn_get_audit_file",
    "openrowset",
    "opendatasource",
    "openquery",
];

fn function_group(name: &str) -> Option<&'static str> {
    if SLEEP_OR_STRESS.contains(&name) {
        Some("休眠与压力")
    } else if LOCKS.contains(&name) {
        Some("锁")
    } else if FILE_OR_SYSTEM.contains(&name) {
        Some("文件与系统")
    } else {
        None
    }
}

/// 扫一遍词元，找出被拉黑的函数调用与导出文件的关键字。
///
/// 注释已被分词器去掉；带库名前缀的函数按最后一段算（`pg_catalog.pg_sleep(…)` 也认得出来）；
/// 加了引号、改了大小写的名字同样按原名字比对，不给绕过的余地。
/// 这些词后面的括号不是函数调用：`WHERE (…)`、`id IN (1, 2)`、`VALUES (…)`……
const NOT_A_CALL: &[&str] = &[
    "in",
    "exists",
    "not",
    "and",
    "or",
    "xor",
    "where",
    "having",
    "on",
    "when",
    "then",
    "else",
    "case",
    "values",
    "from",
    "by",
    "as",
    "is",
    "like",
    "ilike",
    "between",
    "escape",
    "collate",
    "set",
    "into",
    "join",
    "using",
    "distinct",
    "with",
    "union",
    "except",
    "intersect",
    "returning",
    "limit",
    "offset",
    "order",
    "group",
    "partition",
    "window",
    "over",
    "cast",
    "interval",
    "array",
    "any",
    "all",
    "some",
    "end",
];

/// 这些词后面的名字是表（或列清单）而不是函数：`INSERT INTO t (a, b)`、`UPDATE t SET …`。
const NAMES_A_TABLE: &[&str] = &["into", "update", "from", "join", "table"];

fn lowercase_word(token: Option<&Token>) -> Option<String> {
    match token {
        Some(Token::Word(word)) => Some(word.value.to_ascii_lowercase()),
        _ => None,
    }
}

/// 只匹配**不带引号**的 SQL 关键字词元，防止带引号的标识符（如 `"case"`、`` `end` ``、`"on"`）
/// 被误认成控制流或子句关键字。
fn unquoted_keyword(token: Option<&Token>) -> Option<String> {
    match token {
        Some(Token::Word(word)) if word.quote_style.is_none() => {
            Some(word.value.to_ascii_lowercase())
        }
        _ => None,
    }
}

/// 语句里有没有函数调用。按词元看：`名字(` 而名字不是关键字。多认了只会把语句升到高风险，
/// 不会漏掉真正的调用。
fn calls_any_function(tokens: &[Token]) -> bool {
    tokens.iter().enumerate().any(|(index, token)| {
        if !matches!(token, Token::LParen) || index == 0 {
            return false;
        }
        let Some(name) = lowercase_word(tokens.get(index - 1)) else {
            return false;
        };
        if NOT_A_CALL.contains(&name.as_str()) {
            return false;
        }
        // 往回越过带库 / 模式的名字（`db`.`sch`.`t`、`sch.t`：普通的名字不是关键字），停在第一个关键字上
        let mut before = index - 1;
        while before > 0 {
            before -= 1;
            match tokens.get(before) {
                Some(Token::Period | Token::DoubleQuotedString(_)) => continue,
                Some(Token::Word(word)) if word.keyword == Keyword::NoKeyword => continue,
                _ => break,
            }
        }
        // 名字是表还是函数，看它前面那个关键字：INTO / UPDATE / FROM … 后面跟的是表
        !matches!(lowercase_word(tokens.get(before)).as_deref(), Some(lead) if NAMES_A_TABLE.contains(&lead))
    })
}

const MAX_BODY_SCAN_DEPTH: usize = 3;

fn scan_blacklist(dialect: Dialect, tokens: &[Token]) -> Vec<String> {
    let mut found = Vec::new();
    scan_blacklist_inner(dialect, tokens, 0, &mut found);
    found
}

/// 当内嵌函数体无法用 PostgreSQL 分词器词法分析时的兜底扫描：
/// 按原始文本扫描 `ident(` 形式，防止语法损坏或超深嵌套绕过黑名单。
fn scan_raw_blacklist_text(text: &str, found: &mut Vec<String>) {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = text[start..i].to_ascii_lowercase();
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'(' {
                if let Some(group) = function_group(&ident) {
                    let hit = format!("{ident}（{group}）");
                    if !found.contains(&hit) {
                        found.push(hit);
                    }
                }
            }
        } else {
            i += 1;
        }
    }
}

fn scan_blacklist_inner(dialect: Dialect, tokens: &[Token], depth: usize, found: &mut Vec<String>) {
    let word = |index: usize| -> Option<String> {
        match tokens.get(index)? {
            Token::Word(word) => Some(word.value.to_ascii_lowercase()),
            _ => None,
        }
    };
    let word_or_string = |index: usize| -> Option<String> {
        match tokens.get(index)? {
            Token::Word(word) => Some(word.value.to_ascii_lowercase()),
            Token::SingleQuotedString(text)
            | Token::DoubleQuotedString(text)
            | Token::EscapedStringLiteral(text)
            | Token::UnicodeStringLiteral(text) => Some(text.to_ascii_lowercase()),
            Token::DollarQuotedString(dollar) => Some(dollar.value.to_ascii_lowercase()),
            _ => None,
        }
    };
    let push_unique = |found: &mut Vec<String>, hit: String| {
        if !found.contains(&hit) {
            found.push(hit);
        }
    };
    let scan_pg_body = |body: &str, found: &mut Vec<String>| {
        if depth + 1 >= MAX_BODY_SCAN_DEPTH {
            scan_raw_blacklist_text(body, found);
            return;
        }
        match Tokenizer::new(&PostgreSqlDialect {}, body).tokenize() {
            Ok(inner) => {
                let compact: Vec<Token> = inner
                    .into_iter()
                    .filter(|token| !matches!(token, Token::Whitespace(_)))
                    .collect();
                scan_blacklist_inner(dialect, &compact, depth + 1, found);
            }
            Err(_) => {
                // 失败即关闭：内嵌函数体分词失败时既扫原始文本，也显式记入黑名单（升级 L3 并拦截 AI）
                scan_raw_blacklist_text(body, found);
                push_unique(
                    found,
                    "函数体词法异常（无法确认不含黑名单函数）".to_string(),
                );
            }
        }
    };
    for index in 0..tokens.len() {
        if matches!(tokens.get(index), Some(Token::LParen)) {
            if let Some(name) = word(index.wrapping_sub(1)) {
                if let Some(group) = function_group(&name) {
                    push_unique(found, format!("{name}（{group}）"));
                }
            }
        }
        // SQL Server 的 WAITFOR DELAY / BULK INSERT / EXEC xp_cmdshell / SHUTDOWN / RECONFIGURE / DBCC 等
        if let Some(name) = word(index) {
            let unquoted = unquoted_keyword(tokens.get(index));
            if unquoted.as_deref() == Some("waitfor") {
                push_unique(found, "waitfor（休眠与压力）".to_string());
            } else if BARE_MSSQL_DANGEROUS.contains(&name.as_str()) {
                if let Some(group) = function_group(&name) {
                    push_unique(found, format!("{name}（{group}）"));
                }
            } else if dialect == Dialect::Mssql {
                match unquoted.as_deref() {
                    Some("shutdown") => {
                        push_unique(found, "SHUTDOWN（系统管理高危指令）".to_string());
                    }
                    Some("reconfigure") => {
                        push_unique(found, "RECONFIGURE（系统管理高危指令）".to_string());
                    }
                    Some("dbcc") => {
                        push_unique(found, "DBCC（系统管理高危指令）".to_string());
                    }
                    Some("backup")
                        if matches!(
                            unquoted_keyword(tokens.get(index + 1)).as_deref(),
                            Some("database" | "log")
                        ) =>
                    {
                        push_unique(found, "BACKUP（服务器文件与备份）".to_string());
                    }
                    Some("restore")
                        if matches!(
                            unquoted_keyword(tokens.get(index + 1)).as_deref(),
                            Some("database" | "log")
                        ) =>
                    {
                        push_unique(found, "RESTORE（服务器文件与恢复）".to_string());
                    }
                    Some("exec" | "execute") => {
                        // 在对象定义（触发器/存储过程/函数）体内出现 EXEC/EXECUTE 或任意动态 SQL 执行（EXEC('...')）均按高危拦截
                        let is_create_def =
                            unquoted_keyword(tokens.first()).as_deref() == Some("create");
                        let next = tokens.get(index + 1);
                        let is_dynamic = matches!(
                            next,
                            Some(
                                Token::LParen
                                    | Token::SingleQuotedString(_)
                                    | Token::NationalStringLiteral(_)
                            )
                        );
                        if is_create_def || is_dynamic {
                            push_unique(found, "EXEC（动态或过程执行）".to_string());
                        }
                        if let Some(
                            Token::SingleQuotedString(body) | Token::NationalStringLiteral(body),
                        ) = next
                        {
                            if let Ok(inner) = Tokenizer::new(&MsSqlDialect {}, body).tokenize() {
                                let inner: Vec<Token> = inner
                                    .into_iter()
                                    .filter(|t| !matches!(t, Token::Whitespace(_)))
                                    .collect();
                                scan_blacklist_inner(Dialect::Mssql, &inner, 1, found);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if unquoted_keyword(tokens.get(index)).as_deref() == Some("bulk")
            && unquoted_keyword(tokens.get(index + 1)).as_deref() == Some("insert")
        {
            push_unique(found, "BULK INSERT（文件与系统）".to_string());
        }
        // MySQL 把查询结果写进服务器上的文件
        if unquoted_keyword(tokens.get(index)).as_deref() == Some("into")
            && matches!(
                unquoted_keyword(tokens.get(index + 1)).as_deref(),
                Some("outfile") | Some("dumpfile")
            )
        {
            push_unique(found, "INTO OUTFILE（导出服务器文件）".to_string());
        }
        // PostgreSQL 用 C / internal / 非受信任脚本语言写的函数能执行任意原生代码或访问系统资源
        // （无论写成 LANGUAGE c、LANGUAGE 'c'、LANGUAGE E'c'、LANGUAGE $$c$$ 还是 LANGUAGE U&'c' 一律拦住）
        if unquoted_keyword(tokens.get(index)).as_deref() == Some("language") {
            match word_or_string(index + 1).as_deref() {
                Some("c") => push_unique(found, "LANGUAGE C（加载原生代码）".to_string()),
                Some("internal") => {
                    push_unique(found, "LANGUAGE internal（调用内部原生函数）".to_string())
                }
                Some(untrusted @ ("plpython3u" | "plpythonu" | "plperlu" | "pltclu" | "plsh")) => {
                    push_unique(
                        found,
                        format!("LANGUAGE {untrusted}（非受信任脚本语言，可访问系统资源）"),
                    );
                }
                _ => {}
            }
        }
        // PostgreSQL 函数 / 存储过程体可能写在 `$$ … $$`、`AS '…'` 或 `AS E'…'` 里：
        // 递归把里面的词元（含嵌套 `$inner$ … $inner$`）也扫一遍，防止把黑名单函数藏进函数体
        if dialect == Dialect::Postgres {
            match tokens.get(index) {
                Some(Token::DollarQuotedString(body)) => scan_pg_body(&body.value, found),
                Some(Token::SingleQuotedString(body) | Token::EscapedStringLiteral(body))
                    if index > 0 && is_word(tokens.get(index - 1), "as") =>
                {
                    scan_pg_body(body, found);
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// sqlparser 认不全的函数 / 存储过程 / 触发器创建语句（严格单句、失败即关闭）
// ---------------------------------------------------------------------------

/// 当 `sqlparser` 解析失败时，按方言尝试严格单句兜底：
/// 1. 函数 / 存储过程 / 触发器（含 SQL Server `CREATE OR ALTER`）；
/// 2. SQL Server `ALTER TABLE … ALTER COLUMN <col> <type> [NULL | NOT NULL]`。
fn fallback_ddl(
    dialect: Dialect,
    tokens: &[Token],
    sql: &str,
    blacklisted: &[String],
    placeholders: usize,
) -> Option<Analyzed> {
    if let Some(analyzed) = routine_or_trigger_ddl(dialect, tokens, sql, blacklisted) {
        return Some(analyzed);
    }
    if dialect == Dialect::Mssql {
        if let Some(analyzed) = mssql_alter_column_ddl(tokens, sql, blacklisted, placeholders) {
            return Some(analyzed);
        }
    }
    None
}

/// 严格核对 SQL Server `ALTER TABLE <table> ALTER COLUMN <col> <type> [NULL | NOT NULL]`：
/// 返回 `(规范化表名, 列名, 合成单列 CREATE TABLE 里的列定义)`；任何分号拼接或多余子句一律返回 `None`。
pub(crate) fn parse_mssql_alter_column(sql: &str) -> Option<(ObjectName, String, ast::ColumnDef)> {
    if sql.len() > MAX_SQL_BYTES {
        return None;
    }
    let tokens: Vec<Token> = Tokenizer::new(&MsSqlDialect {}, sql)
        .tokenize()
        .ok()?
        .into_iter()
        .filter(|token| !matches!(token, Token::Whitespace(_)))
        .collect();
    if tokens.len() > MAX_TOKENS {
        return None;
    }
    let mut slice = tokens.as_slice();
    while matches!(slice.last(), Some(Token::EOF)) {
        slice = &slice[..slice.len() - 1];
    }
    if matches!(slice.last(), Some(Token::SemiColon)) {
        slice = &slice[..slice.len() - 1];
    }
    // 绝不允许中间出现分号，防拼接第二条语句
    if slice.is_empty() || slice.iter().any(|t| matches!(t, Token::SemiColon)) {
        return None;
    }
    let mut i = 0usize;
    if !is_word(slice.get(i), "alter") || !is_word(slice.get(i + 1), "table") {
        return None;
    }
    i += 2;
    let table_start = i;
    let _table_plain = parse_ident_path(Dialect::Mssql, slice, &mut i)?;
    let table_end = i;
    if !is_word(slice.get(i), "alter") || !is_word(slice.get(i + 1), "column") {
        return None;
    }
    i += 2;
    let col_name = ident_text(Dialect::Mssql, slice.get(i)?)?;
    i += 1;
    let tail = &slice[i..];
    if tail.is_empty() {
        return None;
    }
    // 校验 tail 括号必须平衡且不可穿透外层合成 `CREATE TABLE (... )`
    let mut tail_depth: isize = 0;
    for tok in tail {
        match tok {
            Token::LParen => tail_depth += 1,
            Token::RParen => {
                tail_depth -= 1;
                if tail_depth < 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    if tail_depth != 0 {
        return None;
    }
    let table_sql = slice[table_start..table_end]
        .iter()
        .map(ToString::to_string)
        .collect::<String>();
    let tail_sql = tail
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    let synthetic = format!(
        "CREATE TABLE {table_sql} ({} {tail_sql})",
        Dialect::Mssql.quote_ident(&col_name)
    );
    let parsed = parse(Dialect::Mssql, &synthetic)?;
    let [Statement::CreateTable(create)] = parsed.as_slice() else {
        return None;
    };
    if !create.constraints.is_empty()
        || !matches!(create.table_options, ast::CreateTableOptions::None)
        || create.query.is_some()
        || create.columns.len() != 1
    {
        return None;
    }
    let col_def = create.columns[0].clone();
    if col_def.name.value != col_name {
        return None;
    }
    // T-SQL ALTER COLUMN 只允许改数据类型与可选 NULL / NOT NULL（不带 DEFAULT / CHECK / CONSTRAINT 等）
    let mut null_opts = 0usize;
    for opt in &col_def.options {
        if opt.name.is_some() {
            return None;
        }
        match opt.option {
            ast::ColumnOption::Null | ast::ColumnOption::NotNull => null_opts += 1,
            _ => return None,
        }
    }
    if null_opts > 1 {
        return None;
    }
    Some((create.name.clone(), col_name, col_def))
}

fn mssql_alter_column_ddl(
    _tokens: &[Token],
    sql: &str,
    blacklisted: &[String],
    placeholders: usize,
) -> Option<Analyzed> {
    let (table_name, _, _) = parse_mssql_alter_column(sql)?;
    let plain_table = plain_name(Dialect::Mssql, &table_name);
    let mut level = Level::L2;
    let mut reasons = vec!["修改表结构：已有的数据可能被改写或丢失".to_string()];
    if !blacklisted.is_empty() {
        level = Level::L3;
        reasons.push(format!(
            "用到了黑名单里的函数或写法：{}",
            blacklisted.join("、")
        ));
    }
    let clean_sql = sql.strip_suffix(';').unwrap_or(sql).trim().to_string();
    Some(Analyzed {
        sql: clean_sql,
        verb: "ALTER TABLE",
        category: Category::Ddl,
        level,
        reasons,
        tables: vec![plain_table],
        definitions: Vec::new(),
        cascade: false,
        target: None,
        is_query: false,
        blacklisted: blacklisted.to_vec(),
        placeholders,
        refused: None,
        has_credentials: has_credentials(sql),
        shape: None,
        created: None,
        or_replace: false,
        temporary: false,
    })
}

/// `CREATE [OR REPLACE | OR ALTER] [DEFINER=…] FUNCTION / PROCEDURE / TRIGGER` 的严格单句识别器。
///
/// sqlparser 0.64 不支持 MySQL 的 `CREATE FUNCTION / PROCEDURE`、PostgreSQL 的 `CREATE OR REPLACE PROCEDURE`、
/// SQLite 的 `CREATE TRIGGER IF NOT EXISTS` 以及部分 SQL Server T-SQL 对象定义写法。这里只在 `sqlparser`
/// 解析失败时兜底，并且坚持失败即关闭：只认明确匹配的**单条**对象定义语句，任何多句拼接、括号/块不平衡或未知尾随词元
/// 都返回 `None`（由上层按"无法解析"拒绝）。黑名单与凭据检查已经在外层跑完，这里照常带上。
fn routine_or_trigger_ddl(
    dialect: Dialect,
    tokens: &[Token],
    sql: &str,
    blacklisted: &[String],
) -> Option<Analyzed> {
    // 去掉末尾的 EOF 和至多一个结尾分号；多余的词元一律不跳过
    let mut slice = tokens;
    while matches!(slice.last(), Some(Token::EOF)) {
        slice = &slice[..slice.len() - 1];
    }
    if matches!(slice.last(), Some(Token::SemiColon)) {
        slice = &slice[..slice.len() - 1];
    }
    if slice.is_empty() {
        return None;
    }

    // 第一道门：整段必须恰好是一条结构平衡的语句，顶层中间不能有分号（防止 `; DROP TABLE …` 夹带第二句）
    if !is_single_balanced_definition(dialect, slice) {
        return None;
    }

    let mut i = 0usize;
    if !is_word(slice.get(i), "create") {
        return None;
    }
    i += 1;

    // 可选修饰符：按方言收紧（PG / MySQL 用 OR REPLACE，SQL Server 用 OR ALTER）
    let mut or_replace = false;
    if dialect == Dialect::Mssql {
        if is_word(slice.get(i), "or") && is_word(slice.get(i + 1), "alter") {
            or_replace = true;
            i += 2;
        }
    } else if dialect != Dialect::Sqlite
        && is_word(slice.get(i), "or")
        && is_word(slice.get(i + 1), "replace")
    {
        or_replace = true;
        i += 2;
    }
    if dialect == Dialect::Mysql && is_word(slice.get(i), "definer") {
        skip_mysql_definer(slice, &mut i)?;
    }
    let mut temporary = false;
    if dialect == Dialect::Sqlite
        && (is_word(slice.get(i), "temp") || is_word(slice.get(i), "temporary"))
    {
        temporary = true;
        i += 1;
    }
    if dialect == Dialect::Postgres && is_word(slice.get(i), "constraint") {
        i += 1;
    }

    let kind = match unquoted_keyword(slice.get(i)).as_deref() {
        Some("view") if dialect == Dialect::Mssql => ObjectKind::View,
        Some("function") if dialect != Dialect::Sqlite => ObjectKind::Function,
        Some("procedure") if dialect != Dialect::Sqlite => ObjectKind::Procedure,
        Some("proc") if dialect == Dialect::Mssql => ObjectKind::Procedure,
        Some("trigger") => ObjectKind::Trigger,
        _ => return None,
    };
    i += 1;

    // 可选 `IF NOT EXISTS`（SQLite / MySQL）
    if matches!(dialect, Dialect::Sqlite | Dialect::Mysql)
        && is_word(slice.get(i), "if")
        && is_word(slice.get(i + 1), "not")
        && is_word(slice.get(i + 2), "exists")
    {
        i += 3;
    }

    let name = parse_ident_path(dialect, slice, &mut i)?;

    let (def_kind, owner, args, reason_text) = match kind {
        ObjectKind::View => {
            // SQL Server `CREATE [OR ALTER] VIEW [dbo].[v] [(cols)] AS SELECT ...`
            let tail = &slice[i..];
            let has_as = tail.iter().position(|t| is_word(Some(t), "as"));
            if has_as.is_none_or(|pos| pos + 1 >= tail.len()) {
                return None;
            }
            ("view", None, None, "新建或替换视图")
        }
        ObjectKind::Function => {
            let param_tokens = take_paren_group(slice, &mut i)?;
            let body = &slice[i..];
            if !body.iter().any(|token| is_word(Some(token), "returns")) {
                return None;
            }
            if !valid_routine_body(dialect, body, true) {
                return None;
            }
            let args = if dialect == Dialect::Postgres {
                Some(extract_pg_input_types(param_tokens))
            } else {
                None
            };
            ("function", None, args, "新建数据库对象（函数）")
        }
        ObjectKind::Procedure => {
            let param_tokens = if dialect == Dialect::Mssql {
                if matches!(slice.get(i), Some(Token::LParen)) {
                    take_paren_group(slice, &mut i)?
                } else {
                    &[]
                }
            } else {
                take_paren_group(slice, &mut i)?
            };
            let body = &slice[i..];
            if !valid_routine_body(dialect, body, false) {
                return None;
            }
            let args = if dialect == Dialect::Postgres {
                Some(extract_pg_input_types(param_tokens))
            } else {
                None
            };
            ("procedure", None, args, "新建数据库对象（存储过程）")
        }
        ObjectKind::Trigger => {
            let owner = parse_trigger_tail(dialect, slice, i)?;
            ("trigger", Some(owner), None, "新建数据库对象（触发器）")
        }
        _ => return None,
    };

    let mut level = Level::L2;
    let mut reasons = vec![reason_text.to_string()];
    if !blacklisted.is_empty() {
        level = Level::L3;
        reasons.push(format!(
            "用到了黑名单里的函数或写法：{}",
            blacklisted.join("、")
        ));
    }
    let clean_sql = sql.strip_suffix(';').unwrap_or(sql).trim().to_string();
    Some(Analyzed {
        sql: clean_sql,
        verb: "CREATE",
        category: Category::Ddl,
        level,
        reasons,
        tables: Vec::new(),
        definitions: vec![Definition {
            kind: def_kind,
            name,
            owner,
            args,
        }],
        cascade: false,
        target: None,
        is_query: false,
        blacklisted: blacklisted.to_vec(),
        placeholders: 0,
        refused: None,
        has_credentials: has_credentials(sql),
        shape: None,
        created: Some(kind),
        or_replace,
        temporary,
    })
}

fn is_word(token: Option<&Token>, expected: &str) -> bool {
    unquoted_keyword(token).as_deref() == Some(expected)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Begin,
    Try,
    Catch,
    Case,
    If,
    Loop,
    While,
    Repeat,
}

/// 扫描词元中出现在圆括号内（覆盖 `WITH (UPDLOCK)`、无 `WITH` 的 `(TABLOCKX)`、子查询与 CTE）的 SQL Server 表级加锁提示。
fn has_mssql_lock_hint(tokens: &[Token]) -> bool {
    let mut depth = 0usize;
    for tok in tokens {
        match tok {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ if depth > 0 => {
                if let Some(kw) = unquoted_keyword(Some(tok)) {
                    if matches!(
                        kw.as_str(),
                        "updlock"
                            | "xlock"
                            | "holdlock"
                            | "tablock"
                            | "tablockx"
                            | "paglock"
                            | "serializable"
                            | "repeatableread"
                    ) {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

/// 当语句开头遇到 `IF (...)` 时，向前跳过配对括号，看紧跟其后的是不是不带引号的 `THEN`：
/// 是则属于 `IF (cond) THEN … END IF`，否则属于 `IF(a, b, c)` 函数调用。
fn is_parenthesized_if_statement(tokens: &[Token], lparen_idx: usize) -> bool {
    if !matches!(tokens.get(lparen_idx), Some(Token::LParen)) {
        return false;
    }
    let mut depth = 1usize;
    let mut pos = lparen_idx + 1;
    while pos < tokens.len() {
        match tokens[pos] {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth -= 1;
                if depth == 0 {
                    return is_word(tokens.get(pos + 1), "then");
                }
            }
            _ => {}
        }
        pos += 1;
    }
    false
}

/// 整段词元（已去掉末尾可选的一个分号）是否构成恰好一条括号与块都平衡的定义语句。
///
/// 规则：
/// - 只有不带引号的 SQL 关键字才能开关控制块（带引号的标识符如 `"case"` / `` `end` `` 一律不算）；
/// - 只有真正处于 `BEGIN … END` 复合块内部才允许顶层分号（绝不允许在 `CASE … END` 或 PG `AS $$…$$`
///   外围借 `CASE` 偷渡 `; DROP TABLE …`）；
/// - `END` 必须与栈顶控制块配对，且最外层 `BEGIN … END` 之后只允许出现与开头标签同名的单个标签词元。
fn is_single_balanced_definition(dialect: Dialect, tokens: &[Token]) -> bool {
    let mut parens = 0usize;
    let mut stack: Vec<BlockKind> = Vec::new();
    let mut saw_outer_begin = false;
    let mut closed_outer_begin = false;
    let mut expect_close: Option<BlockKind> = None;
    let mut at_stmt_start = false;
    let mut outer_begin_label: Option<String> = None;
    let mut skip_next_word = false;
    // T-SQL 顶层 `BEGIN TRY … END TRY BEGIN CATCH … END CATCH`：END TRY 后必须紧接 BEGIN CATCH
    let mut await_mssql_catch = false;
    let is_mssql = dialect == Dialect::Mssql;

    for (idx, token) in tokens.iter().enumerate() {
        if skip_next_word {
            skip_next_word = false;
            continue;
        }
        if closed_outer_begin {
            // MySQL 允许带标签的最外层 `lbl: BEGIN … END lbl` 末尾重复同一标签；此外不允许任何词元
            if let (Some(expected), Token::Word(word)) = (&outer_begin_label, token) {
                if word.value.eq_ignore_ascii_case(expected) {
                    outer_begin_label = None;
                    continue;
                }
            }
            return false;
        }
        let in_begin = stack
            .iter()
            .any(|k| matches!(k, BlockKind::Begin | BlockKind::Try | BlockKind::Catch));
        // `END IF` / `END LOOP` / `END WHILE` / `END REPEAT` / `END TRY` / `END CATCH` 必须紧跟收尾关键字
        if let Some(closing_kind) = expect_close.take() {
            match closing_kind {
                BlockKind::If => {
                    if !is_word(Some(token), "if") {
                        return false;
                    }
                    continue;
                }
                BlockKind::Loop => {
                    if !is_word(Some(token), "loop") {
                        return false;
                    }
                    continue;
                }
                BlockKind::While => {
                    if !is_word(Some(token), "while") {
                        return false;
                    }
                    continue;
                }
                BlockKind::Repeat => {
                    if !is_word(Some(token), "repeat") {
                        return false;
                    }
                    continue;
                }
                BlockKind::Try => {
                    if !is_word(Some(token), "try") {
                        return false;
                    }
                    if saw_outer_begin
                        && !stack.iter().any(|k| {
                            matches!(k, BlockKind::Begin | BlockKind::Try | BlockKind::Catch)
                        })
                    {
                        if !stack.is_empty() {
                            return false;
                        }
                        await_mssql_catch = true;
                    }
                    continue;
                }
                BlockKind::Catch => {
                    if !is_word(Some(token), "catch") {
                        return false;
                    }
                    if saw_outer_begin
                        && !stack.iter().any(|k| {
                            matches!(k, BlockKind::Begin | BlockKind::Try | BlockKind::Catch)
                        })
                    {
                        if !stack.is_empty() {
                            return false;
                        }
                        closed_outer_begin = true;
                    }
                    continue;
                }
                BlockKind::Case => {
                    if is_word(Some(token), "case") {
                        continue;
                    }
                }
                BlockKind::Begin => {}
            }
        }
        if await_mssql_catch {
            if matches!(token, Token::SemiColon) {
                continue;
            }
            if is_word(Some(token), "begin") && is_word(tokens.get(idx + 1), "catch") {
                await_mssql_catch = false;
                stack.push(BlockKind::Catch);
                skip_next_word = true;
                at_stmt_start = true;
                continue;
            }
            return false;
        }
        match token {
            // 只有在真正的 BEGIN … END 复合块里才允许语句分隔分号
            Token::SemiColon if parens == 0 && !in_begin => return false,
            Token::SemiColon if parens == 0 => {
                at_stmt_start = true;
                continue;
            }
            Token::LParen | Token::LBracket => {
                parens += 1;
                at_stmt_start = false;
                continue;
            }
            Token::RParen | Token::RBracket => {
                if parens == 0 {
                    return false;
                }
                parens -= 1;
                at_stmt_start = false;
                continue;
            }
            Token::Colon if parens == 0 && in_begin => {
                // 标签之后（如 `lp: LOOP`）算一条新语句的开头
                at_stmt_start = true;
                continue;
            }
            _ => {}
        }
        if parens > 0 {
            continue;
        }
        if let Some(word) = unquoted_keyword(Some(token)) {
            match word.as_str() {
                "begin" => {
                    // T-SQL `BEGIN TRAN[SACTION]` / `BEGIN DISTRIBUTED` / `BEGIN DIALOG` 不是复合块，没有配对 END
                    if is_mssql
                        && matches!(
                            unquoted_keyword(tokens.get(idx + 1)).as_deref(),
                            Some(
                                "tran" | "transaction" | "distributed" | "dialog" | "conversation"
                            )
                        )
                    {
                        at_stmt_start = false;
                        continue;
                    }
                    if !in_begin {
                        saw_outer_begin = true;
                        outer_begin_label =
                            if idx >= 2 && matches!(tokens.get(idx - 1), Some(Token::Colon)) {
                                match tokens.get(idx - 2) {
                                    Some(Token::Word(label))
                                        if !matches!(
                                            label.value.to_ascii_lowercase().as_str(),
                                            "begin"
                                                | "end"
                                                | "if"
                                                | "loop"
                                                | "while"
                                                | "repeat"
                                                | "case"
                                                | "then"
                                                | "else"
                                                | "do"
                                        ) =>
                                    {
                                        Some(label.value.to_ascii_lowercase())
                                    }
                                    _ => None,
                                }
                            } else {
                                None
                            };
                    }
                    if is_mssql && is_word(tokens.get(idx + 1), "try") {
                        stack.push(BlockKind::Try);
                        skip_next_word = true;
                    } else if is_mssql && is_word(tokens.get(idx + 1), "catch") {
                        stack.push(BlockKind::Catch);
                        skip_next_word = true;
                    } else {
                        stack.push(BlockKind::Begin);
                    }
                    at_stmt_start = true;
                }
                "case" => {
                    stack.push(BlockKind::Case);
                    at_stmt_start = false;
                }
                "loop" if !is_mssql && in_begin && at_stmt_start => {
                    stack.push(BlockKind::Loop);
                    at_stmt_start = true;
                }
                "while" if !is_mssql && in_begin && at_stmt_start => {
                    stack.push(BlockKind::While);
                    at_stmt_start = false;
                }
                "repeat"
                    if !is_mssql
                        && in_begin
                        && at_stmt_start
                        && !matches!(tokens.get(idx + 1), Some(Token::LParen)) =>
                {
                    stack.push(BlockKind::Repeat);
                    at_stmt_start = true;
                }
                "if" if !is_mssql
                    && in_begin
                    && at_stmt_start
                    && (!matches!(tokens.get(idx + 1), Some(Token::LParen))
                        || is_parenthesized_if_statement(tokens, idx + 1)) =>
                {
                    stack.push(BlockKind::If);
                    at_stmt_start = false;
                }
                "then" | "else" | "do" if in_begin => {
                    at_stmt_start = true;
                }
                "end" => {
                    let Some(popped) = stack.pop() else {
                        return false;
                    };
                    at_stmt_start = false;
                    expect_close = Some(popped);
                    if popped == BlockKind::Begin
                        && saw_outer_begin
                        && !stack.iter().any(|k| {
                            matches!(k, BlockKind::Begin | BlockKind::Try | BlockKind::Catch)
                        })
                    {
                        if !stack.is_empty() {
                            return false;
                        }
                        closed_outer_begin = true;
                        expect_close = None;
                    }
                }
                _ => {
                    at_stmt_start = false;
                }
            }
        } else {
            at_stmt_start = false;
        }
    }
    parens == 0
        && stack.is_empty()
        && !await_mssql_catch
        && !matches!(
            expect_close,
            Some(
                BlockKind::If
                    | BlockKind::Loop
                    | BlockKind::While
                    | BlockKind::Repeat
                    | BlockKind::Try
                    | BlockKind::Catch
            )
        )
}

/// 跳过 MySQL 的 `DEFINER = CURRENT_USER [()]` 或 `DEFINER = user@host`（考虑 MySqlDialect 把 `@` 当标识符字符）。
fn skip_mysql_definer(tokens: &[Token], i: &mut usize) -> Option<()> {
    if !is_word(tokens.get(*i), "definer") {
        return None;
    }
    *i += 1;
    if !matches!(tokens.get(*i), Some(Token::Eq)) {
        return None;
    }
    *i += 1;
    if is_word(tokens.get(*i), "current_user") {
        *i += 1;
        if matches!(tokens.get(*i), Some(Token::LParen))
            && matches!(tokens.get(*i + 1), Some(Token::RParen))
        {
            *i += 2;
        }
        return Some(());
    }
    // `user@host`、`\`user\`@\`host\``、`'user'@'host'`、`\`user\`@host` 等写法
    let first = tokens.get(*i)?;
    match first {
        Token::Word(w) if w.quote_style.is_none() && w.value.contains('@') => {
            *i += 1;
            return Some(());
        }
        Token::Word(_) | Token::SingleQuotedString(_) => {
            *i += 1;
        }
        _ => return None,
    }
    match tokens.get(*i) {
        Some(Token::AtSign) => {
            *i += 1;
            if matches!(
                tokens.get(*i),
                Some(Token::Word(_) | Token::SingleQuotedString(_))
            ) {
                *i += 1;
            }
        }
        Some(Token::Word(w)) if w.quote_style.is_none() && w.value == "@" => {
            *i += 1;
            if matches!(
                tokens.get(*i),
                Some(Token::Word(_) | Token::SingleQuotedString(_))
            ) {
                *i += 1;
            } else {
                return None;
            }
        }
        Some(Token::Word(w)) if w.quote_style.is_none() && w.value.starts_with('@') => {
            *i += 1;
        }
        _ => {}
    }
    Some(())
}

/// 解析 1 段或 2 段对象名（`name` 或 `schema.name`）；PostgreSQL 未加引号的标识符按规范折成小写。
fn parse_ident_path(dialect: Dialect, tokens: &[Token], i: &mut usize) -> Option<String> {
    let first = ident_text(dialect, tokens.get(*i)?)?;
    *i += 1;
    if matches!(tokens.get(*i), Some(Token::Period)) {
        *i += 1;
        let second = ident_text(dialect, tokens.get(*i)?)?;
        *i += 1;
        Some(format!("{first}.{second}"))
    } else {
        Some(first)
    }
}

fn ident_text(dialect: Dialect, token: &Token) -> Option<String> {
    match token {
        Token::Word(word) => {
            if dialect == Dialect::Postgres && word.quote_style.is_none() {
                Some(word.value.to_ascii_lowercase())
            } else {
                Some(word.value.clone())
            }
        }
        Token::DoubleQuotedString(text) => Some(text.clone()),
        _ => None,
    }
}

/// 取一对平衡的 `(...)`，返回括号里面的词元切片并把下标推到 `)` 之后。
fn take_paren_group<'a>(tokens: &'a [Token], i: &mut usize) -> Option<&'a [Token]> {
    if !matches!(tokens.get(*i), Some(Token::LParen)) {
        return None;
    }
    let start = *i + 1;
    let mut depth = 1usize;
    let mut pos = start;
    while pos < tokens.len() {
        match tokens[pos] {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth -= 1;
                if depth == 0 {
                    *i = pos + 1;
                    return Some(&tokens[start..pos]);
                }
            }
            _ => {}
        }
        pos += 1;
    }
    None
}

/// 校验函数 / 存储过程体的基本结构，防止残缺或胡写的片段被当成合法定义。
fn valid_routine_body(dialect: Dialect, body: &[Token], is_function: bool) -> bool {
    if body.is_empty() {
        return false;
    }
    match dialect {
        Dialect::Postgres => {
            // PostgreSQL：要么 `AS <字符串 / E'…' / $$…$$>`，要么 SQL 标准的 `BEGIN ATOMIC … END`
            let has_as_body = body.windows(2).any(|pair| {
                is_word(Some(&pair[0]), "as")
                    && matches!(
                        pair[1],
                        Token::DollarQuotedString(_)
                            | Token::SingleQuotedString(_)
                            | Token::EscapedStringLiteral(_)
                    )
            });
            let has_begin_atomic = body
                .windows(2)
                .any(|pair| is_word(Some(&pair[0]), "begin") && is_word(Some(&pair[1]), "atomic"));
            has_as_body || (has_begin_atomic && is_word(body.last(), "end"))
        }
        Dialect::Mysql => {
            // MySQL / MariaDB：要么 `BEGIN … END` 复合块，要么函数有 `RETURN …`，要么过程有非空单句体
            let has_begin = body.iter().any(|token| is_word(Some(token), "begin"));
            if has_begin {
                return true;
            }
            if is_function {
                // 单句函数必须包含 `RETURN <非空表达式>`
                body.iter()
                    .position(|token| is_word(Some(token), "return"))
                    .is_some_and(|pos| pos + 1 < body.len())
            } else {
                // 单句存储过程跳过头部特性后还必须有实际的语句词元
                let mut pos = 0;
                while pos < body.len() {
                    let three_word = ((is_word(body.get(pos), "reads")
                        || is_word(body.get(pos), "modifies"))
                        && is_word(body.get(pos + 1), "sql")
                        && is_word(body.get(pos + 2), "data"))
                        || (is_word(body.get(pos), "sql")
                            && is_word(body.get(pos + 1), "security")
                            && (is_word(body.get(pos + 2), "definer")
                                || is_word(body.get(pos + 2), "invoker")));
                    let two_word = (is_word(body.get(pos), "not")
                        && is_word(body.get(pos + 1), "deterministic"))
                        || ((is_word(body.get(pos), "no")
                            || is_word(body.get(pos), "contains")
                            || is_word(body.get(pos), "language"))
                            && is_word(body.get(pos + 1), "sql"))
                        || (is_word(body.get(pos), "comment")
                            && matches!(body.get(pos + 1), Some(Token::SingleQuotedString(_))));
                    if three_word {
                        pos += 3;
                    } else if two_word {
                        pos += 2;
                    } else if is_word(body.get(pos), "deterministic") {
                        pos += 1;
                    } else {
                        break;
                    }
                }
                pos < body.len()
            }
        }
        Dialect::Mssql => {
            // T-SQL 函数 / 存储过程：必须包含 `AS` 且后面有非空语句体（`BEGIN … END` 或单句 `RETURN` / `SELECT` 等）
            body.iter()
                .position(|token| is_word(Some(token), "as"))
                .is_some_and(|pos| {
                    let after_as = &body[pos + 1..];
                    if after_as.is_empty() {
                        return false;
                    }
                    if is_function {
                        after_as.iter().any(|t| is_word(Some(t), "return"))
                    } else {
                        true
                    }
                })
        }
        Dialect::Sqlite => false,
    }
}

/// 解析触发器名字之后的部分，返回触发器挂在哪张表上。
fn parse_trigger_tail(dialect: Dialect, tokens: &[Token], mut i: usize) -> Option<String> {
    // SQL Server T-SQL 语法：`ON <table> [WITH ...] (AFTER | FOR | INSTEAD OF) <INSERT|UPDATE|DELETE [, ...]> AS <body...>`
    if dialect == Dialect::Mssql {
        if !is_word(tokens.get(i), "on") {
            return None;
        }
        i += 1;
        let table = parse_ident_path(dialect, tokens, &mut i)?;
        // 可选 `WITH ENCRYPTION` / `WITH EXECUTE AS ...` 跳过直到 AFTER / FOR / INSTEAD
        while i < tokens.len()
            && !is_word(tokens.get(i), "after")
            && !is_word(tokens.get(i), "for")
            && !is_word(tokens.get(i), "instead")
        {
            if is_word(tokens.get(i), "as") {
                return None;
            }
            i += 1;
        }
        if is_word(tokens.get(i), "after") || is_word(tokens.get(i), "for") {
            i += 1;
        } else if is_word(tokens.get(i), "instead") && is_word(tokens.get(i + 1), "of") {
            i += 2;
        } else {
            return None;
        }
        let mut saw_event = false;
        loop {
            if is_word(tokens.get(i), "insert")
                || is_word(tokens.get(i), "update")
                || is_word(tokens.get(i), "delete")
            {
                saw_event = true;
                i += 1;
            } else {
                break;
            }
            if matches!(tokens.get(i), Some(Token::Comma)) {
                i += 1;
                continue;
            }
            break;
        }
        if !saw_event || !is_word(tokens.get(i), "as") {
            return None;
        }
        i += 1;
        let body = &tokens[i..];
        return (!body.is_empty()).then_some(table);
    }
    // 时机：BEFORE / AFTER / INSTEAD OF（SQLite 可省略）
    if is_word(tokens.get(i), "before") || is_word(tokens.get(i), "after") {
        i += 1;
    } else if is_word(tokens.get(i), "instead") && is_word(tokens.get(i + 1), "of") {
        i += 2;
    } else if dialect != Dialect::Sqlite {
        return None;
    }

    // 至少一个事件（INSERT / DELETE / TRUNCATE / UPDATE [OF cols]），PostgreSQL 支持用 OR 串起多个
    let mut saw_event = false;
    loop {
        if is_word(tokens.get(i), "insert")
            || is_word(tokens.get(i), "delete")
            || is_word(tokens.get(i), "truncate")
        {
            saw_event = true;
            i += 1;
        } else if is_word(tokens.get(i), "update") {
            saw_event = true;
            i += 1;
            if is_word(tokens.get(i), "of") {
                i += 1;
                // 跳过 `OF col1, col2` 直到 `ON` 或 `OR`
                while i < tokens.len()
                    && !is_word(tokens.get(i), "on")
                    && !is_word(tokens.get(i), "or")
                {
                    i += 1;
                }
            }
        } else {
            break;
        }
        if is_word(tokens.get(i), "or") {
            i += 1;
            continue;
        }
        break;
    }
    if !saw_event || !is_word(tokens.get(i), "on") {
        return None;
    }
    i += 1;
    let table = parse_ident_path(dialect, tokens, &mut i)?;
    let tail = &tokens[i..];
    if tail.is_empty() {
        return None;
    }
    let body_ok = match dialect {
        Dialect::Sqlite => {
            // SQLite 触发器必须以 `BEGIN … END` 结尾且块内非空
            let begin = tail.iter().position(|token| is_word(Some(token), "begin"));
            begin.is_some_and(|pos| pos + 2 < tail.len() && is_word(tail.last(), "end"))
        }
        Dialect::Postgres => {
            // PostgreSQL 触发器必须有 `EXECUTE FUNCTION|PROCEDURE name(…)`
            tail.windows(2).any(|pair| {
                is_word(Some(&pair[0]), "execute")
                    && (is_word(Some(&pair[1]), "function") || is_word(Some(&pair[1]), "procedure"))
            }) && matches!(tail.last(), Some(Token::RParen))
        }
        Dialect::Mysql => {
            // MySQL 触发器必须有 `FOR EACH ROW` 且后面跟着非空语句体
            tail.windows(3)
                .position(|w| {
                    is_word(Some(&w[0]), "for")
                        && is_word(Some(&w[1]), "each")
                        && is_word(Some(&w[2]), "row")
                })
                .is_some_and(|pos| pos + 3 < tail.len())
        }
        Dialect::Mssql => unreachable!("MSSQL 触发器在上方专用分支处理"),
    };
    body_ok.then_some(table)
}

/// 从 PostgreSQL 函数 / 存储过程参数词元里提取输入参数的类型列表（供 `to_regprocedure` 使用）。
///
/// 借用 `sqlparser` 对 `DROP FUNCTION _f(…)` 的解析能力，先去掉每个参数末尾的 `DEFAULT …` / `= …`，
/// 就能准确识别带名字、带模式（IN/OUT/INOUT/VARIADIC）和复合类型（如 `timestamp with time zone`、`integer[]`）。
fn extract_pg_input_types(param_tokens: &[Token]) -> String {
    if param_tokens.is_empty() {
        return String::new();
    }
    // 按顶层逗号分成逐个参数，并去掉每个参数里的默认值部分
    let mut cleaned_args = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut segments: Vec<&[Token]> = Vec::new();
    for (idx, token) in param_tokens.iter().enumerate() {
        match token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => {
                segments.push(&param_tokens[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    segments.push(&param_tokens[start..]);

    for seg in segments {
        let mut cut = seg.len();
        let mut d = 0usize;
        for (idx, token) in seg.iter().enumerate() {
            match token {
                Token::LParen | Token::LBracket => d += 1,
                Token::RParen | Token::RBracket => d = d.saturating_sub(1),
                Token::Eq if d == 0 => {
                    cut = idx;
                    break;
                }
                _ if d == 0 && is_word(Some(token), "default") => {
                    cut = idx;
                    break;
                }
                _ => {}
            }
        }
        let head = &seg[..cut];
        if !head.is_empty() {
            let text = head
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" ");
            cleaned_args.push(text);
        }
    }

    let synthetic = format!("DROP FUNCTION _dbharbor_sig({})", cleaned_args.join(", "));
    if let Ok(mut parser) = Parser::new(&PostgreSqlDialect {}).try_with_sql(&synthetic) {
        if let Ok(mut stmts) = parser.parse_statements() {
            if let Some(Statement::DropFunction(drop)) = stmts.pop() {
                if let Some(first) = drop.func_desc.first() {
                    if let Some(args) = &first.args {
                        return function_input_types(args);
                    }
                }
            }
        }
    }
    // 整段参数未能被 sqlparser 解析时，逐个参数解析或按模式/参数名剥离，避免把参数名和 OUT 传给 to_regprocedure
    let mut fallback = Vec::new();
    for seg in &cleaned_args {
        let single = format!("DROP FUNCTION _dbharbor_sig({seg})");
        if let Ok(mut parser) = Parser::new(&PostgreSqlDialect {}).try_with_sql(&single) {
            if let Ok(mut stmts) = parser.parse_statements() {
                if let Some(Statement::DropFunction(drop)) = stmts.pop() {
                    if let Some(args) = drop.func_desc.first().and_then(|f| f.args.as_deref()) {
                        let parsed = function_input_types(args);
                        if !parsed.is_empty() {
                            fallback.push(parsed);
                        }
                        continue;
                    }
                }
            }
        }
        let mut parts: Vec<&str> = seg.split_whitespace().collect();
        if let Some(first) = parts.first().map(|s| s.to_ascii_lowercase()) {
            if first == "out" {
                continue;
            }
            if matches!(first.as_str(), "in" | "inout" | "variadic") {
                parts.remove(0);
            }
        }
        // 多于一个词且首词不是复合类型前缀（如 double precision / character varying / timestamp with time zone）时，去掉参数名
        if parts.len() >= 2
            && !matches!(
                parts[0].to_ascii_lowercase().as_str(),
                "double" | "character" | "time" | "timestamp" | "bit" | "national" | "interval"
            )
        {
            parts.remove(0);
        }
        if !parts.is_empty() {
            fallback.push(parts.join(" "));
        }
    }
    fallback.join(", ")
}

/// 提取 PostgreSQL 函数 / 存储过程的输入参数类型列表（去掉 `OUT` 参数、参数名和默认值），
/// 与 `to_regprocedure` 接受的写法一致。
fn function_input_types(args: &[ast::OperateFunctionArg]) -> String {
    args.iter()
        .filter(|arg| !matches!(arg.mode, Some(ast::ArgMode::Out)))
        .map(|arg| arg.data_type.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn procedure_input_types(params: &[ast::ProcedureParam]) -> String {
    params
        .iter()
        .filter(|param| !matches!(param.mode, Some(ast::ArgMode::Out)))
        .map(|param| param.data_type.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn count_placeholders(dialect: Dialect, tokens: &[Token]) -> usize {
    let mut count = 0;
    for token in tokens {
        match token {
            Token::Placeholder(text) => {
                let numbered = text
                    .strip_prefix('$')
                    .or_else(|| {
                        (dialect == Dialect::Mssql)
                            .then(|| text.strip_prefix("@P").or_else(|| text.strip_prefix("@p")))
                            .flatten()
                    })
                    .and_then(|digits| digits.parse::<usize>().ok());
                match numbered {
                    // `$1`、`@P1`… 按最大的编号算
                    Some(number) if number > 0 => count = count.max(number),
                    _ => count += 1,
                }
            }
            Token::Word(word) if dialect == Dialect::Mssql && word.quote_style.is_none() => {
                // MsSqlDialect 把 `@P1` 分成普通词元：仅识别形如 `@P<正整数>` 的位置编号参数
                if let Some(digits) = word
                    .value
                    .strip_prefix("@P")
                    .or_else(|| word.value.strip_prefix("@p"))
                {
                    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                        if let Ok(number) = digits.parse::<usize>() {
                            if number > 0 {
                                count = count.max(number);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    count
}

/// 对象名按方言规范取出来：去掉引号，各段用点连接；PostgreSQL 未加引号的标识符折成小写。
fn plain_name(dialect: Dialect, name: &ObjectName) -> String {
    name.0
        .iter()
        .map(|part| match part {
            ObjectNamePart::Identifier(ident) => {
                if dialect == Dialect::Postgres && ident.quote_style.is_none() {
                    ident.value.to_ascii_lowercase()
                } else {
                    ident.value.clone()
                }
            }
            ObjectNamePart::Function(_) => part.to_string(),
        })
        .collect::<Vec<_>>()
        .join(".")
}

struct Grader<'a> {
    text: String,
    verb: &'static str,
    category: Category,
    level: Level,
    reasons: Vec<String>,
    tables: Vec<String>,
    definitions: Vec<Definition>,
    cascade: bool,
    target: Option<String>,
    is_query: bool,
    blacklisted: Vec<String>,
    placeholders: usize,
    refused: Option<String>,
    has_credentials: bool,
    shape: Option<WriteShape>,
    created: Option<ObjectKind>,
    or_replace: bool,
    temporary: bool,
    dialect: Dialect,
    /// 当前在一条查询里（公共表表达式里的 DML 要算作"查询带写入"）。
    in_query: bool,
    /// 这段 SQL 里按小写排好的关键字序列，用来按词做补充判断。
    words: &'a [String],
    blacklist: &'a [String],
}

impl<'a> Grader<'a> {
    fn new(
        text: String,
        words: &'a [String],
        blacklist: &'a [String],
        placeholders: usize,
        dialect: Dialect,
    ) -> Self {
        Self {
            text,
            verb: "",
            category: Category::Read,
            level: Level::L0,
            reasons: Vec::new(),
            tables: Vec::new(),
            definitions: Vec::new(),
            cascade: false,
            target: None,
            is_query: false,
            blacklisted: Vec::new(),
            placeholders,
            refused: None,
            has_credentials: false,
            shape: None,
            created: None,
            or_replace: false,
            temporary: false,
            dialect,
            in_query: false,
            words,
            blacklist,
        }
    }

    fn at_least(&mut self, level: Level, reason: &str) {
        if level > self.level {
            self.level = level;
        }
        let reason = reason.to_string();
        if !self.reasons.contains(&reason) {
            self.reasons.push(reason);
        }
    }

    fn refuse(&mut self, reason: &str) {
        self.level = Level::L3;
        self.refused = Some(reason.to_string());
    }

    fn plain(&self, name: &ObjectName) -> String {
        plain_name(self.dialect, name)
    }

    fn table(&mut self, name: &ObjectName) {
        let name = self.plain(name);
        if !self.tables.contains(&name) {
            self.tables.push(name);
        }
    }

    /// 语句点到的一个视图、索引、触发器、函数或存储过程：执行前留下它的定义。
    fn definition(
        &mut self,
        kind: &'static str,
        name: &ObjectName,
        owner: Option<&ObjectName>,
        args: Option<String>,
    ) {
        let entry = Definition {
            kind,
            name: self.plain(name),
            owner: owner.map(|o| self.plain(o)),
            args,
        };
        if !self.definitions.contains(&entry) {
            self.definitions.push(entry);
        }
    }

    fn set_category(&mut self, category: Category) {
        // 类别只升不降：一条查询里带着写入，整句按写入算
        if category_rank(category) > category_rank(self.category) {
            self.category = category;
        }
    }

    /// 递归巡检表达式内的子查询（封堵子查询中的 FOR UPDATE / 表锁提示等绕过）。
    fn expr(&mut self, expr: &ast::Expr) {
        match expr {
            ast::Expr::Subquery(q) | ast::Expr::Exists { subquery: q, .. } => self.query(q),
            ast::Expr::In { expr, target, .. } => {
                self.expr(expr);
                match target {
                    ast::InTarget::Subquery(q) => self.query(q),
                    ast::InTarget::List(list) => {
                        for item in list {
                            self.expr(item);
                        }
                    }
                    ast::InTarget::Unnest(e) => self.expr(e),
                    ast::InTarget::Table { name, .. } => self.table(name),
                }
            }
            ast::Expr::BinaryOp { left, right, .. } => {
                self.expr(left);
                self.expr(right);
            }
            ast::Expr::UnaryOp { expr, .. }
            | ast::Expr::Nested(expr)
            | ast::Expr::IsNull(expr)
            | ast::Expr::IsNotNull(expr)
            | ast::Expr::Cast { expr, .. } => self.expr(expr),
            ast::Expr::AnyOp { left, right, .. } | ast::Expr::AllOp { left, right, .. } => {
                self.expr(left);
                self.expr(right);
            }
            ast::Expr::Between {
                expr, low, high, ..
            } => {
                self.expr(expr);
                self.expr(low);
                self.expr(high);
            }
            ast::Expr::Case {
                operand,
                conditions,
                else_result,
                ..
            } => {
                if let Some(op) = operand {
                    self.expr(op);
                }
                for cw in conditions {
                    self.expr(&cw.condition);
                    self.expr(&cw.result);
                }
                if let Some(el) = else_result {
                    self.expr(el);
                }
            }
            ast::Expr::Tuple(items) => {
                for item in items {
                    self.expr(item);
                }
            }
            ast::Expr::Function(func) => match &func.args {
                ast::FunctionArguments::List(list) => {
                    for arg in &list.args {
                        let inner = match arg {
                            ast::FunctionArg::Unnamed(e)
                            | ast::FunctionArg::Named { arg: e, .. }
                            | ast::FunctionArg::ExprNamed { arg: e, .. } => e,
                        };
                        if let ast::FunctionArgExpr::Expr(e) = inner {
                            self.expr(e);
                        }
                    }
                }
                ast::FunctionArguments::Subquery(q) => self.query(q),
                ast::FunctionArguments::None => {}
            },
            _ => {}
        }
    }

    /// 查询的 FROM 部分：表、子查询、JOIN（含 JOIN ON 子查询）。
    fn from(&mut self, from: &TableWithJoins) {
        self.relation(&from.relation);
        for join in &from.joins {
            self.relation(&join.relation);
            let constraint = match &join.join_operator {
                ast::JoinOperator::Join(c)
                | ast::JoinOperator::Inner(c)
                | ast::JoinOperator::Left(c)
                | ast::JoinOperator::LeftOuter(c)
                | ast::JoinOperator::Right(c)
                | ast::JoinOperator::RightOuter(c)
                | ast::JoinOperator::FullOuter(c)
                | ast::JoinOperator::Semi(c)
                | ast::JoinOperator::LeftSemi(c)
                | ast::JoinOperator::RightSemi(c)
                | ast::JoinOperator::Anti(c)
                | ast::JoinOperator::LeftAnti(c)
                | ast::JoinOperator::RightAnti(c) => Some(c),
                _ => None,
            };
            if let Some(ast::JoinConstraint::On(expr)) = constraint {
                self.expr(expr);
            }
        }
    }

    fn relation(&mut self, relation: &TableFactor) {
        match relation {
            TableFactor::Table {
                name, with_hints, ..
            } => {
                self.table(name);
                if self.dialect == Dialect::Mssql
                    && with_hints.iter().any(|hint| {
                        let upper = hint.to_string().to_ascii_uppercase();
                        matches!(
                            upper.as_str(),
                            "UPDLOCK"
                                | "XLOCK"
                                | "HOLDLOCK"
                                | "TABLOCK"
                                | "TABLOCKX"
                                | "PAGLOCK"
                                | "SERIALIZABLE"
                                | "REPEATABLEREAD"
                        )
                    })
                {
                    self.at_least(
                        Level::L2,
                        "查询带表级加锁提示（UPDLOCK / XLOCK / TABLOCK 等），会挡住别的会话的写入",
                    );
                }
            }
            TableFactor::Derived { subquery, .. } => self.query(subquery),
            TableFactor::NestedJoin {
                table_with_joins, ..
            } => self.from(table_with_joins),
            _ => {}
        }
    }

    fn query(&mut self, query: &Query) {
        let was_in_query = self.in_query;
        self.in_query = true;
        if !query.locks.is_empty() {
            self.at_least(
                Level::L2,
                "查询要求给行加锁（FOR UPDATE 等），会挡住别的会话的写入",
            );
        }
        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                self.query(&cte.query);
            }
        }
        self.body(&query.body);
        self.in_query = was_in_query;
    }

    fn body(&mut self, body: &SetExpr) {
        match body {
            SetExpr::Select(select) => {
                self.is_query = true;
                for from in &select.from {
                    self.from(from);
                }
                for item in &select.projection {
                    match item {
                        ast::SelectItem::UnnamedExpr(e)
                        | ast::SelectItem::ExprWithAlias { expr: e, .. } => self.expr(e),
                        _ => {}
                    }
                }
                if let Some(sel) = &select.selection {
                    self.expr(sel);
                }
                if let Some(hav) = &select.having {
                    self.expr(hav);
                }
                if select.into.is_some() {
                    // `SELECT … INTO 新表`（或 SQLite 的 `INTO 新表`）会建表；导出文件在词元扫描里拦
                    self.set_category(Category::Ddl);
                    self.at_least(Level::L2, "SELECT INTO 会新建一张表");
                }
            }
            SetExpr::Query(inner) => self.query(inner),
            SetExpr::SetOperation { left, right, .. } => {
                self.body(left);
                self.body(right);
            }
            SetExpr::Values(_) | SetExpr::Table(_) => self.is_query = true,
            SetExpr::Insert(statement) => self.statement(statement),
            SetExpr::Update(statement) => self.statement(statement),
            SetExpr::Delete(statement) => self.statement(statement),
            SetExpr::Merge(statement) => {
                // `WITH ... MERGE INTO <table>` 必须同样走 Statement::Merge 提取目标表以拍整表快照
                self.statement(statement);
            }
        }
    }

    fn statement(&mut self, statement: &Statement) {
        self.has_credentials = has_credentials(&self.text);
        // 被拉黑的函数一律按最高风险处理；AI 来源另外直接拒绝（见 `safety`）
        if !self.blacklist.is_empty() {
            self.blacklisted = self.blacklist.to_vec();
            let names = self.blacklisted.join("、");
            self.at_least(Level::L3, &format!("用到了黑名单里的函数或写法：{names}"));
        }
        match statement {
            Statement::Query(query) => {
                self.verb = "SELECT";
                self.query(query);
            }
            Statement::Insert(insert) => {
                self.verb = "INSERT";
                self.insert(insert);
            }
            Statement::Update(update) => {
                self.verb = "UPDATE";
                self.update(update);
            }
            Statement::Delete(delete) => {
                self.verb = "DELETE";
                self.delete(delete);
            }
            Statement::Explain {
                analyze, statement, ..
            } => {
                self.verb = "EXPLAIN";
                if *analyze {
                    // EXPLAIN ANALYZE 会真的执行里面的语句：按内层语句的类别处理
                    self.statement(statement);
                    self.verb = "EXPLAIN ANALYZE";
                    self.is_query = false;
                    if self.category != Category::Read {
                        // 写入是真的发生了，但语句的形式留不了逐行镜像：只靠整表快照保护
                        self.shape = None;
                        self.at_least(Level::L2, "EXPLAIN ANALYZE 会真的执行里面的写入");
                    } else {
                        self.at_least(Level::L1, "EXPLAIN ANALYZE 会真的执行里面的语句");
                    }
                } else {
                    // 普通的 EXPLAIN 只出执行计划、不执行；黑名单函数的判定照旧保留
                    self.is_query = false;
                }
            }
            Statement::ExplainTable { .. } => self.verb = "DESCRIBE",
            Statement::ShowVariable { .. }
            | Statement::ShowVariables { .. }
            | Statement::ShowTables { .. }
            | Statement::ShowColumns { .. }
            | Statement::ShowFunctions { .. }
            | Statement::ShowCreate { .. }
            | Statement::ShowCatalogs { .. }
            | Statement::ShowDatabases { .. }
            | Statement::ShowProcessList { .. }
            | Statement::ShowSchemas { .. }
            | Statement::ShowCharset { .. }
            | Statement::ShowObjects { .. }
            | Statement::ShowViews { .. }
            | Statement::ShowCollation { .. }
            | Statement::ShowStatus { .. } => {
                self.verb = "SHOW";
                self.is_query = false;
            }
            Statement::Pragma { name, value, is_eq } => {
                self.verb = "PRAGMA";
                let reading = value.is_none() && !*is_eq;
                let name = self.plain(name).to_ascii_lowercase();
                if reading && READ_ONLY_PRAGMAS.contains(&name.as_str()) {
                    self.is_query = false;
                } else {
                    self.set_category(Category::Admin);
                    self.at_least(
                        Level::L2,
                        if reading {
                            "这条 PRAGMA 可能有副作用，不在只读清单里"
                        } else {
                            "PRAGMA 会修改数据库或连接的设置"
                        },
                    );
                }
            }
            Statement::Set(_) => {
                self.verb = "SET";
                if let Some(reason) = protected_setting(self.words) {
                    self.refuse(reason);
                } else {
                    self.set_category(Category::Admin);
                    self.level = self.level.max(Level::L1);
                }
            }
            Statement::Reset { .. } => {
                self.verb = "RESET";
                if let Some(reason) = protected_setting(self.words) {
                    self.refuse(reason);
                } else {
                    self.set_category(Category::Admin);
                    self.level = self.level.max(Level::L1);
                }
            }
            Statement::StartTransaction { .. }
            | Statement::Commit { .. }
            | Statement::Rollback { .. }
            | Statement::Savepoint { .. }
            | Statement::ReleaseSavepoint { .. } => {
                self.verb = "事务控制";
                self.set_category(Category::Admin);
                self.refuse("事务由 DBHarbor 的闸门统一开启和提交，语句里不能自己开关事务");
            }
            Statement::Truncate(truncate) => {
                self.verb = "TRUNCATE";
                self.set_category(Category::Ddl);
                for target in &truncate.table_names {
                    self.table(&target.name);
                }
                self.at_least(Level::L2, "TRUNCATE 清空整张表，没有 WHERE 可言");
            }
            Statement::Drop {
                object_type,
                names,
                cascade,
                table,
                ..
            } => {
                self.verb = "DROP";
                self.set_category(if is_account(object_type) {
                    Category::Admin
                } else {
                    Category::Ddl
                });
                // CASCADE 会连带删掉依赖它的对象（PostgreSQL 里建立在表 / 视图上的视图）：那些定义也要留下
                self.cascade = *cascade
                    && matches!(
                        object_type,
                        ast::ObjectType::Table
                            | ast::ObjectType::View
                            | ast::ObjectType::MaterializedView
                            | ast::ObjectType::Database
                            | ast::ObjectType::Schema
                    );
                if self.cascade
                    && matches!(
                        object_type,
                        ast::ObjectType::Table
                            | ast::ObjectType::View
                            | ast::ObjectType::MaterializedView
                    )
                {
                    self.at_least(
                        Level::L2,
                        "CASCADE 会连带删掉依赖它的对象（比如建立在它上面的视图）",
                    );
                }
                match object_type {
                    ast::ObjectType::Database | ast::ObjectType::Schema => {
                        // SQLite 没有"数据库 / 模式"这一层：这种语句执行时只会报错，不必先给所有的表留快照
                        if self.dialect == Dialect::Sqlite {
                            self.refuse("SQLite 没有数据库或模式这一层，这条语句在这里执行不了");
                            return;
                        }
                        for name in names {
                            self.table(name);
                        }
                        if *object_type == ast::ObjectType::Database {
                            self.at_least(Level::L3, "删除整个数据库");
                            self.verb = "DROP DATABASE";
                        } else {
                            self.at_least(Level::L3, "删除整个模式");
                            self.verb = "DROP SCHEMA";
                        }
                    }
                    ast::ObjectType::Role | ast::ObjectType::User | ast::ObjectType::Group => {
                        self.at_least(Level::L3, "删除账号或角色");
                    }
                    // 删掉之前先留下它们的定义：表靠整表快照，其余靠"定义快照"
                    ast::ObjectType::Table => {
                        for name in names {
                            self.table(name);
                        }
                        self.at_least(Level::L2, "删除表");
                    }
                    ast::ObjectType::View | ast::ObjectType::MaterializedView => {
                        for name in names {
                            self.definition("view", name, None, None);
                        }
                        self.at_least(Level::L2, "删除视图");
                    }
                    ast::ObjectType::Index => {
                        for name in names {
                            self.definition("index", name, table.as_ref(), None);
                        }
                        self.at_least(Level::L2, "删除索引");
                    }
                    // 序列、类型……的定义 DBHarbor 取不到：删掉之后没法从这里恢复，不执行
                    _ => self.refuse(UNKEPT_DEFINITION),
                }
            }
            Statement::DropTrigger(ast::DropTrigger {
                trigger_name,
                table_name,
                option,
                ..
            }) => {
                self.verb = "DROP";
                self.set_category(Category::Ddl);
                self.definition("trigger", trigger_name, table_name.as_ref(), None);
                self.cascade = *option == Some(ast::ReferentialAction::Cascade);
                if self.cascade {
                    self.at_least(Level::L2, "CASCADE 会连带删掉依赖它的对象");
                }
                self.at_least(Level::L2, "删除触发器");
            }
            Statement::DropFunction(drop) => {
                self.verb = "DROP";
                self.set_category(Category::Ddl);
                if self.dialect == Dialect::Sqlite {
                    self.refuse("SQLite 不支持存储函数或存储过程");
                    return;
                }
                for func in &drop.func_desc {
                    let args = if self.dialect == Dialect::Postgres {
                        func.args.as_deref().map(function_input_types)
                    } else {
                        None
                    };
                    self.definition("function", &func.name, None, args);
                }
                self.cascade = drop.drop_behavior == Some(ast::DropBehavior::Cascade);
                if self.cascade {
                    self.at_least(
                        Level::L2,
                        "CASCADE 会连带删掉依赖它的对象（比如调用它的触发器或视图）",
                    );
                }
                self.at_least(Level::L2, "删除函数");
            }
            Statement::DropProcedure {
                proc_desc,
                drop_behavior,
                ..
            } => {
                self.verb = "DROP";
                self.set_category(Category::Ddl);
                if self.dialect == Dialect::Sqlite {
                    self.refuse("SQLite 不支持存储函数或存储过程");
                    return;
                }
                for proc in proc_desc {
                    let args = if self.dialect == Dialect::Postgres {
                        proc.args.as_deref().map(function_input_types)
                    } else {
                        None
                    };
                    self.definition("procedure", &proc.name, None, args);
                }
                self.cascade = *drop_behavior == Some(ast::DropBehavior::Cascade);
                if self.cascade {
                    self.at_least(Level::L2, "CASCADE 会连带删掉依赖它的对象");
                }
                self.at_least(Level::L2, "删除存储过程");
            }
            Statement::DropDomain(_)
            | Statement::DropOperator(_)
            | Statement::DropOperatorFamily(_)
            | Statement::DropOperatorClass(_)
            | Statement::DropPolicy(_)
            | Statement::DropRule(_) => {
                self.verb = "DROP";
                self.set_category(Category::Ddl);
                self.refuse(UNKEPT_DEFINITION);
            }
            Statement::CreateTable(create) => {
                self.verb = "CREATE TABLE";
                self.set_category(Category::Ddl);
                self.table(&create.name);
                self.at_least(Level::L2, "新建或修改表结构");
            }
            Statement::CreateVirtualTable { name, .. } => {
                self.verb = "CREATE VIRTUAL TABLE";
                self.set_category(Category::Ddl);
                self.table(name);
                self.at_least(Level::L2, "新建虚拟表（可能加载扩展模块）");
            }
            Statement::CreateView(create) => {
                self.verb = "CREATE VIEW";
                self.set_category(Category::Ddl);
                self.created = Some(ObjectKind::View);
                self.or_replace = if self.dialect == Dialect::Mssql {
                    create.or_alter
                } else {
                    create.or_replace
                };
                self.temporary = create.temporary;
                // 已经存在的视图：替换或覆盖之前先留下旧的定义
                self.definition("view", &create.name, None, None);
                self.at_least(Level::L2, "新建或替换视图");
            }
            Statement::CreateIndex(create) => {
                self.verb = "CREATE INDEX";
                self.set_category(Category::Ddl);
                self.table(&create.table_name);
                self.at_least(Level::L2, "新建索引");
            }
            Statement::CreateSchema { .. } => {
                self.verb = "CREATE SCHEMA";
                self.set_category(Category::Ddl);
                self.at_least(Level::L2, "新建模式");
            }
            Statement::CreateDatabase { db_name, .. } => {
                self.verb = "CREATE DATABASE";
                self.table(db_name);
                self.set_category(Category::Ddl);
                self.at_least(Level::L2, "新建数据库");
            }
            Statement::CreateFunction(create) => {
                self.verb = "CREATE";
                self.set_category(Category::Ddl);
                if self.dialect == Dialect::Sqlite {
                    self.refuse("SQLite 不支持存储函数或存储过程");
                    return;
                }
                self.created = Some(ObjectKind::Function);
                self.or_replace = if self.dialect == Dialect::Mssql {
                    create.or_alter
                } else {
                    create.or_replace
                };
                if self.dialect == Dialect::Mssql {
                    // T-SQL 函数里的 `@p1` 是形参 / 局部变量名，不是外部绑定占位符
                    self.placeholders = 0;
                }
                let args = if self.dialect == Dialect::Postgres {
                    create.args.as_deref().map(function_input_types)
                } else {
                    None
                };
                self.definition("function", &create.name, None, args);
                self.at_least(Level::L2, "新建数据库对象（函数）");
            }
            Statement::CreateProcedure {
                or_alter,
                name,
                params,
                ..
            } => {
                self.verb = "CREATE";
                self.set_category(Category::Ddl);
                if self.dialect == Dialect::Sqlite {
                    self.refuse("SQLite 不支持存储函数或存储过程");
                    return;
                }
                self.created = Some(ObjectKind::Procedure);
                self.or_replace = self.dialect == Dialect::Mssql && *or_alter;
                if self.dialect == Dialect::Mssql {
                    self.placeholders = 0;
                }
                let args = if self.dialect == Dialect::Postgres {
                    params.as_deref().map(procedure_input_types)
                } else {
                    None
                };
                self.definition("procedure", name, None, args);
                self.at_least(Level::L2, "新建数据库对象（存储过程）");
            }
            Statement::CreateTrigger(create) => {
                self.verb = "CREATE";
                self.set_category(Category::Ddl);
                self.created = Some(ObjectKind::Trigger);
                self.or_replace = if self.dialect == Dialect::Mssql {
                    create.or_alter
                } else {
                    create.or_replace
                };
                self.temporary = create.temporary;
                if self.dialect == Dialect::Mssql {
                    self.placeholders = 0;
                }
                self.definition("trigger", &create.name, Some(&create.table_name), None);
                self.at_least(Level::L2, "新建数据库对象（触发器）");
            }
            Statement::CreateMacro { .. }
            | Statement::CreateSequence { .. }
            | Statement::CreateType { .. }
            | Statement::CreateDomain(_)
            | Statement::CreateCollation(_) => {
                self.verb = "CREATE";
                self.set_category(Category::Ddl);
                self.at_least(Level::L2, "新建数据库对象（函数、触发器、序列……）");
            }
            Statement::AlterTable(alter) => {
                self.verb = "ALTER TABLE";
                self.set_category(Category::Ddl);
                self.table(&alter.name);
                self.at_least(Level::L2, "修改表结构：已有的数据可能被改写或丢失");
            }
            Statement::AlterIndex { name, .. } => {
                self.verb = "ALTER";
                self.set_category(Category::Ddl);
                self.table(name);
                self.at_least(Level::L2, "修改数据库对象");
            }
            Statement::AlterView(alter) => {
                self.verb = "ALTER";
                self.set_category(Category::Ddl);
                self.definition("view", &alter.name, None, None);
                self.at_least(Level::L2, "修改视图");
            }
            Statement::AlterTrigger(alter) => {
                self.verb = "ALTER";
                self.set_category(Category::Ddl);
                let name = ObjectName(vec![ObjectNamePart::Identifier(alter.name.clone())]);
                self.definition("trigger", &name, Some(&alter.table_name), None);
                self.at_least(Level::L2, "修改触发器");
            }
            Statement::AlterFunction(alter) => {
                self.verb = "ALTER";
                self.set_category(Category::Ddl);
                if alter.kind == ast::AlterFunctionKind::Function {
                    let args = if self.dialect == Dialect::Postgres {
                        alter.function.args.as_deref().map(function_input_types)
                    } else {
                        None
                    };
                    self.definition("function", &alter.function.name, None, args);
                }
                self.at_least(Level::L2, "修改数据库对象");
            }
            Statement::AlterType(_) | Statement::AlterCollation(_) => {
                self.verb = "ALTER";
                self.set_category(Category::Ddl);
                self.at_least(Level::L2, "修改数据库对象");
            }
            Statement::AlterSchema(_)
            | Statement::AlterOperator { .. }
            | Statement::AlterOperatorFamily { .. }
            | Statement::AlterOperatorClass { .. }
            | Statement::AlterTextSearch { .. }
            | Statement::RenameTable { .. } => {
                self.verb = "ALTER";
                self.set_category(Category::Ddl);
                self.at_least(Level::L2, "修改数据库对象");
            }
            Statement::CreateUser { .. } | Statement::AlterUser { .. } => {
                self.verb = "账号";
                self.set_category(Category::Admin);
                self.at_least(Level::L3, "创建或修改账号");
            }
            Statement::CreateRole(_) | Statement::AlterRole { .. } => {
                self.verb = "角色";
                self.set_category(Category::Admin);
                self.at_least(Level::L3, "创建或修改角色");
            }
            Statement::Grant(_)
            | Statement::GrantRole(_)
            | Statement::Deny(_)
            | Statement::Revoke(_)
            | Statement::RevokeRole(_)
            | Statement::AlterDefaultPrivileges(_) => {
                self.verb = "权限";
                self.set_category(Category::Admin);
                self.at_least(Level::L3, "授予或收回权限");
            }
            Statement::Kill { .. } => {
                self.verb = "KILL";
                self.set_category(Category::Admin);
                self.at_least(Level::L3, "终止别的会话");
            }
            Statement::Flush { .. } => {
                self.verb = "FLUSH";
                self.set_category(Category::Admin);
                self.at_least(Level::L3, "刷新服务器的内部状态（含权限表）");
            }
            Statement::CreateExtension(_)
            | Statement::DropExtension(_)
            | Statement::Install { .. }
            | Statement::Load { .. } => {
                self.verb = "扩展";
                self.set_category(Category::Admin);
                self.at_least(
                    Level::L3,
                    "安装、加载或移除扩展：扩展能执行数据库之外的代码",
                );
            }
            Statement::CreateSecret { .. }
            | Statement::CreateServer(_)
            | Statement::CreateForeignDataWrapper(_)
            | Statement::CreateUserMapping(_)
            | Statement::CreateForeignTable(_)
            | Statement::CreateConnector { .. }
            | Statement::CreateStage { .. }
            | Statement::CreateFileFormat { .. }
            | Statement::CreateWarehouse(_)
            | Statement::CreatePolicy(_)
            | Statement::CreateRule(_) => {
                self.verb = "CREATE";
                self.set_category(Category::Ddl);
                self.at_least(Level::L3, "新建带外部访问或凭据的对象");
            }
            Statement::AlterSession { .. } => {
                self.verb = "ALTER SESSION";
                if let Some(reason) = protected_setting(self.words) {
                    self.refuse(reason);
                } else {
                    self.set_category(Category::Admin);
                    self.level = self.level.max(Level::L1);
                }
            }
            Statement::Call(_) => {
                self.verb = "CALL";
                self.set_category(Category::Admin);
                self.at_least(Level::L2, "调用存储过程：它内部做了什么，这里看不到");
            }
            Statement::Lock { .. } | Statement::LockTables { .. } | Statement::UnlockTables => {
                self.verb = "LOCK";
                self.set_category(Category::Admin);
                self.at_least(Level::L2, "显式加表锁，会挡住别的会话");
            }
            Statement::Analyze { .. }
            | Statement::Vacuum(_)
            | Statement::OptimizeTable { .. }
            | Statement::RefreshMaterializedView { .. }
            | Statement::Cache { .. }
            | Statement::UNCache { .. } => {
                self.verb = "维护";
                self.set_category(Category::Admin);
                self.at_least(Level::L2, "维护操作：会改动数据库内部的物理结构");
            }
            Statement::Comment { .. } => {
                self.verb = "COMMENT";
                self.set_category(Category::Ddl);
                self.at_least(Level::L2, "修改对象的注释");
            }
            Statement::NOTIFY { .. } => {
                self.verb = "NOTIFY";
                self.set_category(Category::Admin);
                self.level = self.level.max(Level::L1);
            }
            Statement::Discard { .. } => {
                self.verb = "DISCARD";
                self.set_category(Category::Admin);
                self.level = self.level.max(Level::L1);
            }
            Statement::Assert { .. } => {
                self.verb = "ASSERT";
            }
            Statement::Copy { .. }
            | Statement::CopyIntoSnowflake { .. }
            | Statement::Unload { .. }
            | Statement::ExportData { .. }
            | Statement::LoadData { .. }
            | Statement::Directory { .. }
            | Statement::Put { .. }
            | Statement::Remove { .. }
            | Statement::List { .. } => {
                self.verb = "导入导出";
                self.set_category(Category::Admin);
                self.at_least(Level::L3, "在数据库与文件之间搬运数据");
                self.refuse("批量导入导出要访问服务器上的文件或需要流式传输，闸门无法保证它可撤销");
            }
            Statement::AttachDatabase { .. } => {
                self.verb = "ATTACH";
                self.set_category(Category::Admin);
                self.at_least(Level::L3, "把另一个数据库文件挂到这条连接上");
                self.refuse("不能在语句里挂接别的数据库文件：请为它另建一个连接");
            }
            Statement::Use(_) => {
                self.verb = "USE";
                self.set_category(Category::Admin);
                self.refuse("不能在语句里切换数据库：请为它另建一个连接");
            }
            Statement::Prepare { .. }
            | Statement::Execute { .. }
            | Statement::Deallocate { .. }
            | Statement::Declare { .. }
            | Statement::Fetch { .. }
            | Statement::Open(_)
            | Statement::Close { .. }
            | Statement::LISTEN { .. }
            | Statement::UNLISTEN { .. } => {
                self.verb = "会话状态";
                self.set_category(Category::Admin);
                self.refuse(
                    "这条语句会改变连接的会话状态（预备语句、游标、监听），闸门无法为它留镜像",
                );
            }
            _ => {
                self.verb = "未识别";
                self.set_category(Category::Unknown);
                self.at_least(Level::L3, "无法识别的语句类型，按最高风险处理");
                self.refuse("无法识别的语句类型，不执行");
            }
        }
    }

    /// 语句自带的公共表表达式。里面只有读才算单表写：PostgreSQL 允许在公共表表达式里写入数据，
    /// 那些写入同样会真的执行，却不在语句的目标表上，留不了镜像。
    fn ctes_are_pure_reads(&mut self, with: Option<&ast::With>) -> bool {
        let Some(with) = with else {
            return true;
        };
        let (category, level) = (self.category, self.level);
        for cte in &with.cte_tables {
            self.query(&cte.query);
        }
        let pure = self.category == category && self.level == level;
        if !pure {
            self.at_least(
                Level::L2,
                "语句的公共表表达式里有写入或加锁，无法逐行留镜像",
            );
        }
        pure
    }

    fn insert(&mut self, insert: &ast::Insert) {
        let pure = self.ctes_are_pure_reads(
            insert
                .source
                .as_deref()
                .and_then(|source| source.with.as_ref()),
        );
        self.set_category(Category::Dml);
        let mut simple = pure;
        match &insert.table {
            ast::TableObject::TableName(name) => {
                self.table(name);
                self.target = Some(self.plain(name));
            }
            _ => simple = false,
        }
        let upsert = matches!(
            &insert.on,
            Some(ast::OnInsert::OnConflict(ast::OnConflict {
                action: ast::OnConflictAction::DoUpdate(_),
                ..
            })) | Some(ast::OnInsert::DuplicateKeyUpdate(_))
        );
        let replace = insert.replace_into || insert.or == Some(ast::SqliteOnConflict::Replace);
        if insert.overwrite || replace {
            simple = false;
            self.at_least(
                Level::L2,
                "覆盖式写入（REPLACE / INSERT OVERWRITE）会先删掉已有的行",
            );
        }
        if insert.returning.is_some() || insert.output.is_some() {
            simple = false;
            self.at_least(
                Level::L2,
                "带 RETURNING / OUTPUT 的 INSERT：返回的结果与逐行镜像对不上，只能靠整表快照保护",
            );
        }
        if upsert {
            simple = false;
            self.at_least(
                Level::L2,
                "UPSERT 冲突时会改写已有的行，事先不知道会改到哪一行",
            );
        }
        // 只有一行、值直接写在语句里的新增才能在读回之后定位到新行
        let single_row = matches!(
            insert.source.as_deref().map(|source| source.body.as_ref()),
            Some(ast::SetExpr::Values(values)) if values.rows.len() == 1
        );
        if !single_row {
            simple = false;
            self.at_least(
                Level::L2,
                "一次写入多行，或数据来自查询：事先不知道会写入哪些行，无法逐行留镜像",
            );
        }
        let insert_columns: Vec<String> = insert.columns.iter().map(|c| self.plain(c)).collect();
        if self.in_query {
            self.at_least(Level::L2, "查询里带着写入数据的公共表表达式");
        }
        if !simple {
            self.at_least(
                Level::L2,
                "这条 INSERT 的目标或形式不受支持，无法逐行留镜像",
            );
            return;
        }
        let table = self.target.clone().unwrap_or_default();
        let shape = WriteShape {
            kind: WriteKind::Insert,
            table,
            predicate: String::new(),
            set_columns: Vec::new(),
            set_exprs: Vec::new(),
            insert_columns,
        };
        // 公共表表达式里的写入整句按 L2 处理，不留逐行镜像
        if !self.in_query {
            self.shape = Some(shape);
        }
        // 数据来自一条查询：把它读到的表也列出来
        if let Some(source) = &insert.source {
            self.body(&source.body);
        }
        self.at_least(
            Level::L1,
            "新增行：执行后读回实际生成的主键，撤销时按主键删除",
        );
    }

    fn update(&mut self, update: &ast::Update) {
        self.set_category(Category::Dml);
        let mut single = true;
        // `LIMIT` / `ORDER BY` 里也可能有占位符：条件用到哪几个参数就对不上了。
        // `RETURNING` 返回的结果与逐行镜像对不上。
        if update.limit.is_some() || !update.order_by.is_empty() {
            single = false;
            self.at_least(
                Level::L2,
                "带 LIMIT / ORDER BY 的 UPDATE：条件用到哪些参数对不出来，无法逐行留镜像",
            );
        }
        if update.returning.is_some() || update.output.is_some() {
            single = false;
            self.at_least(
                Level::L2,
                "带 RETURNING / OUTPUT 的 UPDATE：返回的结果与逐行镜像对不上，只能靠整表快照保护",
            );
        }
        match &update.table.relation {
            TableFactor::Table { name, .. } => {
                self.table(name);
                self.target = Some(self.plain(name));
            }
            _ => single = false,
        }
        if !update.table.joins.is_empty() || update.from.is_some() {
            single = false;
        }
        if let Some(from) = &update.from {
            match from {
                ast::UpdateTableFromKind::BeforeSet(tables)
                | ast::UpdateTableFromKind::AfterSet(tables) => {
                    for table in tables {
                        self.from(table);
                    }
                }
            }
        }
        if self.in_query {
            self.at_least(Level::L2, "查询里带着修改数据的公共表表达式");
        }
        let mut set_columns = Vec::new();
        let mut set_exprs = Vec::new();
        for assignment in &update.assignments {
            match &assignment.target {
                AssignmentTarget::ColumnName(name) if name.0.len() == 1 => {
                    set_columns.push(self.plain(name));
                    set_exprs.push(assignment.value.to_string());
                }
                _ => single = false,
            }
        }
        let predicate = match &update.selection {
            Some(selection) => selection.to_string(),
            None => {
                self.at_least(Level::L2, "UPDATE 没有 WHERE：会改到表里的每一行");
                String::new()
            }
        };
        if !single || predicate.is_empty() {
            if !single {
                self.at_least(Level::L2, "多表 UPDATE 或带元组赋值，无法逐行留镜像");
            }
            return;
        }
        let shape = WriteShape {
            kind: WriteKind::Update,
            table: self.target.clone().unwrap_or_default(),
            predicate,
            set_columns,
            set_exprs,
            insert_columns: Vec::new(),
        };
        if !self.in_query {
            self.shape = Some(shape);
        }
        self.at_least(Level::L1, "按条件修改行：执行前把要改的行完整留底");
    }

    fn delete(&mut self, delete: &ast::Delete) {
        self.set_category(Category::Dml);
        let mut single = true;
        if delete.limit.is_some() || !delete.order_by.is_empty() {
            single = false;
            self.at_least(
                Level::L2,
                "带 LIMIT / ORDER BY 的 DELETE：条件用到哪些参数对不出来，无法逐行留镜像",
            );
        }
        if delete.returning.is_some() || delete.output.is_some() {
            single = false;
            self.at_least(
                Level::L2,
                "带 RETURNING / OUTPUT 的 DELETE：返回的结果与逐行镜像对不上，只能靠整表快照保护",
            );
        }
        let tables = match &delete.from {
            ast::FromTable::WithFromKeyword(tables) | ast::FromTable::WithoutKeyword(tables) => {
                tables
            }
        };
        if tables.len() == 1 {
            match &tables[0].relation {
                TableFactor::Table { name, .. } => {
                    self.table(name);
                    self.target = Some(self.plain(name));
                }
                _ => single = false,
            }
            if !tables[0].joins.is_empty() {
                single = false;
            }
        } else {
            single = false;
        }
        if !delete.tables.is_empty() || delete.using.is_some() {
            single = false;
        }
        if let Some(using) = &delete.using {
            for table in using {
                self.from(table);
            }
        }
        if self.in_query {
            self.at_least(Level::L2, "查询里带着删除数据的公共表表达式");
        }
        let predicate = match &delete.selection {
            Some(selection) => selection.to_string(),
            None => {
                self.at_least(Level::L2, "DELETE 没有 WHERE：会删掉表里的每一行");
                String::new()
            }
        };
        if !single || predicate.is_empty() {
            if !single {
                self.at_least(Level::L2, "多表 DELETE，无法逐行留镜像");
            }
            return;
        }
        let shape = WriteShape {
            kind: WriteKind::Delete,
            table: self.target.clone().unwrap_or_default(),
            predicate,
            set_columns: Vec::new(),
            set_exprs: Vec::new(),
            insert_columns: Vec::new(),
        };
        if !self.in_query {
            self.shape = Some(shape);
        }
        self.at_least(
            Level::L1,
            "按条件删除行：被删的行完整留底，可以从回收站恢复",
        );
    }
}

fn category_rank(category: Category) -> u8 {
    match category {
        Category::Read => 0,
        Category::Dml => 1,
        Category::Ddl => 2,
        Category::Admin => 3,
        Category::Unknown => 4,
    }
}

fn is_account(object_type: &ast::ObjectType) -> bool {
    matches!(
        object_type,
        ast::ObjectType::Role | ast::ObjectType::User | ast::ObjectType::Group
    )
}

/// 带括号参数也只是读出信息的 PRAGMA（`PRAGMA table_info(users)`）。
const TABLE_VALUED_PRAGMAS: &[&str] = &[
    "table_info",
    "index_list",
    "index_info",
    "index_xinfo",
    "foreign_key_list",
];

/// 只读的 PRAGMA：不带参数时只是读出信息。
const READ_ONLY_PRAGMAS: &[&str] = &[
    "table_info",
    "table_list",
    "index_list",
    "index_info",
    "index_xinfo",
    "foreign_key_list",
    "foreign_key_check",
    "database_list",
    "collation_list",
    "compile_options",
    "module_list",
    "pragma_list",
    "function_list",
    "user_version",
    "schema_version",
    "application_id",
    "freelist_count",
    "page_count",
    "page_size",
    "cache_size",
    "encoding",
    "auto_vacuum",
    "journal_mode",
    "locking_mode",
    "synchronous",
    "foreign_keys",
    "integrity_check",
    "quick_check",
    "max_page_count",
    "wal_autocheckpoint",
    "recursive_triggers",
    "reverse_unordered_selects",
    "trusted_schema",
    "secure_delete",
    "temp_store",
    "threadsafe",
    "hard_heap_limit",
    "soft_heap_limit",
    "analysis_limit",
    "busy_timeout",
    "cache_spill",
    "cell_size_check",
    "checkpoint_fullfsync",
    "data_version",
    "defer_foreign_keys",
    "fullfsync",
    "ignore_check_constraints",
    "legacy_alter_table",
    "mmap_size",
    "query_only",
    "read_uncommitted",
];

/// 由 DBHarbor 管理的会话参数：语句里改它们等于拆掉保护，一律拒绝。
const PROTECTED_SETTINGS: &[&str] = &[
    "statement_timeout",
    "lock_timeout",
    "idle_in_transaction_session_timeout",
    "transaction_read_only",
    "default_transaction_read_only",
    "transaction_isolation",
    "sql_safe_updates",
    "query_only",
    "max_execution_time",
    "max_statement_time",
    "innodb_lock_wait_timeout",
    "session_track_gtids",
    "sql_log_bin",
    "read_only",
    "super_read_only",
    "transaction",
    "session_authorization",
    "role",
    "writable_schema",
    "rowcount",
    "xact_abort",
    "identity_insert",
    "implicit_transactions",
    "nocount",
    "textsize",
    "statistics",
    "quoted_identifier",
    "arithabort",
    "ansi_nulls",
    "ansi_warnings",
    "ansi_padding",
    "ansi_defaults",
    "concat_null_yields_null",
    "numeric_roundabort",
    "dateformat",
    "language",
    "deadlock_priority",
    "context_info",
    "query_governor_cost_limit",
    "parseonly",
    "noexec",
    "fmtonly",
    "showplan_all",
    "showplan_text",
    "showplan_xml",
];

fn protected_setting(words: &[String]) -> Option<&'static str> {
    let text = words.join(" ");
    let touches_mode = text.contains("read only") || text.contains("read write");
    let touches = words
        .iter()
        .any(|word| PROTECTED_SETTINGS.contains(&word.as_str()));
    if touches_mode || touches {
        Some("这条语句会修改由 DBHarbor 管理的会话参数（超时、只读、事务模式等），不能执行")
    } else {
        None
    }
}

#[cfg(test)]
mod tests;
