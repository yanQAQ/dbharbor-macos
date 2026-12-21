//! AI 渠道配置的落盘：`<数据目录>/config/providers.json`。
//!
//! 一个渠道（Provider）是一个用户自己配置的 AI 服务接入点。这里只放非敏感信息：
//! API Key 与自定义请求头（里面可能带着别的密钥）永远只进钥匙串，见 [`super::secrets`]。
//!
//! 文件读不懂时报错，不悄悄当成"没有渠道"去覆盖（与连接配置同一个规矩）。

use std::{fs, io::ErrorKind, net::Ipv4Addr, path::Path, path::PathBuf, time::Duration};

use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::error::{AppError, ErrorCode};

/// 配置文件格式的版本。改结构时递增它，旧文件会被明确拒绝而不是被误读。
const FILE_VERSION: u32 = 1;

const MAX_NAME_CHARS: usize = 100;
const MAX_URL_CHARS: usize = 2_048;
const MAX_MODEL_CHARS: usize = 200;
const MAX_PROMPT_CHARS: usize = 20_000;
const MAX_CURRENCY_CHARS: usize = 8;

/// 各项取值的合法范围。保存时和加载时都按它校验。
pub mod limits {
    pub const CONTEXT_WINDOW: (u64, u64) = (1_000, 10_000_000);
    pub const MAX_OUTPUT_TOKENS: (u64, u64) = (1, 1_000_000);
    pub const TIMEOUT_SECS: (u64, u64) = (5, 3_600);
    /// 每 100 万 tokens 的价格。
    pub const PRICE: (f64, f64) = (0.0, 100_000.0);
    pub const DAILY_TOKENS: (u64, u64) = (1, 1_000_000_000_000);
    pub const DAILY_COST: (f64, f64) = (f64::MIN_POSITIVE, 1_000_000_000.0);
    /// 温度与 Top-P 的取值范围（留空表示用渠道的默认值）。
    pub const TEMPERATURE: (f64, f64) = (0.0, 2.0);
    pub const TOP_P: (f64, f64) = (f64::MIN_POSITIVE, 1.0);
}

/// 渠道说的是哪一种协议。决定请求怎么拼、响应怎么读。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    OpenaiChat,
    OpenaiResponses,
    Anthropic,
    Gemini,
    Ollama,
}

impl Protocol {
    /// 全部协议。测试里挨个走一遍用。
    #[cfg(test)]
    pub(crate) const ALL: [Protocol; 5] = [
        Protocol::OpenaiChat,
        Protocol::OpenaiResponses,
        Protocol::Anthropic,
        Protocol::Gemini,
        Protocol::Ollama,
    ];

    /// 设置页与报错里显示的名字。
    pub fn label(self) -> &'static str {
        match self {
            Protocol::OpenaiChat => "OpenAI Chat Completions",
            Protocol::OpenaiResponses => "OpenAI Responses",
            Protocol::Anthropic => "Anthropic Messages",
            Protocol::Gemini => "Google Gemini",
            Protocol::Ollama => "Ollama",
        }
    }

    /// 这个协议官方接口的根地址。报错时拿它举例，告诉用户 Base URL 该填成什么样子。
    pub fn example_base_url(self) -> &'static str {
        match self {
            Protocol::OpenaiChat | Protocol::OpenaiResponses => "https://api.openai.com/v1",
            Protocol::Anthropic => "https://api.anthropic.com/v1",
            Protocol::Gemini => "https://generativelanguage.googleapis.com/v1beta",
            Protocol::Ollama => "http://localhost:11434",
        }
    }
}

/// 一个渠道的全部设置（不含 id、创建时间和密钥）。
///
/// `…_price` 是每 100 万 tokens 的价格，用来估算费用；`daily_*` 是每日预算上限，达到即停。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProviderSettings {
    pub name: String,
    pub protocol: Protocol,
    /// 接口的根地址，各协议在它后面接自己的路径（例如 `/chat/completions`）。
    pub base_url: String,
    pub model: String,
    pub context_window: u64,
    pub max_output_tokens: u64,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub stream: bool,
    pub tools: bool,
    /// 追加在内置提示之后的系统提示词。
    pub system_prompt: Option<String>,
    /// 等待渠道响应的时间：连不上、或者流式响应中途停了这么久，就按超时处理。
    pub timeout_secs: u64,
    /// 只允许 HTTPS。本机地址（localhost、127.0.0.1、[::1]）本来就没法申请证书，始终可以用 HTTP。
    pub https_only: bool,
    /// 这个渠道专用的代理地址：填了就一律走它（目标是本机也不例外）。不填时跟随系统代理，
    /// 但本机地址从不走系统代理。
    pub proxy: Option<String>,
    pub input_price: Option<f64>,
    pub output_price: Option<f64>,
    /// 价格的货币单位，只用于显示（如 `¥`、`$`）。
    pub currency: Option<String>,
    /// 每天最多用多少 tokens（输入 + 输出）。
    pub daily_token_limit: Option<u64>,
    /// 每天最多花多少钱。
    pub daily_cost_limit: Option<f64>,
}

