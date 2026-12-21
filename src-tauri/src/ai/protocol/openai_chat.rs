//! OpenAI Chat Completions：OpenAI 的 `/v1/chat/completions`，也是绝大多数"OpenAI 兼容"渠道
//! （智谱、DeepSeek、通义、Moonshot、OpenRouter、SiliconFlow、vLLM、LM Studio……）说的方言。
//!
//! 输出上限用 `max_tokens`：兼容渠道几乎都认它。OpenAI 自家的新模型（o 系、gpt-5）不再认
//! `max_tokens`，要用它们请选 OpenAI Responses 协议。

use async_trait::async_trait;
use serde_json::{json, Value};

use super::{
    bearer, cut_short, model_ids, sse_stream, stream_error, tokens, tool_definition, Adapter,
    ChatMessage, ChatRequest, EventSink, StopReason, StreamEvent, ToolBuffer,
};
use crate::{
    ai::{
        config::ProviderSettings,
        http::{Http, Method},
        protocol::Usage,
        sse::SseEvent,
    },
    error::AppError,
};

const CHAT: &str = "/chat/completions";

pub(super) struct OpenaiChat;

/// 流式响应读到哪里了。
#[derive(Default)]
struct Stream {
    tools: ToolBuffer,
    stop: Option<StopReason>,
    saw_tool_call: bool,
    /// 见到了收尾标记（`finish_reason` 或者 `[DONE]`）。
    ended: bool,
}

#[async_trait]
impl Adapter for OpenaiChat {
    async fn chat(
        &self,
        http: &Http,
        settings: &ProviderSettings,
        request: &ChatRequest,
        max_output: u64,
        sink: EventSink<'_>,
    ) -> Result<(), AppError> {
        let mut body = json!({
            "model": settings.model,
            "messages": messages(&request.messages),
            "max_tokens": max_output,
        });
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
                .map(|tool| json!({ "type": "function", "function": tool_definition(tool) }))
                .collect::<Vec<_>>()
                .into();
            body["tool_choice"] = json!("auto");
        }
        let builder = bearer(http.request(Method::POST, CHAT), http)?;
        if settings.stream {
            body["stream"] = json!(true);
            // 最后一个块里带上用量；不这么要的话渠道不报 token 数
            body["stream_options"] = json!({ "include_usage": true });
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
        let value = bearer(http.request(Method::GET, super::MODELS), http)?
            .send_empty()
            .await?;
        model_ids(http, &value, "/data", "id", "")
    }
}

/// 统一表示翻成 OpenAI 的消息格式。
fn messages(list: &[ChatMessage]) -> Vec<Value> {
    list.iter()
        .map(|message| match message {
            ChatMessage::System { content } => json!({ "role": "system", "content": content }),
            ChatMessage::User { content } => json!({ "role": "user", "content": content }),
            ChatMessage::Assistant(reply) => {
                let mut value = json!({ "role": "assistant", "content": reply.content });
                if !reply.tool_calls.is_empty() {
                    value["tool_calls"] = reply
                        .tool_calls
                        .iter()
                        .map(|call| {
                            json!({
                                "id": call.id,
                                "type": "function",
                                "function": { "name": call.name, "arguments": call.arguments },
                            })
                        })
                        .collect();
                }
                value
            }
            ChatMessage::Tool {
                tool_call_id,
                content,
                ..
            } => json!({ "role": "tool", "tool_call_id": tool_call_id, "content": content }),
        })
        .collect()
}

/// 内容可以是字符串，也可以是一段一段的 `{ type: "text", text }`：两种都读。
pub(super) fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect(),
        _ => String::new(),
    }
}

/// 推理模型给出的思考过程：DeepSeek 叫 `reasoning_content`，OpenRouter 叫 `reasoning`。
fn reasoning_of(value: &Value) -> String {
    value
        .get("reasoning_content")
        .or_else(|| value.get("reasoning"))
        .map(text_of)
        .unwrap_or_default()
}

