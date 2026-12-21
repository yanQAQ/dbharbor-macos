//! 把一段 SQL 文本按语句拆开，只解析、不执行。
//!
//! SQL 编辑器要"执行当前语句""逐条执行整段脚本"，需要知道每句在原文里的起止位置，并且把
//! **用户写的那一句原文**原样交给闸门（`safety_run_sql`）。`analyze` 对多句脚本给不出位置：
//! 它交还的每句文本是解析器重新生成的，注释和原始排版都没了。
//!
//! 这里不做任何新的判断，只负责找边界：
//!
//! 1. 先用 `analyze` 看整段：解析器认为只有一句（或者整段都处理不了）时，整段就是一句；
//! 2. 多句时按方言分词，在顶层的分号处切开——字符串、注释、`$$ 函数体 $$` 里的分号都是
//!    单个词元的一部分，不会被当成语句的结尾；`CREATE … BEGIN … END` 这类带语句体的定义
//!    （SQLite 的触发器、MySQL / MariaDB 的存储过程）整体算一句；
//! 3. 切出来的每一片再单独交给 `analyze` 复核：必须恰好是一句，片数必须与解析器数出来的一致。
//!    对不上就报错，不猜。
//!
//! 所以拆分器出错的最坏结果是"拒绝执行"，不会把两句话并成一句、也不会把一句切成两半送去执行：
//! 真正执行的每一句都会被闸门按原文重新解析和分级。

use std::iter::Peekable;

use serde::Serialize;
use sqlparser::tokenizer::{Location, Token, TokenWithSpan, Tokenizer};

use super::{analyze, parser_dialect, refused, Analyzed, Script};
use crate::{
    drivers::Dialect,
    error::{AppError, ErrorCode},
};

/// 拆出来的一句：它在原文里的位置，加上这一句单独分析的结论（字段平铺在后端 `Analyzed` 的形状上）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Part {
    /// 在原文里的起点（含），按 UTF-16 码元计，与 JavaScript 字符串的下标一致。
    pub start: usize,
    /// 终点（不含）：到这一句最后一个词元为止，不含结尾的分号。
    pub end: usize,
    #[serde(flatten)]
    pub analyzed: Analyzed,
}

/// 结论的字段（`level`、`refused`、`verb`……）直接从这一句上取。
impl std::ops::Deref for Part {
    type Target = Analyzed;

    fn deref(&self) -> &Analyzed {
        &self.analyzed
    }
}

/// 拆不开时的说明。
const CANNOT_SPLIT: &str =
    "这段脚本没法按语句可靠地拆开：请选中要执行的那一句再执行，或者把每句存成单独的脚本";
/// 一片里不止一句（拆分器把两句并成了一片）时，这一片的结论。
const NOT_ONE_STATEMENT: &str = "这一段没法按语句拆开，不执行";

/// 把一段 SQL 文本按语句拆开。空文本、只有注释或分号的文本得到空列表。
///
/// 每句的结论只用于界面提示（标出写语句、显示拒绝原因），执行时闸门会按原文重新分析。
pub fn split(dialect: Dialect, sql: &str) -> Result<Vec<Part>, AppError> {
    let script = analyze(dialect, sql);
    let Some(only) = script.statements.first() else {
        return Ok(Vec::new());
    };
    // 太长、词元太多、嵌套太深：整段都不处理，不必再拆
    if script.statements.len() == 1
        && only.verb == "无法解析"
        && !only
            .reasons
            .iter()
            .any(|reason| reason.contains("无法解析"))
    {
        return Ok(vec![whole(only.clone(), sql)]);
    }
    let parts = match locate(dialect, sql) {
        Ok(parts) => parts,
        // 连词元都分不出来（字符串没闭合之类）：整段当成一句，结论以整段的分析为准
        Err(()) => return Ok(vec![whole(only.clone(), sql)]),
    };
    reconcile(&script, parts)
}

/// 整段当成一句。
fn whole(analyzed: Analyzed, sql: &str) -> Part {
    Part {
        start: 0,
        end: sql.encode_utf16().count(),
        analyzed,
    }
}

/// 按位置切出来的片数必须与解析器数出来的句数一致，否则不猜。
/// 例外是整段本身就解析失败：这时逐片给出各自的结论（哪一句坏了就标哪一句），
/// 反正整段交给闸门也是被拒绝。
fn reconcile(script: &Script, parts: Vec<Part>) -> Result<Vec<Part>, AppError> {
    if parts.len() == script.statements.len() || script.refused().is_some() {
        return Ok(parts);
    }
    Err(AppError::new(ErrorCode::Validation, CANNOT_SPLIT))
}

