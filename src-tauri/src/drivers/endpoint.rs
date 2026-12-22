//! 服务型数据库的连接参数：配置文件里的非敏感部分，加上从钥匙串取出的凭据。
//!
//! 这些类型只描述"连到哪里、怎么连"，不含任何执行逻辑；`vault` 把它们存进配置文件，
//! 驱动拿着它们建连接。密码、私钥口令永远不在这里出现，只在 [`Secrets`] 里。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{AppError, ErrorCode};

/// 建立连接（TCP、SSH 握手、TLS 握手、认证）总共允许的时间。
pub const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// 单条语句允许执行的时间。PG 与 MySQL 另有服务器端的超时（见各驱动的会话初始化），
/// 客户端这层是兜底：服务器端的取消先到，连接还能继续用；客户端先超时就只能丢弃连接。
pub const STATEMENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// 等待锁的默认上限。写入被别的连接挡住时，宁可尽快失败并整体回滚，也不让事务挂着等。
pub const LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// 客户端超时比服务器端晚一点，正常情况下让服务器先取消语句、连接保持可用。
pub(crate) const CLIENT_TIMEOUT_SLACK: std::time::Duration = std::time::Duration::from_secs(2);
/// 连接闲置这么久之后，下次使用前先探活。
pub const IDLE_PROBE_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

const MAX_HOST_CHARS: usize = 253;
const MAX_USER_CHARS: usize = 128;
const MAX_DATABASE_CHARS: usize = 128;

fn validation(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

/// TLS 怎么用。
///
/// | 模式 | 加密 | 校验证书 |
/// |------|------|----------|
/// | 禁用 | 否 | — |
/// | 优先 | 服务器支持就加密，不支持就明文 | 否 |
/// | 必填 | 必须 | 内置的公共根证书 + 主机名 |
/// | 自定义 CA | 必须 | 用户提供的 CA + 主机名 |
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SslMode {
    Disabled,
    #[default]
    Preferred,
    Required,
    CustomCa,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SslSettings {
    pub mode: SslMode,
    /// "自定义 CA"模式下 PEM 文件的位置（绝对路径）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<String>,
}

/// SSH 服务器的认证方式。密码和私钥口令不在这里，只进钥匙串。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SshAuth {
    #[default]
    Password,
    PrivateKey {
        /// 私钥文件的绝对路径（OpenSSH 格式，或未加密 / 加密的 PEM）。
        file: String,
    },
}

/// 一台 SSH 服务器（一跳）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshHop {
    pub host: String,
    pub port: u16,
    pub user: String,
    #[serde(default)]
    pub auth: SshAuth,
    /// 服务器主机密钥的 SHA256 指纹（`SHA256:…`）。
    ///
    /// SSH 隧道承载着数据库的全部流量，所以这里必须填写，而且对不上就不连：
    /// 指纹是唯一能确认"连到的真是那台机器"的东西。取法：
    /// `ssh-keygen -lf <(ssh-keyscan -p 端口 主机)`，或登录服务器后
    /// `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub`。
    pub host_key: String,
    /// 到这一台之前还要经过的跳板机。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jump: Option<Box<SshHop>>,
}

/// 服务型数据库（MySQL / PostgreSQL）的连接设置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerTarget {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// 要打开的数据库；留空时 PostgreSQL 用用户的默认库，MySQL 不选库。
    #[serde(default)]
    pub database: String,
    #[serde(default)]
    pub ssl: SslSettings,
    /// 经 SSH 隧道连接时，`host` / `port` 是数据库在隧道另一端（最后一台 SSH 服务器）看来的地址。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshHop>,
}

/// 一条连接用到的全部凭据，从钥匙串取出后放在内存里。
///
/// 没有实现会打印内容的 `Debug`：凭据不能进日志。
#[derive(Clone, Default)]
pub struct Secrets {
    pub password: Option<String>,
    pub ssh_password: Option<String>,
    pub ssh_key_passphrase: Option<String>,
    pub jump_password: Option<String>,
    pub jump_key_passphrase: Option<String>,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 只显示有没有，不显示内容
        let flag = |value: &Option<String>| if value.is_some() { "有" } else { "无" };
        f.debug_struct("Secrets")
            .field("password", &flag(&self.password))
            .field("ssh_password", &flag(&self.ssh_password))
            .field("ssh_key_passphrase", &flag(&self.ssh_key_passphrase))
            .field("jump_password", &flag(&self.jump_password))
            .field("jump_key_passphrase", &flag(&self.jump_key_passphrase))
            .finish()
    }
}