fn stop_reason(raw: &str) -> Option<StopReason> {
    Some(match raw {
        "stop" => StopReason::Stop,
        "tool_calls" | "function_call" => StopReason::ToolCalls,
        "length" => StopReason::Length,
        "content_filter" => StopReason::ContentFilter,
        other => StopReason::Other(other.to_string()),
    })
}

fn usage_of(value: &Value) -> Option<Usage> {
    Some(Usage {
        input_tokens: tokens(value, "prompt_tokens")?,
        output_tokens: tokens(value, "completion_tokens")?,
        reasoning_tokens: value
            .pointer("/completion_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64),
        cached_input_tokens: value
            .pointer("/prompt_tokens_details/cached_tokens")
            .and_then(Value::as_u64),
    })
}

/// 工具调用的 id：有的兼容渠道不发，按位置补一个。
fn call_id(call: &Value, index: usize) -> String {
    call.get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("call_{index}"))
}

fn on_event(
    http: &Http,
    state: &mut Stream,
    event: SseEvent,
    sink: EventSink<'_>,
) -> Result<(), AppError> {
    if event.data.trim() == "[DONE]" {
        state.ended = true;
        return Ok(());
    }
    let value: Value =
        serde_json::from_str(&event.data).map_err(|_| http.bad_shape("流式事件不是 JSON"))?;
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        return Err(stream_error(http, error));
    }
    if let Some(usage) = value.get("usage").and_then(usage_of) {
        sink(StreamEvent::Usage { usage });
    }
    let choices = value
        .get("choices")
        .and_then(Value::as_array)
        .ok_or_else(|| http.bad_shape("流式事件里没有 choices"))?;
    for choice in choices {
        // 只带用量的末尾块没有 delta
        let Some(delta) = choice.get("delta") else {
            continue;
        };
        let text = text_of(&delta["content"]);
        if !text.is_empty() {
            sink(StreamEvent::TextDelta { text });
        }
        let reasoning = reasoning_of(delta);
        if !reasoning.is_empty() {
            sink(StreamEvent::ReasoningDelta { text: reasoning });
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (at, call) in calls.iter().enumerate() {
                let index = call
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|index| u32::try_from(index).ok())
                    .unwrap_or(at as u32);
                state.tools.push(
                    index,
                    call.get("id").and_then(Value::as_str),
                    call.pointer("/function/name").and_then(Value::as_str),
                    call.pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    sink,
                );
                state.saw_tool_call = true;
            }
        }
        if let Some(stop) = choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .and_then(stop_reason)
        {
            state.stop = Some(stop);
            state.ended = true;
        }
    }
    Ok(())
}

/// 流的最后：没收尾就断掉的流不交上去；把还没收尾的工具调用收尾，再报告为什么停。
fn finish(http: &Http, state: &mut Stream, sink: EventSink<'_>) -> Result<(), AppError> {
    if !state.ended {
        return Err(cut_short("finish_reason 或 [DONE]"));
    }
    state.tools.finish(http, sink)?;
    let stop = state.stop.take().unwrap_or(if state.saw_tool_call {
        StopReason::ToolCalls
    } else {
        StopReason::Stop
    });
    sink(StreamEvent::Finished { stop_reason: stop });
    Ok(())
}

