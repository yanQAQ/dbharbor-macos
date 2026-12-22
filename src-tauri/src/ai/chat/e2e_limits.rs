//! 端到端（续）：多轮工具调用、写提议的各种结局、代码块协议降级、Schema 上下文、行数与单元格的上限、
//! 出错、审计库不可用、一次对话只跑一轮。环境见 [`super::support`]。

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::json;

use super::context::MAX_CONTEXT_TABLES;
use super::{
    support::{
        call, calls, outline, says, sql_call, texts, tools, whole, Code, Lab, Source, SENTINEL,
    },
    ChatEvent, ProposalDecision, ToolOutcome, ToolStatus, TurnStop,
};
use crate::{
    ai::protocol::testing::Scripted,
    safety::{audit::AiAction, service::SqlOutcome},
    vault::ThresholdsOverride,
};

// ---------------------------------------------------------------------------
// 工具调用与结果大小
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tools_remain_available_until_the_model_answers() {
    let lab = Lab::start(
        (0..12)
            .map(|_| calls(&[sql_call("run_readonly_sql", "SELECT 1")]))
            .chain(std::iter::once(says("查完了")))
            .collect(),
        true,
    )
    .await;
    let outcome = lab
        .send(&lab.input("连续查询", None))
        .task
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.stop, TurnStop::Answered);
    assert_eq!(lab.actions(), vec![AiAction::Read; 12]);
    let bodies = lab.bodies();
    assert_eq!(bodies.len(), 13);
    assert!(bodies.iter().all(|r| r.get("tools").is_some()));
    let sent = bodies.last().unwrap()["messages"].as_array().unwrap();
    assert_eq!(sent.len(), 2 + 12 * 2);
    for pair in sent[2..].chunks_exact(2) {
        assert_eq!(pair[0]["role"], "assistant");
        assert_eq!(pair[1]["role"], "tool");
        assert_eq!(pair[1]["tool_call_id"], pair[0]["tool_calls"][0]["id"]);
    }
}

#[tokio::test]
async fn a_large_batch_returns_every_tool_result() {
    let batch: Vec<_> = (0..10)
        .map(|_| sql_call("run_readonly_sql", "SELECT 1"))
        .collect();
    let lab = Lab::start(vec![calls(&batch), says("完成")], true).await;
    let outcome = lab
        .send(&lab.input("查", None))
        .task
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.stop, TurnStop::Answered);
    assert_eq!(lab.actions(), vec![AiAction::Read; 10]);
    assert_eq!(lab.bodies()[1]["messages"].as_array().unwrap().len(), 13);
}

#[tokio::test]
async fn invalid_calls_stay_refused_across_many_rounds() {
    let lab = Lab::start(
        (0..11)
            .map(|_| calls(&[call("exec_sql", json!({}))]))
            .chain(std::iter::once(says("未执行")))
            .collect(),
        true,
    )
    .await;
    let run = lab.send(&lab.input("执行", None));
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(outcome.stop, TurnStop::Answered);
    assert!(lab.ai_events().is_empty());
    assert_eq!(lab.bodies().len(), 12);
    assert_eq!(
        lab.events(&run.seen)
            .iter()
            .filter(|e| matches!(e, ChatEvent::ToolInvalid { .. }))
            .count(),
        11
    );
    assert!(tools(&lab.messages(&outcome))
        .iter()
        .all(|(_, status, _)| *status == ToolStatus::Refused));
}

