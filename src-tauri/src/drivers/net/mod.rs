//! 网络层：到服务型数据库的一条链路（直连，或经 SSH 隧道），加上 TLS 设置。
//!
//! 驱动只问 [`Link`] 两件事：往哪里拨号、TLS 怎么配。隧道、证书、超时都在这里处理完。

pub(crate) mod tls;
pub(crate) mod tunnel;

use std::{sync::Arc, time::Duration};

use tokio::net::TcpStream;

use crate::{
    drivers::{
        endpoint::{Secrets, ServerTarget, CONNECT_TIMEOUT},
        net::{
            tls::TlsClient,
            tunnel::{Tunnel, TunnelSpec},
        },
    },
    error::{AppError, ErrorCode},
};

/// 到数据库的传输链路。
pub(crate) struct Link {
    /// 驱动实际拨号的地址：直连就是数据库地址；走隧道时是本机的监听端口。
    dial_host: String,
    dial_port: u16,
    tls: TlsClient,
    /// 校验证书、SNI 用的主机名：走隧道时也用数据库的真实主机名，而不是 127.0.0.1。
    server_name: String,
    /// 隧道。留住它只是为了保活：只要这个字段还在，本机的监听端口就一直在。
    _tunnel: Option<Arc<Tunnel>>,
}

impl Link {
    /// 校验配置、读证书、（必要时）起隧道，并先把整条链路打通一次。
    pub(crate) async fn open(target: &ServerTarget, secrets: &Secrets) -> Result<Self, AppError> {
        target.validate()?;
        Self::open_validated(target, secrets).await
    }

    /// Redis 专用：允许用户名为空，逻辑库号按 0..=255 校验，其余 TLS / SSH 链路规则与服务型 SQL 完全一致。
    pub(crate) async fn open_redis(
        target: &ServerTarget,
        secrets: &Secrets,
    ) -> Result<Self, AppError> {
        target.validate_redis()?;
        Self::open_validated(target, secrets).await
    }

    /// MongoDB 专用：允许用户名 / 默认库 / authSource 留空，复用同样的 TLS / SSH 链路规则。
    pub(crate) async fn open_mongo(
        target: &ServerTarget,
        auth_source: Option<&str>,
        secrets: &Secrets,
    ) -> Result<Self, AppError> {
        target.validate_mongo(auth_source)?;
        Self::open_validated(target, secrets).await
    }

    async fn open_validated(target: &ServerTarget, secrets: &Secrets) -> Result<Self, AppError> {
        let tls = tls::build(&target.ssl)?;
        let server_name = crate::drivers::endpoint::host_without_brackets(&target.host).to_string();
        // 主机名要能用于证书校验（"禁用"模式下也检查，免得换了模式才发现地址写错了）
        tls::server_name(&server_name)?;

        let tunnel = match &target.ssh {
            Some(_) => Some(Tunnel::start(TunnelSpec::new(target, secrets)?).await?),
            None => None,
        };
        let (dial_host, dial_port) = match &tunnel {
            Some(tunnel) => (tunnel.local_host(), tunnel.local_port()),
            None => (server_name.clone(), target.port),
        };
        Ok(Self {
            dial_host,
            dial_port,
            tls,
            server_name,
            _tunnel: tunnel,
        })
    }

    pub(crate) fn dial_host(&self) -> &str {
        &self.dial_host
    }

    pub(crate) fn dial_port(&self) -> u16 {
        self.dial_port
    }

    pub(crate) fn tls(&self) -> &TlsClient {
        &self.tls
    }

    pub(crate) fn server_name(&self) -> &str {
        &self.server_name
    }

    /// 这条链路是否经过 SSH 隧道。
    pub(crate) fn tunneled(&self) -> bool {
        self._tunnel.is_some()
    }

    /// 拨号到数据库（或隧道的本机端口）。
    pub(crate) async fn connect(&self) -> Result<TcpStream, AppError> {
        connect_tcp(&self.dial_host, self.dial_port).await
    }
}

pub(crate) fn explain_io(err: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match err.kind() {
        ErrorKind::NotFound => "找不到这个主机，请检查地址".to_string(),
        ErrorKind::ConnectionRefused => {
            "对方拒绝了连接，请检查端口，以及服务是否在运行".to_string()
        }
        ErrorKind::TimedOut => "连接超时，请检查地址、端口和网络".to_string(),
        ErrorKind::PermissionDenied => "系统不允许连接（防火墙或权限设置）".to_string(),
        _ => err.to_string(),
    }
}

/// 建一条 TCP 连接：带连接超时，打开 TCP 保活，关掉 Nagle。
///
/// 保活让"对端悄悄消失"（拔网线、NAT 表项过期、对端崩溃）变成一个错误，而不是永远等下去；
/// 对数据库这样长时间闲置的连接尤其重要。
pub(crate) async fn connect_tcp(host: &str, port: u16) -> Result<TcpStream, AppError> {
    let stream = match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port))).await
    {
        Ok(Ok(stream)) => stream,
        Ok(Err(err)) => {
            return Err(AppError::with_details(
                ErrorCode::Connection,
                format!("连不上 {host}:{port}：{}", explain_io(&err)),
                serde_json::json!({ "reason": err.to_string() }),
            ))
        }
        Err(_) => {
            return Err(AppError::new(
                ErrorCode::Connection,
                format!(
                    "连接 {host}:{port} 超过 {} 秒还没有连上",
                    CONNECT_TIMEOUT.as_secs()
                ),
            ))
        }
    };
    let socket = socket2::SockRef::from(&stream);
    socket
        .set_keepalive(true)
        .and_then(|()| {
            socket.set_tcp_keepalive(
                &socket2::TcpKeepalive::new()
                    .with_time(Duration::from_secs(30))
                    .with_interval(Duration::from_secs(10))
                    .with_retries(3),
            )
        })
        .and_then(|()| socket.set_tcp_nodelay(true))
        .map_err(|err| AppError::internal(format!("设置数据库连接的保活参数失败：{err}")))?;
    Ok(stream)
}
