//! 闸门服务：提议 → 评估 → 等用户确认 → 留底 → 事务内执行 → 记审计。
//!
//! 这里是写操作的唯一入口，几条规矩贯穿始终：
//!
//! - 提议里绑定的就是**要执行的那条会话和那些语句**。用户确认时如果连接已经重连，提议作废；
//! - 确认是一次性的：提议被取走后不管成败都不再有效；
//! - 只读连接上任何来源都不能写；AI 来源只能执行只读查询，写操作只出提议（用户不确认就不执行），
//!   且 L3 与黑名单里的写法对它硬拦截；
//! - 先留后路再动手：留底（逐行镜像或整表快照）失败，就什么都不执行；
//! - 事务中途任何一步与预期不符整体回滚；提交途中连接断开如实记成"结果未知"。
//!
//! 撤销、从回收站放回、从快照恢复也走这里：它们同样是写操作，同样留底、同样记进历史。

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};

use serde::{Deserialize, Serialize};

use crate::{
    alter::{self, AlterOp, AlterPlan},
    drivers::{
        grid::RowLocator,
        mongo::{
            policy::{
                classify_pipeline, compile_mutation as compile_mongo_mutation, CompiledMongoOp,
                CompiledMongoWrite, MongoMutation, PipelineClass,
            },
            MongoAggregateRequest, MongoAggregateResult, MongoDriver,
        },
        redis::{
            policy::{
                classify_command, compile_mutation, format_command_display, CommandClass,
                RedisMutation, WriteSpec,
            },
            resp::parse_command_line,
            RedisCommandResult, RedisDriver,
        },
        DbDriver, DbObject, DbValue, Dialect, GuardHook, ImageTable, ObjectKind, RawRows,
        StatementKind, TableChangeset, TableStructure,
    },
    error::{AppError, ErrorCode},
    objects::{self, ManagedKind, ObjectEditDraft, ObjectTemplate},
    sql::{self, Analyzed, Category, Level},
    vault::{ConnectionService, SettingsService, Thresholds},
};

use super::{
    audit::{
        Audit, ChangeDetail, ChangeDraft, ChangeRecord, ExecutedStatement, Finish, OpKind,
        RecycleEntry, SnapshotMeta, SnapshotReason, Source, Status, StorageUsage,
    },
    load::{LoadJob, LoadMode},
    plan::{self, Arrangement, RestorePart},
    snapshot::{SnapshotHeader, SnapshotStore, StagingStore},
};

/// 提议的有效期。过了这么久还没确认，按当前的数据重新评估。
const PROPOSAL_TTL_MILLIS: u64 = 10 * 60 * 1000;
/// 级联外键最多认这么多张子表：再多说明这次操作本来就不该按低风险放行。
const MAX_CASCADE_TABLES: u64 = 100;
/// 逐行留底的行数硬上限：留底整批读进内存、再写进审计库，再多就只留整表快照（阈值调得再高也一样）。
const MAX_IMAGE_ROWS: u64 = 10_000;

/// 这次写入最多给多少行逐行留底：阈值与硬上限取小。
pub(super) fn row_cap(thresholds: &Thresholds) -> u64 {
    thresholds.affected_row_threshold.min(MAX_IMAGE_ROWS)
}

/// "超过阈值"的原因说明；阈值高过硬上限时说清楚是上限在起作用。
fn too_many_rows(rows: u64, thresholds: &Thresholds) -> String {
    if thresholds.affected_row_threshold > MAX_IMAGE_ROWS {
        format!("预计影响 {rows} 行，超过逐行留底的上限 {MAX_IMAGE_ROWS} 行（阈值再高，逐行留底也只到这个数）")
    } else {
        format!(
            "预计影响 {rows} 行，超过阈值 {} 行",
            thresholds.affected_row_threshold
        )
    }
}
/// 没有登记的快照文件存放超过这么久才算遗留（刚写完还没来得及登记的不算）。
const ORPHAN_AGE_MILLIS: u64 = 60 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confirmation {
    /// 点一次"执行"即可。
    None,
    /// 输入表名。
    TableName,
    /// 输入数据库名。
    DatabaseName,
}

/// 等待用户确认的一次写操作。卡片上展示的每一项都来自这里。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Proposal {
    pub id: String,
    pub connection_id: String,
    pub source: Source,
    pub level: Level,
    /// 这条连接当前打开的数据库：L3 要输入的就是它。
    pub database_name: String,
    /// 给人看的 SQL（凭据已脱敏），与将要执行的语句一一对应。
    pub statements: Vec<String>,
    pub reasons: Vec<String>,
    /// 涉及的表：目标表，加上要留整表快照的表。
    pub tables: Vec<String>,
    pub target: Option<String>,
    pub estimated_rows: u64,
    /// 执行前会做什么保护。
    pub protections: Vec<String>,
    pub confirmation: Confirmation,
    /// 后端实际要求的确认短语（L2 表名 / L3 库名；不需要输入时缺省），供前端准确展示而不必再猜拆分规则。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_phrase: Option<String>,
    /// 执行后能不能一键撤销。
    pub undoable: bool,
    pub blacklisted: Vec<String>,
    pub expires_at: u64,
}

/// 一次写操作执行完的结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionReport {
    pub change_id: String,
    pub statements: usize,
    pub rows_affected: u64,
    pub undoable: bool,
    pub snapshots: Vec<String>,
    /// Redis 等非 SQL 数据源执行完成后的输出文本；SQL 写入不返回该字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

/// Redis 安全控制台的执行分流结果：只读白名单命令直接返回结果，写命令停在确认卡片上。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RedisConsoleOutcome {
    Read { result: RedisCommandResult },
    Proposed { proposal: Proposal },
}

/// MongoDB 聚合管道的执行分流结果：只读白名单管道即时返回结果，`$out` / `$merge` 停在确认卡片上。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MongoAggregateOutcome {
    Read { result: MongoAggregateResult },
    Proposed { proposal: Box<Proposal> },
}

/// 执行一段 SQL 的结果：只读的直接给出查询结果；要写的给出等待确认的提议。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SqlOutcome {
    Results { results: Vec<RawRows> },
    Proposal { proposal: Box<Proposal> },
}

/// 用户确认时输入的内容。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Acknowledgment {
    #[serde(default)]
    pub phrase: Option<String>,
}

/// 清理本地存储的结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageReport {
    pub removed_snapshots: u64,
    pub removed_changes: u64,
    /// 清理之后总占用仍然超过上限（保留期内的审计记录不能删）。
    pub still_over_limit: bool,
}

/// 一次要执行的写操作（已经评估完，留底的方式已定）。
pub(super) struct Job {
    pub(super) source: Source,
    pub(super) level: Level,
    /// `update` / `insert` / `delete` / `ddl` / `admin` / `mixed` / `restore`。
    pub(super) kind: &'static str,
    /// 写操作的目标（对象树里的表名）；没有单一下目标时为空。
    pub(super) table: Option<String>,
    pub(super) body: Body,
    /// 执行前要留整表快照的表：（表，对象树里的名字）。
    pub(super) snapshots: Vec<(ImageTable, String)>,
    /// 挂在要留快照的表上、建表语句里不包含的对象（SQLite 的索引和触发器、MySQL 的触发器）：
    /// 它们的定义跟着表的快照一起保存。
    pub(super) companions: Vec<DbObject>,
    /// 执行前只留定义的视图、索引、触发器。
    pub(super) definitions: Vec<DbObject>,
    pub(super) snapshot_reason: SnapshotReason,
    pub(super) reasons: Vec<String>,
    /// 没有逐行镜像时，给人看的"预计影响行数"。
    pub(super) estimated: u64,
    /// 这次操作撤销的是哪一条记录。
    pub(super) undo_of: Option<String>,
    /// 这次操作从回收站放回了哪些行。
    pub(super) recycled: Vec<String>,
    pub(super) blacklisted: Vec<String>,
    /// 语句里带着口令之类的凭据：数据库的报错原文可能把它带出来，不进审计。
    pub(super) credentials: bool,
    /// 评估时目标表的结构。执行之前要核一遍表还是这个样子：按旧结构拼出来的语句（改表的提议、迁移脚本）
    /// 在别的会话动过这张表之后可能做的是别的事。认不出单独一张表时为空。
    pub(super) expect_structure: Option<(String, TableStructure)>,
    /// 评估时目标非表对象的定义（视图 / 触发器 / 函数 / 存储过程）。执行前重新内省比对，
    /// 别的会话动过或删过它时以冲突拒绝，不覆盖别人的改动。
    pub(super) expect_definition: Option<(DbObject, String)>,
}

pub(super) enum Body {
    Rows(Arrangement),
    /// 快照恢复（可以是一次操作留下的几张表）：行在执行时才从文件里逐行读出，不整张读进内存。
    Restore(Vec<RestorePart>),
    /// 批量写入（导入、跨库复制、数据生成器）：同样是执行时才从暂存文件里逐行读出（见 `load`）。
    Load(Box<LoadJob>),
}

impl Job {
    fn expected_undoable(&self) -> bool {
        if !self.snapshots.is_empty() {
            return false;
        }
        match &self.body {
            Body::Rows(arrangement) => arrangement.expected_undoable(),
            // 批量写入能不能撤销在评估时就定了：留不了逐行的写后镜像时会留整表快照，上面已经返回了；
            // 走到这里的一定留着镜像（见 `load::propose_load`）
            Body::Load(_) => true,
            Body::Restore(_) => false,
        }
    }

    /// 给人看的语句。
    fn statements(&self) -> Vec<String> {
        match &self.body {
            Body::Rows(arrangement) => arrangement.display.clone(),
            Body::Load(load) => load.display.clone(),
            Body::Restore(group) => group
                .iter()
                .flat_map(|part| {
                    [
                        format!(
                            "DELETE FROM {}  -- 清空当前内容（{} 行）",
                            part.table.qualified, part.current_rows
                        ),
                        format!("INSERT INTO {} …  -- 从快照写回", part.table.qualified),
                    ]
                })
                .collect(),
        }
    }

    /// 涉及的表：计划里读写了镜像的表，加上要留快照的表。
    fn tables(&self) -> Vec<String> {
        let mut names: Vec<String> = match &self.body {
            Body::Rows(arrangement) => arrangement
                .plan
                .tables
                .iter()
                .map(|table| table.name.clone())
                .collect(),
            Body::Restore(group) => group.iter().map(|part| part.table.name.clone()).collect(),
            Body::Load(load) => vec![load.table.name.clone()],
        };
        for (_, name) in &self.snapshots {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        for object in &self.definitions {
            let label = object.display_name();
            if !names.contains(&label) {
                names.push(label);
            }
        }
        if names.is_empty() {
            if let Some(table) = &self.table {
                names.push(table.clone());
            }
        }
        names
    }
}

/// 影响评估的结论里，与留底方式无关的那部分。
struct Assessed {
    level: Level,
    kind: &'static str,
    reasons: Vec<String>,
    estimated: u64,
}

/// 一张表上的连带效应：别的表会不会跟着变、它自己有没有触发器。
pub(super) struct SideEffects {
    /// 有级联外键指向它的子表（对象树里的名字）。
    pub(super) children: Vec<String>,
    pub(super) triggers: bool,
}

/// 一次待确认的 Redis 写操作。
struct RedisJob {
    db_index: u16,
    args: Vec<Vec<u8>>,
    display: Vec<String>,
    level: Level,
    kind: &'static str,
    target_key: Option<String>,
    reasons: Vec<String>,
}

/// 一次待确认的 MongoDB 写操作（文档增删改 / 建删集合 / `$out` & `$merge` 聚合输出）。
struct MongoJob {
    op: CompiledMongoOp,
    display: Vec<String>,
    level: Level,
    kind: &'static str,
    target: String,
    reasons: Vec<String>,
}

enum PendingTarget {
    Sql {
        session: Arc<dyn DbDriver>,
        job: Box<Job>,
    },
    Redis {
        session: Arc<RedisDriver>,
        job: RedisJob,
    },
    Mongo {
        session: Arc<MongoDriver>,
        job: Box<MongoJob>,
    },
}

/// 已评估、等用户确认的写操作。提议里系着这条会话：确认时连接必须是同一条。
struct Pending {
    proposal: Proposal,
    target: PendingTarget,
    phrase: Option<String>,
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn blocked(reason: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Blocked, reason)
}

fn read_only_error() -> AppError {
    blocked("这是一个只读连接：任何来源都不能通过它修改数据。要写入请编辑连接，去掉「只读」")
}

fn expired() -> AppError {
    AppError::new(
        ErrorCode::ProposalExpired,
        "这次操作已经不在等待确认了（已确认过、已超时，或者连接重新连接过）。请重新发起，按当前的数据重新评估",
    )
}

fn not_found(what: &str) -> AppError {
    AppError::new(ErrorCode::NotFound, what.to_string())
}

/// `schema.table` 取 `table`。
fn short_name(table: &str) -> String {
    table.rsplit('.').next().unwrap_or(table).to_string()
}

/// 对象的短名：带参数签名的写成 `name(args)`，其余同 [`short_name`]。
fn short_object_name(object: &DbObject) -> String {
    let base = short_name(&object.name);
    match &object.signature {
        Some(args) => format!("{base}({args})"),
        None => base,
    }
}

/// 按方言引用带可选库 / 模式前缀的对象名（按第一个 `.` 拆段，保留对象名里可能自带的点）。
fn quote_qualified(dialect: Dialect, name: &str) -> String {
    objects::quote_object_name(dialect, name)
}

/// 判断一个带前缀的对象名（`schema.name`）是否落在 `DROP DATABASE` / `DROP SCHEMA` 的目标范围内。
/// - PostgreSQL / SQL Server `DROP DATABASE` 覆盖当前库里全部非系统模式；
/// - PostgreSQL `DROP SCHEMA` 精确匹配模式名（未加引号的已在 SQL 分析阶段折成小写）；
/// - MySQL `DROP DATABASE` / `DROP SCHEMA` 与 SQL Server `DROP SCHEMA` 按不区分大小写匹配模式名。
fn in_drop_scope(dialect: Dialect, verb: &str, scope: &str, object_name: &str) -> bool {
    if matches!(dialect, Dialect::Postgres | Dialect::Mssql) && verb == "DROP DATABASE" {
        return true;
    }
    let Some((schema, _)) = object_name.split_once('.') else {
        return false;
    };
    if dialect == Dialect::Postgres {
        schema == scope
    } else {
        schema.eq_ignore_ascii_case(scope)
    }
}

fn text(value: impl Into<String>) -> DbValue {
    DbValue::Text(value.into())
}

/// 提交途中连接断开：驱动在错误里带 `outcome: unknown`。
fn is_unknown(err: &AppError) -> bool {
    err.details
        .as_ref()
        .and_then(|details| details.get("outcome"))
        .and_then(|outcome| outcome.as_str())
        == Some("unknown")
}

/// 锁被"毒化"说明上一次持有它的操作中途崩溃了。这里的锁只保护内存里的登记表，重置它没有副作用。
fn unlocked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn not_undoable(record: &ChangeRecord) -> AppError {
    let why = match record.status {
        Status::Undone => "它已经被撤销过了",
        Status::Failed => "它当时已经回滚，没有写入任何数据",
        _ => "它没有留下逐行的写前 / 写后镜像",
    };
    let fallback = if record.snapshot_ids.is_empty() {
        "需要还原请从整表快照恢复".to_string()
    } else {
        format!(
            "可以从执行前留下的快照恢复（{}）",
            record
                .snapshot_ids
                .iter()
                .map(|id| id.get(..8).unwrap_or(id))
                .collect::<Vec<_>>()
                .join("、")
        )
    };
    AppError::new(
        ErrorCode::Validation,
        format!("这次操作不能一键撤销：{why}。{fallback}"),
    )
}

fn structure_changed(table: &str, now: usize, recorded: usize) -> AppError {
    AppError::new(
        ErrorCode::Conflict,
        format!("表「{table}」的结构在留底之后变过（现在是 {now} 列，留底时是 {recorded} 列），不能自动写入，以免写错列"),
    )
}

/// 这一列是不是定位行用的列，或者唯一索引上的列：改它可能触发级联外键。
fn is_key_column(table: &ImageTable, column: &str) -> bool {
    let key: Vec<usize> = match &table.locator {
        RowLocator::Key { columns } => columns.clone(),
        _ => Vec::new(),
    };
    table.info.columns.iter().enumerate().any(|(index, info)| {
        let named = info.name.eq_ignore_ascii_case(column);
        let unique = table.info.indexes.iter().any(|index| {
            index.unique
                && index
                    .columns
                    .iter()
                    .flatten()
                    .any(|name| name.eq_ignore_ascii_case(&info.name))
        });
        named && (key.contains(&index) || info.primary_key || unique)
    })
}

fn kind_of(analyzed: &Analyzed) -> &'static str {
    match (&analyzed.shape, analyzed.category) {
        (Some(shape), _) => match shape.kind {
            sql::WriteKind::Insert => "insert",
            sql::WriteKind::Update => "update",
            sql::WriteKind::Delete => "delete",
        },
        (None, Category::Ddl) => "ddl",
        (None, Category::Admin) => "admin",
        _ => "mixed",
    }
}

