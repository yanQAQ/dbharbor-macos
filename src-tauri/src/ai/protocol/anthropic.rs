//! Anthropic Messages：Claude 的接口。
//!
//! 和别家不同的地方：系统提示是顶层参数；对话必须用户、模型交替；工具调用的实参是 JSON **对象**
//! 而不是文本；一轮里的多个工具结果要装进同一条用户消息。

use async_trait::async_trait;
use serde_json::{json, Value};

use super::{
    cut_short, extend_unique, model_ids, sse_stream, stream_error, tokens, tool_definition,
    Adapter, ChatMessage, ChatRequest, EventSink, StopReason, StreamEvent, ToolBuffer, MODELS,
};
use crate::{
    ai::{
        config::ProviderSettings,
        http::{Http, Method},
        protocol::Usage,
    },
    error::{AppError, ErrorCode},
};

const PATH: &str = "/messages";
const VERSION: &str = "2023-06-01";

pub(super) struct Anthropic;

#[derive(Default)]
struct Stream {
    tools: ToolBuffer,
    /// 正在读的内容块是什么（按 index）。
    blocks: Vec<String>,
    input_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    stop: Option<StopReason>,
    /// 见到了 `message_stop`。
    ended: bool,
}

#[async_trait]
impl Adapter for Anthropic {
    async fn chat(
        &self,
        http: &Http,
        settings: &ProviderSettings,
        request: &ChatRequest,
        max_output: u64,
        sink: EventSink<'_>,
    ) -> Result<(), AppError> {
        let (system, messages) = split_messages(&request.messages)?;
        let mut body = json!({
            "model": settings.model,
            "max_tokens": max_output,
            "messages": messages,
        });
        if let Some(system) = system {
            body["system"] = json!(system);
        }
        if let Some(temperature) = settings.temperature {
            body["temperature"] = json!(temperature);
        }
        if let Some(top_p) = settings.top_p {
            body["top_p"] = json!(top_p);
        }
        if settings.tools && !request.tools.is_empty() {
            body["tools"] = request
                .tools
                .iter()
                .map(|tool| {
                    let mut definition = tool_definition(tool);
                    // Anthropic 把参数的 JSON Schema 叫 input_schema
                    if let Some(object) = definition.as_object_mut() {
                        let parameters = object.remove("parameters").unwrap_or(Value::Null);
                        object.insert("input_schema".to_string(), parameters);
                    }
                    definition
                })
                .collect::<Vec<_>>()
                .into();
            body["tool_choice"] = json!({ "type": "auto" });
        }
        let builder = auth(http.request(Method::POST, PATH), http)?;
        if settings.stream {
            body["stream"] = json!(true);
            let mut state = Stream::default();
            sse_stream(builder, &body, sink, |event, sink| {
                on_event(http, &mut state, event, sink)
            })
            .await?;
            finish(http, &mut state, sink)?;
        } else {
            let value = builder.send_json(&body).await?;
            whole(http, &value, sink)?;
        }
        Ok(())
    }

    async fn list_models(&self, http: &Http) -> Result<Vec<String>, AppError> {
        // 模型列表分页：每页最多 1000 个，跟着 last_id 往后翻（最多 5 页）
        let mut models = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..5 {
            let path = match &after {
                Some(id) => format!("{MODELS}?limit=1000&after_id={id}"),
                None => format!("{MODELS}?limit=1000"),
            };
            let value = auth(http.request(Method::GET, &path), http)?
                .send_empty()
                .await?;
            extend_unique(&mut models, model_ids(http, &value, "/data", "id", "")?);
            if value.get("has_more").and_then(Value::as_bool) == Some(true) {
                after = value
                    .get("last_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if after.is_none() {
                    break;
                }
            } else {
                break;
            }
        }
        Ok(models)
    }
}

/// 密钥放 `x-api-key`，版本号是必需的。
fn auth<'a>(
    builder: crate::ai::http::RequestBuilder<'a>,
    http: &'a Http,
) -> Result<crate::ai::http::RequestBuilder<'a>, AppError> {
    let builder = builder.header("anthropic-version", VERSION)?;
    match http.api_key() {
        Some(key) => builder.header("x-api-key", key),
        None => Ok(builder),
    }
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

