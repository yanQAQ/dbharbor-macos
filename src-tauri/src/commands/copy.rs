//! 跨库复制与类型映射命令：只做转发。
//!
//! 预览命令只读，建表与数据写入全部交由 `SafetyService` 评估出提议，
//! 最终只在确认卡片上经 `safety_confirm` 执行。

use tauri::State;

use crate::{
    copy::{CopyCreatePreview, CopyCreateRequest, CopyDataRequest, CopyExistingPreview},
    error::AppError,
    safety::service::Proposal,
    state::AppState,
};

#[tauri::command]
pub async fn copy_preview_create(
    state: State<'_, AppState>,
    request: CopyCreateRequest,
) -> Result<CopyCreatePreview, AppError> {
    state.safety().preview_copy_create(request).await
}

#[tauri::command]
pub async fn copy_propose_create(
    state: State<'_, AppState>,
    request: CopyCreateRequest,
) -> Result<Proposal, AppError> {
    state.safety().propose_copy_create(request).await
}

#[tauri::command]
pub async fn copy_preview_existing(
    state: State<'_, AppState>,
    source_connection_id: String,
    source_table: String,
    target_connection_id: String,
    target_table: String,
) -> Result<CopyExistingPreview, AppError> {
    state
        .safety()
        .preview_copy_existing(
            &source_connection_id,
            &source_table,
            &target_connection_id,
            &target_table,
        )
        .await
}

#[tauri::command]
pub async fn copy_propose_data(
    state: State<'_, AppState>,
    request: CopyDataRequest,
) -> Result<Proposal, AppError> {
    state.safety().propose_copy_data(request).await
}
