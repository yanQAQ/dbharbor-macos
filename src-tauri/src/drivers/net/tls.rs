//! TLS：两个服务型驱动共用的 rustls 配置。四档模式的含义见 [`crate::drivers::endpoint::SslMode`]。
//!
//! 两个数据库都用 rustls（ring 后端）而不是各自的系统 TLS：行为不随操作系统变化，
//! 测试在本机和 CI 上结果一致。"必填"模式的根证书用内置的 Mozilla 集合；
//! 企业内部 CA 走"自定义 CA"。

use std::{path::Path, sync::Arc};

use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
    RootCertStore,
};

use crate::{
    drivers::endpoint::{SslMode, SslSettings},
    error::{AppError, ErrorCode},
};

pub(crate) fn tls_error(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Tls, message)
}

/// "优先"模式：只加密，不校验证书（与 libpq 的 `sslmode=prefer` 一致）。
///
/// 握手签名照样验证——证明对方确实持有证书的私钥；被放弃的只是"这张证书是谁签的、签给谁"。
#[derive(Debug)]
struct EncryptOnly {
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for EncryptOnly {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// 这条连接怎么用 TLS。
#[derive(Debug)]
pub(crate) enum TlsClient {
    /// 不用 TLS。
    Plain,
    /// 用 TLS。`required` 为假时（"优先"）服务器不支持 TLS 就退回明文，为真时直接失败。
    Secure {
        config: Arc<rustls::ClientConfig>,
        required: bool,
    },
}

impl TlsClient {
    pub(crate) fn is_plain(&self) -> bool {
        matches!(self, TlsClient::Plain)
    }
}

// rustls 从 0.23.48 起把 ring 的默认 provider 标成弃用，理由是它不支持后量子密钥交换。
// 这里仍然用 ring：另一个后端 aws-lc-rs 要在本机编译 C 代码（需要 cmake 等工具链），
// 用户和 CI 的机器不一定有；而 MySQL / PostgreSQL 的 TLS 握手用不到后量子算法。
#[allow(deprecated)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// 把 `SslSettings` 翻译成 rustls 配置。CA 文件在这里就读好，连不上时能当场给出原因。
pub(crate) fn build(ssl: &SslSettings) -> Result<TlsClient, AppError> {
    let provider = provider();
    let builder = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|err| tls_error(format!("初始化 TLS 失败：{err}")))?;
    match ssl.mode {
        SslMode::Disabled => Ok(TlsClient::Plain),
        SslMode::Preferred => {
            let verifier = EncryptOnly {
                algorithms: provider.signature_verification_algorithms,
            };
            let config = builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(verifier))
                .with_no_client_auth();
            Ok(TlsClient::Secure {
                config: Arc::new(config),
                required: false,
            })
        }
        SslMode::Required => {
            // 内置的 Mozilla 根证书集合：不依赖操作系统的证书库，各台机器上行为一致
            let mut roots = RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            Ok(TlsClient::Secure {
                config: Arc::new(builder.with_root_certificates(roots).with_no_client_auth()),
                required: true,
            })
        }
        SslMode::CustomCa => {
            let path = ssl
                .ca_file()
                .ok_or_else(|| tls_error("自定义 CA 模式需要选择一个 CA 证书文件"))?;
            let certs = load_ca_file(&path)?;
            let mut roots = RootCertStore::empty();
            for cert in certs {
                roots.add(cert).map_err(|err| {
                    tls_error(format!(
                        "CA 证书文件里有无法使用的证书（{}）：{err}",
                        path.display()
                    ))
                })?;
            }
            Ok(TlsClient::Secure {
                config: Arc::new(builder.with_root_certificates(roots).with_no_client_auth()),
                required: true,
            })
        }
    }
}

/// 读 CA 文件：先按 PEM 读（可以有多张），一张都没有再按 DER 读。
fn load_ca_file(path: &Path) -> Result<Vec<CertificateDer<'static>>, AppError> {
    let bytes = std::fs::read(path)
        .map_err(|err| tls_error(format!("读取 CA 证书文件失败（{}）：{err}", path.display())))?;
    let mut reader = bytes.as_slice();
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut reader)
        .collect::<Result<_, _>>()
        .map_err(|err| {
            tls_error(format!(
                "CA 证书文件不是合法的 PEM（{}）：{err}",
                path.display()
            ))
        })?;
    if certs.is_empty() {
        return Ok(vec![CertificateDer::from(bytes)]);
    }
    Ok(certs)
}