/// 系统提示抽出来放顶层；其余消息整理成用户、模型交替的形式。
///
/// 同一方的连续消息并成一条：工具结果（在 Anthropic 里属于用户一侧）和紧跟着的用户追问装进同一条，
/// 免得渠道拒收"两条连着的用户消息"。
fn split_messages(list: &[ChatMessage]) -> Result<(Option<String>, Vec<Value>), AppError> {
    let system: Vec<&str> = list
        .iter()
        .filter_map(|message| match message {
            ChatMessage::System { content } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    let system = (!system.is_empty()).then(|| system.join("\n\n"));

    let mut messages: Vec<Value> = Vec::new();
    for message in list {
        let (role, blocks): (&str, Vec<Value>) = match message {
            ChatMessage::System { .. } => continue,
            ChatMessage::User { content } => {
                ("user", vec![json!({ "type": "text", "text": content })])
            }
            ChatMessage::Assistant(reply) => {
                let mut blocks = Vec::new();
                if !reply.content.is_empty() {
                    blocks.push(json!({ "type": "text", "text": reply.content }));
                }
                for call in &reply.tool_calls {
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": arguments_object(&call.arguments)?,
                    }));
                }
                ("assistant", blocks)
            }
            ChatMessage::Tool {
                tool_call_id,
                content,
                ..
            } => (
                "user",
                vec![json!({
                    "type": "tool_result",
                    "tool_use_id": tool_call_id,
                    "content": content,
                })],
            ),
        };
        match messages.last_mut() {
            // 同一方连着说话：内容块接在后面
            Some(last) if last["role"] == role => {
                last["content"]
                    .as_array_mut()
                    .expect("content 总是数组")
                    .extend(blocks);
            }
            _ => messages.push(json!({ "role": role, "content": blocks })),
        }
    }
    match messages.first() {
        Some(first) if first["role"] == "assistant" => {
            return Err(invalid(
                "Anthropic 协议要求对话从用户的消息开始：请在最前面加一句用户的话",
            ));
        }
        None => return Err(invalid("对话里没有用户的消息")),
        _ => {}
    }
    Ok((system, messages))
}

/// 工具实参在这个协议里是 JSON 对象。
fn arguments_object(arguments: &str) -> Result<Value, AppError> {
    let value: Value =
        serde_json::from_str(arguments).map_err(|_| invalid("工具调用的实参不是合法的 JSON"))?;
    match value {
        Value::Object(_) => Ok(value),
        _ => Err(invalid("工具调用的实参必须是一个 JSON 对象")),
    }
}

fn stop_reason(raw: &str) -> Option<StopReason> {
    Some(match raw {
        "end_turn" | "stop_sequence" | "pause_turn" => StopReason::Stop,
        "tool_use" => StopReason::ToolCalls,
        "max_tokens" => StopReason::Length,
        "refusal" => StopReason::ContentFilter,
        other => StopReason::Other(other.to_string()),
    })
}

fn usage_of(usage: &Value) -> Option<Usage> {
    Some(Usage {
        input_tokens: tokens(usage, "input_tokens")?,
        output_tokens: tokens(usage, "output_tokens")?,
        reasoning_tokens: None,
        cached_input_tokens: tokens(usage, "cache_read_input_tokens"),
    })
}