impl Default for ProviderSettings {
    fn default() -> Self {
        Self {
            name: String::new(),
            protocol: Protocol::OpenaiChat,
            base_url: String::new(),
            model: String::new(),
            context_window: 128_000,
            max_output_tokens: 8_192,
            temperature: None,
            top_p: None,
            stream: true,
            tools: true,
            system_prompt: None,
            timeout_secs: 300,
            https_only: true,
            proxy: None,
            input_price: None,
            output_price: None,
            currency: None,
            daily_token_limit: None,
            daily_cost_limit: None,
        }
    }
}

/// 配置文件里的一个渠道。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfig {
    pub id: String,
    /// 创建时间（Unix 毫秒）。
    pub created_at: u64,
    #[serde(flatten)]
    pub settings: ProviderSettings,
}

/// 新建 / 编辑表单交上来的渠道。`id` 为空表示新建。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(flatten)]
    pub settings: ProviderSettings,
}

fn validation(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

/// 主机是不是本机：`localhost` 及它的子域名（RFC 6761 规定它们都指向本机）、`127.0.0.0/8`、`[::1]`。
pub(super) fn is_loopback(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    host.eq_ignore_ascii_case("localhost")
        || host.to_ascii_lowercase().ends_with(".localhost")
        || host == "[::1]"
        || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
}

/// 地址的几条硬规矩：必须 http / https；`require_https` 时不许明文（本机除外）；
/// 不许带账号密码、查询参数和 `#` 片段——密钥只能走 API Key 字段进钥匙串，不能夹在地址里。
fn check_url(url: &Url, require_https: bool, label: &str) -> Result<(), AppError> {
    match url.scheme() {
        "https" => {}
        "http" if !require_https || is_loopback(url) => {}
        "http" => {
            return Err(validation(format!(
                "{label}必须是 HTTPS。只有本机地址（localhost、127.0.0.1、[::1]）可以用 HTTP；\
                 确实要连明文地址时，请关掉这个渠道的「仅允许 HTTPS」"
            )));
        }
        _ => {
            return Err(validation(format!(
                "{label}必须以 http:// 或 https:// 开头"
            )))
        }
    }
    // `https:///v1` 这种地址的主机名是空串，`https://` 则根本没有主机：都要拒绝
    if url.host_str().is_none_or(str::is_empty) {
        return Err(validation(format!("{label}里缺少主机名")));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(validation(format!("{label}里不能带账号和密码")));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(validation(format!(
            "{label}只填到接口的根路径，不能带 ? 查询参数或 # 片段；密钥请填在 API Key 里"
        )));
    }
    Ok(())
}

/// 校验 Base URL 并去掉末尾的斜杠。各协议在它后面直接接自己的路径。
pub fn normalize_base_url(text: &str, https_only: bool) -> Result<String, AppError> {
    let trimmed = text.trim();
    const LABEL: &str = "Base URL";
    if trimmed.is_empty() {
        return Err(validation(format!("请填写{LABEL}")));
    }
    if trimmed.chars().count() > MAX_URL_CHARS {
        return Err(validation(format!("{LABEL}太长了")));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(validation(format!("{LABEL}里不能有空白字符")));
    }
    // `https:///v1` 会被解析成主机名 v1（多出来的斜杠被吞掉）：请求会发到一台叫 v1 的机器上，按手滑处理
    if trimmed
        .split_once("://")
        .is_some_and(|(_, rest)| rest.starts_with(['/', '?', '#']))
    {
        return Err(validation(format!("{LABEL}里缺少主机名")));
    }
    let url = Url::parse(trimmed).map_err(|_| {
        validation(format!(
            "{LABEL}不是合法的地址，应形如 https://api.example.com/v1"
        ))
    })?;
    check_url(&url, https_only, LABEL)?;
    Ok(trimmed.trim_end_matches('/').to_string())
}

fn normalize_proxy(text: &str) -> Result<String, AppError> {
    const LABEL: &str = "代理地址";
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(validation("代理地址是空的；不用代理就请留空"));
    }
    // HTTP 代理转发 HTTPS 请求走的是 CONNECT 隧道，内容仍然是端到端加密的，所以代理本身可以是 http
    let url = Url::parse(trimmed).map_err(|_| {
        validation(format!(
            "{LABEL}不是合法的地址，应形如 http://127.0.0.1:7890"
        ))
    })?;
    check_url(&url, false, LABEL)?;
    Ok(trimmed.trim_end_matches('/').to_string())
}

fn in_range<T: PartialOrd>(value: T, range: (T, T)) -> bool {
    range.0 <= value && value <= range.1
}

