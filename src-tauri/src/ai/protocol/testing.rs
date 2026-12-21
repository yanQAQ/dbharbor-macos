//! 测试用的本地 HTTP 服务：把收到的请求记下来、按剧本回应。只在测试里编译，从不连真实渠道。
//!
//! 剧本（[`Scripted`]）按先来后到消耗：第 i 个请求得到第 i 个回应。每个回应写完就关连接，
//! 所以"哪个请求配哪个回应"不会因为连接复用而错位。
//!
//! 密钥可以用来证明的事：请求头里到底带了什么（适配器有没有把密钥放对地方）、
//! 渠道把密钥回显出来时报错里还剩什么。

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// 服务收到的一个请求。
#[derive(Debug, Clone)]
pub struct Recorded {
    pub method: String,
    /// 请求行里的目标：路径加查询串。
    pub target: String,
    /// 请求头，名字统一成小写。
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

impl Recorded {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("请求体应当是 JSON")
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

/// 剧本里的一个回应。
pub enum Scripted {
    /// 一次写完的响应体。
    Body {
        status: u16,
        content_type: String,
        body: String,
        headers: Vec<(String, String)>,
    },
    /// 分段写出的流式正文：每段先等一会儿再写，写完一段就刷出去（证明读的人是逐段收到的）。
    Chunks {
        status: u16,
        content_type: String,
        chunks: Vec<(Duration, Vec<u8>)>,
        headers: Vec<(String, String)>,
    },
    /// 声明的长度比实际发的长，然后关连接：模拟流式响应中途断掉。
    Truncated {
        content_type: String,
        body: String,
        declared_len: usize,
    },
    /// 收下请求后不回应。
    Hang,
    /// 连接一建立就关掉，不读请求。
    DropOnConnect,
    /// 不读请求，直接把这些字节写出去（比如对一个 TLS 握手回一段明文）。
    Raw(Vec<u8>),
    /// 收到这个请求时先做一件事（比如把某个文件弄坏），再按里面的那个回应。
    Hook(Box<dyn FnOnce() + Send>, Box<Scripted>),
}

impl Scripted {
    pub fn json(body: impl Into<String>) -> Self {
        Self::Body {
            status: 200,
            content_type: "application/json".to_string(),
            body: body.into(),
            headers: Vec::new(),
        }
    }

    pub fn status(status: u16, body: impl Into<String>) -> Self {
        Self::Body {
            status,
            content_type: "application/json".to_string(),
            body: body.into(),
            headers: Vec::new(),
        }
    }

    pub fn text(status: u16, content_type: &str, body: impl Into<String>) -> Self {
        Self::Body {
            status,
            content_type: content_type.to_string(),
            body: body.into(),
            headers: Vec::new(),
        }
    }

    pub fn redirect(status: u16, location: &str) -> Self {
        Self::Body {
            status,
            content_type: "text/plain".to_string(),
            body: String::new(),
            headers: vec![("Location".to_string(), location.to_string())],
        }
    }

    /// SSE 流：每个元素是（写这一段之前等多久，这一段的内容）。
    pub fn sse(chunks: Vec<(Duration, &str)>) -> Self {
        Self::Chunks {
            status: 200,
            content_type: "text/event-stream".to_string(),
            chunks: chunks
                .into_iter()
                .map(|(delay, chunk)| (delay, chunk.as_bytes().to_vec()))
                .collect(),
            headers: Vec::new(),
        }
    }

    /// NDJSON 流（Ollama 的格式）。
    pub fn ndjson(chunks: Vec<(Duration, String)>) -> Self {
        Self::Chunks {
            status: 200,
            content_type: "application/x-ndjson".to_string(),
            chunks: chunks
                .into_iter()
                .map(|(delay, chunk)| (delay, chunk.into_bytes()))
                .collect(),
            headers: Vec::new(),
        }
    }
}

struct State {
    requests: Mutex<Vec<Recorded>>,
    script: Mutex<VecDeque<Scripted>>,
}

pub struct MockServer {
    pub base_url: String,
    state: Arc<State>,
}

impl MockServer {
    /// 在 `127.0.0.1` 的随机端口上起一个服务，带上剧本。
    pub async fn start(script: Vec<Scripted>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(State {
            requests: Mutex::new(Vec::new()),
            script: Mutex::new(script.into()),
        });
        tokio::spawn(serve(listener, Arc::clone(&state)));
        Self {
            base_url: format!("http://127.0.0.1:{port}"),
            state,
        }
    }

