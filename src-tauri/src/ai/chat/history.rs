//! AI 对话的本地存储 `chat.db`：每次对话的消息。
//!
//! 它**不是**审计库（AI 做过的每件事记在 `harbor.db` 的 `ai_events` 里）。这里丢了只是不方便，
//! 所以打不开时对话照常可用，只是历史存不下来、界面上如实说明。
//!
//! 不成为泄露口，靠的是结构而不是自觉：
//!
//! - 表里没有存放查询结果的地方。一条工具消息只有工具名、参数、状态和一句摘要（"返回 5 行、3 列"）；
//!   查出来的行只在内存里发给界面显示，从不落盘；
//! - 落盘的 SQL 一律脱敏口令（`sql::mask_credentials`）；
//! - 摘要与原因只收 DBHarbor 自己写的文字。数据库的报错原文可能回显语句里的字面量和约束名，不进这里；
//! - 用户的话和模型的回答原样保存——那是对话本身。模型在回答里引用过的数据会随回答落盘。
//!
//! 结构版本存在 `user_version` 里。不是自己的文件、版本对不上、表不全，一律报错而不是重建
//! （重建等于丢掉用户的对话）。

use std::{
    path::Path,
    sync::{Mutex, MutexGuard},
};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::ToolArguments;
use crate::{
    error::{AppError, ErrorCode},
    sql,
};

/// 结构版本。改表结构时加一，并写迁移。
const SCHEMA_VERSION: i64 = 1;
const TABLES: [&str; 2] = ["conversations", "messages"];

/// 一条消息的正文最多留这么多字符（用户的话由界面限制长度；模型的回答再长也截到这里）。
const MAX_TEXT_CHARS: usize = 100_000;
/// 工具消息的摘要、对话标题最多这么多字符。
const MAX_SUMMARY_CHARS: usize = 2_000;
const MAX_TITLE_CHARS: usize = 60;
/// 搜索词最长这么多字符。
const MAX_QUERY_CHARS: usize = 200;

const SCHEMA: &str = "
CREATE TABLE conversations (
    id            TEXT PRIMARY KEY,
    connection_id TEXT NOT NULL,
    title         TEXT NOT NULL,
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL
);
CREATE INDEX conversations_by_connection ON conversations (connection_id, updated_at);

CREATE TABLE messages (
    id              INTEGER PRIMARY KEY,
    conversation_id TEXT NOT NULL,
    role            TEXT NOT NULL,
    kind            TEXT NOT NULL DEFAULT '',
    text            TEXT,
    tool            TEXT,
    arguments       TEXT,
    status          TEXT,
    summary         TEXT,
    created_at      INTEGER NOT NULL
);
CREATE INDEX messages_by_conversation ON messages (conversation_id, id);
CREATE INDEX messages_by_time ON messages (created_at);
";

fn unavailable(err: impl std::fmt::Display) -> AppError {
    AppError::new(
        ErrorCode::Config,
        format!(
            "AI 助手的本地存储不可用（{err}）。对话不受影响，只是历史存不下来、以前的对话看不了；\
             请检查应用数据目录里的 chat.db"
        ),
    )
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

fn check_id(id: &str) -> Result<(), AppError> {
    let simple = !id.is_empty()
        && id.chars().count() <= 128
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
    if simple {
        Ok(())
    } else {
        Err(invalid("标识无效"))
    }
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn millis(value: i64) -> u64 {
    value.max(0) as u64
}

/// 按字符截断。
fn clipped(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// 一次工具调用的结局（落盘用的状态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    /// 执行了（查询返回了结果、写操作在用户确认后执行成功）。
    Done,
    /// 被规矩拦下，没有执行。
    Refused,
    /// 用户拒绝，或者提议过期作废，没有执行。
    Declined,
    /// 想执行但没有成功。
    Failed,
}

impl ToolStatus {
    fn name(self) -> &'static str {
        match self {
            ToolStatus::Done => "done",
            ToolStatus::Refused => "refused",
            ToolStatus::Declined => "declined",
            ToolStatus::Failed => "failed",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "done" => ToolStatus::Done,
            "refused" => ToolStatus::Refused,
            "declined" => ToolStatus::Declined,
            "failed" => ToolStatus::Failed,
            _ => return None,
        })
    }
}

/// 落盘的一条消息。经 IPC 与前端来往（src/lib/types.ts 的 StoredMessage）：判别字段是 `role`，字段名驼峰。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "role",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum StoredMessage {
    User {
        id: i64,
        text: String,
        created_at: u64,
    },
    Assistant {
        id: i64,
        text: String,
        /// 最终回答，还是调用工具之前的过程说明。
        kind: AnswerKind,
        created_at: u64,
    },
    /// 一次工具调用。`arguments` 是解析后的参数；模型给的工具名或参数不合法时为空。
    Tool {
        id: i64,
        /// 工具名。不认识的名字原样留着（"exec_sql"），看得出模型想干什么。
        name: String,
        arguments: Option<ToolArguments>,
        status: ToolStatus,
        /// 一句摘要：只有数字和说明，没有单元格的值。
        summary: String,
        created_at: u64,
    },
    /// 一轮没能正常结束时的说明（出错、被用户中止）。
    Notice {
        id: i64,
        text: String,
        created_at: u64,
    },
}

