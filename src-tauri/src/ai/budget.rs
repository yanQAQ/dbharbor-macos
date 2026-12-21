//! 上下文预算：这一次请求发得下多少内容、发不下时从哪里裁。
//!
//! 预算的算法是 `可用 = 上下文窗口 − 最大输出 − 10% 余量`。Token 数在这里一律是**估算**：按字符数
//! 折算，而且宁可多估——估多了无非多裁掉一轮旧对话，估少了渠道会直接拒收。渠道报回来的实际
//! 用量归记账那边（[`super::usage`]）管，这里的估算只用来决定"发什么"。
//!
//! 怎么裁：开头的系统消息（提示词、Schema 上下文）是固定部分，不动；其余的历史按"轮"划分——
//! 从一条用户消息起，到下一条用户消息之前，算一轮（中间是模型的回复和工具结果）。放不下时从最旧的
//! 一轮开始整轮裁掉。整轮裁是为了保住协议的规矩：工具结果必须紧跟在发起它的那条回复之后，
//! 裁掉半轮，这次请求就发不出去了。最新的一轮一定保留。

use crate::error::{AppError, ErrorCode};

use super::protocol::{ChatMessage, ChatRequest, ToolDef};

/// 余量占上下文窗口的比例（百分比）。
const MARGIN_PERCENT: u64 = 10;
/// 每条消息除了内容之外，协议里的包装（角色、分隔符）大约占这么多 token。
const MESSAGE_OVERHEAD: u64 = 8;
/// 每个工具定义、每次工具调用的包装开销。
const TOOL_OVERHEAD: u64 = 8;

/// 估算一段文字的 token 数。ASCII 大约每 3 个字符一个 token（英文句子实际多在 4 个上下，
/// 往多了估）；汉字等非 ASCII 字符按一个字符一个 token。
pub fn estimate_text(text: &str) -> u64 {
    let mut ascii = 0u64;
    let mut wide = 0u64;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            wide += 1;
        }
    }
    ascii.div_ceil(3) + wide
}

/// 一条消息发出去大约占多少 token（含包装）。
pub fn estimate_message(message: &ChatMessage) -> u64 {
    let content = match message {
        ChatMessage::System { content } | ChatMessage::User { content } => estimate_text(content),
        ChatMessage::Assistant(reply) => {
            let calls: u64 = reply
                .tool_calls
                .iter()
                .map(|call| {
                    estimate_text(&call.name) + estimate_text(&call.arguments) + TOOL_OVERHEAD
                })
                .sum();
            estimate_text(&reply.content) + calls
        }
        ChatMessage::Tool {
            tool_call_id,
            name,
            content,
        } => estimate_text(name) + estimate_text(content) + estimate_text(tool_call_id),
    };
    content + MESSAGE_OVERHEAD
}

/// 工具定义（名字、说明、参数的 JSON Schema）大约占多少 token。
pub fn estimate_tools(tools: &[ToolDef]) -> u64 {
    tools
        .iter()
        .map(|tool| {
            estimate_text(&tool.name)
                + estimate_text(&tool.description)
                + estimate_text(&tool.parameters.to_string())
                + TOOL_OVERHEAD
        })
        .sum()
}

/// 这一次请求的预算，单位都是 token。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// 上下文窗口（渠道设置里的）。
    pub window: u64,
    /// 留给输出的。
    pub max_output: u64,
    /// 安全余量：给估算的误差和各家协议自己的包装。
    pub margin: u64,
    /// 可以用来装输入（消息 + 工具定义）的。
    pub available: u64,
}

/// `可用 = 上下文窗口 − 最大输出 − 10% 余量`。余量按窗口的百分比算，向上取整。
///
/// 最大输出把窗口占满、输入没地方放时报错：这样的请求发出去也只会被渠道拒收。
pub fn budget(window: u64, max_output: u64) -> Result<Budget, AppError> {
    let margin = window.saturating_mul(MARGIN_PERCENT).div_ceil(100);
    let available = window.saturating_sub(max_output).saturating_sub(margin);
    if available == 0 {
        return Err(AppError::new(
            ErrorCode::Validation,
            format!(
                "最大输出 tokens（{max_output}）占满了上下文窗口（{window}），没有给输入留下空间。\
                 请调小「最大输出 tokens」，或者换一个上下文窗口更大的模型"
            ),
        ));
    }
    Ok(Budget {
        window,
        max_output,
        margin,
        available,
    })
}

/// 整理到预算之内的一次请求。
#[derive(Debug, Clone, PartialEq)]
pub struct Fitted {
    /// 要发出去的消息：开头的系统消息原样保留，后面是放得下的最近几轮。
    pub messages: Vec<ChatMessage>,
    /// 估算的输入 token 数（消息加工具定义）。
    pub estimated: u64,
    /// 裁掉了多少轮、多少条消息。
    pub dropped_turns: usize,
    pub dropped_messages: usize,
}

