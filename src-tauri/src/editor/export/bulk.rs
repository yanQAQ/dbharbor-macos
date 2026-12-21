//! 大文件导出只接受单条通过审查的查询或经过列校验的表。单文件原子发布；
//! 分卷逐卷原子发布。重跑时用本次快照逐字节核对已有卷，绝不拼接不同的结果。
use super::*;
pub mod join;
use crate::{
    drivers::csv::{CsvSink, Packet},
    jobs::{self, Job, Phase},
    sql,
};
use flate2::{write::GzEncoder, Compression};
use std::{
    io::{BufReader, Read},
    sync::Arc,
};
use tokio::sync::mpsc;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkRequest {
    pub connection_id: String,
    pub path: String,
    pub overwrite: bool,
    /// 0 表示单文件。每卷都写表头，已有分卷绝不覆盖。
    pub part_rows: u64,
    pub resume: bool,
    pub source: BulkSource,
}
#[derive(Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BulkSource {
    Query { sql: String },
    Join { plan: join::JoinPlan },
    Table { table: String, columns: Vec<String> },
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkReport {
    pub rows: u64,
    pub bytes: u64,
    pub parts: u64,
    pub verified: u64,
    pub path: String,
}

fn review(dialect: Dialect, text: &str) -> Result<String, AppError> {
    let script = sql::analyze(dialect, text);
    if let Some(reason) = script.refused() {
        return Err(AppError::new(ErrorCode::Blocked, reason.to_owned()));
    }
    if !script.is_read_only() || script.statements.len() != 1 {
        return Err(AppError::new(
            ErrorCode::Blocked,
            "全量导出只允许一条只读 SELECT 查询",
        ));
    }
    let stmt = &script.statements[0];
    if !stmt.is_query || stmt.placeholders != 0 || !stmt.blacklisted.is_empty() {
        return Err(invalid("请选择一条不含未绑定参数的只读查询"));
    }
    Ok(stmt.sql.clone())
}

pub async fn run(
    connections: &ConnectionService,
    request: BulkRequest,
) -> Result<BulkReport, AppError> {
    let job = jobs::current().ok_or_else(|| AppError::internal("没有登记导出任务"))?;
    let config = connections.config_of(&request.connection_id)?;
    let dialect = config
        .sql_dialect()
        .ok_or_else(|| invalid("需要 SQL 连接"))?;
    let mut sources = Vec::new();
    if let ConnectionTarget::Sqlite { path } = &config.target {
        sources.push(PathBuf::from(path));
    }
    let prepared = if let BulkSource::Join { plan } = &request.source {
        let prepared = join::prepare(connections, &config, plan)?;
        if let ConnectionTarget::Sqlite { path } = &prepared.right.target {
            sources.push(PathBuf::from(path));
        }
        Some(prepared)
    } else {
        None
    };
    let split = request.part_rows > 0;
    if request.resume && !split {
        return Err(invalid("只有分卷导出可以续传"));
    }
    let target = checked_file(&request.path, request.overwrite && !split, &sources)?;
    if split && compressed(&target) {
        return Err(invalid("压缩导出请使用单文件"));
    }
    let (tx, rx) = mpsc::channel(4);
    let sink = CsvSink::new(tx.clone(), request.part_rows);
    let input = request.source.clone();
    let read = async move {
        if let Some(prepared) = prepared {
            join::execute(connections, config, prepared, Some(sink)).await?;
            return Ok(());
        }
        let checked = match &input {
            BulkSource::Query { sql } => Some(review(dialect, sql)?),
            _ => None,
        };
        jobs::phase(Phase::Connecting);
        let session = jobs::interruptible(connections.export_session(&config)).await??;
        let sql = match (&input, checked) {
            (_, Some(sql)) => sql,
            (BulkSource::Table { table, columns }, _) => {
                let image = session.image_table(table).await?;
                let names: Vec<_> = image.info.columns.iter().map(|c| c.name.clone()).collect();
                let (_, indices) = resolve_selected_columns(&names, columns)?;
                let projection = indices
                    .iter()
                    .map(|&i| format!("{} AS {}", image.select[i], dialect.quote_ident(&names[i])))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("SELECT {projection} FROM {}", image.qualified)
            }
            _ => return Err(invalid("没有可导出的查询")),
        };
        session.stream_csv(sql, sink).await
    };
    // 读取任务只借用 source 的副本。写入器持有完整的导出选项。
    let worker = tokio::task::spawn_blocking(move || {
        let result = write_parts(rx, job.clone(), request, target, sources);
        if result.is_err() {
            job.abort_reader();
        }
        result
    });
    // 磁盘满、续传校验失败时，不要一直等下一行到达。这个连接专供本次导出使用。
    let read = tokio::select! {
        read=read=>read,
        _=tx.closed()=> Err(AppError::internal("CSV 写入线程已停止")),
    };
    if read.is_ok() {
        let _ = tx.send(Packet::Complete).await;
    }
    drop(tx);

    let write = worker
        .await
        .map_err(|_| AppError::internal("CSV 写入线程异常退出"))??;
    read?;
    write.ok_or_else(|| AppError::internal("数据流未正常结束，已丢弃未完成的文件"))
}

