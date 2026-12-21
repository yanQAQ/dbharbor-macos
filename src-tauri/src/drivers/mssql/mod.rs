//! SQL Server 异步驱动（`tiberius 0.12`，纯 Rust TDS 7.3+，rustls 走 `ring`，零 OpenSSL / `unsafe`）。
//!
//! 传输层与会话语义与 PostgreSQL / MySQL 驱动一致：
//! - 复用 [`crate::drivers::net::Link`] 支持直连、单/双跳 SSH 隧道（SHA256 主机密钥指纹校验）与四档 TLS
//!   （`Disabled` / `Preferred` / `Required` / `CustomCa`，隧道下仍以真实数据库主机名做 SNI / SAN 校验）；
//! - 一个会话一条串行物理连接：读操作断线后自动重连并重试一次，写操作绝不自动重试；
//! - 只读语义：除 `ApplicationIntent=ReadOnly` 与驱动写入硬拒绝外，`read_raw` 全部在显式 `BEGIN TRANSACTION`
//!   内执行并在返回前无条件 `ROLLBACK TRANSACTION`，从数据库层杜绝只读入口发生任何数据变更。

mod error;
#[cfg(test)]
mod fixture;
mod guard;
mod query;
mod schema;

use std::{
    future::Future,
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use tiberius::{AuthMethod, Client, ColumnData, Config, EncryptionLevel, Query, Row};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use crate::{
    drivers::{
        endpoint::{
            host_without_brackets, Secrets, ServerTarget, SslMode, CLIENT_TIMEOUT_SLACK,
            CONNECT_TIMEOUT, IDLE_PROBE_AFTER,
        },
        grid,
        guard::{Batch, GuardHook, RawRows},
        net::Link,
        session::{self, OpError},
        BuiltStatement, Captured, DbDriver, DbObject, DbValue, Dialect, DriverResult, ImageTable,
        ResultSet, RowImage, SchemaEntry, SessionLimits, TableChangeset, TableColumn, TableQuery,
        TableStructure, TxPlan,
    },
    error::{AppError, ErrorCode},
};

pub(crate) type MssqlClient = Client<Compat<TcpStream>>;

/// 闲置后探活超时。
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// 写事务客户端总超时上限。
const WRITE_BUDGET_CAP: Duration = Duration::from_secs(300);
/// 整表快照总预算上限。
const SNAPSHOT_BUDGET: Duration = Duration::from_secs(24 * 60 * 60);

fn budget_for(statement_timeout: Duration) -> Duration {
    CLIENT_TIMEOUT_SLACK.saturating_add(statement_timeout)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retry {
    Reads,
    Writes,
    Once,
}

type Operation<'a, T> = Pin<Box<dyn Future<Output = Result<T, OpError>> + Send + 'a>>;

struct ConnSlot {
    client: MssqlClient,
    /// 保活底层 SSH 隧道，随连接断开一同释放。
    _link: Link,
}

#[derive(Default)]
struct State {
    slot: Option<ConnSlot>,
    idle_since: Option<Instant>,
}

pub struct MssqlDriver {
    target: Arc<ServerTarget>,
    secrets: Arc<Secrets>,
    read_only: bool,
    statement_timeout: Duration,
    lock_timeout: Duration,
    state: tokio::sync::Mutex<State>,
    engine: StdMutex<String>,
}

impl std::fmt::Debug for MssqlDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MssqlDriver")
            .field("target", &self.target)
            .field("read_only", &self.read_only)
            .field(
                "engine",
                &self
                    .engine
                    .lock()
                    .map(|label| label.clone())
                    .unwrap_or_default(),
            )
            .finish()
    }
}

