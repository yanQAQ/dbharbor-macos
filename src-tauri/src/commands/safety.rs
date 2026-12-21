//! 安全闸门相关的 command：只做转发，逻辑都在 `safety` 服务层与 `vault::SettingsService`。
//!
//! 这是前端唯一能触发写入的地方。注意没有一个命令直接执行 SQL 文本去改数据：
//! 要么先拿到提议、由用户确认后执行（`propose_*` → `confirm`），要么是撤销 / 恢复这类
//! 后端自己生成语句的操作。

use serde::Serialize;
use tauri::State;

use crate::{
    drivers::{DbCell, DbValue, TableChangeset},
    error::{AppError, ErrorCode},
    safety::audit::{
        AiEvent, ChangeDetail, ChangeRecord, RecycleEntry, SnapshotMeta, Source, StorageUsage,
    },
    safety::service::{Acknowledgment, ExecutionReport, Proposal, SqlOutcome, StorageReport},
    safety::snapshot::SnapshotHeader,
    state::AppState,
    vault::{Thresholds, ThresholdsOverride},
};

// ---------------------------------------------------------------------------
// 安全阈值
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn safety_get_thresholds(state: State<'_, AppState>) -> Result<Thresholds, AppError> {
    state.settings().thresholds()
}

#[tauri::command]
pub fn safety_save_thresholds(
    state: State<'_, AppState>,
    thresholds: Thresholds,
) -> Result<(), AppError> {
    state.settings().save_thresholds(thresholds)
}

/// 某个连接的阈值：全局的一份，加上它自己的覆盖（表单据此显示"沿用全局"还是"单独设置"）。 */
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionThresholds {
    pub thresholds: Thresholds,
    pub over: ThresholdsOverride,
}

#[tauri::command]
pub fn safety_get_connection_thresholds(
    state: State<'_, AppState>,
    id: String,
) -> Result<ConnectionThresholds, AppError> {
    let exists = state
        .connections()
        .list()?
        .iter()
        .any(|connection| connection.id == id);
    if !exists {
        return Err(AppError::new(
            ErrorCode::NotFound,
            format!("找不到连接「{id}」"),
        ));
    }
    Ok(ConnectionThresholds {
        thresholds: state.settings().thresholds()?,
        over: state.settings().override_for(&id)?,
    })
}

/// `over` 为 `null` 或每一项都缺省表示"沿用全局"。
#[tauri::command]
pub fn safety_save_connection_thresholds(
    state: State<'_, AppState>,
    id: String,
    over: Option<ThresholdsOverride>,
) -> Result<(), AppError> {
    let exists = state
        .connections()
        .list()?
        .iter()
        .any(|connection| connection.id == id);
    if !exists {
        return Err(AppError::new(
            ErrorCode::NotFound,
            format!("找不到连接「{id}」"),
        ));
    }
    state
        .settings()
        .save_override(&id, over.unwrap_or_default())
}

// ---------------------------------------------------------------------------
// 写入：提议 → 确认
// ---------------------------------------------------------------------------

/// 网格编辑：把结构化的修改评估成一份提议。
#[tauri::command]
pub async fn safety_propose_grid(
    state: State<'_, AppState>,
    connection_id: String,
    changes: TableChangeset,
) -> Result<Proposal, AppError> {
    state.safety().propose_grid(&connection_id, &changes).await
}

/// Schema 对比生成的迁移脚本：评估成一份提议（卡片上的语句就是这几条），不执行。
#[tauri::command]
pub async fn safety_propose_schema(
    state: State<'_, AppState>,
    connection_id: String,
    statements: Vec<String>,
) -> Result<Proposal, AppError> {
    state
        .safety()
        .propose_schema(&connection_id, &statements)
        .await
}

/// 执行一段 SQL。只读的语句直接返回结果；要写的返回一份提议，等用户确认。
///
/// `source` 只能是 `editor`（SQL 编辑器里由人执行）或 `ai`（AI 助手）：其余来源（撤销、恢复、结构对比）
/// 的语句由后端自己生成，走各自的 `propose_*`。
#[tauri::command]
pub async fn safety_run_sql(
    state: State<'_, AppState>,
    connection_id: String,
    source: Source,
    sql: String,
    params: Vec<DbCell>,
    job_id: Option<String>,
) -> Result<SqlOutcome, AppError> {
    if !matches!(source, Source::Editor | Source::Ai) {
        return Err(AppError::new(
            ErrorCode::Validation,
            "SQL 只能由 SQL 编辑器或 AI 助手发起",
        ));
    }
    let params = params
        .iter()
        .map(DbCell::to_value)
        .collect::<Result<Vec<DbValue>, _>>()?;
    let work = state
        .safety()
        .propose_sql(&connection_id, source, &sql, &params);
    // 只为已识别的编辑器读操作开放中断。提议、确认和写事务不进入任务作用域。
    if job_id.is_some() && source == Source::Editor {
        let dialect = state.connections().session(&connection_id)?.dialect();
        if crate::sql::analyze(dialect, &sql).is_read_only() {
            return state.jobs().run(job_id, work).await;
        }
    }
    work.await
}

