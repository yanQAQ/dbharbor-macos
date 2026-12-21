//! 审计库 `harbor.db`：每一次经过闸门的写操作都记在这里，连同撤销所需的写前 / 写后镜像。
//!
//! 它是本地的一个 SQLite 文件，与被管理的数据库无关。写入路径上它是**硬性前提**：
//! 审计库打不开、写不进去，闸门就不放行任何写操作（先留后路再动手）。
//!
//! 从第 2 版起，AI 助手在数据库上做的每一件事（查询、被拦下的语句、写提议的结局）也记在这里
//! （`ai_events` 表）。只记"做了什么"，**不记查出来的数据**：审计不能变成行数据的另一个出口。
//!
//! 文件损坏、版本对不上，一律报错而不是重建：重建等于丢掉撤销历史。

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::{
    drivers::DbCell,
    error::{AppError, ErrorCode},
    sql::Level,
};

/// 审计库的结构版本，存在 SQLite 的 `user_version` 里。改表结构时加一，并写迁移。
const SCHEMA_VERSION: i32 = 2;
/// 第 1 版就有的三张表。
const TABLES_V1: [&str; 3] = ["changes", "recycle_bin", "snapshots"];
/// 第 2 版加上 `ai_events`。
const TABLES: [&str; 4] = ["changes", "recycle_bin", "snapshots", "ai_events"];
/// 记进审计的语句最多留这么多字符（凭据已脱敏；再长的截断，留下开头足够认出是哪一条）。
const MAX_EVENT_STATEMENT_CHARS: usize = 8_000;
const MAX_EVENT_REASON_CHARS: usize = 1_000;

/// 写操作的来源。决定闸门有多严，也记在历史里供事后追溯。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// 在数据网格里改单元格、增删行。
    GridEdit,
    /// SQL 编辑器里由人执行的语句。
    Editor,
    /// AI 助手提议的语句。
    Ai,
    /// 导入。
    Import,
    /// 数据生成器。
    Generate,
    /// 撤销一次早先的写操作。
    Undo,
    /// 从回收站或快照恢复。
    Restore,
    /// Schema 对比、可视化改表这些由应用按内省结果生成的语句：人在确认卡片上逐句看过再确认。
    Schema,
    /// 对象管理（新建 / 替换 / 删除视图、触发器、函数、存储过程）。
    Object,
    /// 跨库复制（建表与批量数据复制）。
    Copy,
    /// Redis 键编辑与安全控制台写入。
    Redis,
    /// MongoDB 文档写入、集合管理与 `$out` / `$merge` 聚合输出。
    Mongo,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::GridEdit => "网格编辑",
            Source::Editor => "SQL 编辑器",
            Source::Ai => "AI 助手",
            Source::Import => "导入",
            Source::Generate => "数据生成器",
            Source::Undo => "撤销",
            Source::Restore => "恢复",
            Source::Schema => "结构对比",
            Source::Object => "对象管理",
            Source::Copy => "跨库复制",
            Source::Redis => "Redis",
            Source::Mongo => "MongoDB",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// 已留底、事务进行中。应用在这一步和提交之间崩溃，记录会停在这里：结果未知。
    Prepared,
    /// 事务已提交。
    Committed,
    /// 事务回滚，什么都没有写入。
    Failed,
    /// 提交途中连接断开：是否生效无法确认，需要用户核对。
    Unknown,
    /// 已被后来的撤销还原。
    Undone,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RowRecord {
    pub key: Vec<DbCell>,
    pub cells: Vec<DbCell>,
}

/// 一张表的写前 / 写后镜像。`kind` 说明这两组行怎么对应：
/// 修改——按下标一一对应；新增——只有写后；删除——只有写前。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageSet {
    pub table: String,
    pub columns: Vec<String>,
    pub kind: OpKind,
    pub before: Vec<RowRecord>,
    pub after: Vec<RowRecord>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpKind {
    Update,
    Insert,
    Delete,
}

/// 历史里的一条语句：给人看的文本，以及它实际影响的行数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutedStatement {
    pub sql: String,
    pub affected: u64,
}

/// 变更历史里的一条记录（不含镜像正文，正文用 `detail` 单独取）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeRecord {
    pub id: String,
    pub connection_id: String,
    /// 执行时这条连接的名字。连接之后被删除，历史里也还认得出它。
    pub connection_name: String,
    pub source: Source,
    pub status: Status,
    pub level: Level,
    /// `update` / `insert` / `delete` / `ddl` / `admin` / `mixed`。
    pub kind: String,
    pub table_name: Option<String>,
    pub statements: Vec<ExecutedStatement>,
    pub reasons: Vec<String>,
    /// 实际影响的行数。
    pub rows: u64,
    /// 执行前留的整表快照。
    pub snapshot_ids: Vec<String>,
    /// 有没有逐行的反向语句可用（可以撤销）。
    pub undoable: bool,
    /// 这条记录撤销的是哪一条。
    pub undo_of: Option<String>,
    pub created_at: u64,
    pub finished_at: Option<u64>,
    pub error: Option<String>,
    /// 撤销它的那条记录。
    pub undone_by: Option<String>,
}

