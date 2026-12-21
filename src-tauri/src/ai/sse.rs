//! Server-Sent Events 的增量解析。OpenAI、Anthropic、Gemini（`alt=sse`）的流式响应都是这个格式，
//! 各自的适配器只管解释每一条事件的 `data`。
//!
//! 按规范实现：一行一个字段（`event:`、`data:`、`id:`、`retry:`），冒号后紧跟的一个空格不算内容；
//! 空行表示一个事件结束；以冒号开头的行是注释；没有 `data` 的事件不派发；多行 `data` 用换行拼起来。
//! 换行可以是 `\n`、`\r\n` 或单独的 `\r`，而且它们可能被切在两段字节之间。

/// 一个事件。`event` 没写时为空（OpenAI 只发 `data:`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SseError {
    /// 一个事件大到超出上限：多半不是 SSE，或者对端在捣乱。
    TooLarge,
}

impl From<SseError> for crate::error::AppError {
    fn from(_: SseError) -> Self {
        Self::new(
            crate::error::ErrorCode::ProviderResponse,
            "渠道的流式响应里有一个事件太大了，已经停止读取",
        )
    }
}

pub struct SseParser {
    buffer: Vec<u8>,
    event: Option<String>,
    data_lines: Vec<String>,
    /// 一个事件（从上一个空行算起）最多占这么多字节，没凑齐一行的残余也算在内。
    max_event_bytes: usize,
    event_bytes: usize,
    /// 缓冲里从开头数这么多字节里确定没有行结束符。下次从这儿接着找，每个字节只看一次：
    /// 一行很长、分很多段到达时，不会每来一段就从头再扫一遍。
    scanned: usize,
}

impl SseParser {
    pub fn new(max_event_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            event: None,
            data_lines: Vec::new(),
            max_event_bytes,
            event_bytes: 0,
            scanned: 0,
        }
    }

    /// 喂进一段字节，返回这期间凑齐的事件。
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, SseError> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut consumed = 0;
        let mut from = self.scanned;
        loop {
            let Some((line_len, terminator)) = find_line(&self.buffer[from..]) else {
                // 剩下的都看过了，里面没有行结束符。结尾上孤零零的一个 `\r` 不好说（可能是在等 `\n`），
                // 不算看过了，下一段来了再看它
                let dangling_cr = usize::from(self.buffer.last() == Some(&b'\r'));
                self.scanned = self.buffer.len() - consumed - dangling_cr;
                break;
            };
            let line = &self.buffer[consumed..from + line_len];
            if line.is_empty() {
                if let Some(event) = self.dispatch() {
                    events.push(event);
                }
                self.event_bytes = 0;
            } else if line[0] == b':' {
                // 注释行（常用来保活），跳过
            } else {
                let (name, value) = split_field(line);
                match name {
                    b"data" => self
                        .data_lines
                        .push(String::from_utf8_lossy(value).into_owned()),
                    b"event" => self.event = Some(String::from_utf8_lossy(value).into_owned()),
                    // `id` 与 `retry` 用不上
                    _ => {}
                }
            }
            self.event_bytes += line_len + terminator;
            if self.event_bytes > self.max_event_bytes {
                return Err(self.reset());
            }
            consumed = from + line_len + terminator;
            from = consumed;
        }
        // 没凑齐一行的残余也有上限：对端一直不发换行时不能无止境地攒下去
        if self.buffer.len() - consumed > self.max_event_bytes {
            return Err(self.reset());
        }
        // 把已经处理过的字节挪掉，没凑齐一行的留在缓冲里
        self.buffer.drain(..consumed);
        Ok(events)
    }

    /// 流结束时调用：最后一条事件的后面常常没有空行（对端发完就关了连接）。
    pub fn finish(&mut self) -> Result<Vec<SseEvent>, SseError> {
        let mut events = Vec::new();
        // 残留的最后一行没有换行符收尾：补一个，按普通的一行处理
        // （结尾是半截 `\r\n` 的 `\r` 时，补上的 `\n` 正好把它凑成一组）
        if !self.buffer.is_empty() {
            events.extend(self.feed(b"\n")?);
        }
        if let Some(event) = self.dispatch() {
            events.push(event);
        }
        Ok(events)
    }

    fn reset(&mut self) -> SseError {
        self.buffer.clear();
        self.scanned = 0;
        self.event = None;
        self.data_lines.clear();
        self.event_bytes = 0;
        SseError::TooLarge
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        // event 名只属于这一个事件，有没有 data 都要清掉；没有 data 的事件不派发
        let event = self.event.take();
        if self.data_lines.is_empty() {
            return None;
        }
        Some(SseEvent {
            event,
            data: std::mem::take(&mut self.data_lines).join("\n"),
        })
    }
}