/// 价格、预算这类小数：必须是有限的数，且落在合法范围里。
fn check_decimal(value: f64, range: (f64, f64), message: &str) -> Result<(), AppError> {
    if value.is_finite() && in_range(value, range) {
        Ok(())
    } else {
        Err(validation(message.to_string()))
    }
}

impl ProviderSettings {
    /// 去掉首尾空白，留空的可选项当作没填，再逐项校验。保存的是这里的返回值。
    pub fn cleaned(&self) -> Result<Self, AppError> {
        use limits::*;
        let mut clean = self.clone();
        clean.name = self.name.trim().to_string();
        clean.base_url = normalize_base_url(&self.base_url, self.https_only)?;
        clean.model = self.model.trim().to_string();
        clean.system_prompt = self
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        clean.proxy = self
            .proxy
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
            .map(|text| normalize_proxy(&text))
            .transpose()?;
        clean.currency = self
            .currency
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);

        if clean.name.is_empty() {
            return Err(validation("请填写渠道名称"));
        }
        if clean.name.chars().count() > MAX_NAME_CHARS {
            return Err(validation(format!("渠道名称最多 {MAX_NAME_CHARS} 个字符")));
        }
        if clean.model.is_empty() {
            return Err(validation("请填写模型名称"));
        }
        if clean.model.chars().count() > MAX_MODEL_CHARS {
            return Err(validation(format!("模型名称最多 {MAX_MODEL_CHARS} 个字符")));
        }
        if clean
            .model
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(validation("模型名称里不能有空白字符"));
        }
        if !in_range(clean.context_window, CONTEXT_WINDOW) {
            return Err(validation(format!(
                "上下文窗口必须在 {} 到 {} tokens 之间",
                CONTEXT_WINDOW.0, CONTEXT_WINDOW.1
            )));
        }
        if !in_range(clean.max_output_tokens, MAX_OUTPUT_TOKENS) {
            return Err(validation(format!(
                "最大输出必须在 {} 到 {} tokens 之间",
                MAX_OUTPUT_TOKENS.0, MAX_OUTPUT_TOKENS.1
            )));
        }
        // 可用的上下文 = 窗口 − 最大输出 − 余量。最大输出不比窗口小的话，这个式子就算不出正数
        if clean.max_output_tokens >= clean.context_window {
            return Err(validation("最大输出必须小于上下文窗口"));
        }
        if let Some(value) = clean.temperature {
            check_decimal(value, TEMPERATURE, "温度必须在 0 到 2 之间")?;
        }
        if let Some(value) = clean.top_p {
            check_decimal(value, TOP_P, "Top-P 必须大于 0 且不超过 1")?;
        }
        if clean
            .system_prompt
            .as_deref()
            .is_some_and(|text| text.chars().count() > MAX_PROMPT_CHARS)
        {
            return Err(validation(format!(
                "系统提示词最多 {MAX_PROMPT_CHARS} 个字符"
            )));
        }
        if !in_range(clean.timeout_secs, TIMEOUT_SECS) {
            return Err(validation(format!(
                "响应超时必须在 {} 到 {} 秒之间",
                TIMEOUT_SECS.0, TIMEOUT_SECS.1
            )));
        }
        if let Some(value) = clean.input_price {
            check_decimal(value, PRICE, "输入单价必须是不小于 0 的数")?;
        }
        if let Some(value) = clean.output_price {
            check_decimal(value, PRICE, "输出单价必须是不小于 0 的数")?;
        }
        if clean
            .currency
            .as_deref()
            .is_some_and(|text| text.chars().count() > MAX_CURRENCY_CHARS)
        {
            return Err(validation(format!(
                "货币单位最多 {MAX_CURRENCY_CHARS} 个字符"
            )));
        }
        if let Some(value) = clean.daily_token_limit {
            if !in_range(value, DAILY_TOKENS) {
                return Err(validation(format!(
                    "每日 token 上限必须在 {} 到 {} 之间",
                    DAILY_TOKENS.0, DAILY_TOKENS.1
                )));
            }
        }
        if let Some(value) = clean.daily_cost_limit {
            check_decimal(value, DAILY_COST, "每日费用上限必须是大于 0 的数")?;
            // 没有单价就算不出花了多少钱，这个上限永远不会触发：宁可保存时就说清楚
            if clean.input_price.is_none() || clean.output_price.is_none() {
                return Err(validation(
                    "设了每日费用上限，就要填上输入单价和输出单价，否则算不出花了多少钱",
                ));
            }
        }
        Ok(clean)
    }

    pub(super) fn read_timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvidersFile {
    pub version: u32,
    /// 默认渠道的 id；没有渠道时为空。
    #[serde(default)]
    pub default_provider_id: Option<String>,
    #[serde(default)]
    pub providers: Vec<ProviderConfig>,
}

pub struct ConfigFile {
    path: PathBuf,
}