/// 行数上限 200；连接的「查询行数上限」更小时取小的。过长的单元格截断并标明；落盘的内容里没有行数据。
#[tokio::test]
async fn rows_and_cells_are_capped() {
    let lab = Lab::start(
        vec![
            calls(&[sql_call("run_readonly_sql", "SELECT id FROM items")]),
            calls(&[sql_call(
                "run_readonly_sql",
                "SELECT note FROM items WHERE id = 3",
            )]),
            says("好"),
            calls(&[sql_call("run_readonly_sql", "SELECT id FROM items")]),
            says("好"),
        ],
        true,
    )
    .await;
    // 往表里放 260 多行（直接写文件），再放一个很长的单元格
    let long: String = (0..5_000).map(|_| "长").collect();
    rusqlite::Connection::open(&lab.db)
        .unwrap()
        .execute_batch(&format!(
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 300) \
             INSERT INTO items (id, name, score, note) SELECT 1000 + x, 'x' || x, 0, '' FROM n; \
             UPDATE items SET note = '{long}' WHERE id = 3;"
        ))
        .unwrap();
    assert!(lab.items().len() > 260, "表里有 {} 行", lab.items().len());

    let rows_events = |seen: &super::support::Seen| -> Vec<(super::RawRows, bool)> {
        lab.events(seen)
            .into_iter()
            .filter_map(|event| match event {
                ChatEvent::ToolFinished {
                    outcome: ToolOutcome::Rows { rows, clipped, .. },
                    ..
                } => Some((rows, clipped)),
                _ => None,
            })
            .collect()
    };

    let run = lab.send(&lab.input("都查出来", None));
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(outcome.stop, TurnStop::Answered);
    let found = rows_events(&run.seen);
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].0.rows.len(), 200, "硬上限 200 行");
    assert!(found[0].0.truncated, "标明还有更多行");
    assert!(!found[0].1);
    assert_eq!(lab.ai_events()[0].rows, Some(200));
    assert!(lab.ai_events()[0].truncated);
    // 很长的单元格：交给界面时截到 2000 字符并标明
    let cell = found[1].0.rows[0][0].value.as_deref().unwrap();
    assert!(found[1].1, "标明截断过");
    assert!(
        cell.contains("已截断") && cell.chars().count() < 2_100,
        "{} 个字符",
        cell.chars().count()
    );
    // 给模型的更短（500 字符）；数据库里的原值没有被动过
    let model_text = texts(&lab.bodies()[2]);
    assert!(model_text.contains("已截断"), "{model_text}");
    assert!(
        !model_text.contains(&"长".repeat(600)),
        "交给模型的单元格截到 500 字符"
    );
    assert_eq!(
        lab.rows("SELECT length(note) FROM items WHERE id = 3")[0][0],
        "5000"
    );
    // 落盘的内容里没有行数据：没有查出来的值，也没有那一长串
    let stored = lab.stored_text();
    assert!(
        !stored.contains("已截断，共 5000") && !stored.contains(&"长".repeat(60)),
        "{stored}"
    );
    assert!(
        stored.contains("SELECT note FROM items WHERE id = 3"),
        "{stored}"
    );

    // 连接级上限更小：取小的。再查一次，带回 50 行
    lab.settings
        .save_override(
            &lab.connection_id,
            ThresholdsOverride {
                query_row_limit: Some(50),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(lab.chat.row_limit(&lab.connection_id).unwrap(), 50);
    let run = lab.send(&lab.input("再查一次", Some(&outcome.conversation_id)));
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(outcome.stop, TurnStop::Answered);
    let found = rows_events(&run.seen);
    assert_eq!((found[0].0.rows.len(), found[0].0.truncated), (50, true));
    assert_eq!(lab.ai_events().last().unwrap().rows, Some(50));
}

// ---------------------------------------------------------------------------
// 写提议的各种结局
// ---------------------------------------------------------------------------

/// 一直没人决定：提议过期作废，之后拿旧编号去确认什么都不会执行。
#[tokio::test]
async fn a_proposal_nobody_answers_expires_and_is_discarded() {
    let lab = Lab::start(
        vec![
            calls(&[sql_call(
                "propose_sql_change",
                "UPDATE items SET score = 1 WHERE id = 1",
            )]),
            says("没等到你的决定。"),
        ],
        true,
    )
    .await;
    let before = lab.items();
    let run = lab.send(&lab.input("改一下", None));
    let proposal = lab.awaiting_proposal(&run.seen).await;
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(outcome.stop, TurnStop::Answered);
    assert_eq!(lab.items(), before);
    let last = texts(lab.bodies().last().unwrap());
    assert!(
        last.contains("作废") && last.contains("\"executed\":false"),
        "{last}"
    );
    assert_eq!(
        tools(&lab.messages(&outcome))[0].1,
        ToolStatus::Declined,
        "按没有执行回给模型"
    );
    assert_eq!(lab.actions(), [AiAction::Proposed, AiAction::Expired]);
    let err = lab
        .safety
        .confirm(&proposal.id, &lab.correct_phrase(&proposal))
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::ProposalExpired, "过期的提议已经作废");
    assert_eq!(lab.items(), before);
    // 这一份提议已经不在等待了：再对它做决定会被拒绝
    assert!(lab
        .chat
        .decide(
            &outcome.turn_id,
            ProposalDecision::Rejected {
                reason: String::new()
            }
        )
        .is_err());
}

/// 在收到卡片的同一刻模拟 WebView 退出。不依赖 UI 还能发出任何 IPC。
#[tokio::test]
async fn webview_exit_at_proposal_cancels_and_allows_safe_recovery() {
    let lab = Lab::start(
        vec![
            calls(&[sql_call(
                "propose_sql_change",
                "UPDATE items SET score = 1 WHERE id = 1",
            )]),
            says("恢复后继续"),
        ],
        true,
    )
    .await;
    let before = lab.items();
    let chat = Arc::clone(&lab.chat);
    let run = lab.send_with(&lab.input("改一下", None), move |event| {
        if matches!(event, ChatEvent::AwaitingProposal { .. }) {
            chat.interrupt_for_reload();
        }
    });
    let outcome = tokio::time::timeout(Duration::from_secs(3), run.task)
        .await
        .expect("不能等到提议超时")
        .unwrap()
        .unwrap();
    let proposal = lab.awaiting_proposal(&run.seen).await;
    assert_eq!(outcome.stop, TurnStop::Cancelled);
    assert!(!lab.chat.is_busy());
    assert_eq!(lab.bodies().len(), 1);
    assert_eq!(lab.items(), before);
    assert_eq!(lab.actions(), [AiAction::Proposed, AiAction::Declined]);
    assert_eq!(
        lab.safety
            .confirm(&proposal.id, &lab.correct_phrase(&proposal))
            .await
            .unwrap_err()
            .code,
        Code::ProposalExpired
    );
    let recovery = lab.chat.take_interrupted().unwrap();
    assert_eq!(recovery.connection_id, lab.connection_id);
    assert_eq!(recovery.conversation_id, outcome.conversation_id);
    assert!(lab.chat.take_interrupted().is_none());
    assert!(outline(&outcome.messages)
        .last()
        .unwrap()
        .contains("窗口已重新加载"));
    let next = lab
        .send(&lab.input("继续", Some(&recovery.conversation_id)))
        .task
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.stop, TurnStop::Answered);
    assert_eq!(next.messages.len(), 2);
}

