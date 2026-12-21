//! 服务型数据库（PostgreSQL、MySQL）的会话层共用的小件：一次操作怎么标"连接断了"，
//! 以及超时、写入结果未知这几类两边含义相同的错误。

use crate::error::{AppError, ErrorCode};

/// 一次操作失败。`connection_lost` 为真表示这条物理连接不能再用了，必须丢弃。
#[derive(Debug)]
pub(crate) struct OpError {
    pub error: AppError,
    pub connection_lost: bool,
}

impl OpError {
    pub(crate) fn fatal(error: AppError) -> Self {
        Self {
            error,
            connection_lost: false,
        }
    }

    pub(crate) fn lost(error: AppError) -> Self {
        Self {
            error,
            connection_lost: true,
        }
    }
}

impl From<AppError> for OpError {
    fn from(error: AppError) -> Self {
        // 统一错误（校验失败、找不到对象）与连接无关
        Self::fatal(error)
    }
}

/// 客户端等待超过上限：服务器可能还在执行，这条连接只能丢弃。
pub(crate) fn client_timeout(context: &str) -> OpError {
    OpError::lost(AppError::new(
        ErrorCode::Timeout,
        format!("{context}超过了等待上限，已停止等待"),
    ))
}

/// 写入途中连接断开：结果未知，必须让用户去核对，不能假装成功也不能自动重来。
pub(crate) fn uncertain_write(error: AppError) -> AppError {
    AppError::with_details(
        error.code,
        format!(
            "{}。这是在写入过程中发生的：事务尚未提交的部分会被服务器回滚，但提交指令本身是否送达无法确认，请重新连接后刷新核对数据",
            error.message
        ),
        serde_json::json!({ "outcome": "unknown" }),
    )
}