impl ConfigFile {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// 读出全部渠道。文件不存在当作没有渠道；文件存在但读不懂则报错——
    /// 绝不把一份看不懂的配置当成"空"去覆盖。
    pub fn load(&self) -> Result<ProvidersFile, AppError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Ok(ProvidersFile {
                    version: FILE_VERSION,
                    default_provider_id: None,
                    providers: Vec::new(),
                })
            }
            Err(err) => return Err(self.io_error("读取渠道配置失败", &err)),
        };

        let contents: ProvidersFile = serde_json::from_slice(&bytes).map_err(|err| {
            AppError::with_details(
                ErrorCode::Config,
                format!(
                    "渠道配置文件无法解析，已停止加载以免覆盖它：{}",
                    self.path.display()
                ),
                serde_json::json!({ "reason": err.to_string() }),
            )
        })?;
        if contents.version != FILE_VERSION {
            return Err(AppError::new(
                ErrorCode::Config,
                format!(
                    "渠道配置文件的版本是 {}，当前版本只认识 {FILE_VERSION}：{}",
                    contents.version,
                    self.path.display()
                ),
            ));
        }

        let mut seen = std::collections::HashSet::new();
        for provider in &contents.providers {
            if provider.id.trim().is_empty() || !seen.insert(provider.id.as_str()) {
                return Err(AppError::new(
                    ErrorCode::Config,
                    format!("渠道配置里有空的或重复的渠道 id：{}", self.path.display()),
                ));
            }
            provider.settings.cleaned().map_err(|err| {
                AppError::with_details(
                    ErrorCode::Config,
                    format!(
                        "渠道配置里的「{}」不合法：{}",
                        provider.settings.name, err.message
                    ),
                    serde_json::json!({ "path": self.path.to_string_lossy() }),
                )
            })?;
        }
        match &contents.default_provider_id {
            Some(id) if !seen.contains(id.as_str()) => {
                return Err(AppError::new(
                    ErrorCode::Config,
                    "渠道配置里的默认渠道不存在：请打开设置重新选一个默认渠道",
                ));
            }
            _ => {}
        }
        Ok(contents)
    }

    pub fn save(&self, contents: &ProvidersFile) -> Result<(), AppError> {
        let contents = ProvidersFile {
            version: FILE_VERSION,
            default_provider_id: contents.default_provider_id.clone(),
            providers: contents.providers.clone(),
        };
        let mut json = serde_json::to_string_pretty(&contents)
            .map_err(|err| AppError::internal(format!("序列化渠道配置失败：{err}")))?;
        json.push('\n');
        self.write_atomically(json.as_bytes())
    }

    /// 先写到同目录的临时文件，再原子地改名覆盖。中途崩溃也不会留下半截配置。
    fn write_atomically(&self, bytes: &[u8]) -> Result<(), AppError> {
        write_atomically(&self.path, bytes, "渠道配置")
    }

    fn io_error(&self, action: &str, err: &std::io::Error) -> AppError {
        AppError::with_details(
            ErrorCode::Io,
            format!("{action}：{}", self.path.display()),
            serde_json::json!({ "reason": err.to_string() }),
        )
    }
}

