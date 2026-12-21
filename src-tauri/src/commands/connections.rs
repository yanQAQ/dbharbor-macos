//! 连接管理的 command：只做转发，逻辑都在 `vault::ConnectionService`。

use tauri::State;

use crate::{
    error::AppError,
    state::AppState,
    vault::{ConnectionConfig, ConnectionInput, ConnectionSecrets, ConnectionStatus, TestReport},
};

#[tauri::command]
pub async fn list_connections(
    state: State<'_, AppState>,
) -> Result<Vec<ConnectionConfig>, AppError> {
    state.connections().list()
}

/// `secrets` 是表单里这次填写的凭据（密码、私钥口令……）。不传表示不改动已存的凭据；
/// 传了时每一项分别是：缺省 = 不改动，`null` = 清除，字符串 = 写入钥匙串。
#[tauri::command]
pub async fn save_connection(
    state: State<'_, AppState>,
    input: ConnectionInput,
    secrets: Option<ConnectionSecrets>,
) -> Result<ConnectionConfig, AppError> {
    state.connections().save(input, secrets)
}

#[tauri::command]
pub async fn duplicate_connection(
    state: State<'_, AppState>,
    id: String,
) -> Result<ConnectionConfig, AppError> {
    state.connections().duplicate(&id)
}

#[tauri::command]
pub async fn delete_connection(state: State<'_, AppState>, id: String) -> Result<(), AppError> {
    state.connections().delete(&id)?;
    // 连接已经删除；它的阈值覆盖也一并清掉，清不掉就如实告诉用户
    state.settings().forget(&id).map_err(|err| {
        AppError::new(
            err.code,
            format!("连接已删除，但它的安全阈值覆盖没有清除：{}", err.message),
        )
    })
}

/// `secrets` 是表单里这次填写的凭据；没填的项沿用这条连接已保存的（编辑已有连接时）。
#[tauri::command]
pub async fn test_connection(
    state: State<'_, AppState>,
    input: ConnectionInput,
    secrets: Option<ConnectionSecrets>,
) -> Result<TestReport, AppError> {
    state.connections().test(&input, secrets.as_ref()).await
}

#[tauri::command]
pub async fn connect_database(
    state: State<'_, AppState>,
    id: String,
) -> Result<ConnectionStatus, AppError> {
    state.connections().connect(&id).await
}

#[tauri::command]
pub async fn disconnect_database(state: State<'_, AppState>, id: String) -> Result<(), AppError> {
    state.connections().disconnect(&id);
    Ok(())
}