/// 从 `bytes` 开头找一行：返回（行的长度，行结束符的长度）。行还没到齐时返回 `None`。
fn find_line(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'\n' => return Some((at, 1)),
            // 单独的 `\r` 也算换行；但它后面可能还跟着 `\n`，要等下一个字节到了再定
            b'\r' if at + 1 == bytes.len() => return None,
            b'\r' => return Some((at, if bytes[at + 1] == b'\n' { 2 } else { 1 })),
            _ => at += 1,
        }
    }
    None
}

/// 把一行拆成字段名和值：冒号后紧跟的一个空格不算内容，没有冒号的行整行是字段名。
fn split_field(line: &[u8]) -> (&[u8], &[u8]) {
    let Some(colon) = line.iter().position(|b| *b == b':') else {
        return (line, &[]);
    };
    let mut value = &line[colon + 1..];
    if value.first() == Some(&b' ') {
        value = &value[1..];
    }
    (&line[..colon], value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(chunks: &[&[u8]]) -> Vec<SseEvent> {
        let mut parser = SseParser::new(64 * 1024);
        let mut events = Vec::new();
        for chunk in chunks {
            events.extend(parser.feed(chunk).unwrap());
        }
        events.extend(parser.finish().unwrap());
        events
    }

    fn parse_text(chunks: &[&str]) -> Vec<SseEvent> {
        parse(
            &chunks
                .iter()
                .map(|chunk| chunk.as_bytes())
                .collect::<Vec<_>>(),
        )
    }

    fn event(name: Option<&str>, data: &str) -> SseEvent {
        SseEvent {
            event: name.map(str::to_string),
            data: data.to_string(),
        }
    }

    #[test]
    fn events_are_split_on_blank_lines() {
        let body = "data: {\"a\":1}\n\ndata: {\"a\":2}\n\n";
        assert_eq!(
            parse_text(&[body]),
            [event(None, "{\"a\":1}"), event(None, "{\"a\":2}")]
        );
        // 多出来的空行不产生空事件
        assert_eq!(parse_text(&["\n\n\n"]), []);
        assert_eq!(parse_text(&[""]), []);
    }

    #[test]
    fn line_endings_may_be_lf_crlf_or_bare_cr() {
        for eol in ["\n", "\r\n", "\r"] {
            let body = format!("data: one{eol}{eol}data: two{eol}{eol}");
            assert_eq!(
                parse_text(&[&body]),
                [event(None, "one"), event(None, "two")],
                "{eol:?}"
            );
            // 混用也行（`\r\n` 算一个换行，不是两个）
            let mixed = "data: one\r\n\r\ndata: two\n\r";
            assert_eq!(
                parse_text(&[mixed]),
                [event(None, "one"), event(None, "two")],
                "{eol:?}"
            );
        }
    }

    #[test]
    fn every_way_of_splitting_the_bytes_yields_the_same_events() {
        // 换行符、多字节字符都可能被切在两段之间：逐字节喂进去的结果必须和一次喂完相同
        let body = "event: message\r\nid: 7\r\ndata: {\"text\":\"你好 🚀\"}\r\ndata: 第二行\r\n\r\n: keep-alive\n\ndata: [DONE]\n\n";
        let whole = parse_text(&[body]);
        assert_eq!(
            whole,
            [
                event(Some("message"), "{\"text\":\"你好 🚀\"}\n第二行"),
                event(None, "[DONE]"),
            ]
        );
        for cut in 1..body.len() {
            if !body.is_char_boundary(cut) {
                continue;
            }
            let (a, b) = body.split_at(cut);
            assert_eq!(parse_text(&[a, b]), whole, "cut at {cut}");
        }
        let byte_by_byte: Vec<&[u8]> = (0..body.len())
            .map(|at| &body.as_bytes()[at..at + 1])
            .collect();
        assert_eq!(parse(&byte_by_byte), whole);
    }

    #[test]
    fn field_values_follow_the_spec() {
        // 冒号后紧跟的一个空格不算内容；没有空格、或者有两个空格时原样保留
        assert_eq!(parse_text(&["data: a\n\n"]), [event(None, "a")]);
        assert_eq!(parse_text(&["data:a\n\n"]), [event(None, "a")]);
        assert_eq!(parse_text(&["data:  a\n\n"]), [event(None, " a")]);
        assert_eq!(parse_text(&["data:\n\n"]), [event(None, "")]);
        // 字段名区分大小写：`Data` 不是 data
        assert_eq!(parse_text(&["Data: x\n\n"]), []);
        // 没有冒号的行，整行是字段名、值为空
        assert_eq!(parse_text(&["data\n\n"]), [event(None, "")]);
        // 只带 event、没有 data 的事件不派发，也不会把 event 名留给后面的事件
        assert_eq!(
            parse_text(&["event: ping\n\ndata: x\n\n"]),
            [event(None, "x")]
        );
        // 注释行跳过
        assert_eq!(parse_text(&[": comment\ndata: x\n\n"]), [event(None, "x")]);
        // `id:`、`retry:` 不产生 data
        assert_eq!(parse_text(&["id: 3\nretry: 100\n\n"]), []);
        // 冒号出现在值里没问题
        assert_eq!(
            parse_text(&["data: {\"time\":\"12:30\"}\n\n"]),
            [event(None, "{\"time\":\"12:30\"}")]
        );
    }

    #[test]
    fn the_last_event_is_delivered_even_without_a_trailing_blank_line() {
        let mut parser = SseParser::new(1024);
        // 第一条已经凑齐；第二条还差一个空行，要到流结束时才交出来
        assert_eq!(
            parser.feed(b"data: a\n\ndata: b").unwrap(),
            [event(None, "a")]
        );
        assert_eq!(parser.finish().unwrap(), [event(None, "b")]);
        // 再调一次不会重复交出同一条
        assert_eq!(parser.finish().unwrap(), []);

        // 结尾是半截换行（单独的 `\r`）也要收尾
        let mut parser = SseParser::new(1024);
        parser.feed(b"data: c\n\ndata: d\n\r").unwrap();
        assert_eq!(parser.finish().unwrap(), [event(None, "d")]);

        // 没有任何残留时什么都不交出来
        let mut parser = SseParser::new(1024);
        parser.feed(b"data: e\n\n").unwrap();
        assert_eq!(parser.finish().unwrap(), []);

        // 只有一行注释收尾：没有 data，不派发
        let mut parser = SseParser::new(1024);
        parser.feed(b"data: f\n\n: comment").unwrap();
        assert_eq!(parser.finish().unwrap(), []);

        // 最后一个事件带着 event 名
        let mut parser = SseParser::new(1024);
        parser.feed(b"event: done\ndata: g").unwrap();
        assert_eq!(parser.finish().unwrap(), [event(Some("done"), "g")]);
    }

    /// 一行很长、分成很多小段到达：每一段接着上一段找行结束符，事件照样凑得齐。
    #[test]
    fn a_long_line_arriving_in_many_small_pieces_is_stitched_correctly() {
        let mut parser = SseParser::new(8 << 20);
        let data = "长".repeat(400_000);
        let event = format!("event: message\ndata: {data}\n\n");
        let bytes = event.as_bytes();
        let mut events = Vec::new();
        // 按字节切成小段，故意把多字节字符也切开
        for piece in bytes.chunks(3_000) {
            events.extend(parser.feed(piece).unwrap());
        }
        assert_eq!(
            events,
            [SseEvent {
                event: Some("message".to_string()),
                data,
            }]
        );
        assert!(parser.feed(b"data: after\n\n").unwrap().len() == 1);
    }

    #[test]
    fn oversized_events_are_refused_instead_of_buffered_forever() {
        let mut parser = SseParser::new(64);
        assert_eq!(
            parser.feed(b"data: short\n\n").unwrap(),
            [event(None, "short")]
        );
        // 一行一直不来换行，超出上限就报错
        let err = parser.feed(&[b'x'; 200]).unwrap_err();
        assert_eq!(err, SseError::TooLarge);
        // 出错之后缓冲已经清空，解析器还能继续用
        assert_eq!(
            parser.feed(b"data: again\n\n").unwrap(),
            [event(None, "again")]
        );

        // 很多短行堆成一个超大的事件，同样拒绝
        let mut parser = SseParser::new(64);
        let err = parser.feed(&b"data: x\n".repeat(40)).unwrap_err();
        assert_eq!(err, SseError::TooLarge);
        assert_eq!(parser.finish().unwrap(), []);

        // 一段很大的字节里有很多小事件：不算超限
        let mut parser = SseParser::new(64);
        let mut body = Vec::new();
        for i in 0..10_000 {
            body.extend_from_slice(format!("data: {i}\n\n").as_bytes());
        }
        assert_eq!(parser.feed(&body).unwrap().len(), 10_000);
    }
}
