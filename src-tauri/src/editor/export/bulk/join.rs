//! 两个独立只读快照的等值连接。右侧构建索引，左侧按返回顺序探测。
//! 数据只流向本机。两段 SQL 各按自己的方言分析，绝不把一个库里的值拼到另一个库的 SQL 中。
use super::*;
use crate::{
    drivers::guard::{raw_cell, RawColumn},
    vault::ConnectionConfig,
};
use rusqlite::{params, Connection};
use std::borrow::Cow;
type ResultOf<T> = Result<T, AppError>;
const PREVIEW_ROWS: usize = 100;
const PREVIEW_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinKind {
    Inner,
    Left,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinPlan {
    pub right_id: String,
    pub left_sql: String,
    pub right_sql: String,
    pub left_keys: Vec<String>,
    pub right_keys: Vec<String>,
    pub kind: JoinKind,
    pub memory_mib: u32,
}

pub(super) struct Prepared {
    pub(super) right: ConnectionConfig,
    plan: JoinPlan,
}

pub(super) fn prepare(
    cs: &ConnectionService,
    left: &ConnectionConfig,
    plan: &JoinPlan,
) -> ResultOf<Prepared> {
    let mut plan = plan.clone();
    if plan.right_id == left.id {
        return Err(invalid(
            "请选择两个不同的连接。同一连接可直接在编辑器中执行 JOIN。",
        ));
    }
    if plan.left_keys.is_empty()
        || plan.left_keys.len() != plan.right_keys.len()
        || plan.left_keys.len() > 16
        || plan
            .left_keys
            .iter()
            .chain(&plan.right_keys)
            .any(|k| k.trim().is_empty())
    {
        return Err(invalid("左右关联列须一一对应，支持 1 到 16 对列"));
    }
    if !(1..=512).contains(&plan.memory_mib) {
        return Err(invalid("索引内存预算应在 1 到 512 MiB 之间"));
    }
    let right = cs.config_of(&plan.right_id)?;
    let dialect = |c: &ConnectionConfig| {
        c.sql_dialect()
            .ok_or_else(|| invalid("联合查询仅支持 SQL 数据源"))
    };
    plan.left_sql = review(dialect(left)?, &plan.left_sql)?;
    plan.right_sql = review(dialect(&right)?, &plan.right_sql)?;
    Ok(Prepared { right, plan })
}

pub async fn preview(cs: &ConnectionService, id: &str, plan: JoinPlan) -> ResultOf<RawRows> {
    let left = cs.config_of(id)?;
    let input = prepare(cs, &left, &plan)?;
    execute(cs, left, input, None).await
}

// 只解析关联键之前的字段。驱动已经标记记录边界，换行、双引号和逗号均可出现在值内。
struct Fields<'a>(Option<&'a [u8]>);
fn bad_csv() -> AppError {
    invalid("驱动返回的 CSV 记录格式异常")
}
impl<'a> Fields<'a> {
    fn field(&mut self) -> ResultOf<Option<Cow<'a, [u8]>>> {
        let row = self.0.take().ok_or_else(bad_csv)?;
        if !row.starts_with(b"\"") {
            let end = memchr::memchr(b',', row).unwrap_or(row.len());
            self.0 = row.get(end + 1..);
            return Ok((end > 0).then(|| Cow::Borrowed(&row[..end])));
        }
        let mut start = 1;
        let mut decoded: Option<Vec<u8>> = None;
        loop {
            let end = start + memchr::memchr(b'"', &row[start..]).ok_or_else(bad_csv)?;
            if row.get(end + 1) == Some(&b'"') {
                decoded
                    .get_or_insert_with(Vec::new)
                    .extend_from_slice(&row[start..=end]);
                start = end + 2;
                continue;
            }
            if let Some(c) = row.get(end + 1) {
                if *c != b',' {
                    return Err(bad_csv());
                }
                self.0 = Some(&row[end + 2..]);
            }
            let last = &row[start..end];
            return Ok(Some(match decoded {
                Some(mut buf) => {
                    buf.extend_from_slice(last);
                    Cow::Owned(buf)
                }
                None => Cow::Borrowed(last),
            }));
        }
    }
    fn text(&mut self) -> ResultOf<Option<String>> {
        self.field()?
            .map(|bytes| String::from_utf8(bytes.into_owned()).map_err(|_| bad_csv()))
            .transpose()
    }
}
fn line(data: &[u8]) -> ResultOf<&[u8]> {
    data.strip_suffix(b"\n").ok_or_else(bad_csv)
}
struct Schema {
    names: Vec<String>,
    keys: Vec<usize>,
}
impl Schema {
    fn parse(header: &[u8], width: usize, names: &[String], side: &str) -> ResultOf<Self> {
        let mut f = Fields(Some(line(header)?));
        let mut labels = Vec::new();
        let mut seen = HashSet::new();
        for _ in 0..width {
            let label = f.text()?.unwrap_or_default();
            if label.is_empty() || !seen.insert(label.clone()) {
                return Err(invalid(format!(
                    "{side}侧存在空列名或重复列名，请使用 AS 设置唯一别名"
                )));
            }
            labels.push(label);
        }
        let keys = names
            .iter()
            .map(|name| {
                labels.iter().position(|l| l == name).ok_or_else(|| {
                    invalid(format!(
                        "{side}侧结果中找不到列「{name}」，请核对列别名和大小写"
                    ))
                })
            })
            .collect::<ResultOf<_>>()?;
        Ok(Self {
            names: labels,
            keys,
        })
    }
    // 字节精确匹配，不经浮点或大小写折叠。任意一个 NULL 都不参与匹配。
    fn key<'a>(&self, row: &'a [u8]) -> ResultOf<Option<Cow<'a, [u8]>>> {
        let mut f = Fields(Some(row));
        if self.keys.len() == 1 {
            for _ in 0..self.keys[0] {
                f.field()?;
            }
            return f.field();
        }
        let mut parts = Vec::with_capacity(self.keys.len());
        for pos in 0..=*self.keys.iter().max().ok_or_else(bad_csv)? {
            let value = f.field()?;
            if self.keys.contains(&pos) {
                let Some(value) = value else { return Ok(None) };
                parts.push((pos, value));
            }
        }
        let mut result = Vec::new();
        for key in &self.keys {
            let (_, part) = parts
                .iter()
                .find(|(pos, _)| pos == key)
                .ok_or_else(bad_csv)?;
            result.extend_from_slice(&(part.len() as u64).to_le_bytes());
            result.extend_from_slice(part);
        }
        Ok(Some(Cow::Owned(result)))
    }
}