/// 用户中止：等着确认的提议按用户中止处理并作废；这一轮停下，不再请求模型。之后这次对话还能接着聊。
#[tokio::test]
async fn cancelling_the_turn_discards_the_waiting_proposal() {
    let lab = Lab::start(
        vec![
            calls(&[sql_call(
                "propose_sql_change",
                "UPDATE items SET score = 1 WHERE id = 1",
            )]),
            says("接着聊。"),
        ],
        true,
    )
    .await;
    let before = lab.items();
    let run = lab.send(&lab.input("改一下", None));
    let turn_id = lab.turn_id(&run.seen).await;
    let proposal = lab.awaiting_proposal(&run.seen).await;
    lab.chat.cancel(&turn_id);
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(outcome.stop, TurnStop::Cancelled);
    assert_eq!(lab.items(), before);
    assert_eq!(lab.bodies().len(), 1, "中止之后不再请求模型");
    assert!(
        lab.events(&run.seen)
            .iter()
            .any(|event| matches!(event, ChatEvent::ProposalResolved { .. })),
        "卡片收起"
    );
    assert_eq!(tools(&lab.messages(&outcome))[0].1, ToolStatus::Declined);
    assert_eq!(lab.actions(), [AiAction::Proposed, AiAction::Declined]);
    let err = lab
        .safety
        .confirm(&proposal.id, &lab.correct_phrase(&proposal))
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::ProposalExpired, "中止时提议被作废");
    // 中止之后这次对话可以接着聊
    let run = lab.send(&lab.input("再想想", Some(&outcome.conversation_id)));
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(outcome.stop, TurnStop::Answered);
    assert_eq!(lab.bodies().len(), 2);
}

/// 模型还在回答时用户中止：回答到了（带着两个工具调用），但这一轮在下一步之前停下，一个工具都不执行。
#[tokio::test]
async fn cancelling_while_the_model_answers_runs_no_tools() {
    let lab = Lab::start(
        vec![
            calls(&[
                sql_call("run_readonly_sql", "SELECT 1"),
                sql_call("propose_sql_change", "DELETE FROM items"),
            ]),
            says("不该被请求到"),
        ],
        true,
    )
    .await;
    let before = lab.items();
    // 模型的回答开始到达（刚报出第一个工具调用）的那一刻，用户点了中止
    let chat = Arc::clone(&lab.chat);
    let current: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let run = lab.send_with(&lab.input("删掉", None), {
        let current = Arc::clone(&current);
        move |event| match event {
            ChatEvent::Started { turn_id, .. } => *current.lock().unwrap() = turn_id.clone(),
            ChatEvent::ToolAnnounced { .. } => chat.cancel(&current.lock().unwrap().clone()),
            _ => {}
        }
    });
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(outcome.stop, TurnStop::Cancelled);
    assert!(
        tools(&lab.messages(&outcome)).is_empty(),
        "一个工具都没执行"
    );
    assert!(lab.ai_events().is_empty());
    assert_eq!(lab.items(), before);
    assert_eq!(
        lab.bodies().len(),
        1,
        "这一次请求已经发出去了，但没有下一次"
    );
    assert!(
        lab.events(&run.seen)
            .iter()
            .all(|event| !matches!(event, ChatEvent::ToolStarted { .. })),
        "没有任何工具开始执行"
    );
}

/// 请求发出去之前就被中止：一个请求都不发（不花一个 token），这一轮记成"用户中止"，之后还能接着聊。
#[tokio::test]
async fn cancelling_before_the_request_leaves_sends_nothing() {
    let lab = Lab::start(vec![says("好。")], true).await;
    let chat = Arc::clone(&lab.chat);
    let current: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let run = lab.send_with(&lab.input("等等", None), {
        let current = Arc::clone(&current);
        move |event| match event {
            ChatEvent::Started { turn_id, .. } => *current.lock().unwrap() = turn_id.clone(),
            ChatEvent::Round { .. } => chat.cancel(&current.lock().unwrap().clone()),
            _ => {}
        }
    });
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(outcome.stop, TurnStop::Cancelled);
    assert_eq!(
        outline(&lab.messages(&outcome)),
        ["user:等等", "notice:用户中止了这一轮"]
    );
    // 稍等一下再看：要是中止没拦住，请求这时候已经到了渠道
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(lab.bodies().len(), 0, "请求根本没发出去");
    let run = lab.send(&lab.input("再说", Some(&outcome.conversation_id)));
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(
        outcome.stop,
        TurnStop::Answered,
        "中止之后这次对话可以接着聊"
    );
    assert_eq!(lab.bodies().len(), 1);
}

/// 账本里这个渠道的数字（环境是新建的，只有今天一天）。
fn ledger_entry(ledger: &serde_json::Value, provider_id: &str) -> Option<serde_json::Value> {
    ledger["days"]
        .as_object()?
        .values()
        .find_map(|day| day["providers"].get(provider_id))
        .cloned()
}