/// 将 [`DbValue`] 绑定到 [`tiberius::Query`]（`@P1`、`@P2`…，绝不拼接 SQL 文本）。
pub(crate) fn bind_query<'a>(sql: &'a str, values: &'a [DbValue]) -> Query<'a> {
    let mut q = Query::new(sql);
    for value in values {
        match value {
            DbValue::Null => q.bind(Option::<&str>::None),
            DbValue::Bool(v) => q.bind(*v),
            DbValue::Int(v) => q.bind(*v),
            DbValue::UInt(v) => {
                if let Ok(signed) = i64::try_from(*v) {
                    q.bind(signed);
                } else {
                    q.bind(v.to_string());
                }
            }
            DbValue::Float(v) => q.bind(*v),
            DbValue::Text(s) => q.bind(s.as_str()),
            DbValue::Bytes(b) => q.bind(b.as_slice()),
            DbValue::Typed(_, text) => q.bind(text.as_str()),
        }
    }
    q
}

/// 把 `tiberius::Row` 中任意列的 [`ColumnData`] 规范化为可读文本（供内省、网格读取与 `read_raw` 共用）。
pub(crate) fn column_data_to_text(data: &ColumnData<'_>) -> Option<String> {
    match data {
        ColumnData::U8(v) => v.map(|n| n.to_string()),
        ColumnData::I16(v) => v.map(|n| n.to_string()),
        ColumnData::I32(v) => v.map(|n| n.to_string()),
        ColumnData::I64(v) => v.map(|n| n.to_string()),
        ColumnData::F32(v) => v.map(|n| {
            if n.is_finite() {
                ryu::Buffer::new().format(n).to_string()
            } else {
                n.to_string()
            }
        }),
        ColumnData::F64(v) => v.map(|n| {
            if n.is_finite() {
                ryu::Buffer::new().format(n).to_string()
            } else {
                n.to_string()
            }
        }),
        ColumnData::Bit(v) => v.map(|b| if b { "true" } else { "false" }.to_string()),
        ColumnData::String(v) => v.as_ref().map(|s| s.to_string()),
        ColumnData::Guid(v) => v.map(|u| u.to_string()),
        ColumnData::Binary(v) => v.as_ref().map(|b| hex_encode(b)),
        ColumnData::Numeric(v) => v.map(format_numeric),
        ColumnData::Xml(v) => v.as_ref().map(|x| x.to_string()),
        ColumnData::DateTime(v) => v.and_then(|dt| {
            let days = i64::from(dt.days());
            let secs_300 = i64::from(dt.seconds_fragments());
            let base = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)?.and_hms_opt(0, 0, 0)?;
            let millis = (secs_300 * 1000 + 150) / 300;
            let val = base + chrono::Duration::days(days) + chrono::Duration::milliseconds(millis);
            Some(val.format("%Y-%m-%d %H:%M:%S%.3f").to_string())
        }),
        ColumnData::SmallDateTime(v) => v.and_then(|dt| {
            let base = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)?.and_hms_opt(0, 0, 0)?;
            let val = base
                + chrono::Duration::days(i64::from(dt.days()))
                + chrono::Duration::minutes(i64::from(dt.seconds_fragments()));
            Some(val.format("%Y-%m-%d %H:%M:%S").to_string())
        }),
        ColumnData::Time(v) => v.map(|t| {
            let ns = t.increments() * 10u64.pow(9u32.saturating_sub(u32::from(t.scale())));
            let total_secs = ns / 1_000_000_000;
            let rem_ns = (ns % 1_000_000_000) as u32;
            let h = total_secs / 3600;
            let m = (total_secs % 3600) / 60;
            let s = total_secs % 60;
            if rem_ns == 0 {
                format!("{h:02}:{m:02}:{s:02}")
            } else {
                let frac = format!("{rem_ns:09}");
                format!("{h:02}:{m:02}:{s:02}.{}", frac.trim_end_matches('0'))
            }
        }),
        ColumnData::Date(v) => v.and_then(|d| {
            let base = chrono::NaiveDate::from_ymd_opt(1, 1, 1)?;
            let val = base + chrono::Duration::days(i64::from(d.days()));
            Some(val.format("%Y-%m-%d").to_string())
        }),
        ColumnData::DateTime2(v) => v.and_then(|dt2| {
            let date_str = column_data_to_text(&ColumnData::Date(Some(dt2.date())))?;
            let time_str = column_data_to_text(&ColumnData::Time(Some(dt2.time())))?;
            Some(format!("{date_str} {time_str}"))
        }),
        ColumnData::DateTimeOffset(v) => v.and_then(|dto| {
            // TDS 线协议里的 DateTimeOffset.datetime2 存的是 UTC，需加回分钟偏移量才是本地墙钟时间
            let dt2 = dto.datetime2();
            let base_date = chrono::NaiveDate::from_ymd_opt(1, 1, 1)?;
            let date = base_date + chrono::Duration::days(i64::from(dt2.date().days()));
            let t = dt2.time();
            let ns = t.increments() * 10u64.pow(9u32.saturating_sub(u32::from(t.scale())));
            let secs = (ns / 1_000_000_000) as u32;
            let rem_ns = (ns % 1_000_000_000) as u32;
            let naive_utc = date.and_time(chrono::NaiveTime::from_num_seconds_from_midnight_opt(
                secs, rem_ns,
            )?);
            let mins = dto.offset();
            let local = naive_utc + chrono::Duration::minutes(i64::from(mins));
            let sign = if mins < 0 { '-' } else { '+' };
            let abs = mins.unsigned_abs();
            let base = if rem_ns == 0 {
                local.format("%Y-%m-%d %H:%M:%S").to_string()
            } else {
                let frac = format!("{rem_ns:09}");
                format!(
                    "{}.{}",
                    local.format("%Y-%m-%d %H:%M:%S"),
                    frac.trim_end_matches('0')
                )
            };
            Some(format!("{base} {sign}{:02}:{:02}", abs / 60, abs % 60))
        }),
    }
}

