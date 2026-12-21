//! 发往渠道的 HTTP 请求：客户端怎么建、请求怎么发、错误怎么说。
//!
//! 几条规矩：
//! - **不跟随重定向**。reqwest 跨主机重定向时只摘掉 `Authorization` / `Cookie`，自定义请求头会原样
//!   带给重定向目标——渠道被劫持或者地址配错时，密钥就跟着走了。重定向当成错误报出来，让用户改地址。
//! - **本机地址不走系统代理**。reqwest 的系统代理解析不区分回环地址，在配了代理的机器上，
//!   发给本机 Ollama / LM Studio 的请求会被送进代理。用户给渠道明确填了代理的除外——那是他
//!   自己的选择，设置页上写明了。
//! - **报错里引用的渠道原文一律先脱敏**（[`Redactor`]）：请求头里的值、`sk-…`、`Bearer …` 都会被打码。
//!   鉴权失败的报错干脆不引用原文——该说什么我们自己说得清楚。

use std::{collections::BTreeMap, time::Duration};

use futures_util::StreamExt;
use reqwest::{header, StatusCode};
use serde_json::{json, Value};

use super::{
    config::{is_loopback, ProviderSettings},
    redact::Redactor,
    secrets::ResolvedSecrets,
};
use crate::error::{AppError, ErrorCode};

pub use reqwest::Method;

/// 建立连接允许的时间。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// 一次请求从头到尾的硬上限：流式响应也受它约束，对端一滴一滴地挤也不能挤个没完。
const MAX_REQUEST_DURATION: Duration = Duration::from_secs(30 * 60);
/// 一次整段读回的响应体上限。
const MAX_BODY_BYTES: usize = 32 << 20;
/// 一条流式响应的总量上限。
const MAX_STREAM_BYTES: usize = 256 << 20;

/// 一次请求的几条硬上限：响应体多大、一条流总共多大、从头到尾多久。测试里可以调小，
/// 不然要真造出几十上百兆的响应才碰得到它们。
#[derive(Clone, Copy)]
pub(crate) struct Caps {
    body: usize,
    stream: usize,
    duration: Duration,
}

const DEFAULT_CAPS: Caps = Caps {
    body: MAX_BODY_BYTES,
    stream: MAX_STREAM_BYTES,
    duration: MAX_REQUEST_DURATION,
};
/// 报错里引用渠道原文的长度上限（字符）。
const EXCERPT_CHARS: usize = 300;

/// 一个渠道专用的 HTTP 客户端，带着它的地址、协议、密钥和超时设置。发请求时临时建立，用完即弃。
pub struct Http {
    client: reqwest::Client,
    settings: ProviderSettings,
    custom_headers: BTreeMap<String, String>,
    api_key: Option<String>,
    redactor: Redactor,
    /// 等待渠道响应的时间：整段读回的请求以它为总时限；流式请求以它为两段之间的最长间隔。
    read_timeout: Duration,
    caps: Caps,
}

/// 即将发给渠道的一次请求：适配器拼好方法和地址，这里负责加上自定义请求头、格式和超时。
pub struct RequestBuilder<'a> {
    http: &'a Http,
    method: Method,
    path: String,
    headers: Vec<(&'static str, header::HeaderValue)>,
    accept: &'static str,
}

/// 从渠道错误里认出"这个地址上没有这个接口"：测试连接时它不算失败（连接是通的，只是列不出模型）。
pub fn endpoint_missing(err: &AppError) -> Option<u16> {
    let status = err
        .details
        .as_ref()
        .and_then(|details| details.get("status"))
        .and_then(Value::as_u64)?;
    match (err.code, status) {
        (ErrorCode::ProviderResponse, 404 | 405) => u16::try_from(status).ok(),
        _ => None,
    }
}

impl Http {
    pub fn new(settings: &ProviderSettings, secrets: &ResolvedSecrets) -> Result<Self, AppError> {
        Self::with_timeouts(
            settings,
            secrets,
            Duration::from_secs(settings.timeout_secs),
            CONNECT_TIMEOUT,
        )
    }

