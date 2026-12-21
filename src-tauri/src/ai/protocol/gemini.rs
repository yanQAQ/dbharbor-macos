//! Google Gemini 的原生接口（`generateContent` / `streamGenerateContent`）。
//!
//! 和别家不同的地方：模型名在地址里；密钥走请求头 `x-goog-api-key`（官方也接受放在 `?key=` 里，
//! 但地址会被到处记录，密钥不该出现在那儿）；工具调用和实参一次整块给到，没有 id；
//! 工具结果要按**工具名**回传，所以统一表示里的工具结果带着工具名。

use async_trait::async_trait;
use serde_json::{json, Value};

use super::{
    cut_short, extend_unique, model_ids, sse_stream, stream_error, tool_definition, Adapter,
    AssistantContent, ChatMessage, ChatRequest, EventSink, StopReason, StreamEvent,
};
use crate::{
    ai::{
        config::ProviderSettings,
        http::{Http, Method, RequestBuilder},
        protocol::Usage,
    },
    error::{AppError, ErrorCode},
};

pub(super) struct Gemini;

#[async_trait]
impl Adapter for Gemini {
    async fn chat(
        &self,
        http: &Http,
        settings: &ProviderSettings,
        request: &ChatRequest,
        max_output: u64,
        sink: EventSink<'_>,
    ) -> Result<(), AppError> {
        let body = request_body(settings, request, max_output)?;
        let method = if settings.stream {
            "streamGenerateContent?alt=sse"
        } else {
            "generateContent"
        };
        let path = format!("/models/{}:{method}", encode_segment(&settings.model));
        let builder = auth(http.request(Method::POST, &path), http)?;
        let mut state = State {
            http,
            calls: 0,
            usage: None,
            stop: None,
        };
        if settings.stream {
            sse_stream(builder, &body, sink, |event, sink| {
                state.on_event(event, sink)
            })
            .await?;
            state.finish(true, sink)?;
        } else {
            let value = builder.send_json(&body).await?;
            state.on_chunk(&value, sink)?;
            state.finish(false, sink)?;
        }
        Ok(())
    }

    async fn list_models(&self, http: &Http) -> Result<Vec<String>, AppError> {
        // 列表分页，跟着 nextPageToken 往后翻（最多 5 页）
        let mut models = Vec::new();
        let mut page: Option<String> = None;
        for _ in 0..5 {
            let path = match &page {
                Some(token) => format!("/models?pageSize=1000&pageToken={token}"),
                None => "/models?pageSize=1000".to_string(),
            };
            let value = auth(http.request(Method::GET, &path), http)?
                .send_empty()
                .await?;
            extend_unique(
                &mut models,
                model_ids(http, &value, "/models", "name", "models/")?,
            );
            match value.get("nextPageToken").and_then(Value::as_str) {
                Some(token) if !token.is_empty() => page = Some(token.to_string()),
                _ => break,
            }
        }
        Ok(models)
    }
}