/// 按等级决定确认方式，以及要输入的短语。SQLite 没有模式前缀，表名里本身带 `.` 时保留全名。
fn confirmation(
    dialect: Dialect,
    level: Level,
    table: Option<&str>,
    database: &str,
) -> (Confirmation, Option<String>) {
    match level {
        Level::L3 => (Confirmation::DatabaseName, Some(database.to_string())),
        // L2 输入目标表名；没有表可点名（或者表名恰好就是数据库名）时改用数据库名
        Level::L2 => {
            let display = table.map(|name| {
                if dialect == Dialect::Sqlite {
                    name.to_string()
                } else {
                    name.split_once('.')
                        .map(|(_, rest)| rest)
                        .unwrap_or(name)
                        .to_string()
                }
            });
            match display {
                Some(name) if !name.is_empty() && name != database => {
                    (Confirmation::TableName, Some(name))
                }
                _ => (Confirmation::DatabaseName, Some(database.to_string())),
            }
        }
        _ => (Confirmation::None, None),
    }
}

/// 写操作执行前会做什么保护：确认卡片上逐条展示。
fn protections(job: &Job) -> Vec<String> {
    let mut out = Vec::new();
    if let Body::Rows(arrangement) = &job.body {
        if arrangement.expected_undoable() {
            out.push("逐行留底：记下每一行的原值，执行后可以用 ⇧⌘Z 撤销".to_string());
        }
        if arrangement
            .images
            .iter()
            .any(|spec| spec.kind == OpKind::Delete)
        {
            out.push("被删除的行进回收站".to_string());
        }
    }
    if !job.snapshots.is_empty() {
        let names: Vec<String> = job
            .snapshots
            .iter()
            .map(|(_, name)| short_name(name))
            .collect();
        out.push(format!("执行前留下整表快照：{}", names.join("、")));
    }
    if !job.definitions.is_empty() {
        let names: Vec<String> = job.definitions.iter().map(short_object_name).collect();
        out.push(format!("执行前留下定义：{}", names.join("、")));
    }
    if out.is_empty() {
        out.push("这条语句没有可以事先留下的后路：请确认你有备份".to_string());
    }
    out
}

/// 实际执行的语句与影响行数。写语句与给人看的语句一一对应时按位置记；
/// 分批写入（快照恢复、批量写入）比给人看的多，多出来的行数记在最后一句上。
fn executed(display: &[String], affected: &[u64]) -> Vec<ExecutedStatement> {
    let mut statements: Vec<ExecutedStatement> = display
        .iter()
        .map(|sql| ExecutedStatement {
            sql: sql.clone(),
            affected: 0,
        })
        .collect();
    for (index, &count) in affected.iter().enumerate() {
        match statements.len().checked_sub(1) {
            // 给人看的最后一句承接它之后所有批次的行数
            Some(slot) if index >= slot => statements[slot].affected += count,
            Some(_) => statements[index].affected += count,
            None => break,
        }
    }
    statements
}

/// 一行结果里的第一个值，当作数字读出来。
async fn scalar(session: &dyn DbDriver, sql: &str, params: Vec<DbValue>) -> Result<u64, AppError> {
    let rows = session.read_raw(sql, &params, 1, false).await?;
    rows.rows
        .first()
        .and_then(|row| row.first())
        .and_then(|cell| cell.value.as_deref())
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| AppError::internal("数据库没有返回预期的数值"))
}

/// 一列结果里的全部文本值。
fn texts(rows: &RawRows) -> Vec<String> {
    rows.rows
        .iter()
        .filter_map(|row| row.first())
        .filter_map(|cell| cell.value.clone())
        .collect()
}

/// 语句里的表名换成对象树里的写法：MySQL 补上当前库名，SQL Server 补上当前默认模式名（通常为 dbo）。
async fn resolve(session: &dyn DbDriver, name: &str) -> Result<String, AppError> {
    if !name.contains('.') {
        match session.dialect() {
            Dialect::Mysql => {
                let database = session.database_name().await?;
                if !database.is_empty() {
                    return Ok(format!("{database}.{name}"));
                }
            }
            Dialect::Mssql => {
                let schema = session
                    .default_schema()
                    .await?
                    .unwrap_or_else(|| "dbo".to_string());
                return Ok(format!("{schema}.{name}"));
            }
            _ => {}
        }
    }
    Ok(name.to_string())
}

/// 语句里点名的表里，现在就存在、需要留快照的那些。
async fn snapshot_targets(
    session: &dyn DbDriver,
    analyzed: &Analyzed,
) -> Result<Vec<String>, AppError> {
    // 删掉整个数据库 / 模式：里面的每张表都要留底
    if matches!(analyzed.verb, "DROP DATABASE" | "DROP SCHEMA") {
        let dialect = session.dialect();
        let scope = analyzed.tables.first().cloned().unwrap_or_default();
        let mut names = Vec::new();
        for object in session.list_objects().await? {
            if object.kind == ObjectKind::Table
                && in_drop_scope(dialect, analyzed.verb, &scope, &object.name)
            {
                names.push(object.name);
            }
        }
        return Ok(names);
    }
    // 新建的数据库 / 模式：里面还没有表
    if matches!(analyzed.verb, "CREATE DATABASE" | "CREATE SCHEMA") {
        return Ok(Vec::new());
    }
    let creates = matches!(analyzed.verb, "CREATE TABLE" | "CREATE VIRTUAL TABLE");
    let mut names = Vec::new();
    for name in &analyzed.tables {
        let table = resolve(session, name).await?;
        match session.image_table(&table).await {
            Ok(_) => names.push(table),
            // 新建的对象还不存在，没有东西可留
            Err(err) if creates && err.code == ErrorCode::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(names)
}

/// 语句点到的一个视图、索引、触发器、函数或存储过程在对象树里的节点。
/// 对象不存在时返回 `None`（语句执行时会失败，或者带着 IF EXISTS / 是新建）。
async fn find_object(
    session: &dyn DbDriver,
    objects: &[DbObject],
    definition: &sql::Definition,
) -> Result<Option<DbObject>, AppError> {
    let dialect = session.dialect();
    let kind = match definition.kind {
        "view" => ObjectKind::View,
        "index" => ObjectKind::Index,
        "trigger" => ObjectKind::Trigger,
        "function" => ObjectKind::Function,
        "procedure" => ObjectKind::Procedure,
        _ => return Ok(None),
    };
    let name = resolve(session, &definition.name).await?;
    let owner = match &definition.owner {
        Some(owner) => Some(resolve(session, owner).await?),
        None => None,
    };
    let found: Vec<&DbObject> = objects
        .iter()
        .filter(|object| {
            object.kind == kind
                && same_name(dialect, &object.name, &name)
                && owner.as_ref().is_none_or(|owner| {
                    object
                        .table
                        .as_deref()
                        .is_some_and(|table| same_name(dialect, table, owner))
                })
        })
        .collect();
    if found.is_empty() {
        return Ok(None);
    }
    // PostgreSQL 的函数 / 存储过程可以按参数类型重载：写明了参数时用 `to_regprocedure` 精确定位
    if dialect == Dialect::Postgres && matches!(kind, ObjectKind::Function | ObjectKind::Procedure)
    {
        if let Some(input_types) = definition.args.as_deref() {
            // 已经与 `pg_get_function_identity_arguments` 完全一致时直接命中（例如空参 `""` 或对象管理生成的语句）
            let exact: Vec<&DbObject> = found
                .iter()
                .copied()
                .filter(|object| object.signature.as_deref() == Some(input_types))
                .collect();
            if let [one] = exact.as_slice() {
                return Ok(Some((*one).clone()));
            }
            // 用服务器自己解析参数类型别名（如 `int` ↔ `integer`、`varchar` ↔ `character varying`）
            let prokind = if kind == ObjectKind::Procedure {
                "p"
            } else {
                "f"
            };
            let probe = format!(
                "{}({input_types})",
                quote_qualified(Dialect::Postgres, &name)
            );
            let rows = session
                .read_raw(
                    "SELECT n.nspname || '.' || p.proname, pg_get_function_identity_arguments(p.oid) \
                     FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
                     WHERE p.oid = to_regprocedure($1)::oid AND p.prokind::text = $2",
                    &[text(probe), text(prokind)],
                    2,
                    false,
                )
                .await
                .map_err(|_| {
                    AppError::new(
                        ErrorCode::Validation,
                        format!(
                            "无法按参数签名定位已有的对象「{}({input_types})」，请检查参数类型写法",
                            definition.name
                        ),
                    )
                })?;
            return match rows.rows.as_slice() {
                [] => Ok(None),
                [row] => {
                    let full = row
                        .first()
                        .and_then(|c| c.value.clone())
                        .unwrap_or_default();
                    let sig = row.get(1).and_then(|c| c.value.clone()).unwrap_or_default();
                    Ok(Some(DbObject {
                        kind,
                        name: full,
                        table: None,
                        signature: Some(sig),
                    }))
                }
                _ => Err(AppError::new(
                    ErrorCode::Validation,
                    format!(
                        "有多个同名的重载对象「{}」：请在语句里带上所属模式和完整的参数类型",
                        definition.name
                    ),
                )),
            };
        }
    }
    match found.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some((*one).clone())),
        _ => Err(AppError::new(
            ErrorCode::Validation,
            format!(
                "有好几个对象都叫「{}」：请在语句里带上所属的库、模式或参数类型",
                definition.name
            ),
        )),
    }
}

/// 对象树里的名字与语句里写的名字是不是同一个对象。语句里写了所属的库 / 模式就整体比对；
/// 只写了对象名时按对象名比对（同名的好几个由调用方报错，不会挑错）。
/// PostgreSQL 的标识符区分大小写，MySQL 和 SQLite 不区分。
pub(crate) fn same_name(dialect: Dialect, object_name: &str, given: &str) -> bool {
    let eq = |left: &str, right: &str| {
        if dialect == Dialect::Postgres {
            left == right
        } else {
            left.eq_ignore_ascii_case(right)
        }
    };
    if given.contains('.') {
        eq(object_name, given)
    } else {
        eq(&short_name(object_name), given)
    }
}

/// 删库 / 删模式的提议里必须说清楚快照覆盖了什么：表、视图、函数、存储过程的定义会留下，序列、事件等对象的不会。
async fn scope_coverage(session: &dyn DbDriver, analyzed: &Analyzed) -> Result<String, AppError> {
    let scope = analyzed.tables.first().cloned().unwrap_or_default();
    let others =
        match session.dialect() {
            Dialect::Postgres if analyzed.verb == "DROP DATABASE" => scalar(
                session,
                "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind = 'S' AND n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema'",
                Vec::new(),
            )
            .await?,
            Dialect::Postgres => scalar(
                session,
                "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind = 'S' AND n.nspname = $1",
                vec![text(scope)],
            )
            .await?,
            Dialect::Mysql => {
                scalar(
                    session,
                    "SELECT count(*) FROM information_schema.EVENTS WHERE LOWER(EVENT_SCHEMA) = LOWER(?)",
                    vec![text(scope)],
                )
                .await?
            }
            Dialect::Mssql if analyzed.verb == "DROP DATABASE" => {
                scalar(
                    session,
                    "SELECT count(*) FROM sys.sequences sq JOIN sys.schemas s ON s.schema_id = sq.schema_id \
                     WHERE s.name NOT IN ('sys', 'INFORMATION_SCHEMA', 'guest')",
                    Vec::new(),
                )
                .await?
            }
            Dialect::Mssql => {
                scalar(
                    session,
                    "SELECT count(*) FROM sys.sequences sq JOIN sys.schemas s ON s.schema_id = sq.schema_id WHERE LOWER(s.name) = LOWER(@P1)",
                    vec![text(scope)],
                )
                .await?
            }
            Dialect::Sqlite => 0,
        };
    let mut reason =
        "快照保存范围里每张表的数据和结构、每个视图 / 函数 / 存储过程的定义".to_string();
    if others > 0 {
        reason.push_str(&format!(
            "；范围里另有 {others} 个序列、定时事件等对象，它们的定义不会保存，需要的话请先导出"
        ));
    } else {
        reason.push_str("；序列、类型、定时事件等对象（如果有）的定义不会保存");
    }
    Ok(reason)
}