/// 校验主机名或 IP 地址：非空、不含空白与控制字符。
pub fn check_host(field: &str, value: &str) -> Result<(), AppError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(validation(format!("请填写{field}")));
    }
    if value.chars().count() > MAX_HOST_CHARS {
        return Err(validation(format!("{field}太长了")));
    }
    let simple = value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | ':' | '[' | ']'));
    if !simple {
        return Err(validation(format!(
            "{field}只能是字母、数字、`.`、`-`、`:`（IPv6 可以写成 `[::1]`）"
        )));
    }
    Ok(())
}

/// 去掉 IPv6 字面量的方括号，交给解析器或证书校验用。
pub fn host_without_brackets(host: &str) -> &str {
    host.trim()
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host.trim())
}

pub fn check_port(field: &str, port: u16) -> Result<(), AppError> {
    if port == 0 {
        Err(validation(format!("{field}必须在 1 到 65535 之间")))
    } else {
        Ok(())
    }
}

fn check_user(field: &str, value: &str) -> Result<(), AppError> {
    if value.trim().is_empty() {
        return Err(validation(format!("请填写{field}")));
    }
    if value.chars().count() > MAX_USER_CHARS || value.chars().any(char::is_control) {
        return Err(validation(format!("{field}含有无效字符")));
    }
    Ok(())
}

fn check_database(value: &str) -> Result<(), AppError> {
    if value.chars().count() > MAX_DATABASE_CHARS || value.chars().any(char::is_control) {
        return Err(validation("数据库名含有无效字符"));
    }
    Ok(())
}

/// MongoDB 数据库名硬限制：非空、不超过 63 字节、不含 `/\. "$*<>:|?`、任何空白字符与控制字符。
pub fn check_mongo_db_name(field: &str, value: &str) -> Result<(), AppError> {
    if value.is_empty() {
        return Err(validation(format!("{field}不能为空")));
    }
    if value.len() > 63 {
        return Err(validation(format!("{field}不能超过 63 字节")));
    }
    if value.chars().any(|c| {
        c.is_control()
            || c.is_whitespace()
            || matches!(
                c,
                '/' | '\\' | '.' | '"' | '$' | '*' | '<' | '>' | ':' | '|' | '?'
            )
    }) {
        return Err(validation(format!("{field}包含 MongoDB 不允许的字符")));
    }
    Ok(())
}

/// 解析并规范化 SHA256 指纹。接受 `SHA256:` 前缀可省略、标准或 URL 安全的 base64、带或不带填充。
pub fn normalize_fingerprint(text: &str) -> Option<String> {
    let body = text.trim();
    let body = body
        .strip_prefix("SHA256:")
        .or_else(|| body.strip_prefix("sha256:"))
        .unwrap_or(body);
    let body: String = body
        .chars()
        .filter(|c| !matches!(c, '=' | ' ' | '\n' | '\t'))
        .collect();
    let decoded = if body.contains('-') || body.contains('_') {
        data_encoding::BASE64URL_NOPAD
            .decode(body.as_bytes())
            .ok()?
    } else {
        data_encoding::BASE64_NOPAD.decode(body.as_bytes()).ok()?
    };
    if decoded.len() != 32 {
        return None;
    }
    Some(format!("SHA256:{body}"))
}

impl SslSettings {
    pub fn validate(&self) -> Result<(), AppError> {
        match self.mode {
            SslMode::CustomCa => {
                let Some(ca_file) = &self.ca_file else {
                    return Err(validation("自定义 CA 模式需要选择一个 CA 证书文件"));
                };
                if !crate::file_paths::is_absolute_file_path(Path::new(ca_file))
                    || ca_file.contains('\0')
                {
                    return Err(validation("CA 证书文件需要绝对路径"));
                }
                if !ca_file.trim().is_empty() {
                    return Ok(());
                }
                Err(validation("请选择 CA 证书文件"))
            }
            _ => Ok(()),
        }
    }