/// 把 `bytes` 原子地写到 `path`：先写同目录的临时文件，再改名覆盖。`what` 是这份文件的名字，
/// 用在报错里。
pub(super) fn write_atomically(path: &Path, bytes: &[u8], what: &str) -> Result<(), AppError> {
    let io_error = |action: &str, where_: &Path, err: &std::io::Error| {
        AppError::with_details(
            ErrorCode::Io,
            format!("{action}{what}失败：{}", where_.display()),
            serde_json::json!({ "reason": err.to_string() }),
        )
    };
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    fs::create_dir_all(directory).map_err(|err| io_error("创建", directory, &err))?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, bytes).map_err(|err| io_error("写入", path, &err))?;
    if let Err(err) = fs::rename(&temporary, path) {
        // 改名失败就清掉临时文件，不留垃圾
        let _ = fs::remove_file(&temporary);
        return Err(io_error("保存", path, &err));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> ProviderSettings {
        ProviderSettings {
            name: "测试渠道".to_string(),
            base_url: "https://api.example.com/v1".to_string(),
            model: "test-model".to_string(),
            ..ProviderSettings::default()
        }
    }

    fn problem(settings: &ProviderSettings) -> String {
        settings.cleaned().unwrap_err().message
    }

    fn base_url(url: &str, https_only: bool) -> Result<String, AppError> {
        normalize_base_url(url, https_only)
    }

    #[test]
    fn defaults_are_valid_and_match_the_documented_values() {
        let defaults = ProviderSettings {
            name: "N".to_string(),
            base_url: "https://a.example".to_string(),
            model: "m".to_string(),
            ..ProviderSettings::default()
        };
        assert!(defaults.cleaned().is_ok());
        assert_eq!(defaults.context_window, 128_000);
        assert_eq!(defaults.max_output_tokens, 8_192);
        assert_eq!(defaults.timeout_secs, 300);
        assert!(defaults.stream && defaults.tools && defaults.https_only);
        assert!(
            defaults.temperature.is_none()
                && defaults.top_p.is_none()
                && defaults.proxy.is_none()
                && defaults.input_price.is_none()
                && defaults.output_price.is_none()
                && defaults.currency.is_none()
                && defaults.daily_token_limit.is_none()
                && defaults.daily_cost_limit.is_none()
        );
    }

    #[test]
    fn cleaning_trims_and_turns_blank_optionals_into_none() {
        let mut messy = settings();
        messy.name = "  测试渠道  ".to_string();
        messy.base_url = " https://api.example.com/v1/// ".to_string();
        messy.model = " test-model ".to_string();
        messy.system_prompt = Some("   ".to_string());
        messy.proxy = Some("  ".to_string());
        messy.currency = Some("  ".to_string());
        let clean = messy.cleaned().unwrap();
        assert_eq!(clean.name, "测试渠道");
        assert_eq!(clean.base_url, "https://api.example.com/v1");
        assert_eq!(clean.model, "test-model");
        assert!(clean.system_prompt.is_none());
        assert!(clean.proxy.is_none() && clean.currency.is_none());

        messy.proxy = Some(" http://127.0.0.1:7890/ ".to_string());
        assert_eq!(
            messy.cleaned().unwrap().proxy.as_deref(),
            Some("http://127.0.0.1:7890")
        );
        messy.currency = Some(" ¥ ".to_string());
        assert_eq!(messy.cleaned().unwrap().currency.as_deref(), Some("¥"));
    }

    #[test]
    fn base_urls_follow_the_https_rule() {
        // 默认只许 HTTPS
        assert_eq!(
            base_url("https://api.example.com/v1", true).unwrap(),
            "https://api.example.com/v1"
        );
        assert_eq!(
            base_url("http://api.example.com/v1", true)
                .unwrap_err()
                .code,
            ErrorCode::Validation
        );
        let refused = base_url("http://192.168.1.20:11434", true).unwrap_err();
        assert!(
            refused.message.contains("必须是 HTTPS"),
            "{}",
            refused.message
        );
        assert!(
            refused.message.contains("仅允许 HTTPS"),
            "{}",
            refused.message
        );

        // 本机地址始终可以用 HTTP
        for local in [
            "http://localhost:11434",
            "http://my-ollama.localhost:11434",
            "http://LOCALHOST:11434",
            "http://127.0.0.1:11434",
            "http://127.1.2.3",
            "http://[::1]:11434",
        ] {
            assert_eq!(base_url(local, true).unwrap(), local, "{local}");
        }

        // 关掉「仅允许 HTTPS」之后，明文地址放行
        assert!(base_url("http://192.168.1.20:11434", false).is_ok());

        // 形状不对
        for bad in [
            "",
            "   ",
            "api.example.com/v1",
            "ftp://a.example",
            "https://",
            "https:///v1",
            "https://a example.com",
        ] {
            let err = base_url(bad, false).unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation, "{bad:?}");
            assert!(
                err.message.contains("Base URL"),
                "{bad:?} → {}",
                err.message
            );
        }
    }

    #[test]
    fn urls_cannot_smuggle_credentials_or_query_strings() {
        // 密钥只能走 API Key 字段；地址里夹带的账号、查询参数、片段一律拒绝，关掉 HTTPS 限制也不放宽
        for (bad, needle) in [
            ("https://user:pw@api.example.com/v1", "账号和密码"),
            ("https://user@api.example.com/v1", "账号和密码"),
            ("https://a.example/v1?api_key=abc", "查询参数"),
            ("https://a.example/v1#abc", "查询参数"),
            ("http://localhost:11434?x=1", "查询参数"),
        ] {
            let err = base_url(bad, false).unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation, "{bad}");
            assert!(err.message.contains(needle), "{bad} → {}", err.message);
            assert!(
                !err.message.contains("abc"),
                "报错里不能回显地址里的内容：{}",
                err.message
            );
            assert!(!err.message.contains("pw@"), "{}", err.message);
        }
        let long = format!("https://a.example/{}", "p".repeat(MAX_URL_CHARS));
        assert!(base_url(&long, false).unwrap_err().message.contains("太长"));
    }

    #[test]
    fn proxy_addresses_are_validated_too() {
        assert_eq!(
            normalize_proxy("http://127.0.0.1:7890").unwrap(),
            "http://127.0.0.1:7890"
        );
        assert_eq!(
            normalize_proxy("https://proxy.example.com:8443/").unwrap(),
            "https://proxy.example.com:8443"
        );
        assert_eq!(normalize_proxy("").unwrap_err().code, ErrorCode::Validation);
        for bad in [
            "socks5://127.0.0.1:1080",
            "127.0.0.1:7890",
            "http://user:pw@proxy.example.com",
            "http://proxy.example.com?x=1",
            "http://proxy.example.com#f",
        ] {
            let err = normalize_proxy(bad).unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation, "{bad}");
            assert!(err.message.contains("代理地址"), "{bad} → {}", err.message);
            assert!(!err.message.contains("pw"), "{}", err.message);
        }
    }

    #[test]
    fn names_and_models_are_checked() {
        let mut s = settings();
        s.name = "   ".to_string();
        assert!(problem(&s).contains("渠道名称"));
        s.name = "长".repeat(MAX_NAME_CHARS + 1);
        assert!(problem(&s).contains("渠道名称"));

        s = settings();
        s.model = " ".to_string();
        assert!(problem(&s).contains("模型名称"));
        s.model = "a".repeat(MAX_MODEL_CHARS + 1);
        assert!(problem(&s).contains("模型名称"));
        s.model = "gpt 4".to_string();
        assert!(problem(&s).contains("空白"));
        s.model = "a\u{0}b".to_string();
        assert!(problem(&s).contains("空白"));

        // 带斜杠、冒号、点的模型名是合法的（OpenRouter 的 anthropic/claude-…、Ollama 的 llama3:8b）
        s.model = "anthropic/claude-sonnet-4.5".to_string();
        assert!(s.cleaned().is_ok());
        s.model = "llama3:8b-instruct-q4_K_M".to_string();
        assert!(s.cleaned().is_ok());
    }

    #[test]
    fn every_numeric_field_is_bounded_on_both_sides() {
        let mut s = settings();
        for value in [limits::CONTEXT_WINDOW.0 - 1, limits::CONTEXT_WINDOW.1 + 1] {
            s.context_window = value;
            let err = s.cleaned().unwrap_err();
            assert!(
                err.message.contains("上下文窗口"),
                "{value} → {}",
                err.message
            );
        }
        for value in [limits::CONTEXT_WINDOW.0, limits::CONTEXT_WINDOW.1] {
            s.context_window = value;
            s.max_output_tokens = 1;
            assert!(s.cleaned().is_ok(), "{value}");
        }

        s = settings();
        for value in [0, limits::MAX_OUTPUT_TOKENS.1 + 1] {
            s.max_output_tokens = value;
            let err = s.cleaned().unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation);
            assert!(
                err.message.contains("最大输出"),
                "{value} → {}",
                err.message
            );
        }
        for value in [1, limits::MAX_OUTPUT_TOKENS.1] {
            s.max_output_tokens = value;
            s.context_window = limits::MAX_OUTPUT_TOKENS.1 + 1;
            assert!(s.cleaned().is_ok(), "{value}");
        }
        // 最大输出必须给输入留出地方
        s = settings();
        s.context_window = 8_000;
        s.max_output_tokens = 8_000;
        assert!(problem(&s).contains("小于上下文窗口"));

        for (field, low, high, label) in [
            (
                "timeout",
                limits::TIMEOUT_SECS.0,
                limits::TIMEOUT_SECS.1,
                "响应超时",
            ),
            (
                "daily",
                limits::DAILY_TOKENS.0,
                limits::DAILY_TOKENS.1,
                "每日 token",
            ),
        ] {
            s = settings();
            for value in [low - 1, high + 1] {
                match field {
                    "timeout" => s.timeout_secs = value,
                    _ => s.daily_token_limit = Some(value),
                }
                assert_eq!(
                    s.cleaned().unwrap_err().code,
                    ErrorCode::Validation,
                    "{field} = {value}"
                );
            }
            for value in [low, high] {
                match field {
                    "timeout" => s.timeout_secs = value,
                    _ => s.daily_token_limit = Some(value),
                }
                assert!(s.cleaned().is_ok(), "{field} = {value}");
            }
            s = settings();
            if field == "timeout" {
                s.timeout_secs = low - 1;
            } else {
                s.daily_token_limit = Some(low - 1);
            }
            assert!(problem(&s).contains(label));
        }

        for (value, label) in [
            (f64::INFINITY, "温度"),
            (2.5, "温度"),
            (-0.1, "温度"),
            (f64::NAN, "温度"),
        ] {
            s = settings();
            s.temperature = Some(value);
            assert!(problem(&s).contains(label), "{value}");
        }
        s = settings();
        s.temperature = Some(0.0);
        assert!(s.cleaned().is_ok());
        s.temperature = Some(2.0);
        assert!(s.cleaned().is_ok());

        for value in [0.0, 1.5, f64::NAN] {
            s = settings();
            s.top_p = Some(value);
            assert!(problem(&s).contains("Top-P"), "{value}");
        }
        s = settings();
        s.top_p = Some(1.0);
        assert!(s.cleaned().is_ok());

        for value in [-1.0, 100_001.0, f64::NAN, f64::INFINITY] {
            s = settings();
            s.input_price = Some(value);
            assert!(problem(&s).contains("输入单价"), "{value}");
            s = settings();
            s.output_price = Some(value);
            assert!(problem(&s).contains("输出单价"), "{value}");
        }
        s = settings();
        s.input_price = Some(0.0);
        s.output_price = Some(100_000.0);
        assert!(s.cleaned().is_ok());

        for value in [0.0, -1.0, 1_000_000_001.0] {
            s = settings();
            s.daily_cost_limit = Some(value);
            assert!(problem(&s).contains("每日费用"), "{value}");
        }
        s = settings();
        s.input_price = Some(2.0);
        s.output_price = Some(8.0);
        s.daily_cost_limit = Some(0.01);
        assert!(s.cleaned().is_ok());

        s = settings();
        s.currency = Some("人民币人民币人民币".to_string());
        assert!(problem(&s).contains("货币单位"));
        s.currency = Some("USD".to_string());
        assert!(s.cleaned().is_ok());

        s = settings();
        s.system_prompt = Some("长".repeat(MAX_PROMPT_CHARS + 1));
        assert!(problem(&s).contains("系统提示词"));
        s.system_prompt = Some("你是只读助手".to_string());
        assert!(s.cleaned().is_ok());
    }

    #[test]
    fn a_cost_limit_needs_both_prices() {
        // 没有单价就算不出钱：这样的上限永远不会触发，保存时就说清楚
        let mut s = settings();
        s.daily_cost_limit = Some(1.0);
        assert!(
            problem(&s).contains("输入单价和输出单价"),
            "{}",
            problem(&s)
        );
        s.input_price = Some(2.0);
        assert!(problem(&s).contains("单价"), "{}", problem(&s));
        s.output_price = Some(0.0);
        assert!(s.cleaned().is_ok(), "单价可以是 0（免费的渠道）");

        // 不设费用上限时，单价填不填都行
        s.daily_cost_limit = None;
        s.output_price = None;
        assert!(s.cleaned().is_ok());
    }

    #[test]
    fn missing_optional_fields_in_json_become_defaults() {
        // 表单只交必填项时，其余各项取默认值
        let input: ProviderInput = serde_json::from_str(
            r#"{"name":"N","protocol":"anthropic","baseUrl":"https://api.anthropic.com/v1","model":"m"}"#,
        )
        .unwrap();
        assert!(input.id.is_none());
        assert_eq!(input.settings.protocol, Protocol::Anthropic);
        assert_eq!(input.settings.context_window, 128_000);
        assert!(input.settings.https_only && input.settings.stream && input.settings.tools);
        assert!(input.settings.daily_token_limit.is_none());

        // 明确写成 null 的可选项等于没填
        let input: ProviderInput = serde_json::from_str(
            r#"{"id":"p1","name":"N","baseUrl":"https://a.example","model":"m","temperature":null,"dailyTokenLimit":500}"#,
        )
        .unwrap();
        assert_eq!(input.id.as_deref(), Some("p1"));
        assert_eq!(input.settings.temperature, None);
        assert_eq!(input.settings.daily_token_limit, Some(500));

        assert!(
            serde_json::from_str::<ProviderInput>(r#"{"name":"N","protocol":"smtp"}"#).is_err()
        );
    }

    #[test]
    fn configs_are_flat_json_with_frontend_field_names() {
        let config = ProviderConfig {
            id: "p1".to_string(),
            created_at: 1_700_000_000_000,
            settings: settings(),
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(
            json.contains(r#""baseUrl":"https://api.example.com/v1""#),
            "{json}"
        );
        assert!(json.contains(r#""maxOutputTokens":8192"#), "{json}");
        assert!(json.contains(r#""httpsOnly":true"#), "{json}");
        assert!(json.contains(r#""protocol":"openai_chat""#), "{json}");
        let parsed: ProviderConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, config);
        // 五种协议都能往返，各有显示名和示例地址
        assert_eq!(Protocol::ALL.len(), 5);
        for protocol in Protocol::ALL {
            let text = serde_json::to_string(&protocol).unwrap();
            assert_eq!(serde_json::from_str::<Protocol>(&text).unwrap(), protocol);
            assert!(!protocol.label().is_empty() && !protocol.example_base_url().is_empty());
            assert!(protocol.example_base_url().starts_with("http"));
        }
    }

    fn file(dir: &std::path::Path) -> ConfigFile {
        ConfigFile::new(dir.join("config").join("providers.json"))
    }

    fn config(id: &str) -> ProviderConfig {
        ProviderConfig {
            id: id.to_string(),
            created_at: 1,
            settings: settings(),
        }
    }

    fn contents(default: Option<&str>, providers: &[ProviderConfig]) -> ProvidersFile {
        ProvidersFile {
            version: FILE_VERSION,
            default_provider_id: default.map(str::to_string),
            providers: providers.to_vec(),
        }
    }

    #[test]
    fn a_missing_file_is_empty_and_nothing_is_written_until_saved() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = file(dir.path()).load().unwrap();
        assert!(loaded.providers.is_empty() && loaded.default_provider_id.is_none());
        assert!(!dir.path().join("config").exists(), "读取不该创建目录");
    }

    #[test]
    fn save_then_load_round_trips_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = file(dir.path());
        file.save(&contents(Some("a"), &[config("a"), config("b")]))
            .unwrap();

        let loaded = file.load().unwrap();
        assert_eq!(loaded.version, FILE_VERSION);
        assert_eq!(loaded.default_provider_id.as_deref(), Some("a"));
        assert_eq!(loaded.providers, vec![config("a"), config("b")]);

        let entries: Vec<String> = std::fs::read_dir(dir.path().join("config"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, ["providers.json"]);
    }

    #[test]
    fn the_file_is_readable_json_and_has_no_place_for_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let file = file(dir.path());
        // 保存时总是写当前的版本号，哪怕传进来的不是
        let mut stale = contents(None, &[config("a")]);
        stale.version = 99;
        file.save(&stale).unwrap();

        let text = std::fs::read_to_string(dir.path().join("config/providers.json")).unwrap();
        assert!(text.contains(r#""version": 1"#), "{text}");
        assert!(text.contains(r#""name": "测试渠道""#), "{text}");
        assert!(text.ends_with("}\n"));
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        let provider = &parsed["providers"][0];
        // 结构里只有设置项：没有密钥的字段可写
        let allowed = [
            "id",
            "createdAt",
            "name",
            "protocol",
            "baseUrl",
            "model",
            "contextWindow",
            "maxOutputTokens",
            "temperature",
            "topP",
            "stream",
            "tools",
            "systemPrompt",
            "timeoutSecs",
            "httpsOnly",
            "proxy",
            "inputPrice",
            "outputPrice",
            "currency",
            "dailyTokenLimit",
            "dailyCostLimit",
        ];
        for (key, _) in provider.as_object().unwrap() {
            assert!(allowed.contains(&key.as_str()), "多出来的字段 {key}");
        }
    }

    #[test]
    fn a_corrupt_file_is_reported_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let file = file(dir.path());
        let path = dir.path().join("config/providers.json");
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(&path, "{ 这不是 JSON").unwrap();

        let err = file.load().unwrap_err();
        assert_eq!(err.code, ErrorCode::Config);
        assert!(err.message.contains("无法解析"), "{}", err.message);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ 这不是 JSON");
    }

    #[test]
    fn a_future_version_is_rejected_instead_of_misread() {
        let dir = tempfile::tempdir().unwrap();
        let file = file(dir.path());
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(
            dir.path().join("config/providers.json"),
            r#"{"version": 99, "providers": []}"#,
        )
        .unwrap();
        let err = file.load().unwrap_err();
        assert_eq!(err.code, ErrorCode::Config);
        assert!(err.message.contains("版本是 99"), "{}", err.message);
    }

    #[test]
    fn invalid_entries_in_the_file_are_treated_as_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let file = file(dir.path());
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        let path = dir.path().join("config/providers.json");
        let write = |body: &str| {
            std::fs::write(&path, body).unwrap();
            file.load().unwrap_err()
        };

        let one = r#"{"id":"x","name":"A","protocol":"openai_chat","baseUrl":"https://a.example/v1","model":"m","createdAt":1}"#;
        let wrap = |provider: &str| format!(r#"{{"version":1,"providers":[{provider}]}}"#);

        let duplicate = write(&wrap(&format!("{one},{one}")));
        assert!(
            duplicate.message.contains("重复的渠道 id"),
            "{}",
            duplicate.message
        );

        let blank_id = one.replace(r#""id":"x""#, r#""id":" ""#);
        assert_ne!(blank_id, one);
        let empty_id = write(&wrap(&blank_id));
        assert!(empty_id.message.contains("渠道 id"), "{}", empty_id.message);

        let plain_http = one.replace("https://a.example/v1", "http://a.example/v1");
        assert_ne!(plain_http, one);
        let bad_url = write(&wrap(&plain_http));
        assert_eq!(bad_url.code, ErrorCode::Config);
        assert!(bad_url.message.contains("不合法"), "{}", bad_url.message);
        assert!(
            bad_url.message.contains("必须是 HTTPS"),
            "{}",
            bad_url.message
        );

        let zero_window = one.replace(r#""createdAt":1"#, r#""createdAt":1,"contextWindow":0"#);
        assert_ne!(zero_window, one);
        let zero = write(&wrap(&zero_window));
        assert!(zero.message.contains("上下文窗口"), "{}", zero.message);
    }

    #[test]
    fn a_default_that_points_nowhere_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let file = file(dir.path());
        file.save(&contents(Some("gone"), &[config("a")])).unwrap();
        let err = file.load().unwrap_err();
        assert_eq!(err.code, ErrorCode::Config);
        assert!(err.message.contains("默认渠道不存在"), "{}", err.message);
        // 没有渠道、也没有默认渠道：正常
        file.save(&contents(None, &[])).unwrap();
        assert!(file.load().unwrap().providers.is_empty());
    }
}
