//! 对话层的集成测试。不依赖数据库的那部分在这里；端到端（mock 渠道 + SQLite + 闸门）在 `e2e.rs`。

use super::history::AnswerKind;
use super::*;
use crate::ai::protocol::{AssistantContent, ChatMessage, ToolCall};

/// 与前端来往的类型，线上的字段名必须与 src/lib/types.ts 一致：驼峰，判别字段见各类型。
#[test]
fn the_wire_format_matches_the_frontend_types() {
    // 前端发来的：一轮对话的入参
    let input: TurnInput = serde_json::from_value(serde_json::json!({
        "conversationId": null,
        "connectionId": "c1",
        "providerId": "p1",
        "text": "有哪些表",
        "schemaTables": ["public.customers"]
    }))
    .unwrap();
    assert_eq!(input.schema_tables, ["public.customers"]);
    assert!(
        serde_json::from_value::<TurnInput>(serde_json::json!({
            "connectionId": "c1", "providerId": "p1", "text": "x", "schemaTables": [], "extra": 1
        }))
        .is_err(),
        "多出来的字段拒绝"
    );

    // 前端发来的：对一份提议的决定
    let decision: ProposalDecision =
        serde_json::from_value(serde_json::json!({ "decision": "confirmed", "changeId": "chg1" }))
            .unwrap();
    assert_eq!(
        decision,
        ProposalDecision::Confirmed {
            change_id: "chg1".to_string()
        }
    );
    let decision: ProposalDecision =
        serde_json::from_value(serde_json::json!({ "decision": "rejected", "reason": "用户拒绝" }))
            .unwrap();
    assert_eq!(
        decision,
        ProposalDecision::Rejected {
            reason: "用户拒绝".to_string()
        }
    );
    assert!(serde_json::from_value::<ProposalDecision>(
        serde_json::json!({ "decision": "confirmed", "change_id": "x" })
    )
    .is_err());

    // 发给前端的：事件
    let events: Vec<(ChatEvent, serde_json::Value)> = vec![
        (
            ChatEvent::Started {
                turn_id: "t".to_string(),
                conversation_id: "c".to_string(),
                user_message_id: 3,
            },
            serde_json::json!({ "kind": "started", "turnId": "t", "conversationId": "c", "userMessageId": 3 }),
        ),
        (
            ChatEvent::Round { round: 2 },
            serde_json::json!({ "kind": "round", "round": 2 }),
        ),
        (
            ChatEvent::ToolAnnounced {
                call_id: "k".to_string(),
                name: "n".to_string(),
            },
            serde_json::json!({ "kind": "tool_announced", "callId": "k", "name": "n" }),
        ),
        (
            ChatEvent::ToolInvalid {
                call_id: "k".to_string(),
                name: "n".to_string(),
                reason: "r".to_string(),
            },
            serde_json::json!({ "kind": "tool_invalid", "callId": "k", "name": "n", "reason": "r" }),
        ),
        (
            ChatEvent::ToolFinished {
                call_id: "k".to_string(),
                outcome: ToolOutcome::Count {
                    table: "t".to_string(),
                    rows: 7,
                },
            },
            serde_json::json!({
                "kind": "tool_finished",
                "callId": "k",
                "outcome": { "status": "count", "table": "t", "rows": 7 }
            }),
        ),
        (
            ChatEvent::ToolFinished {
                call_id: "k".to_string(),
                outcome: ToolOutcome::Refused {
                    reason: "不行".to_string(),
                },
            },
            serde_json::json!({ "kind": "tool_finished", "callId": "k", "outcome": { "status": "refused", "reason": "不行" } }),
        ),
        (
            ChatEvent::ToolFinished {
                call_id: "k".to_string(),
                outcome: ToolOutcome::Written {
                    change_id: "chg".to_string(),
                    rows_affected: 2,
                    undoable: true,
                },
            },
            serde_json::json!({
                "kind": "tool_finished",
                "callId": "k",
                "outcome": { "status": "written", "changeId": "chg", "rowsAffected": 2, "undoable": true }
            }),
        ),
        (
            ChatEvent::ToolFinished {
                call_id: "k".to_string(),
                outcome: ToolOutcome::Failed {
                    reason: "x".to_string(),
                    unknown: true,
                },
            },
            serde_json::json!({ "kind": "tool_finished", "callId": "k", "outcome": { "status": "failed", "reason": "x", "unknown": true } }),
        ),
        (
            ChatEvent::ToolFinished {
                call_id: "k".to_string(),
                outcome: ToolOutcome::Declined {
                    reason: "x".to_string(),
                },
            },
            serde_json::json!({ "kind": "tool_finished", "callId": "k", "outcome": { "status": "declined", "reason": "x" } }),
        ),
        (
            ChatEvent::ToolFinished {
                call_id: "k".to_string(),
                outcome: ToolOutcome::Tables {
                    tables: Vec::new(),
                    truncated: false,
                },
            },
            serde_json::json!({ "kind": "tool_finished", "callId": "k", "outcome": { "status": "tables", "tables": [], "truncated": false } }),
        ),
    ];
    for (event, wire) in &events {
        assert_eq!(serde_json::to_value(event).unwrap(), *wire);
    }
    let rows = ToolOutcome::Rows {
        rows: crate::drivers::RawRows {
            columns: Vec::new(),
            rows: Vec::new(),
            truncated: true,
        },
        elapsed_ms: 4,
        clipped: false,
    };
    let wire = serde_json::to_value(ChatEvent::ToolFinished {
        call_id: "k".to_string(),
        outcome: rows,
    })
    .unwrap();
    assert_eq!(
        wire,
        serde_json::json!({
            "kind": "tool_finished",
            "callId": "k",
            "outcome": {
                "status": "rows",
                "rows": { "columns": [], "rows": [], "truncated": true },
                "elapsedMs": 4,
                "clipped": false
            }
        })
    );
    // 发给前端的：一轮的结局
    let outcome = TurnOutcome {
        turn_id: "t".to_string(),
        conversation_id: "c".to_string(),
        messages: vec![
            StoredMessage::User {
                id: 1,
                text: "问".to_string(),
                created_at: 1,
            },
            StoredMessage::Assistant {
                id: 2,
                text: "答".to_string(),
                kind: AnswerKind::Answer,
                created_at: 2,
            },
        ],
        context: crate::ai::ContextReport {
            estimated_input_tokens: 10,
            available_tokens: 100,
            dropped_turns: 1,
            dropped_messages: 2,
        },
        usage: None,
        warning: None,
        stop: TurnStop::RoundLimit,
    };
    let wire = serde_json::to_value(&outcome).unwrap();
    assert_eq!(
        wire,
        serde_json::json!({
            "turnId": "t",
            "conversationId": "c",
            "messages": [
                { "role": "user", "id": 1, "text": "问", "createdAt": 1 },
                { "role": "assistant", "id": 2, "text": "答", "kind": "answer", "createdAt": 2 }
            ],
            "context": { "estimatedInputTokens": 10, "availableTokens": 100, "droppedTurns": 1, "droppedMessages": 2 },
            "usage": null,
            "warning": null,
            "stop": "round_limit"
        })
    );
    assert_eq!(
        serde_json::to_value(TurnStop::Answered).unwrap(),
        serde_json::json!("answered")
    );
    assert_eq!(
        serde_json::to_value(TurnStop::Cancelled).unwrap(),
        serde_json::json!("cancelled")
    );
    // 偏好与 Schema 勾选清单
    assert_eq!(
        serde_json::to_value(Preferences { sample_data: true }).unwrap(),
        serde_json::json!({ "sampleData": true })
    );
    let group = SchemaGroup {
        schema: "public".to_string(),
        tables: vec![TableBrief {
            name: "public.t".to_string(),
            kind: "table".to_string(),
            columns: 2,
        }],
    };
    assert_eq!(
        serde_json::to_value(&group).unwrap(),
        serde_json::json!({ "schema": "public", "tables": [{ "name": "public.t", "kind": "table", "columns": 2 }] })
    );
}

