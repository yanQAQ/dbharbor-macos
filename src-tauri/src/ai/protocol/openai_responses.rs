//! OpenAI Responses：OpenAI 现在的主接口。推理模型（o 系、gpt-5）只认它——它们不再接受
//! Chat Completions 的 `max_tokens`，输出上限在这里叫 `max_output_tokens`。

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
    },
    error::{AppError, ErrorCode},
};

const PATH: &str = "/responses";

pub(super) struct OpenaiResponses;

#[derive(Default)]
struct Stream {
    tools: ToolBuffer,
    stop: Option<StopReason>,
    saw_tool_call: bool,
    /// 见到了收尾事件（`response.completed` / `incomplete` / `failed`）。
    ended: bool,
}

#[async_trait]
impl Adapter for OpenaiResponses {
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
            "input": input(&request.messages),
            "max_output_tokens": max_output,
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
                // Responses 的工具定义是平铺的：type 和名字、说明、参数在同一层
                .map(|tool| tool_with_type(tool, "function"))
                .collect::<Vec<_>>()
                .into();
            body["tool_choice"] = json!("auto");
        }
        let builder = bearer(http.request(Method::POST, PATH), http)?;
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
        let value = bearer(http.request(Method::GET, super::MODELS), http)?
            .send_empty()
            .await?;
        model_ids(http, &value, "/data", "id", "")
    }
}

/// 工具定义加上 `type`，其余字段平铺。
fn tool_with_type(tool: &crate::ai::protocol::ToolDef, kind: &str) -> Value {
    let mut definition = tool_definition(tool);
    if let Some(object) = definition.as_object_mut() {
        object.insert("type".to_string(), json!(kind));
    }
    definition
}

/// 统一表示翻成 Responses 的输入项。系统提示、工具调用、工具结果各是一种条目。
fn input(list: &[ChatMessage]) -> Vec<Value> {
    list.iter()
        .flat_map(|message| match message {
            ChatMessage::System { content } => {
                vec![json!({ "role": "system", "content": content })]
            }
            ChatMessage::User { content } => vec![json!({
                "role": "user",
                "content": [{ "type": "input_text", "text": content }],
            })],
            ChatMessage::Assistant(reply) => {
                let mut items = Vec::new();
                if !reply.content.is_empty() {
                    items.push(json!({
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": reply.content }],
                    }));
                }
                items.extend(reply.tool_calls.iter().map(|call| {
                    json!({
                        "type": "function_call",
                        "call_id": call.id,
                        "name": call.name,
                        "arguments": call.arguments,
                    })
                }));
                items
            }
            ChatMessage::Tool {
                tool_call_id,
                content,
                ..
            } => vec![json!({
                "type": "function_call_output",
                "call_id": tool_call_id,
                "output": content,
            })],
        })
        .collect()
}

fn usage_of(response: &Value) -> Option<Usage> {
    let usage = response.get("usage")?;
    Some(Usage {
        input_tokens: tokens(usage, "input_tokens")?,
        output_tokens: tokens(usage, "output_tokens")?,
        reasoning_tokens: usage
            .pointer("/output_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64),
        cached_input_tokens: usage
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(Value::as_u64),
    })
}

/// `completed` / `incomplete` 事件的收尾：读用量，判断为什么停。
fn settle(
    http: &Http,
    state: &mut Stream,
    response: &Value,
    sink: EventSink<'_>,
) -> Result<(), AppError> {
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        return Err(stream_error(http, error));
    }
    // 失败的响应不一定带着错误对象：没有也一样是失败，不能当成"说完了"
    if response.get("status").and_then(Value::as_str) == Some("failed") {
        return Err(AppError::new(
            ErrorCode::ProviderResponse,
            "渠道报告这次响应失败了（response.failed），但没有说明原因。请稍后重试",
        ));
    }
    if let Some(usage) = usage_of(response) {
        sink(StreamEvent::Usage { usage });
    }
    // 只有"没说完"会改写结论；正常结束保留调用方已有的判断（比如"有工具调用"）
    if response.get("status").and_then(Value::as_str) == Some("incomplete") {
        state.stop = Some(
            match response
                .pointer("/incomplete_details/reason")
                .and_then(Value::as_str)
            {
                Some("max_output_tokens") => StopReason::Length,
                other => StopReason::Other(other.unwrap_or("incomplete").to_string()),
            },
        );
    }
    Ok(())
}

