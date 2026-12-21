//! SQL 编辑器的本地存储 `editor.db`：查询历史、草稿（打开着的标签）、代码片段、收藏的查询。
//!
//! 它**不是**审计库：这里的东西丢了只是不方便，不影响数据库的安全。所以它打不开时编辑器照常可用，
//! 只是历史、草稿和收藏用不了，界面如实说明原因（审计库打不开则会暂停全部写操作，见 `safety::audit`）。
//! 写操作的审计只认 `harbor.db`，这个文件里没有它。
//!
//! 凡是落盘的 SQL 文本（历史、草稿、收藏、片段）都先过 `sql::mask_credentials`：
//! 语句里带着的口令不能因为"自动保存"而明文留在文件里。
//!
//! 结构版本存在 `user_version` 里。不是自己的文件、版本对不上、表不全，一律报错而不是重建
//! （重建等于丢掉用户没存走的草稿和收藏）。

use std::{path::Path, sync::Mutex};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    error::{AppError, ErrorCode},
    sql,
};

/// 结构版本。改表结构时加一，并写迁移。
const SCHEMA_VERSION: i64 = 1;
const TABLES: [&str; 4] = ["query_history", "drafts", "favorites", "snippets"];

/// 查询历史最多留这么多条（新的在前，超出的从最旧的删起）。
const MAX_HISTORY_ROWS: u64 = 10_000;
/// 同时开着的编辑器标签（也就是草稿）的上限。
const MAX_DRAFTS: usize = 50;
const MAX_TITLE_CHARS: usize = 200;
const MAX_ID_CHARS: usize = 64;
const MAX_ERROR_CHARS: usize = 2_000;

const SCHEMA: &str = "
CREATE TABLE query_history (
    id            TEXT PRIMARY KEY,
    connection_id TEXT NOT NULL,
    sql           TEXT NOT NULL,
    outcome       TEXT NOT NULL,
    duration_ms   INTEGER NOT NULL,
    rows          INTEGER,
    error         TEXT,
    created_at    INTEGER NOT NULL
);
CREATE INDEX query_history_by_time ON query_history (created_at);
CREATE INDEX query_history_by_connection ON query_history (connection_id, created_at);

CREATE TABLE drafts (
    id            TEXT PRIMARY KEY,
    connection_id TEXT,
    title         TEXT NOT NULL,
    sql           TEXT NOT NULL,
    cursor        INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL
);

CREATE TABLE favorites (
    id            TEXT PRIMARY KEY,
    connection_id TEXT,
    title         TEXT NOT NULL,
    sql           TEXT NOT NULL,
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL
);

CREATE TABLE snippets (
    id         TEXT PRIMARY KEY,
    title      TEXT NOT NULL,
    sql        TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
";

fn unavailable(err: impl std::fmt::Display) -> AppError {
    AppError::new(
        ErrorCode::Config,
        format!("SQL 编辑器的本地存储不可用（{err}）。编辑、执行不受影响，只是查询历史、草稿和收藏用不了；请检查应用数据目录里的 editor.db"),
    )
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

/// 库里的时间与位置都是非负的整数；存坏了（负数）也不报错，当成 0。
fn millis_of(value: i64) -> u64 {
    value.max(0) as u64
}

fn cursor_of(value: i64) -> usize {
    value.max(0) as usize
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// 一次执行的结局。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// 执行成功（写语句是确认之后执行成功）。
    Ok,
    /// 数据库报错。
    Error,
    /// 闸门拒绝，没有执行。
    Blocked,
    /// 提交途中连接断开：无法确认语句是否已经生效，要去核对数据。
    Unknown,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Error => "error",
            Outcome::Blocked => "blocked",
            Outcome::Unknown => "unknown",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        match name {
            "ok" => Some(Outcome::Ok),
            "error" => Some(Outcome::Error),
            "blocked" => Some(Outcome::Blocked),
            "unknown" => Some(Outcome::Unknown),
            _ => None,
        }
    }
}

/// 要记进查询历史的一次执行。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryDraft {
    pub connection_id: String,
    pub sql: String,
    pub outcome: Outcome,
    pub duration_ms: u64,
    /// 读语句返回的行数；写语句影响的行数；没有行数的语句为空。
    pub rows: Option<u64>,
    /// 失败或被拒绝时的说明（闸门与数据库给的原文，本来就不含凭据；带口令的语句闸门不给原文）。
    /// 成功时忽略。
    pub error: Option<String>,
}