/// 审计里 AI 事件的线上形状（变更历史页要用）。
#[test]
fn ai_events_are_camel_case_on_the_wire() {
    let event = crate::safety::audit::AiEvent {
        id: "e".to_string(),
        connection_id: "c".to_string(),
        conversation_id: Some("v".to_string()),
        action: crate::safety::audit::AiAction::SampleOff,
        statement: Some("SELECT 1".to_string()),
        reason: None,
        rows: Some(3),
        truncated: false,
        change_id: None,
        created_at: 5,
    };
    assert_eq!(
        serde_json::to_value(&event).unwrap(),
        serde_json::json!({
            "id": "e",
            "connectionId": "c",
            "conversationId": "v",
            "action": "sample_off",
            "statement": "SELECT 1",
            "reason": null,
            "rows": 3,
            "truncated": false,
            "changeId": null,
            "createdAt": 5
        })
    );
}

/// 给模型的消息：工具结果紧跟在发起它的回复后面，协议的要求在这里再核一遍。
#[test]
fn the_transcript_stays_a_valid_request() {
    let request = crate::ai::protocol::ChatRequest {
        messages: vec![
            ChatMessage::System {
                content: "系统".to_string(),
            },
            ChatMessage::User {
                content: "有哪些表".to_string(),
            },
            ChatMessage::Assistant(AssistantContent {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call-1-0".to_string(),
                    name: "run_readonly_sql".to_string(),
                    arguments: "{\"sql\":\"SELECT 1\"}".to_string(),
                }],
            }),
            ChatMessage::Tool {
                tool_call_id: "call-1-0".to_string(),
                name: "run_readonly_sql".to_string(),
                content: "{\"rowCount\":1}".to_string(),
            },
            ChatMessage::User {
                content: "（系统）本轮的工具调用次数已经用完".to_string(),
            },
        ],
        tools: Vec::new(),
    };
    assert!(crate::ai::protocol::validate_request(&request).is_ok());
}

#[test]
fn the_limits_are_what_the_plan_says() {
    assert_eq!(MAX_TOOL_CALLS, 8, "计划书 4.6：一轮最多 8 次工具调用");
    assert_eq!(service::MAX_ROUNDS, MAX_TOOL_CALLS + 1);
    assert_eq!(tools::MAX_ROWS, 200, "计划书 4.7：行数据限行默认 200");
}
