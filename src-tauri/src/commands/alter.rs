//! 可视化改表的 command：预览与评估。
//!
//! 预览只读（只读连接上也行）。评估出来的提议与其余写操作走同一条路：用户在确认卡片上看过，再由
//! `safety_confirm` 执行——这里没有任何一个命令自己写数据库。前端交上来的是"改了什么"，不是 SQL：
//! 语句都由后端按内省到的现状拼出来。

use tauri::State;

use crate::{
    alter::{AlterOp, AlterPlan},
    error::AppError,
    safety::service::Proposal,
    state::AppState,
};

/// 按当下的结构把改动拼成将要执行的语句，给对话框预览。不写任何东西。
#[tauri::command]
pub async fn alter_preview(
    state: State<'_, AppState>,
    connection_id: String,
    table: String,
    ops: Vec<AlterOp>,
) -> Result<AlterPlan, AppError> {
    state
        .safety()
        .preview_alter(&connection_id, &table, &ops)
        .await
}

/// 把改动拼成语句、交给安全闸门评估成一份提议。执行仍然要用户确认。
#[tauri::command]
pub async fn alter_propose(
    state: State<'_, AppState>,
    connection_id: String,
    table: String,
    ops: Vec<AlterOp>,
) -> Result<Proposal, AppError> {
    state
        .safety()
        .propose_alter(&connection_id, &table, &ops)
        .await
}