struct Input {
    rx: mpsc::Receiver<Packet>,
    job: Arc<Job>,
    right: bool,
}
impl Input {
    fn schema(&mut self, keys: &[String]) -> ResultOf<Schema> {
        let Some(Packet::Header(header, width)) = self.rx.blocking_recv() else {
            return Err(bad_csv());
        };
        Schema::parse(&header, width, keys, if self.right { "右" } else { "左" })
    }
    fn consume(&mut self, mut row: impl FnMut(&[u8]) -> ResultOf<bool>) -> ResultOf<()> {
        loop {
            self.job.check()?;
            match self.rx.blocking_recv() {
                Some(Packet::Records(data, ends)) => {
                    self.job.inputs(self.right, ends.len(), data.len(), false);
                    let mut start = 0;
                    for end in ends {
                        if !row(line(data.get(start..end).ok_or_else(bad_csv)?)?)? {
                            self.job.abort_reader();
                            return Ok(());
                        }
                        start = end;
                    }
                    if start != data.len() {
                        return Err(bad_csv());
                    }
                }
                Some(Packet::Complete) => return Ok(()),
                _ => return Err(bad_csv()),
            }
        }
    }
}

// 只有驱动成功收尾才发送 Complete。预览达到上限时释放独立连接，避免再排空全部结果。
async fn feed<T: Send + 'static>(
    cs: &ConnectionService,
    config: &ConnectionConfig,
    sql: String,
    right: bool,
    reader: impl FnOnce(Input) -> ResultOf<T> + Send + 'static,
) -> ResultOf<T> {
    let job = jobs::current().ok_or_else(|| AppError::internal("没有登记联合查询"))?;
    jobs::phase(Phase::Connecting);
    let session = jobs::interruptible(cs.export_session(config)).await??;
    let (tx, rx) = mpsc::channel(3);
    let sink = CsvSink::records(tx.clone());
    let worker = tokio::task::spawn_blocking(move || {
        let result = reader(Input {
            rx,
            job: job.clone(),
            right,
        });
        if result.is_err() {
            job.abort_reader();
        }
        result
    });
    let read = tokio::select! {
        biased;
        _=tx.closed()=>None,
        value=session.stream_csv(sql,sink)=>Some(value),
    };
    let ended_early = tx.is_closed();
    if matches!(read, Some(Ok(()))) {
        let _ = tx.send(Packet::Complete).await;
    }
    drop(tx);
    drop(session);
    let result = worker
        .await
        .map_err(|_| AppError::internal("联合查询处理线程异常退出"))?;
    if !ended_early {
        if let Some(status) = read {
            status?;
        }
    }
    result
}

