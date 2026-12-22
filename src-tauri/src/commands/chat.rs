//! AI 对话的 command：只做转发，逻辑都在 `ai::chat::ChatService`。
//!
//! 这里没有能执行写语句的命令：对话里 AI 的写操作只有"提议"，执行仍然只有 `safety_confirm`
//! （用户在确认卡片上点"执行"）。`chat_decide` 只是把用户的决定告诉对话循环，不触发任何执行。

use tauri::State;

use crate::{
    ai::{
        ChatEvent, ConversationSummary, Preferences, ProposalDecision, SchemaGroup, StoredMessage,
        TurnInput, TurnOutcome,
    },
    error::AppError,
    state::AppState,
};

/// 发起一轮对话。每一步事件（模型的话、工具调用的进展、等待确认的提议、用量）经 `onEvent` 逐个送到前端，
/// 返回值是这一轮落盘的消息与结局。
///
/// 事件是边跑边报的，只用来实时显示；一轮结束后以返回值为准，出错时返回错误、由前端重新读取对话。
#[tauri::command]
pub async fn chat_send(
    state: State<'_, AppState>,
    input: TurnInput,
    on_event: tauri::ipc::Channel<ChatEvent>,
) -> Result<TurnOutcome, AppError> {
    let chat = state.chat();
    let mut turn = None;
    let mut sink = move |event: ChatEvent| {
        if let ChatEvent::Started { turn_id, .. } = &event {
            turn = Some(turn_id.clone());
        }
        if on_event.send(event).is_err() {
            if let Some(id) = turn.take() {
                chat.cancel(&id);
            }
        }
    };
    chat.send(&input, &mut sink).await
}

/// 只取一次中断位置，不重发问题，也不恢复确认卡片。
#[tauri::command]
pub(crate) fn chat_take_interrupted(
    state: State<'_, AppState>,
) -> Option<crate::ai::chat::query::TurnContext> {
    state.chat().take_interrupted()
}

/// 用户对一份写提议的决定（执行了 / 没执行）。提议已经不在等待时报错。
#[tauri::command(async)]
pub fn chat_decide(
    state: State<'_, AppState>,
    turn_id: String,
    decision: ProposalDecision,
) -> Result<(), AppError> {
    state.chat().decide(&turn_id, decision)
}

/// 中止一轮：不再请求模型、不再执行工具；等着确认的提议按"用户中止"处理。
#[tauri::command(async)]
pub fn chat_cancel(state: State<'_, AppState>, turn_id: String) {
    state.chat().cancel(&turn_id);
}

/// 某条连接的对话列表，最近用过的在前。`connectionId` 为空时列出所有连接的。
#[tauri::command(async)]
pub fn chat_conversations(
    state: State<'_, AppState>,
    connection_id: Option<String>,
) -> Result<Vec<ConversationSummary>, AppError> {
    state.chat().conversations(connection_id.as_deref())
}

/// 搜对话（用户说的话、模型的回答里含有 `query` 的）。
#[tauri::command(async)]
pub fn chat_search(
    state: State<'_, AppState>,
    connection_id: Option<String>,
    query: String,
) -> Result<Vec<ConversationSummary>, AppError> {
    state.chat().search(connection_id.as_deref(), &query)
}

#[tauri::command(async)]
pub fn chat_messages(
    state: State<'_, AppState>,
    conversation_id: String,
    before_id: Option<i64>,
    limit: Option<u32>,
) -> Result<Vec<StoredMessage>, AppError> {
    match limit {
        Some(n) => state.chat().message_page(&conversation_id, before_id, n),
        None => state.chat().messages(&conversation_id),
    }
}

#[tauri::command(async)]
pub fn chat_delete_conversation(
    state: State<'_, AppState>,
    conversation_id: String,
) -> Result<(), AppError> {
    state.chat().delete_conversation(&conversation_id)
}

/// 这条连接上能勾选的库 / 表（按库 / 模式分组）。只看结构。
#[tauri::command]
pub async fn chat_schema_options(
    state: State<'_, AppState>,
    connection_id: String,
) -> Result<Vec<SchemaGroup>, AppError> {
    state.chat().schema_groups(&connection_id).await
}

/// 这条连接上 AI 一次查询最多带回多少行。
#[tauri::command(async)]
pub fn chat_row_limit(state: State<'_, AppState>, connection_id: String) -> Result<u64, AppError> {
    state.chat().row_limit(&connection_id)
}

#[tauri::command(async)]
pub fn chat_preferences(
    state: State<'_, AppState>,
    connection_id: String,
) -> Result<Preferences, AppError> {
    Ok(state.chat().preferences(&connection_id))
}

/// 打开或关上某条连接的"允许发送示例数据"。默认关闭。
#[tauri::command(async)]
pub fn chat_set_sample_data(
    state: State<'_, AppState>,
    connection_id: String,
    enabled: bool,
) -> Result<Preferences, AppError> {
    state.chat().set_sample_data(&connection_id, enabled)
}
