use std::fmt;

use serde::Serialize;

/// 统一的错误码。序列化成 snake_case，与前端 `lib/error.ts` 的 `ErrorCode` 一一对应。
///
/// 只列实际会产生的码；新码出现时前后端一起加，前端另有一个兜底的 `unknown`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Internal,
    Io,
    /// 输入不合法（表单字段、查询参数、单元格值）。
    Validation,
    /// 找不到指定的连接或数据库对象。
    NotFound,
    /// 驱动返回的错误：文件打不开、SQL 执行失败等。
    Database,
    /// 只读连接上尝试写入。这是后端的硬性拒绝，不依赖界面隐藏按钮。
    ReadOnly,
    /// 连接尚未打开，或已被关闭。前端据此提示重新连接。
    NotConnected,
    /// 本地配置文件损坏或无法写入。
    Config,
    /// 钥匙串访问失败。
    Keychain,
    /// 连不上服务型数据库，或者连接中途断开。
    Connection,
    /// TLS 证书校验失败或握手失败。
    Tls,
    /// SSH 隧道建立失败（连不上、指纹不符、认证失败、连不到目标）。
    Ssh,
    /// 语句超过允许的执行时间，已中止。
    Timeout,
    Cancelled,
    /// 数据与留底对不上：要改的行已被别处改动或删除，撤销时行里已有后来的修改。什么都没有写入。
    Conflict,
    /// 闸门拒绝：这条语句不允许由当前来源执行（AI 的高风险语句、只读连接上的写、被拉黑的函数……）。
    Blocked,
    /// 用户确认不对：L2 要输入表名、L3 要输入数据库名，输入不符就不执行。
    Confirmation,
    /// 提案已经过期或已被用过。界面应重新发起，按当前的数据重新评估。
    ProposalExpired,
    /// AI 渠道拒绝了密钥（HTTP 401 / 403）：API Key 不对、过期或者没有权限。
    ProviderAuth,
    /// AI 渠道的响应有问题：状态码不正常、内容不符合所选协议、要求重定向。说明里写明是哪种情况。
    ProviderResponse,
    /// AI 渠道的模型列表里没有配置的模型名。
    ProviderModel,
    /// AI 渠道今天的预算不够这一次请求，请求没有发出去。详情里有已用量和上限。
    BudgetExhausted,
}

/// 所有 Tauri command 的统一错误类型。
///
/// 前端按 `code` 分支处理，`message` 可以直接展示给用户，所以一律写成面向用户的中文说明，
/// 并且不得包含密码、密钥等敏感信息。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

impl AppError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    pub fn with_details(
        code: ErrorCode,
        message: impl Into<String>,
        details: serde_json::Value,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            details: Some(details),
        }
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{:?}] {}", self.code, self.message)
    }
}

impl std::error::Error for AppError {}

impl From<std::io::Error> for AppError {
    fn from(err: std::io::Error) -> Self {
        Self::new(ErrorCode::Io, err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_in_the_shape_the_frontend_expects() {
        let err = AppError::new(ErrorCode::Internal, "无法确定应用数据目录");
        assert_eq!(
            serde_json::to_string(&err).unwrap(),
            r#"{"code":"internal","message":"无法确定应用数据目录"}"#
        );
    }

    #[test]
    fn details_are_omitted_when_absent_and_included_when_present() {
        let mut err = AppError::internal("出错了");
        assert_eq!(
            serde_json::to_string(&err).unwrap(),
            r#"{"code":"internal","message":"出错了"}"#
        );

        err.details = Some(serde_json::json!({ "table": "users" }));
        let json = serde_json::to_string(&err).unwrap();
        assert!(json.contains(r#""details":{"table":"users"}"#));
    }

    #[test]
    fn io_errors_map_to_the_io_code() {
        let err: AppError = std::io::Error::new(std::io::ErrorKind::NotFound, "找不到文件").into();
        assert_eq!(err.code, ErrorCode::Io);
        assert_eq!(err.message, "找不到文件");
    }
}