impl StoredMessage {
    pub fn id(&self) -> i64 {
        match self {
            StoredMessage::User { id, .. }
            | StoredMessage::Assistant { id, .. }
            | StoredMessage::Tool { id, .. }
            | StoredMessage::Notice { id, .. } => *id,
        }
    }

    #[cfg(test)]
    pub(crate) fn created_at(&self) -> u64 {
        match self {
            StoredMessage::User { created_at, .. }
            | StoredMessage::Assistant { created_at, .. }
            | StoredMessage::Tool { created_at, .. }
            | StoredMessage::Notice { created_at, .. } => *created_at,
        }
    }
}

/// 助手的一条消息是哪一种。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerKind {
    /// 一轮结束时模型的回答。下一次对话时回放给模型。
    Answer,
    /// 模型在调用工具之前说的话（"让我查一下……"）。只给人看，不回放。
    Note,
}

impl AnswerKind {
    fn name(self) -> &'static str {
        match self {
            AnswerKind::Answer => "answer",
            AnswerKind::Note => "note",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "answer" => AnswerKind::Answer,
            "note" => AnswerKind::Note,
            _ => return None,
        })
    }
}

/// 要追加的一条消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewMessage<'a> {
    User {
        text: &'a str,
    },
    Assistant {
        text: &'a str,
        kind: AnswerKind,
    },
    Tool {
        name: &'a str,
        arguments: Option<&'a ToolArguments>,
        status: ToolStatus,
        summary: &'a str,
    },
    Notice {
        text: &'a str,
    },
}

/// 对话列表里的一条。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationSummary {
    pub id: String,
    pub connection_id: String,
    pub title: String,
    pub message_count: u64,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Debug)]
pub struct ChatHistory {
    conn: Mutex<Connection>,
}

/// 锁被"毒化"说明上一次持有它的操作中途崩溃了。这里的锁只保护一条本地连接，重置它没有副作用。
fn locked(mutex: &Mutex<Connection>) -> MutexGuard<'_, Connection> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 落盘的工具参数：里面的 SQL 脱敏口令，其余原样。
fn stored_arguments(arguments: Option<&ToolArguments>) -> Result<Option<String>, AppError> {
    match arguments {
        None => Ok(None),
        Some(arguments) => {
            let masked = match arguments {
                ToolArguments::RunReadonlySql { sql } => ToolArguments::RunReadonlySql {
                    sql: sql::mask_credentials(sql),
                },
                ToolArguments::ExplainSql { sql } => ToolArguments::ExplainSql {
                    sql: sql::mask_credentials(sql),
                },
                ToolArguments::ProposeSqlChange { sql } => ToolArguments::ProposeSqlChange {
                    sql: sql::mask_credentials(sql),
                },
                other => other.clone(),
            };
            serde_json::to_string(&masked)
                .map(Some)
                .map_err(|err| AppError::internal(format!("对话记录序列化失败：{err}")))
        }
    }
}

