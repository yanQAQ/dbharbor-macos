//! 与协议无关的统一表示：一次对话怎么描述、流式响应长什么样。五种协议的适配器各自在它和
//! 自家的请求 / 响应格式之间翻译；上层（P6 的对话与工具循环）只认这里的东西。
//!
//! 工具调用在流式响应里是逐段到达的（有的协议连参数的 JSON 都是一小段一小段给的），这里统一成
//! 两种事件：`ToolCallStart`（刚知道要调哪个工具）和 `ToolCallReady`（参数已经齐全、可以执行）。
//! 参数始终是 JSON **文本**——它在协议之间往返时不重新序列化，原样交给工具那边解析。

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    config::{Protocol, ProviderSettings},
    http::{Http, RequestBuilder},
    sse::{SseEvent, SseParser},
};
use crate::error::{AppError, ErrorCode};

mod anthropic;
mod gemini;
mod ollama;
mod openai_chat;
mod openai_responses;

/// 收事件的地方。要能跨线程：适配器在异步任务里跑。
pub type EventSink<'a> = &'a mut (dyn FnMut(StreamEvent) + Send);

/// 一条 SSE 事件的大小上限。
const MAX_SSE_EVENT_BYTES: usize = 16 << 20;
/// 一次对话请求的规模上限：条数、总字节数、工具个数。
pub(super) const MAX_MESSAGES: usize = 1_000;
pub(super) const MAX_REQUEST_BYTES: usize = 8 << 20;
const MAX_TOOLS: usize = 128;
const MAX_TOOL_NAME: usize = 64;

// 这几种类型直接经 IPC 与前端来往（src/lib/types.ts 里的 ChatMessage / StreamEvent / AssistantOutput），
// 线上的字段名一律驼峰。枚举上的 `rename_all` 只管变体名（也就是标签值），字段名要另外用
// `rename_all_fields` 声明——漏了的话 `tool_call_id` 就会被原样发出去，前端按 `toolCallId` 读不到。

/// 与协议无关的一条消息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "role",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ChatMessage {
    System {
        content: String,
    },
    User {
        content: String,
    },
    Assistant(AssistantContent),
    /// 工具执行的结果，回给模型。
    Tool {
        tool_call_id: String,
        /// 工具名。有的协议（Gemini、Ollama）回传结果时要带上它。
        name: String,
        content: String,
    },
}

/// 模型的一次回复（作为历史消息）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AssistantContent {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
}

/// 模型发起的一次工具调用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// 实参，JSON 文本。
    pub arguments: String,
}

/// 交给模型的工具定义。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// 参数的 JSON Schema。
    pub parameters: Value,
}

/// 一次请求的 token 用量，以渠道自己报的数为准。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// 输出里用于"思考"的部分（推理模型）。
    pub reasoning_tokens: Option<u64>,
    /// 输入里命中缓存、按缓存价计费的部分。
    pub cached_input_tokens: Option<u64>,
}

/// 模型为什么停下。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// 说完了。
    Stop,
    /// 要调用工具，等结果。
    ToolCalls,
    /// 达到输出上限，被截断。
    Length,
    /// 被渠道的内容过滤拦下。
    ContentFilter,
    /// 渠道给的别的原因，原文保留。
    Other(String),
}

/// 流式响应里的一步。非流式请求也走同一套事件：一次性发出全部内容，再发 `Finished`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum StreamEvent {
    TextDelta {
        text: String,
    },
    /// 模型的思考过程（推理模型）。它不是回答正文，不进历史。
    ReasoningDelta {
        text: String,
    },
    ToolCallStart {
        index: u32,
        id: String,
        name: String,
    },
    ToolCallReady {
        index: u32,
        id: String,
        name: String,
        arguments: String,
    },
    Usage {
        usage: Usage,
    },
    Finished {
        stop_reason: StopReason,
    },
}

/// 调用一次适配器：事件一方面交给上层，一方面累加进 `output`。
///
/// 回复累加在调用方给的 `output` 里，所以中途出错时已经收到的那部分还在——调用方要拿它来
/// 估算这次失败的花费。出错时上层不该把 `output` 当成完整的回答：它的 `stop_reason` 是空的。
pub async fn relay(
    adapter: &dyn Adapter,
    http: &Http,
    settings: &ProviderSettings,
    request: &ChatRequest,
    max_output: u64,
    output: &mut AssistantOutput,
    sink: EventSink<'_>,
) -> Result<(), AppError> {
    let mut emit = |event: StreamEvent| {
        output.apply(&event);
        sink(event);
    };
    adapter
        .chat(http, settings, request, max_output, &mut emit)
        .await
}