    /// "自定义 CA"模式下 CA 文件的位置。
    pub fn ca_file(&self) -> Option<PathBuf> {
        match self.mode {
            SslMode::CustomCa => self.ca_file.as_deref().map(PathBuf::from),
            _ => None,
        }
    }
}

impl SshAuth {
    pub fn validate(&self) -> Result<(), AppError> {
        if let SshAuth::PrivateKey { file } = self {
            if !crate::file_paths::is_absolute_file_path(Path::new(file)) || file.contains('\0') {
                return Err(validation("SSH 私钥文件需要绝对路径"));
            }
        }
        Ok(())
    }
}

impl SshHop {
    /// 校验这一跳（不递归跳板机）。
    pub fn validate_self(&self, position: &str) -> Result<(), AppError> {
        check_host(&format!("{position}的主机"), &self.host)?;
        check_port(&format!("{position}的端口"), self.port)?;
        check_user(&format!("{position}的用户名"), &self.user)?;
        self.auth.validate()?;
        if normalize_fingerprint(&self.host_key).is_none() {
            return Err(validation(format!(
                "{position}的主机密钥指纹不是合法的 SHA256 指纹（形如 SHA256:nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8）"
            )));
        }
        Ok(())
    }

    /// 校验整条链。跳板机最多一层，环状的配置直接拒绝。
    pub fn validate_chain(&self) -> Result<(), AppError> {
        let hop: &SshHop = self;
        hop.validate_self("SSH")?;
        if let Some(jump) = &hop.jump {
            jump.validate_self("跳板机")?;
            if jump.jump.is_some() {
                return Err(validation("跳板机只能有一层"));
            }
        }
        Ok(())
    }

    /// 从最外层（最先连上的跳板机）到最里层（配置里的这一台）的全部跳。
    pub fn chain(&self) -> Vec<&SshHop> {
        let mut hops = Vec::new();
        let mut current = Some(self);
        while let Some(hop) = current.take() {
            hops.push(hop);
            current = hop.jump.as_deref();
        }
        hops.reverse();
        hops
    }
}

/// Redis 逻辑库号上限（默认 0..15，部分服务器配置更多库，封顶 255 防止输入过大数字）。
pub const MAX_REDIS_DB: u16 = 255;

impl ServerTarget {
    pub fn validate(&self) -> Result<(), AppError> {
        check_host("主机地址", &self.host)?;
        check_port("端口", self.port)?;
        check_user("用户名", &self.user)?;
        check_database(&self.database)?;
        self.ssl.validate()?;
        if let Some(ssh) = &self.ssh {
            ssh.validate_chain()?;
        }
        Ok(())
    }

    /// Redis 连接校验：用户名允许留空（传统 requirepass 模式），库号留空为 0，非空必须是 0..=255 整数。
    pub fn validate_redis(&self) -> Result<(), AppError> {
        check_host("主机地址", &self.host)?;
        check_port("端口", self.port)?;
        if self.user.chars().count() > MAX_USER_CHARS || self.user.chars().any(char::is_control) {
            return Err(validation("用户名含有无效字符"));
        }
        let _ = self.redis_db()?;
        self.ssl.validate()?;
        if let Some(ssh) = &self.ssh {
            ssh.validate_chain()?;
        }
        Ok(())
    }

    /// MongoDB 连接校验：用户名、默认数据库、认证库均允许留空（本地无认证实例或仅设默认库）；
    /// 非空库名遵循 MongoDB 63 字节与非法字符约束。
    pub fn validate_mongo(&self, auth_source: Option<&str>) -> Result<(), AppError> {
        check_host("主机地址", &self.host)?;
        check_port("端口", self.port)?;
        if self.user.chars().count() > MAX_USER_CHARS || self.user.chars().any(char::is_control) {
            return Err(validation("用户名含有无效字符"));
        }
        if !self.database.trim().is_empty() {
            check_mongo_db_name("默认数据库", self.database.trim())?;
        }
        if let Some(src) = auth_source.map(str::trim).filter(|s| !s.is_empty()) {
            check_mongo_db_name("认证数据库（authSource）", src)?;
        }
        self.ssl.validate()?;
        if let Some(ssh) = &self.ssh {
            ssh.validate_chain()?;
        }
        Ok(())
    }