fn checked_file(path: &str, overwrite: bool, sources: &[PathBuf]) -> Result<PathBuf, AppError> {
    let target = check_target_with_source(path, overwrite, sources.first().map(PathBuf::as_path))?;
    for source in sources.iter().skip(1) {
        check_target_with_source(path, overwrite, Some(source))?;
    }
    Ok(target)
}
fn compressed(path: &Path) -> bool {
    path.to_string_lossy().to_ascii_lowercase().ends_with(".gz")
}

enum Destination {
    New(TempFileGuard, BufWriter<File>),
    Gzip(TempFileGuard, Box<GzEncoder<BufWriter<File>>>),
    Verify(BufReader<File>),
}
fn mismatch() -> AppError {
    invalid("已有分卷与本次结果不一致，已停止。请确认排序和数据版本，或改用新文件名。")
}
impl Destination {
    fn open_checked(
        path: &Path,
        request: &BulkRequest,
        sources: &[PathBuf],
    ) -> Result<Self, AppError> {
        let resume = request.resume;
        checked_file(
            &path.to_string_lossy(),
            resume || (request.part_rows == 0 && request.overwrite),
            sources,
        )?;
        if resume && path.try_exists()? {
            let mut options = fs::OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            let file = options.open(path)?;
            if !file.metadata()?.is_file() {
                return Err(mismatch());
            }
            return Ok(Self::Verify(BufReader::with_capacity(65536, file)));
        }
        let (guard, file) =
            TempFileGuard::create_in(path.parent().ok_or_else(|| invalid("缺少目录"))?)?;
        let writer = BufWriter::with_capacity(256 * 1024, file);
        if compressed(path) {
            Ok(Self::Gzip(
                guard,
                Box::new(GzEncoder::new(writer, Compression::fast())),
            ))
        } else {
            Ok(Self::New(guard, writer))
        }
    }
    fn write(&mut self, buf: &[u8]) -> Result<(), AppError> {
        match self {
            Self::New(_, w) => w.write_all(buf)?,
            Self::Gzip(_, w) => w.write_all(buf)?,
            Self::Verify(r) => {
                let mut scratch = [0; 16384];
                for chunk in buf.chunks(scratch.len()) {
                    let temp = &mut scratch[..chunk.len()];
                    if r.read_exact(temp).is_err() || temp != chunk {
                        return Err(mismatch());
                    }
                }
            }
        }
        Ok(())
    }
    fn finish(self, path: &Path, overwrite: bool) -> Result<(bool, u64), AppError> {
        match self {
            Self::New(guard, mut w) => {
                w.flush()?;
                drop(w);
                Ok((false, guard.finalize(path, overwrite)?))
            }
            Self::Gzip(guard, w) => {
                let mut writer = w.finish()?;
                writer.flush()?;
                drop(writer);
                Ok((false, guard.finalize(path, overwrite)?))
            }
            Self::Verify(mut r) => {
                if r.read(&mut [0])? != 0 {
                    return Err(mismatch());
                }
                Ok((true, r.get_ref().metadata()?.len()))
            }
        }
    }
}

fn part_path(target: &Path, number: u64) -> PathBuf {
    target.with_extension(format!("part-{number:06}.csv"))
}

fn write_parts(
    mut rx: mpsc::Receiver<Packet>,
    job: Arc<Job>,
    request: BulkRequest,
    target: PathBuf,
    sources: Vec<PathBuf>,
) -> Result<Option<BulkReport>, AppError> {
    let split = request.part_rows != 0;
    let first = if split {
        part_path(&target, 1)
    } else {
        target.clone()
    };
    let mut report = BulkReport {
        rows: 0,
        bytes: 0,
        parts: 0,
        verified: 0,
        path: first.to_string_lossy().into_owned(),
    };
    let Some(Packet::Header(header, width)) = rx.blocking_recv() else {
        return Ok(None);
    };
    if width == 0 {
        return Err(invalid("查询没有返回任何列"));
    }
    let mut path = first;
    let mut dest = Destination::open_checked(&path, &request, &sources)?;
    dest.write(&header)?;
    report.bytes += header.len() as u64;
    let mut rows = 0;
    while let Some(packet) = rx.blocking_recv() {
        job.check()?;
        match packet {
            Packet::Header(..) | Packet::Records(..) => {
                return Err(invalid("一次只能导出一个结果集"))
            }
            Packet::Complete => {
                if split && part_path(&target, report.parts + 2).try_exists()? {
                    return Err(mismatch());
                }
                job.finalize()?;
                let (verified, size) = dest.finish(&path, !split && request.overwrite)?;
                report.verified += u64::from(verified);
                if !split {
                    report.bytes = size;
                }
                report.parts += 1;
                return Ok(Some(report));
            }
            Packet::Data(bytes, n) => {
                // 只有收到下一批才发布上一卷。最后一卷必须等数据库成功结束再发布。
                if split && rows == request.part_rows {
                    report.verified += u64::from(dest.finish(&path, false)?.0);
                    report.parts += 1;
                    path = part_path(&target, report.parts + 1);
                    dest = Destination::open_checked(&path, &request, &sources)?;
                    dest.write(&header)?;
                    report.bytes += header.len() as u64;
                    rows = 0;
                }
                dest.write(&bytes)?;
                rows += n;
                report.rows += n;
                report.bytes += bytes.len() as u64;
                let phase = if matches!(dest, Destination::Verify(_)) {
                    Phase::Verifying
                } else {
                    Phase::Writing
                };
                job.update(phase, report.rows, report.bytes, report.parts);
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests;
