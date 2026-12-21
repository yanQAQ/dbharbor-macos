//! 对象管理（视图 / 触发器 / 函数 / 存储过程）的 Tauri command。
//!
//! 模板与编辑草稿只读（只读连接也可查看）；所有创建、修改、删除命令只负责向安全闸门要提议，
//! 真正写入仍然只有 `safety_confirm` 一条路。

use tauri::State;

use crate::{
    drivers::DbObject,
    error::AppError,
    objects::{ManagedKind, ObjectEditDraft, ObjectTemplate},
    safety::service::Proposal,
    state::AppState,
};

#[tauri::command]
pub async fn object_template(
    state: State<'_, AppState>,
    connection_id: String,
    kind: ManagedKind,
    table: Option<String>,
) -> Result<ObjectTemplate, AppError> {
    state
        .safety()
        .object_template(&connection_id, kind, table.as_deref())
        .await
}

#[tauri::command]
pub async fn object_edit_draft(
    state: State<'_, AppState>,
    connection_id: String,
    object: DbObject,
) -> Result<ObjectEditDraft, AppError> {
    state
        .safety()
        .object_edit_draft(&connection_id, &object)
        .await
}

#[tauri::command]
pub async fn object_propose_create(
    state: State<'_, AppState>,
    connection_id: String,
    kind: ManagedKind,
    sql: String,
) -> Result<Proposal, AppError> {
    state
        .safety()
        .propose_object_create(&connection_id, kind, &sql)
        .await
}

#[tauri::command]
pub async fn object_propose_replace(
    state: State<'_, AppState>,
    connection_id: String,
    object: DbObject,
    sql: String,
    expected_ddl: String,
) -> Result<Proposal, AppError> {
    state
        .safety()
        .propose_object_replace(&connection_id, &object, &sql, &expected_ddl)
        .await
}

#[tauri::command]
pub async fn object_propose_drop(
    state: State<'_, AppState>,
    connection_id: String,
    object: DbObject,
    cascade: bool,
) -> Result<Proposal, AppError> {
    state
        .safety()
        .propose_object_drop(&connection_id, &object, cascade)
        .await
}
