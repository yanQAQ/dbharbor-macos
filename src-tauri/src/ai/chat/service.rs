//! 对话循环：一轮里"请求模型 → 执行工具 → 把结果回给模型"，转到模型说完为止。
//!
//! 写操作在这里只有一种形态：向闸门**要一份提议**，然后等用户在确认卡片上决定。这个文件里没有
//! 一行代码能执行写语句——它从不调用 `SafetyService::confirm` / `run`。执行只发生在用户点卡片上的
//! "执行"、前端调用 `safety_confirm` 的时候。之后前端把闸门给的变更编号传回来，这里到审计库里核对
//! 它确实发生过、确实是这份提议的那条语句，再把结果告诉模型；核对不上就按"没有执行"回。
//!
//! 工具循环持续到模型回答或用户中止。每次请求仍检查上下文和用户设置的预算。

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{oneshot, Notify};

use super::{
    ai_event, context, fallback,
    history::{AnswerKind, ChatHistory, NewMessage},
    preferences::{Preferences, Shared},
    query::{Tools, TurnContext},
    tools, ChatEvent, Executed, ProposalDecision, StoredMessage, ToolArguments, ToolOutcome,
    TurnInput, TurnOutcome,
};
use crate::{
    ai::{
        budget,
        config::ProviderConfig,
        protocol::{
            AssistantContent, AssistantOutput, ChatMessage, ChatRequest, StreamEvent, ToolCall,
            MAX_MESSAGES, MAX_REQUEST_BYTES,
        },
        ChatOutcome, ContextReport, ProviderService,
    },
    error::{AppError, ErrorCode},
    safety::{
        audit::{AiAction, ChangeRecord, Source, Status},
        service::{Proposal, SafetyService, SqlOutcome},
    },
    sql,
    vault::{ConnectionService, SettingsService},
};

/// 用户一句话最长多少字符。
pub(super) const MAX_USER_TEXT_CHARS: usize = 20_000;
/// 前端传回来的"为什么没执行"最长多少字符。
const MAX_DECISION_REASON_CHARS: usize = 500;
/// 等用户在卡片上决定，最多等到提议过期（闸门给的有效期是 10 分钟）。
const PROPOSAL_WAIT: Duration = Duration::from_secs(10 * 60);

/// 这一轮为什么停下。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStop {
    /// 模型说完了。
    Answered,
    /// 用户中止，或者窗口重载导致对话中断。
    Cancelled,
}

/// 交给界面的实时事件。窗口退出时由宿主请求中止。
pub type EventSink<'a> = &'a mut (dyn FnMut(ChatEvent) + Send);

/// 只暂存界面需要的事件。渠道仍逐片记账，连续文字在进入 IPC 前合并。
#[derive(Default)]
struct Preview {
    events: Vec<StreamEvent>,
    bytes: usize,
    overflow: bool,
}

impl Preview {
    fn push(&mut self, event: StreamEvent) {
        if self.overflow {
            return;
        }
        self.bytes += match &event {
            StreamEvent::TextDelta { text } | StreamEvent::ReasoningDelta { text } => text.len(),
            StreamEvent::ToolCallStart { id, name, .. } => id.len() + name.len(),
            _ => return,
        };
        if self.bytes > 2 << 20 || self.events.len() >= 512 {
            self.overflow = true;
            return;
        }
        match (self.events.last_mut(), event) {
            (Some(StreamEvent::TextDelta { text }), StreamEvent::TextDelta { text: more })
            | (
                Some(StreamEvent::ReasoningDelta { text }),
                StreamEvent::ReasoningDelta { text: more },
            ) => text.push_str(&more),
            (_, event) => self.events.push(event),
        }
    }
}

/// 正在跑的这一轮。
struct Turn {
    id: String,
    context: TurnContext,
    /// 渠道有没有启用原生工具调用。
    native: bool,
}

/// 模型报上来的一个调用：编号、名字、参数原文（JSON 文本）。
#[derive(Debug, PartialEq, Eq)]
struct Call {
    id: String,
    name: String,
    arguments: String,
}

/// 对话和停止信号一起登记，确认卡片也在同一把锁下交接，避免停止和挂起卡片相互错过。
struct ActiveTurn {
    context: TurnContext,
    stop: Arc<Notify>,
    stopped: Option<&'static str>,
    decision: Option<oneshot::Sender<ProposalDecision>>,
}

impl ActiveTurn {
    fn cancel(&mut self, note: &'static str) {
        self.stopped.get_or_insert(note);
        self.stop.notify_one();
        if let Some(tx) = self.decision.take() {
            let _ = tx.send(rejected());
        }
    }
}

fn rejected() -> ProposalDecision {
    ProposalDecision::Rejected {
        reason: "这一轮已停止，未确认的写提议已作废".into(),
    }
}