/// 一份与协议无关的工具定义（名字、说明、参数的 JSON Schema）。
pub(crate) fn tool_definition(tool: &ToolDef) -> Value {
    json!({
        "name": tool.name,
        "description": tool.description,
        "parameters": tool.parameters,
    })
}

/// `Authorization: Bearer <key>`；没配密钥的渠道不带这个头。
pub(crate) fn bearer<'a>(
    builder: RequestBuilder<'a>,
    http: &'a Http,
) -> Result<RequestBuilder<'a>, AppError> {
    match http.api_key() {
        Some(key) => builder.header("authorization", format!("Bearer {key}")),
        None => Ok(builder),
    }
}

/// 把下一页的模型接在清单后面，已经有的不再加。
pub(crate) fn extend_unique(models: &mut Vec<String>, more: Vec<String>) {
    for name in more {
        if !models.contains(&name) {
            models.push(name);
        }
    }
}

/// OpenAI 系的模型列表接口。
pub(crate) const MODELS: &str = "/models";

/// 模型列表的响应：`pointer` 处是一个数组，每个元素的 `key` 字段是模型名（去掉 `prefix`）。
/// 去重、保持渠道给的次序。
pub(crate) fn model_ids(
    http: &Http,
    value: &Value,
    pointer: &str,
    key: &str,
    prefix: &str,
) -> Result<Vec<String>, AppError> {
    const MAX_MODELS: usize = 5_000;
    let items = value
        .pointer(pointer)
        .and_then(Value::as_array)
        .ok_or_else(|| http.bad_shape(&format!("模型列表里没有 {pointer}")))?;
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        let id = item
            .get(key)
            .and_then(Value::as_str)
            .map(|name| name.strip_prefix(prefix).unwrap_or(name))
            .filter(|name| !name.is_empty());
        if let Some(id) = id {
            if !ids.iter().any(|seen| seen == id) {
                ids.push(id.to_string());
            }
        }
    }
    ids.truncate(MAX_MODELS);
    Ok(ids)
}

/// 一次回复的完整内容：把流式事件累加起来的结果。非流式请求也交出同一个形状。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantOutput {
    pub text: String,
    /// 模型的思考过程（推理模型）。只用来展示，不进历史。
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    /// 渠道自己报的用量；渠道没报时为空。
    pub usage: Option<Usage>,
    pub stop_reason: Option<StopReason>,
    /// 每个工具调用在响应里的位置，用来给 `tool_calls` 排序。
    #[serde(skip)]
    positions: Vec<u32>,
}

impl AssistantOutput {
    /// 收下一步事件。
    pub fn apply(&mut self, event: &StreamEvent) {
        match event {
            StreamEvent::TextDelta { text } => self.text.push_str(text),
            StreamEvent::ReasoningDelta { text } => self.reasoning.push_str(text),
            StreamEvent::ToolCallStart { .. } => {}
            StreamEvent::ToolCallReady {
                index,
                id,
                name,
                arguments,
            } => {
                // 同一项只收一次
                if self.tool_calls.iter().any(|call| call.id == *id) {
                    return;
                }
                let at = self
                    .positions
                    .iter()
                    .position(|at| *at > *index)
                    .unwrap_or(self.tool_calls.len());
                self.tool_calls.insert(
                    at,
                    ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                    },
                );
                self.positions.insert(at, *index);
            }
            StreamEvent::Usage { usage } => self.usage = Some(*usage),
            StreamEvent::Finished { stop_reason } => self.stop_reason = Some(stop_reason.clone()),
        }
    }
}

/// 一次对话请求：到目前为止的消息，和模型可以调用的工具。
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ChatRequest {
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolDef>,
}