    /// 解析 Redis 逻辑库号：留空按 0 处理，拒绝负数、非数字、前导/尾随以外的杂质或超范围数字。
    pub fn redis_db(&self) -> Result<u16, AppError> {
        let trimmed = self.database.trim();
        if trimmed.is_empty() {
            return Ok(0);
        }
        if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return Err(validation(format!(
                "Redis 逻辑库号必须是 0 到 {MAX_REDIS_DB} 之间的整数"
            )));
        }
        let db: u16 = trimmed.parse().map_err(|_| {
            validation(format!(
                "Redis 逻辑库号必须是 0 到 {MAX_REDIS_DB} 之间的整数"
            ))
        })?;
        if db > MAX_REDIS_DB {
            return Err(validation(format!("Redis 逻辑库号不能超过 {MAX_REDIS_DB}")));
        }
        Ok(db)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_are_normalized_and_bad_ones_rejected() {
        // 一个真实的 SHA256 指纹（OpenSSH 的写法：标准 base64、不带填充）
        let ok = "SHA256:nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8";
        assert_eq!(normalize_fingerprint(ok).as_deref(), Some(ok));
        assert_eq!(
            normalize_fingerprint("nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8").as_deref(),
            Some(ok)
        );
        assert_eq!(
            normalize_fingerprint(" sha256:nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8= ")
                .as_deref(),
            Some(ok)
        );
        // 含 + / 的指纹也能正常处理
        assert!(
            normalize_fingerprint("SHA256:AAAAA+/AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA").is_some()
        );
        for bad in [
            "",
            "SHA256:",
            "SHA256:abc",
            "MD5:01:02:03",
            "SHA256:not*base64",
        ] {
            assert!(normalize_fingerprint(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn server_targets_are_checked_field_by_field() {
        let valid = ServerTarget {
            host: "db.example.com".to_string(),
            port: 5432,
            user: "yan".to_string(),
            database: String::new(),
            ssl: SslSettings::default(),
            ssh: None,
        };
        assert!(valid.validate().is_ok());

        let mut bad = valid.clone();
        bad.host = String::new();
        assert!(bad.validate().unwrap_err().message.contains("主机地址"));
        bad = valid.clone();
        bad.host = "host; drop".to_string();
        assert!(bad.validate().is_err());
        bad = valid.clone();
        bad.port = 0;
        assert!(bad.validate().unwrap_err().message.contains("端口"));
        bad = valid.clone();
        bad.user = " ".to_string();
        assert!(bad.validate().unwrap_err().message.contains("用户名"));
        bad = valid.clone();
        bad.ssl = SslSettings {
            mode: SslMode::CustomCa,
            ca_file: Some("relative.pem".to_string()),
        };
        assert!(bad.validate().unwrap_err().message.contains("绝对路径"));
        bad = valid.clone();
        bad.ssl = SslSettings {
            mode: SslMode::CustomCa,
            ca_file: None,
        };
        assert!(bad.validate().unwrap_err().message.contains("CA 证书"));
    }

    #[test]
    fn native_certificate_and_key_paths_are_accepted() {
        let path = std::env::temp_dir()
            .join("证书 和密钥.pem")
            .to_string_lossy()
            .into_owned();
        let ssl = SslSettings {
            mode: SslMode::CustomCa,
            ca_file: Some(path.clone()),
        };
        ssl.validate().unwrap();
        SshAuth::PrivateKey { file: path }.validate().unwrap();
    }

    #[test]
    fn ssh_chains_are_checked_and_limited_to_one_jump() {
        let hop = |host: &str, jump: Option<Box<SshHop>>| SshHop {
            host: host.to_string(),
            port: 22,
            user: "yan".to_string(),
            auth: SshAuth::Password,
            host_key: "SHA256:nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8".to_string(),
            jump,
        };
        let mut inner = hop("inner", None);
        inner.host_key = "nope".to_string();
        assert!(inner.validate_chain().unwrap_err().message.contains("指纹"));

        let chain = hop("inner", Some(Box::new(hop("jump", None))));
        assert_eq!(chain.chain().len(), 2);
        assert!(chain.validate_chain().is_ok());
        // 从最外层（跳板机）到最里层
        assert_eq!(chain.chain()[0].host, "jump");
        assert_eq!(chain.chain()[1].host, "inner");
        let mut single = hop("only", None);
        single.host = "only".to_string();
        assert_eq!(single.chain().len(), 1);

        let mut nested = hop(
            "inner",
            Some(Box::new(hop("jump", Some(Box::new(hop("outer", None)))))),
        );
        assert!(nested
            .validate_chain()
            .unwrap_err()
            .message
            .contains("只能有一层"));
        nested.jump.as_mut().unwrap().host = String::new();
        assert!(nested
            .validate_chain()
            .unwrap_err()
            .message
            .contains("跳板机的主机"));

        let mut key = hop("inner", None);
        key.auth = SshAuth::PrivateKey {
            file: "~/.ssh/id_ed25519".to_string(),
        };
        assert!(key
            .validate_chain()
            .unwrap_err()
            .message
            .contains("绝对路径"));
    }

    #[test]
    fn ipv6_hosts_lose_their_brackets_for_the_layers_below() {
        assert_eq!(host_without_brackets("[::1]"), "::1");
        assert_eq!(host_without_brackets(" db.example.com "), "db.example.com");
        assert!(check_host("主机地址", "[::1]").is_ok());
    }

    #[test]
    fn secrets_never_print_their_contents() {
        let secrets = Secrets {
            password: Some("s3cret".to_string()),
            ..Secrets::default()
        };
        let text = format!("{secrets:?}");
        assert!(
            text.contains("password") && text.contains("有") && !text.contains("无无无无无"),
            "{text}"
        );
        assert!(
            !text.contains("s3cret"),
            "凭据不能出现在 Debug 输出里：{text}"
        );
    }

    #[test]
    fn settings_round_trip_through_json_in_the_frontend_shape() {
        let target = ServerTarget {
            host: "db.internal".to_string(),
            port: 3306,
            user: "app".to_string(),
            database: "shop".to_string(),
            ssl: SslSettings {
                mode: SslMode::CustomCa,
                ca_file: Some("/certs/ca.pem".to_string()),
            },
            ssh: Some(SshHop {
                host: "bastion".to_string(),
                port: 2222,
                user: "deploy".to_string(),
                auth: SshAuth::PrivateKey {
                    file: "/keys/id_ed25519".to_string(),
                },
                host_key: "SHA256:nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8".to_string(),
                jump: None,
            }),
        };
        let json = serde_json::to_string(&target).unwrap();
        assert!(
            json.contains(r#""ssl":{"mode":"custom_ca","caFile":"/certs/ca.pem"}"#),
            "{json}"
        );
        assert!(
            json.contains(r#""auth":{"private_key":{"file":"/keys/id_ed25519"}}"#),
            "{json}"
        );
        let parsed: ServerTarget = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, target);

        let minimal: ServerTarget =
            serde_json::from_str(r#"{"host":"h","port":1,"user":"u","ssl":{"mode":"required"}}"#)
                .unwrap();
        assert_eq!(minimal.ssl.mode, SslMode::Required);
        assert!(minimal.ssh.is_none() && minimal.database.is_empty());
    }

    #[test]
    fn redis_targets_allow_empty_user_and_validate_db_index() {
        let mut target = ServerTarget {
            host: "127.0.0.1".to_string(),
            port: 6379,
            user: String::new(),
            database: String::new(),
            ssl: SslSettings::default(),
            ssh: None,
        };
        assert!(target.validate_redis().is_ok());
        assert_eq!(target.redis_db().unwrap(), 0);

        target.database = "15".to_string();
        assert_eq!(target.redis_db().unwrap(), 15);
        target.database = "255".to_string();
        assert_eq!(target.redis_db().unwrap(), 255);

        for bad in ["-1", "256", "db0", "0;FLUSHALL", "1.5"] {
            target.database = bad.to_string();
            assert!(target.validate_redis().is_err(), "应当拒绝库号：{bad}");
        }
        target.database = "0".to_string();
        target.user = "bad\nuser".to_string();
        assert!(target.validate_redis().is_err());
    }
}