impl ChangeRecord {
    /// 类别的中文名：历史列表与撤销说明里用。
    pub fn kind_label(&self) -> &'static str {
        match self.kind.as_str() {
            "update" => "修改",
            "insert" => "新增",
            "delete" => "删除",
            "ddl" => "结构变更",
            "admin" => "管理操作",
            "restore" => "快照恢复",
            _ => "写入",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeDetail {
    #[serde(flatten)]
    pub record: ChangeRecord,
    pub images: Vec<ImageSet>,
}

/// 回收站里的一行：被删掉的那一行的完整镜像。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecycleEntry {
    pub id: String,
    pub change_id: String,
    pub connection_id: String,
    pub table_name: String,
    pub columns: Vec<String>,
    pub row: RowRecord,
    pub deleted_at: u64,
    pub restored_at: Option<u64>,
    pub restored_by: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotReason {
    /// 高风险操作执行前留的。
    BeforeChange,
    /// 恢复快照之前，把表当前的内容再留一份：恢复本身也能撤销。
    BeforeRestore,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotMeta {
    pub id: String,
    pub connection_id: String,
    pub table_name: String,
    /// 快照文件在快照目录下的文件名。
    pub file: String,
    pub rows: u64,
    pub bytes: u64,
    pub created_at: u64,
    pub reason: SnapshotReason,
    pub change_id: Option<String>,
    /// 快照文件还在磁盘上。登记留着而文件没了（被清理或手工删除）时为假。
    #[serde(default)]
    pub file_exists: bool,
}

/// 开始一次写操作时登记的内容。
pub struct ChangeDraft {
    pub connection_id: String,
    pub connection_name: String,
    pub source: Source,
    pub level: Level,
    pub kind: &'static str,
    pub table_name: Option<String>,
    /// 给人看的语句文本（凭据已脱敏）。
    pub statements: Vec<String>,
    pub reasons: Vec<String>,
    pub snapshot_ids: Vec<String>,
    pub undo_of: Option<String>,
}

/// `finish` 从结果里拆出来、写进记录的几项。
type FinishParts<'a> = (
    &'a str,
    Option<&'a [ExecutedStatement]>,
    Option<&'a [ImageSet]>,
    bool,
    Option<&'a str>,
);

/// 事务结束后的结果。
pub enum Finish {
    Committed {
        statements: Vec<ExecutedStatement>,
        images: Vec<ImageSet>,
        undoable: bool,
    },
    Failed(String),
    /// 提交途中连接断开。镜像照常保存：撤销时靠全列比对判断事务到底有没有生效。
    Unknown {
        statements: Vec<ExecutedStatement>,
        images: Vec<ImageSet>,
        undoable: bool,
        error: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageUsage {
    pub audit_bytes: u64,
    pub snapshot_bytes: u64,
    pub changes: u64,
    pub snapshots: u64,
}

/// 清理的结果（审计库这一侧）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneReport {
    /// 登记已经删掉、文件可以从磁盘删掉的快照文件名。
    pub removed_snapshot_files: Vec<String>,
    pub removed_changes: u64,
    /// 清理之后总占用仍然超过上限（保留期内的审计记录不能删）。
    pub still_over_limit: bool,
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// 审计库出了任何问题都归到这一类：消息告诉用户写入已暂停，数据没有被改动。
fn broken(err: impl std::fmt::Display) -> AppError {
    AppError::new(
        ErrorCode::Config,
        format!(
            "本地审计库不可用，所有写操作已暂停（{err}）。读取不受影响；请检查应用数据目录里的 harbor.db"
        ),
    )
}

/// 存在库里的是 `snake_case` 的名字；读出来时对不上就是记录损坏，报错而不是猜一个。
fn enum_text<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value)
        .unwrap_or_default()
        .trim_matches('"')
        .to_string()
}

fn enum_of<T: serde::de::DeserializeOwned>(text: String) -> Result<T, AppError> {
    serde_json::from_str(&format!("\"{text}\"")).map_err(|err| broken(format!("记录损坏：{err}")))
}

fn encode<T: Serialize + ?Sized>(value: &T) -> Result<String, AppError> {
    serde_json::to_string(value)
        .map_err(|err| AppError::internal(format!("审计记录序列化失败：{err}")))
}

fn decode<T: serde::de::DeserializeOwned>(text: String) -> Result<T, AppError> {
    serde_json::from_str(&text).map_err(|err| broken(format!("记录损坏：{err}")))
}

fn millis(value: i64) -> u64 {
    value.max(0) as u64
}

const CHANGE_COLUMNS: &str = "id, connection_id, connection_name, source, status, level, kind, table_name, \
     statements, reasons, rows, snapshot_ids, undoable, undo_of, created_at, finished_at, error, undone_by";

const RECYCLE_COLUMNS: &str =
    "id, change_id, connection_id, table_name, columns, row_image, deleted_at, \
     restored_at, restored_by";

const SNAPSHOT_COLUMNS: &str =
    "id, connection_id, table_name, file, rows, bytes, created_at, reason, change_id";

use rusqlite::types::Value;

/// 库里存的都是文本和整数。读出来时类型对不上就是记录损坏：报错，不猜。
fn text(values: &[Value], index: usize) -> Result<String, AppError> {
    match values.get(index) {
        Some(Value::Text(text)) => Ok(text.clone()),
        _ => Err(broken(format!("第 {} 列不是文本", index + 1))),
    }
}

fn optional_text(values: &[Value], index: usize) -> Result<Option<String>, AppError> {
    match values.get(index) {
        Some(Value::Null) | None => Ok(None),
        Some(Value::Text(text)) => Ok(Some(text.clone())),
        _ => Err(broken(format!("第 {} 列不是文本", index + 1))),
    }
}

fn number(values: &[Value], index: usize) -> Result<i64, AppError> {
    match values.get(index) {
        Some(Value::Integer(value)) => Ok(*value),
        _ => Err(broken(format!("第 {} 列不是整数", index + 1))),
    }
}

fn optional_number(values: &[Value], index: usize) -> Result<Option<i64>, AppError> {
    match values.get(index) {
        Some(Value::Null) | None => Ok(None),
        _ => Ok(Some(number(values, index)?)),
    }
}

fn flag(values: &[Value], index: usize) -> Result<bool, AppError> {
    Ok(number(values, index)? != 0)
}

fn change_of(values: &[Value]) -> Result<ChangeRecord, AppError> {
    Ok(ChangeRecord {
        id: text(values, 0)?,
        connection_id: text(values, 1)?,
        connection_name: text(values, 2)?,
        source: enum_of(text(values, 3)?)?,
        status: enum_of(text(values, 4)?)?,
        level: enum_of(text(values, 5)?)?,
        kind: text(values, 6)?,
        table_name: optional_text(values, 7)?,
        statements: decode(text(values, 8)?)?,
        reasons: decode(text(values, 9)?)?,
        rows: millis(number(values, 10)?),
        snapshot_ids: decode(text(values, 11)?)?,
        undoable: flag(values, 12)?,
        undo_of: optional_text(values, 13)?,
        created_at: millis(number(values, 14)?),
        finished_at: optional_number(values, 15)?.map(millis),
        error: optional_text(values, 16)?,
        undone_by: optional_text(values, 17)?,
    })
}

fn recycle_of(values: &[Value]) -> Result<RecycleEntry, AppError> {
    Ok(RecycleEntry {
        id: text(values, 0)?,
        change_id: text(values, 1)?,
        connection_id: text(values, 2)?,
        table_name: text(values, 3)?,
        columns: decode(text(values, 4)?)?,
        row: decode(text(values, 5)?)?,
        deleted_at: millis(number(values, 6)?),
        restored_at: optional_number(values, 7)?.map(millis),
        restored_by: optional_text(values, 8)?,
    })
}

fn snapshot_of(values: &[Value]) -> Result<SnapshotMeta, AppError> {
    Ok(SnapshotMeta {
        id: text(values, 0)?,
        connection_id: text(values, 1)?,
        table_name: text(values, 2)?,
        file: text(values, 3)?,
        rows: millis(number(values, 4)?),
        bytes: millis(number(values, 5)?),
        created_at: millis(number(values, 6)?),
        reason: enum_of(text(values, 7)?)?,
        change_id: optional_text(values, 8)?,
        file_exists: true,
    })
}

/// 跑一条查询，把每一行的前 `width` 列交给 `read`。
fn collect<T>(
    stmt: &mut rusqlite::Statement<'_>,
    params: impl rusqlite::Params,
    width: usize,
    read: impl Fn(&[Value]) -> Result<T, AppError>,
) -> Result<Vec<T>, AppError> {
    let mut rows = stmt
        .query(params)
        .map_err(|err| broken(format!("读不出审计库：{err}")))?;
    let mut out = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|err| broken(format!("读不出审计库：{err}")))?
    {
        let values = (0..width)
            .map(|index| row.get(index))
            .collect::<Result<Vec<Value>, _>>()
            .map_err(|err| broken(format!("读不出审计库：{err}")))?;
        out.push(read(&values)?);
    }
    Ok(out)
}

pub struct Audit {
    conn: Mutex<Connection>,
    path: PathBuf,
}

impl Audit {
    /// 打开（必要时新建）`path` 上的审计库。
    pub fn open(path: &Path) -> Result<Self, AppError> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|err| broken(format!("无法创建数据目录：{err}")))?;
        }
        let mut conn =
            Connection::open(path).map_err(|err| broken(format!("打不开 harbor.db：{err}")))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|err| broken(err.to_string()))?;
        // 先看清楚打开的是什么，再改任何设置：不是自己的文件、或者已经坏了，一个字节都不动
        // （重建等于丢掉撤销历史，改别人的文件更不行）
        let version: i32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|err| {
                broken(format!(
                    "harbor.db 读不出来，它可能不是 SQLite 数据库、或者已经损坏：{err}"
                ))
            })?;
        let tables = |sql: &str| -> Result<i64, AppError> {
            conn.query_row(sql, [], |row| row.get(0))
                .map_err(|err| broken(err.to_string()))
        };
        match version {
            0 => {
                // 空的版本号：要么是新文件，要么是别人的文件
                let existing = tables("SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")?;
                if existing != 0 {
                    return Err(broken(
                        "harbor.db 不是 DBHarbor 的审计库（里面有别的表），没有动它",
                    ));
                }
            }
            SCHEMA_VERSION => {
                if count_tables(&conn, &TABLES)? != TABLES.len() as i64 {
                    return Err(broken("harbor.db 的结构不完整（四张表少了几张），没有动它"));
                }
            }
            // 第 1 版的审计库：三张旧表都在才往上迁移，只补建新表、不碰旧表里的任何记录
            1 => {
                if count_tables(&conn, &TABLES_V1)? != TABLES_V1.len() as i64 {
                    return Err(broken("harbor.db 的结构不完整（三张表少了几张），没有动它"));
                }
            }
            newer => {
                return Err(broken(format!(
                    "它由更新版本的 DBHarbor 创建（结构版本 {newer}，本版本只认到 {SCHEMA_VERSION}），请先升级应用"
                )));
            }
        }
        // 确认是自己的库（或者是个新文件）之后，才设置参数、建表。
        // 提交必须真的落盘：镜像的持久化先于数据库写入，这是"先留后路"的前提
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON;",
        )
        .map_err(|err| broken(format!("初始化审计库失败：{err}")))?;
        let creating = version == 0;
        if creating || version == 1 {
            let tx = conn
                .transaction()
                .map_err(|err| broken(format!("升级审计库失败：{err}")))?;
            // 新库建全部的表（第 1 版的三张，加上第 2 版的一张）；旧库只补建还没有的那一张
            if creating {
                tx.execute_batch(SCHEMA)
                    .map_err(|err| broken(format!("升级审计库失败：{err}")))?;
            }
            tx.execute_batch(AI_EVENTS_SCHEMA)
                .map_err(|err| broken(format!("升级审计库失败：{err}")))?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                .map_err(|err| broken(err.to_string()))?;
            tx.commit().map_err(|err| broken(err.to_string()))?;
        }
        // 文件可能被截断或改坏：每张表都读一次，读不了就当它坏了
        for table in TABLES {
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(|err| broken(format!("审计库里的 {table} 读不出来：{err}")))?;
        }
        Ok(Self {
            conn: Mutex::new(conn),
            path: path.to_path_buf(),
        })
    }

    /// 记一件 AI 助手的事。只记做了什么，不记查出来的数据（结构上就没有放数据的地方）。
    pub fn ai_event(&self, draft: &AiEventDraft<'_>) -> Result<(), AppError> {
        self.with(|conn| {
            conn.execute(
                "INSERT INTO ai_events (id, connection_id, conversation_id, action, statement, reason, \
                 rows, truncated, change_id, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    uuid::Uuid::new_v4().to_string(),
                    draft.connection_id,
                    draft.conversation_id,
                    enum_text(&draft.action),
                    draft
                        .statement
                        .map(|statement| clipped(&crate::sql::mask_credentials(statement), MAX_EVENT_STATEMENT_CHARS)),
                    draft.reason.map(|reason| clipped(reason.trim(), MAX_EVENT_REASON_CHARS)),
                    draft.rows.map(|rows| rows as i64),
                    draft.truncated,
                    draft.change_id,
                    now_millis() as i64,
                ],
            )
            .map_err(|err| broken(format!("写不进审计库：{err}")))?;
            Ok(())
        })
    }

    /// 某条连接上的 AI 事件，新的在前。`connection_id` 为空时列出所有连接的。
    pub fn ai_events(
        &self,
        connection_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AiEvent>, AppError> {
        self.with(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {EVENT_COLUMNS} FROM ai_events {} ORDER BY created_at DESC, rowid DESC LIMIT ?1",
                    if connection_id.is_some() {
                        "WHERE connection_id = ?2"
                    } else {
                        ""
                    }
                ))
                .map_err(|err| broken(err.to_string()))?;
            let limit = i64::try_from(limit).unwrap_or(200);
            match connection_id {
                Some(id) => collect(&mut stmt, params![limit, id], 10, event_of),
                None => collect(&mut stmt, params![limit], 10, event_of),
            }
        })
    }

    /// 所有操作排队执行：同一时刻只有一个线程在用这条连接。
    fn with<T>(
        &self,
        job: impl FnOnce(&mut Connection) -> Result<T, AppError>,
    ) -> Result<T, AppError> {
        let mut conn = self.conn.lock().map_err(|_| broken("内部状态异常"))?;
        job(&mut conn)
    }

    /// 登记一次即将开始的写操作，返回它的 id。
    pub fn begin(&self, draft: &ChangeDraft) -> Result<String, AppError> {
        let id = uuid::Uuid::new_v4().to_string();
        let statements: Vec<ExecutedStatement> = draft
            .statements
            .iter()
            .map(|sql| ExecutedStatement {
                sql: sql.clone(),
                affected: 0,
            })
            .collect();
        self.with(|conn| {
            conn.execute(
                "INSERT INTO changes (id, connection_id, connection_name, source, status, level, kind, table_name, \
                 statements, reasons, rows, snapshot_ids, undoable, undo_of, created_at) \
                 VALUES (?1, ?2, ?3, ?4, 'prepared', ?5, ?6, ?7, ?8, ?9, 0, ?10, 0, ?11, ?12)",
                params![
                    id,
                    draft.connection_id,
                    draft.connection_name,
                    enum_text(&draft.source),
                    enum_text(&draft.level),
                    draft.kind,
                    draft.table_name,
                    encode(&statements)?,
                    encode(&draft.reasons)?,
                    encode(&draft.snapshot_ids)?,
                    draft.undo_of,
                    now_millis() as i64,
                ],
            )
            .map_err(|err| broken(format!("写不进审计库：{err}")))?;
            Ok(())
        })?;
        Ok(id)
    }

    /// 保存镜像。事务里每经过一次屏障调用一次：先是写前镜像，写完之后是完整的写前 / 写后镜像。
    pub fn save_images(&self, id: &str, images: &[ImageSet]) -> Result<(), AppError> {
        self.with(|conn| {
            conn.execute(
                "UPDATE changes SET images = ?2 WHERE id = ?1",
                params![id, encode(&images)?],
            )
            .map_err(|err| broken(format!("写不进审计库：{err}")))?;
            Ok(())
        })
    }

    /// 事务结束：记下结果。提交成功时补上每条语句实际影响的行数，删除的行进回收站。
    pub fn finish(&self, id: &str, finish: &Finish) -> Result<(), AppError> {
        self.with(|conn| {
            let tx = conn
                .transaction()
                .map_err(|err| broken(format!("写不进审计库：{err}")))?;
            let (status, statements, images, undoable, error): FinishParts = match finish {
                    Finish::Committed { statements, images, undoable } => {
                        ("committed", Some(statements), Some(images), *undoable, None)
                    }
                    // 没有走到提交：屏障上存下的镜像与语句原样留着，失败的那次不需要覆盖它们
                    Finish::Failed(error) => ("failed", None, None, false, Some(error.as_str())),
                    // 结果未知时若未给出新的语句列表，保留 begin() 登记的原始语句供事后排查
                    Finish::Unknown { statements, images, undoable, error } => (
                        "unknown",
                        (!statements.is_empty()).then_some(statements.as_slice()),
                        Some(images),
                        *undoable,
                        Some(error.as_str()),
                    ),
                };
            let rows: u64 = statements
                .iter()
                .flat_map(|statements| statements.iter())
                .map(|statement| statement.affected)
                .sum();
            tx.execute(
                "UPDATE changes SET status = ?2, statements = COALESCE(?3, statements), \
                 images = COALESCE(?4, images), undoable = ?5, error = ?6, finished_at = ?7, rows = ?8 WHERE id = ?1",
                params![
                    id,
                    status,
                    statements.map(encode).transpose()?,
                    images.map(encode).transpose()?,
                    undoable,
                    error,
                    now_millis() as i64,
                    rows as i64,
                ],
            )
            .map_err(|err| broken(format!("写不进审计库：{err}")))?;
            if status == "committed" {
                let connection_id: String = tx
                    .query_row("SELECT connection_id FROM changes WHERE id = ?1", params![id], |row| {
                        row.get(0)
                    })
                    .map_err(|err| broken(err.to_string()))?;
                let images = images.unwrap_or_default();
                let deleted = now_millis() as i64;
                for set in images.iter().filter(|set| set.kind == OpKind::Delete) {
                    for row in &set.before {
                        tx.execute(
                            "INSERT INTO recycle_bin (id, change_id, connection_id, table_name, columns, row_image, deleted_at) \
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                            params![
                                uuid::Uuid::new_v4().to_string(),
                                id,
                                connection_id,
                                set.table,
                                encode(&set.columns)?,
                                encode(row)?,
                                deleted
                            ],
                        )
                        .map_err(|err| broken(format!("写不进回收站：{err}")))?;
                    }
                }
            }
            tx.commit().map_err(|err| broken(err.to_string()))?;
            Ok(())
        })
    }

    /// 记下 `id` 这条记录已被 `by` 撤销。
    pub fn mark_undone(&self, id: &str, by: &str) -> Result<(), AppError> {
        self.with(|conn| {
            conn.execute(
                "UPDATE changes SET status = 'undone', undone_by = ?2 WHERE id = ?1",
                params![id, by],
            )
            .map_err(|err| broken(format!("写不进审计库：{err}")))?;
            Ok(())
        })
    }

    pub fn detail(&self, id: &str) -> Result<ChangeDetail, AppError> {
        self.with(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {CHANGE_COLUMNS}, images FROM changes WHERE id = ?1"
                ))
                .map_err(|err| broken(err.to_string()))?;
            let found = collect(&mut stmt, params![id], 19, |values| {
                Ok((change_of(values)?, optional_text(values, 18)?))
            })?;
            match found.into_iter().next() {
                Some((record, images)) => {
                    let images: Vec<ImageSet> = match images {
                        Some(text) => decode(text)?,
                        None => Vec::new(),
                    };
                    Ok(ChangeDetail { record, images })
                }
                None => Err(AppError::new(
                    ErrorCode::NotFound,
                    "找不到这条变更记录，它可能已被清理",
                )),
            }
        })
    }

    /// 变更历史，新的在前。`connection_id` 为空时列出所有连接的。
    pub fn history(
        &self,
        connection_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ChangeRecord>, AppError> {
        self.with(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {CHANGE_COLUMNS} FROM changes {} ORDER BY created_at DESC, rowid DESC LIMIT ?1",
                    if connection_id.is_some() {
                        "WHERE connection_id = ?2"
                    } else {
                        ""
                    }
                ))
                .map_err(|err| broken(err.to_string()))?;
            let limit = i64::try_from(limit).unwrap_or(200);
            match connection_id {
                Some(id) => collect(&mut stmt, params![limit, id], 18, change_of),
                None => collect(&mut stmt, params![limit], 18, change_of),
            }
        })
    }

    /// 这条连接上最近一次"可以撤销、还没有撤销"的写操作（⇧⌘Z 用）。
    ///
    /// 结果未知的那些也算：撤销之前要逐行比对写后镜像，比对不上（事务其实没有提交）就什么都不做。
    pub fn last_undoable(&self, connection_id: &str) -> Result<Option<ChangeRecord>, AppError> {
        self.with(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {CHANGE_COLUMNS} FROM changes \
                     WHERE connection_id = ?1 AND status IN ('committed', 'unknown') AND undoable = 1 \
                     ORDER BY created_at DESC, rowid DESC LIMIT 1"
                ))
                .map_err(|err| broken(err.to_string()))?;
            Ok(collect(&mut stmt, params![connection_id], 18, change_of)?
                .into_iter()
                .next())
        })
    }

    pub fn recycle(&self, connection_id: &str) -> Result<Vec<RecycleEntry>, AppError> {
        self.with(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {RECYCLE_COLUMNS} FROM recycle_bin \
                     WHERE connection_id = ?1 AND restored_at IS NULL ORDER BY deleted_at DESC, rowid DESC"
                ))
                .map_err(|err| broken(err.to_string()))?;
            collect(&mut stmt, params![connection_id], 9, recycle_of)
        })
    }

    pub fn recycle_entry(&self, id: &str) -> Result<RecycleEntry, AppError> {
        self.with(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {RECYCLE_COLUMNS} FROM recycle_bin WHERE id = ?1"
                ))
                .map_err(|err| broken(err.to_string()))?;
            collect(&mut stmt, params![id], 9, recycle_of)?
                .into_iter()
                .next()
                .ok_or_else(|| AppError::new(ErrorCode::NotFound, "这一行已经不在回收站里了"))
        })
    }

    /// 回收站里的几行已经放了回去。
    pub fn recycle_restored(&self, ids: &[String], change_id: &str) -> Result<(), AppError> {
        self.with(|conn| {
            for id in ids {
                conn.execute(
                    "UPDATE recycle_bin SET restored_at = ?2, restored_by = ?3 WHERE id = ?1 AND restored_at IS NULL",
                    params![id, now_millis() as i64, change_id],
                )
                .map_err(|err| broken(format!("写不进回收站：{err}")))?;
            }
            Ok(())
        })
    }

    /// 一次删除被撤销：它删掉的行都回到了表里，回收站里对应的条目标记为已恢复。
    pub fn recycle_restored_for_change(&self, change_id: &str, by: &str) -> Result<(), AppError> {
        self.with(|conn| {
            conn.execute(
                "UPDATE recycle_bin SET restored_at = ?2, restored_by = ?3 \
                 WHERE change_id = ?1 AND restored_at IS NULL",
                params![change_id, now_millis() as i64, by],
            )
            .map_err(|err| broken(format!("写不进回收站：{err}")))?;
            Ok(())
        })
    }

    pub fn snapshot_add(&self, meta: &SnapshotMeta) -> Result<(), AppError> {
        self.with(|conn| {
            conn.execute(
                "INSERT INTO snapshots (id, connection_id, table_name, file, rows, bytes, created_at, reason, change_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    meta.id,
                    meta.connection_id,
                    meta.table_name,
                    meta.file,
                    meta.rows as i64,
                    meta.bytes as i64,
                    meta.created_at as i64,
                    enum_text(&meta.reason),
                    meta.change_id,
                ],
            )
            .map_err(|err| broken(format!("写不进审计库：{err}")))?;
            Ok(())
        })
    }

    pub fn snapshots(&self, connection_id: &str) -> Result<Vec<SnapshotMeta>, AppError> {
        self.with(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {SNAPSHOT_COLUMNS} FROM snapshots WHERE connection_id = ?1 \
                     ORDER BY created_at DESC, rowid DESC"
                ))
                .map_err(|err| broken(err.to_string()))?;
            collect(&mut stmt, params![connection_id], 9, snapshot_of)
        })
    }

    pub fn snapshot(&self, id: &str) -> Result<SnapshotMeta, AppError> {
        self.with(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {SNAPSHOT_COLUMNS} FROM snapshots WHERE id = ?1"
                ))
                .map_err(|err| broken(err.to_string()))?;
            collect(&mut stmt, params![id], 9, snapshot_of)?
                .into_iter()
                .next()
                .ok_or_else(|| AppError::new(ErrorCode::NotFound, "找不到这个快照，它可能已被清理"))
        })
    }

    /// 记下某个快照是为哪一次操作留的。
    pub fn snapshot_attach(&self, id: &str, change_id: &str) -> Result<(), AppError> {
        self.with(|conn| {
            conn.execute(
                "UPDATE snapshots SET change_id = ?2 WHERE id = ?1",
                params![id, change_id],
            )
            .map_err(|err| broken(format!("写不进审计库：{err}")))?;
            Ok(())
        })
    }

    /// 这个文件名有没有登记在案。
    pub fn snapshot_file_registered(&self, file: &str) -> Result<bool, AppError> {
        self.with(|conn| {
            let found: i64 = conn
                .query_row(
                    "SELECT count(*) FROM snapshots WHERE file = ?1",
                    params![file],
                    |row| row.get(0),
                )
                .map_err(|err| broken(err.to_string()))?;
            Ok(found > 0)
        })
    }

    /// 删掉快照的登记，返回它的信息（调用方据此删文件）。
    pub fn snapshot_remove(&self, id: &str) -> Result<SnapshotMeta, AppError> {
        let meta = self.snapshot(id)?;
        self.with(|conn| {
            conn.execute("DELETE FROM snapshots WHERE id = ?1", params![id])
                .map_err(|err| broken(err.to_string()))?;
            Ok(())
        })?;
        Ok(meta)
    }

    /// 审计库自己的占用。快照文件的大小由 `snapshots` 模块统计。
    pub fn usage(&self) -> Result<(u64, u64, u64), AppError> {
        self.with(|conn| {
            let count = |table: &str| -> Result<u64, AppError> {
                conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get::<_, i64>(0)
                })
                .map(millis)
                .map_err(|err| broken(err.to_string()))
            };
            Ok((
                std::fs::metadata(&self.path)
                    .map(|meta| meta.len())
                    .unwrap_or(0),
                count("changes")?,
                count("snapshots")?,
            ))
        })
    }

    /// 按保留期清理，并在总量超过上限时从最老的快照删起。
    ///
    /// 撤销依赖写前 / 写后镜像，镜像随记录一起删：过了保留期的记录不能再撤销，这是有意的。
    pub fn prune(
        &self,
        retention_days: u64,
        snapshot_bytes: u64,
        limit_bytes: u64,
    ) -> Result<PruneReport, AppError> {
        let day_ms = 24 * 60 * 60 * 1000u64;
        let cutoff =
            i64::try_from(now_millis().saturating_sub(retention_days.saturating_mul(day_ms)))
                .unwrap_or(i64::MAX);
        self.with(|conn| {
            let tx = conn.transaction().map_err(|err| broken(err.to_string()))?;
            let removed_changes = tx
                .execute("DELETE FROM changes WHERE created_at < ?1", params![cutoff])
                .map_err(|err| broken(err.to_string()))? as u64;
            tx.execute(
                "DELETE FROM recycle_bin WHERE deleted_at < ?1 OR change_id NOT IN (SELECT id FROM changes)",
                params![cutoff],
            )
            .map_err(|err| broken(err.to_string()))?;
            tx.execute("DELETE FROM ai_events WHERE created_at < ?1", params![cutoff])
                .map_err(|err| broken(err.to_string()))?;
            // 过了保留期的快照；没登记的文件（写了一半就崩溃留下的）也一并清掉，由调用方比对目录
            let expired = {
                let mut stmt = tx
                    .prepare(&format!(
                        "SELECT {SNAPSHOT_COLUMNS} FROM snapshots WHERE created_at < ?1"
                    ))
                    .map_err(|err| broken(err.to_string()))?;
                collect(&mut stmt, params![cutoff], 9, snapshot_of)?
            };
            for meta in &expired {
                tx.execute("DELETE FROM snapshots WHERE id = ?1", params![meta.id])
                    .map_err(|err| broken(err.to_string()))?;
            }
            let mut files: Vec<String> = expired.iter().map(|meta| meta.file.clone()).collect();
            let mut total = snapshot_bytes;
            for meta in &expired {
                total = total.saturating_sub(meta.bytes);
            }
            // 仍然超过上限：从最老的快照开始删，直到回到上限以下
            let mut over = total > limit_bytes;
            if over {
                let oldest = {
                    let mut stmt = tx
                        .prepare(&format!(
                            "SELECT {SNAPSHOT_COLUMNS} FROM snapshots ORDER BY created_at ASC, rowid ASC"
                        ))
                        .map_err(|err| broken(err.to_string()))?;
                    collect(&mut stmt, [], 9, snapshot_of)?
                };
                for meta in oldest {
                    if !over {
                        break;
                    }
                    tx.execute("DELETE FROM snapshots WHERE id = ?1", params![meta.id])
                        .map_err(|err| broken(err.to_string()))?;
                    total = total.saturating_sub(meta.bytes);
                    over = total > limit_bytes;
                    files.push(meta.file);
                }
            }
            tx.commit().map_err(|err| broken(err.to_string()))?;
            Ok(PruneReport {
                removed_snapshot_files: files,
                removed_changes,
                still_over_limit: over,
            })
        })
    }

    /// 测试用：把所有登记的时间改到很久以前，用来验证按保留期的清理。
    #[cfg(test)]
    pub(crate) fn backdate(&self) -> Result<(), AppError> {
        self.with(|conn| {
            conn.execute_batch(
                "UPDATE changes SET created_at = 1, finished_at = 2; \
                 UPDATE recycle_bin SET deleted_at = 1; \
                 UPDATE snapshots SET created_at = 1; \
                 UPDATE ai_events SET created_at = 1;",
            )
            .map_err(|err| broken(err.to_string()))
        })
    }

    /// 删过记录之后压缩文件（必须在没有事务的时候做）。
    pub fn compact(&self) -> Result<(), AppError> {
        self.with(|conn| {
            conn.execute_batch("VACUUM")
                .map_err(|err| broken(format!("压缩审计库失败：{err}")))?;
            Ok(())
        })
    }
}

