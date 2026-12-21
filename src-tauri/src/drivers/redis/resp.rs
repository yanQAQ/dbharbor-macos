//! 纯 Rust 异步 RESP2 编解码器与安全命令行分词器（零 `unsafe`）。
//!
//! 所有发往 Redis 的命令均编码为二进制安全的 RESP2 Array（`*N\r\n$len\r\n<bytes>\r\n…`），
//! 绝不拼接文本命令，杜绝 `\r\n` 协议注入。解码器对整帧累计字节数、整帧节点数、
//! 单行长、单 Bulk 体积与嵌套深度均设硬上限，且 Bulk 采用分块读取而非预先分配声明长度，
//! 防止异常服务端通过恶意头触发 OOM 或打穿栈。

use std::{future::Future, io, pin::Pin};

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

use crate::error::{AppError, ErrorCode};

/// 单行响应上限（1 MiB）：SimpleString / Error / Integer / 长度头都不会合法地超过这个值。
const MAX_LINE_BYTES: usize = 1024 * 1024;
/// 整帧与单个 Bulk String 累计上限（32 MiB）。
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// 整帧与单个 Array 累计节点数上限。
const MAX_FRAME_NODES: usize = 200_000;
/// Bulk 读取初始预分配上限（64 KiB），防对端虚报大长度后断线造成瞬时大内存分配。
const BULK_PREALLOC_CAP: usize = 64 * 1024;
/// 嵌套数组最大递归深度。
const MAX_RESP_DEPTH: usize = 32;
/// 控制台单条命令最大字符数。
pub const MAX_COMMAND_CHARS: usize = 65_536;
/// 控制台单条命令最大参数个数。
pub const MAX_COMMAND_ARGS: usize = 1_024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RespValue {
    Simple(String),
    Error(String),
    Integer(i64),
    Bulk(Vec<u8>),
    Null,
    Array(Vec<RespValue>),
}

impl RespValue {
    pub fn as_str(&self) -> Option<String> {
        match self {
            RespValue::Simple(s) => Some(s.clone()),
            RespValue::Bulk(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            RespValue::Integer(n) => Some(*n),
            RespValue::Simple(s) => s.parse().ok(),
            RespValue::Bulk(bytes) => std::str::from_utf8(bytes).ok()?.parse().ok(),
            _ => None,
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            RespValue::Simple(_) => "simple",
            RespValue::Error(_) => "error",
            RespValue::Integer(_) => "integer",
            RespValue::Bulk(_) => "bulk",
            RespValue::Null => "null",
            RespValue::Array(_) => "array",
        }
    }
}

/// 单帧 RESP2 解码的累计资源预算，防止大数组或深嵌套把多个合法子节点累加到 OOM。
struct RespBudget {
    remaining_bytes: usize,
    remaining_nodes: usize,
}

impl RespBudget {
    fn new() -> Self {
        Self {
            remaining_bytes: MAX_FRAME_BYTES,
            remaining_nodes: MAX_FRAME_NODES,
        }
    }

    fn take_node(&mut self) -> io::Result<()> {
        if self.remaining_nodes == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Redis 响应节点总数超过上限（{MAX_FRAME_NODES} 项）"),
            ));
        }
        self.remaining_nodes -= 1;
        Ok(())
    }

    fn take_bytes(&mut self, n: usize) -> io::Result<()> {
        if n > self.remaining_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Redis 响应总大小超过上限（{} MiB）",
                    MAX_FRAME_BYTES / (1 << 20)
                ),
            ));
        }
        self.remaining_bytes -= n;
        Ok(())
    }
}

