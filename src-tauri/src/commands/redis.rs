//! Redis 数据源命令：只做转发。
//!
//! 读操作走 `ConnectionService::redis_session`；所有写操作（结构化编辑与控制台写命令）
//! 全部经 `SafetyService` 出确认提议，执行唯一出口仍是 `safety_confirm`。

use tauri::State;

use crate::{
    drivers::redis::{policy::RedisMutation, RedisKeyDetail, RedisOverview, RedisScanPage},
    error::AppError,
    safety::service::{Proposal, RedisConsoleOutcome},
    state::AppState,
};

#[tauri::command]
pub async fn redis_overview(
    state: State<'_, AppState>,
    connection_id: String,
) -> Result<RedisOverview, AppError> {
    state
        .connections()
        .redis_session(&connection_id)?
        .overview()
        .await
}

#[tauri::command]
pub async fn redis_select_db(
    state: State<'_, AppState>,
    connection_id: String,
    db: u16,
) -> Result<RedisOverview, AppError> {
    state
        .connections()
        .redis_session(&connection_id)?
        .select_db(db)
        .await
}

#[tauri::command]
pub async fn redis_scan(
    state: State<'_, AppState>,
    connection_id: String,
    cursor: Option<String>,
    pattern: Option<String>,
    count: Option<u32>,
    key_type: Option<String>,
) -> Result<RedisScanPage, AppError> {
    state
        .connections()
        .redis_session(&connection_id)?
        .scan_keys(
            cursor.as_deref(),
            pattern.as_deref(),
            count,
            key_type.as_deref(),
        )
        .await
}

#[tauri::command]
pub async fn redis_get_key(
    state: State<'_, AppState>,
    connection_id: String,
    key: String,
    limit: Option<usize>,
) -> Result<RedisKeyDetail, AppError> {
    state
        .connections()
        .redis_session(&connection_id)?
        .inspect_key(&key, limit)
        .await
}

#[tauri::command]
pub async fn redis_propose_mutation(
    state: State<'_, AppState>,
    connection_id: String,
    mutation: RedisMutation,
) -> Result<Proposal, AppError> {
    state
        .safety()
        .propose_redis_mutation(&connection_id, &mutation)
        .await
}

#[tauri::command]
pub async fn redis_console_run(
    state: State<'_, AppState>,
    connection_id: String,
    command: String,
) -> Result<RedisConsoleOutcome, AppError> {
    state
        .safety()
        .run_redis_console(&connection_id, &command)
        .await
}