/// `sqlite_master` 里这几张表各有几张。
fn count_tables(conn: &Connection, names: &[&str]) -> Result<i64, AppError> {
    let placeholders = vec!["?"; names.len()].join(", ");
    conn.query_row(
        &format!(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name IN ({placeholders})"
        ),
        rusqlite::params_from_iter(names),
        |row| row.get(0),
    )
    .map_err(|err| broken(err.to_string()))
}

/// 第 2 版加的表。新建的库和第 1 版升级上来的库都执行它，定义只此一处。
const AI_EVENTS_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS ai_events (
    id               TEXT PRIMARY KEY,
    connection_id    TEXT NOT NULL,
    conversation_id  TEXT,
    action           TEXT NOT NULL,
    statement        TEXT,
    reason           TEXT,
    rows             INTEGER,
    truncated        INTEGER NOT NULL DEFAULT 0,
    change_id        TEXT,
    created_at       INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS ai_events_connection ON ai_events (connection_id, created_at);
";

const SCHEMA: &str = "
CREATE TABLE changes (
    id               TEXT PRIMARY KEY,
    connection_id    TEXT NOT NULL,
    connection_name  TEXT NOT NULL DEFAULT '',
    source           TEXT NOT NULL,
    status           TEXT NOT NULL,
    level            TEXT NOT NULL,
    kind             TEXT NOT NULL DEFAULT '',
    table_name       TEXT,
    statements       TEXT NOT NULL DEFAULT '[]',
    reasons          TEXT NOT NULL DEFAULT '[]',
    rows             INTEGER NOT NULL DEFAULT 0,
    snapshot_ids     TEXT NOT NULL DEFAULT '[]',
    undoable         INTEGER NOT NULL DEFAULT 0,
    undo_of          TEXT,
    created_at       INTEGER NOT NULL,
    finished_at      INTEGER,
    error            TEXT,
    undone_by        TEXT,
    images           TEXT
);
CREATE INDEX changes_connection ON changes (connection_id, created_at);
CREATE TABLE recycle_bin (
    id               TEXT PRIMARY KEY,
    change_id        TEXT NOT NULL,
    connection_id    TEXT NOT NULL,
    table_name       TEXT NOT NULL,
    columns          TEXT NOT NULL,
    row_image        TEXT NOT NULL,
    deleted_at       INTEGER NOT NULL,
    restored_at      INTEGER,
    restored_by      TEXT
);
CREATE INDEX recycle_bin_connection ON recycle_bin (connection_id, restored_at);
CREATE TABLE snapshots (
    id               TEXT PRIMARY KEY,
    connection_id    TEXT NOT NULL,
    table_name       TEXT NOT NULL,
    file             TEXT NOT NULL,
    rows             INTEGER NOT NULL,
    bytes            INTEGER NOT NULL,
    created_at       INTEGER NOT NULL,
    reason           TEXT NOT NULL,
    change_id        TEXT
);
CREATE INDEX snapshots_connection ON snapshots (connection_id, created_at);
";

// ---------------------------------------------------------------------------
// AI 助手的事件
// ---------------------------------------------------------------------------

/// AI 助手在数据库上做的一件事。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiAction {
    /// 只读查询执行了。
    Read,
    /// 看了执行计划。
    Explain,
    /// 数了一张表有多少行。
    Count,
    /// 取了示例数据（这条连接打开了"允许发送示例数据"）。
    Sample,
    /// 模型想执行的语句被拦下，没有执行：写语句、黑名单里的写法、一次好几条……
    Blocked,
    /// 模型想看示例数据，但这条连接没有打开"允许发送示例数据"，没有执行。
    SampleOff,
    /// 模型提出了一次写操作，等用户在确认卡片上决定。
    Proposed,
    /// 用户在卡片上点了执行，写操作执行成功。
    Confirmed,
    /// 用户拒绝了这次写操作，没有执行。
    Declined,
    /// 用户点了执行但没有成功（过期、数据库报错、结果未知）。
    Failed,
    /// 提议没有人处理，过期作废。
    Expired,
}