/// 将 `tiberius::numeric::Numeric` 准确格式化为十进制字符串（规避 tiberius 0.12 `Display` 对负数输出 `-12.-34` 的缺陷）。
pub(crate) fn format_numeric(n: tiberius::numeric::Numeric) -> String {
    let value = n.value();
    let scale = usize::from(n.scale());
    let neg = value < 0;
    let digits = value.unsigned_abs().to_string();
    let prefix = if neg { "-" } else { "" };
    if scale == 0 {
        format!("{prefix}{digits}")
    } else if digits.len() <= scale {
        format!("{prefix}0.{}{digits}", "0".repeat(scale - digits.len()))
    } else {
        let split = digits.len() - scale;
        format!("{prefix}{}.{}", &digits[..split], &digits[split..])
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn row_text(row: &Row, index: usize) -> Result<Option<String>, AppError> {
    let (_, data) = row
        .cells()
        .nth(index)
        .ok_or_else(|| AppError::internal(format!("结果里没有第 {} 列", index + 1)))?;
    Ok(column_data_to_text(data))
}

fn read_only_error() -> AppError {
    AppError::new(ErrorCode::ReadOnly, "这是一个只读连接，不能修改数据")
}

/// 不可在网格里直接编辑的 SQL Server 特殊只读类型（`rowversion`/`timestamp`/空间/层级类型）。
fn writable(column: &TableColumn) -> DriverResult<()> {
    let ty = column.declared_type.to_ascii_lowercase();
    let base = ty.split('(').next().unwrap_or(&ty).trim();
    if matches!(
        base,
        "timestamp" | "rowversion" | "hierarchyid" | "geography" | "geometry"
    ) {
        return Err(AppError::new(
            ErrorCode::Validation,
            format!(
                "「{}」列（{}）不支持在网格中直接编辑，请使用 SQL 语句修改",
                column.name, column.declared_type
            ),
        ));
    }
    Ok(())
}

fn connect_timeout(target: &ServerTarget) -> AppError {
    AppError::new(
        ErrorCode::Timeout,
        format!(
            "连接 {}:{} 超过 {} 秒还没有完成（包括 TLS 握手与登录）",
            target.host,
            target.port,
            CONNECT_TIMEOUT.as_secs()
        ),
    )
}

fn explain_handshake_failure(mut error: AppError, target: &ServerTarget, link: &Link) -> AppError {
    if link.tunneled() && matches!(error.code, ErrorCode::Connection | ErrorCode::Timeout) {
        error = AppError::new(
            ErrorCode::Ssh,
            format!(
                "SSH 隧道已经建立，但经隧道连不到数据库 {}:{}（{}）。请确认数据库地址和端口是从 SSH 服务器那边看到的",
                target.host, target.port, error.message
            ),
        );
    }
    error
}

fn validate_mssql_ca(ca: &str) -> DriverResult<()> {
    let path = Path::new(ca);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    if !matches!(ext.as_deref(), Some("pem" | "crt" | "der")) {
        return Err(AppError::new(
            ErrorCode::Validation,
            "SQL Server 自定义 CA 仅支持 .pem、.crt 或 .der 证书文件",
        ));
    }
    let bytes = std::fs::read(path).map_err(|err| {
        AppError::new(
            ErrorCode::Tls,
            format!("无法读取 SQL Server CA 证书文件「{ca}」：{err}"),
        )
    })?;
    if matches!(ext.as_deref(), Some("pem" | "crt")) {
        let text = String::from_utf8_lossy(&bytes);
        let certs = text.matches("-----BEGIN CERTIFICATE-----").count();
        if certs == 0 {
            return Err(AppError::new(
                ErrorCode::Tls,
                "SQL Server CA 证书文件中没有找到有效的 PEM 证书（BEGIN CERTIFICATE）",
            ));
        }
        if certs > 1 {
            return Err(AppError::new(
                ErrorCode::Tls,
                "SQL Server 驱动（tiberius）自定义 CA 文件目前只支持单张根证书，请把目标根 CA 单独保存为一个 .pem/.crt 文件",
            ));
        }
    }
    Ok(())
}

fn build_config(
    target: &ServerTarget,
    secrets: &Secrets,
    read_only: bool,
    preferred_plaintext_fallback: bool,
) -> DriverResult<Config> {
    let mut cfg = Config::new();
    // 始终用数据库真实主机名供 TLS SNI / 证书 SAN 校验（即使经 SSH 隧道也不退化为 127.0.0.1）
    cfg.host(host_without_brackets(&target.host));
    cfg.port(target.port);
    if !target.database.trim().is_empty() {
        cfg.database(target.database.trim());
    }
    cfg.application_name("DBHarbor");
    cfg.readonly(read_only);
    cfg.authentication(AuthMethod::sql_server(
        target.user.as_str(),
        secrets.password.as_deref().unwrap_or(""),
    ));
    match target.ssl.mode {
        SslMode::Disabled => cfg.encryption(EncryptionLevel::NotSupported),
        SslMode::Preferred => {
            // 绝不传 `EncryptionLevel::On`：tiberius 0.12 在服务端回 `NotSupported`/`Off` 时会直接 `panic!`；
            // 改用 `Required + trust_cert()` 优先全链路加密，仅在服务端明确不支持 TLS 时回退 `NotSupported`
            if preferred_plaintext_fallback {
                cfg.encryption(EncryptionLevel::NotSupported);
            } else {
                cfg.encryption(EncryptionLevel::Required);
                cfg.trust_cert();
            }
        }
        SslMode::Required => cfg.encryption(EncryptionLevel::Required),
        SslMode::CustomCa => {
            let ca = target
                .ssl
                .ca_file
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    AppError::new(ErrorCode::Validation, "自定义 CA 模式需要指定 CA 证书文件")
                })?;
            validate_mssql_ca(ca)?;
            cfg.encryption(EncryptionLevel::Required);
            cfg.trust_cert_ca(ca);
        }
    }
    Ok(cfg)
}