fn on_event(
    http: &Http,
    state: &mut Stream,
    event: crate::ai::sse::SseEvent,
    sink: EventSink<'_>,
) -> Result<(), AppError> {
    let data: Value =
        serde_json::from_str(&event.data).map_err(|_| http.bad_shape("流式事件不是 JSON"))?;
    let index = || {
        u32::try_from(data.get("index").and_then(Value::as_u64).unwrap_or(0)).unwrap_or(u32::MAX)
    };
    match event.event.as_deref() {
        Some("message_start") => {
            if let Some(usage) = data.pointer("/message/usage").and_then(usage_of) {
                state.input_tokens = Some(usage.input_tokens);
                state.cached_input_tokens = usage.cached_input_tokens;
            }
        }
        Some("content_block_start") => {
            let block = &data["content_block"];
            let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
            state.blocks.push(kind.to_string());
            if kind == "tool_use" {
                state.tools.push(
                    index(),
                    block.get("id").and_then(Value::as_str),
                    block.get("name").and_then(Value::as_str),
                    "",
                    sink,
                );
            }
        }
        Some("content_block_delta") => {
            let delta = &data["delta"];
            match delta.get("type").and_then(Value::as_str) {
                Some("text_delta") => {
                    if let Some(text) = delta.get("text").and_then(Value::as_str) {
                        sink(StreamEvent::TextDelta {
                            text: text.to_string(),
                        });
                    }
                }
                Some("thinking_delta") => {
                    if let Some(text) = delta.get("thinking").and_then(Value::as_str) {
                        sink(StreamEvent::ReasoningDelta {
                            text: text.to_string(),
                        });
                    }
                }
                // 工具实参是一小段一小段 JSON 文本给的
                Some("input_json_delta") => {
                    state.tools.push(
                        index(),
                        None,
                        None,
                        delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        sink,
                    );
                }
                _ => {}
            }
        }
        Some("content_block_stop") => {
            let block = usize::try_from(index()).unwrap_or(usize::MAX);
            if state
                .blocks
                .get(block)
                .is_some_and(|kind| kind == "tool_use")
            {
                state.tools.complete(http, index(), None, sink)?;
            }
        }
        Some("message_delta") => {
            if let Some(stop) = data
                .pointer("/delta/stop_reason")
                .and_then(Value::as_str)
                .and_then(stop_reason)
            {
                state.stop = Some(stop);
            }
            if let Some(output) = data.pointer("/usage/output_tokens").and_then(Value::as_u64) {
                state.output_tokens = Some(output);
            }
        }
        Some("error") => return Err(stream_error(http, &data["error"])),
        // `ping` 是保活；`message_stop` 只表示流结束（收尾在读完之后统一做）
        Some("ping") => {}
        Some("message_stop") => state.ended = true,
        // 没写事件名的数据：有的网关不带 event 行，错误对象照样得认出来
        None if data.get("error").is_some_and(Value::is_object) => {
            return Err(stream_error(http, &data["error"]));
        }
        None => {}
        Some(other) => {
            return Err(http.bad_shape(&format!("不认识的事件 {other}")));
        }
    }
    Ok(())
}

fn finish(http: &Http, state: &mut Stream, sink: EventSink<'_>) -> Result<(), AppError> {
    if !state.ended {
        return Err(cut_short("message_stop"));
    }
    // 缓冲在收尾时清空了，所以先看收尾前有没有工具调用
    let had_tools = !state.tools.is_empty();
    state.tools.finish(http, sink)?;
    // 用量在流的开头和结尾分两次给：两头都到了才报
    if let (Some(input_tokens), Some(output_tokens)) = (state.input_tokens, state.output_tokens) {
        sink(StreamEvent::Usage {
            usage: Usage {
                input_tokens,
                output_tokens,
                reasoning_tokens: None,
                cached_input_tokens: state.cached_input_tokens,
            },
        });
    }
    let stop = state.stop.take().unwrap_or(if had_tools {
        StopReason::ToolCalls
    } else {
        StopReason::Stop
    });
    sink(StreamEvent::Finished { stop_reason: stop });
    Ok(())
}

