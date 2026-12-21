//! 本地保管：连接配置（JSON 文件）、凭据（系统钥匙串），以及建立在两者之上的连接服务。

mod config;
mod connections;
mod secrets;
mod settings;

pub use config::ConnectionConfig;
/// 连接目标：供内部备份等模块读取连接类型与参数（仍仅限 crate 内可见）。
pub(crate) use config::ConnectionTarget;
pub use connections::{ConnectionInput, ConnectionService, ConnectionStatus, TestReport};
/// 凭据存储的抽象与"缺省 / null / 值"三态的反序列化：AI 渠道的密钥（`ai::secrets`）照同一套规矩办。
pub(crate) use secrets::{optional_change, SecretStore};
pub use secrets::{system_secret_store, ConnectionSecrets};
pub use settings::{SettingsService, Thresholds, ThresholdsOverride};

/// 测试用的进程内凭据存储：测试不碰系统钥匙串。
#[cfg(test)]
pub(crate) use secrets::memory::{FailingSecrets, MemorySecrets};
