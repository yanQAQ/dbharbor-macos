//! JSON 的读取：一个对象数组（`[{…}, {…}]`），或者一个个的对象用空白隔开（NDJSON，通常一行一个）。
//!
//! 按文件的开头判断是哪一种：`[` 是数组，`{` 是一串对象。逐个对象往外给，不把整个文件读进内存。
//!
//! 值一律给出 JSON 的原文：数字是文件里写的那个写法（`12345678901234567890` 不会因为转成浮点而丢精度），
//! 嵌套的对象、数组原样给出（给 JSON 列用），字符串去掉引号和转义，`null` 是 NULL。

use std::io::BufRead;

use serde::Deserialize;

use super::{ImportProblem, MAX_COLUMNS, MAX_FIELD_BYTES, MAX_RECORD_BYTES};

/// 一条记录：它在文件里的行号，以及按出现顺序排好的（列名，值）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub line: u64,
    pub cells: Vec<(String, Option<String>)>,
}

const NOT_UTF8: &str = "有不是 UTF-8 编码的字符；请先把文件转成 UTF-8";

/// 逐个读出 JSON 对象。
pub struct JsonRows {
    reader: Box<dyn BufRead + Send>,
    chunk: Vec<u8>,
    pos: usize,
    /// 下一个要读的字节在第几行。
    line: u64,
    /// 顶层是不是一个数组。
    array: bool,
    /// 数组的 `]` 读过了。
    closed: bool,
}

impl JsonRows {
    pub fn new(reader: Box<dyn BufRead + Send>) -> Result<Self, ImportProblem> {
        let mut rows = Self {
            reader,
            chunk: Vec::new(),
            pos: 0,
            line: 1,
            array: false,
            closed: false,
        };
        let first = rows.skip_ws()?;
        match first {
            None => return Err(rows.problem("文件是空的")),
            Some(b'[') => {
                rows.take()?;
                rows.array = true;
            }
            Some(b'{') => {}
            Some(_) => {
                return Err(rows.problem("不是 JSON 文件：内容要以 `[` 或 `{` 开头"));
            }
        }
        Ok(rows)
    }

    /// 顶层是不是一个对象数组（否则是一个个用空白隔开的对象）。
    pub fn is_array(&self) -> bool {
        self.array
    }

    /// 下一个对象；读完返回 `None`。
    pub fn next(&mut self) -> Result<Option<Record>, ImportProblem> {
        if self.closed {
            return Ok(None);
        }
        match self.skip_ws()? {
            None => {
                if self.array {
                    return Err(self.problem("数组没有结束：少了 `]`"));
                }
                Ok(None)
            }
            Some(b']') if self.array => {
                self.take()?;
                self.closed = true;
                self.nothing_after()?;
                Ok(None)
            }
            Some(b'{') => {
                let record = self.object()?;
                let next = self.skip_ws()?;
                if self.array {
                    match next {
                        Some(b',') => {
                            self.take()?;
                        }
                        Some(b']') => {
                            self.take()?;
                            self.closed = true;
                            self.nothing_after()?;
                        }
                        None => return Err(self.problem("数组没有结束：少了 `]`")),
                        Some(_) => {
                            return Err(self.problem("数组里两个对象之间只能是逗号"));
                        }
                    }
                } else if next == Some(b',') {
                    // 一行一个对象时，对象之间多出来的逗号不计较
                    self.take()?;
                }
                Ok(Some(record))
            }
            Some(_) => Err(self.problem(if self.array {
                "数组里每一项都要是一个对象（`{…}`）"
            } else {
                "每一条记录都要是一个对象（`{…}`）"
            })),
        }
    }

    fn problem(&self, reason: &str) -> ImportProblem {
        ImportProblem {
            row: self.line,
            column: String::new(),
            value: None,
            reason: reason.to_string(),
        }
    }