/// 留不了逐行镜像的语句：只校验它成功执行，保护全靠执行前的整表快照。
async fn snapshot_job(
    source: Source,
    session: &Arc<dyn DbDriver>,
    analyzed: &Analyzed,
    params: &[DbValue],
    names: Vec<String>,
    assessed: Assessed,
    extras: Extras,
) -> Result<Job, AppError> {
    let mut snapshots = Vec::new();
    for name in names {
        snapshots.push((session.image_table(&name).await?, name));
    }
    let kind = match analyzed.shape.as_ref().map(|shape| shape.kind) {
        Some(sql::WriteKind::Insert) => StatementKind::Insert,
        _ => StatementKind::Update,
    };
    Ok(Job {
        source,
        level: assessed.level,
        kind: assessed.kind,
        table: analyzed.target.clone(),
        body: Body::Rows(plan::plain(
            session.dialect(),
            &[(kind, analyzed.sql.clone(), params.to_vec())],
            assessed.kind,
        )),
        snapshots,
        companions: extras.companions,
        definitions: extras.definitions,
        snapshot_reason: SnapshotReason::BeforeChange,
        reasons: assessed.reasons,
        estimated: assessed.estimated,
        undo_of: None,
        recycled: Vec::new(),
        blacklisted: analyzed.blacklisted.clone(),
        credentials: analyzed.has_credentials,
        expect_structure: None,
        expect_definition: None,
    })
}

/// 整表快照之外还要留下的东西，以及为它们加进提议里的说明。
#[derive(Default)]
struct Extras {
    companions: Vec<DbObject>,
    definitions: Vec<DbObject>,
    reasons: Vec<String>,
}

/// 把 `schema.table` 拆开（与 `drivers::mysql::schema::split_name` 一致，用 `split_once('.')`，
/// 保证表名含 `.` 时库名与表名不会错位）；没写模式名时用这条连接当前选定的数据库。
async fn mysql_schema(session: &dyn DbDriver, table: &str) -> Result<(String, String), AppError> {
    let (schema, name) = match table.split_once('.') {
        Some((schema, name)) => (schema.to_string(), name.to_string()),
        None => (session.database_name().await?, table.to_string()),
    };
    if schema.is_empty() {
        return Err(AppError::new(
            ErrorCode::Validation,
            "这条连接没有选定数据库：请在连接设置里填上数据库名",
        ));
    }
    Ok((schema, name))
}

pub struct SafetyService {
    connections: Arc<ConnectionService>,
    pub(super) settings: Arc<SettingsService>,
    /// 审计库打不开时记下原因：读历史、写数据都如实报这个错，写入就此暂停。
    audit: Result<Arc<Audit>, Arc<AppError>>,
    snapshots: SnapshotStore,
    pending: Mutex<HashMap<String, Pending>>,
    /// 被执行过的提议：提议编号 → 它产生的那条变更记录的编号（以及记下的时间）。
    /// 对话循环拿前端报来的变更编号到这里核对——它只认这里记下的因果，不看时间先后。
    executed: Mutex<HashMap<String, (String, u64)>>,
    /// 批量写入的行在评估提议时暂存在这里（`staging/`），确认之后才写进数据库。
    pub(super) staging: StagingStore,
}

impl SafetyService {
    pub fn has_pending_proposals(&self) -> bool {
        let now = now_millis();
        unlocked(&self.pending)
            .values()
            .any(|item| item.proposal.expires_at > now)
    }