/// 将任意二进制参数数组编码为 RESP2 Array 帧。
pub fn encode_command(args: &[Vec<u8>]) -> Vec<u8> {
    let total_payload: usize = args.iter().map(|arg| arg.len() + 16).sum();
    let mut out = Vec::with_capacity(16 + total_payload);
    out.extend_from_slice(format!("*{}\r\n", args.len()).as_bytes());
    for arg in args {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg);
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// 将一组命令一次性编码为 pipeline 字节流。
pub fn encode_pipeline(commands: &[Vec<Vec<u8>>]) -> Vec<u8> {
    let mut out = Vec::new();
    for cmd in commands {
        out.extend_from_slice(&encode_command(cmd));
    }
    out
}

/// 从异步缓冲流读取一帧完整的 RESP2 响应（受整帧累计字节数、节点数与深度硬上限保护）。
pub async fn read_value<R: AsyncBufRead + Unpin + Send>(reader: &mut R) -> io::Result<RespValue> {
    let mut budget = RespBudget::new();
    read_value_depth(reader, 0, &mut budget).await
}

fn read_value_depth<'a, R: AsyncBufRead + Unpin + Send>(
    reader: &'a mut R,
    depth: usize,
    budget: &'a mut RespBudget,
) -> Pin<Box<dyn Future<Output = io::Result<RespValue>> + Send + 'a>> {
    Box::pin(async move {
        if depth > MAX_RESP_DEPTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Redis 响应嵌套过深，已中止解析",
            ));
        }
        budget.take_node()?;
        let line_cap = MAX_LINE_BYTES.min(budget.remaining_bytes.saturating_add(2));
        let line = read_crlf_line(reader, line_cap).await?;
        budget.take_bytes(line.len())?;
        let Some((&prefix, rest)) = line.split_first() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Redis 返回了空响应行",
            ));
        };
        match prefix {
            b'+' => Ok(RespValue::Simple(
                String::from_utf8_lossy(rest).into_owned(),
            )),
            b'-' => Ok(RespValue::Error(String::from_utf8_lossy(rest).into_owned())),
            b':' => {
                let text = std::str::from_utf8(rest).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "Redis 整数响应不是合法 UTF-8")
                })?;
                let value = text.parse::<i64>().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "Redis 整数响应无法解析")
                })?;
                Ok(RespValue::Integer(value))
            }
            b'$' => {
                let len = parse_resp_len(rest, "Bulk")?;
                if len == -1 {
                    return Ok(RespValue::Null);
                }
                if len < -1 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("Redis Bulk 长度非法：{len}"),
                    ));
                }
                let size = usize::try_from(len).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "Redis Bulk 长度溢出")
                })?;
                // 先扣预算再读；且不按声明长度直接分配 32 MiB，改按块增长读取
                budget.take_bytes(size)?;
                let mut buf = Vec::with_capacity(size.min(BULK_PREALLOC_CAP));
                let read_n = reader.take(size as u64).read_to_end(&mut buf).await?;
                if read_n != size {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Redis 连接在返回完整 Bulk 数据前断开",
                    ));
                }
                let mut crlf = [0u8; 2];
                reader.read_exact(&mut crlf).await?;
                if crlf != *b"\r\n" {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Redis Bulk 响应缺少 CRLF 结尾",
                    ));
                }
                Ok(RespValue::Bulk(buf))
            }
            b'*' => {
                let len = parse_resp_len(rest, "Array")?;
                if len == -1 {
                    return Ok(RespValue::Null);
                }
                if len < -1 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("Redis Array 长度非法：{len}"),
                    ));
                }
                let count = usize::try_from(len).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "Redis Array 长度溢出")
                })?;
                if count > budget.remaining_nodes {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("Redis 数组响应超过上限（{MAX_FRAME_NODES} 项）"),
                    ));
                }
                let mut items = Vec::with_capacity(count.min(1024));
                for _ in 0..count {
                    items.push(read_value_depth(reader, depth + 1, budget).await?);
                }
                Ok(RespValue::Array(items))
            }
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("无法识别的 RESP 响应前缀：0x{other:02x}"),
            )),
        }
    })
}

fn parse_resp_len(bytes: &[u8], kind: &str) -> io::Result<i64> {
    let text = std::str::from_utf8(bytes).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Redis {kind} 长度不是合法 UTF-8"),
        )
    })?;
    text.parse::<i64>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Redis {kind} 长度无法解析"),
        )
    })
}

