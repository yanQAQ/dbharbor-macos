//! MySQL / MariaDB 驱动的错误翻译：区分"服务器拒绝了这条语句"（连接还能用）和"连接已经断了"。

use std::io::ErrorKind;

use mysql::{DriverError, Error, IoError, ServerError};

use crate::{
    drivers::{endpoint::ServerTarget, net::tls, session::OpError},
    error::{AppError, ErrorCode},
};

fn connect_error(message: String) -> AppError {
    AppError::new(ErrorCode::Connection, message)
}

fn io_reason(err: &std::io::Error) -> String {
    match err.kind() {
        ErrorKind::UnexpectedEof => "连接被服务器关闭".to_string(),
        ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted => "连接被重置".to_string(),
        ErrorKind::TimedOut => "等待服务器响应超时".to_string(),
        ErrorKind::BrokenPipe => "连接已经断开".to_string(),
        _ => err.to_string(),
    }
}

/// 链里有没有传输层的错误；有就取它的说明。
fn io_in_chain(mut err: Option<&(dyn std::error::Error + 'static)>) -> Option<String> {
    while let Some(error) = err {
        if let Some(io) = error.downcast_ref::<std::io::Error>() {
            return Some(io_reason(io));
        }
        err = error.source();
    }
    None
}

fn tls_failure(err: &(dyn std::error::Error + 'static)) -> AppError {
    tls::explain(err)
        .unwrap_or_else(|| AppError::new(ErrorCode::Tls, format!("TLS 握手失败：{err}")))
}

/// 把一条 mysql_async 的错误翻译成给用户看的错误，并标出连接还能不能用。
pub(crate) fn classify(err: Error, context: &'static str) -> OpError {
    match err {
        // 服务器带着错误码回了话：连接还好
        Error::Server(server) => OpError::fatal(server_error(server)),
        Error::Io(IoError::Tls(tls)) => OpError::lost(tls_failure(&tls)),
        // 证书校验失败多半发生在握手后的第一次读写里，包在普通的 io 错误中：先看是不是 TLS 的错
        Error::Io(IoError::Io(io)) => OpError::lost(match tls::explain(&io) {
            Some(tls) => tls,
            None => connect_error(format!(
                "{context}时与 MySQL 的连接断开（{}）",
                io_reason(&io)
            )),
        }),
        Error::Driver(DriverError::ConnectionClosed) => OpError::lost(connect_error(format!(
            "{context}时发现与 MySQL 的连接已经关闭"
        ))),
        Error::Driver(error) => OpError::lost(connect_error(format!(
            "{context}时与 MySQL 的连接出了问题：{error}"
        ))),
        Error::Other(error) => OpError::lost(connect_error(format!(
            "{context}时与 MySQL 的连接出了问题：{}",
            io_in_chain(Some(error.as_ref())).unwrap_or_else(|| error.to_string())
        ))),
        Error::Url(error) => OpError::fatal(AppError::internal(format!("连接参数无效：{error}"))),
    }
}

/// 翻译登录阶段的错误。这时还没有可用的连接，所以一律算"连接断了"。
pub(crate) fn classify_connect(err: Error, target: &ServerTarget) -> AppError {
    let error = match err {
        Error::Server(server) if matches!(server.code, 1044 | 1045 | 1049) => server_error(server),
        Error::Server(server) => connect_error(format!(
            "连接 MySQL 时服务器报错：{}（错误码 {}）",
            server.message, server.code
        )),
        Error::Io(IoError::Tls(tls)) => tls_failure(&tls),
        Error::Io(IoError::Io(io)) => tls::explain(&io).unwrap_or_else(|| {
            connect_error(format!(
                "无法连接到 MySQL 服务器 {}:{}：{}",
                target.host,
                target.port,
                crate::drivers::net::explain_io(&io)
            ))
        }),
        Error::Driver(DriverError::NoClientSslFlagFromServer) => AppError::with_details(
            ErrorCode::Tls,
            "MySQL 服务器不支持 TLS。如果它本来就不该加密，请把 SSL 模式改成「禁用」".to_string(),
            serde_json::json!({ "reason": "server_without_tls" }),
        ),
        Error::Driver(error) => connect_error(format!("无法连接到 MySQL 服务器：{error}")),
        Error::Other(error) => connect_error(format!(
            "无法连接到 MySQL 服务器 {}:{}：{}",
            target.host,
            target.port,
            io_in_chain(Some(error.as_ref())).unwrap_or_else(|| error.to_string())
        )),
        Error::Url(error) => AppError::internal(format!("连接参数无效：{error}")),
    };
    OpError::lost(error).error
}

/// 服务器不支持 TLS（"优先"模式据此退回明文）。
pub(crate) fn tls_unsupported(error: &AppError) -> bool {
    error
        .details
        .as_ref()
        .and_then(|details| details.get("reason"))
        .and_then(|reason| reason.as_str())
        == Some("server_without_tls")
}

/// 按错误码把服务器的英文报错换成中文说明。
fn server_error(server: ServerError) -> AppError {
    let message = server.message.clone();
    let details = serde_json::json!({
        "mysql": { "code": server.code, "state": server.state, "message": message }
    });
    let simple =
        |code: ErrorCode, text: String| AppError::with_details(code, text, details.clone());
    match server.code {
        1045 => simple(
            ErrorCode::Connection,
            format!(
                "MySQL 拒绝了登录：{message}。请检查用户名和密码，以及这个账号是否允许从当前地址连接"
            ),
        ),
        // 1044：账号没有权限打开这个库（MySQL 8 对库里没有任何权限的账号这样报，不是 1049）
        1044 | 1049 => simple(
            ErrorCode::Connection,
            format!("打不开数据库：没有权限，或者这个库不存在（{message}）"),
        ),
        1142 | 1143 | 1227 => simple(
            ErrorCode::Database,
            format!("MySQL 账号权限不够：{message}"),
        ),
        1146 | 1051 => simple(
            ErrorCode::NotFound,
            format!("数据库里没有这个对象：{message}"),
        ),
        1054 => simple(ErrorCode::Validation, format!("列不存在：{message}")),
        1062 => simple(ErrorCode::Database, format!("违反唯一约束：{message}")),
        1451 | 1452 => simple(ErrorCode::Database, format!("违反外键约束：{message}")),
        1048 => simple(
            ErrorCode::Validation,
            format!("这一列不允许为空：{message}"),
        ),
        3819 | 4025 => simple(ErrorCode::Database, format!("违反检查约束：{message}")),
        1264 | 1265 | 1266 | 1292 | 1366 | 1406 | 1690 => simple(
            ErrorCode::Validation,
            format!("值不符合这一列的类型或范围：{message}"),
        ),
        1290 | 1792 => simple(
            ErrorCode::ReadOnly,
            "这是一个只读连接，MySQL 拒绝了写入".to_string(),
        ),
        1213 => simple(
            ErrorCode::Database,
            format!("与别的事务死锁，本次修改已整体撤销：{message}"),
        ),
        1205 => simple(
            ErrorCode::Timeout,
            format!("等锁超过了上限：{message}。可能有别的事务正占着这些行或表"),
        ),
        // 语句被服务器中止：通常是管理员执行了 KILL QUERY，或服务器正在关闭。不是超时，
        // 连接也还在，所以不重试、不丢弃连接
        1317 => simple(
            ErrorCode::Database,
            "语句被服务器中止（通常是管理员执行了 KILL，或者服务器正在关闭）".to_string(),
        ),
        1969 | 3024 => simple(
            ErrorCode::Timeout,
            "语句执行时间超过上限，已被服务器取消。可以缩小查询范围（加筛选条件）".to_string(),
        ),
        _ => simple(ErrorCode::Database, format!("MySQL：{message}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_without_tls_is_recognised_so_preferred_mode_can_fall_back() {
        let target = ServerTarget {
            host: "db".to_string(),
            port: 3306,
            user: "u".to_string(),
            database: String::new(),
            ssl: Default::default(),
            ssh: None,
        };
        let error = classify_connect(
            Error::Driver(DriverError::NoClientSslFlagFromServer),
            &target,
        );
        assert_eq!(error.code, ErrorCode::Tls);
        assert!(error.message.contains("不支持 TLS"), "{}", error.message);
        // 只有这一种情况允许"优先"模式退回明文；别的 TLS 错误不行
        assert!(tls_unsupported(&error));
        assert!(!tls_unsupported(&AppError::new(ErrorCode::Tls, "握手失败")));
    }

    #[test]
    fn server_errors_keep_the_connection_and_translate_common_codes() {
        let server = |code: u16, message: &str| ServerError {
            code,
            message: message.to_string(),
            state: "23000".to_string(),
        };
        let duplicate = classify(
            Error::Server(server(1062, "Duplicate entry '1' for key 'users.PRIMARY'")),
            "写入修改",
        );
        assert!(!duplicate.connection_lost);
        assert_eq!(duplicate.error.code, ErrorCode::Database);
        assert!(duplicate.error.message.contains("唯一约束"));

        let read_only = classify(
            Error::Server(server(
                1792,
                "Cannot execute statement in a READ ONLY transaction",
            )),
            "写入修改",
        );
        assert_eq!(read_only.error.code, ErrorCode::ReadOnly);

        // 连接被关：标成"连接断了"，下次操作会重建
        let lost = classify(
            Error::Io(IoError::Io(std::io::Error::new(
                ErrorKind::UnexpectedEof,
                "eof",
            ))),
            "读取数据",
        );
        assert!(lost.connection_lost);
        assert_eq!(lost.error.code, ErrorCode::Connection);
        assert!(
            lost.error.message.contains("读取数据"),
            "{}",
            lost.error.message
        );
    }

    #[test]
    fn login_failures_point_at_the_credential_or_the_database() {
        let target = ServerTarget {
            host: "db".to_string(),
            port: 3306,
            user: "u".to_string(),
            database: "shop".to_string(),
            ssl: Default::default(),
            ssh: None,
        };
        let denied = classify_connect(
            Error::Server(ServerError {
                code: 1045,
                message: "Access denied for user 'u'@'172.17.0.1' (using password: YES)"
                    .to_string(),
                state: "28000".to_string(),
            }),
            &target,
        );
        assert_eq!(denied.code, ErrorCode::Connection);
        assert!(denied.message.contains("登录"), "{}", denied.message);

        // MySQL 8 对账号没有权限的库报 1044（不是 1049）：不能把人引去改密码
        let no_grant = classify_connect(
            Error::Server(ServerError {
                code: 1044,
                message: "Access denied for user 'u'@'%' to database 'shop'".to_string(),
                state: "42000".to_string(),
            }),
            &target,
        );
        assert_eq!(no_grant.code, ErrorCode::Connection);
        assert!(no_grant.message.contains("数据库"), "{}", no_grant.message);
        assert!(
            !no_grant.message.contains("用户名和密码"),
            "{}",
            no_grant.message
        );

        let unknown_db = classify_connect(
            Error::Server(ServerError {
                code: 1049,
                message: "Unknown database 'shop'".to_string(),
                state: "42000".to_string(),
            }),
            &target,
        );
        assert!(
            unknown_db.message.contains("数据库"),
            "{}",
            unknown_db.message
        );

        let refused = classify_connect(
            Error::Io(IoError::Io(std::io::Error::new(
                ErrorKind::ConnectionRefused,
                "refused",
            ))),
            &target,
        );
        assert_eq!(refused.code, ErrorCode::Connection);
        assert!(refused.message.contains("db:3306"), "{}", refused.message);
    }
}