/// 等用户决定的结果。
enum Verdict {
    Decided(ProposalDecision),
    /// 一直没人决定，等到头了。
    TimedOut,
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // 锁被"毒化"说明上一次持有它的操作中途崩溃了。这里只保护内存里的登记表，重置它没有副作用
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// 模型给的标识符在事件里最多留这么多字符。
fn clip(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// 没有执行：原因回给模型，也记进对话。
fn not_executed(reason: String) -> Executed {
    Executed {
        for_model: json!({ "executed": false, "reason": reason }).to_string(),
        outcome: ToolOutcome::Refused { reason },
    }
}

/// 每个估算 token 至多占 4 字节。单个批次仍过大时，交给渠道层按常规报告错误。
fn message_capacity(available: u64) -> u64 {
    available.min((MAX_REQUEST_BYTES / 4) as u64)
}

/// 先预留系统提示和当前问题，再从最近的完整问答开始装入。首个放不下的轮次之前全部省略。
fn initial_messages(
    history: &ChatHistory,
    conversation_id: &str,
    user_id: i64,
    system: String,
    text: &str,
    available: u64,
) -> Result<(Vec<ChatMessage>, usize), AppError> {
    let system = ChatMessage::System { content: system };
    let current = ChatMessage::User {
        content: text.to_string(),
    };
    let mut remaining = message_capacity(available)
        .saturating_sub(budget::estimate_message(&system) + budget::estimate_message(&current));
    let mut messages = vec![system];
    let dropped = history.visit_recent_turns(conversation_id, user_id, |question, answer, reads| {
        // 两条历史消息和最后的当前问题。
        if messages.len() + 3 > MAX_MESSAGES {
            return false;
        }
        let user = ChatMessage::User { content: question };
        let assistant = ChatMessage::Assistant(AssistantContent {
            content: answer.unwrap_or_else(|| {
                format!("（历史记录：这轮对话未完成，没有最终答复。已完成 {reads} 次只读查询，结果未保留。写入状态需另行核实。）")
            }),
            tool_calls: Vec::new(),
        });
        let cost = budget::estimate_message(&user) + budget::estimate_message(&assistant);
        if cost > remaining {
            return false;
        }
        remaining -= cost;
        messages.extend([assistant, user]);
        true
    })?;
    messages[1..].reverse();
    messages.push(current);
    Ok((messages, dropped))
}

/// 问答历史总是成对出现，工具批次由一条助手消息及其所有结果组成（兼容模式下结果是 User）。
/// 优先保留本轮原始问题和最新完整批次，避免长会话在历史裁剪之前撞上协议的消息数限制。
fn trim_context(
    messages: &mut Vec<ChatMessage>,
    question: &mut usize,
    available: u64,
) -> (usize, usize) {
    let capacity = message_capacity(available);
    let mut cost = messages.iter().map(budget::estimate_message).sum::<u64>();
    let mut first = 1;
    while first < *question && (cost > capacity || messages.len() - (first - 1) > MAX_MESSAGES) {
        cost -= budget::estimate_message(&messages[first])
            + budget::estimate_message(&messages[first + 1]);
        first += 2;
    }
    messages.drain(1..first);
    *question -= first - 1;
    let start = *question + 1;
    let mut keep = start;
    while cost > capacity || messages.len() - (keep - start) > MAX_MESSAGES {
        let Some(next) = messages
            .iter()
            .enumerate()
            .skip(keep + 1)
            .find_map(|(i, m)| matches!(m, ChatMessage::Assistant(_)).then_some(i))
        else {
            break;
        };
        cost -= messages[keep..next]
            .iter()
            .map(budget::estimate_message)
            .sum::<u64>();
        keep = next;
    }
    messages.drain(start..keep);
    ((first - 1) / 2, keep - start)
}

/// 审计库里的一条变更记录是不是这份提议的执行结果：同一个来源（AI）、同一条连接、同样的语句。
fn matches_change(record: &ChangeRecord, proposal: &Proposal, connection_id: &str) -> bool {
    record.source == Source::Ai
        && record.connection_id == connection_id
        && record.statements.len() == proposal.statements.len()
        && record
            .statements
            .iter()
            .zip(&proposal.statements)
            .all(|(executed, shown)| executed.sql == *shown)
}

pub struct ChatService {
    safety: Arc<SafetyService>,
    tools: Tools,
    providers: Arc<ProviderService>,
    preferences: Shared,
    /// 打不开也不妨碍启动：对话照常可用，只是历史存不下来（每次都如实报错）。
    history: Result<Arc<ChatHistory>, Arc<AppError>>,
    /// 按轮次编号登记。同一次对话不能同时跑两轮。
    running: Mutex<HashMap<String, ActiveTurn>>,
    /// 窗口重载后供用户找回对话。只在进程内保留两个编号。
    interrupted: Mutex<Option<TurnContext>>,
    /// 等用户决定最多等多久（再与提议的剩余有效期取小）。测试里调短。
    proposal_wait: Duration,
}

impl ChatService {
    pub fn new(
        connections: Arc<ConnectionService>,
        settings: Arc<SettingsService>,
        safety: Arc<SafetyService>,
        providers: Arc<ProviderService>,
        history: Result<Arc<ChatHistory>, Arc<AppError>>,
        preferences: Shared,
    ) -> Self {
        Self {
            tools: Tools::new(
                connections,
                settings,
                Arc::clone(&safety),
                Arc::clone(&preferences),
            ),
            safety,
            providers,
            preferences,
            history,
            running: Mutex::new(HashMap::new()),
            interrupted: Mutex::new(None),
            proposal_wait: PROPOSAL_WAIT,
        }
    }

    /// 测试用：把"等用户决定"的上限调短。
    #[cfg(test)]
    pub(crate) fn set_proposal_wait(&mut self, wait: Duration) {
        self.proposal_wait = wait;
    }

    /// 对话历史。打不开时每次都如实报错。
    fn history(&self) -> Result<Arc<ChatHistory>, AppError> {
        match &self.history {
            Ok(history) => Ok(Arc::clone(history)),
            Err(err) => Err(AppError::new(err.code, err.message.clone())),
        }
    }

    // -----------------------------------------------------------------------
    // 只看结构与历史
    // -----------------------------------------------------------------------

    /// 能勾选的库 / 表清单（按库 / 模式分组）。只看结构。
    pub async fn schema_groups(
        &self,
        connection_id: &str,
    ) -> Result<Vec<super::SchemaGroup>, AppError> {
        self.tools.schema_groups(connection_id).await
    }

    /// 某条连接上 AI 一次最多带回多少行。
    pub fn row_limit(&self, connection_id: &str) -> Result<u64, AppError> {
        self.tools.row_limit(connection_id)
    }

    /// 一条连接的偏好。"允许发送示例数据"默认关闭，读不出来也按关闭算。
    pub fn preferences(&self, connection_id: &str) -> Preferences {
        self.preferences.of(connection_id)
    }

    /// 打开或关上某条连接的"允许发送示例数据"。
    pub fn set_sample_data(
        &self,
        connection_id: &str,
        enabled: bool,
    ) -> Result<Preferences, AppError> {
        self.preferences.set_sample_data(connection_id, enabled)
    }

    pub fn conversations(
        &self,
        connection_id: Option<&str>,
    ) -> Result<Vec<super::ConversationSummary>, AppError> {
        self.history()?.conversations(connection_id)
    }

    pub fn search(
        &self,
        connection_id: Option<&str>,
        query: &str,
    ) -> Result<Vec<super::ConversationSummary>, AppError> {
        self.history()?.search(connection_id, query)
    }

    pub fn messages(&self, conversation_id: &str) -> Result<Vec<StoredMessage>, AppError> {
        self.history()?.messages(conversation_id)
    }

    pub fn message_page(
        &self,
        conversation_id: &str,
        before: Option<i64>,
        limit: u32,
    ) -> Result<Vec<StoredMessage>, AppError> {
        self.history()?
            .message_range(conversation_id, 0, before, Some(limit.clamp(1, 200)))
    }

    pub fn delete_conversation(&self, conversation_id: &str) -> Result<(), AppError> {
        self.history()?.delete(conversation_id)
    }

    /// 删掉已经不存在的连接名下的对话（启动时清理）。
    pub fn forget_connections(&self, keep: &[String]) -> Result<u64, AppError> {
        self.history()?.forget_connections(keep)
    }

    // -----------------------------------------------------------------------
    // 一轮对话
    // -----------------------------------------------------------------------

    /// 发起一轮：把用户的话记下来，转到模型说完为止。返回的时候这一轮的消息已经落盘。
    ///
    /// 出错时返回 `Err`：出错之前已经发生的事（查过的语句、用户确认过的写操作）照样落盘，
    /// 并追加一条说明；前端收到 `Err` 后重新读取这次对话。
    pub async fn send(
        &self,
        input: &TurnInput,
        sink: EventSink<'_>,
    ) -> Result<TurnOutcome, AppError> {
        let text = input.text.trim();
        if text.is_empty() {
            return Err(invalid("没有要发送的内容"));
        }
        if text.chars().count() > MAX_USER_TEXT_CHARS {
            return Err(invalid(format!(
                "一句话最多 {MAX_USER_TEXT_CHARS} 个字符：请精简一些，或者分几次说"
            )));
        }
        let history = self.history()?;
        let provider = self.providers.get(&input.provider_id)?;
        let session = self.tools.session(&input.connection_id)?;

        // 接着哪次对话说：必须是这条连接自己的对话
        let conversation_id = match input.conversation_id.as_deref().filter(|id| !id.is_empty()) {
            Some(id) => match history.connection_of(id)? {
                Some(owner) if owner == input.connection_id => id.to_string(),
                Some(_) => {
                    return Err(invalid("这次对话属于另一条连接：请在这里新开一次对话"));
                }
                None => return Err(invalid("找不到这次对话，它可能已经被删除")),
            },
            None => history.begin(&input.connection_id, text)?,
        };

        let turn = Turn {
            id: uuid::Uuid::new_v4().to_string(),
            context: TurnContext {
                conversation_id: conversation_id.clone(),
                connection_id: input.connection_id.clone(),
            },
            native: provider.settings.tools,
        };
        {
            let mut running = locked(&self.running);
            if running
                .values()
                .any(|active| active.context.conversation_id == conversation_id)
            {
                return Err(invalid("这次对话正在回答中，请等它说完，或者先中止"));
            }
            running.insert(
                turn.id.clone(),
                ActiveTurn {
                    context: turn.context.clone(),
                    stop: Arc::new(Notify::new()),
                    stopped: None,
                    decision: None,
                },
            );
        }
        let outcome = self
            .run_turn(&turn, input, &provider, session, history, sink)
            .await;
        locked(&self.running).remove(&turn.id);
        outcome
    }

    async fn run_turn(
        &self,
        turn: &Turn,
        input: &TurnInput,
        provider: &ProviderConfig,
        session: Arc<dyn crate::drivers::DbDriver>,
        history: Arc<ChatHistory>,
        sink: EventSink<'_>,
    ) -> Result<TurnOutcome, AppError> {
        let text = input.text.trim();
        let conversation_id = turn.context.conversation_id.clone();
        let user_message = history.append(&conversation_id, &NewMessage::User { text })?;
        sink(ChatEvent::Started {
            turn_id: turn.id.clone(),
            conversation_id: conversation_id.clone(),
            user_message_id: user_message.id(),
        });
        let result = self
            .loop_turn(
                turn,
                input,
                text,
                provider,
                &session,
                &history,
                user_message.id(),
                sink,
            )
            .await;
        match result {
            Ok(outcome) => Ok(outcome),
            Err(err) => {
                // 出错之前发生的事已经落盘；再追加一条说明，界面上看得出这一轮没说完
                let note = format!("这一轮没能完成：{}", err.message);
                let _ = history.append(&conversation_id, &NewMessage::Notice { text: &note });
                Err(err)
            }
        }
    }

    pub fn is_busy(&self) -> bool {
        !locked(&self.running).is_empty()
    }

    fn is_cancelled(&self, turn_id: &str) -> bool {
        self.stop_note(turn_id).is_some()
    }

    fn stop_note(&self, turn_id: &str) -> Option<&'static str> {
        locked(&self.running)
            .get(turn_id)
            .and_then(|active| active.stopped)
    }

    /// 停止已失去接收窗口的轮次，包括正在等待用户决定的写提议。
    pub fn interrupt_for_reload(&self) {
        let mut running = locked(&self.running);
        for active in running
            .values_mut()
            .filter(|active| active.stopped.is_none())
        {
            *locked(&self.interrupted) = Some(active.context.clone());
            active.cancel("窗口已重新加载，这一轮已停止。已确认的写入请到变更历史核对。");
        }
    }

    pub(crate) fn take_interrupted(&self) -> Option<TurnContext> {
        locked(&self.interrupted).take()
    }

    /// 这一次请求渠道、边收边把事件交给 `relay`。
    ///
    /// 请求放在一个独立的任务里跑：这一轮被中止时这里**立刻**返回 `None`，循环不再等它、也不再转交
    /// 它后面的事件；请求本身照常在后台跑完——账本按渠道实报的用量结账，不会把最坏情况一直留在账上。
    async fn ask_model(
        &self,
        turn_id: &str,
        provider: &ProviderConfig,
        request: ChatRequest,
        relay: crate::ai::protocol::EventSink<'_>,
    ) -> Option<Result<(ChatOutcome, ChatRequest), AppError>> {
        let stop = Arc::clone(&locked(&self.running).get(turn_id)?.stop);
        // 请求发出去之前就已经被中止：根本不发，不花一个 token
        if self.is_cancelled(turn_id) {
            return None;
        }
        let pending = Arc::new(Mutex::new(Preview::default()));
        let events = Arc::downgrade(&pending);
        let providers = Arc::clone(&self.providers);
        let provider_id = provider.id.clone();
        let ready = Arc::new(Notify::new());
        let wake = Arc::clone(&ready);
        // 任务直接接管请求，完成后交还给工具循环。中止时任务仍可独立结账。
        let mut call = tokio::spawn(async move {
            let mut forward = |event| {
                if let Some(buffer) = events.upgrade() {
                    let mut preview = locked(&buffer);
                    let empty = preview.events.is_empty();
                    preview.push(event);
                    if empty && (!preview.events.is_empty() || preview.overflow) {
                        wake.notify_one();
                    }
                }
            };
            let outcome = providers.chat(&provider_id, &request, &mut forward).await?;
            Ok((outcome, request))
        });
        loop {
            let finished = tokio::select! {
                biased;
                () = stop.notified() => return None,
                outcome = &mut call => Some(outcome),
                () = async {
                    ready.notified().await;
                    tokio::time::sleep(Duration::from_millis(40)).await;
                } => None,
            };
            // 结束也要送出最后一段。调用界面回调时不持锁，回调本身就可能要求停止。
            let preview = std::mem::take(&mut *locked(&pending));
            if preview.overflow {
                return Some(Err(AppError::new(
                    ErrorCode::ProviderResponse,
                    "渠道短时间内返回的内容过多，已停止本轮。请缩小问题范围后重试。",
                )));
            }
            for event in preview.events {
                if self.is_cancelled(turn_id) {
                    return None;
                }
                relay(event);
            }
            if let Some(result) = finished {
                if self.is_cancelled(turn_id) {
                    return None;
                }
                return Some(result.unwrap_or_else(|_| {
                    Err(AppError::internal("请求渠道的任务意外结束，请重试"))
                }));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn loop_turn(
        &self,
        turn: &Turn,
        input: &TurnInput,
        text: &str,
        provider: &ProviderConfig,
        session: &Arc<dyn crate::drivers::DbDriver>,
        history: &ChatHistory,
        user_id: i64,
        sink: EventSink<'_>,
    ) -> Result<TurnOutcome, AppError> {
        let conversation_id = turn.context.conversation_id.clone();
        // 系统提示：内置的规矩 + 勾选的表的结构（只有结构）+ 用户给渠道的附加指示
        let schema_context = context::build(session.as_ref(), &input.schema_tables).await?;
        let extra = match (provider.settings.system_prompt.as_deref(), turn.native) {
            (Some(extra), true) => extra.to_string(),
            (Some(extra), false) => format!("{}\n\n{}", fallback::instructions(), extra),
            (None, false) => fallback::instructions(),
            (None, true) => String::new(),
        };
        let system = context::system_prompt(
            session.database_name().await?,
            session.engine_label(),
            &schema_context,
            &extra,
        );
        let definitions = if turn.native {
            tools::definitions()
        } else {
            Vec::new()
        };
        let mut stop = TurnStop::Answered;
        let mut context = ContextReport {
            estimated_input_tokens: 0,
            available_tokens: 0,
            dropped_turns: 0,
            dropped_messages: 0,
        };
        let mut usage = None;
        let mut warnings: Vec<String> = Vec::new();

        let capacity = budget::budget(
            provider.settings.context_window,
            provider.settings.max_output_tokens,
        )?
        .available;
        let available = capacity.saturating_sub(budget::estimate_tools(&definitions));
        let (messages, mut dropped_turns) =
            initial_messages(history, &conversation_id, user_id, system, text, available)?;
        let mut question = messages.len() - 1;
        let mut request = ChatRequest {
            messages,
            tools: definitions,
        };
        let mut dropped_tools = 0;
        let mut round = 0u32;
        loop {
            round = round.saturating_add(1);
            if self.is_cancelled(&turn.id) {
                stop = TurnStop::Cancelled;
                break;
            }
            sink(ChatEvent::Round { round });
            if round > 1 {
                let (turns, tools) = trim_context(&mut request.messages, &mut question, available);
                dropped_turns += turns;
                if tools > 0 && dropped_tools == 0 {
                    warnings.push(
                        "本轮上下文较长，已省略较早的工具调用与结果，保留了原问题和最近的查询。"
                            .into(),
                    );
                }
                dropped_tools += tools;
            }
            let mut relay = |event: StreamEvent| match event {
                StreamEvent::TextDelta { text } => sink(ChatEvent::TextDelta { text }),
                StreamEvent::ReasoningDelta { text } => sink(ChatEvent::ReasoningDelta { text }),
                StreamEvent::ToolCallStart { id, name, .. } => sink(ChatEvent::ToolAnnounced {
                    call_id: clip(&id, 200),
                    name: clip(&name, 100),
                }),
                StreamEvent::ToolCallReady { .. }
                | StreamEvent::Usage { .. }
                | StreamEvent::Finished { .. } => {}
            };
            // 中止会立刻打断这次等待（请求本身在后台跑完，见 ask_model）
            let Some(answered) = self
                .ask_model(&turn.id, provider, request, &mut relay)
                .await
            else {
                stop = TurnStop::Cancelled;
                break;
            };
            let (outcome, previous) = answered?;
            request = previous;
            context = outcome.context;
            context.dropped_turns += dropped_turns;
            context.dropped_messages += dropped_turns * 2 + dropped_tools;
            usage = outcome.usage;
            if let Some(warning) = outcome.warning {
                if !warnings.contains(&warning) {
                    warnings.push(warning);
                }
            }
            let (calls, reply) = split_calls(&outcome.output, round, turn.native);
            if calls.is_empty() {
                // 说完了
                history.append(
                    &conversation_id,
                    &NewMessage::Assistant {
                        text: &reply,
                        kind: AnswerKind::Answer,
                    },
                )?;
                break;
            }
            // 还要调工具：模型在调用之前说的话照常落盘。它是过程说明，下次不回放给模型
            if !reply.trim().is_empty() {
                history.append(
                    &conversation_id,
                    &NewMessage::Assistant {
                        text: &reply,
                        kind: AnswerKind::Note,
                    },
                )?;
            }
            let messages = &mut request.messages;
            messages.push(ChatMessage::Assistant(AssistantContent {
                content: reply,
                tool_calls: if turn.native {
                    calls
                        .iter()
                        .map(|call| ToolCall {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            arguments: call.arguments.clone(),
                        })
                        .collect()
                } else {
                    Vec::new()
                },
            }));
            let mut results: Vec<(String, String)> = Vec::new();
            for call in calls {
                if self.is_cancelled(&turn.id) {
                    break;
                }
                let content = self.execute_call(turn, &call, history, &mut *sink).await?;
                if turn.native {
                    messages.push(ChatMessage::Tool {
                        tool_call_id: call.id,
                        name: call.name,
                        content,
                    });
                } else {
                    results.push((call.name, content));
                }
            }
            if self.is_cancelled(&turn.id) {
                stop = TurnStop::Cancelled;
                break;
            }
            if !turn.native {
                messages.push(ChatMessage::User {
                    content: fallback::wrap_results(&results),
                });
            }
        }

        if stop == TurnStop::Cancelled {
            history.append(
                &conversation_id,
                &NewMessage::Notice {
                    text: self.stop_note(&turn.id).unwrap_or("这一轮已停止"),
                },
            )?;
        }
        let messages = history.message_range(&conversation_id, user_id - 1, None, None)?;
        Ok(TurnOutcome {
            turn_id: turn.id.clone(),
            conversation_id: conversation_id.clone(),
            messages,
            context,
            usage,
            warning: (!warnings.is_empty()).then(|| warnings.join("；")),
            stop,
        })
    }

    /// 执行一次工具调用，把结局落盘并报给前端。
    async fn execute_call(
        &self,
        turn: &Turn,
        call: &Call,
        history: &ChatHistory,
        sink: EventSink<'_>,
    ) -> Result<String, AppError> {
        let call_id = clip(&call.id, 200);
        let (name, arguments, executed) = match tools::parse(&call.name, &call.arguments) {
            Err(reason) => {
                // 工具名不认识、参数不合法：不执行，把原因回给模型
                sink(ChatEvent::ToolInvalid {
                    call_id: call_id.clone(),
                    name: clip(&call.name, 100),
                    reason: reason.clone(),
                });
                (
                    call.name.clone(),
                    None,
                    Executed {
                        for_model: json!({ "error": reason }).to_string(),
                        outcome: ToolOutcome::Refused { reason },
                    },
                )
            }
            Ok(parsed) => {
                sink(ChatEvent::ToolStarted {
                    call_id: call_id.clone(),
                    arguments: parsed.arguments.clone(),
                });
                let executed = match &parsed.arguments {
                    ToolArguments::ProposeSqlChange { sql } => {
                        self.propose(turn, &call_id, sql, &mut *sink).await?
                    }
                    _ => self.tools.execute(&turn.context, &parsed).await,
                };
                (parsed.name.to_string(), Some(parsed.arguments), executed)
            }
        };
        let status = executed.outcome.status();
        let summary = executed.outcome.summary();
        if arguments.is_some() {
            sink(ChatEvent::ToolFinished {
                call_id,
                outcome: executed.outcome,
            });
        }
        history.append(
            &turn.context.conversation_id,
            &NewMessage::Tool {
                name: &name,
                arguments: arguments.as_ref(),
                status,
                summary: &summary,
            },
        )?;
        Ok(executed.for_model)
    }

    // -----------------------------------------------------------------------
    // 写提议：要一份提议，等用户决定，把结局回给模型
    // -----------------------------------------------------------------------

    /// 向闸门要一份写提议，等用户在确认卡片上决定。
    /// 这里**从不执行**任何东西：执行是用户点卡片上的"执行"、前端调用 `safety_confirm`。
    async fn propose(
        &self,
        turn: &Turn,
        call_id: &str,
        sql_text: &str,
        sink: EventSink<'_>,
    ) -> Result<Executed, AppError> {
        // 审计库不可用就不碰闸门：提议的登记和之后的结局都要记审计，记不了就不做
        if let Err(err) = self.safety.audit_ready() {
            return Ok(not_executed(format!(
                "本地审计库不可用，AI 暂时不能提议写操作（{}）",
                err.message
            )));
        }
        // 只读的语句没有东西需要确认
        let session = self.tools.session(&turn.context.connection_id)?;
        if sql::analyze(session.dialect(), sql_text).is_read_only() {
            return Ok(not_executed(
                "这条语句是只读查询，没有东西需要用户确认：查询请用 run_readonly_sql".to_string(),
            ));
        }
        let proposal = match self
            .safety
            .propose_sql(&turn.context.connection_id, Source::Ai, sql_text, &[])
            .await
        {
            Ok(SqlOutcome::Proposal { proposal }) => *proposal,
            Ok(SqlOutcome::Results { .. }) => {
                return Ok(not_executed(
                    "这条语句是只读查询，没有东西需要用户确认：查询请用 run_readonly_sql"
                        .to_string(),
                ));
            }
            // 闸门拒绝了（L3、黑名单、只读连接、一次好几条……）：记进审计，告诉模型
            Err(err) => {
                ai_event(
                    &self.safety,
                    &turn.context,
                    AiAction::Blocked,
                    Some(sql_text),
                    Some(&clip(&err.message, MAX_DECISION_REASON_CHARS)),
                    None,
                    false,
                    None,
                )?;
                return Ok(not_executed(err.message));
            }
        };
        ai_event(
            &self.safety,
            &turn.context,
            AiAction::Proposed,
            Some(sql_text),
            None,
            None,
            false,
            None,
        )?;
        let (tx, rx) = oneshot::channel();
        let waiting = {
            let mut running = locked(&self.running);
            if let Some(active) = running
                .get_mut(&turn.id)
                .filter(|active| active.stopped.is_none())
            {
                active.decision = Some(tx);
                true
            } else {
                false
            }
        };
        if !waiting {
            return self.settle(turn, sql_text, &proposal, Verdict::Decided(rejected()));
        }
        // 卡片一到界面就可能被关闭。发事件时必须已经可以接收决定，且不能持有登记表的锁。
        sink(ChatEvent::AwaitingProposal {
            call_id: call_id.to_string(),
            proposal: Box::new(proposal.clone()),
        });
        let verdict = self.wait_for_decision(rx, &proposal).await;
        if let Some(active) = locked(&self.running).get_mut(&turn.id) {
            active.decision = None;
        }
        sink(ChatEvent::ProposalResolved {
            call_id: call_id.to_string(),
        });
        self.settle(turn, sql_text, &proposal, verdict)
    }

    /// 等用户决定，最多等到提议过期。
    async fn wait_for_decision(
        &self,
        rx: oneshot::Receiver<ProposalDecision>,
        proposal: &Proposal,
    ) -> Verdict {
        // 不超过闸门给这份提议的有效期：过期之后它本来就作废了
        let left = Duration::from_millis(proposal.expires_at.saturating_sub(now_millis()));
        tokio::select! {
            decided = rx => match decided {
                Ok(decision) => Verdict::Decided(decision),
                // 发送端没了（这一轮被整个撤掉）：当作没有人决定
                Err(_) => Verdict::TimedOut,
            },
            _ = tokio::time::sleep(self.proposal_wait.min(left)) => Verdict::TimedOut,
        }
    }

    /// 用户对一份写提议的决定。只说明"把什么告诉模型"，不触发任何执行。
    /// 提议已经不在等待（过期了、这一轮结束了）时报错，由界面收起卡片。
    pub fn decide(&self, turn_id: &str, decision: ProposalDecision) -> Result<(), AppError> {
        if let ProposalDecision::Rejected { reason } = &decision {
            if reason.chars().count() > MAX_DECISION_REASON_CHARS {
                return Err(invalid(format!(
                    "说明最多 {MAX_DECISION_REASON_CHARS} 个字符"
                )));
            }
        }
        let sent = locked(&self.running)
            .get_mut(turn_id)
            .and_then(|active| active.decision.take())
            .is_some_and(|tx| tx.send(decision).is_ok());
        if sent {
            Ok(())
        } else {
            Err(invalid(
                "这份提议已经不在等待确认了（已过期，或者这一轮已经结束）",
            ))
        }
    }

    /// 中止一轮：等用户决定的提议按"用户中止"处理，循环在下一步之前停下；
    /// 正在等渠道回应的那一次请求不再等它（请求本身在后台跑完，账本照常结账）。
    /// 只认正在跑的轮次——别的编号什么都不做，也不留下标记。
    pub fn cancel(&self, turn_id: &str) {
        if let Some(active) = locked(&self.running).get_mut(turn_id) {
            active.cancel("用户中止了这一轮");
        }
    }

    /// 一份提议有了结局：把它作废（不再挂在闸门里），记审计，决定怎么告诉模型。
    fn settle(
        &self,
        turn: &Turn,
        sql_text: &str,
        proposal: &Proposal,
        verdict: Verdict,
    ) -> Result<Executed, AppError> {
        let context = &turn.context;
        let executed = |value: serde_json::Value| value.to_string();
        // 不管哪种结局，这份提议都不再挂着：执行过的已经被闸门取走，没执行过的现在作废——
        // 尤其是"前端说执行了、却对不上"的那种，不能留下一个还能被确认的提议
        self.safety.discard(&proposal.id);
        // 这份提议的执行到底产生了哪条变更记录，只认闸门自己记下的因果：时间先后不作数——同一毫秒里
        // 发生的事分不出先后。闸门记下了，执行就已经发生：用户点了执行之后又点了中止、或者恰好过了
        // 有效期，都照样按"执行了"处理（以审计为准）。闸门没有记录，前端说执行了也不算数——
        // 拿别的记录来冒充（人执行的那一条、AI 以前执行过的同一条语句）一律按没有执行处理
        let recorded = self.safety.executed_change_of(&proposal.id);
        if let Some(change_id) = recorded {
            // 再到审计库里核对一遍：这条记录是 AI 来源、同一条连接、同样的语句。
            // 任何一样对不上都按没有执行处理
            let record = self
                .safety
                .change_detail(&change_id)
                .ok()
                .map(|detail| detail.record)
                .filter(|record: &ChangeRecord| {
                    matches_change(record, proposal, &context.connection_id)
                });
            return match record {
                Some(record) if record.status == Status::Committed => {
                    ai_event(
                        &self.safety,
                        context,
                        AiAction::Confirmed,
                        Some(sql_text),
                        None,
                        Some(record.rows),
                        false,
                        Some(&change_id),
                    )?;
                    Ok(Executed {
                        for_model: executed(json!({
                            "executed": true,
                            "rowsAffected": record.rows,
                            "undoable": record.undoable,
                            "changeId": change_id,
                        })),
                        outcome: ToolOutcome::Written {
                            change_id,
                            rows_affected: record.rows,
                            undoable: record.undoable,
                        },
                    })
                }
                Some(record) if record.status == Status::Unknown => {
                    let note =
                        "用户点了执行，但提交途中连接断开，没法确认这次修改有没有生效".to_string();
                    ai_event(
                        &self.safety,
                        context,
                        AiAction::Confirmed,
                        Some(sql_text),
                        Some(&note),
                        None,
                        false,
                        Some(&change_id),
                    )?;
                    Ok(Executed {
                        for_model: executed(json!({ "executed": "unknown", "note": note })),
                        outcome: ToolOutcome::Failed {
                            reason: note,
                            unknown: true,
                        },
                    })
                }
                _ => {
                    let reason = "没有找到这次提议对应的执行记录，按没有执行处理".to_string();
                    ai_event(
                        &self.safety,
                        context,
                        AiAction::Failed,
                        Some(sql_text),
                        Some(&reason),
                        None,
                        false,
                        None,
                    )?;
                    Ok(Executed {
                        for_model: executed(json!({ "executed": false, "reason": reason })),
                        outcome: ToolOutcome::Failed {
                            reason,
                            unknown: false,
                        },
                    })
                }
            };
        }
        // 走到这里：闸门没有记下这次执行。前端说执行了、用户拒绝了，或者一直没人决定
        match verdict {
            Verdict::Decided(ProposalDecision::Rejected { reason }) => {
                ai_event(
                    &self.safety,
                    context,
                    AiAction::Declined,
                    Some(sql_text),
                    Some("用户没有执行这份提议"),
                    None,
                    false,
                    None,
                )?;
                let reason = if reason.trim().is_empty() {
                    "用户拒绝了这个写操作".to_string()
                } else {
                    reason.trim().to_string()
                };
                Ok(Executed {
                    for_model: executed(json!({ "executed": false, "reason": reason })),
                    outcome: ToolOutcome::Declined { reason },
                })
            }
            Verdict::TimedOut => {
                ai_event(
                    &self.safety,
                    context,
                    AiAction::Expired,
                    Some(sql_text),
                    Some("有效期内没有得到用户的决定"),
                    None,
                    false,
                    None,
                )?;
                let reason = "这份提议在有效期内没有得到用户的决定，已经作废".to_string();
                Ok(Executed {
                    for_model: executed(json!({ "executed": false, "reason": reason })),
                    outcome: ToolOutcome::Declined { reason },
                })
            }
            // 前端说执行了，闸门却没有这份提议的执行记录：不算执行（拿别的记录来冒充也不行）
            Verdict::Decided(ProposalDecision::Confirmed { .. }) => {
                let reason = "没有找到这次提议对应的执行记录，按没有执行处理".to_string();
                ai_event(
                    &self.safety,
                    context,
                    AiAction::Failed,
                    Some(sql_text),
                    Some(&reason),
                    None,
                    false,
                    None,
                )?;
                Ok(Executed {
                    for_model: executed(json!({ "executed": false, "reason": reason })),
                    outcome: ToolOutcome::Failed {
                        reason,
                        unknown: false,
                    },
                })
            }
        }
    }
}

/// 模型这一轮要调什么：原生工具调用，或者代码块协议下带标记的代码块。
/// 同时交出它在这一轮说的话（代码块协议下是去掉标记代码块之后的正文）。
fn split_calls(output: &AssistantOutput, round: u32, native: bool) -> (Vec<Call>, String) {
    if native {
        let calls = output
            .tool_calls
            .iter()
            .enumerate()
            .map(|(index, call)| Call {
                // 有的渠道不给调用编号：补一个，回传结果时要对得上
                id: if call.id.is_empty() {
                    format!("call-{round}-{index}")
                } else {
                    call.id.clone()
                },
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            })
            .collect();
        return (calls, output.text.clone());
    }
    let (body, blocks) = fallback::extract(&output.text);
    let calls = blocks
        .iter()
        .enumerate()
        .map(|(index, block)| Call {
            id: format!("block-{round}-{index}"),
            name: block.tool.to_string(),
            arguments: fallback::arguments(block),
        })
        .collect();
    (calls, body)
}

#[cfg(test)]
mod tests {
    use super::super::ToolStatus;
    use super::*;

    #[test]
    fn stream_preview_batches_deltas_and_keeps_event_order() {
        let mut preview = Preview::default();
        for _ in 0..10_000 {
            preview.push(StreamEvent::TextDelta { text: "答".into() });
        }
        preview.push(StreamEvent::ReasoningDelta { text: "想".into() });
        preview.push(StreamEvent::ToolCallStart {
            index: 0,
            id: "1".into(),
            name: "list_tables".into(),
        });
        preview.push(StreamEvent::TextDelta { text: "完".into() });
        assert_eq!(preview.events.len(), 4);
        assert!(
            matches!(&preview.events[0], StreamEvent::TextDelta { text } if text == &"答".repeat(10_000))
        );
        assert!(matches!(
            &preview.events[1],
            StreamEvent::ReasoningDelta { .. }
        ));
        assert!(matches!(
            &preview.events[2],
            StreamEvent::ToolCallStart { .. }
        ));
        assert!(!preview.overflow);
        preview.push(StreamEvent::TextDelta {
            text: "x".repeat(2 << 20),
        });
        assert!(preview.overflow);
        assert_eq!(preview.events.len(), 4);
    }

    #[test]
    fn long_chats_preserve_the_question_and_whole_recent_batches() {
        let user = |s: &str| ChatMessage::User {
            content: s.to_owned(),
        };
        let assistant = || {
            ChatMessage::Assistant(AssistantContent {
                content: "分析".into(),
                tool_calls: vec![],
            })
        };
        let mut messages = vec![ChatMessage::System {
            content: "规则".into(),
        }];
        for _ in 0..600 {
            messages.extend([user("旧问题"), assistant()]);
        }
        let mut question = messages.len();
        messages.extend([
            user("当前问题"),
            assistant(),
            user("较早的结果"),
            assistant(),
            user("最新结果"),
        ]);
        let (turns, tools) = trim_context(&mut messages, &mut question, u64::MAX);
        assert!(turns > 0 && tools == 0 && messages.len() <= 1000);
        assert_eq!(messages[question], user("当前问题"));
        let (_, tools) = trim_context(&mut messages, &mut question, 45);
        assert_eq!(tools, 2);
        assert_eq!(question, 1);
        assert_eq!(
            messages[1..],
            [user("当前问题"), assistant(), user("最新结果")]
        );
    }

    // 旧版全量回放，用于逐条核对按预算读取的结果。
    fn replay(messages: &[StoredMessage]) -> Vec<ChatMessage> {
        let mut out = Vec::new();
        let mut history = messages.iter().peekable();
        while let Some(message) = history.next() {
            let StoredMessage::User { text, .. } = message else {
                continue;
            };
            let mut answer = None;
            let mut reads = 0;
            while let Some(item) = history.next_if(|m| !matches!(m, StoredMessage::User { .. })) {
                match item {
                    StoredMessage::Assistant {
                        kind: AnswerKind::Answer,
                        text,
                        ..
                    } => answer = Some(text),
                    StoredMessage::Tool {
                        name,
                        status: ToolStatus::Done,
                        ..
                    } if name == "run_readonly_sql" => reads += 1,
                    _ => {}
                }
            }
            out.push(ChatMessage::User {
                content: text.clone(),
            });
            out.push(ChatMessage::Assistant(AssistantContent {
                content: answer.cloned().unwrap_or_else(|| {
                    format!("（历史记录：这轮对话未完成，没有最终答复。已完成 {reads} 次只读查询，结果未保留。写入状态需另行核实。）")
                }),
                tool_calls: Vec::new(),
            }));
        }
        out
    }

    fn full_replay(history: &ChatHistory, id: &str, available: u64) -> (Vec<ChatMessage>, usize) {
        let earlier = history.messages(id).unwrap();
        let mut messages = vec![ChatMessage::System {
            content: "系统".into(),
        }];
        messages.extend(replay(&earlier));
        let mut question = messages.len();
        messages.push(ChatMessage::User {
            content: "继续".into(),
        });
        let (dropped, tools) = trim_context(&mut messages, &mut question, available);
        assert_eq!(tools, 0);
        (messages, dropped)
    }

    fn recent(
        history: &ChatHistory,
        id: &str,
        before: i64,
        available: u64,
    ) -> (Vec<ChatMessage>, usize) {
        initial_messages(history, id, before, "系统".into(), "继续", available).unwrap()
    }

    #[test]
    fn history_replays_as_strict_turns_of_question_and_final_answer() {
        let dir = tempfile::tempdir().unwrap();
        let history = ChatHistory::open(&dir.path().join("chat.db")).unwrap();
        let id = history.begin("a", "第一问").unwrap();
        let other = history.begin("b", "不应出现").unwrap();
        assert_eq!(
            recent(&history, &id, i64::MAX, 100),
            full_replay(&history, &id, 100)
        );
        for message in [
            NewMessage::User { text: "第一问" },
            NewMessage::Assistant {
                text: "让我查查",
                kind: AnswerKind::Note,
            },
            NewMessage::Assistant {
                text: "第一答",
                kind: AnswerKind::Answer,
            },
            NewMessage::User { text: "第二问" },
            NewMessage::Notice {
                text: "这一轮没能完成",
            },
            NewMessage::User { text: "第三问" },
            NewMessage::Assistant {
                text: "第三答",
                kind: AnswerKind::Answer,
            },
        ] {
            history.append(&id, &message).unwrap();
            history
                .append(
                    &other,
                    &NewMessage::User {
                        text: "不应出现"
                    },
                )
                .unwrap();
        }
        // 从恰好差一个 token 到完全放得下，问题和回答都不能拆开，也不能跳过较大的轮次。
        for available in 0..=200 {
            assert_eq!(
                recent(&history, &id, i64::MAX, available),
                full_replay(&history, &id, available),
                "预算 {available}"
            );
        }
        let expected = full_replay(&history, &id, 200);
        assert_eq!(expected.0.len(), 8);
        let current = history
            .append(&id, &NewMessage::User { text: "继续" })
            .unwrap();
        history
            .append(
                &id,
                &NewMessage::Notice {
                    text: "当前轮次"
                },
            )
            .unwrap();
        assert_eq!(recent(&history, &id, current.id(), 200), expected);
    }

    #[test]
    fn replayed_history_carries_no_tool_results() {
        let dir = tempfile::tempdir().unwrap();
        let history = ChatHistory::open(&dir.path().join("chat.db")).unwrap();
        let id = history.begin("a", "看看").unwrap();
        history
            .append(&id, &NewMessage::User { text: "看看" })
            .unwrap();
        for status in [ToolStatus::Done, ToolStatus::Failed, ToolStatus::Refused] {
            history
                .append(
                    &id,
                    &NewMessage::Tool {
                        name: tools::READONLY_SQL,
                        arguments: Some(&ToolArguments::RunReadonlySql {
                            sql: "SELECT note FROM t".into(),
                        }),
                        status,
                        summary: "不应回放的摘要",
                    },
                )
                .unwrap();
        }
        let payload = || serde_json::to_string(&recent(&history, &id, i64::MAX, 200).0).unwrap();
        let partial = payload();
        assert!(partial.contains("看看") && partial.contains("已完成 1 次只读查询"));
        history
            .append(
                &id,
                &NewMessage::Assistant {
                    text: "查到了",
                    kind: AnswerKind::Answer,
                },
            )
            .unwrap();
        let final_text = payload();
        assert!(final_text.contains("查到了") && !final_text.contains("未完成"));
        for text in [partial, final_text] {
            assert!(
                !text.contains("不应回放")
                    && !text.contains("SELECT note")
                    && !text.contains(tools::READONLY_SQL)
            );
        }
    }

    #[test]
    fn replay_stops_at_the_protocol_limit_and_counts_older_turns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.db");
        let history = ChatHistory::open(&path).unwrap();
        let id = history.begin("a", "旧问题").unwrap();
        for i in 0..600 {
            history
                .append(
                    &id,
                    &NewMessage::User {
                        text: &format!("问题{i}"),
                    },
                )
                .unwrap();
        }
        // 模拟升级前的历史库，重新打开后必须保留全部历史。
        drop(history);
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("DROP INDEX messages_by_turn")
            .unwrap();
        let history = ChatHistory::open(&path).unwrap();
        let actual = recent(&history, &id, i64::MAX, u64::MAX);
        assert_eq!(actual.0.len(), MAX_MESSAGES);
        assert_eq!(actual.1, 600 - (MAX_MESSAGES - 2) / 2);
        assert_eq!(actual, full_replay(&history, &id, u64::MAX));
        assert_eq!(history.messages(&id).unwrap().len(), 600);
    }

    #[test]
    #[ignore = "本机对比长对话的全量回放和按预算读取"]
    fn benchmark_chat_history_replay() {
        use std::time::Instant;
        let dir = tempfile::tempdir().unwrap();
        let history = ChatHistory::open(&dir.path().join("chat.db")).unwrap();
        let id = history.begin("test", "追问").unwrap();
        let body = "a".repeat(4096);
        for i in 0..3000 {
            let question = format!("第{i}轮");
            for message in [
                NewMessage::User { text: &question },
                NewMessage::Assistant {
                    text: "先查询",
                    kind: AnswerKind::Note,
                },
                NewMessage::Tool {
                    name: tools::READONLY_SQL,
                    arguments: Some(&ToolArguments::RunReadonlySql {
                        sql: "SELECT 1".into(),
                    }),
                    status: ToolStatus::Done,
                    summary: "返回 1 行",
                },
                NewMessage::Assistant {
                    text: &body,
                    kind: AnswerKind::Answer,
                },
            ] {
                history.append(&id, &message).unwrap();
            }
        }
        let mut full = Vec::new();
        let mut bounded = Vec::new();
        for run in 0..=5 {
            let start = Instant::now();
            let expected = full_replay(&history, &id, 32768);
            let old = start.elapsed();
            let start = Instant::now();
            let actual = recent(&history, &id, i64::MAX, 32768);
            let new = start.elapsed();
            assert_eq!(actual, expected);
            println!(
                "run={run} full={old:?} bounded={new:?} dropped={}",
                actual.1
            );
            if run > 0 {
                full.push(old);
                bounded.push(new);
            }
        }
        full.sort();
        bounded.sort();
        println!("median: full={:?} bounded={:?}", full[2], bounded[2]);
    }

    #[test]
    fn a_change_record_matches_only_the_same_proposal() {
        let proposal = Proposal {
            id: "p1".to_string(),
            connection_id: "c1".to_string(),
            source: Source::Ai,
            level: crate::sql::Level::L1,
            database_name: "db".to_string(),
            statements: vec!["UPDATE t SET a = 1 WHERE id = 2".to_string()],
            reasons: Vec::new(),
            tables: Vec::new(),
            target: None,
            estimated_rows: 1,
            protections: Vec::new(),
            confirmation: crate::safety::service::Confirmation::None,
            confirmation_phrase: None,
            undoable: true,
            blacklisted: Vec::new(),
            expires_at: 0,
        };
        let record = |source: Source, connection_id: &str, sql: &str| ChangeRecord {
            id: "x".to_string(),
            connection_id: connection_id.to_string(),
            connection_name: String::new(),
            source,
            status: Status::Committed,
            level: crate::sql::Level::L1,
            kind: "update".to_string(),
            table_name: None,
            statements: vec![crate::safety::audit::ExecutedStatement {
                sql: sql.to_string(),
                affected: 1,
            }],
            reasons: Vec::new(),
            rows: 1,
            snapshot_ids: Vec::new(),
            undoable: true,
            undo_of: None,
            created_at: 10,
            finished_at: None,
            error: None,
            undone_by: None,
        };
        assert!(matches_change(
            &record(Source::Ai, "c1", "UPDATE t SET a = 1 WHERE id = 2"),
            &proposal,
            "c1"
        ));
        assert!(
            !matches_change(
                &record(Source::Editor, "c1", "UPDATE t SET a = 1 WHERE id = 2"),
                &proposal,
                "c1"
            ),
            "来源不同"
        );
        assert!(
            !matches_change(
                &record(Source::Ai, "c2", "UPDATE t SET a = 1 WHERE id = 2"),
                &proposal,
                "c1"
            ),
            "连接不同"
        );
        assert!(
            !matches_change(&record(Source::Ai, "c1", "DROP TABLE t"), &proposal, "c1"),
            "语句不同"
        );
        assert!(!matches_change(
            &record(Source::Ai, "c1", "UPDATE t SET a = 1 WHERE id = 2"),
            &proposal,
            "c9"
        ));
    }

    /// 模型报上来的调用：没给编号的补一个；代码块协议下的块翻译成同名的调用。
    #[test]
    fn calls_are_split_from_the_reply_in_both_modes() {
        let call = |id: &str, name: &str, arguments: &str| ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: arguments.to_string(),
        };
        let reply_of = |text: &str, tool_calls: Vec<ToolCall>| {
            let mut output = AssistantOutput::default();
            output.text = text.to_string();
            output.tool_calls = tool_calls;
            output
        };
        let output = reply_of(
            "让我查一下",
            vec![
                call("", "list_tables", "{}"),
                call("call_9", "run_readonly_sql", "{\"sql\":\"SELECT 1\"}"),
            ],
        );
        let (calls, reply) = split_calls(&output, 3, true);
        assert_eq!(
            calls
                .iter()
                .map(|call| call.id.as_str())
                .collect::<Vec<_>>(),
            ["call-3-0", "call_9"]
        );
        assert_eq!(calls[1].name, "run_readonly_sql");
        assert_eq!(reply, "让我查一下");

        let output = reply_of(
            "先查：\n```sql:readonly\nSELECT 2\n```\n再改：\n```sql:write\nDELETE FROM t\n```\n完",
            Vec::new(),
        );
        let (calls, reply) = split_calls(&output, 2, false);
        assert_eq!(calls.len(), 2);
        assert_eq!(
            (calls[0].id.as_str(), calls[0].name.as_str()),
            ("block-2-0", "run_readonly_sql")
        );
        assert_eq!(
            (calls[1].id.as_str(), calls[1].name.as_str()),
            ("block-2-1", "propose_sql_change")
        );
        assert_eq!(reply, "先查：\n再改：\n完", "块前后的换行保持原样");
        // 两种模式下解析出来的参数是同一种东西
        assert_eq!(
            tools::parse(&calls[0].name, &calls[0].arguments)
                .unwrap()
                .arguments,
            ToolArguments::RunReadonlySql {
                sql: "SELECT 2".to_string()
            }
        );
        // 没有调用时只有正文
        let output = reply_of("说完了", Vec::new());
        assert_eq!(
            split_calls(&output, 1, true),
            (Vec::new(), "说完了".to_string())
        );
        assert_eq!(
            split_calls(&output, 1, false),
            (Vec::new(), "说完了".to_string())
        );
    }
}