/// LIKE 的通配符与转义符按字面量匹配。
fn escape_like(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

impl ChatHistory {
    /// 打开（必要时新建）`path` 上的对话历史。
    pub fn open(path: &Path) -> Result<Self, AppError> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|err| unavailable(format!("无法创建数据目录：{err}")))?;
        }
        let mut conn =
            Connection::open(path).map_err(|err| unavailable(format!("打不开 chat.db：{err}")))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(unavailable)?;
        // 先看清楚打开的是什么，再改任何设置：不是自己的文件、或者已经坏了，一个字节都不动
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|err| {
                unavailable(format!(
                    "chat.db 读不出来，它可能不是 SQLite 数据库、或者已经损坏：{err}"
                ))
            })?;
        let tables = |names: &[&str]| -> Result<i64, AppError> {
            let placeholders = vec!["?"; names.len()].join(", ");
            conn.query_row(
                &format!(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name IN ({placeholders})"
                ),
                rusqlite::params_from_iter(names),
                |row| row.get(0),
            )
            .map_err(unavailable)
        };
        match version {
            0 => {
                // 空的版本号：要么是新文件，要么是别人的文件
                let existing: i64 = conn
                    .query_row(
                        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(unavailable)?;
                if existing != 0 {
                    return Err(unavailable(
                        "chat.db 不是 DBHarbor 的文件（里面有别的表），没有动它",
                    ));
                }
            }
            SCHEMA_VERSION => {
                if tables(&TABLES)? != TABLES.len() as i64 {
                    return Err(unavailable(
                        "chat.db 的结构不完整（两张表少了一张），没有动它",
                    ));
                }
            }
            newer => {
                return Err(unavailable(format!(
                    "它由更新版本的 DBHarbor 创建（结构版本 {newer}，本版本只认到 {SCHEMA_VERSION}），请先升级应用"
                )));
            }
        }
        // 确认是自己的库（或者是个新文件）之后，才设置参数、建表。同步级别用 NORMAL：丢最后几句不致命
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
            .map_err(|err| unavailable(format!("初始化 chat.db 失败：{err}")))?;
        if version == 0 {
            let tx = conn
                .transaction()
                .map_err(|err| unavailable(format!("创建 chat.db 失败：{err}")))?;
            tx.execute_batch(SCHEMA)
                .map_err(|err| unavailable(format!("创建 chat.db 失败：{err}")))?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                .map_err(unavailable)?;
            tx.commit().map_err(unavailable)?;
        }
        // 文件可能被截断或改坏：每张表都读一次，读不了就当它坏了
        for table in TABLES {
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(|err| unavailable(format!("chat.db 里的 {table} 读不出来：{err}")))?;
        }
        // 旧库也可补建。统计被裁掉的轮数只需数用户消息，不再逐条读取旧正文。
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS messages_by_turn \
             ON messages (conversation_id, id) WHERE role = 'user'",
        )
        .map_err(unavailable)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// 所有操作排队执行：同一时刻只有一个线程在用这条连接。
    fn with<T>(
        &self,
        job: impl FnOnce(&mut Connection) -> Result<T, AppError>,
    ) -> Result<T, AppError> {
        let mut conn = locked(&self.conn);
        job(&mut conn)
    }

    /// 新开一次对话。标题取第一句话的开头。
    pub fn begin(&self, connection_id: &str, first_text: &str) -> Result<String, AppError> {
        check_id(connection_id)?;
        let title = title_of(first_text);
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_millis() as i64;
        self.with(|conn| {
            conn.execute(
                "INSERT INTO conversations (id, connection_id, title, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?4)",
                params![id, connection_id, title, now],
            )
            .map_err(|err| unavailable(format!("写不进 chat.db：{err}")))?;
            Ok(())
        })?;
        Ok(id)
    }

    /// 一次对话属于哪条连接；不存在时为空。
    pub fn connection_of(&self, conversation_id: &str) -> Result<Option<String>, AppError> {
        check_id(conversation_id)?;
        self.with(|conn| {
            conn.query_row(
                "SELECT connection_id FROM conversations WHERE id = ?1",
                params![conversation_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(unavailable)
        })
    }

    /// 追加一条消息，并把对话的更新时间挪到现在。
    pub fn append(
        &self,
        conversation_id: &str,
        message: &NewMessage<'_>,
    ) -> Result<StoredMessage, AppError> {
        check_id(conversation_id)?;
        // 库里的一行：角色之外，各列按角色用到其中几项
        struct Row {
            role: &'static str,
            kind: &'static str,
            text: Option<String>,
            tool: Option<String>,
            arguments: Option<String>,
            status: Option<&'static str>,
            summary: Option<String>,
        }
        let text_of = |text: &str| Some(clipped(text.trim(), MAX_TEXT_CHARS));
        let row = match message {
            NewMessage::User { text } => Row {
                role: "user",
                kind: "",
                text: text_of(text),
                tool: None,
                arguments: None,
                status: None,
                summary: None,
            },
            NewMessage::Assistant { text, kind } => Row {
                role: "assistant",
                kind: kind.name(),
                text: text_of(text),
                tool: None,
                arguments: None,
                status: None,
                summary: None,
            },
            NewMessage::Tool {
                name,
                arguments,
                status,
                summary,
            } => Row {
                role: "tool",
                kind: "",
                text: None,
                tool: Some(clipped(name.trim(), 200)),
                arguments: stored_arguments(*arguments)?,
                status: Some(status.name()),
                summary: Some(clipped(summary.trim(), MAX_SUMMARY_CHARS)),
            },
            NewMessage::Notice { text } => Row {
                role: "notice",
                kind: "",
                text: text_of(text),
                tool: None,
                arguments: None,
                status: None,
                summary: None,
            },
        };
        if row.role == "tool" && row.tool.as_deref().unwrap_or_default().is_empty() {
            return Err(invalid("工具名不能是空的"));
        }
        let created_at = now_millis();
        self.with(|conn| {
            let tx = conn
                .transaction()
                .map_err(|err| unavailable(format!("写不进 chat.db：{err}")))?;
            tx.execute(
                "INSERT INTO messages (conversation_id, role, kind, text, tool, arguments, status, summary, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    conversation_id,
                    row.role,
                    row.kind,
                    row.text,
                    row.tool,
                    row.arguments,
                    row.status,
                    row.summary,
                    created_at as i64,
                ],
            )
            .map_err(|err| unavailable(format!("写不进 chat.db：{err}")))?;
            let id = tx.last_insert_rowid();
            tx.execute(
                "UPDATE conversations SET updated_at = ?2 WHERE id = ?1",
                params![conversation_id, created_at as i64],
            )
            .map_err(|err| unavailable(format!("写不进 chat.db：{err}")))?;
            tx.commit().map_err(unavailable)?;
            Ok(StoredMessage::with_id(id, created_at, message))
        })
    }

    /// 一次对话的全部消息，按先后次序。
    pub fn messages(&self, conversation_id: &str) -> Result<Vec<StoredMessage>, AppError> {
        self.message_range(conversation_id, 0, None, None)
    }

    pub(super) fn message_range(
        &self,
        conversation_id: &str,
        since: i64,
        before: Option<i64>,
        limit: Option<u32>,
    ) -> Result<Vec<StoredMessage>, AppError> {
        check_id(conversation_id)?;
        self.with(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, role, kind, text, tool, arguments, status, summary, created_at \
                     FROM messages WHERE conversation_id = ?1 AND id > ?2 AND id < ?3 ORDER BY id DESC LIMIT ?4",
                )
                .map_err(unavailable)?;
            let rows = stmt
                .query_map(params![conversation_id, since, before.unwrap_or(i64::MAX), limit.map(i64::from).unwrap_or(-1)], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, i64>(8)?,
                    ))
                })
                .map_err(unavailable)?;
            let mut page = rows.map(|row| {
                let (id, role, kind, text, tool, arguments, status, summary, created_at) =
                    row.map_err(unavailable)?;
                stored(
                    id,
                    &role,
                    &kind,
                    text.unwrap_or_default(),
                    tool.unwrap_or_default(),
                    arguments,
                    status,
                    summary.unwrap_or_default(),
                    millis(created_at),
                )
            })
            .collect::<Result<Vec<_>, AppError>>()?;
            page.reverse();
            Ok(page)
        })
    }

    /// 倒序读取当前问题之前的完整轮次。回调拒绝一轮时停止读取正文，返回省略的总轮数。
    /// 只需要最终回答和未完成轮次的只读次数，工具参数、摘要、错误和过程说明都不取。
    pub(super) fn visit_recent_turns(
        &self,
        conversation_id: &str,
        before: i64,
        mut accept: impl FnMut(String, Option<String>, usize) -> bool,
    ) -> Result<usize, AppError> {
        check_id(conversation_id)?;
        self.with(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT id, role, coalesce(text, '') FROM messages \
                     WHERE conversation_id = ?1 AND id > 0 AND id < ?2 AND (\
                         role = 'user' OR (role = 'assistant' AND kind = 'answer') OR \
                         (role = 'tool' AND tool = ?3 AND status = 'done')\
                     ) ORDER BY id DESC",
                )
                .map_err(unavailable)?;
            let mut rows = stmt
                .query(params![conversation_id, before, super::tools::READONLY_SQL])
                .map_err(unavailable)?;
            let mut answer = None;
            let mut reads = 0;
            while let Some(row) = rows.next().map_err(unavailable)? {
                let role = row
                    .get_ref(1)
                    .map_err(unavailable)?
                    .as_str()
                    .map_err(unavailable)?;
                match role {
                    "user" => {
                        if !accept(row.get(2).map_err(unavailable)?, answer.take(), reads) {
                            let id: i64 = row.get(0).map_err(unavailable)?;
                            return conn
                                .query_row(
                                    "SELECT count(*) FROM messages WHERE conversation_id = ?1 \
                                     AND role = 'user' AND id > 0 AND id <= ?2",
                                    params![conversation_id, id],
                                    |row| row.get::<_, i64>(0),
                                )
                                .map(|count| count as usize)
                                .map_err(unavailable);
                        }
                        reads = 0;
                    }
                    "assistant" if answer.is_none() => {
                        answer = Some(row.get(2).map_err(unavailable)?)
                    }
                    "tool" => reads += 1,
                    _ => {}
                }
            }
            Ok(0)
        })
    }

    /// 对话列表，最近用过的在前。`connection_id` 为空时列出所有连接的。
    pub fn conversations(
        &self,
        connection_id: Option<&str>,
    ) -> Result<Vec<ConversationSummary>, AppError> {
        self.list(connection_id, None)
    }

    fn list(
        &self,
        connection_id: Option<&str>,
        pattern: Option<&str>,
    ) -> Result<Vec<ConversationSummary>, AppError> {
        // 先按连接筛选，命中一条消息就可结束该对话的搜索。只为匹配的对话统计条数。
        let mut filters = Vec::new();
        let mut values = Vec::new();
        if let Some(id) = connection_id {
            filters.push("c.connection_id = ?");
            values.push(id);
        }
        if let Some(pattern) = pattern {
            filters.push(
                "EXISTS (SELECT 1 FROM messages m WHERE m.conversation_id = c.id \
                 AND m.role IN ('user', 'assistant') AND m.text LIKE ? ESCAPE '\\')",
            );
            values.push(pattern);
        }
        let clause = if filters.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", filters.join(" AND "))
        };
        self.with(|conn| {
            let mut stmt = conn
                .prepare_cached(&format!(
                    "SELECT c.id, c.connection_id, c.title, c.created_at, c.updated_at, \
                     (SELECT count(*) FROM messages m WHERE m.conversation_id = c.id) \
                     FROM conversations c {clause} ORDER BY c.updated_at DESC, c.rowid DESC"
                ))
                .map_err(unavailable)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(values), |row| {
                    Ok(ConversationSummary {
                        id: row.get(0)?,
                        connection_id: row.get(1)?,
                        title: row.get(2)?,
                        created_at: millis(row.get(3)?),
                        updated_at: millis(row.get(4)?),
                        message_count: millis(row.get(5)?),
                    })
                })
                .map_err(unavailable)?;
            rows.map(|row| row.map_err(unavailable)).collect()
        })
    }

    /// 搜对话：用户说的话或模型的回答里含有 `query` 的（不分大小写）。最近用过的在前。
    pub fn search(
        &self,
        connection_id: Option<&str>,
        query: &str,
    ) -> Result<Vec<ConversationSummary>, AppError> {
        let query = query.trim();
        if query.is_empty() {
            return self.conversations(connection_id);
        }
        if query.chars().count() > MAX_QUERY_CHARS {
            return Err(invalid(format!("搜索词最多 {MAX_QUERY_CHARS} 个字符")));
        }
        let pattern = format!("%{}%", escape_like(query));
        self.list(connection_id, Some(&pattern))
    }

    /// 删掉一次对话（连同它的全部消息）。
    pub fn delete(&self, conversation_id: &str) -> Result<(), AppError> {
        check_id(conversation_id)?;
        self.with(|conn| {
            let tx = conn
                .transaction()
                .map_err(|err| unavailable(format!("删不掉对话：{err}")))?;
            tx.execute(
                "DELETE FROM messages WHERE conversation_id = ?1",
                params![conversation_id],
            )
            .map_err(|err| unavailable(format!("删不掉对话：{err}")))?;
            tx.execute(
                "DELETE FROM conversations WHERE id = ?1",
                params![conversation_id],
            )
            .map_err(|err| unavailable(format!("删不掉对话：{err}")))?;
            tx.commit().map_err(unavailable)?;
            Ok(())
        })
    }

    /// 删掉已经不存在的连接名下的对话。返回删掉了多少次。
    pub fn forget_connections(&self, keep: &[String]) -> Result<u64, AppError> {
        self.with(|conn| {
            let tx = conn
                .transaction()
                .map_err(|err| unavailable(format!("清理对话失败：{err}")))?;
            let ids: Vec<String> = {
                let mut stmt = tx
                    .prepare("SELECT id, connection_id FROM conversations")
                    .map_err(unavailable)?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(unavailable)?;
                rows.map(|row| row.map_err(unavailable))
                    .collect::<Result<Vec<_>, _>>()?
                    .into_iter()
                    .filter(|(_, connection)| !keep.iter().any(|kept| kept == connection))
                    .map(|(id, _)| id)
                    .collect()
            };
            for id in &ids {
                tx.execute(
                    "DELETE FROM messages WHERE conversation_id = ?1",
                    params![id],
                )
                .map_err(|err| unavailable(format!("清理对话失败：{err}")))?;
                tx.execute("DELETE FROM conversations WHERE id = ?1", params![id])
                    .map_err(|err| unavailable(format!("清理对话失败：{err}")))?;
            }
            tx.commit().map_err(unavailable)?;
            Ok(ids.len() as u64)
        })
    }
}