fn auth<'a>(builder: RequestBuilder<'a>, http: &'a Http) -> Result<RequestBuilder<'a>, AppError> {
    match http.api_key() {
        Some(key) => builder.header("x-goog-api-key", key),
        None => Ok(builder),
    }
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

/// 模型名是地址里的一段：除了 URL 的无保留字符，其余一律编成 `%XX`。
fn encode_segment(model: &str) -> String {
    let mut out = String::with_capacity(model.len());
    for byte in model.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn request_body(
    settings: &ProviderSettings,
    request: &ChatRequest,
    max_output: u64,
) -> Result<Value, AppError> {
    let mut contents: Vec<Value> = Vec::new();
    let mut system: Vec<&str> = Vec::new();
    for message in &request.messages {
        let (role, mut parts): (&str, Vec<Value>) = match message {
            ChatMessage::System { content } => {
                system.push(content.as_str());
                continue;
            }
            ChatMessage::User { content } => ("user", vec![json!({ "text": content })]),
            ChatMessage::Assistant(reply) => ("model", assistant_parts(reply)?),
            ChatMessage::Tool { name, content, .. } => (
                "user",
                vec![json!({
                    "functionResponse": {
                        "name": name,
                        // 回传的结果是自由格式的对象；文本结果包在 result 里
                        "response": { "result": content },
                    }
                })],
            ),
        };
        // 同一方连着说话并成一条内容（工具结果和紧跟着的用户追问都在用户一侧）
        match contents.last_mut() {
            Some(last) if last["role"] == role => {
                last["parts"]
                    .as_array_mut()
                    .expect("parts 总是数组")
                    .append(&mut parts);
            }
            _ => contents.push(json!({ "role": role, "parts": parts })),
        }
    }
    let mut generation_config = json!({ "maxOutputTokens": max_output });
    if let Some(temperature) = settings.temperature {
        generation_config["temperature"] = json!(temperature);
    }
    if let Some(top_p) = settings.top_p {
        generation_config["topP"] = json!(top_p);
    }
    let mut body = json!({ "contents": contents, "generationConfig": generation_config });
    if !system.is_empty() {
        body["systemInstruction"] = json!({
            "parts": system.iter().map(|text| json!({ "text": text })).collect::<Vec<_>>()
        });
    }
    if settings.tools && !request.tools.is_empty() {
        body["tools"] = json!([{
            "functionDeclarations": request.tools.iter().map(tool_definition).collect::<Vec<_>>(),
        }]);
    }
    Ok(body)
}

fn assistant_parts(reply: &AssistantContent) -> Result<Vec<Value>, AppError> {
    let mut parts = Vec::new();
    if !reply.content.is_empty() {
        parts.push(json!({ "text": reply.content }));
    }
    for call in &reply.tool_calls {
        // 这个协议里实参是 JSON 对象
        let args: Value = serde_json::from_str(&call.arguments)
            .map_err(|_| invalid("工具调用的实参不是合法的 JSON"))?;
        if !args.is_object() {
            return Err(invalid("工具调用的实参必须是一个 JSON 对象"));
        }
        parts.push(json!({ "functionCall": { "name": call.name, "args": args } }));
    }
    Ok(parts)
}

fn stop_reason(raw: &str, saw_tool_call: bool) -> StopReason {
    match raw {
        "STOP" if saw_tool_call => StopReason::ToolCalls,
        "STOP" => StopReason::Stop,
        "MAX_TOKENS" => StopReason::Length,
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" => {
            StopReason::ContentFilter
        }
        other => StopReason::Other(other.to_string()),
    }
}

fn usage_of(value: &Value) -> Option<Usage> {
    Some(Usage {
        input_tokens: value.get("promptTokenCount").and_then(Value::as_u64)?,
        output_tokens: value.get("candidatesTokenCount").and_then(Value::as_u64)?,
        reasoning_tokens: value.get("thoughtsTokenCount").and_then(Value::as_u64),
        cached_input_tokens: value.get("cachedContentTokenCount").and_then(Value::as_u64),
    })
}

/// 读一段响应的过程状态：流式的一个事件、或者非流式的整个响应，都从同一个入口读。
struct State<'a> {
    http: &'a Http,
    /// 这个响应里到目前为止见过几个工具调用：用来给它们编 id。
    calls: usize,
    usage: Option<Usage>,
    stop: Option<StopReason>,
}

