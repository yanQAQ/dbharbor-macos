use serde::Serialize;
use tauri::{AppHandle, State};

use crate::{error::AppError, state::AppState};

/// 应用信息。字段序列化成 camelCase，与前端 `lib/types.ts` 的 `AppInfo` 一一对应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub name: String,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub app_data_dir: String,
    pub uptime_secs: u64,
}

#[tauri::command]
pub fn app_info(app: AppHandle, state: State<'_, AppState>) -> Result<AppInfo, AppError> {
    Ok(AppInfo {
        name: app.package_info().name.clone(),
        version: app.package_info().version.to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        // 报的是实际在用的那一个（调试构建里可能是环境变量指定的），不是系统按标识算出来的那个
        app_data_dir: state.data_dir().to_string_lossy().into_owned(),
        uptime_secs: state.uptime().as_secs(),
    })
}
