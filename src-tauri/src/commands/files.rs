//! 选择文件的 command：数据库文件、CA 证书、SSH 私钥、导出位置，弹出系统的"打开 / 保存"对话框。
//!
//! 对话框由 Rust 侧的插件直接弹出，前端不需要额外的权限。

use std::path::PathBuf;

use tauri::{AppHandle, Manager, State};
use tauri_plugin_dialog::DialogExt;

use crate::{error::AppError, state::AppState};

const SQLITE_FILTER: (&str, &[&str]) = ("SQLite 数据库", &["db", "sqlite", "sqlite3", "db3"]);

fn unreadable_path(err: impl std::fmt::Display) -> AppError {
    AppError::internal(format!("无法识别所选文件的路径：{err}"))
}

fn path_text(path: PathBuf) -> Result<String, AppError> {
    path.into_os_string()
        .into_string()
        .map_err(|_| AppError::internal("所选文件的路径包含无法识别的字符"))
}

/// "打开现有数据库"对话框。用户取消时返回 `None`。
#[tauri::command]
pub async fn pick_existing_sqlite(app: AppHandle) -> Result<Option<String>, AppError> {
    // async command 运行在后台线程上，所以可以用阻塞版本的对话框
    let picked = app
        .dialog()
        .file()
        .set_title("选择 SQLite 数据库文件")
        .add_filter(SQLITE_FILTER.0, SQLITE_FILTER.1)
        .blocking_pick_file();

    let Some(file) = picked else {
        return Ok(None);
    };
    path_text(file.into_path().map_err(unreadable_path)?).map(Some)
}

/// "新建数据库"对话框。用户取消时返回 `None`。
#[tauri::command]
pub async fn pick_new_sqlite(app: AppHandle) -> Result<Option<String>, AppError> {
    let picked = app
        .dialog()
        .file()
        .set_title("新建 SQLite 数据库文件")
        .set_file_name("未命名.db")
        .add_filter(SQLITE_FILTER.0, SQLITE_FILTER.1)
        .blocking_save_file();

    let Some(file) = picked else {
        return Ok(None);
    };
    let mut path = file.into_path().map_err(unreadable_path)?;
    // 存储面板不一定替用户补扩展名
    if path.extension().is_none() {
        path.set_extension("db");
    }
    path_text(path).map(Some)
}

const CERTIFICATE_FILTER: (&str, &[&str]) = ("证书", &["pem", "crt", "cer"]);

/// "选择 CA 证书"对话框（SSL 的"自定义 CA"模式用）。用户取消时返回 `None`。
#[tauri::command]
pub async fn pick_certificate_file(app: AppHandle) -> Result<Option<String>, AppError> {
    let picked = app
        .dialog()
        .file()
        .set_title("选择 CA 证书文件")
        .add_filter(CERTIFICATE_FILTER.0, CERTIFICATE_FILTER.1)
        .blocking_pick_file();

    let Some(file) = picked else {
        return Ok(None);
    };
    path_text(file.into_path().map_err(unreadable_path)?).map(Some)
}

/// "选择 SSH 私钥"对话框。私钥通常没有扩展名，所以不加文件类型过滤。
/// 用户取消时返回 `None`。
#[tauri::command]
pub async fn pick_private_key_file(app: AppHandle) -> Result<Option<String>, AppError> {
    let mut dialog = app.dialog().file().set_title("选择 SSH 私钥文件");
    // 默认打开 ~/.ssh：它是个隐藏目录，用户得按 ⌘⇧. 才看得到，直接带过去省事
    if let Some(ssh_dir) = app.path().home_dir().ok().map(|home| home.join(".ssh")) {
        if ssh_dir.is_dir() {
            dialog = dialog.set_directory(ssh_dir);
        }
    }
    let picked = dialog.blocking_pick_file();

    let Some(file) = picked else {
        return Ok(None);
    };
    path_text(file.into_path().map_err(unreadable_path)?).map(Some)
}

