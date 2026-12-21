//! Redis 异步驱动（纯 Rust，零 `unsafe`）。
//!
//! 传输层直接复用 [`crate::drivers::net::Link`]，因此天然支持：
//! - 直连 / SSH 隧道 / 双跳跳板机（严格 SHA256 主机密钥指纹校验）
//! - 四档 TLS（禁用 / 优先自动回落明文 / 必填内置根证书 / 自定义 CA）与隧道 SNI 精确主机名校验
//! - 密码（传统 `requirepass` 与 Redis 6+ ACL `username + password`）仅从内存传递，不落盘、不进日志
//!
//! 只读语义：Redis 协议在单机/主节点上没有类似 PostgreSQL `default_transaction_read_only` 的会话开关，
//! 因此只读连接在**驱动层**和**安全闸门层**双重硬拦截一切写命令，仅放行 [`policy`] 中的 L0 只读白名单；
//! 若服务端账号本身配置了只读 ACL，服务端也会独立强制执行。

#[cfg(test)]
mod fixture;
pub mod policy;
pub mod resp;

use std::{
    collections::HashSet,
    future::Future,
    pin::Pin,
    sync::Mutex as StdMutex,
    time::{Duration, Instant},
};

use serde::Serialize;
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::TcpStream,
    sync::Mutex,
};
use tokio_rustls::client::TlsStream;

use crate::{
    drivers::{
        endpoint::{
            Secrets, ServerTarget, CLIENT_TIMEOUT_SLACK, CONNECT_TIMEOUT, IDLE_PROBE_AFTER,
            MAX_REDIS_DB,
        },
        net::{
            explain_io,
            tls::{self, TlsClient},
            Link,
        },
        session::OpError,
        SessionLimits,
    },
    error::{AppError, ErrorCode},
};

use self::{
    policy::{classify_command, format_command_display, CommandClass, MAX_KEY_BYTES},
    resp::{
        encode_command, encode_pipeline, format_bytes_preview, format_resp, read_value, RespValue,
    },
};

