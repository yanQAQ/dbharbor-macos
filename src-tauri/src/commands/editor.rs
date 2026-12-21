//! SQL 编辑器的 command：拆分语句与补全用的结构（都只读）、查询历史与草稿、收藏与片段、导出结果。
//!
//! 编辑器普通执行语句只走 `commands::safety::safety_run_sql`，
//! 写语句在那里只拿到提议，确认之后才执行。`editor.db` 打不开时这些命令如实报错，编辑器照常可用。
//! 普通结果导出使用前端已有数据。全量 CSV 独立复核只读语句，再用只读连接执行。

use std::path::PathBuf;

use tauri::State;

use crate::{
    drivers::{Dialect, RawRows, SchemaEntry},
    editor::{
        export_raw_rows_to_file, export_table_streaming, Draft, ExportReport, ExportRequest,
        Favorite, FavoriteInput, HistoryDraft, HistoryEntry, Snippet, SnippetInput,
        TableExportRequest,
    },
    error::{AppError, ErrorCode},
    sql::{self, Part},
    state::AppState,
    vault::ConnectionTarget,
};

/// 把一段 SQL 按语句拆开，每句带上它在原文里的位置和单独分析的结论。只解析、不执行。
///
/// 连接打开着时按会话的方言；没打开时按保存的配置判断，编辑器在连接之前就能标出写语句。
#[tauri::command(async)]
pub fn editor_split(
    state: State<'_, AppState>,
    connection_id: String,
    sql: String,
) -> Result<Vec<Part>, AppError> {
    let dialect = dialect_of(&state, &connection_id)?;
    sql::split(dialect, &sql)
}

/// 连接打开着时按会话的方言；没打开时按保存的配置判断。非 SQL 数据源明确拒绝。
fn dialect_of(state: &AppState, connection_id: &str) -> Result<Dialect, AppError> {
    let connections = state.connections();
    if let Ok(session) = connections.session(connection_id) {
        return Ok(session.dialect());
    }
    let config = connections
        .list()?
        .into_iter()
        .find(|connection| connection.id == connection_id)
        .ok_or_else(|| {
            AppError::new(
                ErrorCode::NotFound,
                format!("找不到连接「{connection_id}」"),
            )
        })?;
    config.sql_dialect().ok_or_else(|| {
        AppError::new(
            ErrorCode::Validation,
            format!(
                "连接「{}」是 {} 数据源，不支持 SQL 编辑器",
                config.name,
                config.kind_label()
            ),
        )
    })
}

/// 把一条已经取回的结果写成 CSV / JSON / NDJSON / SQL / XLSX 文件。**不执行任何语句**：
/// 只处理前端交来的结果，既不连数据库，也不重新查询。
#[tauri::command(async)]
pub fn editor_export(
    state: State<'_, AppState>,
    request: ExportRequest,
    rows: RawRows,
) -> Result<ExportReport, AppError> {
    let (dialect, source_sqlite) = match &request.connection_id {
        Some(id) => {
            let dialect = dialect_of(&state, id)?;
            let src = state
                .connections()
                .config_of(id)
                .ok()
                .and_then(|cfg| match cfg.target {
                    ConnectionTarget::Sqlite { path } => Some(PathBuf::from(path)),
                    _ => None,
                });
            (dialect, src)
        }
        None => (Dialect::Sqlite, None),
    };
    export_raw_rows_to_file(&request, &rows, dialect, source_sqlite.as_deref())
}

/// 整表 / 视图只读流式导出（CSV / JSON / NDJSON / SQL / XLSX），只读与可写连接均可执行。
#[tauri::command]
pub async fn table_export(
    state: State<'_, AppState>,
    request: TableExportRequest,
    job_id: Option<String>,
) -> Result<ExportReport, AppError> {
    state
        .jobs()
        .run(job_id, export_table_streaming(state.connections(), request))
        .await
}

/// 全部表与视图的列名，SQL 编辑器按它补全。只读；与对象树里列出来的是同一批表和视图。
#[tauri::command]
pub async fn editor_schema(
    state: State<'_, AppState>,
    connection_id: String,
) -> Result<Vec<SchemaEntry>, AppError> {
    state
        .connections()
        .session(&connection_id)?
        .completion_schema()
        .await
}