/// 分词并找出每一句在原文里的起止位置；分不出位置时返回 `Err(())`。
fn locate(dialect: Dialect, sql: &str) -> Result<Vec<Part>, ()> {
    let tokens = Tokenizer::new(parser_dialect(dialect).as_ref(), sql)
        .tokenize_with_location()
        .map_err(|_| ())?;
    let mut cursor = Cursor::new(sql);
    let mut parts = Vec::new();
    for (from, to) in boundaries(dialect, &tokens) {
        cursor.advance_to(from.line, from.column);
        let start = cursor.utf16;
        let begin = cursor.byte;
        cursor.advance_to(to.line, to.column);
        let text = &sql[begin..cursor.byte];
        parts.push(Part {
            start,
            end: cursor.utf16,
            analyzed: piece(dialect, text),
        });
    }
    Ok(parts)
}

/// 一片原文的结论：恰好是一句，就是这一句的；不止一句（或者一句都不是）标成不执行，不去猜。
fn piece(dialect: Dialect, text: &str) -> Analyzed {
    match analyze(dialect, text).statements.as_slice() {
        [one] => one.clone(),
        _ => refused(text, NOT_ONE_STATEMENT, Vec::new())
            .statements
            .remove(0),
    }
}

/// 一句的起点与终点（终点不含结尾的分号）。
type Boundaries = Vec<(Location, Location)>;

/// 顶层分号把词元流分成一句一句。分号只在括号、语句体之外才算数。
fn boundaries(dialect: Dialect, tokens: &[TokenWithSpan]) -> Boundaries {
    let mut out: Boundaries = Vec::new();
    // 当前这一句：第一个词元的位置，最后一个词元之后的位置
    let mut start: Option<Location> = None;
    let mut end: Option<Location> = None;
    let mut parens = 0usize;
    let mut blocks = 0usize;
    // 当前语句以 CREATE 开头：里面可能有 BEGIN … END 的语句体
    let mut definition = false;
    // 刚见到 IF：要等下一个词元才知道是 MySQL / MariaDB 的 IF 语句还是同名的函数
    let mut waiting_for_if = false;
    // 刚见到 END：下一个词元可能是 IF / LOOP / WHILE / REPEAT / CASE / TRY / CATCH（结束标记的后半截）
    let mut closing = false;
    // T-SQL 顶层 `END TRY` 后紧接 `BEGIN CATCH` 时不要在中间切分
    let mut mssql_expect_catch = false;
    let is_mssql = dialect == Dialect::Mssql;
    for (idx, token) in tokens.iter().enumerate() {
        let word = lowercase(&token.token);
        match &token.token {
            Token::Whitespace(_) => continue,
            Token::EOF => break,
            Token::SemiColon if parens == 0 && blocks == 0 && !mssql_expect_catch => {
                if let (Some(from), Some(to)) = (start, end) {
                    out.push((from, to));
                }
                start = None;
                end = None;
                definition = false;
                waiting_for_if = false;
                closing = false;
                mssql_expect_catch = false;
                continue;
            }
            _ => {}
        }
        if start.is_none() {
            start = Some(token.span.start);
            definition = word.as_deref() == Some("create");
        }
        if parens == 0 && definition {
            if closing {
                // `END IF`、`END LOOP`、`END TRY`、`END CATCH`…… 的后半截：是结束标记的一部分
                if is_mssql && word.as_deref() == Some("try") && blocks == 0 {
                    mssql_expect_catch = true;
                }
                closing = false;
            } else {
                // 上一个词是 IF：后面跟 `(...) THEN` 或不跟括号都是 IF 语句，只有 `IF(a, b, c)` 才是函数调用
                if waiting_for_if
                    && (!matches!(token.token, Token::LParen)
                        || is_parenthesized_if_then(tokens, idx))
                {
                    blocks += 1;
                }
                waiting_for_if = false;
                if let Some(name) = word.as_deref() {
                    match name {
                        "if" if !is_mssql => waiting_for_if = true,
                        // `REPEAT(str, n)` 是字符串函数，不是循环块
                        "repeat" if !is_mssql && !next_non_ws_is_lparen(tokens, idx) => blocks += 1,
                        // T-SQL `BEGIN TRAN[SACTION]` / `BEGIN DISTRIBUTED` / `BEGIN DIALOG` 不是复合块，不计入 blocks
                        "begin" => {
                            let next_word = next_non_ws_word(tokens, idx);
                            let is_mssql_non_block = is_mssql
                                && matches!(
                                    next_word.as_deref(),
                                    Some(
                                        "tran"
                                            | "transaction"
                                            | "distributed"
                                            | "dialog"
                                            | "conversation"
                                    )
                                );
                            if !is_mssql_non_block {
                                blocks += 1;
                                if mssql_expect_catch && next_word.as_deref() == Some("catch") {
                                    mssql_expect_catch = false;
                                }
                            }
                        }
                        "case" => blocks += 1,
                        "loop" | "while" if !is_mssql => blocks += 1,
                        "end" => {
                            blocks = blocks.saturating_sub(1);
                            if is_mssql {
                                let next_word = next_non_ws_word(tokens, idx);
                                closing = matches!(next_word.as_deref(), Some("try" | "catch"));
                            } else {
                                closing = true;
                            }
                        }
                        _ => {
                            if mssql_expect_catch && name != ";" {
                                mssql_expect_catch = false;
                            }
                        }
                    }
                }
            }
        } else {
            waiting_for_if = false;
            closing = false;
        }
        match token.token {
            Token::LParen | Token::LBracket => parens += 1,
            Token::RParen | Token::RBracket => parens = parens.saturating_sub(1),
            _ => {}
        }
        // 语句体或括号里的分号是这一句的一部分
        end = Some(token.span.end);
    }
    if let (Some(from), Some(to)) = (start, end) {
        out.push((from, to));
    }
    out
}