    /// 测试里把超时调短（设置里允许的最小值是 5 秒，测试等不起）。
    #[cfg(test)]
    pub(crate) fn quickly(
        settings: &ProviderSettings,
        secrets: &ResolvedSecrets,
        read_timeout: Duration,
    ) -> Result<Self, AppError> {
        Self::with_timeouts(
            settings,
            secrets,
            read_timeout,
            read_timeout.min(CONNECT_TIMEOUT),
        )
    }

    fn with_timeouts(
        settings: &ProviderSettings,
        secrets: &ResolvedSecrets,
        read_timeout: Duration,
        connect_timeout: Duration,
    ) -> Result<Self, AppError> {
        let client = build_client(settings, connect_timeout)?;
        Ok(Self {
            client,
            settings: settings.clone(),
            custom_headers: secrets.headers.clone(),
            api_key: secrets.api_key.clone(),
            redactor: Redactor::new(secrets.secret_values()),
            read_timeout,
            caps: DEFAULT_CAPS,
        })
    }

    /// 测试里把上限调小。
    #[cfg(test)]
    pub(crate) fn capped(mut self, caps: Caps) -> Self {
        self.caps = caps;
        self
    }

    /// 这个渠道的 API Key。只给适配器往请求头里放，别处不要碰。
    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    /// 脱敏器：带着这次请求用到的全部密钥值。
    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }

    pub fn request(&self, method: Method, path: &str) -> RequestBuilder<'_> {
        RequestBuilder {
            http: self,
            method,
            path: path.to_string(),
            headers: Vec::new(),
            accept: "application/json",
        }
    }

    /// 响应超时的说明。
    fn timed_out(&self) -> AppError {
        AppError::new(
            ErrorCode::Timeout,
            format!(
                "连接渠道超时：{} 秒内没有收到响应。请检查网络和代理设置，或者在渠道设置里调大「响应超时」",
                self.settings.timeout_secs
            ),
        )
    }

    /// 传输层的错误（连不上、超时、握手失败、读一半断了）翻译成面向用户的说明。
    fn transport(&self, err: reqwest::Error) -> AppError {
        // 先把要判断的都问出来：without_url 会把错误吃掉
        let timed_out = err.is_timeout();
        let refused = err.is_connect();
        let tls = chain_has_tls(&err);
        let reason = self.redactor.scrub(&err.without_url().to_string());
        if timed_out {
            self.timed_out()
        } else if tls {
            AppError::new(
                ErrorCode::Tls,
                format!(
                    "与渠道建立 HTTPS 连接失败（证书校验或握手没有通过）：{reason}。\
                     请检查 Base URL 和系统时间，或者代理是否在做中间人拦截"
                ),
            )
        } else if refused {
            AppError::new(
                ErrorCode::Connection,
                format!("连不上渠道：{reason}。请检查 Base URL、网络和代理设置"),
            )
        } else {
            AppError::new(
                ErrorCode::Connection,
                format!("与渠道的通信中断：{reason}。请稍后重试"),
            )
        }
    }

    /// 非 2xx 的响应按状态码归类成一句面向用户的说明。`body` 只用来引用一段脱敏后的原文。
    fn status_error(
        &self,
        method: &Method,
        path: &str,
        code: u16,
        location: Option<&str>,
        body: &str,
    ) -> Option<AppError> {
        if (200..300).contains(&code) {
            return None;
        }
        let fail = |kind: ErrorCode, message: String| {
            AppError::with_details(kind, message, json!({ "status": code, "path": path }))
        };
        let tail = |lead: &str| {
            let excerpt = self.excerpt(body);
            if excerpt.is_empty() {
                String::new()
            } else {
                format!("。{lead}{excerpt}")
            }
        };
        Some(match code {
            // 鉴权失败的原文不引用：有的网关会把收到的密钥原样回显，而这里该说什么我们自己说得清楚
            401 | 403 => fail(
                ErrorCode::ProviderAuth,
                format!(
                    "鉴权失败（HTTP {code}）：API Key 不正确、已过期，或者没有权限使用这个渠道。请检查 API Key"
                ),
            ),
            300..=399 => {
                let location = location
                    .map(|location| self.redactor.excerpt(location, 200))
                    .map(|location| format!("，它指向 {location}"))
                    .unwrap_or_default();
                fail(
                    ErrorCode::ProviderResponse,
                    format!(
                        "渠道要求重定向（HTTP {code}{location}）。DBHarbor 不会带着密钥跟随重定向，\
                         请把 Base URL 改成最终地址"
                    ),
                )
            }
            404 | 405 => fail(
                ErrorCode::ProviderResponse,
                format!(
                    "渠道返回 HTTP {code}：在 {} 上找不到 {method} {path}。请检查 Base URL 是否填到了接口的根路径\
                     （{} 协议的地址形如 {}），以及协议类型是否选对",
                    self.settings.base_url,
                    self.settings.protocol.label(),
                    self.settings.protocol.example_base_url()
                ) + &tail("渠道说："),
            ),
            408 => fail(
                ErrorCode::Timeout,
                format!(
                    "渠道响应超时（HTTP 408）：超过了 {} 秒。可以在渠道设置里调大「响应超时」",
                    self.settings.timeout_secs
                ),
            ),
            429 => fail(
                ErrorCode::ProviderResponse,
                "请求太频繁（HTTP 429）：渠道限流了，请稍后再试".to_string() + &tail("渠道说："),
            ),
            500..=599 => fail(
                ErrorCode::ProviderResponse,
                format!(
                    "渠道服务端出错（HTTP {code}），请稍后再试；经过代理时，也可能是代理连不上这个地址"
                ) + &tail("渠道说："),
            ),
            _ => fail(
                ErrorCode::ProviderResponse,
                format!("渠道拒绝了这次请求（HTTP {code}）") + &tail("渠道说："),
            ),
        })
    }

    /// 状态码不正常时报错；正常时什么也不做。
    fn check(
        &self,
        method: &Method,
        path: &str,
        status: StatusCode,
        headers: &header::HeaderMap,
        body: &str,
    ) -> Result<(), AppError> {
        let location = headers
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok());
        match self.status_error(method, path, status.as_u16(), location, body) {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// 报错里引用的渠道原文：能从 JSON 里找到错误说明就用它，否则用原文；都脱敏、截断。
    fn excerpt(&self, body: &str) -> String {
        let text = upstream_message(body).unwrap_or_else(|| body.to_string());
        self.redactor.excerpt(&text, EXCERPT_CHARS)
    }

    /// 流式响应的类型不对：多半是渠道没理会 `stream`，回了一整个 JSON 或者一个网页。
    /// `actual` 是渠道给的响应头，原样是渠道的文字：引用之前先脱敏。
    pub fn wrong_stream_type(&self, actual: Option<&str>, expected: &str) -> AppError {
        AppError::new(
            ErrorCode::ProviderResponse,
            format!(
                "渠道返回的内容不符合 {} 协议（流式响应的类型是 {}，而它应当是 {}）。\
                 这个渠道可能不支持流式：可以在渠道设置里关掉「流式」",
                self.settings.protocol.label(),
                self.redactor.scrub(actual.unwrap_or("没有标明")),
                expected
            ),
        )
    }

    /// 响应体不是这个协议该有的样子。`what` 里可能引用了渠道的文字（事件名、响应头的值），先脱敏再说。
    pub fn bad_shape(&self, what: &str) -> AppError {
        AppError::new(
            ErrorCode::ProviderResponse,
            format!(
                "渠道返回的内容不符合 {} 协议（{}）。请检查 Base URL 是否指向了接口的根路径、协议类型是否选对",
                self.settings.protocol.label(),
                self.redactor.scrub(what)
            ),
        )
    }

    /// 整段读回响应体，超过上限就停。
    async fn read_all(
        &self,
        mut response: reqwest::Response,
        limit: usize,
    ) -> Result<Vec<u8>, AppError> {
        let mut bytes = Vec::new();
        loop {
            let chunk = response.chunk().await.map_err(|err| self.transport(err))?;
            let Some(chunk) = chunk else { break };
            bytes.extend_from_slice(&chunk);
            if bytes.len() > limit {
                return Err(AppError::new(
                    ErrorCode::ProviderResponse,
                    "渠道的响应太大了，已经停止读取",
                ));
            }
        }
        Ok(bytes)
    }
}

