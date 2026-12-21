//! MongoDB 数据源命令：只做转发。
//!
//! 读操作走 `ConnectionService::mongo_session`；所有写操作（文档增删改、集合新建/删除及
//! `$out` / `$merge` 聚合输出）全部经 `SafetyService` 出确认提议，执行唯一出口仍是 `safety_confirm`。

use tauri::State;

use crate::{
    drivers::mongo::{
        policy::MongoMutation, MongoAggregateRequest, MongoCollectionInfo, MongoFindPage,
        MongoFindRequest, MongoIndexInfo, MongoOverview,
    },
    error::AppError,
    safety::service::{MongoAggregateOutcome, Proposal},
    state::AppState,
};

#[tauri::command]
pub async fn mongo_overview(
    state: State<'_, AppState>,
    connection_id: String,
) -> Result<MongoOverview, AppError> {
    state
        .connections()
        .mongo_session(&connection_id)?
        .overview()
        .await
}

#[tauri::command]
pub async fn mongo_list_collections(
    state: State<'_, AppState>,
    connection_id: String,
    database: String,
) -> Result<Vec<MongoCollectionInfo>, AppError> {
    state
        .connections()
        .mongo_session(&connection_id)?
        .list_collections(&database)
        .await
}

#[tauri::command]
pub async fn mongo_find(
    state: State<'_, AppState>,
    connection_id: String,
    request: MongoFindRequest,
) -> Result<MongoFindPage, AppError> {
    state
        .connections()
        .mongo_session(&connection_id)?
        .find_documents(&request)
        .await
}

#[tauri::command]
pub async fn mongo_collection_indexes(
    state: State<'_, AppState>,
    connection_id: String,
    database: String,
    collection: String,
) -> Result<Vec<MongoIndexInfo>, AppError> {
    state
        .connections()
        .mongo_session(&connection_id)?
        .collection_indexes(&database, &collection)
        .await
}

#[tauri::command]
pub async fn mongo_propose_mutation(
    state: State<'_, AppState>,
    connection_id: String,
    mutation: MongoMutation,
) -> Result<Proposal, AppError> {
    state
        .safety()
        .propose_mongo_mutation(&connection_id, &mutation)
        .await
}

#[tauri::command]
pub async fn mongo_run_aggregate(
    state: State<'_, AppState>,
    connection_id: String,
    request: MongoAggregateRequest,
) -> Result<MongoAggregateOutcome, AppError> {
    state
        .safety()
        .run_mongo_aggregate(&connection_id, &request)
        .await
}