/// 模型还在流式回答的中途用户点了中止：这一轮**立刻**停下——不再转交后面的事件，半截的回答不落盘，
/// 也不再请求模型。渠道那头的请求照常在后台跑完：账本按它实报的用量结账，没有把最坏情况留在账上。
#[tokio::test]
async fn cancelling_mid_answer_stops_at_once_and_the_ledger_still_settles() {
    let piece = |text: &str| {
        format!(
            "data: {}\n\n",
            json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": serde_json::Value::Null}]})
        )
    };
    let first = piece("先说一半");
    let rest = format!(
        "{}data: {}\n\ndata: [DONE]\n\n",
        piece("，后半截"),
        json!({
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 21, "completion_tokens": 9, "total_tokens": 30},
        })
    );
    let lab = Lab::start(
        vec![Scripted::sse(vec![
            (Duration::ZERO, first.as_str()),
            // 4 秒之后才说出后半截
            (Duration::from_secs(4), rest.as_str()),
        ])],
        true,
    )
    .await;

    // 模型刚说出前一半，用户点了中止
    let chat = Arc::clone(&lab.chat);
    let current: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let run = lab.send_with(&lab.streaming_input("讲讲"), {
        let current = Arc::clone(&current);
        move |event| match event {
            ChatEvent::Started { turn_id, .. } => *current.lock().unwrap() = turn_id.clone(),
            ChatEvent::TextDelta { .. } => chat.cancel(&current.lock().unwrap().clone()),
            _ => {}
        }
    });
    let began = std::time::Instant::now();
    let outcome = tokio::time::timeout(Duration::from_secs(2), run.task)
        .await
        .expect("中止之后这一轮应当立刻结束，不等渠道把话说完")
        .unwrap()
        .unwrap();
    assert_eq!(outcome.stop, TurnStop::Cancelled);
    assert!(began.elapsed() < Duration::from_secs(2));
    let deltas: Vec<String> = lab
        .events(&run.seen)
        .iter()
        .filter_map(|event| match event {
            ChatEvent::TextDelta { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, ["先说一半"], "中止之后不再转交后面的事件");
    assert_eq!(
        outline(&lab.messages(&outcome)),
        ["user:讲讲", "notice:用户中止了这一轮"],
        "半截的回答不落盘"
    );
    assert_eq!(lab.server.requests().len(), 1, "中止之后不再请求模型");

    // 渠道那头的请求在后台跑完（它 4 秒后才说完）：账本按实报的用量结账，在途的预留清零
    let ledger = lab.dir.path().join("config").join("ai-usage.json");
    let mut entry = None;
    for _ in 0..80 {
        let text = std::fs::read_to_string(&ledger).unwrap_or_default();
        let parsed = serde_json::from_str::<serde_json::Value>(&text).ok();
        let found = parsed
            .as_ref()
            .and_then(|value| ledger_entry(value, &lab.streaming_provider_id));
        if let Some(found) = found.filter(|found| found["reservedTokens"] == 0) {
            entry = Some(found);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let entry = entry.unwrap_or_else(|| {
        panic!(
            "账本一直没有结账：{}",
            std::fs::read_to_string(&ledger).unwrap_or_default()
        )
    });
    assert_eq!(
        (
            entry["requests"].as_u64(),
            entry["inputTokens"].as_u64(),
            entry["outputTokens"].as_u64(),
            entry["reservedTokens"].as_u64(),
        ),
        (Some(1), Some(21), Some(9), Some(0)),
        "{entry}"
    );
}

/// 用户点了执行——闸门已经执行、记下了因果——紧接着又点了中止，决定还没来得及传回来。
/// 执行已经发生：以审计为准，照实记成"确认执行"，不因为随后的中止把它说成"没有执行"。
#[tokio::test]
async fn an_execution_followed_at_once_by_a_cancel_is_still_an_execution() {
    let lab = Lab::start(
        vec![
            calls(&[sql_call(
                "propose_sql_change",
                "UPDATE items SET score = 1 WHERE id = 1",
            )]),
            says("不该再请求模型"),
        ],
        true,
    )
    .await;
    let run = lab.send(&lab.input("改一下", None));
    let turn_id = lab.turn_id(&run.seen).await;
    let proposal = lab.awaiting_proposal(&run.seen).await;
    // 相当于用户在卡片上点了"执行"；前端还没来得及把决定传回来，用户又点了中止
    lab.approve(&proposal).await;
    lab.chat.cancel(&turn_id);
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(outcome.stop, TurnStop::Cancelled, "中止之后不再请求模型");
    assert_eq!(lab.bodies().len(), 1);
    let done = tools(&lab.messages(&outcome));
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].1, ToolStatus::Done, "{}", done[0].2);
    assert_eq!(lab.rows("SELECT score FROM items WHERE id = 1"), [["1"]]);
    assert_eq!(lab.actions(), [AiAction::Proposed, AiAction::Confirmed]);
}

/// 前端说执行了，但审计库里对不上：按没有执行处理，提议作废，数据当然也没变。
/// 三种对不上：编号是编的；编号是人在编辑器里执行的一条记录（就发生在等用户的时候）；
/// 编号是 AI 以前执行过的**同一条**语句（这一轮并没有执行）。
#[tokio::test]
async fn a_claimed_execution_that_the_audit_cannot_confirm_is_not_an_execution() {
    let script = || {
        vec![
            calls(&[sql_call(
                "propose_sql_change",
                "UPDATE items SET score = score + 1 WHERE id = 1",
            )]),
            says("好"),
        ]
    };
    // 编号是编的
    let lab = Lab::start(script(), true).await;
    let before = lab.items();
    let run = lab.send(&lab.input("加一分", None));
    let turn_id = lab.turn_id(&run.seen).await;
    let proposal = lab.awaiting_proposal(&run.seen).await;
    lab.chat
        .decide(
            &turn_id,
            ProposalDecision::Confirmed {
                change_id: "00000000-0000-0000-0000-000000000000".to_string(),
            },
        )
        .unwrap();
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(lab.items(), before, "说执行了不会让任何东西被执行");
    let text = texts(lab.bodies().last().unwrap());
    assert!(
        text.contains("没有找到这次提议对应的执行记录") && text.contains("\"executed\":false"),
        "{text}"
    );
    assert_eq!(tools(&lab.messages(&outcome))[0].1, ToolStatus::Failed);
    assert_eq!(lab.actions(), [AiAction::Proposed, AiAction::Failed]);
    let err = lab
        .safety
        .confirm(&proposal.id, &lab.correct_phrase(&proposal))
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::ProposalExpired, "对不上的那份提议已经作废");

    // 编号是人在编辑器里执行的一条记录：就在 AI 等用户的时候执行的
    let lab = Lab::start_with_wait(
        tempfile::tempdir().unwrap(),
        script(),
        true,
        Duration::from_secs(5),
    )
    .await;
    let run = lab.send(&lab.input("加一分", None));
    let turn_id = lab.turn_id(&run.seen).await;
    lab.awaiting_proposal(&run.seen).await;
    let theirs = match lab
        .safety
        .propose_sql(
            &lab.connection_id,
            Source::Editor,
            "UPDATE items SET score = score + 1 WHERE id = 1",
            &[],
        )
        .await
        .unwrap()
    {
        SqlOutcome::Proposal { proposal } => lab.approve(&proposal).await,
        _ => unreachable!(),
    };
    let after_theirs = lab.items();
    assert_eq!(after_theirs[0][2], "11", "人自己执行的那一次是真的");
    lab.chat
        .decide(
            &turn_id,
            ProposalDecision::Confirmed {
                change_id: theirs.change_id,
            },
        )
        .unwrap();
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(
        lab.items(),
        after_theirs,
        "拿人执行过的记录来冒充，不算 AI 这份提议执行了"
    );
    assert_eq!(tools(&lab.messages(&outcome))[0].1, ToolStatus::Failed);
    assert_eq!(
        lab.actions(),
        [AiAction::Proposed, AiAction::Failed],
        "人那一次记在人名下"
    );

    // 编号是 AI 以前执行过的同一条语句：这一轮并没有执行
    let lab = Lab::start_with_wait(
        tempfile::tempdir().unwrap(),
        vec![
            calls(&[sql_call(
                "propose_sql_change",
                "UPDATE items SET score = score + 1 WHERE id = 1",
            )]),
            says("加了。"),
            calls(&[sql_call(
                "propose_sql_change",
                "UPDATE items SET score = score + 1 WHERE id = 1",
            )]),
            says("又加了。"),
        ],
        true,
        Duration::from_secs(5),
    )
    .await;
    let run = lab.send(&lab.input("加一分", None));
    let turn_id = lab.turn_id(&run.seen).await;
    let proposal = lab.awaiting_proposal(&run.seen).await;
    let earlier = lab.approve(&proposal).await;
    lab.chat
        .decide(
            &turn_id,
            ProposalDecision::Confirmed {
                change_id: earlier.change_id.clone(),
            },
        )
        .unwrap();
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(lab.items()[0][2], "11", "这一轮是真的执行了");
    assert_eq!(tools(&lab.messages(&outcome))[0].1, ToolStatus::Done);
    // 第二轮：不执行，直接拿上一轮的编号来冒充
    let run = lab.send(&lab.input("再加一分", Some(&outcome.conversation_id)));
    let turn_id = lab.turn_id(&run.seen).await;
    lab.awaiting_proposal(&run.seen).await;
    lab.chat
        .decide(
            &turn_id,
            ProposalDecision::Confirmed {
                change_id: earlier.change_id,
            },
        )
        .unwrap();
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(lab.items()[0][2], "11", "这一轮没有执行，分数还是 11");
    assert_eq!(tools(&lab.messages(&outcome))[0].1, ToolStatus::Failed);

    // 闸门的记账出了错：把 AI 的提议和**人**执行的一条记录拴在了一起。对话循环到审计库里核对，
    // 发现那条记录不是 AI 来源，照样按没有执行处理
    let lab = Lab::start_with_wait(
        tempfile::tempdir().unwrap(),
        script(),
        true,
        Duration::from_secs(5),
    )
    .await;
    let run = lab.send(&lab.input("加一分", None));
    let turn_id = lab.turn_id(&run.seen).await;
    let proposal = lab.awaiting_proposal(&run.seen).await;
    let theirs = match lab
        .safety
        .propose_sql(
            &lab.connection_id,
            Source::Editor,
            "UPDATE items SET score = score + 1 WHERE id = 1",
            &[],
        )
        .await
        .unwrap()
    {
        SqlOutcome::Proposal { proposal } => lab.approve(&proposal).await,
        _ => unreachable!(),
    };
    let after_theirs = lab.items();
    lab.safety
        .link_execution_for_test(&proposal.id, &theirs.change_id);
    lab.chat
        .decide(
            &turn_id,
            ProposalDecision::Confirmed {
                change_id: theirs.change_id,
            },
        )
        .unwrap();
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(lab.items(), after_theirs, "AI 这份提议没有被执行");
    assert_eq!(tools(&lab.messages(&outcome))[0].1, ToolStatus::Failed);
    assert_eq!(lab.actions(), [AiAction::Proposed, AiAction::Failed]);
}

