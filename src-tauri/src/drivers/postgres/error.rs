//! PostgreSQL 驱动的错误翻译：把 tokio-postgres 的错误分成"这条连接还能用"和"连接已经断了"
//! （[`OpError`]），前者原样报给用户，后者交给会话层决定要不要重连重试。

use std::error::Error as _;

use crate::{
    drivers::{net::tls, session},
    error::{AppError, ErrorCode},
};

impl From<tokio_postgres::Error> for OpError {
    fn from(err: tokio_postgres::Error) -> Self {
        classify(err, "操作")
    }
}

pub(crate) use session::OpError;

fn connect_error(message: String) -> AppError {
    AppError::new(ErrorCode::Connection, message)
}

/// 错误发生在哪个阶段。
#[derive(Debug, Clone, Copy)]
enum Phase {
    /// 握手与登录：还没有可用的连接。
    Connecting,
    /// 连接建好之后的操作；`context` 说明当时在做什么。
    Operating(&'static str),
}

/// 翻译握手或登录阶段的错误。这时还没有可用的连接，所以一律算"连接断了"。
pub(crate) fn classify_connect(err: tokio_postgres::Error) -> OpError {
    translate(err, Phase::Connecting)
}

/// 翻译一次操作里的错误。`context` 用来说明当时在做什么。
pub(crate) fn classify(err: tokio_postgres::Error, context: &'static str) -> OpError {
    translate(err, Phase::Operating(context))
}

fn translate(err: tokio_postgres::Error, phase: Phase) -> OpError {
    // 登录阶段失败：不存在可用的连接
    let connecting = matches!(phase, Phase::Connecting);
    if let Some(db) = err.as_db_error() {
        let code = db.code();
        let message = db.message().to_string();
        let details = serde_json::json!({
            "postgres": { "code": code.code(), "message": message, "detail": db.detail(), "hint": db.hint() }
        });
        // 服务器明确告诉我们它不接受这条连接了：之后这条连接也不会再好用
        // 服务器明确告诉我们它不接受这条连接了：之后这条连接也不会再好用
        let session_over = matches!(
            code.code(),
            "57P01" | "57P02" | "57P03" | "08P01" | "08000" | "08003" | "08006" | "53300"
        );
        // 按 SQLSTATE 的编码分支（`SqlState` 的常量不能直接当匹配模式用）
        let error = match code.code() {
            "57014" => AppError::with_details(
                ErrorCode::Timeout,
                "语句执行时间超过上限，已被服务器取消。可以缩小查询范围（加筛选条件）".to_string(),
                details,
            ),
            "55P03" => AppError::with_details(
                ErrorCode::Timeout,
                format!("等锁超过了上限：{message}。可能有别的事务正占着这些行或表"),
                details,
            ),
            "28P01" | "28000" => connect_error(format!(
                "PostgreSQL 拒绝了登录：{message}。请检查用户名和密码"
            )),
            "3D000" => connect_error(format!("PostgreSQL 上没有这个数据库：{message}")),
            "42501" => AppError::with_details(
                ErrorCode::Database,
                format!("PostgreSQL 账号权限不够：{message}"),
                details,
            ),
            "42P01" | "42704" => {
                AppError::with_details(ErrorCode::NotFound, translate_object(&message), details)
            }
            "42703" => AppError::with_details(
                ErrorCode::Validation,
                format!("列不存在：{message}"),
                details,
            ),
            "22P02" | "22007" | "22003" | "22001" | "22008" | "22023" => AppError::with_details(
                ErrorCode::Validation,
                format!("值不符合这一列的类型或范围：{message}"),
                details,
            ),
            "23505" => AppError::with_details(
                ErrorCode::Database,
                format!("违反唯一约束：{message}"),
                details,
            ),
            "23503" => AppError::with_details(
                ErrorCode::Database,
                format!("违反外键约束：{message}"),
                details,
            ),
            "23502" => AppError::with_details(
                ErrorCode::Validation,
                format!("这一列不允许为空：{message}"),
                details,
            ),
            "23514" => AppError::with_details(
                ErrorCode::Database,
                format!("违反检查约束：{message}"),
                details,
            ),
            "25006" => AppError::with_details(
                ErrorCode::ReadOnly,
                "这是一个只读连接，PostgreSQL 拒绝了写入".to_string(),
                details,
            ),
            "40001" | "40P01" => AppError::with_details(
                ErrorCode::Database,
                format!("与别的事务冲突，本次修改已整体撤销：{message}"),
                details,
            ),
            "25P02" => AppError::with_details(
                ErrorCode::Database,
                format!("事务里前面的语句已经出错，后面的语句没有执行：{message}"),
                details,
            ),
            _ => AppError::with_details(
                ErrorCode::Database,
                format!("PostgreSQL：{message}"),
                details,
            ),
        };
        if session_over {
            // 服务器主动终止了这条连接（管理员关闭、正在恢复、连接数超限）：它不能再用了
            return OpError::lost(connect_error(format!(
                "PostgreSQL 服务器结束了这条连接：{message}"
            )));
        }
        if connecting {
            return OpError::lost(error);
        }
        return OpError::fatal(error);
    }
    if let Some(tls) = tls::explain(&err) {
        return OpError::lost(tls);
    }
    // 没有 SQLSTATE：传输层出了问题（连不上、连接被关、读到一半断开）
    let io_reason = chain_of::<std::io::Error>(&err).map(crate::drivers::net::explain_io);
    let detail = io_reason.unwrap_or_else(|| chain(&err));
    let message = match phase {
        Phase::Connecting => format!("无法连接到 PostgreSQL 服务器：{detail}"),
        Phase::Operating(context) => {
            format!("{context}时与 PostgreSQL 的连接断开（{detail}）")
        }
    };
    OpError::lost(connect_error(message))
}

/// 在错误链里找出指定类型的来源。
fn chain_of<T: std::error::Error + 'static>(err: &tokio_postgres::Error) -> Option<&T> {
    let mut source = err.source();
    while let Some(current) = source {
        if let Some(found) = current.downcast_ref::<T>() {
            return Some(found);
        }
        source = current.source();
    }
    None
}

/// 错误及其原因链，逐级拼成一句话。
fn chain(err: &tokio_postgres::Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(current) = source {
        text.push_str(&format!("：{current}"));
        source = current.source();
    }
    text
}

/// 服务器的英文对象名报错换成中文说明，保留对象名方便定位。
fn translate_object(message: &str) -> String {
    if let Some((kind, name)) = message.split_once(" \"") {
        let name = name.trim_end_matches('"');
        let what = match kind.trim() {
            "relation" => "表、视图或索引",
            "schema" => "模式",
            "database" => "数据库",
            "function" => "函数",
            _ => "对象",
        };
        return format!("数据库里没有这个{what}：「{name}」");
    }
    format!("数据库里没有这个对象：{message}")
}