/// 查询历史里的一条。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    pub id: String,
    pub connection_id: String,
    /// 落盘的文本：带口令的语句已经脱敏。
    pub sql: String,
    pub outcome: Outcome,
    pub duration_ms: u64,
    pub rows: Option<u64>,
    pub error: Option<String>,
    pub created_at: u64,
}

/// 一个打开着的编辑器标签（草稿）。标签的次序就是列表的次序。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Draft {
    /// 标签的 id，由前端生成；还没选连接时 `connection_id` 为空。
    pub id: String,
    pub connection_id: Option<String>,
    pub title: String,
    /// 落盘的文本：带口令的语句已经脱敏。
    pub sql: String,
    /// 光标位置（UTF-16 码元下标），重新打开时放回去。
    pub cursor: usize,
    pub updated_at: u64,
}

/// 收藏的查询。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Favorite {
    pub id: String,
    /// 只在某一条连接下显示；为空时哪条连接都能用。
    pub connection_id: Option<String>,
    pub title: String,
    /// 落盘的文本：带口令的语句已经脱敏。
    pub sql: String,
    pub created_at: u64,
    pub updated_at: u64,
}

/// 保存或更新一个收藏时前端交来的内容。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FavoriteInput {
    /// 为空表示新建。
    pub id: Option<String>,
    pub connection_id: Option<String>,
    pub title: String,
    pub sql: String,
}

/// 代码片段：与连接无关的常用写法。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snippet {
    pub id: String,
    pub title: String,
    /// 落盘的文本：带口令的语句已经脱敏。
    pub sql: String,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnippetInput {
    pub id: Option<String>,
    pub title: String,
    pub sql: String,
}

#[derive(Debug)]
pub struct EditorStore {
    conn: Mutex<Connection>,
}

/// 锁被"毒化"说明上一次持有它的操作中途崩溃了。这里的锁只保护一条本地连接，重置它没有副作用。
fn locked(mutex: &Mutex<Connection>) -> std::sync::MutexGuard<'_, Connection> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 落盘的 SQL 文本：带口令的语句换成脱敏后的文本，其余原样。
fn stored_sql(sql: &str) -> String {
    sql::mask_credentials(sql)
}

fn check_sql(sql: &str) -> Result<(), AppError> {
    if sql.len() > sql::MAX_SQL_BYTES {
        return Err(invalid("这段 SQL 太长，没法保存"));
    }
    Ok(())
}

fn check_title(title: &str) -> Result<String, AppError> {
    let title = title.trim();
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(invalid(format!("名称最多 {MAX_TITLE_CHARS} 个字符")));
    }
    Ok(title.to_string())
}

fn check_id(id: &str) -> Result<(), AppError> {
    if id.is_empty() || id.chars().count() > MAX_ID_CHARS {
        return Err(invalid("标识无效"));
    }
    Ok(())
}

fn check_optional_id(id: &Option<String>) -> Result<(), AppError> {
    match id {
        Some(id) => check_id(id),
        None => Ok(()),
    }
}