fn whole(http: &Http, value: &Value, sink: EventSink<'_>) -> Result<(), AppError> {
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        return Err(stream_error(http, error));
    }
    let blocks = value
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| http.bad_shape("响应里没有 content"))?;
    for (index, block) in blocks.iter().enumerate() {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    sink(StreamEvent::TextDelta {
                        text: text.to_string(),
                    });
                }
            }
            Some("thinking") => {
                if let Some(text) = block.get("thinking").and_then(Value::as_str) {
                    sink(StreamEvent::ReasoningDelta {
                        text: text.to_string(),
                    });
                }
            }
            Some("tool_use") => {
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| http.bad_shape("工具调用里没有工具名"))?;
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let arguments = block.get("input").map(Value::to_string).unwrap_or_default();
                sink(StreamEvent::ToolCallStart {
                    index: index as u32,
                    id: id.clone(),
                    name: name.to_string(),
                });
                sink(StreamEvent::ToolCallReady {
                    index: index as u32,
                    id,
                    name: name.to_string(),
                    arguments,
                });
            }
            _ => {}
        }
    }
    if let Some(usage) = value.get("usage").and_then(usage_of) {
        sink(StreamEvent::Usage { usage });
    }
    let stop = value
        .get("stop_reason")
        .and_then(Value::as_str)
        .and_then(stop_reason);
    // 工具调用是整块给的，不经缓冲：有它、渠道又没说为什么停，就按"要调用工具"处理
    let had_tools = blocks
        .iter()
        .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"));
    finish(
        http,
        &mut Stream {
            stop: stop.or(had_tools.then_some(StopReason::ToolCalls)),
            ended: true,
            ..Stream::default()
        },
        sink,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::{
        config::Protocol,
        protocol::{testing::*, validate_request, AssistantContent, ToolCall, ToolDef},
    };

    const WHOLE: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[{"type":"thinking","thinking":"先想"},{"type":"text","text":"我来查一下。"},{"type":"tool_use","id":"toolu_a","name":"count_customers","input":{"limit":10}},{"type":"tool_use","id":"toolu_b","name":"list_tables","input":{}}],"stop_reason":"tool_use","usage":{"input_tokens":25,"output_tokens":30,"cache_read_input_tokens":1000}}"#;

    fn body(events: &[(&str, &str)]) -> String {
        events
            .iter()
            .map(|(name, data)| format!("event: {name}\ndata: {data}\n\n"))
            .collect()
    }

    fn sse(events: &[(&str, &str)]) -> Scripted {
        Scripted::text(200, "text/event-stream", body(events))
    }

    const STREAM: &[(&str, &str)] = &[
        (
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":25,"cache_read_input_tokens":1000,"output_tokens":1}}}"#,
        ),
        ("ping", r#"{"type":"ping"}"#),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"我来"}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"查一下。"}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"想一想"}}"#,
        ),
        (
            "content_block_stop",
            r#"{"type":"content_block_stop","index":0}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_a","name":"count_customers","input":{}}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"limit\":"}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"10}"}}"#,
        ),
        (
            "content_block_stop",
            r#"{"type":"content_block_stop","index":1}"#,
        ),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":30}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ];

    #[tokio::test]
    async fn a_whole_reply_with_thinking_and_tool_uses() {
        let exchange = chat(
            Protocol::Anthropic,
            vec![Scripted::json(WHOLE)],
            |settings| settings.stream = false,
            &secrets(Some(KEY)),
            &simple_request(),
            1024,
        )
        .await;
        let output = exchange.ok();
        assert_eq!(output.text, "我来查一下。");
        assert_eq!(output.reasoning, "先想");
        assert_eq!(
            output.tool_calls,
            [
                ToolCall {
                    id: "toolu_a".to_string(),
                    name: "count_customers".to_string(),
                    arguments: "{\"limit\":10}".to_string(),
                },
                ToolCall {
                    id: "toolu_b".to_string(),
                    name: "list_tables".to_string(),
                    arguments: "{}".to_string(),
                },
            ]
        );
        assert_eq!(
            output.usage,
            Some(Usage {
                input_tokens: 25,
                output_tokens: 30,
                reasoning_tokens: None,
                cached_input_tokens: Some(1000),
            })
        );
        assert_eq!(output.stop_reason, Some(StopReason::ToolCalls));

        let request = exchange.server.last();
        assert_eq!(
            (request.method.as_str(), request.target.as_str()),
            ("POST", "/messages")
        );
        assert_eq!(request.header("x-api-key"), Some(KEY));
        assert_eq!(request.header("anthropic-version"), Some(VERSION));
        assert!(
            request.header("authorization").is_none(),
            "Anthropic 不用 Bearer"
        );
        let body = request.json();
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["max_tokens"], 1024);
        assert_eq!(body["system"], "你是数据库助手");
        assert_eq!(
            body["messages"],
            json!([{"role": "user", "content": [{"type": "text", "text": "数一下有多少客户"}]}])
        );
        assert!(body.get("stream").is_none() && body.get("tools").is_none());
    }

    #[tokio::test]
    async fn a_streamed_reply_stitches_tool_arguments() {
        let exchange = chat(
            Protocol::Anthropic,
            vec![sse(STREAM)],
            |settings| settings.stream = true,
            &secrets(Some(KEY)),
            &simple_request(),
            1024,
        )
        .await;
        let output = exchange.ok();
        assert_eq!(output.text, "我来查一下。");
        assert_eq!(output.reasoning, "想一想");
        assert_eq!(output.tool_calls.len(), 1);
        assert_eq!(output.tool_calls[0].id, "toolu_a");
        assert_eq!(output.tool_calls[0].arguments, "{\"limit\":10}");
        assert_eq!(
            output.usage,
            Some(Usage {
                input_tokens: 25,
                output_tokens: 30,
                reasoning_tokens: None,
                cached_input_tokens: Some(1000),
            })
        );
        assert_eq!(output.stop_reason, Some(StopReason::ToolCalls));
        assert_eq!(
            exchange.events,
            [
                StreamEvent::TextDelta {
                    text: "我来".to_string()
                },
                StreamEvent::TextDelta {
                    text: "查一下。".to_string()
                },
                StreamEvent::ReasoningDelta {
                    text: "想一想".to_string()
                },
                StreamEvent::ToolCallStart {
                    index: 1,
                    id: "toolu_a".to_string(),
                    name: "count_customers".to_string()
                },
                StreamEvent::ToolCallReady {
                    index: 1,
                    id: "toolu_a".to_string(),
                    name: "count_customers".to_string(),
                    arguments: "{\"limit\":10}".to_string()
                },
                StreamEvent::Usage {
                    usage: Usage {
                        input_tokens: 25,
                        output_tokens: 30,
                        reasoning_tokens: None,
                        cached_input_tokens: Some(1000)
                    }
                },
                StreamEvent::Finished {
                    stop_reason: StopReason::ToolCalls
                },
            ]
        );
        assert_eq!(exchange.server.last().json()["stream"], true);
    }

    #[tokio::test]
    async fn other_stop_reasons_and_an_error_event() {
        for (reason, expected) in [
            ("end_turn", StopReason::Stop),
            ("max_tokens", StopReason::Length),
            ("refusal", StopReason::ContentFilter),
            ("new_one", StopReason::Other("new_one".to_string())),
        ] {
            let delta = format!(
                r#"{{"type":"message_delta","delta":{{"stop_reason":"{reason}"}},"usage":{{"output_tokens":9}}}}"#
            );
            let events = [
                (
                    "message_start",
                    r#"{"type":"message_start","message":{"usage":{"input_tokens":5,"output_tokens":1}}}"#,
                ),
                ("message_delta", delta.as_str()),
                ("message_stop", r#"{"type":"message_stop"}"#),
            ];
            let exchange = chat(
                Protocol::Anthropic,
                vec![sse(&events)],
                |_| {},
                &secrets(Some(KEY)),
                &simple_request(),
                16,
            )
            .await;
            let output = exchange.ok();
            assert_eq!(output.stop_reason, Some(expected), "{reason}");
            // 用量在流的开头和结尾分两次给，两头都到了才报
            assert_eq!(
                output
                    .usage
                    .map(|usage| usage.input_tokens + usage.output_tokens),
                Some(14),
                "{reason}"
            );
        }

        // 流里只有开头的用量、没有 stop_reason，但收到了 message_stop：按"说完了"处理
        let events = [
            (
                "message_start",
                r#"{"type":"message_start","message":{"usage":{"input_tokens":5,"output_tokens":1}}}"#,
            ),
            ("message_stop", r#"{"type":"message_stop"}"#),
        ];
        let exchange = chat(
            Protocol::Anthropic,
            vec![sse(&events)],
            |_| {},
            &secrets(Some(KEY)),
            &simple_request(),
            16,
        )
        .await;
        assert_eq!(exchange.ok().stop_reason, Some(StopReason::Stop));
        assert!(exchange.ok().usage.is_none(), "没等到结尾的用量");

        // error 事件
        let events = [(
            "error",
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded. key=mock_value"}}"#,
        )];
        let exchange = chat(
            Protocol::Anthropic,
            vec![sse(&events)],
            |_| {},
            &secrets(Some(KEY)),
            &simple_request(),
            16,
        )
        .await;
        let err = exchange.err();
        assert_eq!(err.code, ErrorCode::ProviderResponse);
        assert!(
            err.message.contains("Overloaded") && !error_text(err).contains(KEY),
            "{}",
            err.message
        );
    }

    #[tokio::test]
    async fn messages_are_alternated_and_grouped() {
        let mut request = simple_request();
        request.tools.push(ToolDef {
            name: "count_customers".to_string(),
            description: "数客户".to_string(),
            parameters: json!({"type": "object"}),
        });
        request
            .messages
            .push(ChatMessage::Assistant(AssistantContent {
                content: "我去数。".to_string(),
                tool_calls: vec![
                    ToolCall {
                        id: "toolu_a".to_string(),
                        name: "count_customers".to_string(),
                        arguments: "{\"limit\":10}".to_string(),
                    },
                    ToolCall {
                        id: "toolu_b".to_string(),
                        name: "list_tables".to_string(),
                        arguments: "{}".to_string(),
                    },
                ],
            }));
        request.messages.push(ChatMessage::Tool {
            tool_call_id: "toolu_a".to_string(),
            name: "count_customers".to_string(),
            content: "40".to_string(),
        });
        request.messages.push(ChatMessage::Tool {
            tool_call_id: "toolu_b".to_string(),
            name: "list_tables".to_string(),
            content: "customers, orders".to_string(),
        });
        // 工具结果之后用户追问：Anthropic 要求用户、模型交替，所以它得并进装工具结果的那条用户消息
        request.messages.push(ChatMessage::User {
            content: "再多说点".to_string(),
        });
        assert!(validate_request(&request).is_ok());

        let exchange = chat(
            Protocol::Anthropic,
            vec![Scripted::json(WHOLE)],
            |settings| {
                settings.stream = false;
                settings.top_p = Some(0.95);
            },
            &secrets(Some(KEY)),
            &request,
            64,
        )
        .await;
        exchange.ok();
        let body = exchange.server.last().json();
        assert_eq!(body["system"], "你是数据库助手");
        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": [{"type": "text", "text": "数一下有多少客户"}]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "我去数。"},
                    {"type": "tool_use", "id": "toolu_a", "name": "count_customers", "input": {"limit": 10}},
                    {"type": "tool_use", "id": "toolu_b", "name": "list_tables", "input": {}},
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_a", "content": "40"},
                    {"type": "tool_result", "tool_use_id": "toolu_b", "content": "customers, orders"},
                    {"type": "text", "text": "再多说点"},
                ]},
            ])
        );
        assert_eq!(
            body["tools"],
            json!([{
                "name": "count_customers",
                "description": "数客户",
                "input_schema": {"type": "object"},
            }])
        );
        assert_eq!(body["tool_choice"], json!({"type": "auto"}));
        assert_eq!(body["top_p"], 0.95);
        assert_eq!(body["max_tokens"], 64);
    }

    #[tokio::test]
    async fn histories_this_protocol_cannot_express_are_refused_before_sending() {
        // 以助手消息开头的对话：Anthropic 不收
        let starts_with_assistant = ChatRequest {
            messages: vec![
                ChatMessage::Assistant(AssistantContent {
                    content: "你好".to_string(),
                    tool_calls: Vec::new(),
                }),
                ChatMessage::User {
                    content: "你好".to_string(),
                },
            ],
            tools: Vec::new(),
        };
        assert!(
            validate_request(&starts_with_assistant).is_ok(),
            "统一表示允许，由适配器按协议拒绝"
        );
        let exchange = chat(
            Protocol::Anthropic,
            vec![Scripted::json(WHOLE)],
            |settings| settings.stream = false,
            &secrets(Some(KEY)),
            &starts_with_assistant,
            16,
        )
        .await;
        let err = exchange.err();
        assert_eq!(err.code, ErrorCode::Validation, "{}", err.message);
        assert!(err.message.contains("用户的消息开始"), "{}", err.message);
        assert!(exchange.server.requests().is_empty(), "不该发出去");

        // 工具实参不是 JSON 对象
        let odd = ChatRequest {
            messages: vec![
                ChatMessage::User {
                    content: "你好".to_string(),
                },
                ChatMessage::Assistant(AssistantContent {
                    content: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "call_x".to_string(),
                        name: "count_customers".to_string(),
                        arguments: "[1, 2]".to_string(),
                    }],
                }),
                ChatMessage::Tool {
                    tool_call_id: "call_x".to_string(),
                    name: "count_customers".to_string(),
                    content: "ok".to_string(),
                },
            ],
            tools: Vec::new(),
        };
        let exchange = chat(
            Protocol::Anthropic,
            vec![Scripted::json(WHOLE)],
            |settings| settings.stream = false,
            &secrets(Some(KEY)),
            &odd,
            16,
        )
        .await;
        let err = exchange.err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(err.message.contains("JSON 对象"), "{}", err.message);
        assert!(exchange.server.requests().is_empty());
    }

    #[tokio::test]
    async fn the_model_listing_follows_pages() {
        let server = MockServer::start(vec![
            Scripted::json(r#"{"data":[{"id":"claude-a","type":"model"}],"has_more":true,"first_id":"claude-a","last_id":"claude-a"}"#),
            Scripted::json(r#"{"data":[{"id":"claude-b","type":"model"},{"id":"claude-a"}],"has_more":false}"#),
        ])
        .await;
        let config = settings(Protocol::Anthropic, &server.base_url);
        let http = Http::quickly(
            &config,
            &secrets(Some(KEY)),
            std::time::Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(
            Anthropic.list_models(&http).await.unwrap(),
            ["claude-a", "claude-b"]
        );
        let requests = server.requests();
        assert_eq!(requests[0].target, "/models?limit=1000");
        assert_eq!(requests[1].target, "/models?limit=1000&after_id=claude-a");
        assert!(requests
            .iter()
            .all(|request| request.header("x-api-key") == Some(KEY)));
    }

    #[tokio::test]
    async fn a_stream_that_never_reaches_message_stop_is_not_a_complete_reply() {
        // 正文说完了、工具块都说完了，只差最后的 message_stop：一样不算
        let unfinished = [
            body(&STREAM[..7]),
            // 工具实参只收到半截
            body(&STREAM[..9]),
            body(&STREAM[..12]),
        ];
        let unfinished: Vec<&str> = unfinished.iter().map(String::as_str).collect();
        assert_a_cut_off_stream_is_an_error(Protocol::Anthropic, &unfinished).await;

        // 工具块读完的那一刻 ToolCallReady 就发出去了（事件是边收边报的）：
        // 所以上层只能等整次请求成功返回之后再照着事件行事
        let exchange = chat(
            Protocol::Anthropic,
            vec![Scripted::sse(vec![(
                std::time::Duration::ZERO,
                unfinished[2],
            )])],
            |_| {},
            &secrets(Some(KEY)),
            &simple_request(),
            16,
        )
        .await;
        assert!(exchange.err().message.contains("没有正常收尾"));
        assert!(exchange
            .events
            .iter()
            .any(|event| matches!(event, StreamEvent::ToolCallReady { .. })));
    }

    #[tokio::test]
    async fn the_same_rules_hold_for_every_protocol() {
        assert_status_errors(Protocol::Anthropic, "/messages").await;
        assert_the_key_never_leaks(Protocol::Anthropic).await;
        assert_transport_failures(Protocol::Anthropic).await;
        assert_the_key_travels_only_where_it_belongs(Protocol::Anthropic).await;
    }
}