impl MssqlDriver {
    #[cfg(test)]
    pub async fn connect(
        target: &ServerTarget,
        secrets: &Secrets,
        read_only: bool,
    ) -> DriverResult<Self> {
        Self::connect_with_limits(target, secrets, read_only, SessionLimits::default()).await
    }

    #[cfg(test)]
    pub(crate) async fn raw_sql(&self, sql: &str) -> DriverResult<()> {
        let statement = sql.to_string();
        self.run(
            Retry::Once,
            budget_for(self.statement_timeout),
            move |client| {
                let s = statement.clone();
                Box::pin(async move {
                    client
                        .simple_query(s)
                        .await
                        .map_err(|err| error::classify(err, "测试 SQL"))?
                        .into_results()
                        .await
                        .map_err(|err| error::classify(err, "测试 SQL"))?;
                    Ok(())
                })
            },
        )
        .await
    }

    pub async fn connect_with_limits(
        target: &ServerTarget,
        secrets: &Secrets,
        read_only: bool,
        limits: SessionLimits,
    ) -> DriverResult<Self> {
        let driver = Self {
            target: Arc::new(target.clone()),
            secrets: Arc::new(secrets.clone()),
            read_only,
            statement_timeout: limits.statement_timeout,
            lock_timeout: limits.lock_timeout,
            state: tokio::sync::Mutex::new(State::default()),
            engine: StdMutex::new("SQL Server".to_string()),
        };
        let (slot, label) = driver.open_session().await?;
        if let Ok(mut guard) = driver.engine.lock() {
            *guard = label;
        }
        let mut state = driver.state.lock().await;
        state.slot = Some(slot);
        state.idle_since = Some(Instant::now());
        drop(state);
        Ok(driver)
    }