/// 不带库名 / 模式名的表名默认在哪个库 / 模式里，补全按它找表。只读；问的是数据库自己
/// （MySQL 的 `DATABASE()`、PostgreSQL 的 `current_schema()`），不靠"哪个模式下表最多"去猜。
#[tauri::command]
pub async fn editor_default_schema(
    state: State<'_, AppState>,
    connection_id: String,
) -> Result<Option<String>, AppError> {
    state
        .connections()
        .session(&connection_id)?
        .default_schema()
        .await
}

// ---------------------------------------------------------------------------
// 查询历史
// ---------------------------------------------------------------------------

/// 记一次执行。重复执行的同一句各记一条。
#[tauri::command(async)]
pub fn editor_history_add(
    state: State<'_, AppState>,
    entry: HistoryDraft,
) -> Result<HistoryEntry, AppError> {
    state.editor()?.add_history(&entry)
}

/// 查询历史，新的在前。`connectionId` 为空时列出所有连接的；`search` 是不区分大小写的子串。
#[tauri::command(async)]
pub fn editor_history(
    state: State<'_, AppState>,
    connection_id: Option<String>,
    search: Option<String>,
    limit: Option<usize>,
) -> Result<Vec<HistoryEntry>, AppError> {
    state.editor()?.history(
        connection_id.as_deref(),
        search.as_deref(),
        limit.unwrap_or(200),
    )
}

/// 清空查询历史（不传 `connectionId` 时清全部），返回删掉的条数。
#[tauri::command(async)]
pub fn editor_history_clear(
    state: State<'_, AppState>,
    connection_id: Option<String>,
) -> Result<u64, AppError> {
    state.editor()?.clear_history(connection_id.as_deref())
}

// ---------------------------------------------------------------------------
// 草稿（打开着的标签）
// ---------------------------------------------------------------------------

#[tauri::command(async)]
pub fn editor_drafts(state: State<'_, AppState>) -> Result<Vec<Draft>, AppError> {
    state.editor()?.drafts()
}

/// 用这份标签清单替换掉存的草稿（自动保存）。关掉的标签随之删掉。
#[tauri::command(async)]
pub fn editor_save_drafts(state: State<'_, AppState>, drafts: Vec<Draft>) -> Result<(), AppError> {
    state.editor()?.save_drafts(&drafts)
}

// ---------------------------------------------------------------------------
// 收藏与片段
// ---------------------------------------------------------------------------

#[tauri::command(async)]
pub fn editor_favorites(state: State<'_, AppState>) -> Result<Vec<Favorite>, AppError> {
    state.editor()?.favorites()
}

/// 新建或更新一个收藏：`id` 为空时新建。
#[tauri::command(async)]
pub fn editor_save_favorite(
    state: State<'_, AppState>,
    favorite: FavoriteInput,
) -> Result<Favorite, AppError> {
    state.editor()?.save_favorite(&favorite)
}

#[tauri::command(async)]
pub fn editor_delete_favorite(state: State<'_, AppState>, id: String) -> Result<(), AppError> {
    state.editor()?.delete_favorite(&id)
}

#[tauri::command(async)]
pub fn editor_snippets(state: State<'_, AppState>) -> Result<Vec<Snippet>, AppError> {
    state.editor()?.snippets()
}

/// 新建或更新一个片段：`id` 为空时新建。
#[tauri::command(async)]
pub fn editor_save_snippet(
    state: State<'_, AppState>,
    snippet: SnippetInput,
) -> Result<Snippet, AppError> {
    state.editor()?.save_snippet(&snippet)
}

#[tauri::command(async)]
pub fn editor_delete_snippet(state: State<'_, AppState>, id: String) -> Result<(), AppError> {
    state.editor()?.delete_snippet(&id)
}

#[tauri::command]
pub async fn bulk_export(
    state: State<'_, AppState>,
    job_id: String,
    request: crate::editor::export::bulk::BulkRequest,
) -> Result<crate::editor::export::bulk::BulkReport, AppError> {
    state
        .jobs()
        .run(
            Some(job_id),
            crate::editor::export::bulk::run(state.connections(), request),
        )
        .await
}

/// 两个数据库分别审查和执行只读 SQL，预览只返回少量关联结果。
#[tauri::command]
pub async fn join_preview(
    state: State<'_, AppState>,
    job_id: String,
    connection_id: String,
    plan: crate::editor::export::bulk::join::JoinPlan,
) -> Result<RawRows, AppError> {
    state
        .jobs()
        .run(
            Some(job_id),
            crate::editor::export::bulk::join::preview(state.connections(), &connection_id, plan),
        )
        .await
}