/// 用快照恢复一张表：评估成一份提议（恢复前会再留一份当前内容的快照）。
#[tauri::command]
pub async fn safety_propose_restore(
    state: State<'_, AppState>,
    snapshot_id: String,
) -> Result<Proposal, AppError> {
    state.safety().propose_restore(&snapshot_id).await
}

/// 用户确认了一个提议：执行它。提议是一次性的，确认失败（包括输错确认短语）后需要重新发起。
#[tauri::command]
pub async fn safety_confirm(
    state: State<'_, AppState>,
    proposal_id: String,
    ack: Option<Acknowledgment>,
) -> Result<ExecutionReport, AppError> {
    state
        .safety()
        .confirm(&proposal_id, &ack.unwrap_or_default())
        .await
}

/// 放弃一个提议。
#[tauri::command]
pub fn safety_discard(state: State<'_, AppState>, proposal_id: String) {
    state.safety().discard(&proposal_id);
}

/// 撤销一次写操作（⇧⌘Z）。撤销本身也记进历史，也能再被撤销。
#[tauri::command]
pub async fn safety_undo(
    state: State<'_, AppState>,
    change_id: String,
) -> Result<ExecutionReport, AppError> {
    state.safety().undo(&change_id).await
}

/// 这条连接上最近一次可以撤销的写操作。
#[tauri::command(async)]
pub fn safety_last_undoable(
    state: State<'_, AppState>,
    connection_id: String,
) -> Result<Option<ChangeRecord>, AppError> {
    state.safety().last_undoable(&connection_id)
}

/// 一次写操作的反向脚本。
#[tauri::command]
pub async fn safety_reverse_script(
    state: State<'_, AppState>,
    change_id: String,
) -> Result<String, AppError> {
    state.safety().reverse_script(&change_id).await
}

// ---------------------------------------------------------------------------
// 回收站
// ---------------------------------------------------------------------------

#[tauri::command(async)]
pub fn safety_recycle(
    state: State<'_, AppState>,
    connection_id: String,
) -> Result<Vec<RecycleEntry>, AppError> {
    state.safety().recycle(&connection_id)
}

/// 把回收站里的一行放回原表。
#[tauri::command]
pub async fn safety_recycle_restore(
    state: State<'_, AppState>,
    entry_id: String,
) -> Result<ExecutionReport, AppError> {
    state.safety().recycle_restore(&entry_id).await
}

// ---------------------------------------------------------------------------
// 快照
// ---------------------------------------------------------------------------

#[tauri::command(async)]
pub fn safety_snapshots(
    state: State<'_, AppState>,
    connection_id: String,
) -> Result<Vec<SnapshotMeta>, AppError> {
    state.safety().snapshots(&connection_id)
}

#[tauri::command(async)]
pub fn safety_snapshot_header(
    state: State<'_, AppState>,
    snapshot_id: String,
) -> Result<SnapshotHeader, AppError> {
    state.safety().snapshot_header(&snapshot_id)
}

/// 删掉一个快照（登记和文件一起删）。
#[tauri::command(async)]
pub fn safety_delete_snapshot(
    state: State<'_, AppState>,
    snapshot_id: String,
) -> Result<(), AppError> {
    state.safety().delete_snapshot(&snapshot_id)
}

// ---------------------------------------------------------------------------
// 变更历史与本地存储
// ---------------------------------------------------------------------------

/// 变更历史，新的在前。`connection_id` 为空时列出所有连接的。
#[tauri::command(async)]
pub fn safety_history(
    state: State<'_, AppState>,
    connection_id: Option<String>,
    limit: Option<usize>,
) -> Result<Vec<ChangeRecord>, AppError> {
    state
        .safety()
        .history(connection_id.as_deref(), limit.unwrap_or(200))
}

/// AI 助手在某条连接上做过的事，新的在前；`connectionId` 为空时列出所有连接的。
/// 里面只有"做了什么"，没有查出来的数据。
#[tauri::command(async)]
pub fn safety_ai_events(
    state: State<'_, AppState>,
    connection_id: Option<String>,
    limit: Option<usize>,
) -> Result<Vec<AiEvent>, AppError> {
    state
        .safety()
        .ai_events(connection_id.as_deref(), limit.unwrap_or(200))
}

#[tauri::command(async)]
pub fn safety_change_detail(
    state: State<'_, AppState>,
    change_id: String,
) -> Result<ChangeDetail, AppError> {
    state.safety().change_detail(&change_id)
}

#[tauri::command(async)]
pub fn safety_usage(state: State<'_, AppState>) -> Result<StorageUsage, AppError> {
    state.safety().usage()
}

/// 按保留期清理历史与快照（启动时也会自动做一次）。
#[tauri::command(async)]
pub fn safety_prune(state: State<'_, AppState>) -> Result<StorageReport, AppError> {
    state.safety().prune()
}