impl State<'_> {
    fn on_event(
        &mut self,
        event: crate::ai::sse::SseEvent,
        sink: EventSink<'_>,
    ) -> Result<(), AppError> {
        let value: Value = serde_json::from_str(&event.data)
            .map_err(|_| self.http.bad_shape("流式事件不是 JSON"))?;
        self.on_chunk(&value, sink)
    }

    fn on_chunk(&mut self, value: &Value, sink: EventSink<'_>) -> Result<(), AppError> {
        // Gemini 有时用 200 的状态码带一个 error 对象回来
        if let Some(error) = value.get("error").filter(|error| error.is_object()) {
            return Err(stream_error(self.http, error));
        }
        // 每一段都带着到目前为止的用量：最后一段的算数
        if let Some(usage) = value.get("usageMetadata").and_then(usage_of) {
            self.usage = Some(usage);
        }
        let candidate = value
            .pointer("/candidates/0")
            .ok_or_else(|| self.http.bad_shape("响应里没有 candidates[0]"))?;
        let parts = candidate
            .pointer("/content/parts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for part in &parts {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                // 标着 thought 的是模型的思考，不是正文
                if part.get("thought").and_then(Value::as_bool) == Some(true) {
                    sink(StreamEvent::ReasoningDelta {
                        text: text.to_string(),
                    });
                } else {
                    sink(StreamEvent::TextDelta {
                        text: text.to_string(),
                    });
                }
            }
            if let Some(call) = part.get("functionCall") {
                let name = call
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
                    arguments: call.get("args").map(Value::to_string).unwrap_or_default(),
                });
            }
        }
        if let Some(stop) = candidate
            .get("finishReason")
            .and_then(Value::as_str)
            .map(|raw| stop_reason(raw, self.calls > 0))
        {
            self.stop = Some(stop);
        }
        Ok(())
    }

    /// 收尾。流式响应的最后一段一定带着 `finishReason`：读到了末尾还没有，就是流中途断了。
    fn finish(&self, streamed: bool, sink: EventSink<'_>) -> Result<(), AppError> {
        if streamed && self.stop.is_none() {
            return Err(cut_short("finishReason"));
        }
        if let Some(usage) = self.usage {
            sink(StreamEvent::Usage { usage });
        }
        let stop = self.stop.clone().unwrap_or(if self.calls > 0 {
            StopReason::ToolCalls
        } else {
            StopReason::Stop
        });
        sink(StreamEvent::Finished { stop_reason: stop });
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

    const WHOLE: &str = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"一共 40 个客户。"}]},"finishReason":"STOP","index":0}],"usageMetadata":{"promptTokenCount":21,"candidatesTokenCount":9,"totalTokenCount":30,"cachedContentTokenCount":4}}"#;

    fn sse(chunks: &[&str]) -> Scripted {
        let body = chunks
            .iter()
            .map(|chunk| format!("data: {chunk}\n\n"))
            .collect::<String>();
        Scripted::text(200, "text/event-stream", body)
    }

    /// 模型名是地址里的一段：能改变地址含义的字符（路径分隔、查询、片段、空白、%、+）一个都不能原样进去。
    #[test]
    fn every_character_that_could_change_the_path_is_percent_encoded() {
        assert_eq!(encode_segment("gemini-2.5-pro"), "gemini-2.5-pro");
        assert_eq!(encode_segment("a/b"), "a%2Fb");
        assert_eq!(encode_segment("a+b"), "a%2Bb");
        assert_eq!(
            encode_segment("a?b#c d%e/中"),
            "a%3Fb%23c%20d%25e%2F%E4%B8%AD"
        );
    }

    #[tokio::test]
    async fn a_whole_reply_puts_the_model_in_the_url_and_the_key_in_a_header() {
        let exchange = chat(
            Protocol::Gemini,
            vec![Scripted::json(WHOLE)],
            |settings| {
                settings.stream = false;
                settings.model = "gemini-2.5-pro".to_string();
            },
            &secrets(Some(KEY)),
            &simple_request(),
            1024,
        )
        .await;
        let output = exchange.ok();
        assert_eq!(output.text, "一共 40 个客户。");
        assert_eq!(
            output.usage,
            Some(Usage {
                input_tokens: 21,
                output_tokens: 9,
                reasoning_tokens: None,
                cached_input_tokens: Some(4),
            })
        );
        assert_eq!(output.stop_reason, Some(StopReason::Stop));

        let request = exchange.server.last();
        assert_eq!(
            (request.method.as_str(), request.target.as_str()),
            ("POST", "/models/gemini-2.5-pro:generateContent")
        );
        assert_eq!(request.header("x-goog-api-key"), Some(KEY));
        // 密钥不放在地址里
        assert!(request.header("authorization").is_none() && !request.target.contains("key="));
        let body = request.json();
        assert_eq!(
            body["contents"],
            json!([{"role": "user", "parts": [{"text": "数一下有多少客户"}]}])
        );
        assert_eq!(
            body["systemInstruction"],
            json!({"parts": [{"text": "你是数据库助手"}]})
        );
        assert_eq!(body["generationConfig"], json!({"maxOutputTokens": 1024}));
        assert!(body.get("tools").is_none());
    }

    #[tokio::test]
    async fn a_streamed_reply_reads_thoughts_text_and_whole_tool_calls() {
        let chunks = [
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"先想一下","thought":true}]}}],"usageMetadata":{"promptTokenCount":21,"candidatesTokenCount":2}}"#,
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"一共"},{"functionCall":{"name":"count_customers","args":{"limit":10}}}]}}]}"#,
            r#"{"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"list_tables","args":{}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":21,"candidatesTokenCount":9,"thoughtsTokenCount":2,"totalTokenCount":30}}"#,
        ];
        let exchange = chat(
            Protocol::Gemini,
            vec![sse(&chunks)],
            |_| {},
            &secrets(Some(KEY)),
            &simple_request(),
            1024,
        )
        .await;
        let output = exchange.ok();
        assert_eq!(output.text, "一共");
        assert_eq!(output.reasoning, "先想一下");
        assert_eq!(
            output.tool_calls,
            [
                ToolCall {
                    id: "call_0".to_string(),
                    name: "count_customers".to_string(),
                    arguments: "{\"limit\":10}".to_string(),
                },
                ToolCall {
                    id: "call_1".to_string(),
                    name: "list_tables".to_string(),
                    arguments: "{}".to_string(),
                },
            ]
        );
        assert_eq!(
            output.usage,
            Some(Usage {
                input_tokens: 21,
                output_tokens: 9,
                reasoning_tokens: Some(2),
                cached_input_tokens: None,
            })
        );
        assert_eq!(output.stop_reason, Some(StopReason::ToolCalls));
        assert_eq!(
            exchange.events,
            [
                StreamEvent::ReasoningDelta {
                    text: "先想一下".to_string()
                },
                StreamEvent::TextDelta {
                    text: "一共".to_string()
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
                StreamEvent::ToolCallStart {
                    index: 1,
                    id: "call_1".to_string(),
                    name: "list_tables".to_string()
                },
                StreamEvent::ToolCallReady {
                    index: 1,
                    id: "call_1".to_string(),
                    name: "list_tables".to_string(),
                    arguments: "{}".to_string()
                },
                StreamEvent::Usage {
                    usage: Usage {
                        input_tokens: 21,
                        output_tokens: 9,
                        reasoning_tokens: Some(2),
                        cached_input_tokens: None
                    }
                },
                StreamEvent::Finished {
                    stop_reason: StopReason::ToolCalls
                },
            ]
        );
        assert_eq!(
            exchange.server.last().target,
            "/models/test-model:streamGenerateContent?alt=sse"
        );
    }

    #[tokio::test]
    async fn stop_reasons_and_errors_with_a_200_status() {
        for (reason, expected) in [
            ("MAX_TOKENS", StopReason::Length),
            ("SAFETY", StopReason::ContentFilter),
            (
                "MALFORMED_FUNCTION_CALL",
                StopReason::Other("MALFORMED_FUNCTION_CALL".to_string()),
            ),
        ] {
            let chunk = format!(
                r#"{{"candidates":[{{"content":{{"parts":[{{"text":"好"}}]}},"finishReason":"{reason}"}}]}}"#
            );
            let exchange = chat(
                Protocol::Gemini,
                vec![sse(&[chunk.as_str()])],
                |_| {},
                &secrets(Some(KEY)),
                &simple_request(),
                16,
            )
            .await;
            assert_eq!(exchange.ok().stop_reason, Some(expected), "{reason}");
        }

        // Gemini 有时用 200 带一个 error 对象回来
        let chunk = r#"{"error":{"code":400,"message":"API key not valid. key=mock_value","status":"INVALID_ARGUMENT"}}"#;
        for (script, stream) in [(sse(&[chunk]), true), (Scripted::json(chunk), false)] {
            let exchange = chat(
                Protocol::Gemini,
                vec![script],
                |settings| settings.stream = stream,
                &secrets(Some(KEY)),
                &simple_request(),
                16,
            )
            .await;
            let err = exchange.err();
            assert_eq!(err.code, ErrorCode::ProviderResponse, "{}", err.message);
            assert!(
                err.message.contains("API key not valid") && !error_text(err).contains(KEY),
                "{}",
                err.message
            );
        }
    }

    #[tokio::test]
    async fn history_and_tools_are_encoded_the_gemini_way() {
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
        // 工具结果之后用户追问：两条都在用户一侧，并成一条
        request.messages.push(ChatMessage::User {
            content: "再多说点".to_string(),
        });
        assert!(validate_request(&request).is_ok());

        let exchange = chat(
            Protocol::Gemini,
            vec![Scripted::json(WHOLE)],
            |settings| {
                settings.stream = false;
                settings.temperature = Some(0.5);
                settings.top_p = Some(0.9);
                settings.model = "tunedModels/my-tuner".to_string();
            },
            &secrets(Some(KEY)),
            &request,
            64,
        )
        .await;
        exchange.ok();
        let sent = exchange.server.last();
        // 模型名里的斜杠要编码
        assert_eq!(
            sent.target,
            "/models/tunedModels%2Fmy-tuner:generateContent"
        );
        let body = sent.json();
        assert_eq!(
            body["contents"],
            json!([
                {"role": "user", "parts": [{"text": "数一下有多少客户"}]},
                {"role": "model", "parts": [
                    {"text": "我去数。"},
                    {"functionCall": {"name": "count_customers", "args": {"limit": 10}}},
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "count_customers", "response": {"result": "40"}}},
                    {"text": "再多说点"},
                ]},
            ])
        );
        assert_eq!(
            body["tools"],
            json!([{
                "functionDeclarations": [{"name": "count_customers", "description": "数客户", "parameters": {"type": "object"}}]
            }])
        );
        assert_eq!(
            body["generationConfig"],
            json!({"maxOutputTokens": 64, "temperature": 0.5, "topP": 0.9})
        );

        // 实参不是 JSON 对象的历史发不出去
        request
            .messages
            .push(ChatMessage::Assistant(AssistantContent {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call_1".to_string(),
                    name: "count_customers".to_string(),
                    arguments: "not json".to_string(),
                }],
            }));
        assert!(
            validate_request(&request).is_err(),
            "这个工具调用没有结果，统一表示这一层就该拒绝"
        );
    }

    #[tokio::test]
    async fn the_model_listing_strips_the_prefix_and_follows_pages() {
        let server = MockServer::start(vec![
            Scripted::json(r#"{"models":[{"name":"models/gemini-2.0-flash"},{"name":"models/gemini-2.5-pro"}],"nextPageToken":"tok-1"}"#),
            Scripted::json(r#"{"models":[{"name":"models/gemini-2.5-flash"}]}"#),
        ])
        .await;
        let config = settings(Protocol::Gemini, &server.base_url);
        let http = Http::quickly(&config, &secrets(Some(KEY)), Duration::from_secs(5)).unwrap();
        assert_eq!(
            Gemini.list_models(&http).await.unwrap(),
            ["gemini-2.0-flash", "gemini-2.5-pro", "gemini-2.5-flash"]
        );
        let requests = server.requests();
        assert_eq!(requests[0].target, "/models?pageSize=1000");
        assert_eq!(requests[1].target, "/models?pageSize=1000&pageToken=tok-1");
        assert!(requests
            .iter()
            .all(|request| request.header("x-goog-api-key") == Some(KEY)));
    }

    #[tokio::test]
    async fn a_key_is_optional() {
        let exchange = chat(
            Protocol::Gemini,
            vec![Scripted::json(WHOLE)],
            |settings| settings.stream = false,
            &secrets(None),
            &simple_request(),
            16,
        )
        .await;
        exchange.ok();
        assert!(exchange.server.last().header("x-goog-api-key").is_none());
    }

    #[tokio::test]
    async fn a_stream_that_never_gives_a_finish_reason_is_not_a_complete_reply() {
        const TEXT: &str =
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"一共 40 个"}]}}]}"#;
        const TOOL_CALL: &str = r#"{"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"count_customers","args":{"limit":10}}}]}}]}"#;
        // 这个协议把工具调用整块给出：调用一到达 ToolCallReady 就发出去了，但流没有收尾，
        // 整次请求照样是失败——上层只能等请求成功返回之后再照着事件行事
        let bodies = [
            format!("data: {TEXT}\n\n"),
            format!("data: {TOOL_CALL}\n\n"),
        ];
        let unfinished: Vec<&str> = bodies.iter().map(String::as_str).collect();
        assert_a_cut_off_stream_is_an_error(Protocol::Gemini, &unfinished).await;

        // 收尾的那一段可以只有 finishReason、没有正文
        let exchange = chat(
            Protocol::Gemini,
            vec![sse(&[
                TEXT,
                r#"{"candidates":[{"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":21,"candidatesTokenCount":3}}"#,
            ])],
            |_| {},
            &secrets(Some(KEY)),
            &simple_request(),
            16,
        )
        .await;
        let output = exchange.ok();
        assert_eq!(output.stop_reason, Some(StopReason::Stop));
        assert_eq!(output.usage.map(|usage| usage.output_tokens), Some(3));
    }

    #[tokio::test]
    async fn the_same_rules_hold_for_every_protocol() {
        assert_status_errors(
            Protocol::Gemini,
            "/models/test-model:streamGenerateContent?alt=sse",
        )
        .await;
        assert_the_key_never_leaks(Protocol::Gemini).await;
        assert_transport_failures(Protocol::Gemini).await;
        assert_the_key_travels_only_where_it_belongs(Protocol::Gemini).await;
    }
}