/// 从库里的一行拼回一条消息。存坏了（角色、种类、工具状态、参数读不出来）报错，不猜。
#[allow(clippy::too_many_arguments)]
fn stored(
    id: i64,
    role: &str,
    kind: &str,
    text: String,
    tool: String,
    arguments: Option<String>,
    status: Option<String>,
    summary: String,
    created_at: u64,
) -> Result<StoredMessage, AppError> {
    let broken = |what: &str| unavailable(format!("chat.db 里的记录损坏：{what}"));
    match role {
        "user" => Ok(StoredMessage::User {
            id,
            text,
            created_at,
        }),
        "assistant" => {
            let kind = AnswerKind::parse(kind).ok_or_else(|| broken("助手消息的种类读不出来"))?;
            Ok(StoredMessage::Assistant {
                id,
                text,
                kind,
                created_at,
            })
        }
        "notice" => Ok(StoredMessage::Notice {
            id,
            text,
            created_at,
        }),
        "tool" => {
            let status = status
                .as_deref()
                .and_then(ToolStatus::parse)
                .ok_or_else(|| broken("工具调用的状态读不出来"))?;
            let arguments = match arguments {
                None => None,
                Some(text) => Some(
                    serde_json::from_str(&text)
                        .map_err(|err| broken(&format!("工具调用的参数读不出来：{err}")))?,
                ),
            };
            Ok(StoredMessage::Tool {
                id,
                name: tool,
                arguments,
                status,
                summary,
                created_at,
            })
        }
        _ => Err(broken(&format!("不认识的角色「{role}」"))),
    }
}

