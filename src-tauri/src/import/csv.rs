//! CSV / TSV 的读取。
//!
//! 按 RFC 4180 的写法读：字段可以用双引号包起来，里面的引号写成两个、可以带换行；行尾是 `\n` 或 `\r\n`。
//! 逐行读、一条一条记录往外给，不把整个文件读进内存。
//!
//! NULL 与空字符串按导出时的同一个约定分开（见 `editor::export`）：不带引号的空字段是 NULL，`""` 是空字符串。

use std::io::{BufRead, Read};

use super::{MAX_COLUMNS, MAX_FIELD_BYTES};

/// 一个字段：读出来的文本，以及它在文件里带不带引号。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub text: String,
    pub quoted: bool,
}

impl Field {
    /// 这个字段的值：`None` 是 NULL。`empty_is_null` 为真时，空字符串也按 NULL 算。
    pub fn value(&self, empty_is_null: bool) -> Option<String> {
        if self.text.is_empty() && (empty_is_null || !self.quoted) {
            None
        } else {
            Some(self.text.clone())
        }
    }
}

/// 文件读不下去的一处。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsvError {
    /// 出错的记录从第几行开始（文件里的行号，从 1 起）。
    pub line: u64,
    pub reason: String,
}

const NOT_UTF8: &str = "有不是 UTF-8 编码的字符；请先把文件转成 UTF-8";

/// 分隔符的候选，按优先级排：第一行里（引号外）出现最多的那个就是它；一个都没有时按逗号。
const CANDIDATES: [u8; 4] = [b',', b'\t', b';', b'|'];

/// 文件开头的 UTF-8 BOM：Excel 另存的 CSV 常带着它，不算内容。
const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// 按第一行判断分隔符。引号里的不算。出现次数相同时取排在前的那个。
pub fn detect_delimiter(line: &[u8]) -> u8 {
    let mut counts = [0usize; CANDIDATES.len()];
    let mut quoted = false;
    for &byte in line {
        if byte == b'"' {
            quoted = !quoted;
        } else if !quoted {
            for (at, candidate) in CANDIDATES.iter().enumerate() {
                if byte == *candidate {
                    counts[at] += 1;
                }
            }
        }
    }
    let priority = CANDIDATES.len();
    counts
        .iter()
        .enumerate()
        .max_by_key(|(at, count)| (*count, priority - at))
        .map(|(at, _)| CANDIDATES[at])
        .unwrap_or(b',')
}

/// 读到一半的字段与已经读完的字段：一条记录可能跨好几行（字段里带换行），所以状态要跨行留着。
#[derive(Debug)]
struct Parser {
    state: State,
    /// 当前字段是不是以引号开头。
    quoted: bool,
    current: Vec<u8>,
    fields: Vec<Field>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// 一个字段刚开始（行首，或者分隔符之后）。
    Start,
    /// 不带引号的字段里。
    Plain,
    /// 带引号的字段里。
    Quoted,
    /// 结束引号之后。
    Closed,
}

impl Default for Parser {
    fn default() -> Self {
        Self {
            state: State::Start,
            quoted: false,
            current: Vec::new(),
            fields: Vec::new(),
        }
    }
}

impl Parser {
    /// 还没有开始读下一条记录。
    fn idle(&self) -> bool {
        self.state == State::Start && self.current.is_empty() && self.fields.is_empty()
    }

    /// 喂进一行（连同行尾的换行）。引号外遇到换行就是一条记录的结尾，返回真；之后这一行没有别的内容。
    fn feed(&mut self, line: &[u8], delimiter: u8) -> Result<bool, String> {
        let mut index = 0;
        while let Some(&byte) = line.get(index) {
            // 引号外的 `\r\n` 是一个换行；单独的 `\r` 是普通字符
            let newline = match byte {
                b'\r' if line.get(index + 1) == Some(&b'\n') => Some(true),
                b'\n' => Some(false),
                _ => None,
            };
            match self.state {
                State::Start => match byte {
                    b'"' => {
                        self.state = State::Quoted;
                        self.quoted = true;
                    }
                    _ if byte == delimiter => self.end_field()?,
                    _ if newline.is_some() => {
                        self.end_field()?;
                        return Ok(true);
                    }
                    _ => {
                        self.current.push(byte);
                        self.state = State::Plain;
                    }
                },
                State::Plain | State::Closed => match byte {
                    // `""` 是字段里的一个引号
                    b'"' if self.state == State::Closed => {
                        self.current.push(b'"');
                        self.state = State::Quoted;
                    }
                    _ if byte == delimiter => {
                        self.end_field()?;
                        self.state = State::Start;
                    }
                    _ if newline.is_some() => {
                        self.end_field()?;
                        return Ok(true);
                    }
                    _ => {
                        self.current.push(byte);
                        self.state = State::Plain;
                    }
                },
                // 引号里什么都原样留着，换行也是
                State::Quoted => match byte {
                    b'"' => self.state = State::Closed,
                    _ => {
                        self.current.push(byte);
                        if newline == Some(true) {
                            self.current.push(b'\n');
                        }
                    }
                },
            }
            index += 1 + usize::from(newline == Some(true));
        }
        Ok(false)
    }