/// 校验主机名能不能用于证书校验；顺带把写法规范化。
pub(crate) fn server_name(host: &str) -> Result<ServerName<'static>, AppError> {
    ServerName::try_from(host.to_string()).map_err(|_| {
        AppError::new(
            ErrorCode::Validation,
            format!("主机地址「{host}」不是合法的主机名或 IP 地址"),
        )
    })
}

/// 在错误链里找出 rustls 的错误，翻译成能看懂、知道下一步做什么的说明。
pub(crate) fn explain(err: &(dyn std::error::Error + 'static)) -> Option<AppError> {
    let mut source = Some(err);
    while let Some(current) = source {
        // rustls 的错误通常被包在 io::Error 里；io::Error 的 source() 交不出它内部包的那个错误，
        // 所以除了沿 source() 链找，还要把 io::Error 打开看一眼
        let tls = current.downcast_ref::<rustls::Error>().or_else(|| {
            current
                .downcast_ref::<std::io::Error>()
                .and_then(|io| io.get_ref())
                .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        });
        if let Some(tls) = tls {
            return Some(match tls {
                rustls::Error::InvalidCertificate(
                    rustls::CertificateError::NotValidForName
                    | rustls::CertificateError::NotValidForNameContext { .. },
                ) => tls_error("服务器证书不是签给这个主机的：证书里的名称与要连接的地址对不上"),
                rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer) => {
                    tls_error(
                        "服务器证书不是受信任的 CA 签发的。自签名证书或内部 CA 签的证书，请在 SSL 设置里选「自定义 CA」并选中对应的 CA 证书文件",
                    )
                }
                rustls::Error::InvalidCertificate(
                    rustls::CertificateError::Expired
                    | rustls::CertificateError::ExpiredContext { .. },
                ) => tls_error("服务器证书已过期"),
                rustls::Error::InvalidCertificate(
                    rustls::CertificateError::NotValidYet
                    | rustls::CertificateError::NotValidYetContext { .. },
                ) => tls_error("服务器证书还没到生效时间（检查本机时钟是否准确）"),
                rustls::Error::InvalidCertificate(rustls::CertificateError::Revoked) => {
                    tls_error("服务器证书已被吊销")
                }
                rustls::Error::AlertReceived(alert) => {
                    tls_error(format!("服务器拒绝了 TLS 握手（{alert:?}）"))
                }
                other => tls_error(format!("TLS 握手失败：{other}")),
            });
        }
        source = current.source();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::endpoint::{Secrets, ServerTarget};

    fn settings(mode: SslMode, ca_file: Option<&str>) -> SslSettings {
        SslSettings {
            mode,
            ca_file: ca_file.map(str::to_string),
        }
    }

    #[test]
    fn modes_build_the_config_they_promised() {
        assert!(matches!(
            build(&settings(SslMode::Disabled, None)).unwrap(),
            TlsClient::Plain
        ));
        for (mode, required) in [(SslMode::Preferred, false), (SslMode::Required, true)] {
            match build(&settings(mode, None)).unwrap() {
                TlsClient::Secure { required: got, .. } => assert_eq!(got, required),
                TlsClient::Plain => panic!("{mode:?} 应当用 TLS"),
            }
        }
        // 自定义 CA 必须有文件
        assert_eq!(
            build(&settings(SslMode::CustomCa, None)).unwrap_err().code,
            ErrorCode::Tls
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ca.pem");
        std::fs::write(&path, "这不是证书").unwrap();
        let err = build(&settings(SslMode::CustomCa, path.to_str())).unwrap_err();
        assert_eq!(err.code, ErrorCode::Tls);
        assert!(err.message.contains("无法使用的证书"), "{}", err.message);
    }

    #[test]
    fn server_names_accept_hosts_and_ips_and_reject_garbage() {
        assert!(server_name("db.example.com").is_ok());
        assert!(server_name("127.0.0.1").is_ok());
        assert!(server_name("::1").is_ok());
        assert!(server_name("db internal").is_err());
        let _ = Secrets::default();
    }

    #[test]
    fn target_validation_runs_before_anything_else() {
        let target = ServerTarget {
            host: String::new(),
            port: 5432,
            user: "u".to_string(),
            database: String::new(),
            ssl: SslSettings::default(),
            ssh: None,
        };
        assert_eq!(target.validate().unwrap_err().code, ErrorCode::Validation);
    }
}