    /// 到目前为止收到的请求。
    pub fn requests(&self) -> Vec<Recorded> {
        self.state.requests.lock().unwrap().clone()
    }

    pub fn last(&self) -> Recorded {
        self.requests().pop().expect("服务还没有收到任何请求")
    }
}

async fn serve(listener: TcpListener, state: Arc<State>) {
    while let Ok((mut socket, _)) = listener.accept().await {
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            // 每个连接最多招待这么久（剧本里有"不回应"的，靠它收尾）
            let _ =
                tokio::time::timeout(Duration::from_secs(10), handle(&mut socket, &state)).await;
            let _ = socket.shutdown().await;
        });
    }
}

async fn handle(socket: &mut TcpStream, state: &State) -> std::io::Result<()> {
    let scripted = state.script.lock().unwrap().pop_front();
    if let Some(Scripted::Raw(bytes)) = &scripted {
        socket.write_all(bytes).await?;
        return Ok(());
    }
    if matches!(scripted, Some(Scripted::DropOnConnect)) {
        return Ok(());
    }
    let recorded = match read_request(socket).await {
        Ok(recorded) => recorded,
        Err(_) => return Ok(()),
    };
    state.requests.lock().unwrap().push(recorded);
    // 钩子：请求已经到了，先做它要做的事，再换上真正的回应
    let scripted = match scripted {
        Some(Scripted::Hook(run, next)) => {
            run();
            Some(*next)
        }
        other => other,
    };

    match scripted {
        Some(Scripted::Body {
            status,
            content_type,
            body,
            headers,
        }) => {
            let extra = headers
                .iter()
                .map(|(name, value)| format!("{name}: {value}\r\n"))
                .collect::<String>();
            let extra = format!("{extra}Content-Length: {}\r\n", body.len());
            socket
                .write_all(head(status, &content_type, &extra).as_bytes())
                .await?;
            socket.write_all(body.as_bytes()).await?;
        }
        Some(Scripted::Chunks {
            status,
            content_type,
            chunks,
            headers,
        }) => {
            // 不报长度、写完就关：对客户端来说这就是一条读到连接关闭为止的流
            let extra = headers
                .iter()
                .map(|(name, value)| format!("{name}: {value}\r\n"))
                .collect::<String>();
            socket
                .write_all(head(status, &content_type, &extra).as_bytes())
                .await?;
            for (delay, chunk) in chunks {
                tokio::time::sleep(delay).await;
                socket.write_all(&chunk).await?;
                socket.flush().await?;
            }
        }
        Some(Scripted::Truncated {
            content_type,
            body,
            declared_len,
        }) => {
            let extra = format!("Content-Length: {declared_len}\r\n");
            socket
                .write_all(head(200, &content_type, &extra).as_bytes())
                .await?;
            socket.write_all(body.as_bytes()).await?;
        }
        // 收下了请求但不回应，等外层超时关连接
        Some(Scripted::Hang) => std::future::pending::<()>().await,
        Some(Scripted::DropOnConnect)
        | Some(Scripted::Raw(_))
        | Some(Scripted::Hook(..))
        | None => {
            let body = "no script left\n";
            socket
                .write_all(
                    head(
                        500,
                        "text/plain",
                        &format!("Content-Length: {}\r\n", body.len()),
                    )
                    .as_bytes(),
                )
                .await?;
            socket.write_all(body.as_bytes()).await?;
        }
    }
    Ok(())
}

fn head(status: u16, content_type: &str, extra: &str) -> String {
    format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nConnection: close\r\n{extra}\r\n",
        reason(status)
    )
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        307 => "Temporary Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