/// 按渠道设置建客户端。
fn build_client(
    settings: &ProviderSettings,
    connect_timeout: Duration,
) -> Result<reqwest::Client, AppError> {
    let loopback = reqwest::Url::parse(&settings.base_url).is_ok_and(|url| is_loopback(&url));
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout)
        .read_timeout(settings.read_timeout())
        .user_agent(concat!("DBHarbor/", env!("CARGO_PKG_VERSION")));
    match (&settings.proxy, loopback) {
        (Some(proxy), _) => {
            let proxy = reqwest::Proxy::all(proxy).map_err(|_| {
                AppError::new(
                    ErrorCode::Validation,
                    "代理地址没法使用，请检查渠道设置里的代理",
                )
            })?;
            builder = builder.proxy(proxy);
        }
        (None, true) => builder = builder.no_proxy(),
        (None, false) => {}
    }
    builder
        .build()
        .map_err(|err| AppError::internal(format!("无法创建 HTTP 客户端：{}", err.without_url())))
}

/// 错误链里有没有 TLS 层的错误（reqwest 把它包在连接错误里）。
fn chain_has_tls(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(error) = current {
        if error.downcast_ref::<rustls::Error>().is_some() {
            return true;
        }
        // io::Error 自己还包着一层
        if let Some(io) = error.downcast_ref::<std::io::Error>() {
            if let Some(inner) = io.get_ref() {
                if chain_has_tls(inner) {
                    return true;
                }
            }
        }
        current = error.source();
    }
    false
}

