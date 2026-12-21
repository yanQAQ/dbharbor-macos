//! 在已打开的连接上读写数据的 command：只做转发。
//!
//! 这里没有任何一个命令写数据：网格编辑与 SQL 的写入都走 `commands::safety`（安全闸门），
//! 那是后端唯一的写入口。

use tauri::State;

use crate::{
    drivers::{DbObject, ResultSet, TableQuery, TableStructure},
    er::{diagram, diagram_from_catalog, ErDiagram},
    error::AppError,
    metadata::{Action, Preview, PreviewKind, Usage},
    schema::{compare, DiffSide, SchemaDiff},
    state::AppState,
};

#[tauri::command(async)]
pub fn metadata_cache(state: State<'_, AppState>, action: Action) -> Result<Usage, AppError> {
    state.connections().metadata.manage(action)
}

#[tauri::command(async)]
pub fn metadata_forget(state: State<'_, AppState>, id: String) -> Result<(), AppError> {
    state.connections().metadata.forget(&id)
}

#[tauri::command(async)]
pub fn metadata_preview(
    state: State<'_, AppState>,
    id: String,
    kind: PreviewKind,
) -> Result<Option<Preview>, AppError> {
    let (_, catalog) = state.connections().workspace(&id)?;
    Ok(state.connections().metadata.preview(&id, &catalog, kind))
}

#[tauri::command]
pub async fn list_objects(
    state: State<'_, AppState>,
    id: String,
    revision: Option<u32>,
) -> Result<Vec<DbObject>, AppError> {
    let connections = state.connections();
    let Some(revision) = revision else {
        return connections.session(&id)?.list_objects().await;
    };
    let store = &connections.metadata;
    let ticket = store.ticket();
    let (driver, catalog) = connections.workspace(&id)?;
    let result = catalog.objects(&*driver, revision).await?;
    store.save_objects(ticket, &id, &catalog, &result);
    Ok((*result).clone())
}

#[tauri::command]
pub async fn table_structure(
    state: State<'_, AppState>,
    id: String,
    table: String,
) -> Result<TableStructure, AppError> {
    state
        .connections()
        .session(&id)?
        .table_structure(&table)
        .await
}

/// 对比两张表的结构（只读）：源表与目标表可以在不同的连接上，语句按目标表的方言生成。
/// 这里不写任何东西，也不执行任何 SQL；生成的语句由前端交给安全闸门评估（来源 `schema`），
/// 在确认卡片上由用户逐句看过再确认。
#[tauri::command]
pub async fn schema_diff(
    state: State<'_, AppState>,
    source: DiffSide,
    target: DiffSide,
) -> Result<SchemaDiff, AppError> {
    let connections = state.connections();
    let source_session = connections.session(&source.connection_id)?;
    let target_session = connections.session(&target.connection_id)?;
    compare(
        &*source_session,
        &source.table,
        &*target_session,
        &target.table,
    )
    .await
}

/// ER 图（只读）：一个范围里的表、外键关系和排好的位置。
/// `scope` 是 PostgreSQL 的模式或 MySQL / MariaDB 的库（SQLite 没有这一层，不传）；
/// `filter` 是表名里要包含的文字。这里只做转发：不拼 SQL、不执行任何语句。
#[tauri::command]
pub async fn er_diagram(
    state: State<'_, AppState>,
    id: String,
    scope: Option<String>,
    filter: Option<String>,
    revision: Option<u32>,
) -> Result<ErDiagram, AppError> {
    let connections = state.connections();
    let Some(revision) = revision else {
        return diagram(
            &*connections.session(&id)?,
            scope.as_deref(),
            filter.as_deref(),
        )
        .await;
    };
    let store = &connections.metadata;
    let ticket = store.ticket();
    let (driver, catalog) = connections.workspace(&id)?;
    let result = diagram_from_catalog(
        &*driver,
        scope.as_deref(),
        filter.as_deref(),
        Some((&catalog, revision)),
    )
    .await?;
    if scope.is_none() && filter.is_none() {
        store.save_diagram(ticket, &id, &catalog, &result);
    }
    Ok(result)
}

#[tauri::command]
pub async fn object_ddl(
    state: State<'_, AppState>,
    id: String,
    object: DbObject,
) -> Result<String, AppError> {
    state.connections().session(&id)?.object_ddl(&object).await
}

#[tauri::command]
pub async fn query_rows(
    state: State<'_, AppState>,
    id: String,
    query: TableQuery,
    job_id: Option<String>,
) -> Result<ResultSet, AppError> {
    state
        .jobs()
        .run(job_id, async {
            state.connections().session(&id)?.query(&query).await
        })
        .await
}