/// 有上限地读取到 `\r\n` 为止，返回去掉 `\r\n` 后的字节内容。
async fn read_crlf_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_line: usize,
) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Redis 连接在对端返回完整响应前断开",
            ));
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if out.len() + take > max_line {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Redis 响应单行超过大小上限",
                ));
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            if out.len() < 2 || out[out.len() - 2] != b'\r' {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Redis 响应行缺少 CRLF 结尾",
                ));
            }
            out.truncate(out.len() - 2);
            return Ok(out);
        }
        let len = available.len();
        if out.len() + len > max_line {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Redis 响应单行超过大小上限",
            ));
        }
        out.extend_from_slice(available);
        reader.consume(len);
    }
}

/// 将单行 Redis 控制台命令解析为二进制参数数组。
///
/// 遵循 redis-cli 词法：空白分隔、双引号支持 `\n`/`\r`/`\t`/`\b`/`\a`/`\"`/`\\`/`\xHH` 转义
/// （拒绝 `\x00` 写入空字符）、单引号支持 `\'`/`\\` 转义；拒绝换行、NUL、未闭合引号、悬空反斜杠与空命令。
pub fn parse_command_line(input: &str) -> Result<Vec<Vec<u8>>, AppError> {
    let validation = |msg: &str| AppError::new(ErrorCode::Validation, msg.to_string());
    if input.chars().count() > MAX_COMMAND_CHARS {
        return Err(validation("Redis 命令过长（最多 65536 个字符）"));
    }
    if input.contains('\0') {
        return Err(validation("Redis 命令不能包含空字符"));
    }
    if input.contains('\n') || input.contains('\r') {
        return Err(validation("控制台一次只能执行一条命令，请不要包含换行符"));
    }
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut args: Vec<Vec<u8>> = Vec::new();

    while i < bytes.len() {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if args.len() >= MAX_COMMAND_ARGS {
            return Err(validation("Redis 命令参数过多（最多 1024 个）"));
        }
        let mut token = Vec::new();
        match bytes[i] {
            b'"' => {
                i += 1;
                let mut closed = false;
                while i < bytes.len() {
                    match bytes[i] {
                        b'"' => {
                            i += 1;
                            closed = true;
                            break;
                        }
                        b'\\' => {
                            i += 1;
                            if i >= bytes.len() {
                                return Err(validation("双引号内存在未完成的转义符"));
                            }
                            match bytes[i] {
                                b'n' => {
                                    token.push(b'\n');
                                    i += 1;
                                }
                                b'r' => {
                                    token.push(b'\r');
                                    i += 1;
                                }
                                b't' => {
                                    token.push(b'\t');
                                    i += 1;
                                }
                                b'b' => {
                                    token.push(0x08);
                                    i += 1;
                                }
                                b'a' => {
                                    token.push(0x07);
                                    i += 1;
                                }
                                b'"' => {
                                    token.push(b'"');
                                    i += 1;
                                }
                                b'\\' => {
                                    token.push(b'\\');
                                    i += 1;
                                }
                                b'x' => {
                                    if i + 2 >= bytes.len() {
                                        return Err(validation(
                                            "双引号内的 \\x 十六进制转义不完整",
                                        ));
                                    }
                                    let hi = hex_nibble(bytes[i + 1]);
                                    let lo = hex_nibble(bytes[i + 2]);
                                    match (hi, lo) {
                                        (Some(h), Some(l)) => {
                                            let decoded = (h << 4) | l;
                                            if decoded == 0 {
                                                return Err(validation(
                                                    "Redis 命令不能通过 \\x00 写入空字符",
                                                ));
                                            }
                                            token.push(decoded);
                                            i += 3;
                                        }
                                        _ => {
                                            return Err(validation(
                                                "双引号内的 \\x 后面必须是两位十六进制字符",
                                            ));
                                        }
                                    }
                                }
                                other => {
                                    token.push(other);
                                    i += 1;
                                }
                            }
                        }
                        other => {
                            token.push(other);
                            i += 1;
                        }
                    }
                }
                if !closed {
                    return Err(validation("命令里的双引号没有闭合"));
                }
                if i < bytes.len() && !matches!(bytes[i], b' ' | b'\t') {
                    return Err(validation("闭合引号后面必须留空格"));
                }
            }
            b'\'' => {
                i += 1;
                let mut closed = false;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\'' => {
                            i += 1;
                            closed = true;
                            break;
                        }
                        b'\\' if i + 1 < bytes.len() && matches!(bytes[i + 1], b'\'' | b'\\') => {
                            token.push(bytes[i + 1]);
                            i += 2;
                        }
                        other => {
                            token.push(other);
                            i += 1;
                        }
                    }
                }
                if !closed {
                    return Err(validation("命令里的单引号没有闭合"));
                }
                if i < bytes.len() && !matches!(bytes[i], b' ' | b'\t') {
                    return Err(validation("闭合引号后面必须留空格"));
                }
            }
            _ => {
                while i < bytes.len() && !matches!(bytes[i], b' ' | b'\t') {
                    if matches!(bytes[i], b'"' | b'\'') {
                        return Err(validation("参数中间不能直接夹杂引号，请用引号包裹整个参数"));
                    }
                    token.push(bytes[i]);
                    i += 1;
                }
            }
        }
        args.push(token);
    }

    if args.is_empty() {
        return Err(validation("请输入要执行的 Redis 命令"));
    }
    Ok(args)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 将任意字节安全格式化为适合给人阅读的单行文本（UTF-8 原样，控制字符与非 UTF-8 写成 `\xHH`）。