/// 每种协议实现它：把统一表示翻成自家的请求，把自家的响应翻回统一表示。
///
/// `max_output` 是这一次实际允许的最大输出 tokens（可能被每日预算压小了）。
/// 适配器只管把每一步事件交给 `sink`；把这些事件累加成完整的回复是调用方的事（见 [`relay`]），
/// 所以流式和非流式走的是同一条路。
#[async_trait]
pub trait Adapter: Send + Sync {
    async fn chat(
        &self,
        http: &Http,
        settings: &ProviderSettings,
        request: &ChatRequest,
        max_output: u64,
        sink: EventSink<'_>,
    ) -> Result<(), AppError>;

    /// 列出渠道能用的模型名。
    async fn list_models(&self, http: &Http) -> Result<Vec<String>, AppError>;
}

pub fn adapter_for(protocol: Protocol) -> &'static dyn Adapter {
    static OPENAI_CHAT: openai_chat::OpenaiChat = openai_chat::OpenaiChat;
    static OPENAI_RESPONSES: openai_responses::OpenaiResponses = openai_responses::OpenaiResponses;
    static ANTHROPIC: anthropic::Anthropic = anthropic::Anthropic;
    static GEMINI: gemini::Gemini = gemini::Gemini;
    static OLLAMA: ollama::Ollama = ollama::Ollama;
    match protocol {
        Protocol::OpenaiChat => &OPENAI_CHAT,
        Protocol::OpenaiResponses => &OPENAI_RESPONSES,
        Protocol::Anthropic => &ANTHROPIC,
        Protocol::Gemini => &GEMINI,
        Protocol::Ollama => &OLLAMA,
    }
}

#[cfg(test)]
#[path = "testing.rs"]
pub(crate) mod testing;

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

