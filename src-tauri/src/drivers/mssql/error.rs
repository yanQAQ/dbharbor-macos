//! SQL Server（tiberius）驱动的错误翻译：区分"服务器拒绝了这条语句"（连接仍可用）与"连接已断开"。

use std::io::ErrorKind;

use tiberius::error::Error;

use crate::{
    drivers::{endpoint::ServerTarget, session::OpError},
    error::{AppError, ErrorCode},
};

fn connect_error(message: String) -> AppError {
    AppError::new(ErrorCode::Connection, message)
}

fn io_reason(kind: ErrorKind, message: &str) -> String {
    match kind {
        ErrorKind::UnexpectedEof => "连接被服务器关闭".to_string(),
        ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted => "连接被重置".to_string(),
        ErrorKind::TimedOut => "等待服务器响应超时".to_string(),
        ErrorKind::BrokenPipe => "连接已经断开".to_string(),
        _ => message.to_string(),
    }
}

fn explain_tls_message(raw: &str) -> AppError {
    let lower = raw.to_ascii_lowercase();
    let hint = if lower.contains("notvalidforname")
        || lower.contains("dns")
        || lower.contains("hostname")
    {
        format!("SQL Server 服务器证书的域名与连接主机名不匹配：{raw}")
    } else if lower.contains("unknownissuer")
        || lower.contains("unknown issuer")
        || lower.contains("certificate")
        || lower.contains("invalid")
        || lower.contains("pem")
    {
        format!(
            "SQL Server TLS 证书校验失败（{raw}）。若服务端使用自签或企业私有 CA 证书，请将 SSL 模式设为「自定义 CA」并选择对应的 PEM/CRT 证书文件"
        )
    } else {
        format!("SQL Server TLS 握手失败：{raw}")
    };
    AppError::new(ErrorCode::Tls, hint)
}

/// 将 tiberius 错误分类为可继续复用的业务错误或必须丢弃连接的断链错误。
pub(crate) fn classify(err: Error, context: &'static str) -> OpError {
    match err {
        Error::Server(token) => OpError::fatal(server_error(&token)),
        Error::Tls(msg) => OpError::lost(explain_tls_message(&msg)),
        Error::Io { kind, message } => {
            if message.to_ascii_lowercase().contains("tls")
                || message.to_ascii_lowercase().contains("certificate")
            {
                OpError::lost(explain_tls_message(&message))
            } else {
                OpError::lost(connect_error(format!(
                    "{context}时与 SQL Server 的连接断开（{}）",
                    io_reason(kind, &message)
                )))
            }
        }
        Error::Protocol(msg) => OpError::lost(connect_error(format!(
            "{context}时 TDS 协议通信异常：{msg}"
        ))),
        Error::Encoding(msg) | Error::Conversion(msg) | Error::BulkInput(msg) => OpError::fatal(
            AppError::new(ErrorCode::Database, format!("{context}失败：{msg}")),
        ),
        Error::Utf8 | Error::Utf16 => OpError::fatal(AppError::new(
            ErrorCode::Database,
            format!("{context}失败：返回数据包含无法解码的字符"),
        )),
        Error::ParseInt(e) => OpError::fatal(AppError::new(
            ErrorCode::Database,
            format!("{context}失败：整数解析异常（{e}）"),
        )),
        Error::Routing { host, port } => OpError::lost(connect_error(format!(
            "SQL Server 请求重定向到 {host}:{port}，当前连接方式不支持自动跳转"
        ))),
    }
}

/// 登录/建连阶段错误分类（一律视为连接未建立）。
pub(crate) fn classify_connect(err: Error, target: &ServerTarget) -> AppError {
    match err {
        Error::Server(token) => {
            let code = token.code();
            if matches!(code, 18456 | 18452 | 4060 | 4062 | 4064 | 18470 | 18488) {
                server_error(&token)
            } else {
                connect_error(format!(
                    "连接 SQL Server 时服务器报错：{}（错误码 {code}）",
                    token.message()
                ))
            }
        }
        Error::Tls(msg) => explain_tls_message(&msg),
        Error::Io { kind, message } => {
            let lower = message.to_ascii_lowercase();
            if lower.contains("certificate")
                || lower.contains("ca certificate")
                || lower.contains("unknown issuer")
                || lower.contains("pem")
                || lower.contains("tls")
            {
                explain_tls_message(&message)
            } else {
                connect_error(format!(
                    "无法连接到 SQL Server {}:{}：{}",
                    target.host,
                    target.port,
                    io_reason(kind, &message)
                ))
            }
        }
        other => classify(other, "连接 SQL Server").error,
    }
}

fn server_error(token: &tiberius::error::TokenError) -> AppError {
    let code = token.code();
    let message = token.message().to_string();
    let details = serde_json::json!({
        "mssql": {
            "code": code,
            "state": token.state(),
            "class": token.class(),
            "message": message,
        }
    });
    let with_details =
        |err_code: ErrorCode, text: String| AppError::with_details(err_code, text, details.clone());
    match code {
        18456 | 18452 | 18470 | 18488 => with_details(
            ErrorCode::Connection,
            format!("SQL Server 拒绝了登录：{message}。请检查用户名和密码"),
        ),
        4060 | 4062 | 4064 | 911 => with_details(
            ErrorCode::Connection,
            format!("打不开数据库：没有权限或数据库不存在（{message}）"),
        ),
        229 | 230 | 262 | 297 | 300 => with_details(
            ErrorCode::Database,
            format!("SQL Server 账号权限不足：{message}"),
        ),
        208 | 4902 | 3701 => with_details(
            ErrorCode::NotFound,
            format!("数据库里没有这个对象：{message}"),
        ),
        207 => with_details(ErrorCode::Validation, format!("列不存在：{message}")),
        2627 | 2601 => with_details(
            ErrorCode::Database,
            format!("违反唯一或主键约束：{message}"),
        ),
        547 => with_details(
            ErrorCode::Database,
            format!("违反外键或检查约束：{message}"),
        ),
        515 => with_details(
            ErrorCode::Validation,
            format!("这一列不允许为空：{message}"),
        ),
        241 | 242 | 245 | 8114 | 8115 | 8152 | 2628 | 296 => with_details(
            ErrorCode::Validation,
            format!("值不符合这一列的类型、范围或长度：{message}"),
        ),
        3906 | 3908 => with_details(
            ErrorCode::ReadOnly,
            "目标数据库处于只读状态，SQL Server 拒绝了写入".to_string(),
        ),
        1205 => with_details(
            ErrorCode::Database,
            format!("与其他事务发生死锁，本次修改已整体回滚：{message}"),
        ),
        1222 => with_details(
            ErrorCode::Timeout,
            format!("等待锁超过设定上限，操作已中止：{message}"),
        ),
        2714 => with_details(ErrorCode::Conflict, format!("同名对象已存在：{message}")),
        _ => with_details(
            ErrorCode::Database,
            format!("SQL Server 执行失败：{message}（错误码 {code}）"),
        ),
    }
}
