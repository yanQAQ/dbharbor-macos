//! SSH 隧道：在本机监听一个端口，每来一条连接，就沿着配置的 SSH 链路（可以经过跳板机）
//! 开一条 `direct-tcpip` 通道通到数据库，把两边的数据原样搬运。
//!
//! 每条数据库连接独占一条 SSH 链路，随数据库连接一起建立、一起消失。这样做的好处是不用维护
//! 一条长久的 SSH 会话：笔记本合盖、网络切换之后连接断了，下次重建数据库连接时 SSH 链路
//! 也一起重建，没有"SSH 会话还在、里面的通道已经死了"的中间状态。
//!
//! 主机密钥指纹必须配置且对得上（[`HostKeyCheck`]），对不上一律不连。

use std::{
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use russh::{
    client,
    keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
};

use crate::{
    drivers::{
        endpoint::{normalize_fingerprint, CONNECT_TIMEOUT},
        net::connect_tcp,
    },
    error::{AppError, ErrorCode},
};

/// 任何能读写的字节流。
///
/// Rust 不允许在 trait 对象里并列两个普通 trait，所以先合成一个。
pub(crate) trait ReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> ReadWrite for T {}
pub(crate) type BoxStream = Pin<Box<dyn ReadWrite>>;

fn ssh_error(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Ssh, message)
}

/// 一台 SSH 服务器的连接参数（凭据已经取好）。
#[derive(Debug, Clone)]
pub(crate) struct Hop {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: HopAuth,
    /// 配置里的主机密钥指纹。
    pub fingerprint: String,
}

#[derive(Clone)]
pub(crate) enum HopAuth {
    Password(String),
    Key(Arc<PrivateKey>),
}

impl std::fmt::Debug for HopAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 凭据不进日志
        match self {
            HopAuth::Password(_) => f.write_str("Password(…)"),
            HopAuth::Key(_) => f.write_str("Key(…)"),
        }
    }
}

/// 一条隧道要走过的链路。`hops` 从最外层（最先连上的那台）到最里层，最后一台负责连到 `target`。
#[derive(Debug, Clone)]
pub(crate) struct TunnelSpec {
    pub hops: Vec<Hop>,
    /// 数据库在最后一台 SSH 服务器看来的地址。
    pub target_host: String,
    pub target_port: u16,
}

impl TunnelSpec {
    /// 把配置和凭据拼成链路：校验、解出私钥。这里不联网。
    pub(crate) fn new(
        target: &crate::drivers::endpoint::ServerTarget,
        secrets: &crate::drivers::endpoint::Secrets,
    ) -> Result<Self, AppError> {
        let ssh = target
            .ssh
            .as_ref()
            .ok_or_else(|| ssh_error("这条连接没有配置 SSH 隧道"))?;
        ssh.validate_chain()?;
        let hops_in_chain = ssh.chain();
        let mut hops = Vec::new();
        // chain() 从最外层到最里层，也就是建链路的顺序；最后一台就是配置里的这一台，其余是跳板机
        for (index, hop) in hops_in_chain.iter().enumerate() {
            let (password, passphrase) = if index + 1 == hops_in_chain.len() {
                (&secrets.ssh_password, &secrets.ssh_key_passphrase)
            } else {
                (&secrets.jump_password, &secrets.jump_key_passphrase)
            };
            let auth = match &hop.auth {
                crate::drivers::endpoint::SshAuth::Password => {
                    HopAuth::Password(password.clone().unwrap_or_default())
                }
                crate::drivers::endpoint::SshAuth::PrivateKey { file } => {
                    HopAuth::Key(Arc::new(load_private_key(file, passphrase.as_deref())?))
                }
            };
            hops.push(Hop {
                host: crate::drivers::endpoint::host_without_brackets(&hop.host).to_string(),
                port: hop.port,
                user: hop.user.clone(),
                auth,
                fingerprint: hop.host_key.clone(),
            });
        }
        Ok(Self {
            hops,
            target_host: crate::drivers::endpoint::host_without_brackets(&target.host).to_string(),
            target_port: target.port,
        })
    }
}

/// 读私钥文件；有口令的用口令解开。支持 OpenSSH 格式、PEM（PKCS#8 / PKCS#1 / SEC1）和 PuTTY 格式。
fn load_private_key(path: &str, passphrase: Option<&str>) -> Result<PrivateKey, AppError> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| ssh_error(format!("读取 SSH 私钥文件失败（{path}）：{err}")))?;
    match russh::keys::decode_secret_key(&text, passphrase) {
        Ok(key) => Ok(key),
        Err(russh::keys::Error::KeyIsEncrypted) => Err(ssh_error(
            "这把 SSH 私钥有口令保护，请在连接设置里填写私钥口令",
        )),
        Err(err) => Err(ssh_error(format!(
            "无法读取 SSH 私钥（{path}）：{err}{}",
            // 口令不对时底层只会报一个笼统的解密错误，这里提醒用户往这个方向查
            if passphrase.is_some() {
                "。请核对私钥口令"
            } else {
                ""
            }
        ))),
    }
}