/// 一次对话请求发出去之前的检查：规模有上限；工具结果必须跟在对应的工具调用后面——
/// 拼错了的历史发到渠道只会换来一个看不懂的报错，这里提前、用人话说清楚。
pub fn validate_request(request: &ChatRequest) -> Result<(), AppError> {
    if request.messages.is_empty() {
        return Err(invalid("对话是空的，没有可以发送的内容"));
    }
    if request.messages.len() > MAX_MESSAGES {
        return Err(invalid(format!("一次最多发送 {MAX_MESSAGES} 条消息")));
    }
    if request.tools.len() > MAX_TOOLS {
        return Err(invalid(format!("一次最多提供 {MAX_TOOLS} 个工具")));
    }
    let mut names = Vec::with_capacity(request.tools.len());
    for tool in &request.tools {
        let simple = !tool.name.is_empty()
            && tool.name.len() <= MAX_TOOL_NAME
            && tool
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !simple {
            return Err(invalid(format!(
                "工具名「{}」不合法：只能用字母、数字、- 和 _，最长 {MAX_TOOL_NAME} 个字符",
                tool.name
            )));
        }
        if names.contains(&tool.name.as_str()) {
            return Err(invalid(format!("工具名「{}」重复了", tool.name)));
        }
        names.push(tool.name.as_str());
    }

    let mut bytes = 0usize;
    let mut pending: Vec<&str> = Vec::new();
    for message in &request.messages {
        bytes += match message {
            ChatMessage::System { content } | ChatMessage::User { content } => content.len(),
            ChatMessage::Assistant(reply) => {
                pending.clear();
                for call in &reply.tool_calls {
                    if call.id.is_empty() || call.name.is_empty() {
                        return Err(invalid("历史里的工具调用缺少 id 或工具名"));
                    }
                    pending.push(call.id.as_str());
                    bytes += call.name.len() + call.arguments.len();
                }
                reply.content.len()
            }
            ChatMessage::Tool {
                tool_call_id,
                name,
                content,
            } => {
                if !pending.contains(&tool_call_id.as_str()) {
                    return Err(invalid(format!(
                        "工具「{name}」的结果排错了位置：它必须紧跟在发起这次调用的助手消息之后"
                    )));
                }
                pending.retain(|id| *id != tool_call_id.as_str());
                name.len() + content.len()
            }
        };
        if bytes > MAX_REQUEST_BYTES {
            return Err(invalid("这次对话的内容太长了"));
        }
    }
    if let Some(left) = pending.first() {
        return Err(invalid(format!(
            "有工具调用还没有结果（{left}），每项调用都要有对应的结果才能继续"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 适配器共用的小件
// ---------------------------------------------------------------------------

/// 流式响应里逐段到达的工具调用：按 `index` 攒着，id 和 name 都知道的那一刻报 `ToolCallStart`，
/// 参数齐全（或者流结束）时报 `ToolCallReady`。
#[derive(Default)]
pub(crate) struct ToolBuffer {
    order: Vec<u32>,
    calls: std::collections::BTreeMap<u32, PartialToolCall>,
}

#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
    started: bool,
}

impl ToolBuffer {
    pub fn push(
        &mut self,
        index: u32,
        id: Option<&str>,
        name: Option<&str>,
        arguments: &str,
        sink: EventSink<'_>,
    ) {
        if !self.calls.contains_key(&index) {
            self.order.push(index);
        }
        let call = self.calls.entry(index).or_default();
        if let Some(id) = id.filter(|id| !id.is_empty()) {
            call.id = id.to_string();
        }
        if let Some(name) = name.filter(|name| !name.is_empty()) {
            call.name = name.to_string();
        }
        call.arguments.push_str(arguments);
        if !call.started && !call.id.is_empty() && !call.name.is_empty() {
            call.started = true;
            sink(StreamEvent::ToolCallStart {
                index,
                id: call.id.clone(),
                name: call.name.clone(),
            });
        }
    }

    /// 这一项的最终参数（`full` 为空就用在它之前攒下的）。
    pub fn complete(
        &mut self,
        http: &Http,
        index: u32,
        full: Option<&str>,
        sink: EventSink<'_>,
    ) -> Result<(), AppError> {
        let Some(mut call) = self.calls.remove(&index) else {
            return Ok(());
        };
        self.order.retain(|at| *at != index);
        if let Some(full) = full {
            call.arguments = full.to_string();
        }
        self.announce(http, index, &call, sink)
    }

    /// 流结束时把还没收尾的工具调用都收尾（有的渠道发完参数就直接关连接）。
    pub fn finish(&mut self, http: &Http, sink: EventSink<'_>) -> Result<(), AppError> {
        for index in std::mem::take(&mut self.order) {
            if let Some(call) = self.calls.remove(&index) {
                self.announce(http, index, &call, sink)?;
            }
        }
        Ok(())
    }

    fn announce(
        &self,
        http: &Http,
        index: u32,
        call: &PartialToolCall,
        sink: EventSink<'_>,
    ) -> Result<(), AppError> {
        // 不知道工具名的调用没法执行：宁可报错，不交出一个空的
        if call.name.is_empty() {
            return Err(http.bad_shape("工具调用里没有工具名"));
        }
        // 有的渠道不发 Start 所需的信息就直接给了完整调用：这里补一个
        if !call.started {
            sink(StreamEvent::ToolCallStart {
                index,
                id: call.id.clone(),
                name: call.name.clone(),
            });
        }
        sink(StreamEvent::ToolCallReady {
            index,
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
        });
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }
}

/// 读一条 SSE 流，每凑齐一个事件就交给 `on_event`。
pub(crate) async fn sse_stream(
    builder: RequestBuilder<'_>,
    body: &Value,
    sink: EventSink<'_>,
    mut on_event: impl FnMut(SseEvent, EventSink<'_>) -> Result<(), AppError>,
) -> Result<(), AppError> {
    let mut parser = SseParser::new(MAX_SSE_EVENT_BYTES);
    builder
        .stream(body, &["text/event-stream"], |chunk| {
            for event in parser.feed(chunk)? {
                on_event(event, sink)?;
            }
            Ok(())
        })
        .await?;
    for event in parser.finish()? {
        on_event(event, sink)?;
    }
    Ok(())
}

/// 读一条 NDJSON 流（一行一个 JSON），每凑齐一行就交给 `on_line`。
pub(crate) async fn ndjson_stream(
    builder: RequestBuilder<'_>,
    body: &Value,
    sink: EventSink<'_>,
    mut on_line: impl FnMut(&str, EventSink<'_>) -> Result<(), AppError>,
) -> Result<(), AppError> {
    let mut buffer: Vec<u8> = Vec::new();
    // 缓冲里从开头数这么多字节里确定没有换行。每来一段接着上次的地方找，每个字节只看一次：
    // 一行很长、分很多段到达时，不会每来一段就从头再扫一遍
    let mut scanned = 0usize;
    builder
        .stream(
            body,
            &["application/x-ndjson", "application/json"],
            |chunk| {
                buffer.extend_from_slice(chunk);
                loop {
                    let Some(offset) = buffer[scanned..].iter().position(|b| *b == b'\n') else {
                        scanned = buffer.len();
                        break;
                    };
                    let at = scanned + offset;
                    // 先看大小再交出去：刚好超限、又带着换行的完整一行不能从检查的缝里溜过去
                    if at > MAX_SSE_EVENT_BYTES {
                        return Err(oversized_line());
                    }
                    let line: Vec<u8> = buffer.drain(..=at).collect();
                    scanned = 0;
                    let line = String::from_utf8_lossy(&line).into_owned();
                    let line = line.trim_end_matches(['\r', '\n']);
                    if !line.trim().is_empty() {
                        on_line(line, sink)?;
                    }
                }
                if buffer.len() > MAX_SSE_EVENT_BYTES {
                    return Err(oversized_line());
                }
                Ok(())
            },
        )
        .await?;
    let line = String::from_utf8_lossy(&buffer).into_owned();
    let line = line.trim_end_matches(['\r', '\n']);
    if !line.trim().is_empty() {
        on_line(line, sink)?;
    }
    Ok(())
}

/// 一行一直不来换行，缓冲越攒越大：不让一行没完没了的输出把内存吃光。
fn oversized_line() -> AppError {
    AppError::new(
        ErrorCode::ProviderResponse,
        "渠道的流式响应里有一行太大了，已经停止读取",
    )
}

/// 流读到了末尾，却没见到这一协议的收尾标记（`marker` 用来说明它是什么）：多半是连接中途断开，
/// 收到的内容不完整。半截的回答不能当成完整的交上去——它可能带着一个只收到一半的工具调用。
pub(crate) fn cut_short(marker: &str) -> AppError {
    AppError::new(
        ErrorCode::ProviderResponse,
        format!(
            "渠道的响应没有正常收尾就断开了（一直没有收到 {marker}）：这次回答不完整，没有采纳，请重试。\
             反复出现时请检查网络和代理，或者在渠道设置里关掉「流式」"
        ),
    )
}

/// 流式响应里夹带的错误对象（OpenAI 系在 200 的流里也会发 `{"error": …}`）。
/// 消息和 `type` 都是渠道的文字，引用之前都先脱敏。
pub(crate) fn stream_error(http: &Http, error: &Value) -> AppError {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("渠道在流式响应中途报了一个错");
    AppError::with_details(
        ErrorCode::ProviderResponse,
        format!(
            "渠道在响应中途报错：{}",
            http.redactor().excerpt(message, 300)
        ),
        serde_json::json!({ "upstream": error.get("type").and_then(Value::as_str).map(|kind| http.redactor().excerpt(kind, 64)) }),
    )
}

/// 取 JSON 对象里的非负整数。
pub(crate) fn tokens(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::{
        config::Protocol,
        protocol::testing::{
            secrets, secrets_with_header, settings, MockServer, Scripted, HEADER_SECRET, KEY,
        },
        redact::MASK,
    };
    use std::time::Duration;

    /// 与前端来往的几种类型，线上的字段名必须与 src/lib/types.ts 一致：驼峰。
    /// 枚举上的 `rename_all` 只改变体名（也就是标签值），不改字段名——这里把每一个多词的字段都钉住，
    /// 免得哪天又变回 `tool_call_id`，而前端照着 `toolCallId` 去读，读到的只能是 undefined。
    #[test]
    fn the_wire_format_matches_the_frontend_types() {
        let call = ToolCall {
            id: "call_1".to_string(),
            name: "list_tables".to_string(),
            arguments: "{\"limit\":5}".to_string(),
        };
        let wire = serde_json::to_value(ChatMessage::Tool {
            tool_call_id: "call_1".to_string(),
            name: "list_tables".to_string(),
            content: "[]".to_string(),
        })
        .unwrap();
        assert_eq!(
            wire,
            json!({ "role": "tool", "toolCallId": "call_1", "name": "list_tables", "content": "[]" })
        );
        let wire = serde_json::to_value(ChatMessage::Assistant(AssistantContent {
            content: String::new(),
            tool_calls: vec![call.clone()],
        }))
        .unwrap();
        assert_eq!(
            wire,
            json!({
                "role": "assistant",
                "content": "",
                "toolCalls": [{ "id": "call_1", "name": "list_tables", "arguments": "{\"limit\":5}" }]
            })
        );

        let wire = serde_json::to_value(StreamEvent::Finished {
            stop_reason: StopReason::ToolCalls,
        })
        .unwrap();
        assert_eq!(
            wire,
            json!({ "kind": "finished", "stopReason": "tool_calls" })
        );
        let wire = serde_json::to_value(StreamEvent::Finished {
            stop_reason: StopReason::Other("safety".to_string()),
        })
        .unwrap();
        assert_eq!(
            wire,
            json!({ "kind": "finished", "stopReason": { "other": "safety" } })
        );
        let ready = StreamEvent::ToolCallReady {
            index: 0,
            id: "call_1".to_string(),
            name: "list_tables".to_string(),
            arguments: "{\"limit\":5}".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&ready).unwrap(),
            json!({
                "kind": "tool_call_ready",
                "index": 0,
                "id": "call_1",
                "name": "list_tables",
                "arguments": "{\"limit\":5}"
            })
        );

        let mut output = AssistantOutput::default();
        output.apply(&ready);
        output.apply(&StreamEvent::Finished {
            stop_reason: StopReason::ToolCalls,
        });
        assert_eq!(
            serde_json::to_value(&output).unwrap(),
            json!({
                "text": "",
                "reasoning": "",
                "toolCalls": [{ "id": "call_1", "name": "list_tables", "arguments": "{\"limit\":5}" }],
                "usage": null,
                "stopReason": "tool_calls"
            })
        );

        // 前端发来的请求：照 src/lib/types.ts 的写法写一段，整段都读得回来
        let request: ChatRequest = serde_json::from_value(json!({
            "messages": [
                { "role": "system", "content": "你是数据库助手" },
                { "role": "user", "content": "有哪些表" },
                { "role": "assistant", "content": "", "toolCalls": [
                    { "id": "call_1", "name": "list_tables", "arguments": "{}" }
                ] },
                { "role": "tool", "toolCallId": "call_1", "name": "list_tables", "content": "[]" }
            ],
            "tools": [{ "name": "list_tables", "description": "列出表", "parameters": { "type": "object" } }]
        }))
        .unwrap();
        assert_eq!(request.messages.len(), 4);
        assert_eq!(
            request.messages[3],
            ChatMessage::Tool {
                tool_call_id: "call_1".to_string(),
                name: "list_tables".to_string(),
                content: "[]".to_string(),
            }
        );
        assert_eq!(request.tools[0].name, "list_tables");
        assert!(validate_request(&request).is_ok());
    }

    fn tool(name: &str) -> ToolDef {
        ToolDef {
            name: name.to_string(),
            description: "d".to_string(),
            parameters: json!({ "type": "object" }),
        }
    }
    fn user(text: &str) -> ChatMessage {
        ChatMessage::User {
            content: text.to_string(),
        }
    }
    fn call(id: &str, name: &str) -> ChatMessage {
        ChatMessage::Assistant(AssistantContent {
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: id.to_string(),
                name: name.to_string(),
                arguments: "{}".to_string(),
            }],
        })
    }
    fn result(id: &str) -> ChatMessage {
        ChatMessage::Tool {
            tool_call_id: id.to_string(),
            name: "list_tables".to_string(),
            content: "[]".to_string(),
        }
    }
    fn refused(messages: Vec<ChatMessage>, tools: Vec<ToolDef>) -> String {
        validate_request(&ChatRequest { messages, tools })
            .err()
            .map(|err| err.message)
            .expect("这份请求应当被拒绝")
    }

    /// 请求发出去之前的检查：规模有上限；工具的结果必须紧跟在发起它的那条消息后面。
    /// 拼错了的历史发到渠道只会换来一句看不懂的报错，这里提前、用人话说清楚。
    #[test]
    fn requests_are_checked_before_they_are_sent() {
        assert!(refused(Vec::new(), Vec::new()).contains("对话是空的"));
        let crowded: Vec<ChatMessage> = (0..MAX_MESSAGES + 1)
            .map(|i| user(&i.to_string()))
            .collect();
        assert!(refused(crowded, Vec::new()).contains("一次最多发送"));
        let tools: Vec<ToolDef> = (0..MAX_TOOLS + 1).map(|i| tool(&format!("t{i}"))).collect();
        assert!(refused(vec![user("你好")], tools).contains("一次最多提供"));

        // 工具名：空、带空白、带别的符号、太长
        for name in ["", "有 空格", "a/b", "x".repeat(MAX_TOOL_NAME + 1).as_str()] {
            let message = refused(vec![user("你好")], vec![tool(name)]);
            assert!(
                message.contains("工具名") && message.contains("不合法"),
                "{name:?} → {message}"
            );
        }
        let message = refused(vec![user("你好")], vec![tool("same"), tool("same")]);
        assert!(message.contains("重复"), "{message}");

        // 工具的结果必须紧跟在发起这次调用的助手消息后面；每个调用都要有结果
        assert!(refused(vec![user("你好"), result("c1")], Vec::new()).contains("排错了位置"));
        assert!(refused(vec![call("c1", "list_tables")], Vec::new()).contains("还没有结果"));
        let message = refused(
            vec![call("c1", ""), result("c1")],
            vec![tool("list_tables")],
        );
        assert!(message.contains("缺少 id 或工具名"), "{message}");

        // 总字节数
        let huge = vec![user(&"x".repeat(MAX_REQUEST_BYTES + 1))];
        assert!(refused(huge, Vec::new()).contains("太长了"));

        // 合法的一轮：系统提示、用户、一次调用、它的结果
        let fine = ChatRequest {
            messages: vec![
                ChatMessage::System {
                    content: "你是数据库助手".to_string(),
                },
                user("有哪些表"),
                call("c1", "list_tables"),
                result("c1"),
            ],
            tools: vec![tool("list_tables")],
        };
        assert!(validate_request(&fine).is_ok());
    }

    /// 一行一行读的流（Ollama 的格式）里，单独一行也有上限：不让一行没完没了的输出把内存吃光。
    #[tokio::test]
    async fn an_oversized_line_in_a_line_by_line_stream_is_refused() {
        let server = MockServer::start(vec![Scripted::ndjson(vec![(
            Duration::ZERO,
            format!("{}\n", "x".repeat(MAX_SSE_EVENT_BYTES + 1)),
        )])])
        .await;
        let http = Http::quickly(
            &settings(Protocol::Ollama, &server.base_url),
            &secrets(Some(KEY)),
            Duration::from_secs(5),
        )
        .unwrap();
        let mut lines = 0;
        let err = ndjson_stream(
            bearer(
                http.request(crate::ai::http::Method::POST, "/api/chat"),
                &http,
            )
            .unwrap(),
            &json!({ "stream": true }),
            &mut |_| {},
            |_, _| {
                lines += 1;
                Ok(())
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::ProviderResponse);
        assert!(err.message.contains("有一行太大了"), "{}", err.message);
        assert_eq!(lines, 0);
    }

    /// 流里夹带的错误对象：message 与 type 都是渠道的文字，进报错的正文和详情之前都先脱敏。
    #[test]
    fn a_streamed_error_object_is_scrubbed_in_message_and_details() {
        let http = Http::quickly(
            &settings(Protocol::OpenaiChat, "http://127.0.0.1:1"),
            &secrets_with_header(Some(KEY), "X-Tenant", HEADER_SECRET),
            Duration::from_secs(1),
        )
        .unwrap();
        let err = stream_error(
            &http,
            &json!({
                "message": format!("bad key {KEY} for tenant {HEADER_SECRET}"),
                "type": format!("invalid_key_{KEY}_{HEADER_SECRET}"),
            }),
        );
        let text = format!("{err} {}", serde_json::to_string(&err).unwrap_or_default());
        assert_eq!(err.code, ErrorCode::ProviderResponse);
        assert!(
            !text.contains(KEY) && !text.contains(HEADER_SECRET),
            "{text}"
        );
        // 引用的内容确实进了报错（换成打码的样子）
        assert!(
            err.message.contains("bad key") && err.message.contains(MASK),
            "{}",
            err.message
        );
        assert_eq!(
            err.details,
            Some(json!({ "upstream": format!("invalid_key_{MASK}_{MASK}") }))
        );
    }
}