impl EditorStore {
    /// 打开（必要时新建）`path` 上的编辑器本地存储。
    pub fn open(path: &Path) -> Result<Self, AppError> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|err| unavailable(format!("无法创建数据目录：{err}")))?;
        }
        let mut conn = Connection::open(path)
            .map_err(|err| unavailable(format!("打不开 editor.db：{err}")))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(unavailable)?;
        // 先看清楚打开的是什么，再改任何设置：不是自己的文件、或者已经坏了，一个字节都不动
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|err| {
                unavailable(format!(
                    "editor.db 读不出来，它可能不是 SQLite 数据库、或者已经损坏：{err}"
                ))
            })?;
        let tables = |names: &[&str]| -> Result<i64, AppError> {
            let placeholders = vec!["?"; names.len()].join(", ");
            conn.query_row(
                &format!("SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name IN ({placeholders})"),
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
                        "editor.db 不是 DBHarbor 的文件（里面有别的表），没有动它",
                    ));
                }
            }
            SCHEMA_VERSION => {
                if tables(&TABLES)? != TABLES.len() as i64 {
                    return Err(unavailable(
                        "editor.db 的结构不完整（四张表少了几张），没有动它",
                    ));
                }
            }
            newer => {
                return Err(unavailable(format!(
                    "它由更新版本的 DBHarbor 创建（结构版本 {newer}，本版本只认到 {SCHEMA_VERSION}），请先升级应用"
                )));
            }
        }
        // 确认是自己的库（或者是个新文件）之后，才设置参数、建表。
        // 草稿和历史丢最后几条不致命，所以同步级别用 NORMAL，换来自动保存不拖慢输入
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
            .map_err(|err| unavailable(format!("初始化 editor.db 失败：{err}")))?;
        if version == 0 {
            let tx = conn
                .transaction()
                .map_err(|err| unavailable(format!("创建 editor.db 失败：{err}")))?;
            tx.execute_batch(SCHEMA)
                .map_err(|err| unavailable(format!("创建 editor.db 失败：{err}")))?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                .map_err(unavailable)?;
            tx.commit().map_err(unavailable)?;
        }
        // 文件可能被截断或改坏：每张表都读一次，读不了就当它坏了
        for table in TABLES {
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(|err| unavailable(format!("editor.db 里的 {table} 读不出来：{err}")))?;
        }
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

    // -----------------------------------------------------------------------
    // 查询历史
    // -----------------------------------------------------------------------

    /// 记一次执行。重复执行的同一句不合并：历史是流水，不是集合。
    pub fn add_history(&self, draft: &HistoryDraft) -> Result<HistoryEntry, AppError> {
        self.add_history_capped(draft, MAX_HISTORY_ROWS)
    }

    /// `cap` 是历史的条数上限（测试里调小它）。
    fn add_history_capped(&self, draft: &HistoryDraft, cap: u64) -> Result<HistoryEntry, AppError> {
        check_id(&draft.connection_id)?;
        check_sql(&draft.sql)?;
        let error = match (&draft.outcome, &draft.error) {
            (Outcome::Ok, _) | (_, None) => None,
            (_, Some(error)) if error.trim().is_empty() => None,
            (_, Some(error)) => Some(error.chars().take(MAX_ERROR_CHARS).collect()),
        };
        let entry = HistoryEntry {
            id: Uuid::new_v4().to_string(),
            connection_id: draft.connection_id.clone(),
            sql: stored_sql(&draft.sql),
            outcome: draft.outcome,
            duration_ms: draft.duration_ms,
            rows: draft.rows,
            error,
            created_at: now_millis(),
        };
        let stored = entry.clone();
        self.with(|conn| {
            let tx = conn.transaction().map_err(|err| unavailable(format!("写查询历史失败：{err}")))?;
            tx.execute(
                "INSERT INTO query_history (id, connection_id, sql, outcome, duration_ms, rows, error, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    stored.id,
                    stored.connection_id,
                    stored.sql,
                    stored.outcome.name(),
                    stored.duration_ms as i64,
                    stored.rows.map(|rows| rows as i64),
                    stored.error,
                    stored.created_at as i64,
                ],
            )
            .map_err(|err| unavailable(format!("写查询历史失败：{err}")))?;
            // 只留最新的那一些：从最旧的删起
            tx.execute(
                "DELETE FROM query_history WHERE rowid IN (\
                     SELECT rowid FROM query_history ORDER BY created_at DESC, rowid DESC LIMIT -1 OFFSET ?1)",
                params![i64::try_from(cap).unwrap_or(i64::MAX)],
            )
            .map_err(|err| unavailable(format!("清理查询历史失败：{err}")))?;
            tx.commit().map_err(unavailable)?;
            Ok(())
        })?;
        Ok(entry)
    }

    /// 查询历史，新的在前。按连接、按关键字（不区分 ASCII 大小写的子串）过滤。
    pub fn history(
        &self,
        connection_id: Option<&str>,
        search: Option<&str>,
        limit: usize,
    ) -> Result<Vec<HistoryEntry>, AppError> {
        let search = search
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_ascii_lowercase);
        let limit = i64::try_from(limit.min(1_000)).unwrap_or(200);
        self.with(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, connection_id, sql, outcome, duration_ms, rows, error, created_at \
                     FROM query_history \
                     WHERE (?1 IS NULL OR connection_id = ?1) AND (?2 IS NULL OR instr(lower(sql), ?2) > 0) \
                     ORDER BY created_at DESC, rowid DESC LIMIT ?3",
                )
                .map_err(|err| unavailable(format!("读查询历史失败：{err}")))?;
            let rows = stmt
                .query_map(params![connection_id, search, limit], history_of)
                .map_err(|err| unavailable(format!("读查询历史失败：{err}")))?;
            rows.collect::<Result<Vec<_>, _>>().map_err(|err| unavailable(format!("读查询历史失败：{err}")))
        })
    }

    /// 清空查询历史（不传连接时清全部），返回删掉的条数。
    pub fn clear_history(&self, connection_id: Option<&str>) -> Result<u64, AppError> {
        self.with(|conn| {
            let removed = match connection_id {
                Some(id) => conn
                    .execute(
                        "DELETE FROM query_history WHERE connection_id = ?1",
                        params![id],
                    )
                    .map_err(|err| unavailable(format!("清空查询历史失败：{err}")))?,
                None => conn
                    .execute("DELETE FROM query_history", [])
                    .map_err(|err| unavailable(format!("清空查询历史失败：{err}")))?,
            };
            Ok(removed as u64)
        })
    }

    // -----------------------------------------------------------------------
    // 草稿（打开着的标签）
    // -----------------------------------------------------------------------

    /// 现在开着的全部标签，按次序。
    pub fn drafts(&self) -> Result<Vec<Draft>, AppError> {
        self.with(|conn| {
            let mut stmt = conn
                .prepare("SELECT id, connection_id, title, sql, cursor, updated_at FROM drafts ORDER BY rowid")
                .map_err(|err| unavailable(format!("读草稿失败：{err}")))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(Draft {
                        id: row.get(0)?,
                        connection_id: row.get(1)?,
                        title: row.get(2)?,
                        sql: row.get(3)?,
                        cursor: cursor_of(row.get(4)?),
                        updated_at: millis_of(row.get(5)?),
                    })
                })
                .map_err(|err| unavailable(format!("读草稿失败：{err}")))?;
            rows.collect::<Result<Vec<_>, _>>().map_err(|err| unavailable(format!("读草稿失败：{err}")))
        })
    }

    /// 用这份标签清单替换掉存的草稿：一个事务里完成，关掉的标签随之删掉。
    pub fn save_drafts(&self, drafts: &[Draft]) -> Result<(), AppError> {
        if drafts.len() > MAX_DRAFTS {
            return Err(invalid(format!("同时打开的标签最多 {MAX_DRAFTS} 个")));
        }
        let mut seen: Vec<&str> = Vec::with_capacity(drafts.len());
        let clean: Vec<(String, Option<String>, String, i64, i64, String)> = drafts
            .iter()
            .map(|draft| {
                check_id(&draft.id)?;
                check_optional_id(&draft.connection_id)?;
                check_sql(&draft.sql)?;
                if seen.contains(&draft.id.as_str()) {
                    return Err(invalid("标签的 id 重复了"));
                }
                seen.push(&draft.id);
                let sql = stored_sql(&draft.sql);
                Ok((
                    draft.id.clone(),
                    draft.connection_id.clone(),
                    draft.title.chars().take(MAX_TITLE_CHARS).collect(),
                    // 脱敏后文本可能变短，光标不能落到文本外面
                    i64::try_from(draft.cursor.min(sql.encode_utf16().count())).unwrap_or(i64::MAX),
                    i64::try_from(draft.updated_at).unwrap_or(0),
                    sql,
                ))
            })
            .collect::<Result<_, AppError>>()?;
        self.with(|conn| {
            let tx = conn
                .transaction()
                .map_err(|err| unavailable(format!("保存草稿失败：{err}")))?;
            // 次序靠 rowid：先清空再按清单的次序写回去
            tx.execute("DELETE FROM drafts", [])
                .map_err(|err| unavailable(format!("保存草稿失败：{err}")))?;
            for (id, connection_id, title, cursor, updated_at, sql) in clean {
                tx.execute(
                    "INSERT INTO drafts (id, connection_id, title, sql, cursor, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![id, connection_id, title, sql, cursor, updated_at],
                )
                .map_err(|err| unavailable(format!("保存草稿失败：{err}")))?;
            }
            tx.commit().map_err(unavailable)?;
            Ok(())
        })
    }

    // -----------------------------------------------------------------------
    // 收藏与片段
    // -----------------------------------------------------------------------

    /// 收藏的查询，先收藏的在前。
    pub fn favorites(&self) -> Result<Vec<Favorite>, AppError> {
        self.with(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, connection_id, title, sql, created_at, updated_at FROM favorites \
                     ORDER BY created_at, rowid",
                )
                .map_err(|err| unavailable(format!("读收藏失败：{err}")))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(Favorite {
                        id: row.get(0)?,
                        connection_id: row.get(1)?,
                        title: row.get(2)?,
                        sql: row.get(3)?,
                        created_at: millis_of(row.get(4)?),
                        updated_at: millis_of(row.get(5)?),
                    })
                })
                .map_err(|err| unavailable(format!("读收藏失败：{err}")))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|err| unavailable(format!("读收藏失败：{err}")))
        })
    }

    /// 新建或更新一个收藏。`id` 为空时新建。
    pub fn save_favorite(&self, input: &FavoriteInput) -> Result<Favorite, AppError> {
        check_optional_id(&input.connection_id)?;
        check_sql(&input.sql)?;
        if input.sql.trim().is_empty() {
            return Err(invalid("收藏的查询是空的"));
        }
        let title = check_title(&input.title)?;
        let sql = stored_sql(&input.sql);
        let now = now_millis();
        self.with(|conn| {
            let created_at = match input.id.as_deref() {
                Some(id) => {
                    check_id(id)?;
                    conn.query_row("SELECT created_at FROM favorites WHERE id = ?1", params![id], |row| {
                        row.get::<_, i64>(0)
                    })
                    .optional()
                    .map_err(|err| unavailable(format!("保存收藏失败：{err}")))?
                    .ok_or_else(|| invalid("这个收藏已经不在了"))?
                }
                None => i64::try_from(now).unwrap_or(0),
            };
            let favorite = Favorite {
                id: input.id.clone().unwrap_or_else(|| Uuid::new_v4().to_string()),
                connection_id: input.connection_id.clone(),
                title: title.clone(),
                sql: sql.clone(),
                created_at: u64::try_from(created_at).unwrap_or(0),
                updated_at: now,
            };
            conn.execute(
                "INSERT INTO favorites (id, connection_id, title, sql, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                 ON CONFLICT (id) DO UPDATE SET connection_id = ?2, title = ?3, sql = ?4, updated_at = ?6",
                params![favorite.id, favorite.connection_id, title, sql, created_at, now as i64],
            )
            .map_err(|err| unavailable(format!("保存收藏失败：{err}")))?;
            Ok(favorite)
        })
    }

    pub fn delete_favorite(&self, id: &str) -> Result<(), AppError> {
        check_id(id)?;
        self.with(|conn| {
            conn.execute("DELETE FROM favorites WHERE id = ?1", params![id])
                .map_err(|err| unavailable(format!("删除收藏失败：{err}")))?;
            Ok(())
        })
    }

    /// 代码片段，先建的在前。
    pub fn snippets(&self) -> Result<Vec<Snippet>, AppError> {
        self.with(|conn| {
            let mut stmt = conn
                .prepare("SELECT id, title, sql, created_at, updated_at FROM snippets ORDER BY created_at, rowid")
                .map_err(|err| unavailable(format!("读片段失败：{err}")))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(Snippet {
                        id: row.get(0)?,
                        title: row.get(1)?,
                        sql: row.get(2)?,
                        created_at: millis_of(row.get(3)?),
                        updated_at: millis_of(row.get(4)?),
                    })
                })
                .map_err(|err| unavailable(format!("读片段失败：{err}")))?;
            rows.collect::<Result<Vec<_>, _>>().map_err(|err| unavailable(format!("读片段失败：{err}")))
        })
    }

    /// 新建或更新一个片段。`id` 为空时新建。
    pub fn save_snippet(&self, input: &SnippetInput) -> Result<Snippet, AppError> {
        check_sql(&input.sql)?;
        if input.sql.trim().is_empty() {
            return Err(invalid("片段是空的"));
        }
        let title = check_title(&input.title)?;
        let sql = stored_sql(&input.sql);
        let now = now_millis();
        self.with(|conn| {
            let created_at = match input.id.as_deref() {
                Some(id) => {
                    check_id(id)?;
                    conn.query_row("SELECT created_at FROM snippets WHERE id = ?1", params![id], |row| {
                        row.get::<_, i64>(0)
                    })
                    .optional()
                    .map_err(|err| unavailable(format!("保存片段失败：{err}")))?
                    .ok_or_else(|| invalid("这个片段已经不在了"))?
                }
                None => i64::try_from(now).unwrap_or(0),
            };
            let snippet = Snippet {
                id: input.id.clone().unwrap_or_else(|| Uuid::new_v4().to_string()),
                title: title.clone(),
                sql: sql.clone(),
                created_at: u64::try_from(created_at).unwrap_or(0),
                updated_at: now,
            };
            conn.execute(
                "INSERT INTO snippets (id, title, sql, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5) \
                 ON CONFLICT (id) DO UPDATE SET title = ?2, sql = ?3, updated_at = ?5",
                params![snippet.id, title, sql, created_at, now as i64],
            )
            .map_err(|err| unavailable(format!("保存片段失败：{err}")))?;
            Ok(snippet)
        })
    }

    pub fn delete_snippet(&self, id: &str) -> Result<(), AppError> {
        check_id(id)?;
        self.with(|conn| {
            conn.execute("DELETE FROM snippets WHERE id = ?1", params![id])
                .map_err(|err| unavailable(format!("删除片段失败：{err}")))?;
            Ok(())
        })
    }

    // -----------------------------------------------------------------------
    // 清理
    // -----------------------------------------------------------------------

    /// 启动时的清理：过了保留期的历史、已经删掉的连接名下的历史和收藏。
    pub fn prune(&self, retention_days: u64, live_connections: &[String]) -> Result<(), AppError> {
        let cutoff = now_millis().saturating_sub(retention_days.saturating_mul(86_400_000));
        self.with(|conn| {
            let tx = conn.transaction().map_err(|err| unavailable(format!("清理查询历史失败：{err}")))?;
            tx.execute("DELETE FROM query_history WHERE created_at < ?1", params![cutoff as i64])
                .map_err(|err| unavailable(format!("清理查询历史失败：{err}")))?;
            // 连接删掉之后，它名下的历史和收藏没有意义了（收藏只对某一条连接生效）
            let stale: Vec<(String, String)> = {
                let mut stmt = tx
                    .prepare(
                        "SELECT 'history', connection_id FROM query_history WHERE connection_id IS NOT NULL \
                         UNION SELECT 'favorite', connection_id FROM favorites WHERE connection_id IS NOT NULL",
                    )
                    .map_err(|err| unavailable(format!("清理失败：{err}")))?;
                let rows = stmt
                    .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
                    .map_err(|err| unavailable(format!("清理失败：{err}")))?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|err| unavailable(format!("清理失败：{err}")))?
            };
            for (kind, connection_id) in stale {
                if live_connections.contains(&connection_id) {
                    continue;
                }
                let table = if kind == "history" { "query_history" } else { "favorites" };
                tx.execute(&format!("DELETE FROM {table} WHERE connection_id = ?1"), params![connection_id])
                    .map_err(|err| unavailable(format!("清理失败：{err}")))?;
            }
            tx.commit().map_err(unavailable)?;
            Ok(())
        })
    }
}

fn history_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryEntry> {
    let outcome: String = row.get(3)?;
    let outcome = Outcome::parse(&outcome).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::other("不认识的结局")),
        )
    })?;
    Ok(HistoryEntry {
        id: row.get(0)?,
        connection_id: row.get(1)?,
        sql: row.get(2)?,
        outcome,
        duration_ms: millis_of(row.get(4)?),
        rows: row.get::<_, Option<i64>>(5)?.map(|rows| rows.max(0) as u64),
        error: row.get(6)?,
        created_at: millis_of(row.get(7)?),
    })
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