pub fn format_bytes_preview(bytes: &[u8], max_chars: usize) -> String {
    let mut out = String::new();
    let mut chars = 0usize;
    match std::str::from_utf8(bytes) {
        Ok(text) => {
            for ch in text.chars() {
                if chars >= max_chars {
                    out.push('…');
                    return out;
                }
                match ch {
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
                    c => out.push(c),
                }
                chars += 1;
            }
        }
        Err(_) => {
            for &b in bytes {
                if chars >= max_chars {
                    out.push('…');
                    return out;
                }
                if (0x20..=0x7e).contains(&b) {
                    out.push(b as char);
                } else {
                    out.push_str(&format!("\\x{b:02x}"));
                }
                chars += 1;
            }
        }
    }
    out
}

/// 将字节渲染成命令行参数展示写法（单趟转义，避免双重转义导致不同载荷在卡片与审计里碰撞）。
pub fn format_arg_display(arg: &[u8], max_chars: usize) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    let needs_quote = std::str::from_utf8(arg).is_err()
        || arg
            .iter()
            .any(|&b| b <= 0x20 || b == 0x7f || matches!(b, b'"' | b'\'' | b'\\'));
    if !needs_quote {
        let text = std::str::from_utf8(arg).unwrap_or_default();
        if text.chars().count() <= max_chars {
            return text.to_string();
        }
        let clipped: String = text.chars().take(max_chars).collect();
        return format!("{clipped}…");
    }
    let mut out = String::from("\"");
    let mut count = 0usize;
    match std::str::from_utf8(arg) {
        Ok(text) => {
            for ch in text.chars() {
                if count >= max_chars {
                    out.push('…');
                    break;
                }
                match ch {
                    '\\' => out.push_str("\\\\"),
                    '"' => out.push_str("\\\""),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
                    c => out.push(c),
                }
                count += 1;
            }
        }
        Err(_) => {
            for &b in arg {
                if count >= max_chars {
                    out.push('…');
                    break;
                }
                match b {
                    b'\\' => out.push_str("\\\\"),
                    b'"' => out.push_str("\\\""),
                    b'\n' => out.push_str("\\n"),
                    b'\r' => out.push_str("\\r"),
                    b'\t' => out.push_str("\\t"),
                    0x20..=0x7e => out.push(b as char),
                    _ => out.push_str(&format!("\\x{b:02x}")),
                }
                count += 1;
            }
        }
    }
    out.push('"');
    out
}

/// 将 RESP 响应格式化成适合控制台展示的文本（O(N) 增量计数，带总字符数上限）。
pub fn format_resp(value: &RespValue, max_chars: usize) -> String {
    let mut out = String::new();
    let mut written = 0usize;
    let mut truncated = false;
    render_resp(value, 0, max_chars, &mut out, &mut written, &mut truncated);
    if truncated {
        out.push_str("\n…（输出已截断）");
    }
    out
}