/// 读完一个请求：请求头，加上 `Content-Length` 声明的请求体。
async fn read_request(socket: &mut TcpStream) -> std::io::Result<Recorded> {
    const MAX_HEAD: usize = 1 << 20;
    const MAX_BODY: usize = 64 << 20;
    let mut bytes = Vec::new();
    let head_end = loop {
        let mut buffer = [0u8; 8192];
        let read = socket.read(&mut buffer).await?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "请求头没读完",
            ));
        }
        bytes.extend_from_slice(&buffer[..read]);
        if let Some(at) = find(&bytes, b"\r\n\r\n") {
            break at;
        }
        if bytes.len() > MAX_HEAD {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "请求头太大",
            ));
        }
    };
    let head = String::from_utf8_lossy(&bytes[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    if length > MAX_BODY {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "请求体太大",
        ));
    }
    let mut body = bytes[head_end + 4..].to_vec();
    while body.len() < length {
        let mut buffer = [0u8; 16384];
        let read = socket.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&buffer[..read]);
    }
    body.truncate(length);
    let mut parts = request_line.split(' ');
    Ok(Recorded {
        method: parts.next().unwrap_or_default().to_string(),
        target: parts.next().unwrap_or_default().to_string(),
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

// ---------------------------------------------------------------------------
// 各适配器的测试共用的小件
// ---------------------------------------------------------------------------

use super::{adapter_for, relay, AssistantOutput, ChatMessage, ChatRequest, StreamEvent};
use crate::ai::{
    config::{Protocol, ProviderSettings},
    http::Http,
    secrets::ResolvedSecrets,
};
use crate::error::AppError;
use std::time::Instant;

/// 测试用的 API Key。故意不长得像任何一家的密钥：这样"报错里找不到它"只能是因为
/// 逐个替换已知密钥的那道防线起了作用，而不是碰巧被通用规则打码了。
pub const KEY: &str = "mock_value";
/// 测试用的自定义请求头的值。
pub const HEADER_SECRET: &str = "tenant-9f2e7d1c4b6a8350";

/// 收到的每一步事件，连同它到达的时刻。
pub type Seen = Arc<Mutex<Vec<(StreamEvent, Instant)>>>;

pub fn sink(seen: &Seen) -> impl FnMut(StreamEvent) + use<> {
    let seen = Arc::clone(seen);
    move |event| seen.lock().unwrap().push((event, Instant::now()))
}

pub fn events(seen: &Seen) -> Vec<StreamEvent> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|(event, _)| event.clone())
        .collect()
}

/// 一次带时间戳的事件流。
pub fn timed(seen: &Seen) -> Vec<(StreamEvent, Instant)> {
    seen.lock().unwrap().clone()
}

pub fn settings(protocol: Protocol, base_url: &str) -> ProviderSettings {
    ProviderSettings {
        name: "测试渠道".to_string(),
        protocol,
        base_url: base_url.to_string(),
        model: "test-model".to_string(),
        ..ProviderSettings::default()
    }
}

pub fn secrets(key: Option<&str>) -> ResolvedSecrets {
    ResolvedSecrets {
        api_key: key.map(str::to_string),
        headers: std::collections::BTreeMap::new(),
    }
}

pub fn secrets_with_header(key: Option<&str>, name: &str, value: &str) -> ResolvedSecrets {
    ResolvedSecrets {
        api_key: key.map(str::to_string),
        headers: std::collections::BTreeMap::from([(name.to_string(), value.to_string())]),
    }
}

/// 一段最简单的对话：一句系统提示，一句用户的话。
pub fn simple_request() -> ChatRequest {
    ChatRequest {
        messages: vec![
            ChatMessage::System {
                content: "你是数据库助手".to_string(),
            },
            ChatMessage::User {
                content: "数一下有多少客户".to_string(),
            },
        ],
        tools: Vec::new(),
    }
}

/// 一次对话请求的结果：适配器的返回值、上层收到的事件、mock 服务（用来查它收到了什么）。
pub struct Exchanged {
    pub result: Result<AssistantOutput, AppError>,
    /// 累加器最后的样子：成功时就是回复本身；失败时是出错之前已经收到的那一部分。
    pub partial: AssistantOutput,
    pub events: Vec<StreamEvent>,
    pub timed: Vec<(StreamEvent, Instant)>,
    pub server: MockServer,
}