    async fn open_session(&self) -> DriverResult<(ConnSlot, String)> {
        let link = Link::open(&self.target, &self.secrets).await?;
        let tcp = link.connect().await?;
        let cfg = build_config(&self.target, &self.secrets, self.read_only, false)?;

        let mut client =
            match tokio::time::timeout(CONNECT_TIMEOUT, Client::connect(cfg, tcp.compat_write()))
                .await
            {
                Ok(Ok(client)) => client,
                Ok(Err(tiberius::error::Error::Tls(_)))
                    if self.target.ssl.mode == SslMode::Preferred =>
                {
                    // 服务端明确不支持或关闭了 TLS：Preferred 模式安全回退到明文重连（绝不触发 tiberius EncryptionLevel::On panic）
                    let tcp2 = link.connect().await?;
                    let fallback_cfg =
                        build_config(&self.target, &self.secrets, self.read_only, true)?;
                    match tokio::time::timeout(
                        CONNECT_TIMEOUT,
                        Client::connect(fallback_cfg, tcp2.compat_write()),
                    )
                    .await
                    {
                        Ok(Ok(client)) => client,
                        Ok(Err(err)) => {
                            return Err(explain_handshake_failure(
                                error::classify_connect(err, &self.target),
                                &self.target,
                                &link,
                            ));
                        }
                        Err(_) => {
                            return Err(explain_handshake_failure(
                                connect_timeout(&self.target),
                                &self.target,
                                &link,
                            ));
                        }
                    }
                }
                Ok(Err(err)) => {
                    return Err(explain_handshake_failure(
                        error::classify_connect(err, &self.target),
                        &self.target,
                        &link,
                    ));
                }
                Err(_) => {
                    return Err(explain_handshake_failure(
                        connect_timeout(&self.target),
                        &self.target,
                        &link,
                    ));
                }
            };

        // 设置会话级锁等待超时（毫秒）与安全默认选项（整段读写均受 CONNECT_TIMEOUT 保护）
        let lock_ms = u64::try_from(self.lock_timeout.as_millis())
            .unwrap_or(10_000)
            .clamp(500, 600_000);
        let init_sql =
            format!("SET LOCK_TIMEOUT {lock_ms}; SET ARITHABORT ON; SET QUOTED_IDENTIFIER ON;");
        tokio::time::timeout(CONNECT_TIMEOUT, async {
            client.simple_query(init_sql).await?.into_results().await
        })
        .await
        .map_err(|_| connect_timeout(&self.target))?
        .map_err(|err| error::classify_connect(err, &self.target))?;

        let version_row = tokio::time::timeout(CONNECT_TIMEOUT, async {
            client
                .simple_query(
                    "SELECT CAST(SERVERPROPERTY('ProductVersion') AS NVARCHAR(128)), \
                            CAST(SERVERPROPERTY('Edition') AS NVARCHAR(128))",
                )
                .await?
                .into_row()
                .await
        })
        .await
        .map_err(|_| connect_timeout(&self.target))?
        .map_err(|err| error::classify_connect(err, &self.target))?;

        let version = version_row
            .as_ref()
            .and_then(|r| row_text(r, 0).ok().flatten())
            .unwrap_or_default();
        let edition = version_row
            .as_ref()
            .and_then(|r| row_text(r, 1).ok().flatten())
            .unwrap_or_default();
        let label = if edition.to_ascii_lowercase().contains("edge") && !version.is_empty() {
            format!("Azure SQL Edge {version}")
        } else if !version.is_empty() {
            format!("SQL Server {version}")
        } else {
            "SQL Server".to_string()
        };

        Ok((
            ConnSlot {
                client,
                _link: link,
            },
            label,
        ))
    }