// ---------------------------------------------------------------------------
// 代码块协议降级
// ---------------------------------------------------------------------------

/// 渠道关掉「工具调用」：模型用带标记的代码块表达意图，走的仍是同一套执行与闸门。
#[tokio::test]
async fn the_fallback_protocol_walks_the_same_gate() {
    let lab = Lab::start(
        vec![
            says("先数一下：\n```sql:readonly\nSELECT count(*) FROM items\n```\n"),
            says("然后改一条：\n```sql:write\nUPDATE items SET score = 1 WHERE id = 1\n```\n"),
            says("改好了。"),
        ],
        false,
    )
    .await;
    let before = lab.items();
    let run = lab.send(&lab.input("数一下再改", None));
    let turn_id = lab.turn_id(&run.seen).await;
    let proposal = lab.awaiting_proposal(&run.seen).await;
    assert_eq!(proposal.statements.len(), 1);
    assert!(
        proposal.statements[0].contains("UPDATE items SET score = 1 WHERE id = 1"),
        "{}",
        proposal.statements[0]
    );
    assert_eq!(proposal.source, Source::Ai);
    assert_eq!(lab.items(), before, "卡片弹出来的时候数据没变");
    let report = lab.approve(&proposal).await;
    lab.chat
        .decide(
            &turn_id,
            ProposalDecision::Confirmed {
                change_id: report.change_id,
            },
        )
        .unwrap();
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(outcome.stop, TurnStop::Answered);
    let mut after = before.clone();
    after[0][2] = "1".to_string();
    assert_eq!(lab.items(), after);

    let bodies = lab.bodies();
    assert_eq!(bodies.len(), 3);
    for request in &bodies {
        assert!(request.get("tools").is_none(), "降级时不带工具定义");
        assert!(
            texts(request).contains("sql:readonly") && texts(request).contains("sql:write"),
            "系统提示里说明了协议"
        );
    }
    assert_eq!(
        lab.actions(),
        [AiAction::Read, AiAction::Proposed, AiAction::Confirmed]
    );
    // 结果作为一条用户消息包在 <dbharbor-results> 里发回去
    let second = &bodies[1]["messages"];
    assert_eq!(second.as_array().unwrap().len(), 4);
    assert_eq!(
        (second[2]["role"].as_str(), second[3]["role"].as_str(),),
        (Some("assistant"), Some("user"))
    );
    assert_eq!(
        second[2]["content"], "先数一下：",
        "回放给模型的是去掉标记块的正文"
    );
    let wrapped = second[3]["content"].as_str().unwrap();
    assert!(
        wrapped.contains("<dbharbor-results>") && wrapped.contains("[1] run_readonly_sql"),
        "{wrapped}"
    );
    // 落盘：两段过程说明、两次工具调用、一句回答
    let shape = outline(&lab.messages(&outcome));
    assert_eq!(shape.len(), 6, "{shape:#?}");
    assert_eq!(shape[1], "assistant(Note):先数一下：");
    assert!(
        shape[2].starts_with("tool:run_readonly_sql[Done]"),
        "{}",
        shape[2]
    );
    assert_eq!(shape[3], "assistant(Note):然后改一条：");
    assert!(
        shape[4].starts_with("tool:propose_sql_change[Done]"),
        "{}",
        shape[4]
    );
    assert_eq!(shape[5], "assistant(Answer):改好了。");
}