    /// 读完当前这个对象（从 `{` 到与它配对的 `}`），交出它的原文与它所在的行号。
    fn raw_object(&mut self) -> Result<(String, u64), ImportProblem> {
        let line = self.line;
        let mut raw = Vec::new();
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        loop {
            let Some(byte) = self.take()? else {
                return Err(ImportProblem {
                    row: line,
                    column: String::new(),
                    value: None,
                    reason: "文件在一个对象读到一半时结束了".to_string(),
                });
            };
            raw.push(byte);
            // 大小的上限对字符串内部同样算：一个几百 MB 的字符串值不能等读完才报错
            if raw.len() > MAX_RECORD_BYTES {
                return Err(ImportProblem {
                    row: line,
                    column: String::new(),
                    value: None,
                    reason: format!("这一条记录太大（超过 {} MB）", MAX_RECORD_BYTES >> 20),
                });
            }
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
                continue;
            }
            match byte {
                b'"' => in_string = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => match depth.checked_sub(1) {
                    Some(0) => break,
                    Some(left) => depth = left,
                    None => {
                        return Err(ImportProblem {
                            row: line,
                            column: String::new(),
                            value: None,
                            reason: "括号对不上".to_string(),
                        });
                    }
                },
                _ => {}
            }
        }
        let text = String::from_utf8(raw).map_err(|_| ImportProblem {
            row: line,
            column: String::new(),
            value: None,
            reason: NOT_UTF8.to_string(),
        })?;
        Ok((text, line))
    }

    fn object(&mut self) -> Result<Record, ImportProblem> {
        let (raw, line) = self.raw_object()?;
        let parsed: Object = serde_json::from_str(&raw).map_err(|err| {
            let at = line + (err.line().saturating_sub(1)) as u64;
            ImportProblem {
                row: at,
                column: String::new(),
                value: None,
                reason: format!("不是合法的 JSON（第 {at} 行第 {} 列附近）", err.column()),
            }
        })?;
        if parsed.0.len() > MAX_COLUMNS {
            return Err(ImportProblem {
                row: line,
                column: String::new(),
                value: None,
                reason: format!("一条记录的列超过 {MAX_COLUMNS} 个"),
            });
        }
        let mut seen: Vec<String> = Vec::with_capacity(parsed.0.len());
        let mut cells = Vec::with_capacity(parsed.0.len());
        for (key, value) in parsed.0 {
            if seen.contains(&key) {
                return Err(ImportProblem {
                    row: line,
                    column: key.clone(),
                    value: None,
                    reason: "列名在这条记录里出现了两次".to_string(),
                });
            }
            seen.push(key.clone());
            let value = cell(value.get()).map_err(|reason| ImportProblem {
                row: line,
                column: key.clone(),
                value: None,
                reason,
            })?;
            cells.push((key, value));
        }
        Ok(Record { line, cells })
    }

    fn fill(&mut self) -> Result<bool, ImportProblem> {
        if self.pos < self.chunk.len() {
            return Ok(true);
        }
        let buffer = match self.reader.fill_buf() {
            Ok(buffer) => buffer,
            Err(err) => return Err(self.problem(&format!("读文件时出错：{err}"))),
        };
        let length = buffer.len();
        if length == 0 {
            return Ok(false);
        }
        self.chunk.clear();
        self.chunk.extend_from_slice(buffer);
        self.reader.consume(length);
        self.pos = 0;
        Ok(true)
    }

    fn peek(&mut self) -> Result<Option<u8>, ImportProblem> {
        if self.fill()? {
            Ok(self.chunk.get(self.pos).copied())
        } else {
            Ok(None)
        }
    }

    fn take(&mut self) -> Result<Option<u8>, ImportProblem> {
        let byte = self.peek()?;
        if let Some(byte) = byte {
            self.pos += 1;
            if byte == b'\n' {
                self.line += 1;
            }
        }
        Ok(byte)
    }

    /// 跳过空白，交出接下来那个字节（不取走）；文件读完了是 `None`。
    fn skip_ws(&mut self) -> Result<Option<u8>, ImportProblem> {
        loop {
            match self.peek()? {
                Some(b' ' | b'\t' | b'\n' | b'\r') => {
                    self.take()?;
                }
                other => return Ok(other),
            }
        }
    }

    /// 文件里只剩空白；还有别的内容就报错。
    fn nothing_after(&mut self) -> Result<(), ImportProblem> {
        match self.skip_ws()? {
            None => Ok(()),
            Some(_) => Err(self.problem("数组结束之后还有内容")),
        }
    }
}

/// 一个对象：键按出现的顺序，值是 JSON 的原文。
struct Object(Vec<(String, Box<serde_json::value::RawValue>)>);

impl<'de> Deserialize<'de> for Object {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visit;

        impl<'de> serde::de::Visitor<'de> for Visit {
            type Value = Object;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("一个 JSON 对象")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Object, A::Error> {
                let mut pairs = Vec::new();
                while let Some((key, value)) =
                    map.next_entry::<String, Box<serde_json::value::RawValue>>()?
                {
                    pairs.push((key, value));
                }
                Ok(Object(pairs))
            }
        }

        deserializer.deserialize_map(Visit)
    }
}

/// 一个值变成单元格：`null` 是 NULL；字符串去掉引号与转义；其余（数字、布尔、嵌套的对象与数组）给原文。
fn cell(raw: &str) -> Result<Option<String>, String> {
    let raw = raw.trim();
    if raw == "null" {
        return Ok(None);
    }
    if raw.starts_with('"') {
        return serde_json::from_str::<String>(raw)
            .map(Some)
            .map_err(|_| "字符串里的转义不对".to_string());
    }
    if raw.len() > MAX_FIELD_BYTES {
        return Err(format!(
            "有一个值超过 {} MB，太大了",
            MAX_FIELD_BYTES / (1 << 20)
        ));
    }
    Ok(Some(raw.to_string()))
}