    async fn run<T, F>(&self, retry: Retry, timeout: Duration, mut op: F) -> DriverResult<T>
    where
        F: for<'a> FnMut(&'a mut MssqlClient) -> Operation<'a, T>,
    {
        crate::jobs::phase(crate::jobs::Phase::Queued);
        let mut state = crate::jobs::interruptible(self.state.lock()).await?;
        crate::jobs::phase(crate::jobs::Phase::Connecting);
        if state.slot.is_some()
            && state
                .idle_since
                .is_some_and(|at| at.elapsed() >= IDLE_PROBE_AFTER)
        {
            let alive = match state.slot.as_mut() {
                Some(slot) => tokio::time::timeout(PROBE_TIMEOUT, async {
                    slot.client.simple_query("SELECT 1").await?.into_row().await
                })
                .await
                .is_ok_and(|res| res.is_ok()),
                None => false,
            };
            if !alive {
                state.slot = None;
            }
        }

        let mut attempts = 0usize;
        loop {
            attempts += 1;
            if state.slot.is_none() {
                let (slot, label) = crate::jobs::interruptible(self.open_session()).await??;
                if let Ok(mut guard) = self.engine.lock() {
                    *guard = label;
                }
                state.slot = Some(slot);
            }
            let Some(slot) = state.slot.as_mut() else {
                return Err(AppError::internal("SQL Server 连接状态异常"));
            };
            crate::jobs::phase(crate::jobs::Phase::Executing);
            let res = match crate::jobs::interruptible(tokio::time::timeout(
                timeout,
                op(&mut slot.client),
            ))
            .await
            {
                Ok(v) => v,
                Err(e) => {
                    state.slot = None;
                    return Err(e);
                }
            };
            match res {
                Ok(Ok(val)) => {
                    state.idle_since = Some(Instant::now());
                    return Ok(val);
                }
                Ok(Err(err)) => {
                    if err.connection_lost {
                        state.slot = None;
                        state.idle_since = None;
                        if retry == Retry::Reads && attempts == 1 {
                            continue;
                        }
                        if retry == Retry::Writes {
                            return Err(session::uncertain_write(err.error));
                        }
                        return Err(err.error);
                    }
                    state.idle_since = Some(Instant::now());
                    return Err(err.error);
                }
                Err(_) => {
                    // 客户端超时：当前物理连接上可能还有未收完的 TDS 包，必须丢弃
                    state.slot = None;
                    state.idle_since = None;
                    let timeout_err = AppError::new(
                        ErrorCode::Timeout,
                        format!("SQL Server 语句执行超过 {} 秒未返回", timeout.as_secs()),
                    );
                    if retry == Retry::Writes {
                        return Err(session::uncertain_write(timeout_err));
                    }
                    return Err(timeout_err);
                }
            }
        }
    }
}