/// 起一个 mock 服务、对它发一次对话请求。
pub async fn chat(
    protocol: Protocol,
    script: Vec<Scripted>,
    tune: impl FnOnce(&mut ProviderSettings),
    secrets: &ResolvedSecrets,
    request: &ChatRequest,
    max_output: u64,
) -> Exchanged {
    let server = MockServer::start(script).await;
    let mut settings = settings(protocol, &server.base_url);
    tune(&mut settings);
    let http = Http::quickly(&settings, secrets, Duration::from_secs(5)).unwrap();
    let seen: Seen = Arc::default();
    let mut output = AssistantOutput::default();
    let result = relay(
        adapter_for(protocol),
        &http,
        &settings,
        request,
        max_output,
        &mut output,
        &mut sink(&seen),
    )
    .await
    .map(|()| output.clone());
    Exchanged {
        result,
        partial: output,
        events: events(&seen),
        timed: timed(&seen),
        server,
    }
}

impl Exchanged {
    /// 成功时的回复。
    pub fn ok(&self) -> &AssistantOutput {
        self.result.as_ref().expect("请求应当成功")
    }

    /// 失败时的错误。
    pub fn err(&self) -> &AppError {
        self.result.as_ref().expect_err("请求应当失败")
    }
}

/// 一个错误连同它的详情的整体文字：判断"密钥有没有漏出去"时把它整个查一遍。
pub fn error_text(err: &AppError) -> String {
    format!("{err} {}", serde_json::to_string(err).unwrap_or_default())
}

// ---------------------------------------------------------------------------
// 对每一种协议都成立的事
// ---------------------------------------------------------------------------

use crate::error::ErrorCode;

/// 渠道报了 HTTP 状态码的错误：`details` 里只有状态码和路径这两样（给界面分情况用），
/// 没有别的——尤其没有渠道的原文。
pub fn assert_http_details(err: &AppError, status: u16, path: &str) {
    assert_eq!(
        err.details,
        Some(serde_json::json!({ "status": status, "path": path })),
        "HTTP {status}：{}",
        error_text(err)
    );
}