impl StoredMessage {
    /// 刚写进去的那条消息（内容取自入参，与落盘的一致：正文去过首尾空白，SQL 脱过口令）。
    fn with_id(id: i64, created_at: u64, message: &NewMessage<'_>) -> StoredMessage {
        match message {
            NewMessage::User { text } => StoredMessage::User {
                id,
                text: text.trim().to_string(),
                created_at,
            },
            NewMessage::Assistant { text, kind } => StoredMessage::Assistant {
                id,
                text: text.trim().to_string(),
                kind: *kind,
                created_at,
            },
            NewMessage::Tool {
                name,
                arguments,
                status,
                summary,
            } => StoredMessage::Tool {
                id,
                name: name.trim().to_string(),
                arguments: arguments.cloned(),
                status: *status,
                summary: summary.trim().to_string(),
                created_at,
            },
            NewMessage::Notice { text } => StoredMessage::Notice {
                id,
                text: text.trim().to_string(),
                created_at,
            },
        }
    }
}

/// 对话的标题：第一句话的开头，空白压成一个空格。
pub(crate) fn title_of(text: &str) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let flat = flat.trim();
    if flat.is_empty() {
        return "新对话".to_string();
    }
    let kept: String = flat.chars().take(MAX_TITLE_CHARS).collect();
    if flat.chars().count() > MAX_TITLE_CHARS {
        format!("{kept}…")
    } else {
        kept
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::chat::tools;

    fn open(dir: &Path) -> ChatHistory {
        ChatHistory::open(&dir.join("chat.db")).unwrap()
    }

    fn tool_arguments(sql: &str) -> ToolArguments {
        tools::parse(
            tools::READONLY_SQL,
            &serde_json::json!({ "sql": sql }).to_string(),
        )
        .unwrap()
        .arguments
    }

    /// 新建出来的库带两张表；不是自己的文件、版本对不上、表不全，一律报错不重建。
    #[test]
    fn opening_checks_what_the_file_is() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.db");
        drop(open(dir.path()));
        let conn = Connection::open(&path).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        for table in TABLES {
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        }
        drop(conn);

        // 别人的文件
        let path = dir.path().join("other.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE theirs (x)").unwrap();
        drop(conn);
        let err = ChatHistory::open(&path).unwrap_err();
        assert_eq!(err.code, ErrorCode::Config);
        assert!(
            err.message.contains("不是 DBHarbor 的文件"),
            "{}",
            err.message
        );
        assert!(path.exists(), "没有删别人的文件");

        // 更新的版本
        let path = dir.path().join("newer.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(conn);
        let err = ChatHistory::open(&path).unwrap_err();
        assert!(err.message.contains("请先升级应用"), "{}", err.message);

        // 表不全
        let path = dir.path().join("partial.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE conversations (id TEXT PRIMARY KEY)")
            .unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)
            .unwrap();
        drop(conn);
        let err = ChatHistory::open(&path).unwrap_err();
        assert!(err.message.contains("结构不完整"), "{}", err.message);
    }

    /// 消息原样写进去再读出来；对话列表按最近用过的次序。
    #[test]
    fn pages_are_stable_when_another_message_arrives() {
        let dir = tempfile::tempdir().unwrap();
        let history = open(dir.path());
        let id = history.begin("a", "对话").unwrap();
        let other = history.begin("b", "其他对话").unwrap();
        for text in ["1", "2", "3", "4"] {
            history.append(&id, &NewMessage::User { text }).unwrap();
            history.append(&other, &NewMessage::User { text }).unwrap();
        }
        let all = history.messages(&id).unwrap();
        let recent = history.message_range(&id, 0, None, Some(2)).unwrap();
        assert_eq!(recent, all[2..]);
        history
            .append(&id, &NewMessage::User { text: "5" })
            .unwrap();
        let earlier = history
            .message_range(&id, 0, Some(recent[0].id()), Some(2))
            .unwrap();
        assert_eq!(earlier, all[..2]);
        assert_eq!(
            history
                .message_range(&id, recent[1].id(), None, None)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn messages_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let history = open(dir.path());
        let first = history
            .begin("c1", "  有多少客户？\n顺便 看看订单 ")
            .unwrap();
        assert_eq!(
            history.connection_of(&first).unwrap().as_deref(),
            Some("c1")
        );
        assert_eq!(history.connection_of("nope").unwrap(), None);

        let user = history
            .append(
                &first,
                &NewMessage::User {
                    text: " 有多少客户？ ",
                },
            )
            .unwrap();
        let tool = history
            .append(
                &first,
                &NewMessage::Tool {
                    name: tools::READONLY_SQL,
                    arguments: Some(&tool_arguments("SELECT count(*) FROM customers")),
                    status: ToolStatus::Done,
                    summary: "返回 1 行、1 列，耗时 3 ms",
                },
            )
            .unwrap();
        let unknown = history
            .append(
                &first,
                &NewMessage::Tool {
                    name: "exec_sql",
                    arguments: None,
                    status: ToolStatus::Refused,
                    summary: "没有「exec_sql」这个工具",
                },
            )
            .unwrap();
        let answer = history
            .append(
                &first,
                &NewMessage::Assistant {
                    text: "一共 42 个客户。",
                    kind: AnswerKind::Answer,
                },
            )
            .unwrap();
        let messages = history.messages(&first).unwrap();
        assert_eq!(
            messages,
            vec![
                StoredMessage::User {
                    id: user.id(),
                    text: "有多少客户？".to_string(),
                    created_at: user.created_at()
                },
                StoredMessage::Tool {
                    id: tool.id(),
                    name: tools::READONLY_SQL.to_string(),
                    arguments: Some(tool_arguments("SELECT count(*) FROM customers")),
                    status: ToolStatus::Done,
                    summary: "返回 1 行、1 列，耗时 3 ms".to_string(),
                    created_at: tool.created_at(),
                },
                StoredMessage::Tool {
                    id: unknown.id(),
                    name: "exec_sql".to_string(),
                    arguments: None,
                    status: ToolStatus::Refused,
                    summary: "没有「exec_sql」这个工具".to_string(),
                    created_at: unknown.created_at(),
                },
                StoredMessage::Assistant {
                    id: answer.id(),
                    text: "一共 42 个客户。".to_string(),
                    kind: AnswerKind::Answer,
                    created_at: answer.created_at(),
                },
            ]
        );
        assert!(
            messages.windows(2).all(|pair| pair[0].id() < pair[1].id()),
            "编号递增"
        );

        // 第二次对话；列表最近用过的在前，标题是第一句话的开头
        let second = history.begin("c2", "另一个连接上的问题").unwrap();
        history
            .append(
                &second,
                &NewMessage::User {
                    text: "另一个连接上的问题",
                },
            )
            .unwrap();
        let all = history.conversations(None).unwrap();
        assert_eq!(
            all.iter()
                .map(|summary| summary.id.clone())
                .collect::<Vec<_>>(),
            vec![second.clone(), first.clone()]
        );
        let mine = history.conversations(Some("c1")).unwrap();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].title, "有多少客户？ 顺便 看看订单");
        assert_eq!(mine[0].message_count, 4);
        assert_eq!(all[0].message_count, 1);

        // 删除
        history.delete(&first).unwrap();
        assert!(history.messages(&first).unwrap().is_empty());
        assert_eq!(history.conversations(None).unwrap().len(), 1);
    }

    /// 落盘的 SQL 脱敏口令；工具消息里没有地方放查出来的行。
    #[test]
    fn stored_sql_is_masked_and_there_is_no_room_for_rows() {
        let dir = tempfile::tempdir().unwrap();
        let history = open(dir.path());
        let conversation = history.begin("c1", "看看").unwrap();
        // 假密钥
        let secret = "Hunter2-Secret";
        let statement = format!("CREATE USER alice IDENTIFIED BY '{secret}'");
        history
            .append(
                &conversation,
                &NewMessage::Tool {
                    name: tools::PROPOSE,
                    arguments: Some(&tool_arguments(&statement)),
                    status: ToolStatus::Refused,
                    summary: "被拦下",
                },
            )
            .unwrap();
        history
            .append(
                &conversation,
                &NewMessage::Notice {
                    text: "这一轮出错"
                },
            )
            .unwrap();
        // 整个文件（连同预写日志）的字节里找不到口令
        let mut bytes = Vec::new();
        for name in ["chat.db", "chat.db-wal", "chat.db-shm"] {
            if let Ok(content) = std::fs::read(dir.path().join(name)) {
                bytes.extend_from_slice(&content);
            }
        }
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains(secret), "口令进了 chat.db");
        assert!(text.contains("IDENTIFIED BY"), "语句本身还在");

        // 表结构：messages 的列就这几项，没有任何一项是给行数据用的
        let conn = Connection::open(dir.path().join("chat.db")).unwrap();
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_table_info('messages') ORDER BY cid")
            .unwrap();
        let columns: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            columns,
            [
                "id",
                "conversation_id",
                "role",
                "kind",
                "text",
                "tool",
                "arguments",
                "status",
                "summary",
                "created_at"
            ]
        );
    }

    #[test]
    fn search_matches_words_in_user_and_assistant_text_only() {
        let dir = tempfile::tempdir().unwrap();
        let history = open(dir.path());
        let a = history.begin("c1", "客户的邮箱").unwrap();
        history
            .append(
                &a,
                &NewMessage::User {
                    text: "客户的邮箱是什么",
                },
            )
            .unwrap();
        let b = history.begin("c1", "别的").unwrap();
        history
            .append(
                &b,
                &NewMessage::Assistant {
                    text: "邮箱在 customers 表里",
                    kind: AnswerKind::Answer,
                },
            )
            .unwrap();
        let c = history.begin("c2", "第三个").unwrap();
        history
            .append(
                &c,
                &NewMessage::User {
                    text: "订单总数"
                },
            )
            .unwrap();
        // 工具消息的摘要里有这个词，但搜不到它（只搜对话本身）
        history
            .append(
                &c,
                &NewMessage::Tool {
                    name: tools::READONLY_SQL,
                    arguments: None,
                    status: ToolStatus::Done,
                    summary: "邮箱 邮箱 邮箱",
                },
            )
            .unwrap();

        let hits: Vec<String> = history
            .search(None, " 邮箱 ")
            .unwrap()
            .iter()
            .map(|summary| summary.id.clone())
            .collect();
        assert_eq!(
            hits,
            vec![b.clone(), a.clone()],
            "最近用过的在前，c 的工具摘要不算"
        );
        let hits: Vec<String> = history
            .search(Some("c1"), "邮箱")
            .unwrap()
            .iter()
            .map(|summary| summary.id.clone())
            .collect();
        assert_eq!(hits, vec![b.clone(), a.clone()]);
        assert_eq!(history.search(Some("c2"), "邮箱").unwrap().len(), 0);
        assert_eq!(history.search(None, "客户").unwrap()[0].id, a);
        // 空搜索词等于列全部；通配符按字面量匹配
        assert_eq!(history.search(None, "   ").unwrap().len(), 3);
        assert_eq!(history.search(None, "%").unwrap().len(), 0);
        assert_eq!(history.search(None, "_").unwrap().len(), 0);
        let err = history
            .search(None, &"x".repeat(MAX_QUERY_CHARS + 1))
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
    }

    #[test]
    fn conversations_of_deleted_connections_are_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let history = open(dir.path());
        for connection in ["c1", "c2", "c3"] {
            let id = history.begin(connection, "问题").unwrap();
            history
                .append(&id, &NewMessage::User { text: "问题" })
                .unwrap();
        }
        assert_eq!(
            history
                .forget_connections(&["c2".to_string(), "c9".to_string()])
                .unwrap(),
            2
        );
        let left: Vec<String> = history
            .conversations(None)
            .unwrap()
            .iter()
            .map(|summary| summary.connection_id.clone())
            .collect();
        assert_eq!(left, vec!["c2"]);
        let conn = locked(&history.conn);
        let orphaned: i64 = conn
            .query_row(
                "SELECT count(*) FROM messages WHERE conversation_id NOT IN (SELECT id FROM conversations)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(orphaned, 0, "消息跟着对话一起删");
    }

    #[test]
    fn titles_and_limits() {
        assert_eq!(title_of("  有多少\n\n客户？  "), "有多少 客户？");
        assert_eq!(title_of("   "), "新对话");
        let long = "字".repeat(MAX_TITLE_CHARS + 10);
        assert_eq!(title_of(&long).chars().count(), MAX_TITLE_CHARS + 1);
        assert!(title_of(&long).ends_with('…'));
        // 标识不合法的输入在动文件之前就拒绝
        let dir = tempfile::tempdir().unwrap();
        let history = open(dir.path());
        assert_eq!(
            history.begin("", "x").unwrap_err().code,
            ErrorCode::Validation
        );
        assert_eq!(
            history
                .append("bad id!", &NewMessage::User { text: "x" })
                .unwrap_err()
                .code,
            ErrorCode::Validation
        );
        let err = history
            .append(
                "c1",
                &NewMessage::Tool {
                    name: " ",
                    arguments: None,
                    status: ToolStatus::Done,
                    summary: "",
                },
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation, "工具名不能是空的");
        // 读出来时记录损坏就报错：直接往库里塞一条状态不认识的工具消息
        let id = history.begin("c1", "x").unwrap();
        drop(history);
        let conn = Connection::open(dir.path().join("chat.db")).unwrap();
        conn.execute(
            "INSERT INTO messages (conversation_id, role, tool, status, created_at) VALUES (?1, 'tool', 'x', 'weird', 1)",
            params![id],
        )
        .unwrap();
        drop(conn);
        let history = open(dir.path());
        let err = history.messages(&id).unwrap_err();
        assert!(err.message.contains("记录损坏"), "{}", err.message);
    }

    /// 与前端来往的类型，线上的字段名必须与 src/lib/types.ts 一致：判别字段是 `role`，字段名驼峰。
    #[test]
    fn the_wire_format_matches_the_frontend_types() {
        let wire = serde_json::to_value(StoredMessage::Tool {
            id: 7,
            name: tools::READONLY_SQL.to_string(),
            arguments: Some(tool_arguments("SELECT 1")),
            status: ToolStatus::Done,
            summary: "返回 1 行".to_string(),
            created_at: 99,
        })
        .unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "role": "tool",
                "id": 7,
                "name": "run_readonly_sql",
                "arguments": { "tool": "run_readonly_sql", "sql": "SELECT 1" },
                "status": "done",
                "summary": "返回 1 行",
                "createdAt": 99
            })
        );
        let wire = serde_json::to_value(StoredMessage::User {
            id: 1,
            text: "你好".to_string(),
            created_at: 5,
        })
        .unwrap();
        assert_eq!(
            wire,
            serde_json::json!({ "role": "user", "id": 1, "text": "你好", "createdAt": 5 })
        );
        let wire = serde_json::to_value(ConversationSummary {
            id: "c".to_string(),
            connection_id: "x".to_string(),
            title: "t".to_string(),
            message_count: 2,
            created_at: 1,
            updated_at: 2,
        })
        .unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "id": "c", "connectionId": "x", "title": "t", "messageCount": 2, "createdAt": 1, "updatedAt": 2
            })
        );
    }
}