fn lowercase(token: &Token) -> Option<String> {
    match token {
        Token::Word(word) if word.quote_style.is_none() => Some(word.value.to_ascii_lowercase()),
        _ => None,
    }
}

fn next_non_ws_is_lparen(tokens: &[sqlparser::tokenizer::TokenWithSpan], idx: usize) -> bool {
    tokens
        .iter()
        .skip(idx + 1)
        .find(|t| !matches!(t.token, Token::Whitespace(_)))
        .is_some_and(|t| matches!(t.token, Token::LParen))
}

fn next_non_ws_word(tokens: &[sqlparser::tokenizer::TokenWithSpan], idx: usize) -> Option<String> {
    tokens
        .iter()
        .skip(idx + 1)
        .find(|t| !matches!(t.token, Token::Whitespace(_)))
        .and_then(|t| lowercase(&t.token))
}

fn is_parenthesized_if_then(
    tokens: &[sqlparser::tokenizer::TokenWithSpan],
    lparen_idx: usize,
) -> bool {
    let mut depth = 0usize;
    for token in tokens.iter().skip(lparen_idx) {
        match token.token {
            Token::Whitespace(_) => continue,
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    // 看紧跟在配对 `)` 之后的非空白词元是不是 `THEN`
                    let pos = tokens
                        .iter()
                        .position(|t| std::ptr::eq(t, token))
                        .unwrap_or(tokens.len());
                    return tokens
                        .iter()
                        .skip(pos + 1)
                        .find(|t| !matches!(t.token, Token::Whitespace(_)))
                        .is_some_and(|t| lowercase(&t.token).as_deref() == Some("then"));
                }
            }
            _ => {}
        }
    }
    false
}

/// 按词元给出的（行，列）在原文上前进，同时记下字节偏移与 UTF-16 码元偏移。
///
/// 分词器的列按**字符**计（从 1 开始，换行后回到 1），不是字节。词元的位置是单调递增的，
/// 所以整个文本只走一遍。
struct Cursor<'a> {
    chars: Peekable<std::str::Chars<'a>>,
    line: u64,
    column: u64,
    byte: usize,
    utf16: usize,
}

impl<'a> Cursor<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            chars: text.chars().peekable(),
            line: 1,
            column: 1,
            byte: 0,
            utf16: 0,
        }
    }

    /// 走到（行，列）。
    fn advance_to(&mut self, line: u64, column: u64) {
        while (self.line, self.column) < (line, column) {
            let Some(ch) = self.chars.next() else {
                break;
            };
            self.byte += ch.len_utf8();
            self.utf16 += ch.len_utf16();
            if ch == '\n' {
                self.line += 1;
                self.column = 1;
            } else {
                // 制表符在分词器里也只算一列
                self.column += 1;
            }
        }
    }
}

#[cfg(test)]
#[path = "split_tests.rs"]
mod tests;