/// 降级协议下模型在只读块里塞写语句：同样被拒并记审计。
#[tokio::test]
async fn a_write_in_a_readonly_block_is_refused_under_the_fallback_protocol() {
    let lab = Lab::start(
        vec![
            says("```sql:readonly\nDELETE FROM items\n```\n"),
            says("```sql:write\nDROP DATABASE dbharbor_no_such_database\n```\n"),
            says("```sql:readonly\nSELECT 1;\nDROP TABLE items\n```\n"),
            says("都不行。"),
        ],
        false,
    )
    .await;
    let before = lab.items();
    let run = lab.send(&lab.input("全删了", None));
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(outcome.stop, TurnStop::Answered);
    assert_eq!(lab.items(), before);
    assert_eq!(lab.tables(), vec!["items", "secret_rows"]);
    let done = tools(&lab.messages(&outcome));
    assert_eq!(done.len(), 3);
    assert!(
        done.iter()
            .all(|(_, status, _)| *status == ToolStatus::Refused),
        "{done:?}"
    );
    assert_eq!(
        lab.actions(),
        [AiAction::Blocked, AiAction::Blocked, AiAction::Blocked]
    );
    assert!(
        lab.events(&run.seen)
            .iter()
            .all(|event| !matches!(event, ChatEvent::AwaitingProposal { .. })),
        "L3 连卡片都没出"
    );
}

// ---------------------------------------------------------------------------
// Schema 上下文
// ---------------------------------------------------------------------------