/// 核对服务器主机密钥。只有指纹与配置里的一致才放行，并记下实际看到的指纹供出错时展示。
struct HostKeyCheck {
    expected: String,
    seen: Arc<Mutex<Option<String>>>,
}

impl client::Handler for HostKeyCheck {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let actual = server_public_key
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string();
        let matched = normalize_fingerprint(&self.expected).is_some_and(|expected| {
            normalize_fingerprint(&actual).is_some_and(|found| found == expected)
        });
        if let Ok(mut seen) = self.seen.lock() {
            *seen = Some(actual);
        }
        Ok(matched)
    }
}

fn client_config() -> Arc<client::Config> {
    Arc::new(client::Config {
        // 对端没响应时靠 keepalive 及早发现，而不是等到下次用时才报错
        keepalive_interval: Some(Duration::from_secs(15)),
        keepalive_max: 3,
        inactivity_timeout: None,
        nodelay: true,
        ..Default::default()
    })
}

async fn authenticate(
    session: &mut client::Handle<HostKeyCheck>,
    hop: &Hop,
) -> Result<(), AppError> {
    let result = match &hop.auth {
        HopAuth::Password(password) => {
            session
                .authenticate_password(&hop.user, password.as_str())
                .await
        }
        HopAuth::Key(key) => {
            let key = PrivateKeyWithHashAlg::new(Arc::clone(key), None);
            session.authenticate_publickey(&hop.user, key).await
        }
    };
    match result {
        Ok(client::AuthResult::Success) => Ok(()),
        Ok(client::AuthResult::Failure {
            remaining_methods,
            partial_success,
        }) => Err(ssh_error(format!(
            "SSH 认证失败（{}@{}:{}）：用户名或凭据不对，或者服务器不允许这种认证方式{}{}",
            hop.user,
            hop.host,
            hop.port,
            if partial_success {
                "，但第一步已通过（可能还需要第二因素）"
            } else {
                ""
            },
            remaining_methods_display(&remaining_methods)
        ))),
        Err(russh::Error::UnsupportedAuthMethod) => Err(ssh_error(format!(
            "SSH 服务器（{}:{}）不支持这种认证方式",
            hop.host, hop.port
        ))),
        Err(err) => Err(ssh_error(format!(
            "SSH 认证时出错（{}:{}）：{err}",
            hop.host, hop.port
        ))),
    }
}

fn remaining_methods_display(methods: &russh::MethodSet) -> String {
    let names: Vec<String> = methods.iter().map(|method| format!("{method:?}")).collect();
    if names.is_empty() {
        String::new()
    } else {
        format!("；服务器接受的方式：{}", names.join("、"))
    }
}

/// 主机密钥核对失败时，给出期望与实际两个指纹。
fn key_mismatch(hop: &Hop, seen: &Mutex<Option<String>>) -> AppError {
    let actual = seen.lock().ok().and_then(|guard| guard.clone());
    match actual {
        Some(actual) => ssh_error(format!(
            "SSH 主机密钥与配置里的指纹不一致，已拒绝连接（{}:{}）。配置的是 {}，服务器给出的是 {}。\
             可能是中间人攻击，也可能是服务器重装或换了密钥——请通过可信渠道核对后，再更新连接设置里的指纹",
            hop.host, hop.port, hop.fingerprint, actual
        )),
        None => ssh_error(format!(
            "无法确认 SSH 主机（{}:{}）的身份，已拒绝连接",
            hop.host, hop.port
        )),
    }
}