    fn end_field(&mut self) -> Result<(), String> {
        if self.current.len() > MAX_FIELD_BYTES {
            return Err(format!(
                "有一个字段超过 {} MB，太大了",
                MAX_FIELD_BYTES / (1 << 20)
            ));
        }
        if self.fields.len() >= MAX_COLUMNS {
            return Err(format!("一条记录的字段超过 {MAX_COLUMNS} 个"));
        }
        let bytes = std::mem::take(&mut self.current);
        let text = String::from_utf8(bytes).map_err(|_| NOT_UTF8.to_string())?;
        self.fields.push(Field {
            text,
            quoted: self.quoted,
        });
        self.quoted = false;
        Ok(())
    }

    /// 取走刚读完的一条记录。
    fn take(&mut self) -> Vec<Field> {
        self.state = State::Start;
        self.quoted = false;
        std::mem::take(&mut self.fields)
    }

    /// 文件读完了：交出最后一条没有以换行结尾的记录；引号还没闭合就报错。
    fn finish(&mut self) -> Result<Option<Vec<Field>>, String> {
        if self.state == State::Quoted {
            return Err("有字段的引号没有闭合".to_string());
        }
        if self.idle() {
            return Ok(None);
        }
        self.end_field()?;
        Ok(Some(self.take()))
    }
}

/// 逐条读出 CSV 的记录。
pub struct CsvRows {
    reader: Box<dyn BufRead + Send>,
    delimiter: u8,
    parser: Parser,
    /// 下一个要读的字节在第几行。
    next_line: u64,
    /// 正在拼的这条记录从第几行开始。
    record_line: u64,
    eof: bool,
}

impl CsvRows {
    /// `delimiter` 为 `None` 时按第一行自动判断。
    pub fn new<R: BufRead + Send + 'static>(
        mut reader: R,
        delimiter: Option<u8>,
    ) -> Result<Self, CsvError> {
        // 把第一行先读出来（去掉开头的 BOM、判断分隔符），再放回去接着读
        let mut first = Vec::new();
        reader
            .read_until(b'\n', &mut first)
            .map_err(|err| CsvError {
                line: 1,
                reason: format!("读文件时出错：{err}"),
            })?;
        if first.starts_with(&BOM) {
            first.drain(..BOM.len());
        }
        let delimiter = delimiter.unwrap_or_else(|| detect_delimiter(&first));
        Ok(Self::with_reader(
            Box::new(std::io::Cursor::new(first).chain(reader)),
            delimiter,
        ))
    }

    fn with_reader(reader: Box<dyn BufRead + Send>, delimiter: u8) -> Self {
        Self {
            reader,
            delimiter,
            parser: Parser::default(),
            next_line: 1,
            record_line: 1,
            eof: false,
        }
    }

    pub fn delimiter(&self) -> u8 {
        self.delimiter
    }

    /// 刚交出的那条记录从第几行开始。
    pub fn line(&self) -> u64 {
        self.record_line
    }

    /// 下一条记录；文件读完返回 `None`。只有换行的空行不算记录。
    pub fn next(&mut self) -> Result<Option<Vec<Field>>, CsvError> {
        loop {
            if self.eof {
                let last = self.parser.finish().map_err(|reason| self.error(reason))?;
                return Ok(last);
            }
            let mut line = Vec::new();
            let read = self
                .reader
                .read_until(b'\n', &mut line)
                .map_err(|err| CsvError {
                    line: self.next_line,
                    reason: format!("读文件时出错：{err}"),
                })?;
            if read == 0 {
                self.eof = true;
                continue;
            }
            let at = self.next_line;
            if line.last() == Some(&b'\n') {
                self.next_line += 1;
            }
            if self.parser.idle() {
                self.record_line = at;
            }
            let blank = line == b"\n" || line == b"\r\n";
            let ended = self
                .parser
                .feed(&line, self.delimiter)
                .map_err(|reason| self.error(reason))?;
            if !ended {
                continue;
            }
            let record = self.parser.take();
            // 完全空白的行不是记录：导出的文件常以空行结尾
            if blank && record.len() == 1 && !record[0].quoted && record[0].text.is_empty() {
                continue;
            }
            return Ok(Some(record));
        }
    }

    fn error(&self, reason: String) -> CsvError {
        CsvError {
            line: self.record_line,
            reason,
        }
    }
}