/// 非流式的响应：按同一套事件一次发出。
fn whole(http: &Http, value: &Value, sink: EventSink<'_>) -> Result<(), AppError> {
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        return Err(stream_error(http, error));
    }
    let message = value
        .pointer("/choices/0/message")
        .ok_or_else(|| http.bad_shape("响应里没有 choices[0].message"))?;
    let text = text_of(&message["content"]);
    if !text.is_empty() {
        sink(StreamEvent::TextDelta { text });
    }
    let reasoning = reasoning_of(message);
    if !reasoning.is_empty() {
        sink(StreamEvent::ReasoningDelta { text: reasoning });
    }
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (index, call) in calls.iter().enumerate() {
            let id = call_id(call, index);
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .ok_or_else(|| http.bad_shape("工具调用里没有工具名"))?;
            let arguments = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("");
            sink(StreamEvent::ToolCallStart {
                index: index as u32,
                id: id.clone(),
                name: name.to_string(),
            });
            sink(StreamEvent::ToolCallReady {
                index: index as u32,
                id,
                name: name.to_string(),
                arguments: arguments.to_string(),
            });
        }
    }
    if let Some(usage) = value.get("usage").and_then(usage_of) {
        sink(StreamEvent::Usage { usage });
    }
    let stop = value
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .and_then(stop_reason);
    finish(
        http,
        &mut Stream {
            stop,
            saw_tool_call: message["tool_calls"]
                .as_array()
                .is_some_and(|calls| !calls.is_empty()),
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
    use std::time::Duration;

    const WHOLE: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"一共 40 个客户。"},"finish_reason":"stop"}],"usage":{"prompt_tokens":21,"completion_tokens":9,"total_tokens":30}}"#;

    fn text_events(exchange: &Exchanged) -> Vec<String> {
        exchange
            .events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::TextDelta { text } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_whole_reply_is_delivered_as_events() {
        let exchange = chat(
            Protocol::OpenaiChat,
            vec![Scripted::json(WHOLE)],
            |settings| settings.stream = false,
            &secrets(Some(KEY)),
            &simple_request(),
            256,
        )
        .await;
        let output = exchange.ok();
        assert_eq!(output.text, "一共 40 个客户。");
        assert!(output.tool_calls.is_empty() && output.reasoning.is_empty());
        assert_eq!(
            output.usage,
            Some(Usage {
                input_tokens: 21,
                output_tokens: 9,
                ..Usage::default()
            })
        );
        assert_eq!(output.stop_reason, Some(StopReason::Stop));
        assert!(matches!(
            exchange.events.as_slice(),
            [
                StreamEvent::TextDelta { .. },
                StreamEvent::Usage { .. },
                StreamEvent::Finished { .. }
            ]
        ));

        // 发出去的请求
        let request = exchange.server.last();
        assert_eq!(request.method, "POST");
        assert_eq!(request.target, "/chat/completions");
        assert_eq!(
            request.header("authorization"),
            Some(format!("Bearer {KEY}").as_str())
        );
        assert_eq!(request.header("content-type"), Some("application/json"));
        let body = request.json();
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["max_tokens"], 256);
        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": "你是数据库助手"},
                {"role": "user", "content": "数一下有多少客户"},
            ])
        );
        assert!(body.get("stream").is_none(), "非流式不发 stream：{body}");
        assert!(body.get("tools").is_none() && body.get("tool_choice").is_none());
        assert!(body.get("temperature").is_none() && body.get("top_p").is_none());
    }

    #[tokio::test]
    async fn a_streamed_reply_arrives_piece_by_piece() {
        let chunks = vec![
            (Duration::ZERO, "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"一共\"},\"finish_reason\":null}]}\n\n"),
            (Duration::from_millis(300), "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\" 40 个\"},\"finish_reason\":null}]}\n\n"),
            (Duration::from_millis(300), ": keep-alive\n\n"),
            (Duration::from_millis(300), "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":21,\"completion_tokens\":9,\"total_tokens\":30,\"prompt_tokens_details\":{\"cached_tokens\":5}}}\n\ndata: [DONE]\n\n"),
        ];
        let exchange = chat(
            Protocol::OpenaiChat,
            vec![Scripted::sse(chunks)],
            |settings| settings.stream = true,
            &secrets(Some(KEY)),
            &simple_request(),
            256,
        )
        .await;
        let output = exchange.ok();
        assert_eq!(output.text, "一共 40 个");
        assert_eq!(
            output.usage,
            Some(Usage {
                input_tokens: 21,
                output_tokens: 9,
                cached_input_tokens: Some(5),
                ..Usage::default()
            })
        );
        assert_eq!(text_events(&exchange), ["一共", " 40 个"]);

        // 文本是一段一段到的，不是攒到最后一起给：第二段比第一段至少晚 200 ms
        let first = exchange
            .timed
            .iter()
            .find(|(event, _)| matches!(event, StreamEvent::TextDelta { .. }))
            .unwrap()
            .1;
        let second = exchange
            .timed
            .iter()
            .filter(|(event, _)| matches!(event, StreamEvent::TextDelta { .. }))
            .nth(1)
            .unwrap()
            .1;
        assert!(
            second.duration_since(first) >= Duration::from_millis(200),
            "第二段应当在第一段之后才到"
        );
        assert!(matches!(
            exchange.events.last(),
            Some(StreamEvent::Finished {
                stop_reason: StopReason::Stop
            })
        ));

        let body = exchange.server.last().json();
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
    }

    #[tokio::test]
    async fn streamed_tool_calls_are_stitched_back_together() {
        let chunks = vec![
            (Duration::ZERO, "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"我来查一下。\",\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"count_customers\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n"),
            // 第二个工具调用插进来；参数是半截半截给的
            (Duration::ZERO, "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"limit\\\":\"}},{\"index\":1,\"id\":\"call_b\",\"type\":\"function\",\"function\":{\"name\":\"list_tables\",\"arguments\":\"{\\\"schema\\\":\"}}]},\"finish_reason\":null}]}\n\n"),
            // 两个调用的参数交叉着到
            (Duration::ZERO, "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"function\":{\"arguments\":\"\\\"public\\\"}\"}},{\"index\":0,\"function\":{\"arguments\":\" 10}\"}}]},\"finish_reason\":null}]}\n\n"),
            (Duration::ZERO, "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n"),
        ];
        let exchange = chat(
            Protocol::OpenaiChat,
            vec![Scripted::sse(chunks)],
            |_| {},
            &secrets(Some(KEY)),
            &simple_request(),
            256,
        )
        .await;
        let output = exchange.ok();
        assert_eq!(output.text, "我来查一下。");
        assert_eq!(output.stop_reason, Some(StopReason::ToolCalls));
        assert!(output.usage.is_none(), "渠道没报用量");
        assert_eq!(
            output.tool_calls,
            [
                ToolCall {
                    id: "call_a".to_string(),
                    name: "count_customers".to_string(),
                    arguments: "{\"limit\": 10}".to_string(),
                },
                ToolCall {
                    id: "call_b".to_string(),
                    name: "list_tables".to_string(),
                    arguments: "{\"schema\":\"public\"}".to_string(),
                },
            ]
        );
        assert_eq!(
            exchange.events,
            [
                StreamEvent::TextDelta {
                    text: "我来查一下。".to_string()
                },
                StreamEvent::ToolCallStart {
                    index: 0,
                    id: "call_a".to_string(),
                    name: "count_customers".to_string()
                },
                StreamEvent::ToolCallStart {
                    index: 1,
                    id: "call_b".to_string(),
                    name: "list_tables".to_string()
                },
                StreamEvent::ToolCallReady {
                    index: 0,
                    id: "call_a".to_string(),
                    name: "count_customers".to_string(),
                    arguments: "{\"limit\": 10}".to_string()
                },
                StreamEvent::ToolCallReady {
                    index: 1,
                    id: "call_b".to_string(),
                    name: "list_tables".to_string(),
                    arguments: "{\"schema\":\"public\"}".to_string()
                },
                StreamEvent::Finished {
                    stop_reason: StopReason::ToolCalls
                },
            ]
        );
    }

    #[tokio::test]
    async fn whole_tool_calls_reasoning_and_cached_counts() {
        let body = r#"{"choices":[{"index":0,"message":{"role":"assistant","content":null,"reasoning_content":"先数客户","tool_calls":[{"id":"call_a","type":"function","function":{"name":"count_customers","arguments":"{\"limit\":10}"}},{"type":"function","function":{"name":"list_tables","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":50,"completion_tokens":12,"completion_tokens_details":{"reasoning_tokens":7},"prompt_tokens_details":{"cached_tokens":40}}}"#;
        let exchange = chat(
            Protocol::OpenaiChat,
            vec![Scripted::json(body)],
            |settings| settings.stream = false,
            &secrets(Some(KEY)),
            &simple_request(),
            256,
        )
        .await;
        let output = exchange.ok();
        assert_eq!(output.reasoning, "先数客户");
        assert!(output.text.is_empty());
        assert_eq!(
            output.usage,
            Some(Usage {
                input_tokens: 50,
                output_tokens: 12,
                reasoning_tokens: Some(7),
                cached_input_tokens: Some(40),
            })
        );
        // 没发 id 的调用按位置补一个
        assert_eq!(output.tool_calls[1].id, "call_1");
        assert_eq!(output.tool_calls[1].name, "list_tables");
        assert_eq!(output.tool_calls[1].arguments, "{}");
        assert_eq!(
            exchange
                .events
                .iter()
                .filter(|event| matches!(event, StreamEvent::ToolCallReady { .. }))
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn reasoning_and_parted_content_are_read() {
        let chunks = vec![
            (Duration::ZERO, "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"先想一下\"}}]}\n\n"),
            // 有的渠道把正文装成一段一段的
            (Duration::ZERO, "data: {\"choices\":[{\"delta\":{\"content\":[{\"type\":\"text\",\"text\":\"答案\"}]}}]}\n\n"),
            // OpenRouter 把思考过程叫 reasoning
            (Duration::ZERO, "data: {\"choices\":[{\"delta\":{\"reasoning\":\"再想想\"}}]}\n\ndata: [DONE]\n\n"),
        ];
        let exchange = chat(
            Protocol::OpenaiChat,
            vec![Scripted::sse(chunks)],
            |_| {},
            &secrets(Some(KEY)),
            &simple_request(),
            256,
        )
        .await;
        let output = exchange.ok();
        assert_eq!(output.text, "答案");
        assert_eq!(output.reasoning, "先想一下再想想");
        // 渠道没说为什么停（只发了 [DONE]）、也没有工具调用：按"说完了"处理
        assert_eq!(output.stop_reason, Some(StopReason::Stop));
        assert_eq!(text_events(&exchange), ["答案"]);
    }

    #[tokio::test]
    async fn history_and_tools_are_encoded_the_openai_way() {
        let mut request = simple_request();
        request.tools.push(ToolDef {
            name: "count_customers".to_string(),
            description: "数客户".to_string(),
            parameters: json!({"type": "object", "properties": {"limit": {"type": "integer"}}}),
        });
        request
            .messages
            .push(ChatMessage::Assistant(AssistantContent {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call_a".to_string(),
                    name: "count_customers".to_string(),
                    arguments: "{\"limit\":10}".to_string(),
                }],
            }));
        request.messages.push(ChatMessage::Tool {
            tool_call_id: "call_a".to_string(),
            name: "count_customers".to_string(),
            content: "40".to_string(),
        });
        assert!(validate_request(&request).is_ok());

        let exchange = chat(
            Protocol::OpenaiChat,
            vec![Scripted::json(WHOLE)],
            |settings| {
                settings.stream = false;
                settings.temperature = Some(0.2);
                settings.top_p = Some(0.9);
            },
            &secrets(Some(KEY)),
            &request,
            128,
        )
        .await;
        exchange.ok();
        let body = exchange.server.last().json();
        assert_eq!(
            body["messages"][2],
            json!({
                "role": "assistant", "content": "",
                "tool_calls": [{"id": "call_a", "type": "function", "function": {"name": "count_customers", "arguments": "{\"limit\":10}"}}]
            })
        );
        assert_eq!(
            body["messages"][3],
            json!({"role": "tool", "tool_call_id": "call_a", "content": "40"})
        );
        assert_eq!(
            body["tools"],
            json!([{"type": "function", "function": {
                "name": "count_customers", "description": "数客户",
                "parameters": {"type": "object", "properties": {"limit": {"type": "integer"}}}
            }}])
        );
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["temperature"], 0.2);
        assert_eq!(body["top_p"], 0.9);
        assert_eq!(body["max_tokens"], 128);

        // 关掉"工具调用"之后，工具定义不发给渠道
        let exchange = chat(
            Protocol::OpenaiChat,
            vec![Scripted::json(WHOLE)],
            |settings| {
                settings.stream = false;
                settings.tools = false;
            },
            &secrets(Some(KEY)),
            &request,
            128,
        )
        .await;
        exchange.ok();
        let body = exchange.server.last().json();
        assert!(
            body.get("tools").is_none() && body.get("tool_choice").is_none(),
            "{body}"
        );
    }

    #[tokio::test]
    async fn custom_headers_and_a_missing_key() {
        let exchange = chat(
            Protocol::OpenaiChat,
            vec![Scripted::json(WHOLE)],
            |settings| settings.stream = false,
            &secrets_with_header(None, "X-Tenant", HEADER_SECRET),
            &simple_request(),
            256,
        )
        .await;
        exchange.ok();
        let request = exchange.server.last();
        assert!(
            request.header("authorization").is_none(),
            "没配密钥就不带 Authorization"
        );
        assert_eq!(request.header("x-tenant"), Some(HEADER_SECRET));
        assert_eq!(
            request.header("user-agent"),
            Some(concat!("DBHarbor/", env!("CARGO_PKG_VERSION")))
        );
    }

    #[tokio::test]
    async fn models_are_listed_with_the_key() {
        let server = MockServer::start(vec![Scripted::json(
            r#"{"object":"list","data":[{"id":"gpt-4o","object":"model"},{"id":"gpt-4o-mini","object":"model"},{"id":"gpt-4o"}]}"#,
        )])
        .await;
        let config = settings(Protocol::OpenaiChat, &server.base_url);
        let http = Http::quickly(&config, &secrets(Some(KEY)), Duration::from_secs(5)).unwrap();
        let models = OpenaiChat.list_models(&http).await.unwrap();
        assert_eq!(models, ["gpt-4o", "gpt-4o-mini"], "保持渠道的次序、去重");
        let request = server.last();
        assert_eq!(
            (request.method.as_str(), request.target.as_str()),
            ("GET", "/models")
        );
        assert_eq!(
            request.header("authorization"),
            Some(format!("Bearer {KEY}").as_str())
        );
        assert!(request.body.is_empty());

        // 列表接口的样子不对
        let server = MockServer::start(vec![Scripted::json(r#"{"models":[]}"#)]).await;
        let config = settings(Protocol::OpenaiChat, &server.base_url);
        let http = Http::quickly(&config, &secrets(Some(KEY)), Duration::from_secs(5)).unwrap();
        let err = OpenaiChat.list_models(&http).await.unwrap_err();
        assert_eq!(err.code, crate::error::ErrorCode::ProviderResponse);
        assert!(err.message.contains("不符合"), "{}", err.message);
    }

    #[tokio::test]
    async fn bodies_that_do_not_look_like_this_protocol_are_reported() {
        // 非流式
        for (script, needle) in [
            (Scripted::json(r#"{"ok":true}"#), "choices[0].message"),
            (Scripted::status(200, ""), "不是 JSON"),
            (
                Scripted::json(
                    r#"{"choices":[{"message":{"tool_calls":[{"id":"c","type":"function","function":{"arguments":"{}"}}]}}]}"#,
                ),
                "工具名",
            ),
        ] {
            let exchange = chat(
                Protocol::OpenaiChat,
                vec![script],
                |settings| settings.stream = false,
                &secrets(Some(KEY)),
                &simple_request(),
                256,
            )
            .await;
            let err = exchange.err();
            assert_eq!(
                err.code,
                crate::error::ErrorCode::ProviderResponse,
                "{}",
                err.message
            );
            assert!(
                err.message.contains("不符合 OpenAI Chat Completions 协议"),
                "{}",
                err.message
            );
            assert!(err.message.contains(needle), "{}", err.message);
        }
        // 流式
        let no_choices = "data: {\"object\":\"chunk\"}\n\n";
        let nameless = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{}\"}}]}}]}\n\ndata: [DONE]\n\n";
        for (chunks, needle) in [
            (vec![(Duration::ZERO, no_choices)], "choices"),
            (vec![(Duration::ZERO, nameless)], "工具名"),
        ] {
            let exchange = chat(
                Protocol::OpenaiChat,
                vec![Scripted::sse(chunks)],
                |settings| settings.stream = true,
                &secrets(Some(KEY)),
                &simple_request(),
                256,
            )
            .await;
            let err = exchange.err();
            assert_eq!(
                err.code,
                crate::error::ErrorCode::ProviderResponse,
                "{}",
                err.message
            );
            assert!(
                err.message.contains("不符合 OpenAI Chat Completions 协议"),
                "{}",
                err.message
            );
            assert!(err.message.contains(needle), "{}", err.message);
        }
    }

    #[tokio::test]
    async fn a_stream_that_never_says_it_is_finished_is_not_a_complete_reply() {
        let text_only = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"一共 40 个\"},\"finish_reason\":null}]}\n\n";
        // 工具调用只收到半截参数
        let half_tool_call = "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"count_customers\",\"arguments\":\"{\\\"limit\\\":\"}}]},\"finish_reason\":null}]}\n\n";
        assert_a_cut_off_stream_is_an_error(Protocol::OpenaiChat, &[text_only, half_tool_call])
            .await;

        // 出错之前收到的文字留在累加器里；只收到半截参数的工具调用没有被交出去
        let exchange = chat(
            Protocol::OpenaiChat,
            vec![Scripted::sse(vec![(Duration::ZERO, half_tool_call)])],
            |_| {},
            &secrets(Some(KEY)),
            &simple_request(),
            256,
        )
        .await;
        exchange.err();
        assert!(
            exchange.partial.tool_calls.is_empty(),
            "{:?}",
            exchange.partial
        );
        assert!(
            !exchange
                .events
                .iter()
                .any(|event| matches!(event, StreamEvent::ToolCallReady { .. })),
            "半截的工具调用不能报成可以执行的：{:?}",
            exchange.events
        );

        // 两个收尾标记见到任何一个都算正常收尾：有的兼容渠道不发 [DONE]
        for tail in [
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ] {
            let body = format!("{text_only}{tail}");
            let exchange = chat(
                Protocol::OpenaiChat,
                vec![Scripted::sse(vec![(Duration::ZERO, body.as_str())])],
                |_| {},
                &secrets(Some(KEY)),
                &simple_request(),
                256,
            )
            .await;
            assert_eq!(exchange.ok().text, "一共 40 个");
            assert!(matches!(
                exchange.events.last(),
                Some(StreamEvent::Finished { .. })
            ));
        }
    }

    #[tokio::test]
    async fn the_same_rules_hold_for_every_protocol() {
        assert_status_errors(Protocol::OpenaiChat, "/chat/completions").await;
        assert_the_key_never_leaks(Protocol::OpenaiChat).await;
        assert_transport_failures(Protocol::OpenaiChat).await;
        assert_the_key_travels_only_where_it_belongs(Protocol::OpenaiChat).await;
    }
}