    /// `data_dir` 是应用的数据目录：审计库是 `harbor.db`，快照放在 `snapshots/` 下面，
    /// 批量写入的暂存放在 `staging/` 下面。
    pub fn new(
        connections: Arc<ConnectionService>,
        settings: Arc<SettingsService>,
        data_dir: &Path,
    ) -> Self {
        let audit = Audit::open(&data_dir.join("harbor.db"))
            .map(Arc::new)
            .map_err(Arc::new);
        Self {
            connections,
            settings,
            audit,
            snapshots: SnapshotStore::new(data_dir.join("snapshots")),
            staging: StagingStore::new(data_dir.join("staging")),
            pending: Mutex::new(HashMap::new()),
            executed: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn audit(&self) -> Result<&Arc<Audit>, AppError> {
        match &self.audit {
            Ok(audit) => Ok(audit),
            Err(err) => Err(AppError::new(err.code, err.message.clone())),
        }
    }

    /// 连接的名字与是否只读。
    fn connection(&self, connection_id: &str) -> Result<(String, bool), AppError> {
        self.connections
            .list()?
            .into_iter()
            .find(|connection| connection.id == connection_id)
            .map(|connection| (connection.name, connection.read_only))
            .ok_or_else(|| not_found(&format!("找不到连接「{connection_id}」")))
    }

    /// 审计库可用。AI 助手碰数据之前先问这一句：审计不了就不碰（fail-closed）。
    pub fn audit_ready(&self) -> Result<(), AppError> {
        self.audit().map(|_| ())
    }

    /// 这份提议的执行产生了哪条变更记录。只认闸门自己记下的（[`Self::run`]）；问过一次就清掉，
    /// 一份提议只能执行一次。没人来问的（对话那一轮已经不在了）留到一小时后顺手清掉。
    pub fn executed_change_of(&self, proposal_id: &str) -> Option<String> {
        unlocked(&self.executed)
            .remove(proposal_id)
            .map(|(change_id, _)| change_id)
    }

    /// 测试用：人为把一份提议和一条变更记录拴在一起，模拟闸门的记账出了错。
    /// 对话循环不能只信这本账——它还会到审计库里核对（见 `ai::chat::e2e_limits`）。
    #[cfg(test)]
    pub(crate) fn link_execution_for_test(&self, proposal_id: &str, change_id: &str) {
        self.note_executed(proposal_id, change_id);
    }

    /// 记下：这份提议的执行产生了哪条变更记录。
    fn note_executed(&self, proposal_id: &str, change_id: &str) {
        let mut executed = unlocked(&self.executed);
        let now = now_millis();
        let keep_since = now.saturating_sub(3_600_000);
        executed.retain(|_, (_, at)| *at >= keep_since);
        executed.insert(proposal_id.to_string(), (change_id.to_string(), now));
    }

    /// 记一件 AI 助手的事（查询、被拦下的语句、写提议的结局）。里面没有查出来的数据。
    pub fn ai_event(&self, draft: &super::audit::AiEventDraft<'_>) -> Result<(), AppError> {
        self.audit()?.ai_event(draft)
    }

    /// 某条连接上的 AI 事件，新的在前。`connection_id` 为空时列出所有连接的。
    pub fn ai_events(
        &self,
        connection_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<super::audit::AiEvent>, AppError> {
        self.audit()?.ai_events(connection_id, limit)
    }

    /// 一条打开着的会话，只读的也行：给只读的操作用（比如数据生成器的预览）。
    pub(super) fn opened(&self, connection_id: &str) -> Result<Arc<dyn DbDriver>, AppError> {
        self.connection(connection_id)?;
        self.connections.session(connection_id)
    }

    /// 一条可以写的会话：连接必须打开着，而且不是只读的。
    pub(super) fn writable(&self, connection_id: &str) -> Result<Arc<dyn DbDriver>, AppError> {
        if self.connection(connection_id)?.1 {
            return Err(read_only_error());
        }
        self.connections.session(connection_id)
    }

    // -----------------------------------------------------------------------
    // 提议
    // -----------------------------------------------------------------------

    /// 网格编辑：把结构化的修改翻译成语句，按行留底，给出提议。
    pub async fn propose_grid(
        &self,
        connection_id: &str,
        changes: &TableChangeset,
    ) -> Result<Proposal, AppError> {
        let session = self.writable(connection_id)?;
        let thresholds = self.settings.effective(connection_id)?;
        self.audit()?;
        // 语句在这里当场生成；确认之后执行的就是这一批，不再重新生成
        let statements = session.build_changes(changes).await?;
        let table = session.image_table(&changes.table).await?;
        let rows = statements.len() as u64;
        let row_level = plan::grid(session.dialect(), &table, changes, &statements)?;
        let kind = row_level.kind;
        let side = self.side_effects(session.as_ref(), &table).await?;
        let too_many = rows > row_cap(&thresholds);
        // 删除或改主键会连带改动子表：那些改动留不了底
        let touches_key = !changes.deletes.is_empty()
            || changes.updates.iter().any(|update| {
                update
                    .set
                    .iter()
                    .any(|change| is_key_column(&table, &change.column))
            });
        let cascades = touches_key && !side.children.is_empty();
        let mut reasons = vec!["按行键逐行修改，每条语句都必须恰好命中一行".to_string()];
        if too_many {
            reasons.push(too_many_rows(rows, &thresholds));
        }
        if side.triggers {
            reasons
                .push("这张表上有触发器：一次写入可能连带改动别的表，逐行撤销不完整".to_string());
        }
        if cascades {
            reasons.push(format!(
                "有级联外键指向这张表（{}）：删除或改主键会连带改动子表，只能靠整表快照保护",
                side.children.join("、")
            ));
        }
        let mut companions = Vec::new();
        // 高风险时照样按行留底（每条语句必须恰好命中一行，删掉的行进回收站），只是逐行撤销不完整
        // （触发器 / 级联会改到别的表），保护以整表快照为主，不提供一键撤销
        let (level, body, snapshots) = if too_many || side.triggers || cascades {
            let mut names = side.children;
            names.push(changes.table.clone());
            companions = self.companions_of(session.as_ref(), &names).await?;
            let snapshots = self.snapshot_list(session.as_ref(), names).await?;
            (Level::L2, Body::Rows(row_level), snapshots)
        } else {
            (Level::L1, Body::Rows(row_level), Vec::new())
        };
        let job = Job {
            source: Source::GridEdit,
            level,
            kind,
            table: Some(changes.table.clone()),
            body,
            snapshots,
            companions,
            definitions: Vec::new(),
            snapshot_reason: SnapshotReason::BeforeChange,
            reasons,
            estimated: rows,
            undo_of: None,
            recycled: Vec::new(),
            blacklisted: Vec::new(),
            credentials: false,
            expect_structure: None,
            expect_definition: None,
        };
        self.register(connection_id, session, job).await
    }

    /// 执行一段 SQL：只读的直接执行并返回结果；要写的评估之后给出提议。
    ///
    /// AI 来源（P6 起）：只读查询直接执行；写操作**只出提议**，等用户在确认卡片上决定——
    /// 这里从不替任何人确认，所以模型没有任何途径写入。L3 的操作和黑名单里的写法对 AI 硬性拒绝，
    /// 连提议都不出；加上只读会话由数据库自己强制，被误判成读的写语句也会被数据库挡下。
    pub async fn propose_sql(
        &self,
        connection_id: &str,
        source: Source,
        text: &str,
        params: &[DbValue],
    ) -> Result<SqlOutcome, AppError> {
        let session = self.connections.session(connection_id)?;
        let script = sql::analyze(session.dialect(), text);
        if let Some(reason) = script.refused() {
            return Err(blocked(reason.to_string()));
        }
        if script.statements.is_empty() {
            return Err(AppError::new(ErrorCode::Validation, "没有可执行的语句"));
        }
        // 整段脚本先全部检查一遍，任何一句不让执行，就一句都不执行
        let blacklisted: Vec<String> = script
            .statements
            .iter()
            .flat_map(|statement| statement.blacklisted.iter().cloned())
            .collect();
        let ai_blocked = |what: &str| {
            blocked(format!(
                "AI 不能发起{what}：请自己核对后在 SQL 编辑器里执行"
            ))
        };
        if source == Source::Ai && !blacklisted.is_empty() {
            return Err(ai_blocked(&format!(
                "带黑名单函数或写法的语句（{}）",
                blacklisted.join("、")
            )));
        }
        let reads = script
            .statements
            .iter()
            .all(|statement| statement.category == Category::Read);
        // 只读的脚本直接执行。人执行的 EXPLAIN ANALYZE（会真的跑一遍）也算读；AI 只能跑 L0
        if script.is_read_only() || (reads && source != Source::Ai && script.level() <= Level::L1) {
            if !params.is_empty() && script.statements.len() > 1 {
                return Err(AppError::new(
                    ErrorCode::Validation,
                    "带参数的语句一次只能执行一句",
                ));
            }
            let limit = self.settings.effective(connection_id)?.query_row_limit;
            let mut results = Vec::new();
            for statement in &script.statements {
                results.push(
                    session
                        .read_raw(&statement.sql, params, limit, statement.is_query)
                        .await?,
                );
            }
            return Ok(SqlOutcome::Results { results });
        }
        // AI 只能提议 L1 / L2 的写操作；L3（灾难性 / 越权）对它硬拦截，连提议都不出
        if source == Source::Ai {
            if let Some(first) = script
                .statements
                .iter()
                .find(|statement| statement.level == Level::L3)
            {
                return Err(ai_blocked(&format!(
                    "L3（灾难性 / 越权）的操作。这条语句是{}（{}）",
                    first.level.label(),
                    first.reasons.join("；")
                )));
            }
        }
        if self.connection(connection_id)?.1 {
            return Err(read_only_error());
        }
        if script.statements.len() > 1 {
            return Err(AppError::new(
                ErrorCode::Validation,
                "一次只能执行一条写语句：请把脚本拆开逐条执行",
            ));
        }
        let analyzed = &script.statements[0];
        if analyzed.placeholders != params.len() {
            return Err(AppError::new(
                ErrorCode::Validation,
                format!(
                    "参数的个数与语句里的占位符对不上（{} 个占位符，{} 个参数）",
                    analyzed.placeholders,
                    params.len()
                ),
            ));
        }
        let job = self
            .assess(
                source,
                &session,
                analyzed,
                params,
                self.settings.effective(connection_id)?,
            )
            .await?;
        Ok(SqlOutcome::Proposal {
            proposal: Box::new(self.register(connection_id, session, job).await?),
        })
    }

    /// Schema 对比生成的迁移脚本：一个提议，卡片上的语句就是脚本里的那几句（按执行的先后）。
    ///
    /// 几条语句在同一个事务里，任何一句出错整体回滚——所以 MySQL / MariaDB 上一次只收一条：那里每一条结构变更
    /// 都会自己提交，几条放在一起、中途出错时前面的已经生效，没法如实报成"整体回滚"。
    ///
    /// 这条路只收"修改表结构"的语句（`ALTER TABLE`、建索引、删索引），而且逐条过与 SQL 编辑器相同的分级
    /// （整表快照、要输入表名）。它不是又一条执行任意 SQL 的口子。
    pub async fn propose_schema(
        &self,
        connection_id: &str,
        statements: &[String],
    ) -> Result<Proposal, AppError> {
        let session = self.writable(connection_id)?;
        self.schema_job(connection_id, session, statements, None)
            .await
    }

    /// 可视化改表的预览：按当下的结构拼出将要执行的语句。只读——只读连接上也行。
    pub async fn preview_alter(
        &self,
        connection_id: &str,
        table: &str,
        ops: &[AlterOp],
    ) -> Result<AlterPlan, AppError> {
        let session = self.opened(connection_id)?;
        let (plan, _) = alter::assess(session.as_ref(), table, ops).await?;
        Ok(plan)
    }

    /// 可视化改表：按当下的结构把改动拼成语句，交给迁移脚本那条路评估成一份提议。这里只到提议为止，
    /// 执行仍然只有确认这一条路。MySQL / MariaDB 上一次只收一条（计划里的 `batch`）。
    pub async fn propose_alter(
        &self,
        connection_id: &str,
        table: &str,
        ops: &[AlterOp],
    ) -> Result<Proposal, AppError> {
        let session = self.writable(connection_id)?;
        self.audit()?;
        let (plan, _) = alter::assess(session.as_ref(), table, ops).await?;
        if plan.batch.is_empty() {
            return Err(AppError::new(
                ErrorCode::Validation,
                "这些改动在这种数据库上做不了（原因见各处），没有可以执行的语句",
            ));
        }
        // 要改的就是这张表：句子里都没写表名时（只有一条 `DROP INDEX`）也以它为准
        self.schema_job(connection_id, session, &plan.batch, Some(table))
            .await
    }

    // -----------------------------------------------------------------------
    // 对象管理（视图 / 触发器 / 函数 / 存储过程）
    // -----------------------------------------------------------------------

    /// 取新建对象对话框的 SQL 模板（只读——只读连接也允许预览模板）。
    pub async fn object_template(
        &self,
        connection_id: &str,
        kind: ManagedKind,
        table: Option<&str>,
    ) -> Result<ObjectTemplate, AppError> {
        let session = self.opened(connection_id)?;
        let dialect = session.dialect();
        objects::require_managed_kind(dialect, kind.as_object_kind())?;
        let default_schema = session.default_schema().await?;
        let sample_table = match table.filter(|t| !t.trim().is_empty()) {
            Some(t) => Some(t.to_string()),
            None if matches!(kind, ManagedKind::View | ManagedKind::Trigger) => session
                .list_objects()
                .await?
                .into_iter()
                .find(|object| object.kind == ObjectKind::Table)
                .map(|object| object.name),
            None => None,
        };
        objects::template(
            dialect,
            kind,
            default_schema.as_deref(),
            sample_table.as_deref(),
        )
    }

    /// 取编辑对象定义对话框的草稿（当前定义、可编辑 SQL、是否支持原子替换及说明）。只读。
    pub async fn object_edit_draft(
        &self,
        connection_id: &str,
        object: &DbObject,
    ) -> Result<ObjectEditDraft, AppError> {
        let session = self.opened(connection_id)?;
        let dialect = session.dialect();
        objects::require_managed_kind(dialect, object.kind)?;
        let (verified, _) = self
            .resolve_existing_object(session.as_ref(), object)
            .await?;
        let current_ddl = session.object_ddl(&verified).await?;
        objects::edit_draft(dialect, &verified, &current_ddl)
    }

    /// 评估一条"新建对象"语句。只收对应类型的单条 `CREATE` 语句，经安全闸门出提议。
    pub async fn propose_object_create(
        &self,
        connection_id: &str,
        kind: ManagedKind,
        sql_text: &str,
    ) -> Result<Proposal, AppError> {
        let session = self.writable(connection_id)?;
        self.audit()?;
        let analyzed = objects::validate_create(session.dialect(), kind, sql_text)?;
        let thresholds = self.settings.effective(connection_id)?;
        let mut job = self
            .assess(Source::Object, &session, &analyzed, &[], thresholds)
            .await?;
        if let Some(def) = analyzed.definitions.first() {
            job.table = Some(resolve(session.as_ref(), &def.name).await?);
        }
        self.register(connection_id, session, job).await
    }

    /// 评估一次"修改对象定义"：核对打开编辑以来的定义未变、校验目标对象名与替换规则，
    /// 执行前自动留存旧定义快照（SQLite 走同事务内先 DROP 再 CREATE，PG / MySQL 视图走 CREATE OR REPLACE）。
    pub async fn propose_object_replace(
        &self,
        connection_id: &str,
        object: &DbObject,
        sql_text: &str,
        expected_ddl: &str,
    ) -> Result<Proposal, AppError> {
        let session = self.writable(connection_id)?;
        self.audit()?;
        let dialect = session.dialect();
        objects::require_managed_kind(dialect, object.kind)?;
        let (verified, all_objects) = self
            .resolve_existing_object(session.as_ref(), object)
            .await?;
        let current_ddl = session.object_ddl(&verified).await?;
        if current_ddl != expected_ddl {
            return Err(AppError::new(
                ErrorCode::Conflict,
                format!(
                    "对象「{}」的定义在你打开编辑之后已被其他会话修改，请刷新最新定义后再改",
                    verified.display_name()
                ),
            ));
        }
        let default_schema = session.default_schema().await?;
        let plan = objects::validate_replace(
            dialect,
            &verified,
            &current_ddl,
            default_schema.as_deref(),
            sql_text,
        )?;
        // PostgreSQL 函数 / 存储过程按参数类型重载：修改定义不能把参数签名改成另一个重载
        if dialect == Dialect::Postgres
            && matches!(verified.kind, ObjectKind::Function | ObjectKind::Procedure)
        {
            let def = plan.analyzed.definitions.first().ok_or_else(|| {
                AppError::new(ErrorCode::Validation, "无法识别要替换的函数或存储过程")
            })?;
            let resolved = find_object(session.as_ref(), &all_objects, def).await?;
            if resolved.as_ref() != Some(&verified) {
                return Err(AppError::new(
                    ErrorCode::Validation,
                    format!(
                        "修改定义时不能改变参数签名（原对象为「{}」）；如需新增重载，请使用「新建对象」",
                        verified.display_name()
                    ),
                ));
            }
        }
        let built: Vec<(StatementKind, String, Vec<DbValue>)> = plan
            .statements
            .into_iter()
            .map(|statement| (StatementKind::Update, statement, Vec::new()))
            .collect();
        let mut definitions = vec![verified.clone()];
        let mut reasons = plan.reasons;
        // SQLite 替换视图时需要先 DROP VIEW：挂在视图上的 INSTEAD OF 触发器会一并消失，
        // 必须留存它们的定义快照并明确告知用户
        if dialect == Dialect::Sqlite && verified.kind == ObjectKind::View {
            let attached: Vec<DbObject> = all_objects
                .iter()
                .filter(|obj| {
                    obj.kind == ObjectKind::Trigger
                        && obj.table.as_deref() == Some(verified.name.as_str())
                })
                .cloned()
                .collect();
            if !attached.is_empty() {
                let names: Vec<String> = attached.iter().map(|t| t.name.clone()).collect();
                reasons.push(format!(
                    "此视图上挂有 INSTEAD OF 触发器（{}）：SQLite 先 DROP VIEW 时会连带删除它们，已为这些触发器留存定义快照，重建视图后请按快照恢复",
                    names.join("、")
                ));
                definitions.extend(attached);
            }
        }
        let job = Job {
            source: Source::Object,
            level: plan.level,
            kind: "ddl",
            table: Some(verified.name.clone()),
            body: Body::Rows(plan::plain(dialect, &built, "ddl")),
            snapshots: Vec::new(),
            companions: Vec::new(),
            definitions,
            snapshot_reason: SnapshotReason::BeforeChange,
            reasons,
            estimated: 0,
            undo_of: None,
            recycled: Vec::new(),
            blacklisted: plan.blacklisted,
            credentials: plan.has_credentials,
            expect_structure: None,
            expect_definition: Some((verified, current_ddl)),
        };
        self.register(connection_id, session, job).await
    }

    /// 评估一次"删除对象"：以目录里真实存在的对象为准生成 `DROP …` 语句，经分析器自检后评估，
    /// 执行前保留该对象（以及 PostgreSQL `CASCADE` 时连带删除的视图 / 触发器）的定义快照。
    pub async fn propose_object_drop(
        &self,
        connection_id: &str,
        object: &DbObject,
        cascade: bool,
    ) -> Result<Proposal, AppError> {
        let session = self.writable(connection_id)?;
        self.audit()?;
        let dialect = session.dialect();
        objects::require_managed_kind(dialect, object.kind)?;
        let (verified, _) = self
            .resolve_existing_object(session.as_ref(), object)
            .await?;
        let current_ddl = session.object_ddl(&verified).await?;
        let drop_stmt = objects::drop_sql(dialect, &verified, &current_ddl, cascade)?;
        let script = sql::analyze(dialect, &drop_stmt);
        if let Some(reason) = script.refused() {
            return Err(blocked(reason.to_string()));
        }
        let [analyzed] = script.statements.as_slice() else {
            return Err(blocked("无法生成单条删除语句"));
        };
        let thresholds = self.settings.effective(connection_id)?;
        let mut job = self
            .assess(Source::Object, &session, analyzed, &[], thresholds)
            .await?;
        if !job.definitions.contains(&verified) {
            job.definitions.insert(0, verified.clone());
        }
        job.table = Some(verified.name.clone());
        job.expect_definition = Some((verified, current_ddl));
        self.register(connection_id, session, job).await
    }

    /// 从真实目录里查回前端点名的对象，以服务器给出的名字、所属表和签名作准。
    async fn resolve_existing_object(
        &self,
        session: &dyn DbDriver,
        object: &DbObject,
    ) -> Result<(DbObject, Vec<DbObject>), AppError> {
        let all = session.list_objects().await?;
        let matches: Vec<DbObject> = all
            .iter()
            .filter(|candidate| {
                candidate.kind == object.kind
                    && candidate.name == object.name
                    && object
                        .table
                        .as_deref()
                        .is_none_or(|table| candidate.table.as_deref() == Some(table))
                    && object
                        .signature
                        .as_deref()
                        .is_none_or(|sig| candidate.signature.as_deref() == Some(sig))
            })
            .cloned()
            .collect();
        match matches.as_slice() {
            [only] => Ok((only.clone(), all)),
            [] => Err(AppError::new(
                ErrorCode::NotFound,
                format!("找不到对象「{}」", object.display_name()),
            )),
            _ => Err(AppError::new(
                ErrorCode::Validation,
                format!(
                    "找到多个名为「{}」的对象，请指定完整的所属表或参数签名",
                    object.name
                ),
            )),
        }
    }

    /// 迁移脚本的提议（Schema 对比、可视化改表共用）。调用方已经要求过可写连接。
    /// `known` 是调用方知道的目标表（可视化改表的改动就是照它的结构拼的）：句子里一句都没写表名时以它为准，
    /// 这样确认时的结构核对、要输入的表名都有落处；迁移脚本那边不知道，只能从句子里认。
    async fn schema_job(
        &self,
        connection_id: &str,
        session: Arc<dyn DbDriver>,
        statements: &[String],
        known: Option<&str>,
    ) -> Result<Proposal, AppError> {
        if statements.is_empty() {
            return Err(AppError::new(ErrorCode::Validation, "没有可以执行的语句"));
        }
        if statements.iter().any(|text| text.trim().is_empty()) {
            return Err(AppError::new(ErrorCode::Validation, "迁移脚本里有空的一项"));
        }
        let dialect = session.dialect();
        if dialect == Dialect::Mysql && statements.len() > 1 {
            return Err(AppError::new(
                ErrorCode::Validation,
                "MySQL / MariaDB 上每一条结构变更都会自己提交，几条放在一起、中途出错时前面的已经生效，没法整体回滚：\
                 请一条一条地执行",
            ));
        }
        let thresholds = self.settings.effective(connection_id)?;
        let mut merged: Option<Job> = None;
        // 每一条语句指向哪张表：`ALTER TABLE …`、`CREATE INDEX … ON …` 写了表名，解析器记下的表恰好一张才算。
        // `DROP INDEX` 不写表名（SQLite、PostgreSQL 的写法）：认不出它改的是哪张表，另记下索引名
        let mut named: Vec<Option<String>> = Vec::new();
        let mut unnamed: Vec<String> = Vec::new();
        for text in statements {
            let script = sql::analyze(dialect, text);
            if let Some(reason) = script.refused() {
                return Err(blocked(reason.to_string()));
            }
            let [one] = script.statements.as_slice() else {
                return Err(AppError::new(
                    ErrorCode::Validation,
                    "迁移脚本里的每一项只能是单独一条语句",
                ));
            };
            let drops_index = one.verb == "DROP"
                && one
                    .sql
                    .trim_start()
                    .to_ascii_uppercase()
                    .starts_with("DROP INDEX");
            if !(one.verb == "ALTER TABLE" || one.verb == "CREATE INDEX" || drops_index) {
                return Err(blocked(
                    "迁移脚本里只能有修改表结构的语句（ALTER TABLE、建索引、删索引）；别的语句请在 SQL 编辑器里执行",
                ));
            }
            match (one.tables.as_slice(), drops_index) {
                ([only], _) => named.push(Some(only.clone())),
                ([], true) => {
                    named.push(None);
                    unnamed.extend(
                        one.definitions
                            .iter()
                            .filter(|object| object.kind == "index")
                            .map(|object| short_name(&object.name)),
                    );
                }
                _ => named.push(None),
            }
            // 分级、快照目标、要留下定义的对象、表上的伴随对象：每一条都按 SQL 编辑器那套来
            let job = self
                .assess(Source::Schema, &session, one, &[], thresholds)
                .await?;
            merged = Some(match merged {
                None => job,
                Some(mut all) => {
                    all.level = all.level.max(job.level);
                    for (table, name) in job.snapshots {
                        if !all.snapshots.iter().any(|(_, had)| *had == name) {
                            all.snapshots.push((table, name));
                        }
                    }
                    for object in job.definitions {
                        if !all.definitions.contains(&object) {
                            all.definitions.push(object);
                        }
                    }
                    for object in job.companions {
                        if !all.companions.contains(&object) {
                            all.companions.push(object);
                        }
                    }
                    for reason in job.reasons {
                        if !all.reasons.contains(&reason) {
                            all.reasons.push(reason);
                        }
                    }
                    for hit in job.blacklisted {
                        if !all.blacklisted.contains(&hit) {
                            all.blacklisted.push(hit);
                        }
                    }
                    // "预计影响行数"是表的行数，不是逐条累加的
                    all.estimated = all.estimated.max(job.estimated);
                    all.credentials |= job.credentials;
                    all
                }
            });
        }
        let mut job = merged.ok_or_else(|| AppError::internal("迁移脚本里没有语句"))?;
        // 确认时输入哪张表的名字：写了表名的语句全部指向同一张表，它就是这次要改的表。没写表名的（`DROP INDEX`）
        // 得先在内省里确认它们就在这张表上——不然卡片上"要输入的表名"说的就不是全部要动的东西。
        // 认不出单独一张表（各句指向不同的表、一句都没写表名、删的索引不在这张表上）就退回输入库名
        // 写了表名的那些语句（没写的先放一边）全部指向同一张表，才是它；
        // 一句都没写表名、而调用方知道要改的是哪张表的，以它为准（下面的检查照样要过：删的索引得在这张表上）
        let written: Vec<&str> = named.iter().flatten().map(String::as_str).collect();
        let table = written
            .first()
            .copied()
            .filter(|first| written.iter().all(|other| *other == *first))
            .map(str::to_string)
            .or_else(|| known.filter(|_| written.is_empty()).map(str::to_string));
        job.table = match table {
            Some(table) if unnamed.is_empty() => Some(table),
            Some(table) => {
                let indexes = session.table_structure(&table).await?.indexes;
                let all_here = unnamed.iter().all(|dropped| {
                    indexes
                        .iter()
                        .any(|index| short_name(&index.name) == *dropped)
                });
                all_here.then_some(table)
            }
            None => None,
        };
        job.kind = "ddl";
        job.body = Body::Rows(plan::plain(
            dialect,
            &statements
                .iter()
                .map(|sql| (StatementKind::Update, sql.clone(), Vec::new()))
                .collect::<Vec<_>>(),
            "ddl",
        ));
        // 认得出单独一张表的，记下它此刻的结构：确认执行之前要核一遍还是这个样子（见 `run`）
        if let Some(table) = &job.table {
            job.expect_structure = Some((table.clone(), session.table_structure(table).await?));
        }
        self.register(connection_id, session, job).await
    }

    /// 用快照恢复表：清空现在的内容，换成快照里的行。恢复之前会再留一份当前内容的快照。
    ///
    /// 同一次操作留下的几张快照（比如级联外键的父子表）一起恢复、在一个事务里完成：
    /// 只恢复其中一张会被外键挡住——父表删不掉，子表的行也插不回去。
    pub async fn propose_restore(&self, snapshot_id: &str) -> Result<Proposal, AppError> {
        let meta = self.audit()?.snapshot(snapshot_id)?;
        if !self.snapshots.exists(&meta.file) {
            return Err(not_found("这个快照的文件已经不在了，没法恢复"));
        }
        let session = self.writable(&meta.connection_id)?;
        let audit = self.audit()?;
        let mut group = Vec::new();
        let mut reasons = Vec::new();
        // 次序沿用留快照时的次序（子表在前、父表在后）：清空按它，写回倒过来
        let ids = match &meta.change_id {
            Some(change) => audit.detail(change)?.record.snapshot_ids,
            None => vec![snapshot_id.to_string()],
        };
        for id in ids {
            // 这一批里被用户单独删掉的快照跳过；点名的那个前面已经确认还在
            let Ok(meta) = audit.snapshot(&id) else {
                continue;
            };
            if !self.snapshots.exists(&meta.file) {
                continue;
            }
            let header = self.snapshots.header(&meta.file)?;
            if header.is_definition() {
                return Err(AppError::new(
                    ErrorCode::Validation,
                    format!(
                        "「{}」的快照只有定义（{}），没有数据可以恢复。对象没了的话，在快照详情里照着定义重建",
                        short_name(&meta.table_name),
                        header.ddl.lines().next().unwrap_or_default().trim()
                    ),
                ));
            }
            let table = session.image_table(&meta.table_name).await?;
            if header.columns.len() != table.visible()
                || table
                    .info
                    .columns
                    .iter()
                    .zip(&header.columns)
                    .any(|(column, name)| !column.name.eq_ignore_ascii_case(name))
            {
                return Err(structure_changed(
                    &meta.table_name,
                    table.visible(),
                    header.columns.len(),
                ));
            }
            let current_rows = scalar(
                session.as_ref(),
                &format!("SELECT count(*) FROM {}", table.qualified),
                Vec::new(),
            )
            .await?;
            group.push(RestorePart {
                file: meta.file.clone(),
                table,
                current_rows,
            });
            reasons.push(format!(
                "恢复会清空「{}」现在的 {current_rows} 行，换成快照里的 {} 行",
                short_name(&meta.table_name),
                meta.rows
            ));
        }
        reasons.push("恢复之前会再留一份当前内容的快照：恢复错了还能再恢复回去".to_string());
        let job = Job {
            source: Source::Restore,
            level: Level::L2,
            kind: "restore",
            table: Some(meta.table_name.clone()),
            body: Body::Restore(group.clone()),
            snapshots: group
                .iter()
                .map(|part| (part.table.clone(), part.table.name.clone()))
                .collect(),
            companions: Vec::new(),
            definitions: Vec::new(),
            snapshot_reason: SnapshotReason::BeforeRestore,
            reasons,
            estimated: meta.rows,
            undo_of: None,
            recycled: Vec::new(),
            blacklisted: Vec::new(),
            credentials: false,
            expect_structure: None,
            expect_definition: None,
        };
        self.register(&meta.connection_id, session, job).await
    }

    /// 影响评估：这张表能不能逐行留底、会命中多少行、要不要整表快照。等级只升不降。
    pub(super) async fn assess(
        &self,
        source: Source,
        session: &Arc<dyn DbDriver>,
        analyzed: &Analyzed,
        params: &[DbValue],
        thresholds: Thresholds,
    ) -> Result<Job, AppError> {
        let dialect = session.dialect();
        let kind = kind_of(analyzed);
        let mut reasons = analyzed.reasons.clone();
        // 逐行留底只给单表、结构简单、静态评为 L1 的写语句；数据库里的实际情况还能把它升到 L2
        if let (Some(shape), Level::L1) = (&analyzed.shape, analyzed.level) {
            let target = resolve(session.as_ref(), &shape.table).await?;
            let table = session.image_table(&target).await?;
            let estimated = self
                .estimate(session.as_ref(), &table, shape, params)
                .await?;
            let side = self.side_effects(session.as_ref(), &table).await?;
            let touches_key = match shape.kind {
                sql::WriteKind::Update => shape
                    .set_columns
                    .iter()
                    .any(|column| is_key_column(&table, column)),
                _ => true,
            };
            let not_row_level = if !table.locatable() {
                Some("这张表没有主键，也没有可用的行号：只能靠整表快照保护".to_string())
            } else if estimated > row_cap(&thresholds) {
                Some(too_many_rows(estimated, &thresholds))
            } else if side.triggers {
                Some("这张表上有触发器：一次写入可能连带改动别的表，逐行撤销不完整".to_string())
            } else if touches_key && !side.children.is_empty() {
                Some(format!(
                    "有级联外键指向这张表（{}）：删除或改主键会连带改动子表，逐行撤销不完整",
                    side.children.join("、")
                ))
            } else {
                None
            };
            if let Some(reason) = not_row_level {
                reasons.push(reason);
                let mut names = side.children;
                names.push(target.clone());
                return snapshot_job(
                    source,
                    session,
                    analyzed,
                    params,
                    names,
                    Assessed {
                        level: Level::L2,
                        kind,
                        reasons,
                        estimated,
                    },
                    Extras::default(),
                )
                .await;
            }
            let arrangement = match shape.kind {
                sql::WriteKind::Insert => plan::insert_one(dialect, analyzed, &table, params),
                _ => plan::by_predicate(dialect, analyzed, &table, params, estimated),
            };
            return match arrangement {
                Ok(arrangement) => Ok(Job {
                    source,
                    level: Level::L1,
                    kind,
                    table: Some(target.clone()),
                    body: Body::Rows(arrangement),
                    snapshots: Vec::new(),
                    companions: Vec::new(),
                    definitions: Vec::new(),
                    snapshot_reason: SnapshotReason::BeforeChange,
                    reasons,
                    estimated,
                    undo_of: None,
                    recycled: Vec::new(),
                    blacklisted: analyzed.blacklisted.clone(),
                    credentials: analyzed.has_credentials,
                    expect_structure: None,
                    expect_definition: None,
                }),
                Err(_) => {
                    reasons.push("这条语句的写法留不了逐行镜像，只能靠整表快照保护".to_string());
                    snapshot_job(
                        source,
                        session,
                        analyzed,
                        params,
                        vec![target.clone()],
                        Assessed {
                            level: Level::L2,
                            kind,
                            reasons,
                            estimated,
                        },
                        Extras::default(),
                    )
                    .await
                }
            };
        }
        // 其余写语句：整表快照保护；视图、索引、触发器留下定义
        let scope = matches!(analyzed.verb, "DROP DATABASE" | "DROP SCHEMA");
        let names = snapshot_targets(session.as_ref(), analyzed).await?;
        let objects = if scope || !analyzed.definitions.is_empty() || !names.is_empty() {
            session.list_objects().await?
        } else {
            Vec::new()
        };
        let mut extras = Extras::default();
        for definition in &analyzed.definitions {
            if let Some(object) = find_object(session.as_ref(), &objects, definition).await? {
                extras.definitions.push(object);
            }
        }
        // PostgreSQL 的 DROP TABLE / DROP VIEW / DROP FUNCTION … CASCADE 会连带删掉依赖它们的视图和触发器
        if analyzed.cascade && session.dialect() == Dialect::Postgres {
            let mut frontier: Vec<String> = analyzed.tables.clone();
            for object in &extras.definitions {
                if object.kind == ObjectKind::View && !frontier.contains(&object.name) {
                    frontier.push(object.name.clone());
                }
            }
            let initial_relations = frontier.len();
            // DROP FUNCTION … CASCADE：找出调用该函数的触发器和依赖它的视图
            let function_targets: Vec<DbObject> = extras
                .definitions
                .iter()
                .filter(|object| object.kind == ObjectKind::Function)
                .cloned()
                .collect();
            for func in &function_targets {
                let Some((schema, name)) = func.name.split_once('.') else {
                    continue;
                };
                let sig = func.signature.as_deref().unwrap_or("");
                let trig_rows = session
                    .read_raw(
                        "SELECT cn.nspname || '.' || t.tgname, cn.nspname || '.' || c.relname \
                         FROM pg_trigger t \
                         JOIN pg_class c ON c.oid = t.tgrelid \
                         JOIN pg_namespace cn ON cn.oid = c.relnamespace \
                         JOIN pg_proc p ON p.oid = t.tgfoid \
                         JOIN pg_namespace pn ON pn.oid = p.pronamespace \
                         WHERE NOT t.tgisinternal AND pn.nspname = $1 AND p.proname = $2 \
                           AND pg_get_function_identity_arguments(p.oid) = $3 LIMIT 101",
                        &[text(schema), text(name), text(sig)],
                        MAX_CASCADE_TABLES + 1,
                        false,
                    )
                    .await?;
                if trig_rows.rows.len() as u64 > MAX_CASCADE_TABLES {
                    return Err(blocked(format!(
                        "依赖「{}」的触发器超过 {MAX_CASCADE_TABLES} 个：这次删除的连带范围太大，不在闸门能保护的范围内",
                        func.display_name()
                    )));
                }
                for row in &trig_rows.rows {
                    let trig_name = row
                        .first()
                        .and_then(|c| c.value.clone())
                        .unwrap_or_default();
                    let table_name = row.get(1).and_then(|c| c.value.clone());
                    let obj = DbObject {
                        kind: ObjectKind::Trigger,
                        name: trig_name,
                        table: table_name,
                        signature: None,
                    };
                    if !extras.definitions.contains(&obj) {
                        extras.definitions.push(obj);
                    }
                }
                let view_rows = session
                    .read_raw(
                        "SELECT DISTINCT vn.nspname || '.' || v.relname \
                         FROM pg_depend d \
                         JOIN pg_rewrite r ON r.oid = d.objid \
                         JOIN pg_class v ON v.oid = r.ev_class \
                         JOIN pg_namespace vn ON vn.oid = v.relnamespace \
                         JOIN pg_proc p ON p.oid = d.refobjid \
                         JOIN pg_namespace pn ON pn.oid = p.pronamespace \
                         WHERE d.classid = 'pg_rewrite'::regclass AND d.refclassid = 'pg_proc'::regclass \
                           AND v.relkind IN ('v', 'm') \
                           AND pn.nspname = $1 AND p.proname = $2 \
                           AND pg_get_function_identity_arguments(p.oid) = $3 LIMIT 101",
                        &[text(schema), text(name), text(sig)],
                        MAX_CASCADE_TABLES + 1,
                        false,
                    )
                    .await?;
                if view_rows.rows.len() as u64 > MAX_CASCADE_TABLES {
                    return Err(blocked(format!(
                        "依赖「{}」的视图超过 {MAX_CASCADE_TABLES} 个：这次删除的连带范围太大，不在闸门能保护的范围内",
                        func.display_name()
                    )));
                }
                for dependent in texts(&view_rows) {
                    if !frontier.contains(&dependent) {
                        frontier.push(dependent.clone());
                        let obj = DbObject {
                            kind: ObjectKind::View,
                            name: dependent,
                            table: None,
                            signature: None,
                        };
                        if !extras.definitions.contains(&obj) {
                            extras.definitions.push(obj);
                        }
                    }
                }
            }
            let mut seen: Vec<String> = Vec::new();
            while let Some(name) = frontier.pop() {
                if seen.len() as u64 >= MAX_CASCADE_TABLES + initial_relations as u64 {
                    return Err(blocked(format!(
                        "依赖「{name}」的对象超过 {MAX_CASCADE_TABLES} 个：这次删除的连带范围太大，不在闸门能保护的范围内"
                    )));
                }
                seen.push(name.clone());
                let regclass_arg = objects::quote_object_name(Dialect::Postgres, &name);
                let rows = session
                    .read_raw(
                        "SELECT DISTINCT n.nspname || '.' || v.relname FROM pg_depend d \
                         JOIN pg_rewrite r ON r.oid = d.objid \
                         JOIN pg_class v ON v.oid = r.ev_class JOIN pg_namespace n ON n.oid = v.relnamespace \
                         WHERE d.classid = 'pg_rewrite'::regclass AND d.refobjid = to_regclass($1) \
                           AND v.oid <> to_regclass($1) AND v.relkind IN ('v', 'm') LIMIT 101",
                        &[text(regclass_arg)],
                        MAX_CASCADE_TABLES + 1,
                        false,
                    )
                    .await?;
                if rows.rows.len() as u64 > MAX_CASCADE_TABLES {
                    return Err(blocked(format!(
                        "依赖「{name}」的视图超过 {MAX_CASCADE_TABLES} 个：这次删除的连带范围太大，不在闸门能保护的范围内"
                    )));
                }
                for dependent in texts(&rows) {
                    if !seen.contains(&dependent) && !frontier.contains(&dependent) {
                        frontier.push(dependent);
                    }
                }
            }
            for name in seen.iter().skip(initial_relations) {
                let obj = DbObject {
                    kind: ObjectKind::View,
                    name: name.clone(),
                    table: None,
                    signature: None,
                };
                if !extras.definitions.contains(&obj) {
                    extras.definitions.push(obj);
                }
            }
        }
        // 删除视图（含 CASCADE 连带删除的视图）时，挂在视图上的 INSTEAD OF 触发器也会一起消失：一并留存定义快照
        if analyzed.verb == "DROP" {
            let dropped_views: Vec<String> = extras
                .definitions
                .iter()
                .filter(|obj| obj.kind == ObjectKind::View)
                .map(|obj| obj.name.clone())
                .collect();
            if !dropped_views.is_empty() {
                for candidate in &objects {
                    if candidate.kind == ObjectKind::Trigger
                        && candidate
                            .table
                            .as_ref()
                            .is_some_and(|tbl| dropped_views.contains(tbl))
                        && !extras.definitions.contains(candidate)
                    {
                        extras.definitions.push(candidate.clone());
                    }
                }
            }
        }
        if scope {
            let dialect = session.dialect();
            let target_scope = analyzed.tables.first().cloned().unwrap_or_default();
            extras.definitions.extend(
                objects
                    .iter()
                    .filter(|object| {
                        matches!(
                            object.kind,
                            ObjectKind::View | ObjectKind::Function | ObjectKind::Procedure
                        ) && in_drop_scope(dialect, analyzed.verb, &target_scope, &object.name)
                    })
                    .cloned(),
            );
            extras
                .reasons
                .push(scope_coverage(session.as_ref(), analyzed).await?);
        }
        extras.companions = self.companions_of(session.as_ref(), &names).await?;
        let estimated = match names.first() {
            Some(name) => {
                let table = session.image_table(name).await?;
                scalar(
                    session.as_ref(),
                    &format!("SELECT count(*) FROM {}", table.qualified),
                    Vec::new(),
                )
                .await
                .unwrap_or(0)
            }
            None => 0,
        };
        reasons.append(&mut extras.reasons);
        snapshot_job(
            source,
            session,
            analyzed,
            params,
            names,
            Assessed {
                level: analyzed.level,
                kind,
                reasons,
                estimated,
            },
            extras,
        )
        .await
    }

    /// 预计影响的行数：新增固定是一行；按条件的写入事先数一遍。
    async fn estimate(
        &self,
        session: &dyn DbDriver,
        table: &ImageTable,
        shape: &sql::WriteShape,
        params: &[DbValue],
    ) -> Result<u64, AppError> {
        if shape.kind == sql::WriteKind::Insert {
            return Ok(1);
        }
        let predicate = plan::predicate_params(session.dialect(), &shape.predicate, params)?;
        let clause = plan::where_clause(session.dialect(), &shape.predicate, params)?;
        scalar(
            session,
            &format!("SELECT count(*) FROM {} WHERE {}", table.qualified, clause),
            predicate,
        )
        .await
    }

    pub(super) async fn snapshot_list(
        &self,
        session: &dyn DbDriver,
        names: Vec<String>,
    ) -> Result<Vec<(ImageTable, String)>, AppError> {
        let mut out = Vec::new();
        for name in names {
            out.push((session.image_table(&name).await?, name));
        }
        Ok(out)
    }

    /// 挂在这几张表上、建表语句里不包含的对象：SQLite 的索引和触发器、MySQL 的触发器
    /// （PostgreSQL 重建的建表语句里已经带着索引和触发器）。表被删掉时它们跟着没了，定义要一起留下。
    pub(super) async fn companions_of(
        &self,
        session: &dyn DbDriver,
        names: &[String],
    ) -> Result<Vec<DbObject>, AppError> {
        if names.is_empty() || session.dialect() == Dialect::Postgres {
            return Ok(Vec::new());
        }
        let dialect = session.dialect();
        let indexes = dialect == Dialect::Sqlite;
        Ok(session
            .list_objects()
            .await?
            .into_iter()
            .filter(|object| {
                object
                    .table
                    .as_ref()
                    .is_some_and(|table| names.iter().any(|name| same_name(dialect, table, name)))
                    && (object.kind == ObjectKind::Trigger
                        || (indexes && object.kind == ObjectKind::Index))
            })
            .collect())
    }

    /// 一张表的连带效应：有没有级联外键指向它、它上面有没有触发器。两者都会让一次写入
    /// 改到别的表（或别的行），那些改动不在镜像里。
    pub(super) async fn side_effects(
        &self,
        session: &dyn DbDriver,
        table: &ImageTable,
    ) -> Result<SideEffects, AppError> {
        let dialect = session.dialect();
        let mut children: Vec<String>;
        let triggers;
        match dialect {
            Dialect::Sqlite => {
                // 连接打开时外键检查是开着的（见 `SqliteDriver`），闸门又不允许在语句里关掉它：
                // 删改父行会级联改动子表。SQLite 没有反查"谁引用了我"的系统表，只能挨个看每张表的外键
                let rows = session
                    .read_raw(
                        "SELECT DISTINCT m.name FROM sqlite_master m, pragma_foreign_key_list(m.name) f \
                         WHERE m.type = 'table' AND lower(f.\"table\") = lower(?) \
                           AND (upper(f.on_delete) IN ('CASCADE', 'SET NULL', 'SET DEFAULT') \
                             OR upper(f.on_update) IN ('CASCADE', 'SET NULL', 'SET DEFAULT')) LIMIT 101",
                        &[text(table.name.clone())],
                        MAX_CASCADE_TABLES + 1,
                        false,
                    )
                    .await?;
                children = texts(&rows);
                triggers = scalar(
                    session,
                    "SELECT count(*) FROM sqlite_master WHERE type = 'trigger' AND lower(tbl_name) = lower(?)",
                    vec![text(table.name.clone())],
                )
                .await?
                    > 0;
            }
            Dialect::Mysql => {
                let (schema, name) = mysql_schema(session, &table.name).await?;
                let rows = session
                    .read_raw(
                        "SELECT DISTINCT CONCAT(CONSTRAINT_SCHEMA, '.', TABLE_NAME) \
                         FROM information_schema.REFERENTIAL_CONSTRAINTS \
                         WHERE UNIQUE_CONSTRAINT_SCHEMA = ? AND REFERENCED_TABLE_NAME = ? \
                           AND (UPDATE_RULE IN ('CASCADE', 'SET NULL', 'SET DEFAULT') \
                             OR DELETE_RULE IN ('CASCADE', 'SET NULL', 'SET DEFAULT')) \
                         LIMIT 101",
                        &[text(schema.clone()), text(name.clone())],
                        MAX_CASCADE_TABLES + 1,
                        false,
                    )
                    .await?;
                children = texts(&rows);
                triggers = scalar(
                    session,
                    "SELECT count(*) FROM information_schema.TRIGGERS \
                     WHERE EVENT_OBJECT_SCHEMA = ? AND EVENT_OBJECT_TABLE = ?",
                    vec![text(schema), text(name)],
                )
                .await?
                    > 0;
            }
            Dialect::Postgres => {
                let rows = session
                    .read_raw(
                        "SELECT DISTINCT cn.nspname || '.' || c.relname FROM pg_constraint k \
                         JOIN pg_class c ON c.oid = k.conrelid JOIN pg_namespace cn ON cn.oid = c.relnamespace \
                         WHERE k.contype = 'f' AND k.confrelid = to_regclass($1) \
                           AND (k.confdeltype IN ('c', 'n', 'd') OR k.confupdtype IN ('c', 'n', 'd')) \
                         LIMIT 101",
                        &[text(table.qualified.clone())],
                        MAX_CASCADE_TABLES + 1,
                        false,
                    )
                    .await?;
                children = texts(&rows);
                triggers = scalar(
                    session,
                    "SELECT count(*) FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
                     WHERE NOT t.tgisinternal AND c.oid = to_regclass($1)",
                    vec![text(table.qualified.clone())],
                )
                .await?
                    > 0;
            }
            Dialect::Mssql => {
                let (schema, name) = table.name.split_once('.').unwrap_or(("dbo", &table.name));
                let rows = session
                    .read_raw(
                        "SELECT DISTINCT TOP (101) ps.name + '.' + pt.name \
                         FROM sys.foreign_keys fk \
                         INNER JOIN sys.objects pt ON pt.object_id = fk.parent_object_id \
                         INNER JOIN sys.schemas ps ON ps.schema_id = pt.schema_id \
                         INNER JOIN sys.objects rt ON rt.object_id = fk.referenced_object_id \
                         INNER JOIN sys.schemas rs ON rs.schema_id = rt.schema_id \
                         WHERE rs.name = @P1 AND rt.name = @P2 \
                           AND (fk.delete_referential_action IN (1, 2, 3) OR fk.update_referential_action IN (1, 2, 3))",
                        &[text(schema.to_string()), text(name.to_string())],
                        MAX_CASCADE_TABLES + 1,
                        false,
                    )
                    .await?;
                children = texts(&rows);
                triggers = scalar(
                    session,
                    "SELECT count(*) FROM sys.triggers tr \
                     INNER JOIN sys.objects o ON o.object_id = tr.parent_id \
                     INNER JOIN sys.schemas s ON s.schema_id = o.schema_id \
                     WHERE tr.parent_class = 1 AND s.name = @P1 AND o.name = @P2",
                    vec![text(schema.to_string()), text(name.to_string())],
                )
                .await?
                    > 0;
            }
        }
        children.sort();
        children.dedup();
        if children.len() as u64 > MAX_CASCADE_TABLES {
            return Err(blocked(format!(
                "有超过 {MAX_CASCADE_TABLES} 张表通过级联外键指向「{}」：这次写入的连带范围太大，不在闸门能保护的范围内",
                table.name
            )));
        }
        Ok(SideEffects { children, triggers })
    }

    /// 登记一个等待确认的提议。
    pub(super) async fn register(
        &self,
        connection_id: &str,
        session: Arc<dyn DbDriver>,
        job: Job,
    ) -> Result<Proposal, AppError> {
        self.audit()?;
        let database = session.database_name().await?;
        let (confirmation, phrase) = confirmation(
            session.dialect(),
            job.level,
            job.table.as_deref(),
            &database,
        );
        let id = uuid::Uuid::new_v4().to_string();
        let proposal = Proposal {
            id: id.clone(),
            connection_id: connection_id.to_string(),
            source: job.source,
            level: job.level,
            database_name: database.clone(),
            statements: job.statements(),
            reasons: job.reasons.clone(),
            tables: job.tables(),
            target: job.table.clone(),
            estimated_rows: job.estimated,
            protections: protections(&job),
            confirmation,
            confirmation_phrase: phrase.clone(),
            undoable: job.expected_undoable(),
            blacklisted: job.blacklisted.clone(),
            expires_at: now_millis().saturating_add(PROPOSAL_TTL_MILLIS),
        };
        let mut pending = unlocked(&self.pending);
        let now = now_millis();
        pending.retain(|_, waiting| waiting.proposal.expires_at > now);
        pending.insert(
            id,
            Pending {
                proposal: proposal.clone(),
                target: PendingTarget::Sql {
                    session,
                    job: Box::new(job),
                },
                phrase,
            },
        );
        Ok(proposal)
    }

    // -----------------------------------------------------------------------
    // Redis 安全闸门入口（键编辑提议与安全控制台分流）
    // -----------------------------------------------------------------------

    /// 评估一次结构化 Redis 键写操作，只出确认提议，不执行。
    pub async fn propose_redis_mutation(
        &self,
        connection_id: &str,
        mutation: &RedisMutation,
    ) -> Result<Proposal, AppError> {
        let _ = self.audit()?;
        let session = self.writable_redis(connection_id)?;
        let compiled = compile_mutation(mutation)?;
        self.register_redis(
            connection_id,
            session,
            compiled.args,
            compiled.display,
            compiled.spec,
        )
        .await
    }

    /// Redis 控制台统一入口：
    /// - 危险/会话污染/未知命令：直接拦截（fail-closed）；
    /// - L0 只读白名单命令：直接执行并返回结果（只读连接同样可用）；
    /// - L1/L2/L3 写命令：校验非只读与审计库可用，出确认提议，绝不绕过闸门直接执行。
    pub async fn run_redis_console(
        &self,
        connection_id: &str,
        command: &str,
    ) -> Result<RedisConsoleOutcome, AppError> {
        let args = parse_command_line(command)?;
        let session = self.connections.redis_session(connection_id)?;
        match classify_command(&args) {
            CommandClass::Blocked(reason) => Err(blocked(reason)),
            CommandClass::ReadOnly => {
                let result = session.exec_readonly(&args).await?;
                Ok(RedisConsoleOutcome::Read { result })
            }
            CommandClass::Write(spec) => {
                let _ = self.audit()?;
                let writable = self.writable_redis(connection_id)?;
                let display = vec![format_command_display(&args)];
                let proposal = self
                    .register_redis(connection_id, writable, args, display, spec)
                    .await?;
                Ok(RedisConsoleOutcome::Proposed { proposal })
            }
        }
    }

    fn writable_redis(&self, connection_id: &str) -> Result<Arc<RedisDriver>, AppError> {
        let (_, read_only) = self.connection(connection_id)?;
        if read_only {
            return Err(read_only_error());
        }
        let session = self.connections.redis_session(connection_id)?;
        if session.is_read_only() {
            return Err(read_only_error());
        }
        Ok(session)
    }

    async fn register_redis(
        &self,
        connection_id: &str,
        session: Arc<RedisDriver>,
        args: Vec<Vec<u8>>,
        display: Vec<String>,
        spec: WriteSpec,
    ) -> Result<Proposal, AppError> {
        let db_index = session.current_db().await;
        let database = format!("db{db_index}");
        let (confirmation, phrase) =
            match spec.level {
                Level::L0 | Level::L1 => (Confirmation::None, None),
                Level::L2 => {
                    if let Some(explicit) = spec.explicit_phrase.clone() {
                        (Confirmation::DatabaseName, Some(explicit))
                    } else if let Some(key) = spec.target_key.clone().filter(|k| {
                        !k.is_empty() && k.trim() == k && !k.chars().any(char::is_control)
                    }) {
                        (Confirmation::TableName, Some(key))
                    } else {
                        (Confirmation::DatabaseName, Some(database.clone()))
                    }
                }
                Level::L3 => (
                    Confirmation::DatabaseName,
                    Some(spec.explicit_phrase.unwrap_or_else(|| database.clone())),
                ),
            };
        let tables = if !spec.affected_keys.is_empty() {
            spec.affected_keys.clone()
        } else {
            spec.target_key.iter().cloned().collect::<Vec<String>>()
        };
        let protections = vec![
            format!("执行前先写入本地审计历史，并核对当前会话仍位于 {database}"),
            "Redis 写操作无自动事务回滚与一键撤销，请确认命令与目标键后再执行".to_string(),
        ];
        let id = uuid::Uuid::new_v4().to_string();
        let proposal = Proposal {
            id: id.clone(),
            connection_id: connection_id.to_string(),
            source: Source::Redis,
            level: spec.level,
            database_name: database,
            statements: display.clone(),
            reasons: spec.reasons.clone(),
            tables,
            target: spec.target_key.clone(),
            estimated_rows: 1,
            protections,
            confirmation,
            confirmation_phrase: phrase.clone(),
            undoable: false,
            blacklisted: Vec::new(),
            expires_at: now_millis().saturating_add(PROPOSAL_TTL_MILLIS),
        };
        let job = RedisJob {
            db_index,
            args,
            display,
            level: spec.level,
            kind: spec.kind,
            target_key: spec.target_key,
            reasons: spec.reasons,
        };
        let mut pending = unlocked(&self.pending);
        let now = now_millis();
        pending.retain(|_, waiting| waiting.proposal.expires_at > now);
        pending.insert(
            id,
            Pending {
                proposal: proposal.clone(),
                target: PendingTarget::Redis { session, job },
                phrase,
            },
        );
        Ok(proposal)
    }

    // -----------------------------------------------------------------------
    // MongoDB 安全闸门入口（文档写操作、集合管理与聚合管道分流）
    // -----------------------------------------------------------------------

    /// 评估一次结构化 MongoDB 写操作，只出确认提议，不执行。
    pub async fn propose_mongo_mutation(
        &self,
        connection_id: &str,
        mutation: &MongoMutation,
    ) -> Result<Proposal, AppError> {
        let _ = self.audit()?;
        let session = self.writable_mongo(connection_id)?;
        let compiled = compile_mongo_mutation(mutation)?;
        let estimated = match &compiled.op {
            CompiledMongoOp::DeleteMany {
                database,
                collection,
                filter,
            } => {
                session
                    .count_documents(database, collection, filter.clone())
                    .await?
            }
            CompiledMongoOp::DropCollection {
                database,
                collection,
            } => session
                .count_documents(database, collection, bson::Document::new())
                .await
                .unwrap_or(0),
            _ => 1,
        };
        self.register_mongo(connection_id, session, compiled, estimated)
    }

    /// MongoDB 聚合管道统一入口：
    /// - 含 `$where`/`$function`/`$accumulator`、运维敏感阶段或未知阶段：直接拒绝（fail-closed）；
    /// - L0 只读白名单管道：即时执行并返回结果（只读连接同样可用）；
    /// - 末尾含 `$out` / `$merge`：校验非只读与审计库可用，产出 L2 确认提议，绝不直接写入。
    pub async fn run_mongo_aggregate(
        &self,
        connection_id: &str,
        req: &MongoAggregateRequest,
    ) -> Result<MongoAggregateOutcome, AppError> {
        let session = self.connections.mongo_session(connection_id)?;
        match classify_pipeline(&req.database, &req.collection, &req.pipeline_json) {
            PipelineClass::Blocked(reason) => Err(blocked(reason)),
            PipelineClass::ReadOnly(_) => {
                let result = session.aggregate_readonly(req).await?;
                Ok(MongoAggregateOutcome::Read { result })
            }
            PipelineClass::Write(compiled) => {
                let _ = self.audit()?;
                let writable = self.writable_mongo(connection_id)?;
                let estimated = writable
                    .count_documents(&req.database, &req.collection, bson::Document::new())
                    .await
                    .unwrap_or(0);
                let proposal =
                    self.register_mongo(connection_id, writable, *compiled, estimated)?;
                Ok(MongoAggregateOutcome::Proposed {
                    proposal: Box::new(proposal),
                })
            }
        }
    }

    fn writable_mongo(&self, connection_id: &str) -> Result<Arc<MongoDriver>, AppError> {
        let (_, read_only) = self.connection(connection_id)?;
        if read_only {
            return Err(read_only_error());
        }
        let session = self.connections.mongo_session(connection_id)?;
        if session.is_read_only() {
            return Err(read_only_error());
        }
        Ok(session)
    }

    fn register_mongo(
        &self,
        connection_id: &str,
        session: Arc<MongoDriver>,
        compiled: CompiledMongoWrite,
        estimated_rows: u64,
    ) -> Result<Proposal, AppError> {
        let spec = compiled.spec;
        let (confirmation, phrase) = match spec.level {
            Level::L0 | Level::L1 => (Confirmation::None, None),
            Level::L2 => {
                if let Some(explicit) = spec.explicit_phrase.clone() {
                    (Confirmation::DatabaseName, Some(explicit))
                } else if !spec.collection.is_empty()
                    && spec.collection.trim() == spec.collection
                    && !spec.collection.chars().any(char::is_control)
                {
                    (Confirmation::TableName, Some(spec.collection.clone()))
                } else {
                    (Confirmation::DatabaseName, Some(spec.database.clone()))
                }
            }
            Level::L3 => (
                Confirmation::DatabaseName,
                Some(
                    spec.explicit_phrase
                        .unwrap_or_else(|| spec.database.clone()),
                ),
            ),
        };
        let protections = vec![
            format!("执行前先写入本地审计历史（目标 {}）", spec.target),
            "MongoDB 写操作无自动一键撤销与表快照，请核对目标集合与内容后再确认".to_string(),
        ];
        let id = uuid::Uuid::new_v4().to_string();
        let proposal = Proposal {
            id: id.clone(),
            connection_id: connection_id.to_string(),
            source: Source::Mongo,
            level: spec.level,
            database_name: spec.database,
            statements: spec.statements.clone(),
            reasons: spec.reasons.clone(),
            tables: spec.tables,
            target: Some(spec.target.clone()),
            estimated_rows,
            protections,
            confirmation,
            confirmation_phrase: phrase.clone(),
            undoable: false,
            blacklisted: Vec::new(),
            expires_at: now_millis().saturating_add(PROPOSAL_TTL_MILLIS),
        };
        let job = MongoJob {
            op: compiled.op,
            display: spec.statements,
            level: spec.level,
            kind: spec.kind,
            target: spec.target,
            reasons: spec.reasons,
        };
        let mut pending = unlocked(&self.pending);
        let now = now_millis();
        pending.retain(|_, waiting| waiting.proposal.expires_at > now);
        pending.insert(
            id,
            Pending {
                proposal: proposal.clone(),
                target: PendingTarget::Mongo {
                    session,
                    job: Box::new(job),
                },
                phrase,
            },
        );
        Ok(proposal)
    }

    // -----------------------------------------------------------------------
    // 确认与执行
    // -----------------------------------------------------------------------

    /// 用户点了"执行"。提议是一次性的：取走之后不管成败都不再有效。
    pub async fn confirm(
        &self,
        proposal_id: &str,
        acknowledgment: &Acknowledgment,
    ) -> Result<ExecutionReport, AppError> {
        let pending = unlocked(&self.pending)
            .remove(proposal_id)
            .ok_or_else(expired)?;
        if pending.proposal.expires_at < now_millis() {
            return Err(expired());
        }
        let Pending {
            proposal,
            target,
            phrase,
        } = pending;
        let (name, read_only) = self.connection(&proposal.connection_id)?;
        if read_only {
            return Err(read_only_error());
        }
        if let Some(expected) = &phrase {
            let typed = acknowledgment.phrase.as_deref().unwrap_or_default().trim();
            if typed != expected {
                return Err(AppError::new(
                    ErrorCode::Confirmation,
                    format!("需要输入「{expected}」来确认，输入的内容不一致，没有执行任何操作"),
                ));
            }
        }
        match target {
            PendingTarget::Sql { session, job } => {
                // 连接重新建立过：提议里系着的会话已经不是当前会话，之前的评估不能作数
                let current = self
                    .connections
                    .session(&proposal.connection_id)
                    .map_err(|_| expired())?;
                if !Arc::ptr_eq(&current, &session) {
                    return Err(expired());
                }
                self.run(
                    session,
                    &proposal.connection_id,
                    name,
                    *job,
                    Some(proposal.id.as_str()),
                )
                .await
            }
            PendingTarget::Redis { session, job } => {
                let current = self
                    .connections
                    .redis_session(&proposal.connection_id)
                    .map_err(|_| expired())?;
                if !Arc::ptr_eq(&current, &session) {
                    return Err(expired());
                }
                self.run_redis(
                    session,
                    &proposal.connection_id,
                    name,
                    job,
                    Some(proposal.id.as_str()),
                )
                .await
            }
            PendingTarget::Mongo { session, job } => {
                let current = self
                    .connections
                    .mongo_session(&proposal.connection_id)
                    .map_err(|_| expired())?;
                if !Arc::ptr_eq(&current, &session) {
                    return Err(expired());
                }
                self.run_mongo(
                    session,
                    &proposal.connection_id,
                    name,
                    *job,
                    Some(proposal.id.as_str()),
                )
                .await
            }
        }
    }

    async fn run_mongo(
        &self,
        session: Arc<MongoDriver>,
        connection_id: &str,
        connection_name: String,
        job: MongoJob,
        proposal_id: Option<&str>,
    ) -> Result<ExecutionReport, AppError> {
        let audit = self.audit()?;
        let change_id = audit.begin(&ChangeDraft {
            connection_id: connection_id.to_string(),
            connection_name,
            source: Source::Mongo,
            level: job.level,
            kind: job.kind,
            table_name: Some(job.target.clone()),
            statements: job.display.clone(),
            reasons: job.reasons.clone(),
            snapshot_ids: Vec::new(),
            undo_of: None,
        })?;
        if let Some(proposal_id) = proposal_id {
            self.note_executed(proposal_id, &change_id);
        }
        match session.exec_guarded_write(&job.op).await {
            Ok((output, affected)) => {
                let executed = vec![ExecutedStatement {
                    sql: job.display.first().cloned().unwrap_or_default(),
                    affected,
                }];
                audit.finish(
                    &change_id,
                    &Finish::Committed {
                        statements: executed,
                        images: Vec::new(),
                        undoable: false,
                    },
                )?;
                Ok(ExecutionReport {
                    change_id,
                    statements: 1,
                    rows_affected: affected,
                    undoable: false,
                    snapshots: Vec::new(),
                    output: Some(output),
                })
            }
            Err(err) => {
                let finish = if is_unknown(&err) {
                    Finish::Unknown {
                        statements: job
                            .display
                            .iter()
                            .map(|sql| ExecutedStatement {
                                sql: sql.clone(),
                                affected: 0,
                            })
                            .collect(),
                        images: Vec::new(),
                        undoable: false,
                        error: err.message.clone(),
                    }
                } else {
                    Finish::Failed(err.message.clone())
                };
                audit.finish(&change_id, &finish)?;
                Err(err)
            }
        }
    }

    async fn run_redis(
        &self,
        session: Arc<RedisDriver>,
        connection_id: &str,
        connection_name: String,
        job: RedisJob,
        proposal_id: Option<&str>,
    ) -> Result<ExecutionReport, AppError> {
        let audit = self.audit()?;
        // 核对会话逻辑库未发生漂移：切库之后不记审计、不发任何命令
        let actual_db = session.current_db().await;
        if actual_db != job.db_index {
            return Err(AppError::new(
                ErrorCode::Conflict,
                format!(
                    "当前会话已切换到 db{actual_db}，与评估时的 db{} 不一致，什么都没有执行。请重新发起操作",
                    job.db_index
                ),
            ));
        }
        let change_id = audit.begin(&ChangeDraft {
            connection_id: connection_id.to_string(),
            connection_name,
            source: Source::Redis,
            level: job.level,
            kind: job.kind,
            table_name: job.target_key.clone(),
            statements: job.display.clone(),
            reasons: job.reasons.clone(),
            snapshot_ids: Vec::new(),
            undo_of: None,
        })?;
        if let Some(proposal_id) = proposal_id {
            self.note_executed(proposal_id, &change_id);
        }
        match session.exec_guarded_write(job.db_index, &job.args).await {
            Ok((output, affected)) => {
                let executed = vec![ExecutedStatement {
                    sql: job.display.first().cloned().unwrap_or_default(),
                    affected,
                }];
                audit.finish(
                    &change_id,
                    &Finish::Committed {
                        statements: executed,
                        images: Vec::new(),
                        undoable: false,
                    },
                )?;
                Ok(ExecutionReport {
                    change_id,
                    statements: 1,
                    rows_affected: affected,
                    undoable: false,
                    snapshots: Vec::new(),
                    output: Some(output),
                })
            }
            Err(err) => {
                let finish = if is_unknown(&err) {
                    Finish::Unknown {
                        statements: job
                            .display
                            .iter()
                            .map(|sql| ExecutedStatement {
                                sql: sql.clone(),
                                affected: 0,
                            })
                            .collect(),
                        images: Vec::new(),
                        undoable: false,
                        error: err.message.clone(),
                    }
                } else {
                    Finish::Failed(err.message.clone())
                };
                audit.finish(&change_id, &finish)?;
                Err(err)
            }
        }
    }

    /// 放弃一个提议（用户点了"拒绝"或关掉了卡片）。
    pub fn discard(&self, proposal_id: &str) {
        unlocked(&self.pending).remove(proposal_id);
    }

    /// 留快照、登记、执行、记审计。写操作真正落地的唯一一段。
    /// `proposal_id`：这次执行的是哪份提议（撤销、放回回收站不是提议，传 `None`）。
    #[allow(clippy::too_many_arguments)]
    async fn run(
        &self,
        session: Arc<dyn DbDriver>,
        connection_id: &str,
        connection_name: String,
        job: Job,
        proposal_id: Option<&str>,
    ) -> Result<ExecutionReport, AppError> {
        let audit = self.audit()?;
        let thresholds = self.settings.effective(connection_id)?;
        let statements = job.statements();
        let Job {
            source,
            level,
            kind,
            table: target,
            body,
            snapshots,
            companions,
            definitions,
            snapshot_reason,
            reasons,
            estimated: _,
            undo_of,
            recycled,
            blacklisted: _,
            credentials,
            expect_structure,
            expect_definition,
        } = job;
        let job_snapshots = snapshots;
        // 按内省结果拼出来的语句（改表的提议、迁移脚本）：留后路之前先核一遍这张表还是评估时的样子。
        // 别的会话在用户看卡片的时候动过这张表的话，按旧结构拼出来的语句做的可能就是别的事（比如删掉一个
        // 被重新加回来的列、把新带上的默认值弄丢）；何况快照用的也是评估时记下的列清单。放在最前面：
        // 对不上时什么都没留、什么都没记
        if let Some((table, expected)) = &expect_structure {
            if session.table_structure(table).await? != *expected {
                return Err(AppError::new(
                    ErrorCode::Conflict,
                    format!(
                        "表「{}」的结构在评估之后变过（别的会话或别的窗口动过它），按原来的结构拼出来的语句不能执行，\
                         什么都没有执行。请关掉对话框重新打开，按现在的结构再来一次",
                        short_name(table)
                    ),
                ));
            }
        }
        // 对象管理（替换 / 删除视图、触发器、函数、存储过程）：执行前重新内省定义，对不上就不动它
        if let Some((object, expected_ddl)) = &expect_definition {
            let actual = session.object_ddl(object).await.map_err(|err| {
                if err.code == ErrorCode::NotFound {
                    AppError::new(
                        ErrorCode::Conflict,
                        format!(
                            "对象「{}」在评估之后已被删除，什么都没有执行。请刷新对象列表后再试",
                            object.display_name()
                        ),
                    )
                } else {
                    err
                }
            })?;
            if actual != *expected_ddl {
                return Err(AppError::new(
                    ErrorCode::Conflict,
                    format!(
                        "对象「{}」的定义在评估之后变过（别的会话或别的窗口动过它），什么都没有执行。请重新打开查看最新定义后再试",
                        object.display_name()
                    ),
                ));
            }
        }
        // 1. 先留后路：视图、索引、触发器、函数、存储过程的定义和整表快照留不下来就什么都不执行
        let limit_bytes = thresholds.snapshot_limit_mb.saturating_mul(1 << 20);
        let mut snapshot_ids = Vec::new();
        for object in &definitions {
            let (file, bytes) = self
                .snapshots
                .take_definition(session.as_ref(), object)
                .await?;
            let id = uuid::Uuid::new_v4().to_string();
            audit.snapshot_add(&SnapshotMeta {
                id: id.clone(),
                connection_id: connection_id.to_string(),
                table_name: object.display_name(),
                file,
                rows: 0,
                bytes,
                created_at: now_millis(),
                reason: snapshot_reason,
                change_id: None,
                file_exists: true,
            })?;
            snapshot_ids.push(id);
        }
        for (table, name) in &job_snapshots {
            let owned: Vec<DbObject> = companions
                .iter()
                .filter(|object| object.table.as_deref() == Some(name.as_str()))
                .cloned()
                .collect();
            let (file, rows, bytes) = self
                .snapshots
                .take(session.as_ref(), table, name, &owned, limit_bytes)
                .await?;
            let id = uuid::Uuid::new_v4().to_string();
            audit.snapshot_add(&SnapshotMeta {
                id: id.clone(),
                connection_id: connection_id.to_string(),
                table_name: name.clone(),
                file,
                rows,
                bytes,
                created_at: now_millis(),
                reason: snapshot_reason,
                change_id: None,
                file_exists: true,
            })?;
            snapshot_ids.push(id);
        }
        let change_id = audit.begin(&ChangeDraft {
            connection_id: connection_id.to_string(),
            connection_name,
            source,
            level,
            kind,
            table_name: target,
            statements: statements.clone(),
            reasons,
            snapshot_ids: snapshot_ids.clone(),
            undo_of: undo_of.clone(),
        })?;
        // 记录一建出来就记下它属于哪份提议：之后不管成败，这份提议的因果都查得到
        if let Some(proposal_id) = proposal_id {
            self.note_executed(proposal_id, &change_id);
        }
        for id in &snapshot_ids {
            audit.snapshot_attach(id, &change_id)?;
        }
        // 2. 安排事务：快照恢复的行在这里才从文件里逐行读出来
        let arrangement = match body {
            Body::Rows(arrangement) => arrangement,
            Body::Restore(group) => {
                let store = self.snapshots.clone();
                let dialect = session.dialect();
                tokio::task::spawn_blocking(move || -> Result<Arrangement, AppError> {
                    // 清空按留快照的次序（子表在前），写回倒过来（父表在前）
                    let mut plan = plan::restore_begin(dialect, &group);
                    let mut restored = vec![0u64; group.len()];
                    for (index, part) in group.iter().enumerate().rev() {
                        restored[index] = plan::restore_fill(
                            &mut plan,
                            dialect,
                            &part.table,
                            store.rows(&part.file)?,
                        )?;
                    }
                    Ok(plan::restore_finish(plan, &group, &restored))
                })
                .await
                .map_err(|_| AppError::internal("读取快照的任务异常终止"))??
            }
            Body::Load(load) => {
                // "清空后导入"：先重新清点现有的行数，清空时必须恰好删掉这么多
                let current = if load.target.mode == LoadMode::Replace {
                    Some(
                        scalar(
                            session.as_ref(),
                            &format!("SELECT count(*) FROM {}", load.table.qualified),
                            Vec::new(),
                        )
                        .await?,
                    )
                } else {
                    None
                };
                let store = self.staging.clone();
                let dialect = session.dialect();
                tokio::task::spawn_blocking(move || load.arrangement(dialect, &store, current))
                    .await
                    .map_err(|_| AppError::internal("读取暂存数据的任务异常终止"))??
            }
        };
        let arrangement = Arc::new(arrangement);
        // 3. 屏障：镜像落盘之后才轮到写语句；落不了盘，事务里一条写语句都不会发出
        let saved = Arc::new(Mutex::new(Vec::new()));
        let hook: GuardHook = {
            let (audit, saved, arrangement, change_id) = (
                Arc::clone(audit),
                Arc::clone(&saved),
                Arc::clone(&arrangement),
                change_id.clone(),
            );
            Arc::new(move |captured| {
                let images = arrangement.images_of(captured);
                audit.save_images(&change_id, &images)?;
                *unlocked(&saved) = images;
                Ok(())
            })
        };
        let plan = Arc::new(arrangement.plan.clone());
        // 4. 执行并记下结果
        match session.guarded_write(plan, hook).await {
            Ok(captured) => {
                let images = arrangement.images_of(&captured);
                let executed = executed(&arrangement.display, &captured.affected);
                // 靠整表快照保护的操作不提供逐行撤销：触发器 / 级联的连带改动不在镜像里，撤销会只撤一半
                let undoable = job_snapshots.is_empty() && Arrangement::undoable(&images);
                audit.finish(
                    &change_id,
                    &Finish::Committed {
                        statements: executed.clone(),
                        images,
                        undoable,
                    },
                )?;
                self.settled(undo_of.as_deref(), &recycled, &change_id)?;
                Ok(ExecutionReport {
                    change_id,
                    statements: executed.len(),
                    rows_affected: captured.total_affected(),
                    undoable,
                    snapshots: snapshot_ids,
                    output: None,
                })
            }
            Err(err) => {
                let images = unlocked(&saved).clone();
                let undoable = Arrangement::undoable(&images);
                // 语句里带着凭据时，数据库的报错可能把口令带出来（比如语法错误会回显出错位置附近的原文）：
                // 原文只告诉用户，不进审计
                let error = if credentials {
                    "执行失败（语句里带着凭据，数据库的报错原文不存档）".to_string()
                } else {
                    err.message.clone()
                };
                let finish = if is_unknown(&err) {
                    Finish::Unknown {
                        statements: Vec::new(),
                        images,
                        undoable,
                        error,
                    }
                } else {
                    Finish::Failed(error)
                };
                audit.finish(&change_id, &finish)?;
                Err(err)
            }
        }
    }

    /// 提交之后的收尾：被撤销的那条标记为已撤销，放回的行从回收站里销掉。
    fn settled(
        &self,
        undo_of: Option<&str>,
        recycled: &[String],
        change_id: &str,
    ) -> Result<(), AppError> {
        let audit = self.audit()?;
        if let Some(original) = undo_of {
            audit.mark_undone(original, change_id)?;
            audit.recycle_restored_for_change(original, change_id)?;
        }
        if !recycled.is_empty() {
            audit.recycle_restored(recycled, change_id)?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 撤销
    // -----------------------------------------------------------------------

    /// 撤销一次写操作。撤销本身也是一次写操作：同样留底、记进历史，所以撤销也能再被撤销。
    pub async fn undo(&self, change_id: &str) -> Result<ExecutionReport, AppError> {
        let detail = self.audit()?.detail(change_id)?;
        let record = &detail.record;
        if !record.undoable || !matches!(record.status, Status::Committed | Status::Unknown) {
            return Err(not_undoable(record));
        }
        let session = self.writable(&record.connection_id)?;
        let tables = self
            .snapshot_list(
                session.as_ref(),
                detail.images.iter().map(|set| set.table.clone()).collect(),
            )
            .await?;
        let arrangement = plan::undo(
            session.dialect(),
            &detail.images,
            &tables
                .iter()
                .map(|(table, _)| table.clone())
                .collect::<Vec<_>>(),
        )?;
        let job = Job {
            source: Source::Undo,
            level: Level::L1,
            kind: arrangement.kind,
            table: record.table_name.clone(),
            body: Body::Rows(arrangement),
            snapshots: Vec::new(),
            companions: Vec::new(),
            definitions: Vec::new(),
            snapshot_reason: SnapshotReason::BeforeChange,
            reasons: vec![format!(
                "撤销{}的{}（{} 行）：每一行先与留底比对，被别处改过就一行都不动",
                record.source.label(),
                record.kind_label(),
                record.rows
            )],
            estimated: record.rows,
            undo_of: Some(record.id.clone()),
            recycled: Vec::new(),
            blacklisted: Vec::new(),
            credentials: false,
            expect_structure: None,
            expect_definition: None,
        };
        let (name, _) = self.connection(&record.connection_id)?;
        self.run(session, &record.connection_id, name, job, None)
            .await
    }

    /// 这条连接上最近一次可以撤销、还没有撤销的写操作（⇧⌘Z 用）。
    pub fn last_undoable(&self, connection_id: &str) -> Result<Option<ChangeRecord>, AppError> {
        self.audit()?.last_undoable(connection_id)
    }

    /// 一次写操作的反向脚本：按留底生成的 SQL 文本，可以拿去别的工具里核对或执行。
    pub async fn reverse_script(&self, change_id: &str) -> Result<String, AppError> {
        let detail = self.audit()?.detail(change_id)?;
        let record = &detail.record;
        if !record.undoable || record.status == Status::Undone {
            return Err(not_undoable(record));
        }
        let session = self.connections.session(&record.connection_id)?;
        let tables = self
            .snapshot_list(
                session.as_ref(),
                detail.images.iter().map(|set| set.table.clone()).collect(),
            )
            .await?;
        let arrangement = plan::undo(
            session.dialect(),
            &detail.images,
            &tables
                .iter()
                .map(|(table, _)| table.clone())
                .collect::<Vec<_>>(),
        )?;
        Ok(arrangement
            .display
            .iter()
            .map(|sql| format!("{sql};"))
            .collect::<Vec<_>>()
            .join("\n"))
    }

    // -----------------------------------------------------------------------
    // 回收站
    // -----------------------------------------------------------------------

    /// 这条连接的回收站：还没有放回去的行，最近删除的在前。
    pub fn recycle(&self, connection_id: &str) -> Result<Vec<RecycleEntry>, AppError> {
        self.audit()?.recycle(connection_id)
    }

    /// 把回收站里的一行放回原表。
    pub async fn recycle_restore(&self, entry_id: &str) -> Result<ExecutionReport, AppError> {
        let entry = self.audit()?.recycle_entry(entry_id)?;
        if entry.restored_at.is_some() {
            return Err(AppError::new(ErrorCode::Validation, "这一行已经放回原表了"));
        }
        let session = self.writable(&entry.connection_id)?;
        let table = session.image_table(&entry.table_name).await?;
        if entry.columns.len() != table.visible()
            || table
                .info
                .columns
                .iter()
                .zip(&entry.columns)
                .any(|(column, name)| !column.name.eq_ignore_ascii_case(name))
        {
            return Err(structure_changed(
                &entry.table_name,
                table.visible(),
                entry.columns.len(),
            ));
        }
        let arrangement = plan::recycle_restore(session.dialect(), &table, &entry.row)?;
        let job = Job {
            source: Source::Restore,
            level: Level::L1,
            kind: "insert",
            table: Some(entry.table_name.clone()),
            body: Body::Rows(arrangement),
            snapshots: Vec::new(),
            companions: Vec::new(),
            definitions: Vec::new(),
            snapshot_reason: SnapshotReason::BeforeChange,
            reasons: vec!["从回收站放回原表".to_string()],
            estimated: 1,
            undo_of: None,
            recycled: vec![entry.id.clone()],
            blacklisted: Vec::new(),
            credentials: false,
            expect_structure: None,
            expect_definition: None,
        };
        let (name, _) = self.connection(&entry.connection_id)?;
        self.run(session, &entry.connection_id, name, job, None)
            .await
    }

    // -----------------------------------------------------------------------
    // 快照
    // -----------------------------------------------------------------------

    /// 这条连接的快照，最近留的在前。
    pub fn snapshots(&self, connection_id: &str) -> Result<Vec<SnapshotMeta>, AppError> {
        let mut snapshots = self.audit()?.snapshots(connection_id)?;
        for snapshot in &mut snapshots {
            snapshot.file_exists = self.snapshots.exists(&snapshot.file);
        }
        Ok(snapshots)
    }

    /// 快照的说明：表名、列、建表语句。表被删掉之后靠它重建。
    pub fn snapshot_header(&self, snapshot_id: &str) -> Result<SnapshotHeader, AppError> {
        let meta = self.audit()?.snapshot(snapshot_id)?;
        self.snapshots.header(&meta.file)
    }

    /// 删掉一个快照（登记和文件一起删）。靠它才能恢复的那些操作，之后就恢复不了了。
    pub fn delete_snapshot(&self, snapshot_id: &str) -> Result<(), AppError> {
        let meta = self.audit()?.snapshot_remove(snapshot_id)?;
        self.snapshots.remove(&meta.file)
    }

    // -----------------------------------------------------------------------
    // 历史与清理
    // -----------------------------------------------------------------------

    /// 变更历史，新的在前。不传 `connection_id` 时列出所有连接的。
    pub fn history(
        &self,
        connection_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ChangeRecord>, AppError> {
        self.audit()?.history(connection_id, limit.min(1000))
    }

    pub fn change_detail(&self, change_id: &str) -> Result<ChangeDetail, AppError> {
        self.audit()?.detail(change_id)
    }

    pub fn usage(&self) -> Result<StorageUsage, AppError> {
        let (audit_bytes, changes, snapshots) = self.audit()?.usage()?;
        Ok(StorageUsage {
            audit_bytes,
            snapshot_bytes: self.snapshots.total_bytes(),
            changes,
            snapshots,
        })
    }

    /// 按保留期清理历史与快照，总量超过上限时从最老的快照删起。
    pub fn prune(&self) -> Result<StorageReport, AppError> {
        let audit = self.audit()?;
        let thresholds = self.settings.thresholds()?;
        let limit_bytes = thresholds.storage_limit_mb.saturating_mul(1 << 20);
        let report = audit.prune(
            thresholds.retention_days,
            self.snapshots.total_bytes(),
            limit_bytes,
        )?;
        for file in &report.removed_snapshot_files {
            self.snapshots.remove(file)?;
        }
        let mut removed_snapshots = report.removed_snapshot_files.len() as u64;
        // 写了一半就崩溃留下的、或者登记已经没了的文件：放够久之后一并清掉
        for (file, _) in self.snapshots.entries() {
            if report.removed_snapshot_files.contains(&file)
                || audit.snapshot_file_registered(&file)?
                || self.snapshots.age_millis(&file) < ORPHAN_AGE_MILLIS
            {
                continue;
            }
            self.snapshots.remove(&file)?;
            removed_snapshots += 1;
        }
        // 批量写入的暂存文件：提议还等着确认时应用崩溃或被强退，文件就没人来删了。放够久的一并清掉
        self.staging.prune(ORPHAN_AGE_MILLIS)?;
        audit.compact()?;
        Ok(StorageReport {
            removed_snapshots,
            removed_changes: report.removed_changes,
            still_over_limit: report.still_over_limit,
        })
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