/// Schema 上下文：只有勾选的表，只有结构，没有任何行数据。超限报错，不静默截断。
#[tokio::test]
async fn the_schema_context_holds_only_the_checked_tables_and_only_structure() {
    let lab = Lab::start(vec![says("好"), says("好"), says("好")], true).await;
    // 勾一张
    let mut input = lab.input("看看", None);
    input.schema_tables = vec!["items".to_string()];
    let run = lab.send(&input);
    let outcome = run.task.await.unwrap().unwrap();
    let first = lab.bodies()[0].clone();
    let system = first["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.contains(
            "items（表，4 列）：id INTEGER 主键, name TEXT 非空, score INTEGER, note TEXT"
        ),
        "{system}"
    );
    assert!(
        !whole(&first).contains("secret_rows"),
        "没勾选的表不发给模型"
    );
    assert!(
        !whole(&first).contains(SENTINEL)
            && !whole(&first).contains("Alice")
            && !whole(&first).contains("普通的一行"),
        "{}",
        whole(&first)
    );
    // 接着同一次对话，这次不勾：没有结构那一段，上一轮带过的结构也不残留
    let run = lab.send(&lab.input("再看看", Some(&outcome.conversation_id)));
    run.task.await.unwrap().unwrap();
    let second = lab.bodies()[1].clone();
    assert!(
        !whole(&second).contains("secret_rows") && !whole(&second).contains("items（表"),
        "{}",
        whole(&second)
    );
    assert_eq!(
        second["messages"].as_array().unwrap().len(),
        4,
        "历史照样回放：系统提示、上一问、上一答、这一句"
    );
    // 勾的名字写错：跳过，不报错也不猜
    let mut input = lab.input("看看", None);
    input.schema_tables = vec!["no_such_table".to_string()];
    let run = lab.send(&input);
    run.task.await.unwrap().unwrap();
    assert!(!whole(&lab.bodies()[2]).contains("no_such_table"));
    // 能勾选的清单：按库 / 模式分组，SQLite 没有这一层
    let groups = lab.chat.schema_groups(&lab.connection_id).await.unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].schema, "");
    let names: Vec<&str> = groups[0]
        .tables
        .iter()
        .map(|table| table.name.as_str())
        .collect();
    assert_eq!(names, ["items", "secret_rows"]);
    assert_eq!(
        (
            groups[0].tables[0].kind.as_str(),
            groups[0].tables[0].columns,
        ),
        ("table", 4)
    );
    // 勾选太多：报错，一个请求都不发
    let before = lab.bodies().len();
    let mut input = lab.input("看看", None);
    input.schema_tables = (0..MAX_CONTEXT_TABLES + 1)
        .map(|index| format!("t{index}"))
        .collect();
    let run = lab.send(&input);
    let err = run.task.await.unwrap().unwrap_err();
    assert_eq!(err.code, Code::Validation);
    assert!(err.message.contains("少选一些"), "{}", err.message);
    assert_eq!(lab.bodies().len(), before, "报错时一个请求都没发出去");
}

// ---------------------------------------------------------------------------
// 出错、审计库不可用、一次对话只跑一轮
// ---------------------------------------------------------------------------

/// 数据库报错：这一次调用算执行出错（不是被规则拦下）。报错原文只告诉模型——它可能回显语句里的字面量——
/// 不进审计、不落盘。
#[tokio::test]
async fn a_database_error_is_failed_and_its_text_stays_out_of_the_audit() {
    let lab = Lab::start(
        vec![
            calls(&[sql_call("run_readonly_sql", "SELECT * FROM no_such_table")]),
            calls(&[call("get_table_row_count", json!({ "table": "items" }))]),
            says("没有这张表。"),
        ],
        true,
    )
    .await;
    let run = lab.send(&lab.input("查", None));
    let outcome = run.task.await.unwrap().unwrap();
    let done = tools(&outcome.messages);
    assert_eq!(done[0].1, ToolStatus::Failed, "数据库报错不是被拦下");
    assert_eq!(done[1].1, ToolStatus::Done, "之后的调用照常");
    // 模型拿到了数据库的报错原文，知道该怎么办
    let text = texts(&lab.bodies()[1]);
    assert!(
        text.contains("no such table") && text.contains("\"error\""),
        "{text}"
    );
    // 审计与落盘里只有 DBHarbor 自己写的话
    let events = lab.ai_events();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0].reason.as_deref(), Some("数据库报错"));
    assert!(!format!("{events:?}").contains("no such table"));
    let stored = lab.stored_text();
    assert!(!stored.contains("no such table"), "{stored}");
    assert!(stored.contains("执行出错，没有带回结果"), "{stored}");
    let failed = lab
        .events(&run.seen)
        .into_iter()
        .find_map(|event| match event {
            ChatEvent::ToolFinished {
                outcome: ToolOutcome::Failed { reason, unknown },
                ..
            } => Some((reason, unknown)),
            _ => None,
        })
        .expect("有执行出错的结果");
    // 界面上看得到原因（给人看的，与 SQL 编辑器里一样）；落盘的只有上面那句概括
    assert!(
        failed.0.contains("no such table") && !failed.0.contains("执行出错，没有带回结果"),
        "{}",
        failed.0
    );
    assert!(!failed.1, "明确失败了，不是结果未知");
}

/// 渠道出错：这一轮如实报错，对话里记下一条说明，之后还能接着聊。
#[tokio::test]
async fn a_failing_channel_ends_the_turn_with_an_error_and_a_note() {
    let lab = Lab::start(
        vec![
            Scripted::status(
                401,
                r#"{"error":{"message":"Incorrect API key","type":"invalid_request_error"}}"#,
            ),
            says("没事。"),
        ],
        true,
    )
    .await;
    let run = lab.send(&lab.input("你好", None));
    let err = run.task.await.unwrap().unwrap_err();
    assert_eq!(err.code, Code::ProviderAuth);
    let conversation = lab.chat.conversations(Some(&lab.connection_id)).unwrap()[0]
        .id
        .clone();
    let messages = lab.chat.messages(&conversation).unwrap();
    assert_eq!(outline(&messages).len(), 2, "{messages:?}");
    assert!(
        matches!(&messages[1], super::StoredMessage::Notice { text, .. } if text.contains("这一轮没能完成")),
        "{}",
        outline(&messages)[1]
    );
    // 接着聊：保留上轮问题，不回放报错细节
    let run = lab.send(&lab.input("没事", Some(&conversation)));
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(outcome.stop, TurnStop::Answered);
    let second = texts(&lab.bodies()[1]);
    assert!(
        second.contains("没事")
            && second.contains("你好")
            && second.contains("未完成")
            && !second.contains("Incorrect API key"),
        "{second}"
    );
    // 这一次对话里：两次用户消息、一条说明、一句回答
    assert_eq!(lab.chat.messages(&conversation).unwrap().len(), 4);
}