fn disk_error(e: rusqlite::Error) -> AppError {
    AppError::new(
        ErrorCode::Io,
        format!("本机临时索引读写失败，请检查可用空间。{e}"),
    )
}
const INSERT: &str = "INSERT INTO lookup(k,n,v) VALUES(?1,?2,?3)";
struct Index {
    schema: Schema,
    map: HashMap<Box<[u8]>, Vec<Box<[u8]>>>,
    disk: Option<Connection>,
    size: usize,
    ordinal: i64,
}
impl Index {
    fn spill(&mut self, job: &Job) -> ResultOf<()> {
        // 空文件名由 SQLite 管理独占临时库，关闭连接即释放。无需恢复临时数据。
        let db = Connection::open("").map_err(disk_error)?;
        db.execute_batch("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA cache_size=-16384;
          CREATE TABLE lookup(k BLOB NOT NULL,n INTEGER NOT NULL,v BLOB NOT NULL,PRIMARY KEY(k,n)) WITHOUT ROWID; BEGIN").map_err(disk_error)?;
        job.inputs(true, 0, 0, true);
        {
            let mut insert = db.prepare_cached(INSERT).map_err(disk_error)?;
            for (key, values) in self.map.drain() {
                for (n, value) in values.iter().enumerate() {
                    job.check()?;
                    insert
                        .execute(params![key.as_ref(), n as i64, value.as_ref()])
                        .map_err(disk_error)?;
                }
            }
        }
        self.map = HashMap::new();
        self.disk = Some(db);
        Ok(())
    }
    fn build(mut input: Input, keys: &[String], budget: usize) -> ResultOf<Self> {
        let mut index = Self {
            schema: input.schema(keys)?,
            map: HashMap::new(),
            disk: None,
            size: 0,
            ordinal: 0,
        };
        let job = input.job.clone();
        input.consume(|row| {
            let Some(key) = index.schema.key(row)? else {
                return Ok(true);
            };
            index.ordinal += 1;
            if index.disk.is_none() {
                // 保守计入散列表桶、重复行列表和分配器开销。
                index.size = index.size.saturating_add(row.len() + key.len() + 208);
                if index.size > budget {
                    index.spill(&job)?;
                }
            }
            if let Some(db) = &index.disk {
                db.prepare_cached(INSERT)
                    .map_err(disk_error)?
                    .execute(params![key.as_ref(), index.ordinal, row])
                    .map_err(disk_error)?;
            } else if let Some(found) = index.map.get_mut(key.as_ref()) {
                found.push(row.into());
            } else {
                index
                    .map
                    .insert(key.into_owned().into_boxed_slice(), vec![row.into()]);
            }
            Ok(true)
        })?;
        if let Some(db) = &index.disk {
            db.execute_batch("COMMIT").map_err(disk_error)?;
        }
        Ok(index)
    }
}

struct Output {
    sink: Option<CsvSink>,
    rows: RawRows,
    preview_bytes: usize,
    job: Arc<Job>,
}
impl Output {
    fn header(&mut self, left: &Schema, right: &Schema) -> ResultOf<()> {
        let names = left
            .names
            .iter()
            .map(|n| format!("L.{n}"))
            .chain(right.names.iter().map(|n| format!("R.{n}")));
        if let Some(sink) = &self.sink {
            sink.send_sync(CsvSink::header(names))?;
        } else {
            self.rows.columns = names
                .map(|name| RawColumn {
                    name,
                    declared_type: String::new(),
                })
                .collect();
        }
        Ok(())
    }
    fn emit(&mut self, left: &[u8], right: &[u8]) -> ResultOf<bool> {
        if let Some(sink) = &mut self.sink {
            if let Some(batch) = sink.joined(left, right) {
                self.job.check()?;
                sink.send_sync(batch)?;
            }
        } else {
            self.preview_bytes += left.len() + right.len() + self.rows.columns.len() * 32;
            if self.preview_bytes > PREVIEW_BYTES || self.rows.rows.len() >= PREVIEW_ROWS {
                self.rows.truncated = true;
                return Ok(false);
            }
            let mut cells = Vec::with_capacity(self.rows.columns.len());
            for data in [left, right] {
                let mut fields = Fields(Some(data));
                while fields.0.is_some() {
                    cells.push(raw_cell(fields.text()?));
                }
            }
            if cells.len() != self.rows.columns.len() {
                return Err(bad_csv());
            }
            self.rows.rows.push(cells);
        }
        Ok(true)
    }
    fn finish(mut self) -> ResultOf<RawRows> {
        if let Some(sink) = &mut self.sink {
            if let Some(data) = sink.take() {
                sink.send_sync(data)?;
            }
        }
        Ok(self.rows)
    }
}

fn probe(
    mut input: Input,
    index: Index,
    keys: &[String],
    kind: JoinKind,
    sink: Option<CsvSink>,
) -> ResultOf<RawRows> {
    let schema = input.schema(keys)?;
    let mut output = Output {
        sink,
        rows: RawRows::default(),
        preview_bytes: 0,
        job: input.job.clone(),
    };
    output.header(&schema, &index.schema)?;
    let nulls = vec![b','; index.schema.names.len().saturating_sub(1)];
    let mut lookup = index
        .disk
        .as_ref()
        .map(|db| db.prepare("SELECT v FROM lookup WHERE k=?1 ORDER BY n"))
        .transpose()
        .map_err(disk_error)?;
    input.consume(|row| {
        let mut matched = false;
        if let Some(key) = schema.key(row)? {
            if let Some(stmt) = &mut lookup {
                let mut found = stmt.query([key.as_ref()]).map_err(disk_error)?;
                while let Some(r) = found.next().map_err(disk_error)? {
                    matched = true;
                    let v = r
                        .get_ref(0)
                        .map_err(disk_error)?
                        .as_blob()
                        .map_err(|_| bad_csv())?;
                    if !output.emit(row, v)? {
                        return Ok(false);
                    }
                }
            } else if let Some(values) = index.map.get(key.as_ref()) {
                matched = true;
                for v in values {
                    if !output.emit(row, v)? {
                        return Ok(false);
                    }
                }
            }
        }
        if !matched && matches!(kind, JoinKind::Left) {
            return output.emit(row, &nulls);
        }
        Ok(true)
    })?;
    output.finish()
}

pub(super) async fn execute(
    cs: &ConnectionService,
    left: ConnectionConfig,
    input: Prepared,
    sink: Option<CsvSink>,
) -> ResultOf<RawRows> {
    let JoinPlan {
        left_sql,
        right_sql,
        left_keys,
        right_keys,
        kind,
        memory_mib,
        ..
    } = input.plan;
    let index = feed(cs, &input.right, right_sql, true, move |side| {
        Index::build(side, &right_keys, memory_mib as usize * 1024 * 1024)
    })
    .await?;
    feed(cs, &left, left_sql, false, move |side| {
        probe(side, index, &left_keys, kind, sink)
    })
    .await
}
