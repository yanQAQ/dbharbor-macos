//! AI 渠道的 command：只做转发，逻辑都在 `ai::ProviderService`。

use tauri::State;

use crate::{
    ai::{
        ChatOutcome, ChatRequest, ProviderInput, ProviderSecrets, ProviderView, StreamEvent,
        TestReport, UsageReport,
    },
    error::AppError,
    state::AppState,
};

#[tauri::command]
pub async fn provider_list(state: State<'_, AppState>) -> Result<Vec<ProviderView>, AppError> {
    state.ai().list()
}

/// `secrets` 是表单里这次填写的 API Key 与自定义请求头。不传表示不改动已存的密钥；
/// 传了时每一项分别是：缺省 = 不改动，`null` = 清除，有值 = 写入钥匙串。
#[tauri::command]
pub async fn provider_save(
    state: State<'_, AppState>,
    input: ProviderInput,
    secrets: Option<ProviderSecrets>,
) -> Result<ProviderView, AppError> {
    state.ai().save(input, secrets)
}

#[tauri::command]
pub async fn provider_duplicate(
    state: State<'_, AppState>,
    id: String,
) -> Result<ProviderView, AppError> {
    state.ai().duplicate(&id)
}

#[tauri::command]
pub async fn provider_delete(state: State<'_, AppState>, id: String) -> Result<(), AppError> {
    state.ai().delete(&id)
}

/// 指定默认渠道；`id` 为空表示不设默认。
#[tauri::command]
pub async fn provider_set_default(
    state: State<'_, AppState>,
    id: Option<String>,
) -> Result<(), AppError> {
    state.ai().set_default(id.as_deref())
}

/// 测试连接：按表单里的内容（可以还没保存）去渠道列一次模型。不花 token。
/// `secrets` 里没填的项沿用这条渠道已保存的（编辑已有渠道时）。
#[tauri::command]
pub async fn provider_test(
    state: State<'_, AppState>,
    input: ProviderInput,
    secrets: Option<ProviderSecrets>,
) -> Result<TestReport, AppError> {
    state.ai().test(&input, secrets.as_ref()).await
}

/// 拉取渠道的模型列表（给表单挑模型用）。不花 token。
#[tauri::command]
pub async fn provider_models(
    state: State<'_, AppState>,
    input: ProviderInput,
    secrets: Option<ProviderSecrets>,
) -> Result<Vec<String>, AppError> {
    state.ai().models(&input, secrets.as_ref()).await
}

/// 发起一次对话请求。每一步事件（增量文本、工具调用、用量、结束）经 `onEvent` 逐个送到前端，
/// 返回值是完整的回复和这一次的账。
///
/// 事件是边收边报的，**只有这次调用成功返回之后它们才算数**：中途出错时返回错误，
/// 出错前报出去的事件（比如一个工具调用）不作数。
#[tauri::command]
pub async fn provider_stream(
    state: State<'_, AppState>,
    provider_id: String,
    request: ChatRequest,
    on_event: tauri::ipc::Channel<StreamEvent>,
) -> Result<ChatOutcome, AppError> {
    let mut sink = move |event: StreamEvent| {
        // 前端那边没人收了（窗口关了）：发送失败不影响后端把这次请求记完账
        let _ = on_event.send(event);
    };
    state.ai().chat(&provider_id, &request, &mut sink).await
}

/// 某个渠道最近 `days` 天（含今天）的用量，给设置页看。
#[tauri::command]
pub async fn provider_usage(
    state: State<'_, AppState>,
    provider_id: String,
    days: Option<u32>,
) -> Result<UsageReport, AppError> {
    state.ai().usage(&provider_id, days.unwrap_or(7).min(60))
}