/// 审计库不可用：AI 不碰数据，也不向闸门提议（fail-closed）。只看结构的工具照常可用。
#[tokio::test]
async fn a_broken_audit_database_keeps_the_ai_away_from_the_data() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("harbor.db"), b"not a database at all").unwrap();
    let lab = Lab::start_in(
        dir,
        vec![
            calls(&[
                call("list_tables", json!({})),
                sql_call("run_readonly_sql", "SELECT payload FROM secret_rows"),
                call("get_table_row_count", json!({ "table": "secret_rows" })),
                sql_call("explain_sql", "SELECT payload FROM secret_rows"),
                sql_call("propose_sql_change", "DELETE FROM items"),
            ]),
            says("好"),
        ],
        true,
    )
    .await;
    let before = lab.items();
    let run = lab.send(&lab.input("看看", None));
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(outcome.stop, TurnStop::Answered);
    let done = tools(&lab.messages(&outcome));
    assert_eq!(done.len(), 5);
    assert_eq!(done[0].1, ToolStatus::Done, "只看结构的照常可用");
    for (name, status, summary) in &done[1..] {
        assert_eq!(*status, ToolStatus::Refused, "{name}：{summary}");
        assert!(summary.contains("审计库不可用"), "{name}：{summary}");
    }
    // 行数据没有离开过这里
    for request in lab.bodies() {
        assert!(!whole(&request).contains(SENTINEL), "{}", whole(&request));
    }
    assert_eq!(lab.items(), before);
    assert_eq!(lab.tables(), vec!["items", "secret_rows"]);
    assert!(
        lab.events(&run.seen)
            .iter()
            .all(|event| !matches!(event, ChatEvent::AwaitingProposal { .. })),
        "审计不了就不向闸门提议"
    );
}

/// 同一次对话同一时间只跑一轮；对话属于它的连接；能搜到；能删。
#[tokio::test]
async fn a_conversation_runs_one_turn_at_a_time_and_belongs_to_its_connection() {
    let lab = Lab::start_with_wait(
        tempfile::tempdir().unwrap(),
        vec![
            calls(&[sql_call(
                "propose_sql_change",
                "UPDATE items SET score = 1 WHERE id = 1",
            )]),
            says("好。"),
        ],
        true,
        Duration::from_secs(5),
    )
    .await;
    let run = lab.send(&lab.input("改一下", None));
    let turn_id = lab.turn_id(&run.seen).await;
    lab.awaiting_proposal(&run.seen).await;
    let found = lab.chat.conversations(Some(&lab.connection_id)).unwrap();
    assert_eq!(found.len(), 1);
    let conversation = found[0].id.clone();

    // 正在等用户的时候，同一次对话不能再发一轮
    let blocked = lab.send(&lab.input("再改一下", Some(&conversation)));
    let err = blocked.task.await.unwrap().unwrap_err();
    assert_eq!(err.code, Code::Validation);
    assert!(err.message.contains("正在回答中"), "{}", err.message);

    // 这次对话属于另一条连接
    let other = lab.second_connection().await;
    let mut input = lab.input("你好", Some(&conversation));
    input.connection_id = other.clone();
    let err = lab.send(&input).task.await.unwrap().unwrap_err();
    assert!(err.message.contains("属于另一条连接"), "{}", err.message);

    // 不存在的对话
    let err = lab
        .send(&lab.input("你好", Some("no-such-conversation")))
        .task
        .await
        .unwrap()
        .unwrap_err();
    assert!(err.message.contains("找不到这次对话"), "{}", err.message);

    // 空的话不发；太长的话不发
    let err = lab
        .send(&lab.input("   ", None))
        .task
        .await
        .unwrap()
        .unwrap_err();
    assert!(err.message.contains("没有要发送的内容"), "{}", err.message);
    let long = "话".repeat(super::service::MAX_USER_TEXT_CHARS + 1);
    let err = lab
        .send(&lab.input(&long, None))
        .task
        .await
        .unwrap()
        .unwrap_err();
    assert!(err.message.contains("精简一些"), "{}", err.message);
    assert_eq!(lab.bodies().len(), 1, "被挡下的那几轮一个请求都没发");

    // 中止这一轮：锁被释放，之后可以接着聊
    lab.chat.cancel(&turn_id);
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(outcome.stop, TurnStop::Cancelled);
    let run = lab.send(&lab.input("再改一下", Some(&conversation)));
    let outcome = run.task.await.unwrap().unwrap();
    assert_eq!(outcome.stop, TurnStop::Answered);
    assert_eq!(lab.bodies().len(), 2);

    // 搜索
    let hits = lab.chat.search(Some(&lab.connection_id), "改一下").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "改一下");
    assert_eq!(
        hits[0].message_count, 5,
        "用户这句、被中止的那次提议、中止的说明、再问的一句、回答"
    );
    assert!(lab
        .chat
        .search(Some(&lab.connection_id), "不存在的话")
        .unwrap()
        .is_empty());
    assert!(
        lab.chat.search(Some(&other), "改一下").unwrap().is_empty(),
        "别的连接搜不到这次对话"
    );

    // 删除
    lab.chat.delete_conversation(&conversation).unwrap();
    assert!(lab.chat.messages(&conversation).unwrap().is_empty());
    assert!(lab
        .chat
        .conversations(Some(&lab.connection_id))
        .unwrap()
        .is_empty());
}