/// 沿着链路建到目标的一条通道。返回通道，以及撑着它的全部 SSH 会话（会话被丢弃时通道随之关闭）。
async fn open_channel(
    spec: &TunnelSpec,
) -> Result<(BoxStream, Vec<client::Handle<HostKeyCheck>>), AppError> {
    let config = client_config();
    // 最外层直接用 TCP 连；之后每一跳跑在上一跳开出来的通道里
    let mut stream: Option<BoxStream> = Some(Box::pin(
        connect_tcp(&spec.hops[0].host, spec.hops[0].port)
            .await
            .map_err(|err| {
                ssh_error(format!(
                    "连不上 SSH 服务器 {}:{}：{}",
                    spec.hops[0].host, spec.hops[0].port, err.message
                ))
            })?,
    ));
    let mut sessions: Vec<client::Handle<HostKeyCheck>> = Vec::with_capacity(spec.hops.len());

    for (index, hop) in spec.hops.iter().enumerate() {
        let seen = Arc::new(Mutex::new(None));
        let handler = HostKeyCheck {
            expected: hop.fingerprint.clone(),
            seen: Arc::clone(&seen),
        };
        let connected = tokio::time::timeout(
            CONNECT_TIMEOUT,
            russh::client::connect_stream(
                Arc::clone(&config),
                stream.take().expect("每一跳开始前都有一条可用的流"),
                handler,
            ),
        )
        .await;
        let mut session = match connected {
            Ok(Ok(session)) => session,
            Ok(Err(russh::Error::UnknownKey)) => return Err(key_mismatch(hop, &seen)),
            Ok(Err(russh::Error::NoCommonAlgo { kind, .. })) => {
                return Err(ssh_error(format!(
                    "与 SSH 服务器 {}:{} 没有共同的算法（{kind:?}），无法建立加密连接",
                    hop.host, hop.port
                )))
            }
            Ok(Err(err)) => {
                return Err(ssh_error(format!(
                    "与 SSH 服务器 {}:{} 握手失败：{err}",
                    hop.host, hop.port
                )))
            }
            Err(_) => {
                return Err(ssh_error(format!(
                    "连接 SSH 服务器 {}:{} 超时",
                    hop.host, hop.port
                )))
            }
        };
        authenticate(&mut session, hop).await?;
        sessions.push(session);

        // 不是最后一台：在它里面开一条通到下一台的通道，下一跳的 SSH 跑在这条通道里
        if index + 1 < spec.hops.len() {
            let next = &spec.hops[index + 1];
            let channel = tokio::time::timeout(
                CONNECT_TIMEOUT,
                sessions
                    .last_mut()
                    .expect("刚放进去的会话")
                    .channel_open_direct_tcpip(&next.host, u32::from(next.port), "127.0.0.1", 0),
            )
            .await;
            stream = match channel {
                Ok(Ok(channel)) => Some(Box::pin(channel.into_stream())),
                Ok(Err(err)) => {
                    return Err(ssh_error(format!(
                        "SSH 服务器 {} 连不到下一跳 {}:{}：{err}",
                        hop.host, next.host, next.port
                    )))
                }
                Err(_) => {
                    return Err(ssh_error(format!(
                        "等待 SSH 服务器 {} 连接到下一跳 {}:{} 超时",
                        hop.host, next.host, next.port
                    )))
                }
            };
        }
    }

    let last = spec.hops.len() - 1;
    let session = &mut sessions[last];
    let opened = tokio::time::timeout(
        CONNECT_TIMEOUT,
        session.channel_open_direct_tcpip(
            &spec.target_host,
            u32::from(spec.target_port),
            "127.0.0.1",
            0,
        ),
    )
    .await;
    let channel = match opened {
        Ok(Ok(channel)) => channel,
        Ok(Err(err)) => {
            return Err(ssh_error(format!(
                "SSH 服务器 {} 连不到数据库 {}:{}：{err}。请确认数据库地址是从这台 SSH 服务器看到的地址",
                spec.hops[last].host, spec.target_host, spec.target_port
            )))
        }
        Err(_) => {
            return Err(ssh_error(format!(
                "等待 SSH 服务器 {} 连接到数据库 {}:{} 超时",
                spec.hops[last].host, spec.target_host, spec.target_port
            )))
        }
    };
    Ok((Box::pin(channel.into_stream()), sessions))
}

/// 一条建好的隧道：本机一个监听端口。最后一个引用消失时监听随之关闭。
pub(crate) struct Tunnel {
    local: std::net::SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Tunnel {
    /// 起隧道，并先打通一次到数据库，把凭据、指纹、目标地址的问题当场暴露出来——
    /// 而不是等用户第一次点开表时才看到一句含糊的"连接被重置"。
    pub(crate) async fn start(spec: TunnelSpec) -> Result<Arc<Self>, AppError> {
        // 先验证再建链路，也顺带把指纹不符、认证失败这几类错误提前到连接这一步
        let _probe = open_channel(&spec).await?;

        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|err| ssh_error(format!("无法为本机隧道分配端口：{err}")))?;
        let local = listener
            .local_addr()
            .map_err(|err| ssh_error(format!("无法确定本机隧道的端口：{err}")))?;
        let spec = Arc::new(spec);
        let task = tokio::spawn(async move {
            loop {
                let accepted = listener.accept().await;
                let (mut stream, _) = match accepted {
                    Ok(accepted) => accepted,
                    // 监听被关闭或出错：隧道到此为止
                    Err(_) => break,
                };
                let spec = Arc::clone(&spec);
                tokio::spawn(async move {
                    if let Ok((mut channel, _sessions)) = open_channel(&spec).await {
                        // 两边谁先关都算完：数据库连接结束时这里自然退出
                        let _ = tokio::io::copy_bidirectional(&mut stream, &mut channel).await;
                    }
                });
            }
        });
        Ok(Arc::new(Self { local, task }))
    }

    /// 驱动应该连接的本机地址。
    pub(crate) fn local_host(&self) -> String {
        self.local.ip().to_string()
    }

    pub(crate) fn local_port(&self) -> u16 {
        self.local.port()
    }
}