/// 要记进审计库的一件 AI 事件。
pub struct AiEventDraft<'a> {
    pub connection_id: &'a str,
    /// 属于哪一次对话。
    pub conversation_id: Option<&'a str>,
    pub action: AiAction,
    /// 模型写的那条语句。落盘前脱敏口令。
    pub statement: Option<&'a str>,
    /// 被拦下的原因、失败的说明。只放 DBHarbor 自己写的文字：数据库的报错原文可能回显
    /// 语句里的字面量和约束名，不进这里。
    pub reason: Option<&'a str>,
    pub rows: Option<u64>,
    pub truncated: bool,
    /// 写操作执行成功后，`changes` 表里对应的那条记录。
    pub change_id: Option<&'a str>,
}

/// 审计里的一条 AI 事件。里面没有查出来的数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiEvent {
    pub id: String,
    pub connection_id: String,
    pub conversation_id: Option<String>,
    pub action: AiAction,
    pub statement: Option<String>,
    pub reason: Option<String>,
    pub rows: Option<u64>,
    pub truncated: bool,
    pub change_id: Option<String>,
    pub created_at: u64,
}

const EVENT_COLUMNS: &str =
    "id, connection_id, conversation_id, action, statement, reason, rows, truncated, change_id, created_at";

/// 落盘的一段文字：按字符截断，不切碎多字节字符。
fn clipped(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn event_of(values: &[Value]) -> Result<AiEvent, AppError> {
    Ok(AiEvent {
        id: text(values, 0)?,
        connection_id: text(values, 1)?,
        conversation_id: optional_text(values, 2)?,
        action: enum_of(text(values, 3)?)?,
        statement: optional_text(values, 4)?,
        reason: optional_text(values, 5)?,
        rows: optional_number(values, 6)?.map(millis),
        truncated: flag(values, 7)?,
        change_id: optional_text(values, 8)?,
        created_at: millis(number(values, 9)?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 打开应当失败；返回失败的原因（`Audit` 不实现 `Debug`，用不了 `unwrap_err`）。
    fn open_error(path: &Path) -> AppError {
        match Audit::open(path) {
            Err(err) => err,
            Ok(_) => panic!("这个审计库本不该打开：{}", path.display()),
        }
    }

    fn draft<'a>(action: AiAction, statement: Option<&'a str>) -> AiEventDraft<'a> {
        AiEventDraft {
            connection_id: "c1",
            conversation_id: Some("conv1"),
            action,
            statement,
            reason: Some("  写语句不能由 AI 直接执行  "),
            rows: Some(5),
            truncated: true,
            change_id: None,
        }
    }

    /// 造一个第 1 版的审计库：只有三张旧表，里面有一条写操作的记录。
    fn version_one_file(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE changes (
                id TEXT PRIMARY KEY, connection_id TEXT NOT NULL, connection_name TEXT NOT NULL DEFAULT '',
                source TEXT NOT NULL, status TEXT NOT NULL, level TEXT NOT NULL, kind TEXT NOT NULL DEFAULT '',
                table_name TEXT, statements TEXT NOT NULL DEFAULT '[]', reasons TEXT NOT NULL DEFAULT '[]',
                rows INTEGER NOT NULL DEFAULT 0, snapshot_ids TEXT NOT NULL DEFAULT '[]',
                undoable INTEGER NOT NULL DEFAULT 0, undo_of TEXT, created_at INTEGER NOT NULL,
                finished_at INTEGER, error TEXT, undone_by TEXT, images TEXT);
            CREATE TABLE recycle_bin (id TEXT PRIMARY KEY);
            CREATE TABLE snapshots (id TEXT PRIMARY KEY);
            INSERT INTO changes (id, connection_id, connection_name, source, status, level, kind, created_at)
                VALUES ('old1', 'c1', '示例', 'editor', 'committed', 'l1', 'update', 7);
            PRAGMA user_version = 1;",
        )
        .unwrap();
        conn
    }

    fn version_of(path: &Path) -> i32 {
        Connection::open(path)
            .unwrap()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap()
    }

    /// 第 1 版的审计库打开时往上迁移：旧的记录一条不少，新表可用，版本号更新。
    #[test]
    fn a_version_one_audit_database_is_upgraded_without_touching_its_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("harbor.db");
        drop(version_one_file(&path));

        let audit = Audit::open(&path).unwrap();
        assert_eq!(version_of(&path), SCHEMA_VERSION);
        let history = audit.history(None, 10).unwrap();
        assert_eq!(history.len(), 1, "旧记录必须还在");
        assert_eq!(history[0].id, "old1");
        assert_eq!(history[0].created_at, 7);
        assert_eq!(audit.ai_events(None, 10).unwrap(), Vec::new());

        // 迁移之后新表可以写、可以读
        audit
            .ai_event(&draft(AiAction::Read, Some("SELECT 1")))
            .unwrap();
        let events = audit.ai_events(Some("c1"), 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].action, AiAction::Read);

        // 再打开一次：已是当前版本，照常可用，不会重复迁移
        drop(audit);
        let again = Audit::open(&path).unwrap();
        assert_eq!(again.history(None, 10).unwrap().len(), 1);
        assert_eq!(again.ai_events(None, 10).unwrap().len(), 1);
    }

    /// 结构不完整的库一个字节都不动：第 1 版缺旧表、第 2 版缺新表、版本号比本版本新。
    #[test]
    fn an_incomplete_or_newer_audit_database_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();

        // 第 1 版、但少了一张旧表
        let path = dir.path().join("v1-missing.db");
        let conn = version_one_file(&path);
        conn.execute_batch("DROP TABLE recycle_bin").unwrap();
        drop(conn);
        let err = open_error(&path);
        assert_eq!(err.code, ErrorCode::Config);
        assert!(err.message.contains("结构不完整"), "{}", err.message);
        assert_eq!(version_of(&path), 1, "版本号没有被改");
        let tables: i64 = Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 2, "没有补建任何表");

        // 第 2 版、但少了 ai_events
        let path = dir.path().join("v2-missing.db");
        let conn = version_one_file(&path);
        conn.execute_batch("PRAGMA user_version = 2").unwrap();
        drop(conn);
        let err = open_error(&path);
        assert!(err.message.contains("结构不完整"), "{}", err.message);
        assert_eq!(version_of(&path), 2);

        // 比本版本新
        let path = dir.path().join("v9.db");
        let conn = version_one_file(&path);
        conn.execute_batch("PRAGMA user_version = 9").unwrap();
        drop(conn);
        let err = open_error(&path);
        assert!(err.message.contains("请先升级应用"), "{}", err.message);
        assert_eq!(version_of(&path), 9);
    }

    /// 新建出来的审计库带四张表。
    #[test]
    fn a_fresh_audit_database_has_every_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.db");
        let audit = Audit::open(&path).unwrap();
        assert_eq!(version_of(&path), SCHEMA_VERSION);
        for table in TABLES {
            let count: i64 = Connection::open(&path)
                .unwrap()
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 0, "{table}");
        }
        assert!(audit.ai_events(None, 10).unwrap().is_empty());
    }

    /// AI 事件：每一项原样写进去再读出来；语句脱敏口令、过长的截断；只列指定连接的。
    #[test]
    fn ai_events_round_trip_masked_and_clipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("harbor.db");
        let audit = Audit::open(&path).unwrap();

        // 假密钥：这是一条带口令的语句，落盘前口令必须被打码
        let secret = "mock_value";
        let statement = format!("CREATE USER u IDENTIFIED BY '{secret}'");
        audit
            .ai_event(&draft(AiAction::Blocked, Some(&statement)))
            .unwrap();
        let long = format!("SELECT '{}'", "x".repeat(MAX_EVENT_STATEMENT_CHARS + 500));
        audit.ai_event(&draft(AiAction::Read, Some(&long))).unwrap();
        let mut other = draft(AiAction::Count, None);
        other.connection_id = "c2";
        other.rows = None;
        other.truncated = false;
        audit.ai_event(&other).unwrap();

        let mine = audit.ai_events(Some("c1"), 10).unwrap();
        assert_eq!(mine.len(), 2);
        let (second, first) = (&mine[1], &mine[0]);
        assert_eq!(first.action, AiAction::Read);
        assert_eq!(
            first.statement.as_deref().map(char_count),
            Some(MAX_EVENT_STATEMENT_CHARS)
        );
        assert!(first.truncated);
        assert_eq!(
            (first.rows, first.conversation_id.as_deref()),
            (Some(5), Some("conv1"))
        );
        assert_eq!(second.action, AiAction::Blocked);
        let stored = second.statement.as_deref().unwrap();
        assert!(!stored.contains(secret), "口令进了审计库：{stored}");
        assert!(stored.contains("IDENTIFIED BY"), "{stored}");
        assert_eq!(second.reason.as_deref(), Some("写语句不能由 AI 直接执行"));
        assert!(second.created_at > 0);

        // 全部的
        let all = audit.ai_events(None, 10).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].connection_id, "c2");
        assert_eq!(all[0].statement, None);
        assert_eq!(all[0].rows, None);
    }

    fn char_count(text: &str) -> usize {
        text.chars().count()
    }

    /// 过了保留期的 AI 事件随审计记录一起清掉。
    #[test]
    fn ai_events_are_pruned_with_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("harbor.db");
        let audit = Audit::open(&path).unwrap();
        audit
            .ai_event(&draft(AiAction::Read, Some("SELECT 1")))
            .unwrap();
        audit.backdate().unwrap();
        let report = audit.prune(90, 0, u64::MAX).unwrap();
        assert_eq!(report.removed_changes, 0);
        assert!(audit.ai_events(None, 10).unwrap().is_empty());
    }

    /// 审计库里没有任何一列用来存放查出来的行：ai_events 的列就这几项。
    #[test]
    fn the_ai_events_table_has_no_place_for_row_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("harbor.db");
        drop(Audit::open(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_table_info('ai_events') ORDER BY cid")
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
                "connection_id",
                "conversation_id",
                "action",
                "statement",
                "reason",
                "rows",
                "truncated",
                "change_id",
                "created_at"
            ]
        );
    }
}