/// 历史里的一轮：`start..end` 是它在 `messages` 里的下标范围。
#[derive(Debug, Clone, Copy)]
struct Turn {
    start: usize,
    end: usize,
}

/// 开头的系统消息到哪儿为止、历史切成哪几轮：从第一条非系统消息起，每条用户消息开一轮。
fn split(messages: &[ChatMessage]) -> (usize, Vec<Turn>) {
    let history_starts = messages
        .iter()
        .position(|message| !matches!(message, ChatMessage::System { .. }))
        .unwrap_or(messages.len());
    let mut turns: Vec<Turn> = Vec::new();
    for (at, message) in messages.iter().enumerate().skip(history_starts) {
        let starts_turn = turns.is_empty() || matches!(message, ChatMessage::User { .. });
        if starts_turn {
            turns.push(Turn {
                start: at,
                end: at + 1,
            });
        } else if let Some(last) = turns.last_mut() {
            last.end = at + 1;
        }
    }
    (history_starts, turns)
}

/// 把一次请求整理到预算之内：放得下就原样交回；放不下就从最旧的一轮开始整轮裁掉，
/// 裁到放得下为止。最新的一轮一定保留——它自己都放不下时报错，由界面告诉用户怎么办。
pub fn fit(request: &ChatRequest, budget: &Budget) -> Result<Fitted, AppError> {
    let (history_starts, turns) = split(&request.messages);
    let fixed: u64 = request.messages[..history_starts]
        .iter()
        .map(estimate_message)
        .sum();
    let tools = estimate_tools(&request.tools);
    let costs: Vec<u64> = turns
        .iter()
        .map(|turn| {
            request.messages[turn.start..turn.end]
                .iter()
                .map(estimate_message)
                .sum()
        })
        .collect();

    let mut total: u64 = fixed + tools + costs.iter().sum::<u64>();
    let mut first = 0;
    while total > budget.available && costs.len() - first > 1 {
        total -= costs[first];
        first += 1;
    }
    let kept_from = turns.get(first).map_or(history_starts, |turn| turn.start);
    if total > budget.available {
        let what = if first == turns.len() {
            "系统提示和工具定义"
        } else {
            "最近这一轮对话（连同系统提示和工具定义）"
        };
        return Err(AppError::new(
            ErrorCode::Validation,
            format!(
                "{what}大约 {total} tokens，超过了这个渠道放得下的 {} tokens\
                 （上下文窗口 {}，其中 {} 留给输出、{} 是余量）。\
                 请缩短消息、少带一些表结构，或者换一个上下文窗口更大的模型",
                budget.available, budget.window, budget.max_output, budget.margin
            ),
        ));
    }

    let mut messages = request.messages[..history_starts].to_vec();
    messages.extend_from_slice(&request.messages[kept_from..]);
    Ok(Fitted {
        estimated: total,
        dropped_turns: first,
        dropped_messages: kept_from - history_starts,
        messages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::protocol::{validate_request, AssistantContent, ToolCall};
    use serde_json::json;

    const SYSTEM: &str = "你是助手";

    fn system(text: &str) -> ChatMessage {
        ChatMessage::System {
            content: text.to_string(),
        }
    }

    fn user(text: &str) -> ChatMessage {
        ChatMessage::User {
            content: text.to_string(),
        }
    }

    fn assistant(text: &str) -> ChatMessage {
        ChatMessage::Assistant(AssistantContent {
            content: text.to_string(),
            tool_calls: Vec::new(),
        })
    }

    /// 一轮带工具调用的对话：用户提问、模型要调工具、工具结果、模型收尾。
    fn tool_turn(tag: &str) -> Vec<ChatMessage> {
        vec![
            user(&format!("问题 {tag}")),
            ChatMessage::Assistant(AssistantContent {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: format!("call_{tag}"),
                    name: "count_customers".to_string(),
                    arguments: "{\"limit\":10}".to_string(),
                }],
            }),
            ChatMessage::Tool {
                tool_call_id: format!("call_{tag}"),
                name: "count_customers".to_string(),
                content: "40".to_string(),
            },
            assistant(&format!("答案 {tag}")),
        ]
    }

    /// `turns` 轮最简单的问答，前面一条系统消息。
    fn conversation(turns: usize) -> ChatRequest {
        let mut messages = vec![system(SYSTEM)];
        for at in 1..=turns {
            messages.push(user(&format!("问题 {at}")));
            messages.push(assistant(&format!("答案 {at}")));
        }
        request(messages)
    }

    fn request(messages: Vec<ChatMessage>) -> ChatRequest {
        ChatRequest {
            messages,
            tools: Vec::new(),
        }
    }

    /// 整个请求不裁时估算多少 token。
    fn whole(request: &ChatRequest) -> u64 {
        request.messages.iter().map(estimate_message).sum::<u64>() + estimate_tools(&request.tools)
    }

    /// 只关心"能装多少"的预算。
    fn room(available: u64) -> Budget {
        Budget {
            window: available.saturating_mul(2),
            max_output: 0,
            margin: 0,
            available,
        }
    }

    #[test]
    fn the_budget_leaves_room_for_output_and_a_tenth_of_the_window() {
        let b = budget(128_000, 8_192).unwrap();
        assert_eq!(
            (b.window, b.max_output, b.margin, b.available),
            (128_000, 8_192, 12_800, 107_008)
        );

        // 余量向上取整：宁可多留一点
        let b = budget(1_005, 100).unwrap();
        assert_eq!((b.margin, b.available), (101, 804));

        // 最小的窗口也放得下一句话
        assert_eq!(budget(1_000, 1).unwrap().available, 899);

        // 最大输出占满窗口：输入没地方放，直接报错
        for (window, max_output) in [(10_000, 10_000), (10_000, 9_001), (1_000, 950)] {
            let err = budget(window, max_output).unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation, "{window}/{max_output}");
            assert!(err.message.contains("最大输出"), "{}", err.message);
        }
    }

    #[test]
    fn estimates_count_ascii_loosely_and_every_other_character_as_one_token() {
        assert_eq!(estimate_text(""), 0);
        assert_eq!(estimate_text("hello"), 2);
        assert_eq!(estimate_text(&"a".repeat(300)), 100);
        assert_eq!(estimate_text(&"a".repeat(301)), 101);
        assert_eq!(estimate_text("数据库"), 3);
        // 中文里夹着英文：4 个汉字 + 11 个 ASCII 字符
        assert_eq!(estimate_text("查一下 customers 表"), 4 + 4);
        // 一个 emoji 是一个字符
        assert_eq!(estimate_text("👍"), 1);

        // 消息和工具都带包装
        assert_eq!(estimate_message(&system("abc")), 1 + MESSAGE_OVERHEAD);
        assert_eq!(estimate_message(&user("abc")), 1 + MESSAGE_OVERHEAD);
        assert_eq!(estimate_message(&assistant("abc")), 1 + MESSAGE_OVERHEAD);

        let mut req = request(vec![system("abc"), user("def")]);
        req.tools.push(ToolDef {
            name: "count".to_string(),
            description: "数客户".to_string(),
            parameters: json!({"type": "object"}),
        });
        let tools = estimate_text("count")
            + estimate_text("数客户")
            + estimate_text(r#"{"type":"object"}"#)
            + TOOL_OVERHEAD;
        assert_eq!(estimate_tools(&req.tools), tools);
        assert_eq!(whole(&req), (1 + MESSAGE_OVERHEAD) * 2 + tools);
    }

    #[test]
    fn a_request_that_fits_is_returned_untouched() {
        let req = conversation(5);
        let full = whole(&req);
        for available in [full, full + 1, u64::MAX] {
            let fitted = fit(&req, &room(available)).unwrap();
            assert_eq!(fitted.messages, req.messages);
            assert_eq!(fitted.estimated, full);
            assert_eq!((fitted.dropped_turns, fitted.dropped_messages), (0, 0));
        }
        // 只有一条系统消息、没有历史
        let req = request(vec![system(SYSTEM)]);
        let fitted = fit(&req, &room(100)).unwrap();
        assert_eq!(fitted.messages, req.messages);
        assert_eq!(fitted.estimated, estimate_message(&system(SYSTEM)));
    }

    #[test]
    fn history_is_trimmed_from_the_oldest_turn_whole_turns_at_a_time() {
        let req = conversation(5);
        let fixed = estimate_message(&system(SYSTEM));
        let per_turn = estimate_message(&user("问题 1")) + estimate_message(&assistant("答案 1"));
        assert_eq!(whole(&req), fixed + per_turn * 5);

        // 正好放得下 3 轮：裁掉最旧的 2 轮
        let fitted = fit(&req, &room(fixed + per_turn * 3)).unwrap();
        assert_eq!(fitted.estimated, fixed + per_turn * 3);
        assert_eq!((fitted.dropped_turns, fitted.dropped_messages), (2, 4));
        assert_eq!(
            fitted.messages,
            vec![
                system(SYSTEM),
                user("问题 3"),
                assistant("答案 3"),
                user("问题 4"),
                assistant("答案 4"),
                user("问题 5"),
                assistant("答案 5"),
            ]
        );

        // 少一个 token 就得多裁一轮；多一个 token 也放不回被裁的那一轮
        let fitted = fit(&req, &room(fixed + per_turn * 3 - 1)).unwrap();
        assert_eq!(fitted.dropped_turns, 3, "裁掉的是整轮，不是半轮");
        assert_eq!(
            fitted.messages,
            vec![
                system(SYSTEM),
                user("问题 4"),
                assistant("答案 4"),
                user("问题 5"),
                assistant("答案 5"),
            ]
        );
        let fitted = fit(&req, &room(fixed + per_turn * 3 + 1)).unwrap();
        assert_eq!(fitted.dropped_turns, 2);
        // 刚刚放得下全部
        let fitted = fit(&req, &room(fixed + per_turn * 5 - 1)).unwrap();
        assert_eq!(fitted.dropped_turns, 1);

        // 裁过的请求照样是合法的对话
        let mut trimmed = req.clone();
        trimmed.messages = fitted.messages;
        assert!(validate_request(&trimmed).is_ok());
    }

    #[test]
    fn tool_rounds_are_never_split() {
        let mut messages = vec![system(SYSTEM)];
        for tag in ["a", "b", "c"] {
            messages.extend(tool_turn(tag));
        }
        let req = request(messages);
        let fixed = estimate_message(&system(SYSTEM));
        let per_turn: u64 = tool_turn("a").iter().map(estimate_message).sum();

        // 放得下 2 轮：裁掉最旧的一轮（4 条消息一起走）
        let fitted = fit(&req, &room(fixed + per_turn * 2)).unwrap();
        assert_eq!(fitted.dropped_turns, 1);
        assert_eq!(fitted.dropped_messages, 4);
        assert_eq!(fitted.messages.len(), 1 + 8);
        // 裁完之后：系统消息后面紧跟的是用户消息，每个工具结果都还跟在发起它的回复后面
        assert!(matches!(fitted.messages[1], ChatMessage::User { .. }));
        let mut trimmed = req.clone();
        trimmed.messages = fitted.messages;
        assert!(validate_request(&trimmed).is_ok());

        // 只放得下最后一轮
        let fitted = fit(&req, &room(fixed + per_turn)).unwrap();
        assert_eq!(fitted.dropped_turns, 2);
        assert_eq!(fitted.dropped_messages, 8);
        let mut trimmed = req.clone();
        trimmed.messages = fitted.messages;
        assert!(validate_request(&trimmed).is_ok());

        // 工具定义也算在固定部分里：它们不被裁，但占地方
        let mut with_tools = req.clone();
        with_tools.tools.push(ToolDef {
            name: "count_customers".to_string(),
            description: "数客户".to_string(),
            parameters: json!({"type": "object"}),
        });
        let tools = estimate_tools(&with_tools.tools);
        let fitted = fit(&with_tools, &room(fixed + per_turn * 3 + tools)).unwrap();
        assert_eq!(fitted.dropped_turns, 0);
        assert_eq!(fitted.estimated, fixed + per_turn * 3 + tools);
        let fitted = fit(&with_tools, &room(fixed + per_turn * 3 + tools - 1)).unwrap();
        assert_eq!(fitted.dropped_turns, 1);
    }

    #[test]
    fn the_latest_turn_is_always_kept_even_when_it_does_not_fit() {
        let req = conversation(5);
        let fixed = estimate_message(&system(SYSTEM));
        let per_turn = estimate_message(&user("问题 1")) + estimate_message(&assistant("答案 1"));

        // 连最新的一轮都放不下：报错，而不是把它也裁掉
        for available in [fixed + per_turn - 1, fixed, 1] {
            let err = fit(&req, &room(available)).unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation, "{available}");
            assert!(err.message.contains("最近这一轮"), "{}", err.message);
            // 报错里说清楚：这一轮（连同固定部分）有多大、放得下多少
            assert!(
                err.message
                    .contains(&format!("大约 {} tokens", fixed + per_turn)),
                "{}",
                err.message
            );
            assert!(
                err.message
                    .contains(&format!("放得下的 {available} tokens")),
                "{}",
                err.message
            );
        }

        // 连最新一轮带工具结果的那一半都放不下：整轮报错
        let mut messages = vec![system(SYSTEM)];
        messages.extend(tool_turn("x"));
        let req = request(messages);
        let err = fit(&req, &room(1)).unwrap_err();
        assert!(err.message.contains("最近这一轮"), "{}", err.message);
    }

    #[test]
    fn a_fixed_part_that_fills_the_budget_on_its_own_is_reported() {
        let mut req = request(vec![system("提示词")]);
        req.tools.push(ToolDef {
            name: "big".to_string(),
            description: "x".repeat(3_000).to_string(),
            parameters: json!({}),
        });
        let total = whole(&req);
        let err = fit(&req, &room(500)).unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(
            err.message.contains("系统提示和工具定义"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains(&format!("大约 {total} tokens")),
            "{}",
            err.message
        );
    }
}
