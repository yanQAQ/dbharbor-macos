//! AI 对话：工具循环、能用的工具、Schema 上下文、与闸门的联动、对话历史。
//!
//! 这是 AI 第一次真正碰到数据库，所以这一层的出发点是：**模型给出的每一样东西都不可信**——
//! 工具名、参数、SQL 文本，以及查询结果里夹带的文字（那可能是别人写进表里、专给模型看的指令）。
//!
//! 几条规矩，各自由谁强制：
//!
//! | 规矩 | 由谁强制 |
//! |------|----------|
//! | 工具名与参数必须合法 | [`tools`]：白名单里精确匹配，参数按结构严格解析 |
//! | 只读查询必须是只读的 | [`query`]：先分级，只放行恰好一句的 L0；再由数据库在只读事务里兜底 |
//! | 写操作只能提议、不能执行 | [`service`]：这里只调用闸门的"提议"，从不调用"确认 / 执行"；执行只能由用户在卡片上点 |
//! | 一轮最多 8 次工具调用 | [`service`]：到顶就不再执行，并让模型直接作答 |
//! | 行数、单元格长度、结果大小有上限 | [`query`]：硬上限，到顶即截断 |
//! | 默认不外发行数据 | [`preferences`] + [`query`]：示例数据的开关默认关；上下文里只有结构 |
//! | 做过的每件事都有审计 | 闸门的审计库（`harbor.db` 的 `ai_events`），审计库不可用就不碰数据库 |
//! | 对话历史不成为泄露口 | [`history`]：`chat.db` 里没有存放行数据的字段，SQL 脱敏口令 |
//!
//! 发往渠道的请求只经 [`super::ProviderService`]（预算、记账、脱敏都在那边）。
//! 经 IPC 与前端来往的类型线上字段名一律驼峰（src/lib/types.ts），有测试钉住（见 `tests.rs` 与 `e2e.rs`）。

pub mod context;
pub mod fallback;
pub mod history;
pub mod preferences;
pub mod query;
pub mod service;
pub mod tools;

use serde::{Deserialize, Serialize};

use crate::{
    drivers::{RawRows, TableStructure},
    safety::service::Proposal,
};

pub use context::SchemaGroup;
pub use history::{ConversationSummary, StoredMessage, ToolStatus};
pub use preferences::{PreferenceStore, Preferences};
pub use service::{ChatService, TurnStop};
pub use tools::ToolArguments;

/// 一轮里最多执行多少次工具调用（计划书 4.6：防止死循环烧 token）。
pub const MAX_TOOL_CALLS: u32 = 8;

/// 用户发起一轮对话。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TurnInput {
    /// 接着哪一次对话说；为空表示新开一次。
    pub conversation_id: Option<String>,
    pub connection_id: String,
    pub provider_id: String,
    /// 用户说的话。
    pub text: String,
    /// 这次带上哪些表的结构（对象树里的名字）。没列出的表不发给模型。
    pub schema_tables: Vec<String>,
}

/// 一张表或视图：名字、种类、列数。`list_tables` 的结果和 Schema 勾选清单都用它。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableBrief {
    pub name: String,
    pub kind: String,
    pub columns: usize,
}

/// 一次工具调用的结局。发给界面（可以带行数据，给人看）；落盘的只有 [`ToolOutcome::summary`]。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ToolOutcome {
    Tables {
        tables: Vec<TableBrief>,
        truncated: bool,
    },
    Schema {
        table: String,
        structure: TableStructure,
    },
    Count {
        table: String,
        rows: u64,
    },
    Rows {
        rows: RawRows,
        elapsed_ms: u64,
        /// 有单元格因为太长被截断过。
        clipped: bool,
    },
    /// 写操作在用户确认之后执行成功。
    Written {
        change_id: String,
        rows_affected: u64,
        undoable: bool,
    },
    /// 没有执行：被规矩拦下（示例数据没开、把查询当成了写提议、审计库不可用……）。
    Refused {
        reason: String,
    },
    /// 没有执行：用户拒绝，或者提议过期作废。
    Declined {
        reason: String,
    },
    /// 想执行但没有成功。`unknown`：提交途中连接断开，是否生效没法确认。
    Failed {
        reason: String,
        unknown: bool,
    },
}

impl ToolOutcome {
    /// 落盘与展示用的摘要：只有数字和 DBHarbor 自己写的说明，**没有单元格的值，也没有数据库的报错原文**。
    pub fn summary(&self) -> String {
        match self {
            ToolOutcome::Tables { tables, truncated } => {
                let mut text = format!("列出 {} 张表和视图", tables.len());
                if *truncated {
                    text.push_str("（太多，只列了前面一部分）");
                }
                text
            }
            ToolOutcome::Schema { table, structure } => {
                format!("看了 {} 的结构（{} 列）", table, structure.columns.len())
            }
            ToolOutcome::Count { table, rows } => format!("{table} 共 {rows} 行"),
            ToolOutcome::Rows {
                rows,
                elapsed_ms,
                clipped,
            } => {
                let mut text = format!(
                    "返回 {} 行、{} 列，耗时 {elapsed_ms} ms",
                    rows.rows.len(),
                    rows.columns.len()
                );
                if rows.truncated {
                    text.push_str("；结果超过行数上限，只带回了一部分");
                }
                if *clipped {
                    text.push_str("；有些单元格太长，已截断");
                }
                text
            }
            ToolOutcome::Written {
                rows_affected,
                undoable,
                ..
            } => {
                let mut text = format!("用户确认后已执行，影响 {rows_affected} 行");
                if *undoable {
                    text.push_str("，可以撤销");
                }
                text
            }
            ToolOutcome::Refused { reason } | ToolOutcome::Declined { reason } => reason.clone(),
            ToolOutcome::Failed { unknown, .. } => {
                if *unknown {
                    "提交途中连接断开，没法确认这次修改有没有生效".to_string()
                } else {
                    "执行出错，没有带回结果".to_string()
                }
            }
        }
    }