#[async_trait]
impl DbDriver for MssqlDriver {
    fn engine_label(&self) -> String {
        self.engine
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_else(|_| "SQL Server".to_string())
    }

    async fn list_objects(&self) -> DriverResult<Vec<DbObject>> {
        self.run(Retry::Reads, budget_for(self.statement_timeout), |client| {
            Box::pin(schema::list_objects(client))
        })
        .await
    }

    async fn completion_schema(&self) -> DriverResult<Vec<SchemaEntry>> {
        self.run(Retry::Reads, budget_for(self.statement_timeout), |client| {
            Box::pin(schema::completion_schema(client))
        })
        .await
    }

    async fn default_schema(&self) -> DriverResult<Option<String>> {
        self.run(Retry::Reads, budget_for(self.statement_timeout), |client| {
            Box::pin(schema::default_schema(client))
        })
        .await
    }

    async fn table_structure(&self, table: &str) -> DriverResult<TableStructure> {
        let name = table.to_string();
        let read_only = self.read_only;
        let mut structure = self
            .run(
                Retry::Reads,
                budget_for(self.statement_timeout),
                move |client| {
                    let name = name.clone();
                    Box::pin(async move { schema::table_structure(client, &name).await })
                },
            )
            .await?;
        if read_only {
            structure.editable = false;
        }
        Ok(structure)
    }

    async fn diagram_tables(&self, names: &[String]) -> DriverResult<super::DiagramTables> {
        let names = names.to_vec();
        self.run(
            Retry::Reads,
            budget_for(self.statement_timeout),
            move |client| {
                let names = names.clone();
                Box::pin(async move { schema::diagram_tables(client, &names).await })
            },
        )
        .await
    }

    async fn object_ddl(&self, object: &DbObject) -> DriverResult<String> {
        let object = object.clone();
        self.run(
            Retry::Reads,
            budget_for(self.statement_timeout),
            move |client| {
                let object = object.clone();
                Box::pin(async move { schema::object_ddl(client, &object).await })
            },
        )
        .await
    }

    async fn query(&self, request: &TableQuery) -> DriverResult<ResultSet> {
        let request = request.clone();
        let read_only = self.read_only;
        let mut result = self
            .run(
                Retry::Reads,
                budget_for(self.statement_timeout),
                move |client| {
                    let request = request.clone();
                    Box::pin(async move { query::execute(client, &request).await })
                },
            )
            .await?;
        if read_only {
            result.key_columns.clear();
        }
        Ok(result)
    }

    async fn build_changes(&self, changes: &TableChangeset) -> DriverResult<Vec<BuiltStatement>> {
        if self.read_only {
            return Err(read_only_error());
        }
        let table = changes.table.clone();
        let (info, columns) = self
            .run(
                Retry::Reads,
                budget_for(self.statement_timeout),
                move |client| {
                    let table = table.clone();
                    Box::pin(async move { schema::table_columns(client, &table).await })
                },
            )
            .await?;
        grid::build_statements(
            Dialect::Mssql,
            &info,
            &columns.qualified,
            &columns.locator,
            changes,
            |_, column| writable(column),
        )
    }

    fn dialect(&self) -> Dialect {
        Dialect::Mssql
    }

