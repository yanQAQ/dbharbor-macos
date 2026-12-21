//! Ollama 的原生接口（`/api/chat`）：本机跑的开源模型，流式响应是一行一个 JSON。
//!
//! 没有密钥也能用（本机的 Ollama 不校验）；前面挂了带鉴权的代理时，密钥按 `Authorization: Bearer` 发。
//! 工具调用和实参一次整块给到，没有 id，实参是 JSON 对象。

use async_trait::async_trait;
use serde_json::{json, Value};

use super::{
    bearer, cut_short, model_ids, ndjson_stream, Adapter, ChatMessage, ChatRequest, EventSink,
    StopReason, StreamEvent,
};
use crate::{
    ai::{
        config::ProviderSettings,
        http::{Http, Method},
        protocol::Usage,
    },
    error::{AppError, ErrorCode},
};

const CHAT: &str = "/api/chat";
const TAGS: &str = "/api/tags";

pub(super) struct Ollama;

#[async_trait]
impl Adapter for Ollama {
    async fn chat(
        &self,
        http: &Http,
        settings: &ProviderSettings,
        request: &ChatRequest,
        max_output: u64,
        sink: EventSink<'_>,
    ) -> Result<(), AppError> {
        let mut options = json!({ "num_predict": max_output });
        if let Some(temperature) = settings.temperature {
            options["temperature"] = json!(temperature);
        }
        if let Some(top_p) = settings.top_p {
            options["top_p"] = json!(top_p);
        }
        let mut body = json!({
            "model": settings.model,
            "messages": messages(&request.messages)?,
            "options": options,
        });
        if settings.tools && !request.tools.is_empty() {
            body["tools"] = request
                .tools
                .iter()
                .map(|tool| json!({ "type": "function", "function": super::tool_definition(tool) }))
                .collect::<Vec<_>>()
                .into();
        }
        let builder = bearer(http.request(Method::POST, CHAT), http)?;
        let mut state = State {
            http,
            calls: 0,
            done: false,
        };
        if settings.stream {
            body["stream"] = json!(true);
            ndjson_stream(builder, &body, sink, |line, sink| {
                let value: Value = serde_json::from_str(line)
                    .map_err(|_| http.bad_shape("流式响应里有一行不是 JSON"))?;
                state.on_json(&value, sink)
            })
            .await?;
            if !state.done {
                return Err(cut_short("done: true"));
            }
        } else {
            let value = builder.send_json(&body).await?;
            // 整段读回时只认两种回应：渠道明说的错误，或者带 message 的回答。别的 JSON（网关的提示页、
            // 别的接口的返回）不能当成一次空回答
            let errored = value.get("error").is_some_and(Value::is_string);
            if !errored && !value.get("message").is_some_and(Value::is_object) {
                return Err(http.bad_shape("响应里没有 message"));
            }
            state.on_json(&value, sink)?;
        }
        Ok(())
    }

    async fn list_models(&self, http: &Http) -> Result<Vec<String>, AppError> {
        let value = bearer(http.request(Method::GET, TAGS), http)?
            .send_empty()
            .await?;
        model_ids(http, &value, "/models", "name", "")
    }
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

fn messages(list: &[ChatMessage]) -> Result<Vec<Value>, AppError> {
    list.iter()
        .map(|message| match message {
            ChatMessage::System { content } => Ok(json!({ "role": "system", "content": content })),
            ChatMessage::User { content } => Ok(json!({ "role": "user", "content": content })),
            ChatMessage::Assistant(reply) => {
                let mut value = json!({ "role": "assistant", "content": reply.content });
                if !reply.tool_calls.is_empty() {
                    let mut calls = Vec::with_capacity(reply.tool_calls.len());
                    for call in &reply.tool_calls {
                        // 这个协议里实参是 JSON 对象
                        let args: Value = serde_json::from_str(&call.arguments)
                            .map_err(|_| invalid("工具调用的实参不是合法的 JSON"))?;
                        if !args.is_object() {
                            return Err(invalid("工具调用的实参必须是一个 JSON 对象"));
                        }
                        calls.push(json!({ "function": { "name": call.name, "arguments": args } }));
                    }
                    value["tool_calls"] = calls.into();
                }
                Ok(value)
            }
            // 工具结果用 tool 角色回传
            ChatMessage::Tool { content, .. } => Ok(json!({ "role": "tool", "content": content })),
        })
        .collect()
}

fn stop_reason(done_reason: Option<&str>, saw_tool_call: bool) -> StopReason {
    match done_reason {
        Some("length") => StopReason::Length,
        // load / unload 是 Ollama 加载、卸载模型的提示，不是回答
        Some("load") | Some("unload") => StopReason::Other(done_reason.unwrap_or("").to_string()),
        _ if saw_tool_call => StopReason::ToolCalls,
        _ => StopReason::Stop,
    }
}

/// 读一行 / 一个响应的过程状态。
struct State<'a> {
    http: &'a Http,
    /// 这个响应里到目前为止见过几个工具调用：用来给它们编 id。
    calls: usize,
    done: bool,
}