fn on_event(
    http: &Http,
    state: &mut Stream,
    event: crate::ai::sse::SseEvent,
    sink: EventSink<'_>,
) -> Result<(), AppError> {
    let value: Value =
        serde_json::from_str(&event.data).map_err(|_| http.bad_shape("流式事件不是 JSON"))?;
    let index_of = || {
        u32::try_from(
            value
                .get("output_index")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        )
        .unwrap_or(u32::MAX)
    };
    // 不带 type 的错误对象（有的网关只发一个 error）
    if value.get("type").is_none() && value.get("error").is_some_and(Value::is_object) {
        return Err(stream_error(http, &value["error"]));
    }
    match value.get("type").and_then(Value::as_str) {
        Some("response.output_text.delta") => {
            if let Some(text) = value.get("delta").and_then(Value::as_str) {
                sink(StreamEvent::TextDelta {
                    text: text.to_string(),
                });
            }
        }
        // 推理模型的思考摘要
        Some("response.reasoning_summary_text.delta") | Some("response.reasoning_text.delta") => {
            if let Some(text) = value.get("delta").and_then(Value::as_str) {
                sink(StreamEvent::ReasoningDelta {
                    text: text.to_string(),
                });
            }
        }
        Some("response.output_item.added")
            if value.pointer("/item/type").and_then(Value::as_str) == Some("function_call") =>
        {
            let item = &value["item"];
            state.saw_tool_call = true;
            state.tools.push(
                index_of(),
                item.get("call_id").and_then(Value::as_str),
                item.get("name").and_then(Value::as_str),
                "",
                sink,
            );
        }
        Some("response.function_call_arguments.delta") => {
            state.tools.push(
                index_of(),
                None,
                None,
                value.get("delta").and_then(Value::as_str).unwrap_or(""),
                sink,
            );
        }
        Some("response.function_call_arguments.done") => {
            state.tools.complete(
                http,
                index_of(),
                value.get("arguments").and_then(Value::as_str),
                sink,
            )?;
        }
        Some("response.completed") | Some("response.incomplete") | Some("response.failed") => {
            state.ended = true;
            settle(http, state, &value["response"], sink)?;
        }
        Some("error") => return Err(stream_error(http, &value["error"])),
        _ => {}
    }
    Ok(())
}

