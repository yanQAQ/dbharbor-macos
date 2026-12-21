//! 对话循环：一轮里"请求模型 → 执行工具 → 把结果回给模型"，转到模型说完为止。
//!
//! 写操作在这里只有一种形态：向闸门**要一份提议**，然后等用户在确认卡片上决定。这个文件里没有
//! 一行代码能执行写语句——它从不调用 `SafetyService::confirm` / `run`。执行只发生在用户点卡片上的
//! "执行"、前端调用 `safety_confirm` 的时候。之后前端把闸门给的变更编号传回来，这里到审计库里核对
//! 它确实发生过、确实是这份提议的那条语句，再把结果告诉模型；核对不上就按"没有执行"回。
//!
//! 工具循环持续到模型回答或用户中止。每次请求仍检查上下文和用户设置的预算。

use std::{
    collections::{HashMap, HashSet},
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
    ToolStatus, TurnInput, TurnOutcome,
};
use crate::{
    ai::{
        budget,
        config::ProviderConfig,
        protocol::{
            AssistantContent, AssistantOutput, ChatMessage, ChatRequest, StreamEvent, ToolCall,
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
    /// 用户中止了这一轮。
    Cancelled,
}

/// 收事件的地方。前端那边没人收了（窗口关了）也不影响这一轮跑完。
pub type EventSink<'a> = &'a mut (dyn FnMut(ChatEvent) + Send);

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

/// 等用户决定的一份提议。`tx` 在 `decide` / `cancel` 里被取走。
struct Gate {
    tx: Option<oneshot::Sender<ProposalDecision>>,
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

/// 仅回放当前会话已存的问答。没有最终答复的旧轮次也保留原问题，用中性标记补齐协议要求的角色交替。
/// 不重发工具参数、行数据、过程说明或错误详情，也不把未完成的操作当作已经成功。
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

/// 问答历史总是成对出现，工具批次由一条助手消息及其所有结果组成（兼容模式下结果是 User）。
/// 优先保留本轮原始问题和最新完整批次，避免长会话在历史裁剪之前撞上协议的消息数限制。
fn trim_context(
    messages: &mut Vec<ChatMessage>,
    question: &mut usize,
    available: u64,
) -> (usize, usize) {
    use crate::ai::protocol::{MAX_MESSAGES, MAX_REQUEST_BYTES};
    // 每个估算 token 至多占 4 字节。单个批次仍过大时，交给渠道层按常规报告错误。
    let capacity = available.min((MAX_REQUEST_BYTES / 4) as u64);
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
    /// 正在跑的对话：同一次对话不能同时跑两轮。
    running: Mutex<HashSet<String>>,
    /// 正在等用户决定的提议，按这一轮的编号登记。
    gates: Mutex<HashMap<String, Gate>>,
    /// 被要求中止的轮次。
    cancelled: Mutex<HashSet<String>>,
    /// 正在跑的轮次和叫醒它的信号：这一轮在等渠道回应时，中止要能立刻打断这次等待。
    stops: Mutex<HashMap<String, Arc<Notify>>>,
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
            running: Mutex::new(HashSet::new()),
            gates: Mutex::new(HashMap::new()),
            cancelled: Mutex::new(HashSet::new()),
            stops: Mutex::new(HashMap::new()),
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

        // 同一次对话同一时间只跑一轮
        if !locked(&self.running).insert(conversation_id.clone()) {
            return Err(invalid("这次对话正在回答中：请等它说完，或者先中止"));
        }
        let turn = Turn {
            id: uuid::Uuid::new_v4().to_string(),
            context: TurnContext {
                conversation_id: conversation_id.clone(),
                connection_id: input.connection_id.clone(),
            },
            native: provider.settings.tools,
        };
        locked(&self.stops).insert(turn.id.clone(), Arc::new(Notify::new()));
        let outcome = self
            .run_turn(&turn, input, &provider, session, history, sink)
            .await;
        locked(&self.running).remove(&conversation_id);
        locked(&self.stops).remove(&turn.id);
        locked(&self.cancelled).remove(&turn.id);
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
        let earlier = history.messages(&conversation_id)?;
        let user_message = history.append(&conversation_id, &NewMessage::User { text })?;
        sink(ChatEvent::Started {
            turn_id: turn.id.clone(),
            conversation_id: conversation_id.clone(),
            user_message_id: user_message.id(),
        });
        let result = self
            .loop_turn(
                turn, input, text, provider, &session, &history, &earlier, sink,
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
        locked(&self.cancelled).contains(turn_id)
    }

    /// 这一轮的"停下"信号；这一轮不在跑时返回 `None`。
    fn stop_signal(&self, turn_id: &str) -> Option<Arc<Notify>> {
        locked(&self.stops).get(turn_id).cloned()
    }

    /// 这一次请求渠道、边收边把事件交给 `relay`。
    ///
    /// 请求放在一个独立的任务里跑：这一轮被中止时这里**立刻**返回 `None`，循环不再等它、也不再转交
    /// 它后面的事件；请求本身照常在后台跑完——账本按渠道实报的用量结账，不会把最坏情况一直留在账上。
    async fn ask_model(
        &self,
        turn_id: &str,
        provider: &ProviderConfig,
        request: &ChatRequest,
        relay: crate::ai::protocol::EventSink<'_>,
    ) -> Option<Result<ChatOutcome, AppError>> {
        let stop = self.stop_signal(turn_id)?;
        // 请求发出去之前就已经被中止：根本不发，不花一个 token
        if self.is_cancelled(turn_id) {
            return None;
        }
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel::<StreamEvent>();
        let providers = Arc::clone(&self.providers);
        let provider_id = provider.id.clone();
        let request = request.clone();
        let call = tokio::spawn(async move {
            let mut forward = |event| {
                // 没人收了（这一轮已经被中止）就丢掉：请求照常跑完，只是为了把账结清
                let _ = events.send(event);
            };
            providers.chat(&provider_id, &request, &mut forward).await
        });
        loop {
            tokio::select! {
                event = received.recv() => match event {
                    // 中止之后不再转交：界面上这一轮已经停了，半截的回答不落盘
                    Some(event) => {
                        if !self.is_cancelled(turn_id) {
                            relay(event);
                        }
                    }
                    None => {
                        if self.is_cancelled(turn_id) {
                            return None;
                        }
                        return Some(match call.await {
                            Ok(outcome) => outcome,
                            // 任务被运行时取消或者 panic 了：当这一次请求失败处理
                            Err(_) => Err(AppError::internal("请求渠道的任务意外结束，请重试")),
                        });
                    }
                },
                () = stop.notified() => {
                    if self.is_cancelled(turn_id) {
                        return None;
                    }
                }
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
        earlier: &[StoredMessage],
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
        let since = earlier.last().map(StoredMessage::id).unwrap_or(0);
        let mut messages: Vec<ChatMessage> = Vec::with_capacity(earlier.len() + 3);
        messages.push(ChatMessage::System { content: system });
        messages.extend(replay(earlier));
        let mut question = messages.len();
        messages.push(ChatMessage::User {
            content: text.to_string(),
        });
        let definitions = tools::definitions();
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
        let available = if turn.native {
            capacity.saturating_sub(budget::estimate_tools(&definitions))
        } else {
            capacity
        };
        let mut dropped_turns = 0;
        let mut dropped_tools = 0;
        let mut round = 0u32;
        loop {
            round = round.saturating_add(1);
            if self.is_cancelled(&turn.id) {
                stop = TurnStop::Cancelled;
                break;
            }
            sink(ChatEvent::Round { round });
            let (turns, tools) = trim_context(&mut messages, &mut question, available);
            dropped_turns += turns;
            if tools > 0 && dropped_tools == 0 {
                warnings.push(
                    "本轮上下文较长，已省略较早的工具调用与结果，保留了原问题和最近的查询。".into(),
                );
            }
            dropped_tools += tools;
            let request = ChatRequest {
                messages: messages.clone(),
                tools: if turn.native {
                    definitions.clone()
                } else {
                    Vec::new()
                },
            };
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
                .ask_model(&turn.id, provider, &request, &mut relay)
                .await
            else {
                stop = TurnStop::Cancelled;
                break;
            };
            let outcome = answered?;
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
            if turn.native {
                messages.push(ChatMessage::Assistant(AssistantContent {
                    content: outcome.output.text.clone(),
                    tool_calls: calls
                        .iter()
                        .map(|call| ToolCall {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            arguments: call.arguments.clone(),
                        })
                        .collect(),
                }));
            } else {
                // 回放给模型的是去掉标记代码块之后的正文，结果另起一条消息
                messages.push(ChatMessage::Assistant(AssistantContent {
                    content: reply.clone(),
                    tool_calls: Vec::new(),
                }));
            }
            let mut results: Vec<(String, String)> = Vec::new();
            for call in &calls {
                if self.is_cancelled(&turn.id) {
                    break;
                }
                let executed = self.execute_call(turn, call, history, &mut *sink).await?;
                if turn.native {
                    messages.push(ChatMessage::Tool {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        content: executed.for_model.clone(),
                    });
                } else {
                    results.push((call.name.clone(), executed.for_model.clone()));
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
                    text: "用户中止了这一轮",
                },
            )?;
        }
        let messages: Vec<StoredMessage> = history
            .messages(&conversation_id)?
            .into_iter()
            .filter(|message| message.id() > since)
            .collect();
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
    ) -> Result<Executed, AppError> {
        let call_id = clip(&call.id, 200);
        let (name, arguments, executed) = match tools::parse(&call.name, &call.arguments) {
            Err(reason) => {
                // 工具名不认识、参数不合法：不执行，把原因回给模型
                sink(ChatEvent::ToolInvalid {
                    call_id,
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
                        self.propose(turn, &call_id.clone(), sql, &mut *sink)
                            .await?
                    }
                    _ => self.tools.execute(&turn.context, &parsed).await,
                };
                sink(ChatEvent::ToolFinished {
                    call_id,
                    outcome: executed.outcome.clone(),
                });
                (
                    parsed.name.to_string(),
                    Some(parsed.arguments.clone()),
                    executed,
                )
            }
        };
        history.append(
            &turn.context.conversation_id,
            &NewMessage::Tool {
                name: &name,
                arguments: arguments.as_ref(),
                status: executed.outcome.status(),
                summary: &executed.outcome.summary(),
            },
        )?;
        Ok(executed)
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
        sink(ChatEvent::AwaitingProposal {
            call_id: call_id.to_string(),
            proposal: Box::new(proposal.clone()),
        });
        let verdict = self.wait_for_decision(&turn.id, &proposal).await;
        sink(ChatEvent::ProposalResolved {
            call_id: call_id.to_string(),
        });
        self.settle(turn, sql_text, &proposal, verdict)
    }

    /// 等用户决定，最多等到提议过期。
    async fn wait_for_decision(&self, turn_id: &str, proposal: &Proposal) -> Verdict {
        let (tx, rx) = oneshot::channel();
        locked(&self.gates).insert(turn_id.to_string(), Gate { tx: Some(tx) });
        // 不超过闸门给这份提议的有效期：过期之后它本来就作废了
        let left = Duration::from_millis(proposal.expires_at.saturating_sub(now_millis()));
        let verdict = tokio::select! {
            decided = rx => match decided {
                Ok(decision) => Verdict::Decided(decision),
                // 发送端没了（这一轮被整个撤掉）：当作没有人决定
                Err(_) => Verdict::TimedOut,
            },
            _ = tokio::time::sleep(self.proposal_wait.min(left)) => Verdict::TimedOut,
        };
        locked(&self.gates).remove(turn_id);
        verdict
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
        let sent = {
            let mut gates = locked(&self.gates);
            match gates.get_mut(turn_id) {
                Some(gate) => gate.tx.take().is_some_and(|tx| tx.send(decision).is_ok()),
                None => false,
            }
        };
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
        let Some(stop) = self.stop_signal(turn_id) else {
            return;
        };
        locked(&self.cancelled).insert(turn_id.to_string());
        stop.notify_one();
        if let Some(gate) = locked(&self.gates).remove(turn_id) {
            if let Some(tx) = gate.tx {
                let _ = tx.send(ProposalDecision::Rejected {
                    reason: "用户中止了这一轮，这个写操作没有执行".to_string(),
                });
            }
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
    use super::*;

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

    #[test]
    fn history_replays_as_strict_turns_of_question_and_final_answer() {
        let messages = vec![
            StoredMessage::User {
                id: 1,
                text: "第一问".to_string(),
                created_at: 1,
            },
            StoredMessage::Assistant {
                id: 2,
                text: "让我查查".to_string(),
                kind: AnswerKind::Note,
                created_at: 2,
            },
            StoredMessage::Tool {
                id: 3,
                name: "run_readonly_sql".to_string(),
                arguments: None,
                status: ToolStatus::Done,
                summary: "返回 3 行".to_string(),
                created_at: 3,
            },
            StoredMessage::Assistant {
                id: 4,
                text: "第一答".to_string(),
                kind: AnswerKind::Answer,
                created_at: 4,
            },
            // 第二问因错误中断，仍能继续追问
            StoredMessage::User {
                id: 5,
                text: "第二问".to_string(),
                created_at: 5,
            },
            StoredMessage::Notice {
                id: 6,
                text: "这一轮没能完成".to_string(),
                created_at: 6,
            },
            StoredMessage::User {
                id: 7,
                text: "第三问".to_string(),
                created_at: 7,
            },
            StoredMessage::Assistant {
                id: 8,
                text: "第三答".to_string(),
                kind: AnswerKind::Answer,
                created_at: 8,
            },
        ];
        let replayed = replay(&messages);
        assert_eq!(
            replayed,
            vec![
                ChatMessage::User {
                    content: "第一问".to_string()
                },
                ChatMessage::Assistant(AssistantContent {
                    content: "第一答".to_string(),
                    tool_calls: Vec::new()
                }),
                ChatMessage::User { content: "第二问".to_string() },
                ChatMessage::Assistant(AssistantContent {
                    content: "（历史记录：这轮对话未完成，没有最终答复。已完成 0 次只读查询，结果未保留。写入状态需另行核实。）".to_string(),
                    tool_calls: Vec::new(),
                }),
                ChatMessage::User {
                    content: "第三问".to_string()
                },
                ChatMessage::Assistant(AssistantContent {
                    content: "第三答".to_string(),
                    tool_calls: Vec::new()
                }),
            ],
            "中断时保留原问题，省略过程和错误详情"
        );
        assert!(replay(&[]).is_empty());
    }

    /// 回放的历史里不会出现行数据：工具消息根本不回放。
    #[test]
    fn replayed_history_carries_no_tool_results() {
        let secret = "行里的秘密值-9f3a";
        let messages = vec![
            StoredMessage::User {
                id: 1,
                text: "看看".to_string(),
                created_at: 1,
            },
            StoredMessage::Tool {
                id: 2,
                name: "run_readonly_sql".to_string(),
                arguments: Some(ToolArguments::RunReadonlySql {
                    sql: "SELECT note FROM t".to_string(),
                }),
                status: ToolStatus::Done,
                summary: format!("返回 1 行、1 列：{secret}"),
                created_at: 2,
            },
            StoredMessage::Assistant {
                id: 3,
                text: "查到了".to_string(),
                kind: AnswerKind::Answer,
                created_at: 3,
            },
        ];
        let partial = serde_json::to_string(&replay(&messages[..2])).unwrap();
        assert!(partial.contains("看看") && partial.contains("已完成 1 次只读查询"));
        assert!(!partial.contains(secret) && !partial.contains("SELECT note"));
        let text = serde_json::to_string(&replay(&messages)).unwrap();
        assert!(!text.contains(secret), "{text}");
        assert!(!text.contains("run_readonly_sql"), "{text}");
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