fn push_bounded(
    out: &mut String,
    text: &str,
    max_chars: usize,
    written: &mut usize,
    truncated: &mut bool,
) {
    if *truncated {
        return;
    }
    if *written >= max_chars {
        *truncated = true;
        return;
    }
    let avail = max_chars - *written;
    let mut added = 0usize;
    for ch in text.chars() {
        if added >= avail {
            *truncated = true;
            break;
        }
        out.push(ch);
        added += 1;
    }
    *written += added;
}

fn render_resp(
    value: &RespValue,
    indent: usize,
    max_chars: usize,
    out: &mut String,
    written: &mut usize,
    truncated: &mut bool,
) {
    if *truncated {
        return;
    }
    match value {
        RespValue::Simple(s) => push_bounded(out, s, max_chars, written, truncated),
        RespValue::Error(e) => {
            push_bounded(out, &format!("(error) {e}"), max_chars, written, truncated)
        }
        RespValue::Integer(n) => push_bounded(
            out,
            &format!("(integer) {n}"),
            max_chars,
            written,
            truncated,
        ),
        RespValue::Null => push_bounded(out, "(nil)", max_chars, written, truncated),
        RespValue::Bulk(bytes) => {
            let text = match std::str::from_utf8(bytes) {
                Ok(s) => s.to_string(),
                Err(_) => format!(
                    "(binary {} bytes) {}",
                    bytes.len(),
                    format_bytes_preview(bytes, 256)
                ),
            };
            push_bounded(out, &text, max_chars, written, truncated);
        }
        RespValue::Array(items) => {
            if items.is_empty() {
                push_bounded(out, "(empty array)", max_chars, written, truncated);
                return;
            }
            let pad = "  ".repeat(indent);
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    push_bounded(out, "\n", max_chars, written, truncated);
                    push_bounded(out, &pad, max_chars, written, truncated);
                }
                push_bounded(
                    out,
                    &format!("{}) ", idx + 1),
                    max_chars,
                    written,
                    truncated,
                );
                render_resp(item, indent + 1, max_chars, out, written, truncated);
                if *truncated {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[test]
    fn encodes_binary_safe_resp_command() {
        let encoded =
            encode_command(&[b"SET".to_vec(), b"k\r\n1".to_vec(), b"hello world".to_vec()]);
        assert_eq!(
            encoded,
            b"*3\r\n$3\r\nSET\r\n$4\r\nk\r\n1\r\n$11\r\nhello world\r\n"
        );
    }

    #[tokio::test]
    async fn decodes_all_resp2_types_enforces_frame_budget_and_avoids_prealloc_oom() {
        let payload = concat!(
            "+OK\r\n",
            "-ERR bad\r\n",
            ":42\r\n",
            "$-1\r\n",
            "$5\r\nhe\r\no\r\n",
            "*2\r\n$3\r\nfoo\r\n:7\r\n",
            "*-1\r\n",
        )
        .as_bytes();
        let mut reader = BufReader::new(payload);
        assert_eq!(
            read_value(&mut reader).await.unwrap(),
            RespValue::Simple("OK".into())
        );
        assert_eq!(
            read_value(&mut reader).await.unwrap(),
            RespValue::Error("ERR bad".into())
        );
        assert_eq!(
            read_value(&mut reader).await.unwrap(),
            RespValue::Integer(42)
        );
        assert_eq!(read_value(&mut reader).await.unwrap(), RespValue::Null);
        assert_eq!(
            read_value(&mut reader).await.unwrap(),
            RespValue::Bulk(b"he\r\no".to_vec())
        );
        assert_eq!(
            read_value(&mut reader).await.unwrap(),
            RespValue::Array(vec![
                RespValue::Bulk(b"foo".to_vec()),
                RespValue::Integer(7)
            ])
        );
        assert_eq!(read_value(&mut reader).await.unwrap(), RespValue::Null);

        // 非法长度 / 超过预算 / 虚假大长度断流 / 超过深度 / 缺 CRLF 都必须安全失败
        let mut bad_len = BufReader::new(&b"$-2\r\n"[..]);
        assert!(read_value(&mut bad_len).await.is_err());

        let mut huge_bulk = BufReader::new(&b"$999999999\r\n"[..]);
        assert!(read_value(&mut huge_bulk).await.is_err());

        // 虚报 30 MiB 后立即 EOF：在 32 MiB 预算内但只分块读，不会预先分配 30 MiB，且返回 UnexpectedEof
        let mut fake_30m = BufReader::new(&b"$30000000\r\nhi"[..]);
        let err = read_value(&mut fake_30m).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        // 整帧累计预算拦截：两个各 20 MiB 的 Bulk 组合超过 32 MiB 整帧预算
        let mut over_budget = Vec::new();
        over_budget.extend_from_slice(b"*2\r\n$20000000\r\n");
        over_budget.resize(over_budget.len() + 20_000_000, b'a');
        over_budget.extend_from_slice(b"\r\n$20000000\r\n");
        let mut over = BufReader::new(over_budget.as_slice());
        assert_eq!(
            read_value(&mut over).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let mut deep_bytes = Vec::new();
        for _ in 0..=MAX_RESP_DEPTH + 1 {
            deep_bytes.extend_from_slice(b"*1\r\n");
        }
        deep_bytes.extend_from_slice(b":1\r\n");
        let mut deep = BufReader::new(deep_bytes.as_slice());
        assert!(read_value(&mut deep).await.is_err());

        let mut bad_crlf = BufReader::new(&b"+OK\n"[..]);
        assert!(read_value(&mut bad_crlf).await.is_err());
    }

    #[test]
    fn command_line_parser_handles_quotes_escapes_and_rejects_bad_syntax() {
        assert_eq!(
            parse_command_line(r#"SET "user:1" "hello \"world\"\n\x41""#).unwrap(),
            vec![
                b"SET".to_vec(),
                b"user:1".to_vec(),
                b"hello \"world\"\nA".to_vec(),
            ]
        );
        assert_eq!(
            parse_command_line(r#"HSET 'my key' 'it\'s' 'val\\1'"#).unwrap(),
            vec![
                b"HSET".to_vec(),
                b"my key".to_vec(),
                b"it's".to_vec(),
                b"val\\1".to_vec(),
            ]
        );
        assert_eq!(
            parse_command_line(r#"SET empty """#).unwrap(),
            vec![b"SET".to_vec(), b"empty".to_vec(), Vec::new()]
        );

        for bad in [
            "",
            "   \t  ",
            "SET a\nDEL b",
            "SET a\r\nDEL b",
            "SET a\0b",
            r#"SET "k" "\x00""#,
            r#"SET "unterminated"#,
            "SET 'unterminated",
            r#"SET "a"b"#,
            r#"SET foo"bar""#,
            r#"SET "\x4""#,
            r#"SET "\xZZ""#,
        ] {
            assert!(parse_command_line(bad).is_err(), "应当拒绝：{bad:?}");
        }
    }

    #[test]
    fn format_arg_display_distinguishes_newlines_from_literal_backslashes() {
        // M1 回归：真实换行与字面量 `\n` 绝不能渲染成同一串
        let newline = format_arg_display(b"a\nb", 160);
        let literal = format_arg_display(br"a\nb", 160);
        assert_eq!(newline, r#""a\nb""#);
        assert_eq!(literal, r#""a\\nb""#);
        assert_ne!(newline, literal);
        assert_eq!(format_arg_display(&[0xff, b'x'], 160), r#""\xffx""#);
    }

    #[test]
    fn format_resp_stays_fast_and_bounded_on_large_arrays() {
        let items: Vec<RespValue> = (0..15_000)
            .map(|i| RespValue::Bulk(format!("v{i}").into_bytes()))
            .collect();
        let text = format_resp(&RespValue::Array(items), 1024);
        assert!(text.contains("输出已截断"));
        assert!(text.chars().count() < 1100);
    }
}