/// 保存对话框选定的导出位置。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportTarget {
    pub path: String,
    /// 选中的是一个已有的文件：系统的保存对话框问过"替换吗"，用户同意了才会给出它。
    pub overwrite: bool,
}

/// 按对话框给回的路径定导出目标。
///
/// 保存对话框只在用户同意替换时才会给出一个已有的文件，所以这种情况下 `overwrite` 为真；
/// 面板没有补扩展名、由这里补上之后才撞上的同名文件，对话框没有问过，不能替换。
fn export_target(path: &mut PathBuf, names: &[&str]) -> Result<ExportTarget, AppError> {
    let mut extended = false;
    if path.extension().is_none() {
        if let Some(extension) = names.first() {
            path.set_extension(extension);
            extended = true;
        }
    }
    let overwrite = path.is_file() && !extended;
    Ok(ExportTarget {
        path: path_text(std::mem::take(path))?,
        overwrite,
    })
}

/// "导出结果到哪个文件"的保存对话框：带上默认的文件名和类型。用户取消时返回 `None`。
#[tauri::command]
pub async fn pick_export_file(
    app: AppHandle,
    file_name: String,
    extensions: Vec<String>,
) -> Result<Option<ExportTarget>, AppError> {
    let mut dialog = app
        .dialog()
        .file()
        .set_title("导出结果")
        .set_file_name(file_name.trim());
    let names: Vec<&str> = extensions.iter().map(String::as_str).collect();
    if !names.is_empty() {
        dialog = dialog.add_filter("文件", names.as_slice());
    }
    let Some(file) = dialog.blocking_save_file() else {
        return Ok(None);
    };
    let mut path = file.into_path().map_err(unreadable_path)?;
    export_target(&mut path, &names).map(Some)
}

/// "选择备份文件保存位置"对话框：返回路径与是否经保存对话框确认替换。用户取消返回 `None`。
#[tauri::command]
pub async fn pick_backup_file(
    app: AppHandle,
    file_name: String,
    extensions: Vec<String>,
) -> Result<Option<ExportTarget>, AppError> {
    let mut dialog = app
        .dialog()
        .file()
        .set_title("选择备份保存位置")
        .set_file_name(file_name.trim());
    let names: Vec<&str> = extensions.iter().map(String::as_str).collect();
    if !names.is_empty() {
        dialog = dialog.add_filter("备份文件", names.as_slice());
    }
    let Some(file) = dialog.blocking_save_file() else {
        return Ok(None);
    };
    let mut path = file.into_path().map_err(unreadable_path)?;
    export_target(&mut path, &names).map(Some)
}

/// "选择外部备份命令行工具（pg_dump / mysqldump / mariadb-dump / sqlite3）"对话框。
#[tauri::command]
pub async fn pick_backup_binary(
    app: AppHandle,
    tool_name: Option<String>,
) -> Result<Option<String>, AppError> {
    let title = match tool_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => format!("选择 {name} 可执行文件"),
        None => "选择备份工具可执行文件".to_string(),
    };
    let mut dialog = app.dialog().file().set_title(&title);
    #[cfg(windows)]
    {
        dialog = dialog.add_filter("可执行文件", &["exe"]);
        if let Some(root) = std::env::var_os("ProgramFiles") {
            dialog = dialog.set_directory(PathBuf::from(root));
        }
    }
    #[cfg(unix)]
    for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
        let candidate = PathBuf::from(dir);
        if candidate.is_dir() {
            dialog = dialog.set_directory(candidate);
            break;
        }
    }
    let Some(file) = dialog.blocking_pick_file() else {
        return Ok(None);
    };
    path_text(file.into_path().map_err(unreadable_path)?).map(Some)
}

/// 在选定的位置新建一个空的 SQLite 数据库文件。
#[tauri::command]
pub async fn create_sqlite_file(state: State<'_, AppState>, path: String) -> Result<(), AppError> {
    state.connections().create_sqlite_file(&path)
}

#[cfg(test)]
#[path = "files_tests.rs"]
mod tests;