    async fn database_name(&self) -> DriverResult<String> {
        let configured = self.target.database.trim();
        if !configured.is_empty() {
            return Ok(configured.to_string());
        }
        self.run(Retry::Reads, budget_for(self.statement_timeout), |client| {
            Box::pin(async move {
                let row = client
                    .simple_query("SELECT DB_NAME()")
                    .await
                    .map_err(|err| error::classify(err, "读取当前数据库名"))?
                    .into_row()
                    .await
                    .map_err(|err| error::classify(err, "读取当前数据库名"))?;
                Ok(row
                    .as_ref()
                    .and_then(|r| row_text(r, 0).ok().flatten())
                    .unwrap_or_else(|| "master".to_string()))
            })
        })
        .await
    }

    async fn image_table(&self, table: &str) -> DriverResult<ImageTable> {
        let table = table.to_string();
        self.run(
            Retry::Reads,
            budget_for(self.statement_timeout),
            move |client| {
                let table = table.clone();
                Box::pin(async move { guard::image_table(client, &table).await })
            },
        )
        .await
    }

    async fn guarded_write(&self, plan: Arc<TxPlan>, hook: GuardHook) -> DriverResult<Captured> {
        if self.read_only {
            return Err(read_only_error());
        }
        let budget = budget_for(self.statement_timeout).max(WRITE_BUDGET_CAP);
        self.run(Retry::Writes, budget, move |client| {
            let plan = Arc::clone(&plan);
            let hook = Arc::clone(&hook);
            Box::pin(async move { guard::run(client, &plan, &hook).await })
        })
        .await
    }

    async fn read_raw(
        &self,
        sql: &str,
        params: &[DbValue],
        limit: u64,
        wrap: bool,
    ) -> DriverResult<RawRows> {
        let sql = sql.to_string();
        let params = params.to_vec();
        self.run(
            Retry::Reads,
            budget_for(self.statement_timeout),
            move |client| {
                let sql = sql.clone();
                let params = params.clone();
                Box::pin(async move { guard::read_raw(client, &sql, &params, limit, wrap).await })
            },
        )
        .await
    }

    async fn snapshot_rows(
        &self,
        table: &ImageTable,
        sink: &mut (dyn FnMut(Vec<RowImage>) -> DriverResult<()> + Send),
    ) -> DriverResult<u64> {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Batch>(2);
        let table = table.clone();
        let producer = self.run(Retry::Once, SNAPSHOT_BUDGET, move |client| {
            let table = table.clone();
            let tx = tx.clone();
            Box::pin(async move { guard::snapshot_rows(client, &table, tx).await })
        });
        let consumer = async move {
            while let Some(batch) = rx.recv().await {
                let rows = batch?;
                sink(rows)?;
            }
            Ok::<(), AppError>(())
        };
        let (produced, consumed) = tokio::join!(producer, consumer);
        consumed?;
        produced
    }

    async fn stream_csv(
        &self,
        sql: String,
        sink: crate::drivers::csv::CsvSink,
    ) -> DriverResult<()> {
        if !self.read_only {
            return Err(read_only_error());
        }
        let mut once = Some((sql, sink));
        self.run(Retry::Once, SNAPSHOT_BUDGET, move |client| {
            let (sql, sink) = once.take().expect("专用导出不会重试");
            Box::pin(async move { guard::stream_csv(client, &sql, sink).await })
        })
        .await
    }

    async fn stream_table(
        &self,
        table: &ImageTable,
        tx: tokio::sync::mpsc::Sender<Vec<RowImage>>,
    ) -> DriverResult<u64> {
        let table = table.clone();
        self.run(Retry::Once, SNAPSHOT_BUDGET, move |client| {
            let table = table.clone();
            let tx = tx.clone();
            Box::pin(async move { guard::stream_table(client, &table, tx).await })
        })
        .await
    }
}