/// 控制台输出最大字符数，防超大响应把界面卡死。
const MAX_CONSOLE_OUTPUT_CHARS: usize = 64 * 1024;
/// 详情页展示单个 String 值的最大字节数（256 KiB）；超过则截断并禁止在文本框中直接覆写以防丢数据。
const MAX_STRING_PREVIEW_BYTES: usize = 256 * 1024;
/// 每次 `SCAN` 允许的最大 `COUNT`。
const MAX_SCAN_COUNT: u32 = 500;
/// 集合/列表/哈希单次详情读取上限。
const MAX_DETAIL_ITEMS: usize = 500;
/// 最多扫描几轮以凑满带类型筛选的结果（避免在百万大库里因为过滤罕见类型把主线程/网络锁死）。
const MAX_FILTERED_SCAN_ROUNDS: usize = 8;
/// `SslMode::Preferred` 探测 TLS 握手的短超时：明文 Redis 端口不会响应 ClientHello，需快速回退而非卡死 10 秒。
const PREFERRED_TLS_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RedisDbInfo {
    pub index: u16,
    pub keys: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RedisOverview {
    pub engine: String,
    pub version: String,
    pub db_index: u16,
    pub db_size: u64,
    pub databases: Vec<RedisDbInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_memory: Option<String>,
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RedisKeySummary {
    pub key: String,
    pub key_type: String,
    /// 剩余秒数；`-1` 表示永不过期，`-2` 表示已不存在。
    pub ttl_secs: i64,
    /// 键名包含非 UTF-8 字节时为 `true`，此时 `key` 仅为十六进制预览文本。
    #[serde(default)]
    pub binary_key: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RedisScanPage {
    pub cursor: String,
    pub finished: bool,
    pub keys: Vec<RedisKeySummary>,
    pub db_size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RedisHashEntry {
    pub field: String,
    pub value: String,
    pub binary: bool,
    #[serde(default)]
    pub field_binary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RedisListItem {
    pub index: i64,
    pub value: String,
    pub binary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RedisSetItem {
    pub value: String,
    pub binary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RedisZSetEntry {
    pub member: String,
    pub score: String,
    pub binary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RedisStreamEntry {
    pub id: String,
    pub fields: Vec<RedisHashEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RedisValue {
    String {
        text: String,
        binary: bool,
        bytes: usize,
        truncated: bool,
    },
    Hash {
        total: u64,
        entries: Vec<RedisHashEntry>,
        truncated: bool,
    },
    List {
        total: u64,
        items: Vec<RedisListItem>,
        truncated: bool,
    },
    Set {
        total: u64,
        members: Vec<RedisSetItem>,
        truncated: bool,
    },
    #[serde(rename = "zset")]
    ZSet {
        total: u64,
        entries: Vec<RedisZSetEntry>,
        truncated: bool,
    },
    Stream {
        total: u64,
        entries: Vec<RedisStreamEntry>,
        truncated: bool,
    },
    Unknown {
        #[serde(rename = "rawType")]
        raw_type: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RedisKeyDetail {
    pub key: String,
    pub key_type: String,
    pub ttl_secs: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    pub value: RedisValue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RedisCommandResult {
    pub command: String,
    pub output: String,
    pub raw_type: String,
    pub elapsed_ms: u64,
}

enum StreamKind {
    Plain(BufReader<TcpStream>),
    Tls(Box<BufReader<TlsStream<TcpStream>>>),
}

struct RedisConn {
    /// 保活 SSH 隧道等传输链路；丢弃连接时一并释放，重连时重建链路。
    _link: Link,
    stream: StreamKind,
}

impl RedisConn {
    async fn send_and_read(&mut self, args: &[Vec<u8>]) -> Result<RespValue, OpError> {
        let bytes = encode_command(args);
        self.write_all(&bytes).await?;
        self.read_one().await
    }

    async fn send_pipeline(
        &mut self,
        commands: &[Vec<Vec<u8>>],
    ) -> Result<Vec<RespValue>, OpError> {
        if commands.is_empty() {
            return Ok(Vec::new());
        }
        let bytes = encode_pipeline(commands);
        self.write_all(&bytes).await?;
        let mut results = Vec::with_capacity(commands.len());
        for _ in 0..commands.len() {
            results.push(self.read_one().await?);
        }
        Ok(results)
    }

    async fn write_all(&mut self, bytes: &[u8]) -> Result<(), OpError> {
        let res = match &mut self.stream {
            StreamKind::Plain(r) => {
                let inner = r.get_mut();
                match inner.write_all(bytes).await {
                    Ok(()) => inner.flush().await,
                    Err(e) => Err(e),
                }
            }
            StreamKind::Tls(r) => {
                let inner = r.get_mut();
                match inner.write_all(bytes).await {
                    Ok(()) => inner.flush().await,
                    Err(e) => Err(e),
                }
            }
        };
        res.map_err(io_lost)
    }

    async fn read_one(&mut self) -> Result<RespValue, OpError> {
        let res = match &mut self.stream {
            StreamKind::Plain(r) => read_value(r).await,
            StreamKind::Tls(r) => read_value(r.as_mut()).await,
        };
        res.map_err(io_lost)
    }
}

fn io_lost(err: std::io::Error) -> OpError {
    if let Some(tls_err) = tls::explain(&err) {
        return OpError::lost(tls_err);
    }
    OpError::lost(AppError::with_details(
        ErrorCode::Connection,
        format!("与 Redis 的连接中断：{}", explain_io(&err)),
        serde_json::json!({ "reason": err.to_string() }),
    ))
}

fn redis_reply_error(raw: &str) -> AppError {
    let upper = raw.to_ascii_uppercase();
    if upper.starts_with("NOAUTH") || upper.starts_with("WRONGPASS") {
        return AppError::new(
            ErrorCode::Connection,
            "Redis 认证失败：密码或 ACL 用户名不正确（或服务器需要密码）",
        );
    }
    if upper.starts_with("NOPERM") {
        return AppError::new(
            ErrorCode::Blocked,
            format!("当前 Redis 账号没有执行该命令的权限：{raw}"),
        );
    }
    if upper.starts_with("READONLY") {
        return AppError::new(
            ErrorCode::Blocked,
            "目标 Redis 节点当前处于只读副本状态，拒绝写入",
        );
    }
    AppError::new(ErrorCode::Database, format!("Redis 返回错误：{raw}"))
}

struct State {
    conn: Option<RedisConn>,
    db: u16,
    idle_since: Instant,
    /// `SslMode::Preferred` 已确认对端是明文端口时记住回退结果，避免每次重连再等探测超时。
    plain_fallback: bool,
}

pub struct RedisDriver {
    target: ServerTarget,
    secrets: Secrets,
    read_only: bool,
    limits: SessionLimits,
    state: Mutex<State>,
    engine: StdMutex<String>,
    version: StdMutex<String>,
}

impl RedisDriver {
    pub async fn connect_with_limits(
        target: &ServerTarget,
        secrets: &Secrets,
        read_only: bool,
        limits: SessionLimits,
    ) -> Result<Self, AppError> {
        let initial_db = target.redis_db()?;
        let (mut conn, plain_fallback) =
            Self::establish(target, secrets, initial_db, false).await?;
        // 探测版本时若网络断开或超时必须报错放弃这条连接，绝不把失步的流留进会话
        let version = Self::probe_version(&mut conn, limits.statement_timeout)
            .await
            .map_err(|op| op.error)?;
        let engine = if version.is_empty() {
            "Redis".to_string()
        } else {
            format!("Redis {version}")
        };
        Ok(Self {
            target: target.clone(),
            secrets: secrets.clone(),
            read_only,
            limits,
            state: Mutex::new(State {
                conn: Some(conn),
                db: initial_db,
                idle_since: Instant::now(),
                plain_fallback,
            }),
            engine: StdMutex::new(engine),
            version: StdMutex::new(version),
        })
    }

    pub fn engine_label(&self) -> String {
        self.engine
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "Redis".to_string())
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub async fn current_db(&self) -> u16 {
        self.state.lock().await.db
    }

    /// 建立一条已认证、已选好目标逻辑库的连接（含 SSH 隧道重建）。
    async fn establish(
        target: &ServerTarget,
        secrets: &Secrets,
        db: u16,
        plain_fallback: bool,
    ) -> Result<(RedisConn, bool), AppError> {
        let link = Link::open_redis(target, secrets).await?;
        let (stream, used_plain) = Self::open_transport(&link, plain_fallback).await?;
        let mut conn = RedisConn {
            _link: link,
            stream,
        };
        let timeout = CONNECT_TIMEOUT;

        // 1. 认证：填了密码或显式 ACL 用户名时必须发 AUTH（避免 nopass ACL 用户被静默当成 default）
        let user = target.user.trim();
        let password = secrets.password.as_deref().unwrap_or("");
        if !password.is_empty() || !user.is_empty() {
            let auth_cmd = if user.is_empty() {
                vec![b"AUTH".to_vec(), password.as_bytes().to_vec()]
            } else {
                vec![
                    b"AUTH".to_vec(),
                    user.as_bytes().to_vec(),
                    password.as_bytes().to_vec(),
                ]
            };
            let reply = Self::exec_bounded(&mut conn, &auth_cmd, timeout)
                .await
                .map_err(|op| op.error)?;
            if let RespValue::Error(msg) = reply {
                return Err(redis_reply_error(&msg));
            }
        }

        // 2. PING 确认协议联通且未要求认证
        let ping = Self::exec_bounded(&mut conn, &[b"PING".to_vec()], timeout)
            .await
            .map_err(|op| op.error)?;
        if let RespValue::Error(msg) = ping {
            return Err(redis_reply_error(&msg));
        }

        // 3. 选择逻辑库
        if db > 0 {
            let select = vec![b"SELECT".to_vec(), db.to_string().into_bytes()];
            let reply = Self::exec_bounded(&mut conn, &select, timeout)
                .await
                .map_err(|op| op.error)?;
            if let RespValue::Error(msg) = reply {
                return Err(redis_reply_error(&msg));
            }
        }
        Ok((conn, used_plain))
    }

    async fn open_transport(
        link: &Link,
        plain_fallback: bool,
    ) -> Result<(StreamKind, bool), AppError> {
        match link.tls() {
            TlsClient::Plain => {
                let tcp = link.connect().await?;
                Ok((StreamKind::Plain(BufReader::new(tcp)), false))
            }
            TlsClient::Secure { config, required } => {
                if !*required && plain_fallback {
                    let tcp = link.connect().await?;
                    return Ok((StreamKind::Plain(BufReader::new(tcp)), true));
                }
                let tcp = link.connect().await?;
                let server_name = tls::server_name(link.server_name())?;
                let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::clone(config));
                let handshake_timeout = if *required {
                    CONNECT_TIMEOUT
                } else {
                    PREFERRED_TLS_PROBE_TIMEOUT
                };
                match tokio::time::timeout(handshake_timeout, connector.connect(server_name, tcp))
                    .await
                {
                    Ok(Ok(tls_stream)) => {
                        Ok((StreamKind::Tls(Box::new(BufReader::new(tls_stream))), false))
                    }
                    Ok(Err(err)) => {
                        if *required {
                            return Err(tls::explain(&err).unwrap_or_else(|| {
                                AppError::new(ErrorCode::Tls, format!("Redis TLS 握手失败：{err}"))
                            }));
                        }
                        // "优先"模式：服务器未开启 TLS 时回退到明文 TCP（仅允许握手阶段回退）
                        let tcp = link.connect().await?;
                        Ok((StreamKind::Plain(BufReader::new(tcp)), true))
                    }
                    Err(_) => {
                        if *required {
                            Err(AppError::new(
                                ErrorCode::Tls,
                                format!(
                                    "Redis TLS 握手超过 {} 秒未完成",
                                    CONNECT_TIMEOUT.as_secs()
                                ),
                            ))
                        } else {
                            // 对端明文端口不会主动发 ServerHello，短探测超时后按"优先"约定回退明文
                            let tcp = link.connect().await?;
                            Ok((StreamKind::Plain(BufReader::new(tcp)), true))
                        }
                    }
                }
            }
        }
    }

    /// 探测版本号：ACL 拒绝 `INFO` 时返回空串继续可用；网络中断或超时必须向上返回，避免把失步连接放回池中。
    async fn probe_version(conn: &mut RedisConn, timeout: Duration) -> Result<String, OpError> {
        let cmd = vec![b"INFO".to_vec(), b"server".to_vec()];
        let reply = Self::exec_bounded(conn, &cmd, timeout).await?;
        let RespValue::Bulk(bytes) = reply else {
            return Ok(String::new());
        };
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            if let Some(ver) = line.strip_prefix("redis_version:") {
                return Ok(ver.trim().to_string());
            }
        }
        Ok(String::new())
    }

    async fn exec_bounded(
        conn: &mut RedisConn,
        args: &[Vec<u8>],
        timeout: Duration,
    ) -> Result<RespValue, OpError> {
        match tokio::time::timeout(timeout, conn.send_and_read(args)).await {
            Ok(res) => res,
            Err(_) => Err(OpError::lost(AppError::new(
                ErrorCode::Timeout,
                format!(
                    "Redis 命令执行超过 {} 秒未返回，已断开连接",
                    timeout.as_secs()
                ),
            ))),
        }
    }

    async fn exec_pipeline_bounded(
        conn: &mut RedisConn,
        commands: &[Vec<Vec<u8>>],
        timeout: Duration,
    ) -> Result<Vec<RespValue>, OpError> {
        match tokio::time::timeout(timeout, conn.send_pipeline(commands)).await {
            Ok(res) => res,
            Err(_) => Err(OpError::lost(AppError::new(
                ErrorCode::Timeout,
                format!(
                    "Redis 批量命令超过 {} 秒未返回，已断开连接",
                    timeout.as_secs()
                ),
            ))),
        }
    }

    fn command_timeout(&self) -> Duration {
        self.limits
            .statement_timeout
            .saturating_add(CLIENT_TIMEOUT_SLACK)
    }

    /// 借用连接执行只读操作；闲置超期自动探活，断线自动重连并重试一次。
    async fn run_read<T, F>(&self, mut op: F) -> Result<T, AppError>
    where
        F: for<'a> FnMut(
            &'a mut RedisConn,
            u16,
        ) -> Pin<Box<dyn Future<Output = Result<T, OpError>> + Send + 'a>>,
    {
        let mut guard = self.state.lock().await;
        let db = guard.db;
        // 闲置过久先 PING 探活
        let stale = guard.idle_since.elapsed() >= IDLE_PROBE_AFTER;
        if stale {
            if let Some(conn) = guard.conn.as_mut() {
                let alive = Self::exec_bounded(conn, &[b"PING".to_vec()], Duration::from_secs(5))
                    .await
                    .is_ok_and(|v| !matches!(v, RespValue::Error(_)));
                if !alive {
                    guard.conn = None;
                }
            }
        }

        let mut attempts = 0usize;
        loop {
            attempts += 1;
            let plain_fallback = guard.plain_fallback;
            if guard.conn.is_none() {
                let (fresh, used_plain) =
                    Self::establish(&self.target, &self.secrets, db, plain_fallback).await?;
                guard.conn = Some(fresh);
                guard.plain_fallback = used_plain;
            }
            let conn = guard.conn.as_mut().expect("刚放进去的连接");
            match op(conn, db).await {
                Ok(value) => {
                    guard.idle_since = Instant::now();
                    return Ok(value);
                }
                Err(err) => {
                    if err.connection_lost {
                        guard.conn = None;
                    }
                    if err.connection_lost && attempts < 2 {
                        continue;
                    }
                    return Err(err.error);
                }
            }
        }
    }

    /// 取得当前逻辑库总览、各库键数和内存使用。
    pub async fn overview(&self) -> Result<RedisOverview, AppError> {
        let timeout = self.command_timeout();
        let (db_index, db_size, databases, used_memory) = self
            .run_read(|conn, db| {
                Box::pin(async move {
                    let cmds = vec![
                        vec![b"DBSIZE".to_vec()],
                        vec![b"INFO".to_vec(), b"keyspace".to_vec()],
                        vec![b"INFO".to_vec(), b"memory".to_vec()],
                    ];
                    let replies = Self::exec_pipeline_bounded(conn, &cmds, timeout).await?;
                    let db_size = match replies.first() {
                        Some(RespValue::Integer(n)) => u64::try_from(*n).unwrap_or(0),
                        Some(RespValue::Error(msg)) => {
                            return Err(OpError::fatal(redis_reply_error(msg)))
                        }
                        _ => 0,
                    };
                    let mut map = std::collections::BTreeMap::<u16, u64>::new();
                    for i in 0..16u16 {
                        map.insert(i, 0);
                    }
                    map.insert(db, db_size);
                    if let Some(RespValue::Bulk(bytes)) = replies.get(1) {
                        let text = String::from_utf8_lossy(bytes);
                        for line in text.lines() {
                            if let Some((idx, keys)) = parse_keyspace_line(line) {
                                map.insert(idx, keys);
                            }
                        }
                    }
                    let used_memory = replies.get(2).and_then(|v| {
                        let RespValue::Bulk(bytes) = v else {
                            return None;
                        };
                        let text = String::from_utf8_lossy(bytes);
                        text.lines()
                            .find_map(|l| l.strip_prefix("used_memory_human:"))
                            .map(|s| s.trim().to_string())
                    });
                    let databases = map
                        .into_iter()
                        .map(|(index, keys)| RedisDbInfo { index, keys })
                        .collect();
                    Ok((db, db_size, databases, used_memory))
                })
            })
            .await?;

        Ok(RedisOverview {
            engine: self.engine_label(),
            version: self.version.lock().map(|g| g.clone()).unwrap_or_default(),
            db_index,
            db_size,
            databases,
            used_memory,
            read_only: self.read_only,
        })
    }

    /// 切换当前会话逻辑库（`0..=255`）。
    pub async fn select_db(&self, db: u16) -> Result<RedisOverview, AppError> {
        if db > MAX_REDIS_DB {
            return Err(AppError::new(
                ErrorCode::Validation,
                format!("Redis 逻辑库号不能超过 {MAX_REDIS_DB}"),
            ));
        }
        let timeout = self.command_timeout();
        {
            let mut guard = self.state.lock().await;
            let plain_fallback = guard.plain_fallback;
            let cmd = vec![b"SELECT".to_vec(), db.to_string().into_bytes()];
            if let Some(conn) = guard.conn.as_mut() {
                match Self::exec_bounded(conn, &cmd, timeout).await {
                    Ok(RespValue::Error(msg)) => return Err(redis_reply_error(&msg)),
                    Ok(_) => {
                        guard.db = db;
                        guard.idle_since = Instant::now();
                    }
                    Err(err) => {
                        if err.connection_lost {
                            guard.conn = None;
                        }
                        let (fresh, used_plain) =
                            Self::establish(&self.target, &self.secrets, db, plain_fallback)
                                .await?;
                        guard.conn = Some(fresh);
                        guard.plain_fallback = used_plain;
                        guard.db = db;
                        guard.idle_since = Instant::now();
                    }
                }
            } else {
                let (fresh, used_plain) =
                    Self::establish(&self.target, &self.secrets, db, plain_fallback).await?;
                guard.conn = Some(fresh);
                guard.plain_fallback = used_plain;
                guard.db = db;
                guard.idle_since = Instant::now();
            }
        }
        self.overview().await
    }

    /// 使用 `SCAN` 渐进式浏览键（绝不执行 `KEYS *`），并批量 pipeline 附带每个键的 `TYPE` 与 `TTL`。
    pub async fn scan_keys(
        &self,
        cursor: Option<&str>,
        pattern: Option<&str>,
        count: Option<u32>,
        key_type: Option<&str>,
    ) -> Result<RedisScanPage, AppError> {
        let initial_cursor = cursor.unwrap_or("0").trim();
        let initial_cursor = if initial_cursor.is_empty() {
            "0"
        } else {
            initial_cursor
        };
        if !initial_cursor.bytes().all(|b| b.is_ascii_digit()) {
            return Err(AppError::new(
                ErrorCode::Validation,
                "SCAN 游标必须是非负整数",
            ));
        }
        let pattern = pattern.unwrap_or("*").trim();
        let pattern = if pattern.is_empty() { "*" } else { pattern };
        if pattern.len() > 1024 || pattern.chars().any(char::is_control) {
            return Err(AppError::new(
                ErrorCode::Validation,
                "键名匹配模式过长或包含非法控制字符",
            ));
        }
        let key_type = match key_type.map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(t) => {
                let lower = t.to_ascii_lowercase();
                if !matches!(
                    lower.as_str(),
                    "string" | "hash" | "list" | "set" | "zset" | "stream"
                ) {
                    return Err(AppError::new(
                        ErrorCode::Validation,
                        format!("不支持的 Redis 键类型筛选：{t}"),
                    ));
                }
                Some(lower)
            }
        };
        let target_count = count.unwrap_or(100).clamp(1, MAX_SCAN_COUNT);
        let timeout = self.command_timeout();

        self.run_read(|conn, _db| {
            let mut cur = initial_cursor.to_string();
            let pat = pattern.to_string();
            let kt = key_type.clone();
            Box::pin(async move {
                let mut seen = HashSet::<Vec<u8>>::new();
                let mut raw_keys = Vec::<Vec<u8>>::new();
                let max_rounds = if kt.is_some() || pat != "*" {
                    MAX_FILTERED_SCAN_ROUNDS
                } else {
                    1
                };

                for _ in 0..max_rounds {
                    let mut cmd = vec![
                        b"SCAN".to_vec(),
                        cur.as_bytes().to_vec(),
                        b"MATCH".to_vec(),
                        pat.as_bytes().to_vec(),
                        b"COUNT".to_vec(),
                        target_count.to_string().into_bytes(),
                    ];
                    if let Some(ref t) = kt {
                        cmd.push(b"TYPE".to_vec());
                        cmd.push(t.as_bytes().to_vec());
                    }
                    let reply = Self::exec_bounded(conn, &cmd, timeout).await?;
                    let items = match reply {
                        RespValue::Error(msg) => {
                            return Err(OpError::fatal(redis_reply_error(&msg)))
                        }
                        RespValue::Array(items) if items.len() == 2 => items,
                        _ => {
                            return Err(OpError::fatal(AppError::new(
                                ErrorCode::Database,
                                "Redis SCAN 返回了预期之外的响应格式",
                            )));
                        }
                    };
                    cur = items[0].as_str().unwrap_or_else(|| "0".to_string());
                    if let RespValue::Array(batch) = &items[1] {
                        for entry in batch {
                            let bytes = resp_raw_bytes(entry);
                            if !bytes.is_empty() && seen.insert(bytes.clone()) {
                                raw_keys.push(bytes);
                            }
                        }
                    }
                    if cur == "0" || raw_keys.len() >= target_count as usize {
                        break;
                    }
                }

                // 批量 pipeline 查 DBSIZE + 每个键的 TYPE & TTL（保留原始字节，确保非 UTF-8 键不丢失）
                let mut meta_cmds = Vec::with_capacity(1 + raw_keys.len() * 2);
                meta_cmds.push(vec![b"DBSIZE".to_vec()]);
                for k in &raw_keys {
                    meta_cmds.push(vec![b"TYPE".to_vec(), k.clone()]);
                    meta_cmds.push(vec![b"TTL".to_vec(), k.clone()]);
                }
                let meta = Self::exec_pipeline_bounded(conn, &meta_cmds, timeout).await?;
                let db_size = meta
                    .first()
                    .and_then(RespValue::as_i64)
                    .and_then(|n| u64::try_from(n).ok())
                    .unwrap_or(0);

                let mut keys = Vec::with_capacity(raw_keys.len());
                for (i, raw_key) in raw_keys.into_iter().enumerate() {
                    check_reply_error(meta.get(1 + i * 2))?;
                    let key_type = meta
                        .get(1 + i * 2)
                        .and_then(RespValue::as_str)
                        .unwrap_or_else(|| "unknown".to_string());
                    let ttl_secs = meta
                        .get(2 + i * 2)
                        .and_then(RespValue::as_i64)
                        .unwrap_or(-2);
                    // 刚扫描到就被过期的键顺手过滤掉
                    if key_type == "none" && ttl_secs == -2 {
                        continue;
                    }
                    let (key, binary_key) = match std::str::from_utf8(&raw_key) {
                        Ok(s) => (s.to_string(), false),
                        Err(_) => (format_bytes_preview(&raw_key, 1024), true),
                    };
                    keys.push(RedisKeySummary {
                        key,
                        key_type,
                        ttl_secs,
                        binary_key,
                    });
                }

                Ok(RedisScanPage {
                    finished: cur == "0",
                    cursor: cur,
                    keys,
                    db_size,
                })
            })
        })
        .await
    }

    /// 读取单个键的元数据与按类型解析后的值。
    pub async fn inspect_key(
        &self,
        key: &str,
        limit: Option<usize>,
    ) -> Result<RedisKeyDetail, AppError> {
        if key.is_empty() || key.len() > MAX_KEY_BYTES || key.contains('\0') {
            return Err(AppError::new(ErrorCode::Validation, "键名不合法"));
        }
        let max_items = limit.unwrap_or(200).clamp(1, MAX_DETAIL_ITEMS);
        let timeout = self.command_timeout();

        self.run_read(|conn, _db| {
            let key = key.to_string();
            Box::pin(async move {
                let kbytes = key.as_bytes().to_vec();
                let meta_cmds = vec![
                    vec![b"TYPE".to_vec(), kbytes.clone()],
                    vec![b"TTL".to_vec(), kbytes.clone()],
                    vec![b"OBJECT".to_vec(), b"ENCODING".to_vec(), kbytes.clone()],
                    vec![b"MEMORY".to_vec(), b"USAGE".to_vec(), kbytes.clone()],
                ];
                let replies = Self::exec_pipeline_bounded(conn, &meta_cmds, timeout).await?;
                let key_type = match replies.first() {
                    Some(RespValue::Error(msg)) => {
                        return Err(OpError::fatal(redis_reply_error(msg)))
                    }
                    Some(v) => v.as_str().unwrap_or_else(|| "none".to_string()),
                    None => "none".to_string(),
                };
                if key_type == "none" {
                    return Err(OpError::fatal(AppError::new(
                        ErrorCode::NotFound,
                        format!("键「{key}」不存在或已过期"),
                    )));
                }
                let ttl_secs = replies.get(1).and_then(RespValue::as_i64).unwrap_or(-1);
                let encoding = replies.get(2).and_then(|v| match v {
                    RespValue::Error(_) | RespValue::Null => None,
                    other => other.as_str(),
                });
                let memory_bytes = replies.get(3).and_then(|v| match v {
                    RespValue::Integer(n) => u64::try_from(*n).ok(),
                    _ => None,
                });

                let value = match key_type.as_str() {
                    "string" => {
                        // 用 EXISTS + STRLEN + GETRANGE 只拉取前缀，避免百 MB 大值把内存/协议预算打满，
                        // 多取 3 个字节以便准确判断截断边界上的多字节 UTF-8 字符。
                        let range_end = MAX_STRING_PREVIEW_BYTES + 2;
                        let cmds = vec![
                            vec![b"EXISTS".to_vec(), kbytes.clone()],
                            vec![b"STRLEN".to_vec(), kbytes.clone()],
                            vec![
                                b"GETRANGE".to_vec(),
                                kbytes,
                                b"0".to_vec(),
                                range_end.to_string().into_bytes(),
                            ],
                        ];
                        let rs = Self::exec_pipeline_bounded(conn, &cmds, timeout).await?;
                        check_reply_error(rs.first())?;
                        check_reply_error(rs.get(1))?;
                        check_reply_error(rs.get(2))?;
                        let exists = rs.first().and_then(RespValue::as_i64).unwrap_or(0);
                        if exists == 0 {
                            return Err(OpError::fatal(AppError::new(
                                ErrorCode::NotFound,
                                format!("键「{key}」已过期"),
                            )));
                        }
                        let total_bytes = rs
                            .get(1)
                            .and_then(RespValue::as_i64)
                            .and_then(|n| usize::try_from(n).ok())
                            .unwrap_or(0);
                        match rs.get(2) {
                            Some(RespValue::Bulk(bytes)) => {
                                let effective_total = total_bytes.max(bytes.len());
                                decode_string_preview(bytes, effective_total)
                            }
                            Some(other) => RedisValue::String {
                                text: format_resp(other, 4096),
                                binary: false,
                                bytes: total_bytes,
                                truncated: false,
                            },
                            None => RedisValue::String {
                                text: String::new(),
                                binary: false,
                                bytes: 0,
                                truncated: false,
                            },
                        }
                    }
                    "hash" => {
                        let len_reply =
                            Self::exec_bounded(conn, &[b"HLEN".to_vec(), kbytes.clone()], timeout)
                                .await?;
                        check_reply_error(Some(&len_reply))?;
                        let len = len_reply
                            .as_i64()
                            .and_then(|n| u64::try_from(n).ok())
                            .unwrap_or(0);
                        let mut seen_fields = HashSet::<Vec<u8>>::new();
                        let mut entries = Vec::new();
                        let mut cur = "0".to_string();
                        for _ in 0..MAX_FILTERED_SCAN_ROUNDS {
                            let r = Self::exec_bounded(
                                conn,
                                &[
                                    b"HSCAN".to_vec(),
                                    kbytes.clone(),
                                    cur.as_bytes().to_vec(),
                                    b"COUNT".to_vec(),
                                    max_items.to_string().into_bytes(),
                                ],
                                timeout,
                            )
                            .await?;
                            check_reply_error(Some(&r))?;
                            let RespValue::Array(pair) = r else {
                                break;
                            };
                            if pair.len() != 2 {
                                break;
                            }
                            cur = pair[0].as_str().unwrap_or_else(|| "0".to_string());
                            if let RespValue::Array(flat) = &pair[1] {
                                for chunk in flat.chunks_exact(2) {
                                    if entries.len() >= max_items {
                                        break;
                                    }
                                    let raw_field = resp_raw_bytes(&chunk[0]);
                                    if !seen_fields.insert(raw_field) {
                                        continue;
                                    }
                                    let (field, field_binary) = decode_display_bytes(&chunk[0]);
                                    let (value, binary) = decode_display_bytes(&chunk[1]);
                                    entries.push(RedisHashEntry {
                                        field,
                                        value,
                                        binary,
                                        field_binary,
                                    });
                                }
                            }
                            if cur == "0" || entries.len() >= max_items {
                                break;
                            }
                        }
                        let truncated = (entries.len() as u64) < len;
                        RedisValue::Hash {
                            total: len,
                            entries,
                            truncated,
                        }
                    }
                    "list" => {
                        let cmds = vec![
                            vec![b"LLEN".to_vec(), kbytes.clone()],
                            vec![
                                b"LRANGE".to_vec(),
                                kbytes,
                                b"0".to_vec(),
                                (max_items.saturating_sub(1)).to_string().into_bytes(),
                            ],
                        ];
                        let rs = Self::exec_pipeline_bounded(conn, &cmds, timeout).await?;
                        check_reply_error(rs.first())?;
                        check_reply_error(rs.get(1))?;
                        let total = rs
                            .first()
                            .and_then(RespValue::as_i64)
                            .and_then(|n| u64::try_from(n).ok())
                            .unwrap_or(0);
                        let mut items = Vec::new();
                        if let Some(RespValue::Array(raw)) = rs.get(1) {
                            for (idx, item) in raw.iter().enumerate() {
                                let (value, binary) = decode_display_bytes(item);
                                items.push(RedisListItem {
                                    index: idx as i64,
                                    value,
                                    binary,
                                });
                            }
                        }
                        let truncated = (items.len() as u64) < total;
                        RedisValue::List {
                            total,
                            items,
                            truncated,
                        }
                    }
                    "set" => {
                        let card_reply =
                            Self::exec_bounded(conn, &[b"SCARD".to_vec(), kbytes.clone()], timeout)
                                .await?;
                        check_reply_error(Some(&card_reply))?;
                        let total = card_reply
                            .as_i64()
                            .and_then(|n| u64::try_from(n).ok())
                            .unwrap_or(0);
                        let mut seen_members = HashSet::<Vec<u8>>::new();
                        let mut members = Vec::new();
                        let mut cur = "0".to_string();
                        for _ in 0..MAX_FILTERED_SCAN_ROUNDS {
                            let r = Self::exec_bounded(
                                conn,
                                &[
                                    b"SSCAN".to_vec(),
                                    kbytes.clone(),
                                    cur.as_bytes().to_vec(),
                                    b"COUNT".to_vec(),
                                    max_items.to_string().into_bytes(),
                                ],
                                timeout,
                            )
                            .await?;
                            check_reply_error(Some(&r))?;
                            let RespValue::Array(pair) = r else {
                                break;
                            };
                            if pair.len() != 2 {
                                break;
                            }
                            cur = pair[0].as_str().unwrap_or_else(|| "0".to_string());
                            if let RespValue::Array(batch) = &pair[1] {
                                for item in batch {
                                    if members.len() >= max_items {
                                        break;
                                    }
                                    let raw = resp_raw_bytes(item);
                                    if !seen_members.insert(raw) {
                                        continue;
                                    }
                                    let (value, binary) = decode_display_bytes(item);
                                    members.push(RedisSetItem { value, binary });
                                }
                            }
                            if cur == "0" || members.len() >= max_items {
                                break;
                            }
                        }
                        let truncated = (members.len() as u64) < total;
                        RedisValue::Set {
                            total,
                            members,
                            truncated,
                        }
                    }
                    "zset" => {
                        let cmds = vec![
                            vec![b"ZCARD".to_vec(), kbytes.clone()],
                            vec![
                                b"ZRANGE".to_vec(),
                                kbytes,
                                b"0".to_vec(),
                                (max_items.saturating_sub(1)).to_string().into_bytes(),
                                b"WITHSCORES".to_vec(),
                            ],
                        ];
                        let rs = Self::exec_pipeline_bounded(conn, &cmds, timeout).await?;
                        check_reply_error(rs.first())?;
                        check_reply_error(rs.get(1))?;
                        let total = rs
                            .first()
                            .and_then(RespValue::as_i64)
                            .and_then(|n| u64::try_from(n).ok())
                            .unwrap_or(0);
                        let mut entries = Vec::new();
                        if let Some(RespValue::Array(flat)) = rs.get(1) {
                            for chunk in flat.chunks_exact(2) {
                                let (member, binary) = decode_display_bytes(&chunk[0]);
                                let score = chunk[1].as_str().unwrap_or_default();
                                entries.push(RedisZSetEntry {
                                    member,
                                    score,
                                    binary,
                                });
                            }
                        }
                        let truncated = (entries.len() as u64) < total;
                        RedisValue::ZSet {
                            total,
                            entries,
                            truncated,
                        }
                    }
                    "stream" => {
                        let cmds = vec![
                            vec![b"XLEN".to_vec(), kbytes.clone()],
                            vec![
                                b"XRANGE".to_vec(),
                                kbytes,
                                b"-".to_vec(),
                                b"+".to_vec(),
                                b"COUNT".to_vec(),
                                max_items.to_string().into_bytes(),
                            ],
                        ];
                        let rs = Self::exec_pipeline_bounded(conn, &cmds, timeout).await?;
                        check_reply_error(rs.first())?;
                        check_reply_error(rs.get(1))?;
                        let total = rs
                            .first()
                            .and_then(RespValue::as_i64)
                            .and_then(|n| u64::try_from(n).ok())
                            .unwrap_or(0);
                        let mut entries = Vec::new();
                        if let Some(RespValue::Array(rows)) = rs.get(1) {
                            for row in rows {
                                if let RespValue::Array(pair) = row {
                                    if pair.len() == 2 {
                                        let id = pair[0].as_str().unwrap_or_default();
                                        let mut fields = Vec::new();
                                        if let RespValue::Array(kvs) = &pair[1] {
                                            for kv in kvs.chunks_exact(2) {
                                                let (field, field_binary) =
                                                    decode_display_bytes(&kv[0]);
                                                let (value, binary) = decode_display_bytes(&kv[1]);
                                                fields.push(RedisHashEntry {
                                                    field,
                                                    value,
                                                    binary,
                                                    field_binary,
                                                });
                                            }
                                        }
                                        entries.push(RedisStreamEntry { id, fields });
                                    }
                                }
                            }
                        }
                        let truncated = (entries.len() as u64) < total;
                        RedisValue::Stream {
                            total,
                            entries,
                            truncated,
                        }
                    }
                    other => RedisValue::Unknown {
                        raw_type: other.to_string(),
                    },
                };

                Ok(RedisKeyDetail {
                    key,
                    key_type,
                    ttl_secs,
                    encoding,
                    memory_bytes,
                    value,
                })
            })
        })
        .await
    }

    /// 执行一条已经判定为 L0 只读的 Redis 命令。非 L0 命令在驱动层再次 fail-closed 拦截。
    pub async fn exec_readonly(&self, args: &[Vec<u8>]) -> Result<RedisCommandResult, AppError> {
        match classify_command(args) {
            CommandClass::ReadOnly => {}
            CommandClass::Blocked(reason) => {
                return Err(AppError::new(ErrorCode::Blocked, reason));
            }
            CommandClass::Write(_) => {
                return Err(AppError::new(
                    ErrorCode::Blocked,
                    "只读通道不接受写入命令，所有写操作必须经过安全闸门确认",
                ));
            }
        }
        let timeout = self.command_timeout();
        let display = format_command_display(args);
        let started = Instant::now();
        let reply = self
            .run_read(|conn, _db| {
                let owned = args.to_vec();
                Box::pin(async move { Self::exec_bounded(conn, &owned, timeout).await })
            })
            .await?;
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if let RespValue::Error(msg) = reply {
            return Err(redis_reply_error(&msg));
        }
        Ok(RedisCommandResult {
            command: display,
            output: format_resp(&reply, MAX_CONSOLE_OUTPUT_CHARS),
            raw_type: reply.kind_name().to_string(),
            elapsed_ms,
        })
    }

    /// 供安全闸门确认后执行的受保护写入原语。
    ///
    /// - 只读连接在驱动层再次硬拒绝（双保险）；
    /// - 严格校验当前会话逻辑库等于提议时的 `expected_db`（防切库后写错库）；
    /// - 写命令发出后若连接中断绝不重试，标 `unknown = true` 供审计记为"结果未知"。
    pub async fn exec_guarded_write(
        &self,
        expected_db: u16,
        args: &[Vec<u8>],
    ) -> Result<(String, u64), AppError> {
        if self.read_only {
            return Err(AppError::new(
                ErrorCode::Blocked,
                "这是一个只读连接：Redis 驱动层已拒绝写入操作",
            ));
        }
        match classify_command(args) {
            CommandClass::Write(_) => {}
            CommandClass::Blocked(reason) => {
                return Err(AppError::new(ErrorCode::Blocked, reason));
            }
            CommandClass::ReadOnly => {
                return Err(AppError::new(
                    ErrorCode::Validation,
                    "受保护写入通道不接受只读命令",
                ));
            }
        }

        let timeout = self.command_timeout();
        let mut guard = self.state.lock().await;
        if guard.db != expected_db {
            return Err(AppError::new(
                ErrorCode::Conflict,
                format!(
                    "当前会话已切换到 db{}，与评估时的 db{expected_db} 不一致，已拒绝执行以防写错库",
                    guard.db
                ),
            ));
        }
        // 闲置过久在真正发送写命令前先 PING 探活：死连接可在发写之前安全重建，减少误报"结果未知"
        let stale = guard.idle_since.elapsed() >= IDLE_PROBE_AFTER;
        if stale {
            if let Some(conn) = guard.conn.as_mut() {
                let alive = Self::exec_bounded(conn, &[b"PING".to_vec()], Duration::from_secs(5))
                    .await
                    .is_ok_and(|v| !matches!(v, RespValue::Error(_)));
                if !alive {
                    guard.conn = None;
                }
            }
        }
        let plain_fallback = guard.plain_fallback;
        if guard.conn.is_none() {
            let (fresh, used_plain) =
                Self::establish(&self.target, &self.secrets, expected_db, plain_fallback).await?;
            guard.conn = Some(fresh);
            guard.plain_fallback = used_plain;
        }
        let conn = guard.conn.as_mut().expect("刚确认存在的连接");
        match Self::exec_bounded(conn, args, timeout).await {
            Ok(RespValue::Error(msg)) => {
                guard.idle_since = Instant::now();
                Err(redis_reply_error(&msg))
            }
            Ok(reply) => {
                guard.idle_since = Instant::now();
                // RENAMENX 返回 0 表示目标键已存在，未发生重命名
                if args
                    .first()
                    .and_then(|c| std::str::from_utf8(c).ok())
                    .is_some_and(|c| c.eq_ignore_ascii_case("RENAMENX"))
                    && reply == RespValue::Integer(0)
                {
                    return Err(AppError::new(
                        ErrorCode::Conflict,
                        "目标键已存在，安全重命名（RENAMENX）未覆盖原键",
                    ));
                }
                let affected = match &reply {
                    RespValue::Integer(n) if *n >= 0 => *n as u64,
                    RespValue::Simple(_) => 1,
                    _ => 1,
                };
                Ok((format_resp(&reply, MAX_CONSOLE_OUTPUT_CHARS), affected))
            }
            Err(err) => {
                if err.connection_lost {
                    guard.conn = None;
                    return Err(uncertain_redis_write(err.error));
                }
                Err(err.error)
            }
        }
    }
}

fn uncertain_redis_write(error: AppError) -> AppError {
    AppError::with_details(
        error.code,
        format!(
            "{}。这是在发送写命令的过程中发生的，Redis 无自动事务回滚，该命令是否已在服务端生效无法确认，请刷新核对键值状态后再决定是否重做",
            error.message
        ),
        serde_json::json!({ "outcome": "unknown" }),
    )
}

fn check_reply_error(reply: Option<&RespValue>) -> Result<(), OpError> {
    if let Some(RespValue::Error(msg)) = reply {
        return Err(OpError::fatal(redis_reply_error(msg)));
    }
    Ok(())
}

fn resp_raw_bytes(value: &RespValue) -> Vec<u8> {
    match value {
        RespValue::Bulk(bytes) => bytes.clone(),
        RespValue::Simple(s) => s.as_bytes().to_vec(),
        RespValue::Integer(n) => n.to_string().into_bytes(),
        _ => Vec::new(),
    }
}

/// 将 `GETRANGE 0 (MAX_STRING_PREVIEW_BYTES + 2)` 取回的前缀按 UTF-8 字符边界解码，
/// 避免超过 256 KiB 的中文等合法多字节文本被截在半个字符处而误判成二进制。
fn decode_string_preview(bytes: &[u8], total_bytes: usize) -> RedisValue {
    let truncated = total_bytes > MAX_STRING_PREVIEW_BYTES;
    if !truncated {
        return match std::str::from_utf8(bytes) {
            Ok(s) => RedisValue::String {
                text: s.to_string(),
                binary: false,
                bytes: total_bytes,
                truncated: false,
            },
            Err(_) => RedisValue::String {
                text: format_bytes_preview(bytes, 4096),
                binary: true,
                bytes: total_bytes,
                truncated: false,
            },
        };
    }

    let valid_text = match std::str::from_utf8(bytes) {
        Ok(s) => Some(s),
        // 仅允许在拉取窗口末尾出现未完结的多字节序列；中间有非法字节即视为二进制
        Err(err) if err.error_len().is_none() => {
            std::str::from_utf8(&bytes[..err.valid_up_to()]).ok()
        }
        Err(_) => None,
    };
    if let Some(s) = valid_text {
        let mut cut = s.len().min(MAX_STRING_PREVIEW_BYTES);
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        RedisValue::String {
            text: s[..cut].to_string(),
            binary: false,
            bytes: total_bytes,
            truncated: true,
        }
    } else {
        let preview_slice = &bytes[..bytes.len().min(MAX_STRING_PREVIEW_BYTES)];
        RedisValue::String {
            text: format_bytes_preview(preview_slice, 4096),
            binary: true,
            bytes: total_bytes,
            truncated: true,
        }
    }
}

fn decode_display_bytes(value: &RespValue) -> (String, bool) {
    match value {
        RespValue::Bulk(bytes) => match std::str::from_utf8(bytes) {
            Ok(s) => (s.to_string(), false),
            Err(_) => (format_bytes_preview(bytes, 2048), true),
        },
        other => (format_resp(other, 2048), false),
    }
}

/// 解析 `INFO keyspace` 的一行，如 `db0:keys=12,expires=3,avg_ttl=5000`。
fn parse_keyspace_line(line: &str) -> Option<(u16, u64)> {
    let rest = line.trim().strip_prefix("db")?;
    let (num, stats) = rest.split_once(':')?;
    let index = num.parse::<u16>().ok()?;
    let keys = stats
        .split(',')
        .find_map(|part| part.strip_prefix("keys="))
        .and_then(|s| s.parse::<u64>().ok())?;
    Some((index, keys))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keyspace_lines() {
        assert_eq!(
            parse_keyspace_line("db0:keys=42,expires=3,avg_ttl=12000\r"),
            Some((0, 42))
        );
        assert_eq!(parse_keyspace_line("db15:keys=0,expires=0"), Some((15, 0)));
        assert_eq!(parse_keyspace_line("# Keyspace"), None);
        assert_eq!(parse_keyspace_line("dbx:keys=1"), None);
    }

    #[test]
    fn large_multibyte_utf8_truncates_on_char_boundary_without_marking_binary() {
        // 3 字节中文字符重复超过 256 KiB，截断位置正好落在字符中间
        let ch = "中";
        let full = ch.repeat((MAX_STRING_PREVIEW_BYTES / 3) + 100);
        let window = &full.as_bytes()[..MAX_STRING_PREVIEW_BYTES + 3];
        let val = decode_string_preview(window, full.len());
        match val {
            RedisValue::String {
                text,
                binary,
                bytes,
                truncated,
            } => {
                assert!(!binary, "合法大中文文本不能被误判为二进制");
                assert!(truncated);
                assert_eq!(bytes, full.len());
                assert!(text.len() <= MAX_STRING_PREVIEW_BYTES);
                assert!(text.ends_with('中'));
            }
            other => panic!("{other:?}"),
        }

        // 中间出现非法字节必须判为二进制
        let mut bad = vec![b'a'; MAX_STRING_PREVIEW_BYTES + 3];
        bad[100] = 0xff;
        let val = decode_string_preview(&bad, bad.len() + 10);
        assert!(matches!(
            val,
            RedisValue::String {
                binary: true,
                truncated: true,
                ..
            }
        ));
    }

    #[test]
    fn redis_value_wire_kind_matches_frontend_union() {
        let zset = RedisValue::ZSet {
            total: 1,
            entries: vec![RedisZSetEntry {
                member: "a".into(),
                score: "1".into(),
                binary: false,
            }],
            truncated: false,
        };
        let encoded = serde_json::to_value(&zset).unwrap();
        assert_eq!(encoded["kind"], "zset");
    }
}
