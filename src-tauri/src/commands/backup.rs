//! 外部备份入口的 Tauri 命令：只做参数转发，全部逻辑在 `backup` 模块。
//!
//! 外部备份对数据库严格只读（只导出到本地文件），不写数据库、不绕过安全闸门。

use tauri::State;

use crate::{
    backup::{self, BackupEnvironment, BackupPreview, BackupReport, BackupRequest},
    error::AppError,
    state::AppState,
};

#[tauri::command]
pub async fn backup_inspect(
    state: State<'_, AppState>,
    connection_id: String,
) -> Result<BackupEnvironment, AppError> {
    backup::inspect(state.connections(), &connection_id).await
}

#[tauri::command]
pub async fn backup_preview(
    state: State<'_, AppState>,
    request: BackupRequest,
) -> Result<BackupPreview, AppError> {
    backup::preview(state.connections(), request).await
}

#[tauri::command]
pub async fn backup_run(
    state: State<'_, AppState>,
    request: BackupRequest,
) -> Result<BackupReport, AppError> {
    backup::run(state.connections(), request).await
}