    /// 落盘用的状态。
    pub fn status(&self) -> ToolStatus {
        match self {
            ToolOutcome::Tables { .. }
            | ToolOutcome::Schema { .. }
            | ToolOutcome::Count { .. }
            | ToolOutcome::Rows { .. }
            | ToolOutcome::Written { .. } => ToolStatus::Done,
            ToolOutcome::Refused { .. } => ToolStatus::Refused,
            ToolOutcome::Declined { .. } => ToolStatus::Declined,
            ToolOutcome::Failed { .. } => ToolStatus::Failed,
        }
    }
}

/// 一次工具调用的执行结果：给模型的那段文本，和给界面（以及落盘摘要）的结局。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Executed {
    pub for_model: String,
    pub outcome: ToolOutcome,
}

/// 经 Channel 逐个发给前端的一步。边收边显示；一轮结束后以命令的返回值为准
/// （出错时前端重新读取落盘的消息，边收边攒的内容作废）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ChatEvent {
    /// 这一轮开始了：先告诉前端这一轮和对话的编号。
    Started {
        turn_id: String,
        conversation_id: String,
        /// 用户这条消息落盘后的编号。
        user_message_id: i64,
    },
    /// 第几次请求模型开始了（从 1 起）。
    Round {
        round: u32,
    },
    TextDelta {
        text: String,
    },
    ReasoningDelta {
        text: String,
    },
    /// 模型报出了一个工具调用的名字（参数可能还没收全）。
    ToolAnnounced {
        call_id: String,
        name: String,
    },
    /// 开始执行一次工具调用。
    ToolStarted {
        call_id: String,
        arguments: ToolArguments,
    },
    /// 一次工具调用有了结局。
    ToolFinished {
        call_id: String,
        outcome: ToolOutcome,
    },
    /// 模型给的工具名或参数不合法，没有执行。
    ToolInvalid {
        call_id: String,
        name: String,
        reason: String,
    },
    /// 有一份写提议，等用户在确认卡片上决定。
    AwaitingProposal {
        call_id: String,
        proposal: Box<Proposal>,
    },
    /// 这一份写提议已经有了结局（不再等用户）。
    ProposalResolved {
        call_id: String,
    },
    /// 这一次请求的上下文报告（用量条）。
    Context {
        context: crate::ai::ContextReport,
    },
}

/// 一轮对话的结局。返回它的时候，这一轮的消息已经落盘。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnOutcome {
    pub turn_id: String,
    pub conversation_id: String,
    /// 这一轮落盘的消息（用户这条、每次工具调用、模型的回答），按次序。
    pub messages: Vec<StoredMessage>,
    pub context: crate::ai::ContextReport,
    /// 这个渠道今天的用量（结账之后的数）。账本写不进去时为空。
    pub usage: Option<crate::ai::DayUsage>,
    /// 回答已经拿到、但有事情要告诉用户（比如用量没能记进账本）。
    pub warning: Option<String>,
    /// 为什么停下。
    pub stop: TurnStop,
}

/// 用户对一份写提议的决定（`chat_decide` 的入参）。
///
/// 它只用来说明"把什么告诉模型"，**不触发任何执行**：执行是用户在卡片上点"执行"、走
/// `safety_confirm` 完成的。后端会到审计库里核对这次执行确实发生过、执行的确实是这份提议的那条语句；
/// 核对不上就按"没有执行"回给模型。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(
    tag = "decision",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ProposalDecision {
    /// 用户点了执行，闸门报告执行成功。`change_id` 是闸门给的那条变更记录。
    Confirmed { change_id: String },
    /// 没有执行：用户拒绝、关掉了卡片，或者卡片上执行失败（提议随之作废）。`reason` 给模型看。
    Rejected { reason: String },
}

/// 记一件 AI 事件（查询、被拦下的语句、写提议的结局）。工具层和写提议两边共用。
/// `reason` 只放 DBHarbor 自己写的文字：数据库的报错原文可能回显语句里的字面量，调用方不要传进来。
#[allow(clippy::too_many_arguments)]
pub(crate) fn ai_event(
    safety: &crate::safety::SafetyService,
    turn: &query::TurnContext,
    action: crate::safety::audit::AiAction,
    statement: Option<&str>,
    reason: Option<&str>,
    rows: Option<u64>,
    truncated: bool,
    change_id: Option<&str>,
) -> Result<(), crate::error::AppError> {
    safety.ai_event(&crate::safety::audit::AiEventDraft {
        connection_id: &turn.connection_id,
        conversation_id: Some(&turn.conversation_id),
        action,
        statement,
        reason,
        rows,
        truncated,
        change_id,
    })
}

#[cfg(test)]
pub(crate) mod support;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod e2e;

#[cfg(test)]
mod e2e_limits;