impl State<'_> {
    fn on_json(&mut self, value: &Value, sink: EventSink<'_>) -> Result<(), AppError> {
        // 出错时是一行 {"error": "…"}（状态码可能仍是 200）
        if let Some(error) = value.get("error").filter(|error| error.is_string()) {
            return Err(AppError::with_details(
                ErrorCode::ProviderResponse,
                format!(
                    "渠道在响应中途报错：{}",
                    self.http
                        .redactor()
                        .excerpt(error.as_str().unwrap_or_default(), 300)
                ),
                serde_json::json!({ "upstream": "ollama" }),
            ));
        }
        if let Some(message) = value.get("message") {
            if let Some(text) = message.get("content").and_then(Value::as_str) {
                if !text.is_empty() {
                    sink(StreamEvent::TextDelta {
                        text: text.to_string(),
                    });
                }
            }
            if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let function = &call["function"];
                    let name = function
                        .get("name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| self.http.bad_shape("工具调用里没有工具名"))?;
                    // 这个协议没有调用 id：按次序编一个，下一轮回传结果时靠工具名对上
                    let index = u32::try_from(self.calls).unwrap_or(u32::MAX);
                    self.calls += 1;
                    sink(StreamEvent::ToolCallStart {
                        index,
                        id: format!("call_{index}"),
                        name: name.to_string(),
                    });
                    sink(StreamEvent::ToolCallReady {
                        index,
                        id: format!("call_{index}"),
                        name: name.to_string(),
                        arguments: function
                            .get("arguments")
                            .map(Value::to_string)
                            .unwrap_or_default(),
                    });
                }
            }
        }
        // 收尾的那一行：done 为真，带着两头的 token 数
        if value.get("done").and_then(Value::as_bool) == Some(true) {
            self.done = true;
            let (input_tokens, output_tokens) = (
                value.get("prompt_eval_count").and_then(Value::as_u64),
                value.get("eval_count").and_then(Value::as_u64),
            );
            if let (Some(input_tokens), Some(output_tokens)) = (input_tokens, output_tokens) {
                sink(StreamEvent::Usage {
                    usage: Usage {
                        input_tokens,
                        output_tokens,
                        ..Usage::default()
                    },
                });
            }
            sink(StreamEvent::Finished {
                stop_reason: stop_reason(
                    value.get("done_reason").and_then(Value::as_str),
                    self.calls > 0,
                ),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::{
        config::Protocol,
        protocol::{testing::*, validate_request, AssistantContent, ToolCall, ToolDef},
    };
    use std::time::Duration;

    const WHOLE: &str = r#"{"model":"llama3","created_at":"2026-12-17T00:00:00Z","message":{"role":"assistant","content":"我来查一下。","tool_calls":[{"function":{"name":"count_customers","arguments":{"limit":10}}}]},"done_reason":"tool_call","done":true,"total_duration":1000,"prompt_eval_count":20,"eval_count":8}"#;

    const LINES: &[&str] = &[
        r#"{"model":"llama3","created_at":"2026-12-17T00:00:00Z","message":{"role":"assistant","content":"一共"},"done":false}"#,
        r#"{"model":"llama3","message":{"role":"assistant","content":" 40 个。"},"done":false}"#,
        r#"{"model":"llama3","message":{"role":"assistant","content":"","tool_calls":[{"function":{"name":"count_customers","arguments":{"limit":10}}}]}}"#,
        r#"{"model":"llama3","created_at":"2026-12-17T00:00:00Z","done":true,"done_reason":"tool_call","prompt_eval_count":20,"eval_count":8}"#,
    ];

    fn ndjson(lines: &[&str]) -> Scripted {
        Scripted::ndjson(
            lines
                .iter()
                .map(|line| (Duration::ZERO, format!("{line}\n")))
                .collect(),
        )
    }

    #[tokio::test]
    async fn a_whole_reply() {
        let exchange = chat(
            Protocol::Ollama,
            vec![Scripted::json(WHOLE)],
            |settings| {
                settings.stream = false;
                settings.temperature = Some(0.3);
            },
            &secrets(Some(KEY)),
            &simple_request(),
            512,
        )
        .await;
        let output = exchange.ok();
        assert_eq!(output.text, "我来查一下。");
        assert_eq!(
            output.tool_calls,
            [ToolCall {
                id: "call_0".to_string(),
                name: "count_customers".to_string(),
                arguments: "{\"limit\":10}".to_string(),
            }]
        );

        assert_eq!(
            output
                .usage
                .map(|usage| usage.input_tokens + usage.output_tokens),
            Some(28)
        );
        assert_eq!(output.stop_reason, Some(StopReason::ToolCalls));

        let request = exchange.server.last();
        assert_eq!(
            (request.method.as_str(), request.target.as_str()),
            ("POST", "/api/chat")
        );
        assert_eq!(
            request.header("authorization"),
            Some(format!("Bearer {KEY}").as_str())
        );
        let body = request.json();
        assert_eq!(body["model"], "test-model");
        assert!(body.get("stream").is_none());
        assert_eq!(
            body["options"],
            json!({"num_predict": 512, "temperature": 0.3})
        );
        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": "你是数据库助手"},
                {"role": "user", "content": "数一下有多少客户"},
            ])
        );

        // 整段读回的回应里没有 message：是别的接口的返回，不是一次空回答
        let shapeless = chat(
            Protocol::Ollama,
            vec![Scripted::json(r#"{"status":"ok","unexpected":true}"#)],
            |settings| settings.stream = false,
            &secrets(Some(KEY)),
            &simple_request(),
            512,
        )
        .await;
        let err = shapeless.err();
        assert_eq!(err.code, ErrorCode::ProviderResponse);
        assert!(
            err.message.contains("响应里没有 message"),
            "{}",
            err.message
        );
        assert!(
            !shapeless
                .events
                .iter()
                .any(|event| matches!(event, StreamEvent::Finished { .. })),
            "没有 message 的回应不能报成\"说完了\"：{:?}",
            shapeless.events
        );
    }

    #[tokio::test]
    async fn a_streamed_reply_is_read_line_by_line() {
        let exchange = chat(
            Protocol::Ollama,
            vec![ndjson(LINES)],
            |_| {},
            &secrets(Some(KEY)),
            &simple_request(),
            512,
        )
        .await;
        let output = exchange.ok();
        assert_eq!(output.text, "一共 40 个。");
        assert_eq!(output.tool_calls.len(), 1);
        assert_eq!(output.tool_calls[0].id, "call_0");
        assert_eq!(output.tool_calls[0].arguments, "{\"limit\":10}");
        assert_eq!(
            output.usage,
            Some(Usage {
                input_tokens: 20,
                output_tokens: 8,
                ..Usage::default()
            })
        );
        assert_eq!(output.stop_reason, Some(StopReason::ToolCalls));
        assert_eq!(
            exchange.events,
            [
                StreamEvent::TextDelta {
                    text: "一共".to_string()
                },
                StreamEvent::TextDelta {
                    text: " 40 个。".to_string()
                },
                StreamEvent::ToolCallStart {
                    index: 0,
                    id: "call_0".to_string(),
                    name: "count_customers".to_string()
                },
                StreamEvent::ToolCallReady {
                    index: 0,
                    id: "call_0".to_string(),
                    name: "count_customers".to_string(),
                    arguments: "{\"limit\":10}".to_string()
                },
                StreamEvent::Usage {
                    usage: Usage {
                        input_tokens: 20,
                        output_tokens: 8,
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
    async fn done_reasons_errors_and_a_stream_that_never_says_done() {
        for (reason, expected) in [
            ("stop", StopReason::Stop),
            ("length", StopReason::Length),
            ("load", StopReason::Other("load".to_string())),
        ] {
            let last = format!(
                r#"{{"model":"m","done":true,"done_reason":"{reason}","prompt_eval_count":1,"eval_count":1}}"#
            );
            let exchange = chat(
                Protocol::Ollama,
                vec![ndjson(&[
                    r#"{"model":"m","message":{"role":"assistant","content":"好"},"done":false}"#,
                    last.as_str(),
                ])],
                |_| {},
                &secrets(Some(KEY)),
                &simple_request(),
                8,
            )
            .await;
            assert_eq!(exchange.ok().stop_reason, Some(expected), "{reason}");
        }

        // 出错时是一行 error（状态码可能仍是 200）
        let error = r#"{"error":"model 'test-model' not found, key=mock_value"}"#;
        for (script, stream) in [(ndjson(&[error]), true), (Scripted::json(error), false)] {
            let exchange = chat(
                Protocol::Ollama,
                vec![script],
                |settings| settings.stream = stream,
                &secrets(Some(KEY)),
                &simple_request(),
                8,
            )
            .await;
            let err = exchange.err();
            assert_eq!(err.code, ErrorCode::ProviderResponse, "{}", err.message);
            assert!(
                err.message.contains("not found") && !error_text(err).contains(KEY),
                "{}",
                err.message
            );
        }

        // 流没有以 done 收尾就断了：说过半截话的、带一个整块工具调用的、什么都没说的
        for lines in [
            vec![LINES[0]],
            vec![LINES[2]],
            // 工具调用给全了，只差收尾那一行
            vec![LINES[0], LINES[2]],
            vec![],
        ] {
            let exchange = chat(
                Protocol::Ollama,
                vec![ndjson(&lines)],
                |_| {},
                &secrets(Some(KEY)),
                &simple_request(),
                8,
            )
            .await;
            let err = exchange.err();
            assert_eq!(err.code, ErrorCode::ProviderResponse);
            assert!(err.message.contains("done"), "{}", err.message);
            assert!(!exchange
                .events
                .iter()
                .any(|event| matches!(event, StreamEvent::Finished { .. })));
        }
    }

    #[tokio::test]
    async fn history_and_tools_are_encoded_the_ollama_way() {
        let mut request = simple_request();
        request.tools.push(ToolDef {
            name: "count_customers".to_string(),
            description: "数客户".to_string(),
            parameters: json!({"type": "object"}),
        });
        request
            .messages
            .push(ChatMessage::Assistant(AssistantContent {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call_0".to_string(),
                    name: "count_customers".to_string(),
                    arguments: "{\"limit\":10}".to_string(),
                }],
            }));
        request.messages.push(ChatMessage::Tool {
            tool_call_id: "call_0".to_string(),
            name: "count_customers".to_string(),
            content: "40".to_string(),
        });
        assert!(validate_request(&request).is_ok());

        let exchange = chat(
            Protocol::Ollama,
            vec![Scripted::json(WHOLE)],
            |settings| settings.stream = false,
            &secrets(None),
            &request,
            64,
        )
        .await;
        exchange.ok();
        let sent = exchange.server.last();
        assert!(
            sent.header("authorization").is_none(),
            "没配密钥就不带 Authorization"
        );
        let body = sent.json();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(
            Value::Array(messages[2..4].to_vec()),
            json!([
                {"role": "assistant", "content": "", "tool_calls": [{"function": {"name": "count_customers", "arguments": {"limit": 10}}}]},
                {"role": "tool", "content": "40"},
            ])
        );
        assert_eq!(
            body["tools"],
            json!([{
                "type": "function",
                "function": {"name": "count_customers", "description": "数客户", "parameters": {"type": "object"}},
            }])
        );
        assert_eq!(body["options"], json!({"num_predict": 64}));
    }

    #[tokio::test]
    async fn models_come_from_the_tag_list() {
        let server = MockServer::start(vec![Scripted::json(
            r#"{"models":[{"name":"llama3:latest","model":"llama3","size":123},{"name":"qwen2.5-coder:7b"}]}"#,
        )])
        .await;
        let config = settings(Protocol::Ollama, &server.base_url);
        let http = Http::quickly(&config, &secrets(None), Duration::from_secs(5)).unwrap();
        assert_eq!(
            Ollama.list_models(&http).await.unwrap(),
            ["llama3:latest", "qwen2.5-coder:7b"]
        );
        assert_eq!(server.last().target, "/api/tags");
        assert!(
            server.last().header("authorization").is_none(),
            "没配密钥就不带 Authorization"
        );
    }

    #[tokio::test]
    async fn the_same_rules_hold_for_every_protocol() {
        assert_status_errors(Protocol::Ollama, "/api/chat").await;
        assert_the_key_never_leaks(Protocol::Ollama).await;
        assert_transport_failures(Protocol::Ollama).await;
        assert_the_key_travels_only_where_it_belongs(Protocol::Ollama).await;
    }
}
