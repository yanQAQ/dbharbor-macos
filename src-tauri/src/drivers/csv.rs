//! CSV 在驱动侧编码。通道以字节和行数双重分批，分卷不会切开带换行的字段。
use crate::error::AppError;
use tokio::sync::mpsc;

pub enum Packet {
    Header(Vec<u8>, usize),
    Data(Vec<u8>, u64),
    // 记录边界来自驱动，不能按换行符切开带引号的多行字段。
    Records(Vec<u8>, Vec<usize>),
    Complete,
}

pub struct CsvSink {
    tx: mpsc::Sender<Packet>,
    part_rows: u64,
    total: u64,
    rows: u64,
    data: Vec<u8>,
    ends: Option<Vec<usize>>,
}
fn closed() -> AppError {
    AppError::internal("导出写入线程已停止")
}

fn field(out: &mut Vec<u8>, text: &str) {
    let bytes = text.as_bytes();
    if !bytes.is_empty()
        && memchr::memchr3(b',', b'"', b'\n', bytes).is_none()
        && memchr::memchr(b'\r', bytes).is_none()
    {
        out.extend_from_slice(bytes);
        return;
    }
    out.push(b'"');
    for &b in bytes {
        if b == b'"' {
            out.push(b'"');
        }
        out.push(b);
    }
    out.push(b'"');
}

impl CsvSink {
    pub fn new(tx: mpsc::Sender<Packet>, part_rows: u64) -> Self {
        Self {
            tx,
            part_rows,
            total: 0,
            rows: 0,
            data: Vec::new(),
            ends: None,
        }
    }
    pub fn records(tx: mpsc::Sender<Packet>) -> Self {
        Self {
            ends: Some(Vec::new()),
            ..Self::new(tx, 0)
        }
    }
    pub fn joined(&mut self, left: &[u8], right: &[u8]) -> Option<Packet> {
        self.data.extend_from_slice(left);
        self.data.push(b',');
        self.data.extend_from_slice(right);
        self.end_row()
    }
    pub fn header(names: impl Iterator<Item = impl AsRef<str>>) -> Packet {
        let mut line = Vec::new();
        let mut count = 0;
        for name in names {
            if count > 0 {
                line.push(b',');
            }
            field(&mut line, name.as_ref());
            count += 1;
        }
        line.push(b'\n');
        Packet::Header(line, count)
    }
    pub async fn send(&self, p: Packet) -> Result<(), AppError> {
        self.tx.send(p).await.map_err(|_| closed())
    }
    pub fn send_sync(&self, p: Packet) -> Result<(), AppError> {
        self.tx.blocking_send(p).map_err(|_| closed())
    }
    pub fn cell(&mut self, i: usize, value: Option<&str>) {
        if i > 0 {
            self.data.push(b',');
        }
        if let Some(v) = value {
            field(&mut self.data, v);
        }
    }
    pub fn integer(&mut self, i: usize, number: i64) {
        if i > 0 {
            self.data.push(b',');
        }
        self.data
            .extend_from_slice(itoa::Buffer::new().format(number).as_bytes());
    }
    pub fn end_row(&mut self) -> Option<Packet> {
        self.data.push(b'\n');
        self.completed()
    }
    // PostgreSQL COPY OUT 文本协议每个 CopyData 帧都是一条完整的记录。
    pub fn pg_row(&mut self, row: &[u8]) -> Option<Packet> {
        self.data.extend_from_slice(row);
        self.completed()
    }
    fn completed(&mut self) -> Option<Packet> {
        self.total += 1;
        self.rows += 1;
        if let Some(ends) = &mut self.ends {
            ends.push(self.data.len());
        }
        if self.rows >= 4096
            || (self.ends.is_some() && self.total == 128)
            || self.data.len() >= 1024 * 1024
            || self.total.is_multiple_of(self.part_rows)
        {
            self.take()
        } else {
            None
        }
    }
    pub fn take(&mut self) -> Option<Packet> {
        (self.rows > 0).then(|| {
            let data = std::mem::take(&mut self.data);
            let rows = std::mem::take(&mut self.rows);
            match &mut self.ends {
                Some(ends) => Packet::Records(data, std::mem::take(ends)),
                None => Packet::Data(data, rows),
            }
        })
    }
}