/// 上游错误体里给用户看的那句话。
fn upstream_message(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    ["/error/message", "/error", "/message", "/error/msg"]
        .iter()
        .find_map(|pointer| value.pointer(pointer).and_then(Value::as_str))
        .filter(|message| !message.trim().is_empty())
        .map(str::to_string)
}

fn content_type_hint(headers: &header::HeaderMap) -> String {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|kind| format!("（实际是 {kind}）"))
        .unwrap_or_default()
}

impl RequestBuilder<'_> {
    /// 加一个请求头。值里不能有换行、不能有非 ASCII 字符——密钥是从钥匙串读出来的，这里再挡一次。
    pub fn header(mut self, name: &'static str, value: impl AsRef<str>) -> Result<Self, AppError> {
        let value = header::HeaderValue::from_str(value.as_ref()).map_err(|_| {
            AppError::new(
                ErrorCode::Validation,
                "API Key 或自定义请求头里有放不进 HTTP 请求的字符（换行、非 ASCII 字符）",
            )
        })?;
        self.headers.push((name, value));
        Ok(self)
    }

    fn url(&self) -> String {
        format!("{}{}", self.http.settings.base_url, self.path)
    }

    /// `total_timeout`：整段读回的请求以响应超时为总时限；流式请求不设总时限（只限两段之间的间隔）。
    async fn execute(
        &self,
        body: Option<String>,
        total_timeout: Option<Duration>,
    ) -> Result<reqwest::Response, AppError> {
        let mut builder = self
            .http
            .client
            .request(self.method.clone(), self.url())
            .header(header::ACCEPT, self.accept);
        if let Some(total) = total_timeout {
            builder = builder.timeout(total);
        }
        for (name, value) in &self.http.custom_headers {
            builder = builder.header(name.as_str(), value);
        }
        for (name, value) in &self.headers {
            builder = builder.header(*name, value);
        }
        if let Some(body) = body {
            builder = builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(body);
        }
        // 发完请求等渠道开口的时间同样受响应超时约束：reqwest 的 read_timeout 只管读响应体，
        // 不管等响应头。渠道收下请求后一直不吭声的话，没有这一层就会一直挂着
        tokio::time::timeout(self.http.read_timeout, builder.send())
            .await
            .map_err(|_| self.http.timed_out())?
            .map_err(|err| self.http.transport(err))
    }

    fn body_of(value: &Value) -> Result<String, AppError> {
        serde_json::to_string(value)
            .map_err(|err| AppError::internal(format!("序列化请求失败：{err}")))
    }

    /// 发请求，把响应整段读回来，检查状态码，按 JSON 解析。
    pub async fn send_json(self, body: &Value) -> Result<Value, AppError> {
        let response = self
            .execute(Some(Self::body_of(body)?), Some(self.http.read_timeout))
            .await?;
        self.read_json(response).await
    }

    /// 不带请求体（GET 等），其余同 [`Self::send_json`]。
    pub async fn send_empty(self) -> Result<Value, AppError> {
        let response = self.execute(None, Some(self.http.read_timeout)).await?;
        self.read_json(response).await
    }

    async fn read_json(self, response: reqwest::Response) -> Result<Value, AppError> {
        let status = response.status();
        let headers = response.headers().clone();
        let text =
            String::from_utf8_lossy(&self.http.read_all(response, self.http.caps.body).await?)
                .into_owned();
        self.http
            .check(&self.method, &self.path, status, &headers, &text)?;
        let value: Value = serde_json::from_str(&text).map_err(|_| {
            self.http
                .bad_shape(&format!("返回的不是 JSON{}", content_type_hint(&headers)))
        })?;
        Ok(value)
    }

    /// 发请求，状态码正常时把响应体一段一段交给 `on_chunk`（流式）。出错的状态码照常报错。
    ///
    /// `expected` 是这个协议的流该有的 Content-Type（第一个同时用作 `Accept`）：对不上就报错，
    /// 不把一个网页或者一整个 JSON 当成"什么都没说"悄悄交出去。
    pub async fn stream(
        mut self,
        body: &Value,
        expected: &[&'static str],
        mut on_chunk: impl FnMut(&[u8]) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        self.accept = expected[0];
        let response = self.execute(Some(Self::body_of(body)?), None).await?;
        let status = response.status();
        let headers = response.headers().clone();
        let content_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|kind| kind.split(';').next().unwrap_or(kind).trim().to_string());
        if !status.is_success() {
            let text =
                String::from_utf8_lossy(&self.http.read_all(response, self.http.caps.body).await?)
                    .into_owned();
            self.http
                .check(&self.method, &self.path, status, &headers, &text)?;
            return Err(self.http.bad_shape("出错的状态码没有被识别出来"));
        }
        if !content_type
            .as_deref()
            .is_some_and(|kind| expected.contains(&kind))
        {
            return Err(self
                .http
                .wrong_stream_type(content_type.as_deref(), &expected.join(" 或 ")));
        }
        let mut stream = response.bytes_stream();
        let mut received = 0usize;
        tokio::time::timeout(self.http.caps.duration, async {
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|err| self.http.transport(err))?;
                received += chunk.len();
                if received > self.http.caps.stream {
                    return Err(AppError::new(
                        ErrorCode::ProviderResponse,
                        "渠道的流式响应太大了，已经停止读取",
                    ));
                }
                on_chunk(&chunk)?;
            }
            Ok(())
        })
        .await
        .map_err(|_| {
            AppError::new(
                ErrorCode::Timeout,
                "渠道的流式响应持续得太久了，已经停止读取",
            )
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::{
        config::Protocol,
        protocol::{
            adapter_for,
            testing::{
                secrets, secrets_with_header, settings, MockServer, Scripted, HEADER_SECRET, KEY,
            },
        },
        redact::MASK,
    };

    /// 一个错误连同它的详情的整体文字。
    fn whole(err: &AppError) -> String {
        format!("{err} {}", serde_json::to_string(err).unwrap_or_default())
    }

    /// 渠道的文字会被引用进报错的几个出口：响应头的值（Content-Type）、事件名、说明。
    /// 引用之前都得先脱敏——渠道完全可以在这些地方把收到的密钥回显出来。
    #[test]
    fn channel_text_quoted_in_errors_is_scrubbed() {
        let http = Http::quickly(
            &settings(Protocol::OpenaiChat, "http://127.0.0.1:1"),
            &secrets_with_header(Some(KEY), "X-Tenant", HEADER_SECRET),
            Duration::from_secs(1),
        )
        .unwrap();
        let quoted = format!("text/html; key={KEY}; tenant={HEADER_SECRET}");
        let errors = [
            http.bad_shape(&format!("不认识的事件 {quoted}")),
            http.wrong_stream_type(Some(&quoted), "text/event-stream"),
            // 没有响应头时也不该凭空带出什么
            http.wrong_stream_type(None, "text/event-stream"),
        ];
        for err in &errors {
            let text = whole(err);
            assert_eq!(err.code, ErrorCode::ProviderResponse);
            assert!(
                !text.contains(KEY) && !text.contains(HEADER_SECRET),
                "{text}"
            );
        }
        // 引用的内容确实进了报错（换成打码的样子），不然上面的断言是空转
        let err = &errors[0];
        assert!(
            err.message.contains("不认识的事件 text/html; key="),
            "{}",
            err.message
        );
        assert!(err.message.contains(MASK), "{}", err.message);
    }

    /// 用户给渠道填了代理时一律走它——目标是本机也不例外。这是用户明确的选择，
    /// 所以设置页上的说明写的是"本机地址从不走**系统**代理"。
    #[tokio::test]
    async fn an_explicit_proxy_takes_every_request_of_the_channel() {
        let proxy =
            MockServer::start(vec![Scripted::json(r#"{"data":[{"id":"via-the-proxy"}]}"#)]).await;
        // 目标端口上没有人监听：请求只能经代理到达
        let mut config = settings(Protocol::OpenaiChat, "http://127.0.0.1:9");
        config.proxy = Some(proxy.base_url.clone());
        let http = Http::quickly(&config, &secrets(Some(KEY)), Duration::from_secs(5)).unwrap();
        assert_eq!(
            adapter_for(Protocol::OpenaiChat)
                .list_models(&http)
                .await
                .unwrap(),
            ["via-the-proxy"]
        );
        let request = proxy.last();
        assert_eq!(request.method, "GET");
        assert_eq!(
            request.target, "http://127.0.0.1:9/models",
            "经代理时请求行里是完整地址"
        );
        assert_eq!(
            request.header("authorization"),
            Some(format!("Bearer {KEY}").as_str())
        );

        // 代理地址没法用：在发任何请求之前就报出来
        let mut config = settings(Protocol::OpenaiChat, "http://127.0.0.1:9");
        config.proxy = Some(":not a url".to_string());
        // `Http` 故意不实现 Debug（里面是密钥），所以不用 unwrap_err
        let err = Http::quickly(&config, &secrets(Some(KEY)), Duration::from_secs(5))
            .err()
            .expect("代理地址没法用时建不出客户端");
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(err.message.contains("代理地址没法使用"), "{}", err.message);
    }

    /// 渠道的响应体有上限：超了就停止读取、报错，不把它整个吞进内存。
    #[tokio::test]
    async fn an_oversized_body_is_stopped_at_the_cap() {
        let server = MockServer::start(vec![Scripted::json("x".repeat(200))]).await;
        let http = Http::quickly(
            &settings(Protocol::OpenaiChat, &server.base_url),
            &secrets(Some(KEY)),
            Duration::from_secs(5),
        )
        .unwrap()
        .capped(Caps {
            body: 64,
            ..DEFAULT_CAPS
        });
        let err = adapter_for(Protocol::OpenaiChat)
            .list_models(&http)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ProviderResponse);
        assert!(err.message.contains("渠道的响应太大了"), "{}", err.message);
    }

    /// 一条流式响应的总量有上限。
    #[tokio::test]
    async fn an_oversized_stream_is_stopped_at_the_cap() {
        let piece = "data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n".repeat(10);
        let server =
            MockServer::start(vec![Scripted::sse(vec![(Duration::ZERO, piece.as_str())])]).await;
        let http = Http::quickly(
            &settings(Protocol::OpenaiChat, &server.base_url),
            &secrets(Some(KEY)),
            Duration::from_secs(5),
        )
        .unwrap()
        .capped(Caps {
            stream: 64,
            ..DEFAULT_CAPS
        });
        let mut chunks = 0;
        let err = http
            .request(Method::POST, "/chat/completions")
            .stream(&json!({ "stream": true }), &["text/event-stream"], |_| {
                chunks += 1;
                Ok(())
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ProviderResponse);
        assert!(
            err.message.contains("渠道的流式响应太大了"),
            "{}",
            err.message
        );
        assert_eq!(chunks, 0, "超限的那一段不交给上层");
    }

    /// 流式响应从头到尾有总时限：对端一滴一滴永远挤不完的，到点就停。
    #[tokio::test]
    async fn a_stream_that_drags_on_is_cut_off_at_the_total_duration() {
        let drip = "data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n";
        let server = MockServer::start(vec![Scripted::sse(
            (0..80).map(|_| (Duration::from_millis(50), drip)).collect(),
        )])
        .await;
        let http = Http::quickly(
            &settings(Protocol::OpenaiChat, &server.base_url),
            &secrets(Some(KEY)),
            Duration::from_secs(5),
        )
        .unwrap()
        .capped(Caps {
            duration: Duration::from_millis(300),
            ..DEFAULT_CAPS
        });
        let started = std::time::Instant::now();
        let err = http
            .request(Method::POST, "/chat/completions")
            .stream(&json!({ "stream": true }), &["text/event-stream"], |_| {
                Ok(())
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Timeout);
        assert!(err.message.contains("持续得太久"), "{}", err.message);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "到点就该停，而不是等对端写完：{:?}",
            started.elapsed()
        );
    }

    /// 临时改几个环境变量，离开作用域时恢复原样。
    struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl EnvGuard {
        fn set(name: &'static str, value: &str) -> Self {
            let mut guard = Self(Vec::new());
            guard.push(name, value);
            guard
        }

        fn push(&mut self, name: &'static str, value: &str) {
            self.0.push((name, std::env::var_os(name)));
            std::env::set_var(name, value);
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, previous) in &self.0 {
                match previous {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    /// 本机地址不走系统代理。reqwest 默认照着环境变量和系统设置把请求交给代理，分不清目标是不是本机：
    /// 在配了代理的机器上，发给本机 Ollama 的请求（连同密钥）会被送进代理。
    ///
    /// 办法：先把环境变量指到一个会记下每个请求的"代理"，再对外部地址和本机地址各发一次。
    /// 环境变量只在建客户端的那一瞬间被读走；别的测试用的都是本机地址，不受它影响。
    #[tokio::test]
    async fn a_loopback_channel_never_goes_through_the_system_proxy() {
        let proxy = MockServer::start(vec![Scripted::json(
            r#"{"data":[{"id":"came-through-the-proxy"}]}"#,
        )])
        .await;
        let origin =
            MockServer::start(vec![Scripted::json(r#"{"data":[{"id":"came-directly"}]}"#)]).await;
        // 环境变量优先于系统设置。NO_PROXY 清空：别的环境里要是配了"本机不走代理"，这项检查就成了空转
        let mut env = EnvGuard::set("HTTP_PROXY", &proxy.base_url);
        env.push("http_proxy", &proxy.base_url);
        env.push("NO_PROXY", "");
        env.push("no_proxy", "");
        let local = Http::quickly(
            &settings(Protocol::OpenaiChat, &origin.base_url),
            &secrets(Some(KEY)),
            Duration::from_secs(5),
        )
        .unwrap();
        let outside = Http::quickly(
            &settings(
                Protocol::OpenaiChat,
                "http://dbharbor-proxy-probe.invalid:8080",
            ),
            &secrets(Some(KEY)),
            Duration::from_secs(5),
        )
        .unwrap();
        drop(env);

        // 对照组：外部地址确实被交给了"代理"。不然下面"代理没收到本机的请求"说明不了什么
        let via_proxy = adapter_for(Protocol::OpenaiChat)
            .list_models(&outside)
            .await
            .unwrap();
        assert_eq!(via_proxy, ["came-through-the-proxy"]);
        assert_eq!(
            proxy.last().target,
            "http://dbharbor-proxy-probe.invalid:8080/models"
        );

        // 本机地址：直接连到目标，代理一个请求都没多收到
        let direct = adapter_for(Protocol::OpenaiChat)
            .list_models(&local)
            .await
            .unwrap();
        assert_eq!(direct, ["came-directly"]);
        assert_eq!(origin.requests().len(), 1);
        assert_eq!(proxy.requests().len(), 1, "发给本机渠道的请求不该经过代理");
        assert_eq!(origin.last().target, "/models", "直连时请求行里只有路径");
    }
}