/// 出错的状态码怎么归类、怎么说。`chat_path` 是这个协议的对话接口路径（报错里会点到它）。
pub async fn assert_status_errors(protocol: Protocol, chat_path: &str) {
    let secrets = secrets(Some(KEY));

    // 401 / 403：鉴权失败。渠道的原文再"有用"也不引用——它多半把密钥回显了出来
    for status in [401, 403] {
        let exchange = chat(
            protocol,
            vec![Scripted::status(
                status,
                format!(r#"{{"error":{{"message":"Incorrect API key provided: {KEY}"}}}}"#),
            )],
            |_| {},
            &secrets,
            &simple_request(),
            256,
        )
        .await;
        let err = exchange.err();
        assert_eq!(err.code, ErrorCode::ProviderAuth, "{status}");
        assert!(err.message.contains("鉴权失败"), "{}", err.message);
        assert!(
            !error_text(err).contains(KEY),
            "{status}: {}",
            error_text(err)
        );
        assert_http_details(err, status, chat_path);
    }

    // 404 / 405：地址或协议不对，报错里点到路径
    for status in [404, 405] {
        let exchange = chat(
            protocol,
            vec![Scripted::status(status, r#"{"error":"no route"}"#)],
            |_| {},
            &secrets,
            &simple_request(),
            256,
        )
        .await;
        let err = exchange.err();
        assert_eq!(err.code, ErrorCode::ProviderResponse, "{status}");
        assert!(
            err.message.contains(&format!("HTTP {status}")),
            "{}",
            err.message
        );
        assert!(err.message.contains(chat_path), "{}", err.message);
        assert!(err.message.contains("协议类型"), "{}", err.message);
        assert_http_details(err, status, chat_path);
    }

    // 限流与服务端错误：引用一句渠道的说明
    for (status, needle) in [(429, "限流"), (500, "服务端出错"), (502, "服务端出错")] {
        let exchange = chat(
            protocol,
            vec![Scripted::status(
                status,
                r#"{"error":{"message":"upstream is overloaded"}}"#,
            )],
            |_| {},
            &secrets,
            &simple_request(),
            256,
        )
        .await;
        let err = exchange.err();
        assert_eq!(err.code, ErrorCode::ProviderResponse, "{status}");
        assert!(err.message.contains(needle), "{status}: {}", err.message);
        assert!(
            err.message.contains("upstream is overloaded"),
            "{status}: {}",
            err.message
        );
        assert_http_details(err, status, chat_path);
    }

    // 别的 4xx
    let exchange = chat(
        protocol,
        vec![Scripted::status(
            400,
            r#"{"error":{"message":"context_length_exceeded"}}"#,
        )],
        |_| {},
        &secrets,
        &simple_request(),
        256,
    )
    .await;
    let err = exchange.err();
    assert_eq!(err.code, ErrorCode::ProviderResponse);
    assert!(
        err.message.contains("HTTP 400") && err.message.contains("context_length_exceeded"),
        "{}",
        err.message
    );
    assert_http_details(err, 400, chat_path);

    // 408 按超时说
    let exchange = chat(
        protocol,
        vec![Scripted::status(408, "")],
        |_| {},
        &secrets,
        &simple_request(),
        256,
    )
    .await;
    let err = exchange.err();
    assert_eq!(err.code, ErrorCode::Timeout);
    assert_http_details(err, 408, chat_path);

    // 重定向：不跟着走。带着密钥去一个没核实过的地址，不如让用户把地址改对
    let exchange = chat(
        protocol,
        vec![
            Scripted::redirect(302, "https://elsewhere.example/v1/chat"),
            Scripted::json("{}"),
        ],
        |_| {},
        &secrets,
        &simple_request(),
        256,
    )
    .await;
    let err = exchange.err();
    assert_eq!(err.code, ErrorCode::ProviderResponse);
    assert!(
        err.message.contains("重定向") && err.message.contains("elsewhere.example"),
        "{}",
        err.message
    );
    assert_http_details(err, 302, chat_path);
    assert_eq!(
        exchange.server.requests().len(),
        1,
        "不能跟着重定向发第二个请求"
    );
}

/// 密钥在每一种出口的文字里都找不到。渠道想尽办法把收到的东西回显出来，报错里也不许有。
pub async fn assert_the_key_never_leaks(protocol: Protocol) {
    let secrets = secrets_with_header(Some(KEY), "X-Tenant", HEADER_SECRET);
    let forbidden = [KEY, HEADER_SECRET];
    let check = |err: &AppError| {
        let text = error_text(err);
        for secret in forbidden {
            assert!(!text.contains(secret), "报错里出现了密钥：{text}");
        }
    };

    let echo = format!(
        r#"{{"error":{{"message":"I saw authorization=Bearer {KEY} and x-tenant={HEADER_SECRET}; key was {KEY}"}}}}"#
    );
    let page = format!("<html>login? key={KEY}&tenant={HEADER_SECRET}</html>");
    let stranger = format!(r#"{{"unexpected":"{KEY}","tenant":"{HEADER_SECRET}"}}"#);
    let stream_error = format!(r#"data: {{"error":{{"message":"bad key {KEY}"}}}}"#);
    // 错误对象里别的字段也进 details（`upstream` 取的是 type）
    let typed_error =
        format!(r#"data: {{"error":{{"message":"rejected","type":"invalid_key_{KEY}"}}}}"#);
    let stream_garbage = format!("data: {KEY} is not json");
    let cut_off = format!(r#"data: {{"choices":[{{"delta":{{"content":"{KEY}" )}}"#);
    // 响应头也是渠道的文字：Content-Type 里夹着密钥，报错里引用它的那两句都得先脱敏
    let typed_header = format!("text/html; note={KEY}");
    let scripts = vec![
        // 出错的状态码 + 回显请求头的原文
        Scripted::status(500, echo.clone()),
        Scripted::status(401, echo.clone()),
        Scripted::status(400, echo),
        // 200 但不是这个协议的样子：一个网页、一整个 JSON
        Scripted::text(200, "text/html", page),
        Scripted::json(stranger.clone()),
        // 流里夹着错误对象、流里不是 JSON
        Scripted::sse(vec![(Duration::ZERO, stream_error.as_str())]),
        Scripted::sse(vec![(Duration::ZERO, typed_error.as_str())]),
        Scripted::sse(vec![(Duration::ZERO, stream_garbage.as_str())]),
        // 流到一半断掉
        Scripted::Truncated {
            content_type: "text/event-stream".to_string(),
            body: cut_off,
            declared_len: 4096,
        },
        // 流式请求收到了别的类型
        Scripted::text(200, &typed_header, "<html></html>"),
    ];
    for script in scripts {
        let exchange = chat(
            protocol,
            vec![script],
            |_| {},
            &secrets,
            &simple_request(),
            256,
        )
        .await;
        let err = exchange.err();
        check(err);
    }

    // 非流式的请求：类型不对、或者不是 JSON 时，报错里会引用响应头的值
    for script in [
        Scripted::text(200, &typed_header, "<html></html>"),
        Scripted::json(stranger),
    ] {
        let exchange = chat(
            protocol,
            vec![script],
            |settings| settings.stream = false,
            &secrets,
            &simple_request(),
            256,
        )
        .await;
        check(exchange.err());
    }

    // 只有状态码、没有原文的鉴权失败
    let exchange = chat(
        protocol,
        vec![Scripted::status(403, format!(r#"{{"detail":"{KEY}"}}"#))],
        |_| {},
        &secrets,
        &simple_request(),
        256,
    )
    .await;
    let err = exchange.err();
    assert_eq!(err.code, ErrorCode::ProviderAuth);
    check(err);
}

/// 密钥只放在这个协议规定的请求头里（另外两处不放），自定义请求头原样带上，
/// 地址和请求体里都没有密钥。回应是什么不重要：请求一发出就被 mock 记下来了。
pub async fn assert_the_key_travels_only_where_it_belongs(protocol: Protocol) {
    let secrets = secrets_with_header(Some(KEY), "X-Tenant", HEADER_SECRET);
    let exchange = chat(
        protocol,
        vec![Scripted::status(500, "{}")],
        |_| {},
        &secrets,
        &simple_request(),
        256,
    )
    .await;
    let request = exchange.server.last();
    let bearer = format!("Bearer {KEY}");
    let (name, value) = match protocol {
        Protocol::Anthropic => ("x-api-key", KEY),
        Protocol::Gemini => ("x-goog-api-key", KEY),
        _ => ("authorization", bearer.as_str()),
    };
    assert_eq!(request.header(name), Some(value), "{protocol:?}");
    for (other, never) in [
        ("authorization", bearer.as_str()),
        ("x-api-key", KEY),
        ("x-goog-api-key", KEY),
    ] {
        if other != name {
            assert!(
                request.header(other) != Some(never),
                "{protocol:?}：{other} 里不该有密钥"
            );
        }
    }
    assert_eq!(
        request.header("x-tenant"),
        Some(HEADER_SECRET),
        "{protocol:?}"
    );
    assert!(
        !request.target.contains(KEY) && !request.target.contains(HEADER_SECRET),
        "{protocol:?}：地址里不能有密钥：{}",
        request.target
    );
    assert!(
        !request.body.contains(KEY) && !request.body.contains(HEADER_SECRET),
        "{protocol:?}：请求体里不能有密钥"
    );
}

/// 没有收尾标记就断掉的流不能当成完整的回答。`unfinished` 是这个协议里几段没收尾的流式正文
/// （有的只有半截正文，有的带着半截的工具调用）；外加一条什么都没说的空流。
pub async fn assert_a_cut_off_stream_is_an_error(protocol: Protocol, unfinished: &[&str]) {
    let mut bodies: Vec<&str> = unfinished.to_vec();
    bodies.push("");
    for body in bodies {
        let exchange = chat(
            protocol,
            vec![Scripted::sse(vec![(Duration::ZERO, body)])],
            |_| {},
            &secrets(Some(KEY)),
            &simple_request(),
            256,
        )
        .await;
        let err = exchange.err();
        assert_eq!(err.code, ErrorCode::ProviderResponse, "{body}");
        assert!(
            err.message.contains("没有正常收尾"),
            "{body}：{}",
            err.message
        );
        assert!(
            !exchange
                .events
                .iter()
                .any(|event| matches!(event, StreamEvent::Finished { .. })),
            "半截的回答不能报成\"说完了\"：{:?}",
            exchange.events
        );
        // 出错之前收到的那一部分还留在累加器里（调用方拿它估算这次的花费），但没有结束标记
        assert!(exchange.partial.stop_reason.is_none(), "{body}");
    }
}

/// 传输层的几种失败：连不上、域名不存在、超时、连上就断、流中途断掉、TLS 握手失败。
pub async fn assert_transport_failures(protocol: Protocol) {
    let secrets = secrets(Some(KEY));

    // 按这份设置发一次请求，把它失败的错误交回来
    async fn attempt(
        protocol: Protocol,
        config: &ProviderSettings,
        secrets: &ResolvedSecrets,
        read_timeout: Duration,
    ) -> AppError {
        let http = Http::quickly(config, secrets, read_timeout).unwrap();
        let mut output = AssistantOutput::default();
        crate::ai::protocol::relay(
            adapter_for(protocol),
            &http,
            config,
            &simple_request(),
            256,
            &mut output,
            &mut |_| {},
        )
        .await
        .unwrap_err()
    }

    // 端口上没有人在听
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut config = settings(protocol, &format!("http://127.0.0.1:{port}"));
    config.stream = false;
    let err = attempt(protocol, &config, &secrets, Duration::from_secs(5)).await;
    assert_eq!(err.code, ErrorCode::Connection, "{}", err.message);
    assert!(err.message.contains("连不上渠道"), "{}", err.message);

    // 连上了、一个字节都没回就断：是"通信中断"，不是"说完了"的空回答
    for stream in [false, true] {
        let server = MockServer::start(vec![Scripted::DropOnConnect]).await;
        let mut config = settings(protocol, &server.base_url);
        config.stream = stream;
        let err = attempt(protocol, &config, &secrets, Duration::from_secs(5)).await;
        assert_eq!(
            err.code,
            ErrorCode::Connection,
            "stream={stream}：{}",
            err.message
        );
        assert!(
            err.message.contains("通信中断"),
            "stream={stream}：{}",
            err.message
        );
    }

    // 域名不存在。用一个不存在的 .localhost 主机名：它算本机地址、不走代理，
    // 所以这台机器配没配代理都不影响结果（配了代理的话，别的域名会被交给代理解析，
    // 拿到的就是代理的 502，而不是"域名不存在"）
    let config = settings(protocol, "http://dbharbor-no-such-host.localhost:1");
    let err = attempt(protocol, &config, &secrets, Duration::from_secs(5)).await;
    assert_eq!(err.code, ErrorCode::Connection, "{}", err.message);

    // 不回应：整段读回的和流式的都按响应超时报错
    for stream in [false, true] {
        let server = MockServer::start(vec![Scripted::Hang]).await;
        let mut config = settings(protocol, &server.base_url);
        config.stream = stream;
        let started = Instant::now();
        let err = attempt(protocol, &config, &secrets, Duration::from_millis(400)).await;
        assert_eq!(
            err.code,
            ErrorCode::Timeout,
            "stream={stream}：{}",
            err.message
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    // 对一个明文的 HTTP 端口说 TLS：握手失败要报成证书 / 握手问题，不是"连不上"
    let server = MockServer::start(vec![Scripted::Raw(
        b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\nContent-Length: 0\r\n\r\n"
            .to_vec(),
    )])
    .await;
    let config = settings(
        protocol,
        &server.base_url.replacen("http://", "https://", 1),
    );
    let err = attempt(protocol, &config, &secrets, Duration::from_secs(5)).await;
    assert_eq!(err.code, ErrorCode::Tls, "{}", err.message);
    assert!(err.message.contains("HTTPS 连接失败"), "{}", err.message);
}
