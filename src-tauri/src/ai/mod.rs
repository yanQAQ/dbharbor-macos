//! AI 渠道与 Provider 层：渠道配置、密钥、协议适配、流式、上下文预算、用量与预算。
//!
//! 这一层只负责"把请求发出去、把响应读回来、记账"（`ProviderService`）。对话循环、能用的工具、
//! 与闸门的联动在 [`chat`]（P6）。除了 `chat` 里的工具，这里没有任何执行 SQL 的代码。
//!
//! 密钥的规矩：API Key 与自定义请求头只存在于钥匙串和本进程的内存里，不经过 WebView
//! （HTTP 请求全部在 Rust 侧发出，CSP 也不许前端联网）。

mod budget;
pub mod chat;
mod config;
pub mod http;
pub mod protocol;
mod redact;
mod secrets;
mod service;
pub mod sse;
mod usage;

pub use chat::{
    ChatEvent, ChatService, ConversationSummary, Preferences, ProposalDecision, SchemaGroup,
    StoredMessage, TurnInput, TurnOutcome,
};
pub use config::ProviderInput;
pub use protocol::{ChatRequest, StreamEvent};
pub use secrets::ProviderSecrets;
pub use service::{
    ChatOutcome, ContextReport, ProviderService, ProviderView, TestReport, UsageReport,
};
pub use usage::DayUsage;
