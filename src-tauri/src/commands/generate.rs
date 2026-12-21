//! 数据生成器的 command：预览与评估。
//!
//! 预览只读（只读连接上也行）。评估出来的提议与其余写操作走同一条路：用户在确认卡片上看过，再由
//! `safety_confirm` 执行——这里没有任何一个命令自己写数据库。

use tauri::State;

use crate::{
    error::AppError,
    generate::{GeneratePreview, GenerateRequest},
    safety::service::Proposal,
    state::AppState,
};

/// 按每一列的规则造出前几行，给对话框预览。
#[tauri::command]
pub async fn generate_preview(
    state: State<'_, AppState>,
    connection_id: String,
    request: GenerateRequest,
) -> Result<GeneratePreview, AppError> {
    state
        .safety()
        .preview_generate(&connection_id, request)
        .await
}

/// 生成全部的行、逐格校验、暂存，评估成一份提议。执行仍然要用户确认。
#[tauri::command]
pub async fn generate_propose(
    state: State<'_, AppState>,
    connection_id: String,
    request: GenerateRequest,
) -> Result<Proposal, AppError> {
    state
        .safety()
        .propose_generate(&connection_id, request)
        .await
}
