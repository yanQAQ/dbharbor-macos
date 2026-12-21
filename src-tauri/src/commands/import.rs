//! 导入相关的 command：选文件、预览、评估。
//!
//! 预览只读文件的前几行。评估出来的提议与其余写操作走同一条路：用户在确认卡片上看过，再由
//! `safety_confirm` 执行——这里没有任何一个命令自己写数据库。

use std::path::PathBuf;

use serde::Serialize;
use tauri::{AppHandle, State};
use tauri_plugin_dialog::DialogExt;

use crate::{
    error::AppError,
    import::{preview, ImportPreview, ImportPreviewRequest, ImportRequest},
    safety::service::Proposal,
    state::AppState,
};

const IMPORT_FILTER: (&str, &[&str]) = (
    "CSV / JSON",
    &["csv", "tsv", "txt", "json", "ndjson", "jsonl"],
);

/// "选择要导入的文件"对话框给的文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportFile {
    /// 绝对路径。
    pub path: String,
    /// 文件名（不含路径）。
    pub name: String,
    /// 文件大小。读不到大小时是 0——预览时会再看一次文件，那时报错。
    pub bytes: u64,
}

/// 按对话框给回的路径定要导入的文件。路径里有无法识别的字符时报错，不猜。
fn import_file(path: PathBuf) -> Result<ImportFile, AppError> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let bytes = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
    let path = path
        .into_os_string()
        .into_string()
        .map_err(|_| AppError::internal("所选文件的路径包含无法识别的字符"))?;
    Ok(ImportFile { path, name, bytes })
}

/// "选择要导入的文件"对话框。用户取消时返回 `None`。
#[tauri::command]
pub async fn pick_import_file(app: AppHandle) -> Result<Option<ImportFile>, AppError> {
    // async command 运行在后台线程上，所以可以用阻塞版本的对话框
    let picked = app
        .dialog()
        .file()
        .set_title("选择要导入的文件")
        .add_filter(IMPORT_FILTER.0, IMPORT_FILTER.1)
        .blocking_pick_file();

    let Some(file) = picked else {
        return Ok(None);
    };
    import_file(file.into_path().map_err(unreadable_path)?).map(Some)
}

fn unreadable_path(err: impl std::fmt::Display) -> AppError {
    AppError::internal(format!("无法识别所选文件的路径：{err}"))
}

/// 预览一个文件：列名和前几行。只读文件，不碰数据库。
#[tauri::command]
pub async fn import_preview(request: ImportPreviewRequest) -> Result<ImportPreview, AppError> {
    // 文件可能很大，读文件放在阻塞线程上，不占异步运行时
    tokio::task::spawn_blocking(move || preview(&request))
        .await
        .map_err(|_| AppError::internal("预览没有跑完（后台任务被中断）"))?
}

/// 把一个文件评估成一份提议。行已经按目标列的类型逐格校验、暂存好；执行仍然要用户确认。
#[tauri::command]
pub async fn import_propose(
    state: State<'_, AppState>,
    connection_id: String,
    request: ImportRequest,
) -> Result<Proposal, AppError> {
    state.safety().propose_import(&connection_id, request).await
}

#[cfg(test)]
#[path = "import_tests.rs"]
mod tests;