fn finish(http: &Http, state: &mut Stream, sink: EventSink<'_>) -> Result<(), AppError> {
    if !state.ended {
        return Err(cut_short("response.completed"));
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

fn whole(http: &Http, value: &Value, sink: EventSink<'_>) -> Result<(), AppError> {
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        return Err(stream_error(http, error));
    }
    let items = value
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(|| http.bad_shape("响应里没有 output"))?;
    for (index, item) in items.iter().enumerate() {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                for part in item
                    .pointer("/content")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        sink(StreamEvent::TextDelta {
                            text: text.to_string(),
                        });
                    }
                }
            }
            Some("reasoning") => {
                for text in item
                    .pointer("/summary")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                {
                    if let Some(text) = text.get("text").and_then(Value::as_str) {
                        sink(StreamEvent::ReasoningDelta {
                            text: text.to_string(),
                        });
                    }
                }
            }
            Some("function_call") => {
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| http.bad_shape("工具调用里没有工具名"))?;
                let id = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let arguments = item.get("arguments").and_then(Value::as_str).unwrap_or("");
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
            _ => {}
        }
    }
    // 有工具调用而渠道没说为什么停：按"要调用工具"处理
    let saw_tool_call = items
        .iter()
        .any(|item| item.get("type").and_then(Value::as_str) == Some("function_call"));
    let mut state = Stream {
        stop: saw_tool_call.then_some(StopReason::ToolCalls),
        ended: true,
        ..Stream::default()
    };
    settle(http, &mut state, value, sink)?;
    finish(http, &mut state, sink)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::{
        config::Protocol,
        protocol::{testing::*, validate_request, AssistantContent, ToolCall, ToolDef},
    };
    use std::time::Duration;

    const WHOLE: &str = r#"{"id":"resp_1","model":"gpt-5","status":"completed","output":[{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"想一想"}]},{"type":"message","id":"msg_1","role":"assistant","status":"completed","content":[{"type":"output_text","text":"一共 40 个客户。","annotations":[]}]},{"type":"function_call","id":"fc_1","call_id":"call_a","name":"count_customers","arguments":"{\"limit\":10}","status":"completed"}],"usage":{"input_tokens":30,"output_tokens":14,"total_tokens":44,"input_tokens_details":{"cached_tokens":8},"output_tokens_details":{"reasoning_tokens":5}}}"#;

    #[tokio::test]
    async fn a_whole_reply_with_reasoning_and_a_tool_call() {
        let exchange = chat(
            Protocol::OpenaiResponses,
            vec![Scripted::json(WHOLE)],
            |settings| settings.stream = false,
            &secrets(Some(KEY)),
            &simple_request(),
            1024,
        )
        .await;
        let output = exchange.ok();
        assert_eq!(output.text, "一共 40 个客户。");
        assert_eq!(output.reasoning, "想一想");
        assert_eq!(
            output.usage,
            Some(Usage {
                input_tokens: 30,
                output_tokens: 14,
                reasoning_tokens: Some(5),
                cached_input_tokens: Some(8),
            })
        );
        assert_eq!(
            output.tool_calls,
            [ToolCall {
                id: "call_a".to_string(),
                name: "count_customers".to_string(),
                arguments: "{\"limit\":10}".to_string(),
            }]
        );
        assert_eq!(output.stop_reason, Some(StopReason::ToolCalls));
        assert!(matches!(
            exchange.events.last(),
            Some(StreamEvent::Finished { .. })
        ));

        let request = exchange.server.last();
        assert_eq!(
            (request.method.as_str(), request.target.as_str()),
            ("POST", "/responses")
        );
        assert_eq!(
            request.header("authorization"),
            Some(format!("Bearer {KEY}").as_str())
        );
        let body = request.json();
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["max_output_tokens"], 1024);
        assert!(body.get("stream").is_none());
        assert_eq!(
            body["input"],
            json!([
                {"role": "system", "content": "你是数据库助手"},
                {"role": "user", "content": [{"type": "input_text", "text": "数一下有多少客户"}]},
            ])
        );
    }

    #[tokio::test]
    async fn a_streamed_reply_carries_reasoning_text_and_a_tool_call() {
        let events = [
            r#"data: {"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}"#,
            r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[]}}"#,
            r#"data: {"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"delta":"想一想"}"#,
            r#"data: {"type":"response.output_text.delta","item_id":"msg_1","output_index":1,"delta":"一共"}"#,
            r#"data: {"type":"response.output_text.delta","item_id":"msg_1","output_index":1,"delta":" 40 个客户。"}"#,
            r#"data: {"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","id":"fc_1","call_id":"call_a","name":"count_customers","arguments":""}}"#,
            r#"data: {"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":2,"delta":"{\"limit\":"}"#,
            r#"data: {"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":2,"delta":"10}"}"#,
            r#"data: {"type":"response.function_call_arguments.done","item_id":"fc_1","output_index":2,"arguments":"{\"limit\":10}"}"#,
            r#"data: {"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[],"usage":{"input_tokens":30,"output_tokens":14,"total_tokens":44}}}"#,
        ];
        let body = events
            .iter()
            .map(|event| format!("{event}\n\n"))
            .collect::<String>();
        let exchange = chat(
            Protocol::OpenaiResponses,
            vec![Scripted::text(200, "text/event-stream", body)],
            |settings| settings.stream = true,
            &secrets(Some(KEY)),
            &simple_request(),
            1024,
        )
        .await;
        let output = exchange.ok();
        assert_eq!(output.text, "一共 40 个客户。");
        assert_eq!(output.reasoning, "想一想");
        assert_eq!(output.tool_calls.len(), 1);
        assert_eq!(output.tool_calls[0].id, "call_a");
        assert_eq!(output.tool_calls[0].arguments, "{\"limit\":10}");
        assert_eq!(output.stop_reason, Some(StopReason::ToolCalls));
        assert_eq!(
            exchange.events,
            [
                StreamEvent::ReasoningDelta {
                    text: "想一想".to_string()
                },
                StreamEvent::TextDelta {
                    text: "一共".to_string()
                },
                StreamEvent::TextDelta {
                    text: " 40 个客户。".to_string()
                },
                StreamEvent::ToolCallStart {
                    index: 2,
                    id: "call_a".to_string(),
                    name: "count_customers".to_string()
                },
                StreamEvent::ToolCallReady {
                    index: 2,
                    id: "call_a".to_string(),
                    name: "count_customers".to_string(),
                    arguments: "{\"limit\":10}".to_string()
                },
                StreamEvent::Usage {
                    usage: Usage {
                        input_tokens: 30,
                        output_tokens: 14,
                        ..Usage::default()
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
    async fn running_out_of_output_room_length_and_errors_mid_stream() {
        let cut = r#"data: {"type":"response.output_text.delta","output_index":0,"delta":"说到一半"}

data: {"type":"response.incomplete","response":{"id":"r","status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":3,"output_tokens":8}}}

"#;
        let exchange = chat(
            Protocol::OpenaiResponses,
            vec![Scripted::text(200, "text/event-stream", cut)],
            |_| {},
            &secrets(Some(KEY)),
            &simple_request(),
            8,
        )
        .await;
        let output = exchange.ok();
        assert_eq!(output.text, "说到一半");
        assert_eq!(output.stop_reason, Some(StopReason::Length));
        assert_eq!(
            output
                .usage
                .map(|usage| usage.input_tokens + usage.output_tokens),
            Some(11)
        );

        // 流里夹着错误对象
        let broken = r#"data: {"type":"error","error":{"type":"invalid_request_error","message":"No such model. Your key is mock_value"}}

"#;
        let exchange = chat(
            Protocol::OpenaiResponses,
            vec![Scripted::text(200, "text/event-stream", broken)],
            |_| {},
            &secrets(Some(KEY)),
            &simple_request(),
            8,
        )
        .await;
        let err = exchange.err();
        assert_eq!(
            err.code,
            crate::error::ErrorCode::ProviderResponse,
            "{}",
            err.message
        );
        assert!(err.message.contains("No such model"), "{}", err.message);
        assert!(!error_text(err).contains(KEY));

        // 非流式的 failed
        let failed = r#"{"id":"r","status":"failed","output":[],"error":{"code":"server_error","message":"boom"}}"#;
        let exchange = chat(
            Protocol::OpenaiResponses,
            vec![Scripted::json(failed)],
            |settings| settings.stream = false,
            &secrets(Some(KEY)),
            &simple_request(),
            8,
        )
        .await;
        let err = exchange.err();
        assert_eq!(err.code, crate::error::ErrorCode::ProviderResponse);
        assert!(err.message.contains("boom"), "{}", err.message);

        // 报告失败、却不带错误对象：整段的和流式的都一样，不能当成"说完了"
        let whole_failed = Scripted::json(r#"{"id":"r","status":"failed","output":[]}"#);
        let stream_failed = Scripted::sse(vec![(
            Duration::ZERO,
            "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"r\",\"status\":\"failed\"}}\n\n",
        )]);
        for (script, streaming) in [(whole_failed, false), (stream_failed, true)] {
            let exchange = chat(
                Protocol::OpenaiResponses,
                vec![script],
                |settings| settings.stream = streaming,
                &secrets(Some(KEY)),
                &simple_request(),
                8,
            )
            .await;
            let err = exchange.err();
            assert_eq!(err.code, crate::error::ErrorCode::ProviderResponse);
            assert!(err.message.contains("失败"), "{}", err.message);
            assert!(!exchange
                .events
                .iter()
                .any(|event| matches!(event, StreamEvent::Finished { .. })));
        }
    }

    #[tokio::test]
    async fn a_stream_that_never_says_it_is_completed_is_not_a_complete_reply() {
        let text_only = r#"data: {"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"delta":"一共 40 个"}

"#;
        // 工具调用只收到半截参数
        let half_tool_call = r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_a","name":"count_customers","arguments":""}}

data: {"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":0,"delta":"{\"limit\":"}

"#;
        let mut unfinished = vec![text_only.to_string(), half_tool_call.to_string()];
        // 参数给全了、但没有收尾事件：仍然不算
        unfinished.push(format!(
            "{half_tool_call}data: {{\"type\":\"response.function_call_arguments.done\",\"item_id\":\"fc_1\",\"output_index\":0,\"arguments\":\"{{\\\"limit\\\":10}}\"}}\n\n"
        ));
        let unfinished: Vec<&str> = unfinished.iter().map(String::as_str).collect();
        assert_a_cut_off_stream_is_an_error(Protocol::OpenaiResponses, &unfinished).await;

        // incomplete 也算收尾（输出上限到了）：按"没说完"交上去
        let exchange = chat(
            Protocol::OpenaiResponses,
            vec![Scripted::text(
                200,
                "text/event-stream",
                format!(
                    "{text_only}data: {{\"type\":\"response.incomplete\",\"response\":{{\"status\":\"incomplete\",\
                     \"incomplete_details\":{{\"reason\":\"max_output_tokens\"}}}}}}\n\n"
                ),
            )],
            |_| {},
            &secrets(Some(KEY)),
            &simple_request(),
            8,
        )
        .await;
        assert_eq!(exchange.ok().stop_reason, Some(StopReason::Length));
    }

    #[tokio::test]
    async fn history_and_tools_are_encoded_the_responses_way() {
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
            Protocol::OpenaiResponses,
            vec![Scripted::json(WHOLE)],
            |settings| {
                settings.stream = false;
                settings.temperature = Some(1.0);
            },
            &secrets(Some(KEY)),
            &request,
            64,
        )
        .await;
        exchange.ok();
        let body = exchange.server.last().json();
        let input = body["input"].as_array().unwrap();
        assert_eq!(
            Value::Array(input[2..5].to_vec()),
            json!([
                {"role": "assistant", "content": [{"type": "output_text", "text": "我去数。"}]},
                {"type": "function_call", "call_id": "call_a", "name": "count_customers", "arguments": "{\"limit\":10}"},
                {"type": "function_call_output", "call_id": "call_a", "output": "40"},
            ])
        );
        assert_eq!(
            body["tools"],
            json!([{
                "type": "function",
                "name": "count_customers",
                "description": "数客户",
                "parameters": {"type": "object"},
            }])
        );
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["temperature"], 1.0);
        assert_eq!(body["max_output_tokens"], 64);
        assert!(body.get("top_p").is_none());
    }

    #[tokio::test]
    async fn models_come_from_the_same_listing_as_chat_completions() {
        let server = MockServer::start(vec![Scripted::json(
            r#"{"object":"list","data":[{"id":"gpt-5"},{"id":"gpt-5-mini"}]}"#,
        )])
        .await;
        let config = settings(Protocol::OpenaiResponses, &server.base_url);
        let http = Http::quickly(&config, &secrets(Some(KEY)), Duration::from_secs(5)).unwrap();
        assert_eq!(
            OpenaiResponses.list_models(&http).await.unwrap(),
            ["gpt-5", "gpt-5-mini"]
        );
        assert_eq!(exchange_target(&server), "/models");
    }

    fn exchange_target(server: &MockServer) -> String {
        server.last().target
    }

    #[tokio::test]
    async fn bodies_that_do_not_look_like_this_protocol_are_reported() {
        let exchange = chat(
            Protocol::OpenaiResponses,
            vec![Scripted::json(r#"{"output_text":"没有 output"}"#)],
            |settings| settings.stream = false,
            &secrets(Some(KEY)),
            &simple_request(),
            8,
        )
        .await;
        let err = exchange.err();
        assert!(
            err.message.contains("不符合 OpenAI Responses 协议") && err.message.contains("output"),
            "{}",
            err.message
        );

        let nameless = r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c"}}

data: {"type":"response.completed","response":{"status":"completed"}}

"#;
        let exchange = chat(
            Protocol::OpenaiResponses,
            vec![Scripted::text(200, "text/event-stream", nameless)],
            |_| {},
            &secrets(Some(KEY)),
            &simple_request(),
            8,
        )
        .await;
        assert!(
            exchange.err().message.contains("工具名"),
            "{}",
            exchange.err().message
        );
    }

    #[tokio::test]
    async fn the_same_rules_hold_for_every_protocol() {
        assert_status_errors(Protocol::OpenaiResponses, "/responses").await;
        assert_the_key_never_leaks(Protocol::OpenaiResponses).await;
        assert_transport_failures(Protocol::OpenaiResponses).await;
        assert_the_key_travels_only_where_it_belongs(Protocol::OpenaiResponses).await;
    }
}
