//! 整表快照：把一张表的结构和数据写到本地文件，高风险操作之前留底。
//!
//! 文件是 gzip 压缩的 NDJSON：第一行是说明（表名、列、建表语句），之后每行一条记录（单元格数组）。
//! 写入是流式的：表再大也不会整张读进内存；超过体积上限就中止并删掉写了一半的文件。
//!
//! 视图、索引、触发器没有"行"可留：它们只留定义（说明里只有建表 / 建视图语句，没有数据行）。
//! 定义快照没法用"恢复"放回去（视图不是数据），但定义原文在，照着重建即可。

use std::{
    collections::hash_map::DefaultHasher,
    hash::Hasher,
    io::{BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use serde::{Deserialize, Serialize};

use crate::{
    drivers::{DbCell, DbDriver, DbObject, ImageTable, ObjectKind},
    error::{AppError, ErrorCode},
};

const HEADER_VERSION: u32 = 1;

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotKind {
    #[default]
    /// 表的数据和结构。
    Table,
    /// 只有一个对象的定义（视图、索引、触发器），没有数据行。
    Definition,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotHeader {
    pub version: u32,
    /// 快照的是哪个对象（对象树里的名字）。
    pub table: String,
    pub dialect: String,
    pub columns: Vec<String>,
    /// 执行快照时的建表语句。表被删掉之后靠它重建。
    pub ddl: String,
    #[serde(default)]
    pub kind: SnapshotKind,
}

impl SnapshotHeader {
    pub fn is_definition(&self) -> bool {
        self.kind == SnapshotKind::Definition
    }
}

#[derive(Clone)]
pub struct SnapshotStore {
    dir: PathBuf,
}

fn too_large(table: &str, limit_mb: u64) -> AppError {
    AppError::new(
        ErrorCode::Validation,
        format!(
            "表「{table}」太大，超过快照体积上限（{limit_mb} MB），没法在执行前留下完整的快照，所以没有执行任何操作。\
             可以在设置里调大快照上限，或者先只对要改的部分做低风险的操作"
        ),
    )
}

fn io(context: &str, err: std::io::Error) -> AppError {
    AppError::new(ErrorCode::Io, format!("{context}：{err}"))
}

impl SnapshotStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// 快照文件名只可能是我们自己生成的（uuid 加固定后缀）；别的名字一律不接受，免得被引到目录外面。
    fn path(&self, file: &str) -> Result<PathBuf, AppError> {
        let safe = !file.is_empty()
            && file.ends_with(".ndjson.gz")
            && file
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '.');
        if !safe {
            return Err(AppError::internal("快照文件名不合法"));
        }
        Ok(self.dir.join(file))
    }

    /// 快照目录里所有文件的总大小。
    pub fn total_bytes(&self) -> u64 {
        self.entries().map(|(_, size)| size).sum()
    }

    /// 目录里的文件名与大小。
    pub fn entries(&self) -> impl Iterator<Item = (String, u64)> {
        let names = std::fs::read_dir(&self.dir)
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .filter_map(|entry| {
                        let size = entry.metadata().ok()?.len();
                        Some((entry.file_name().to_string_lossy().into_owned(), size))
                    })
                    .filter(|(name, _)| name.ends_with(".ndjson.gz"))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        names.into_iter()
    }

    /// 删掉一个快照文件。文件已经不在了不算错误。
    pub fn remove(&self, file: &str) -> Result<(), AppError> {
        match std::fs::remove_file(self.path(file)?) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(io("删除快照文件失败", err)),
        }
    }

    /// 快照文件还在不在。
    pub fn exists(&self, file: &str) -> bool {
        self.path(file).is_ok_and(|path| path.is_file())
    }

    /// 文件最后一次修改距现在的毫秒数；读不到时按"刚修改过"算（宁可留着，不误删）。
    pub fn age_millis(&self, file: &str) -> u64 {
        let modified = self
            .path(file)
            .ok()
            .and_then(|path| std::fs::metadata(path).ok())
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
            .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        now_millis().saturating_sub(modified)
    }

    /// 把一张表完整写进一个新快照。返回文件名、行数与写入的字节数（压缩前）。
    ///
    /// `object_name` 是对象树里这张表的名字，用来取建表语句；`companions` 是挂在它上面、
    /// 建表语句里不包含的对象（SQLite 的索引和触发器、MySQL 的触发器），定义一并写进说明。
    pub async fn take(
        &self,
        db: &dyn DbDriver,
        table: &ImageTable,
        object_name: &str,
        companions: &[DbObject],
        limit_bytes: u64,
    ) -> Result<(String, u64, u64), AppError> {
        std::fs::create_dir_all(&self.dir).map_err(|err| io("无法创建快照目录", err))?;
        // 建表语句取不到就不留快照：只有数据没有结构的快照恢复不了一张被删掉的表
        let mut ddl = db
            .object_ddl(&DbObject {
                kind: ObjectKind::Table,
                name: object_name.to_string(),
                table: None,
                signature: None,
            })
            .await?;
        for companion in companions {
            // 定义取不到就不留快照：结构不完整的快照恢复不了一张被删掉的表
            ddl.push('\n');
            ddl.push_str(&db.object_ddl(companion).await?);
            if !ddl.ends_with(';') {
                ddl.push(';');
            }
        }
        let header = SnapshotHeader {
            version: HEADER_VERSION,
            table: object_name.to_string(),
            dialect: match db.dialect() {
                crate::drivers::Dialect::Sqlite => "sqlite",
                crate::drivers::Dialect::Mysql => "mysql",
                crate::drivers::Dialect::Postgres => "postgres",
                crate::drivers::Dialect::Mssql => "mssql",
            }
            .to_string(),
            columns: table
                .info
                .columns
                .iter()
                .map(|column| column.name.clone())
                .collect(),
            ddl,
            kind: SnapshotKind::Table,
        };
        let file = format!("{}.ndjson.gz", uuid::Uuid::new_v4());
        let path = self.path(&file)?;
        let outcome = write_snapshot(&path, db, table, header, limit_bytes).await;
        match outcome {
            Ok(done) => Ok((file, done.0, done.1)),
            Err(err) => {
                // 写了一半的文件没有用，删掉它，不留垃圾
                let _ = std::fs::remove_file(&path);
                Err(err)
            }
        }
    }

    /// 只留一个对象的定义（视图、索引、触发器、函数、存储过程）。返回文件名与写入的字节数（压缩前）。
    pub async fn take_definition(
        &self,
        db: &dyn DbDriver,
        object: &DbObject,
    ) -> Result<(String, u64), AppError> {
        std::fs::create_dir_all(&self.dir).map_err(|err| io("无法创建快照目录", err))?;
        let ddl = db.object_ddl(object).await?;
        let header = SnapshotHeader {
            version: HEADER_VERSION,
            table: object.display_name(),
            dialect: match db.dialect() {
                crate::drivers::Dialect::Sqlite => "sqlite",
                crate::drivers::Dialect::Mysql => "mysql",
                crate::drivers::Dialect::Postgres => "postgres",
                crate::drivers::Dialect::Mssql => "mssql",
            }
            .to_string(),
            columns: Vec::new(),
            ddl,
            kind: SnapshotKind::Definition,
        };
        let file = format!("{}.ndjson.gz", uuid::Uuid::new_v4());
        let path = self.path(&file)?;
        // `Writing::open` 写完说明行，直接收尾：没有数据行
        let writing = Writing::open(&path, &header)?;
        let bytes = writing.bytes;
        writing.finish()?;
        Ok((file, bytes))
    }

    pub fn header(&self, file: &str) -> Result<SnapshotHeader, AppError> {
        let path = self.path(file)?;
        let reader = std::fs::File::open(&path)
            .map(BufReader::new)
            .map_err(|err| io("打不开快照文件", err))?;
        let mut lines = BufReader::new(GzDecoder::new(reader)).lines();
        let first = lines
            .next()
            .transpose()
            .map_err(|err| io("读不出快照文件", err))?
            .ok_or_else(|| AppError::new(ErrorCode::Config, "快照文件是空的，可能没有写完"))?;
        let header: SnapshotHeader = serde_json::from_str(&first).map_err(|err| {
            AppError::new(ErrorCode::Config, format!("快照文件的说明读不出来：{err}"))
        })?;
        if header.version != HEADER_VERSION {
            return Err(AppError::new(
                ErrorCode::Config,
                format!("快照文件的版本（{}）本版本读不了", header.version),
            ));
        }
        Ok(header)
    }

    /// 逐行读出快照里的数据。
    pub fn rows(
        &self,
        file: &str,
    ) -> Result<impl Iterator<Item = Result<Vec<DbCell>, AppError>>, AppError> {
        read_rows(self.path(file)?, "快照文件")
    }
}

/// 读出一个 NDJSON 文件里说明行之后的数据行（快照与暂存文件是同一种格式）。`what` 用在报错里。
fn read_rows(
    path: PathBuf,
    what: &'static str,
) -> Result<impl Iterator<Item = Result<Vec<DbCell>, AppError>>, AppError> {
    Ok(read_lines(path, what)?.map(move |line| parse_row(&line?, what)))
}

/// 读出一个 NDJSON 文件里说明行之后的数据行原文，不解析。
fn read_lines(
    path: PathBuf,
    what: &'static str,
) -> Result<impl Iterator<Item = Result<String, AppError>>, AppError> {
    let reader = std::fs::File::open(&path)
        .map(BufReader::new)
        .map_err(|err| io(&format!("打不开{what}"), err))?;
    Ok(BufReader::new(GzDecoder::new(reader))
        .lines()
        .skip(1)
        .map(move |line| line.map_err(|err| io(&format!("读不出{what}"), err))))
}

fn parse_row(line: &str, what: &str) -> Result<Vec<DbCell>, AppError> {
    serde_json::from_str(line)
        .map_err(|err| AppError::new(ErrorCode::Config, format!("{what}里的数据读不出来：{err}")))
}

/// 暂存文件里数据行的摘要：写一行记一笔、读一行记一笔。评估时记下的那一笔随提议带走，确认时读完再比——
/// 对不上就是文件在评估之后被改过（多一行、少一行、换了哪个值都算），写进去的只能是人确认过的那些行。
///
/// 只是认出"内容变了"，不是为了防人：文件在用户自己的数据目录里，能改它的人本来就能改数据库。
#[derive(Clone, Default)]
pub struct Digest(Arc<Mutex<DefaultHasher>>);

impl Digest {
    fn lock(&self) -> MutexGuard<'_, DefaultHasher> {
        // 里面只做哈希，不会 panic；真被毒化了也照用
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn record(&self, bytes: &[u8]) {
        self.lock().write(bytes);
    }

    /// 到目前为止记下的内容对应的摘要值。
    pub fn value(&self) -> u64 {
        self.lock().finish()
    }
}

/// 暂存文件的说明：这些行要写进哪张表的哪几列。
#[derive(Serialize, Deserialize)]
struct StageHeader {
    version: u32,
    table: String,
    /// 每一行里的格依次对应的列名（目标表内省出来的规范名字）。
    columns: Vec<String>,
}

/// 一次批量写入的行暂存在数据目录的 `staging/` 下：评估提议时写好，用户确认之后逐行读出、分批写进数据库。
///
/// 与快照是同一种文件格式（gzip 的 NDJSON，第一行是说明），但含义相反：快照是从数据库里读出来的，暂存是要写进去的。
#[derive(Clone)]
pub struct StagingStore {
    dir: PathBuf,
}

/// 评估提议时正在写的暂存文件。没写到 `finish` 就丢掉时（校验失败、调用方出错），写了一半的文件跟着删掉。
pub struct Staging<'a> {
    writing: Option<Writing>,
    store: &'a StagingStore,
    file: String,
    rows: u64,
    done: bool,
}

impl Drop for Staging<'_> {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.store.remove(&self.file);
        }
    }
}

/// 写完的暂存文件。行数、字节数（压缩前）随句柄带走；句柄的最后一个引用消失时——提议被执行、放弃或过期——
/// 文件跟着删掉，不在数据目录里留垃圾。
pub struct Staged {
    store: StagingStore,
    /// 文件在暂存目录下的文件名。
    pub(super) file: String,
    pub rows: u64,
    pub bytes: u64,
    /// 数据行原文的摘要（评估时记的）。确认时读出来的行再记一遍，必须与它相同。
    pub digest: u64,
}

impl std::fmt::Debug for Staged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 不打印路径：它只是数据目录下的一个文件名
        f.debug_struct("Staged")
            .field("rows", &self.rows)
            .field("bytes", &self.bytes)
            .finish_non_exhaustive()
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = self.store.remove(&self.file);
    }
}

impl StagingStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn path(&self, file: &str) -> Result<PathBuf, AppError> {
        // 与快照同一个规矩：文件名只可能是我们自己生成的
        let safe = !file.is_empty()
            && file.ends_with(".ndjson.gz")
            && file
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '.');
        if !safe {
            return Err(AppError::internal("暂存文件名不合法"));
        }
        Ok(self.dir.join(file))
    }

    /// 新建一个暂存文件，开始写。
    pub fn create(&self, table: &str, columns: Vec<String>) -> Result<Staging<'_>, AppError> {
        std::fs::create_dir_all(&self.dir).map_err(|err| io("无法创建暂存目录", err))?;
        let file = format!("{}.ndjson.gz", uuid::Uuid::new_v4());
        let path = self.path(&file)?;
        let mut writing = match Writing::open(
            &path,
            &StageHeader {
                version: HEADER_VERSION,
                table: table.to_string(),
                columns,
            },
        ) {
            Ok(writing) => writing,
            Err(err) => {
                let _ = std::fs::remove_file(&path);
                return Err(err);
            }
        };
        // 暂存文件逐行记摘要：确认时读出来的行再记一遍，对不上就是评估之后被改过
        writing.digest = Some(Digest::default());
        Ok(Staging {
            writing: Some(writing),
            store: self,
            file,
            rows: 0,
            done: false,
        })
    }

    /// 逐行读出一个暂存文件里的行，同时记下每一行原文的摘要。读完之后用交回来的 [`Digest::value`]
    /// 与评估时记下的（[`Staged::digest`]）比对。
    pub fn rows_digested(
        &self,
        file: &str,
    ) -> Result<(impl Iterator<Item = Result<Vec<DbCell>, AppError>>, Digest), AppError> {
        let what = "暂存文件";
        let digest = Digest::default();
        let recording = digest.clone();
        let rows = read_lines(self.path(file)?, what)?.map(move |line| {
            let line = line?;
            // 写的时候每一行后面跟着一个换行，这里照着记
            recording.record(line.as_bytes());
            recording.record(b"\n");
            parse_row(&line, what)
        });
        Ok((rows, digest))
    }

    /// 逐行读出一个暂存文件里的行。
    pub fn rows(
        &self,
        file: &str,
    ) -> Result<impl Iterator<Item = Result<Vec<DbCell>, AppError>>, AppError> {
        read_rows(self.path(file)?, "暂存文件")
    }

    /// 删掉一个暂存文件。文件已经不在了不算错误。
    pub fn remove(&self, file: &str) -> Result<(), AppError> {
        match std::fs::remove_file(self.path(file)?) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(io("删除暂存文件失败", err)),
        }
    }

    /// 清掉放够久的遗留文件：应用在提议还等着确认时崩溃或被强退，文件没人来删了。
    /// 返回删掉的个数。刚写的不动——它多半是某份还在等确认的提议的。
    pub fn prune(&self, older_than_millis: u64) -> Result<u64, AppError> {
        let mut removed = 0;
        for (file, _) in self.entries() {
            if self.age_millis(&file) >= older_than_millis {
                self.remove(&file)?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// 目录里的文件名与大小（与 [`SnapshotStore::entries`] 同样的口径）。
    fn entries(&self) -> Vec<(String, u64)> {
        std::fs::read_dir(&self.dir)
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .filter_map(|entry| {
                        let size = entry.metadata().ok()?.len();
                        Some((entry.file_name().to_string_lossy().into_owned(), size))
                    })
                    .filter(|(name, _)| name.ends_with(".ndjson.gz"))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 文件最后一次修改距现在的毫秒数；读不到时按"刚修改过"算（宁可留着，不误删）。
    fn age_millis(&self, file: &str) -> u64 {
        let modified = self
            .path(file)
            .ok()
            .and_then(|path| std::fs::metadata(path).ok())
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
            .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        now_millis().saturating_sub(modified)
    }
}

impl Staging<'_> {
    /// 追加一行。`limit_bytes` 是压缩前的大小上限，超了报错（调用方把写了一半的文件丢掉）。
    pub fn push(&mut self, row: &[DbCell], limit_bytes: u64) -> Result<(), AppError> {
        let writing = self
            .writing
            .as_mut()
            .ok_or_else(|| AppError::internal("暂存文件已经关闭"))?;
        writing.push(row)?;
        self.rows += 1;
        if writing.bytes > limit_bytes {
            return Err(AppError::new(
                ErrorCode::Validation,
                format!(
                    "要写入的数据太大，超过暂存的上限（{} MB），没有执行任何操作。请拆成几次导入",
                    (limit_bytes / (1 << 20)).max(1)
                ),
            ));
        }
        Ok(())
    }

    /// 写完：落盘，交出句柄。数据一行都没有时报错——空的一次写入不该走到闸门这里。
    pub fn finish(mut self) -> Result<Staged, AppError> {
        self.done = true;
        let writing = self
            .writing
            .take()
            .ok_or_else(|| AppError::internal("暂存文件已经关闭"))?;
        let staged = Staged {
            store: self.store.clone(),
            file: self.file.clone(),
            rows: self.rows,
            bytes: writing.bytes,
            digest: writing.digest.as_ref().map(Digest::value).unwrap_or(0),
        };
        if let Err(err) = writing.finish() {
            let _ = self.store.remove(&self.file);
            return Err(err);
        }
        if staged.rows == 0 {
            let _ = self.store.remove(&self.file);
            return Err(AppError::new(
                ErrorCode::Validation,
                "没有可以写入的行：数据是空的，或者每一行都对应不上要导入的列",
            ));
        }
        Ok(staged)
    }
}

/// 正在写的快照或暂存文件：逐批压缩写盘，并统计写入量。
struct Writing {
    encoder: Option<GzEncoder<BufWriter<std::fs::File>>>,
    bytes: u64,
    buffer: Vec<u8>,
    /// 只有暂存文件用：逐行记下原文的摘要（见 [`Digest`]）。
    digest: Option<Digest>,
}

impl Writing {
    fn open<H: Serialize>(path: &Path, header: &H) -> Result<Self, AppError> {
        let file = std::fs::File::create(path).map_err(|err| io("无法创建快照文件", err))?;
        let mut writing = Self {
            encoder: Some(GzEncoder::new(BufWriter::new(file), Compression::fast())),
            bytes: 0,
            buffer: Vec::with_capacity(1 << 16),
            digest: None,
        };
        serde_json::to_writer(&mut writing.buffer, header)
            .map_err(|err| AppError::internal(format!("写快照说明失败：{err}")))?;
        writing.buffer.push(b'\n');
        writing.bytes += writing.buffer.len() as u64;
        writing.flush()?;
        Ok(writing)
    }

    fn push(&mut self, row: &[DbCell]) -> Result<(), AppError> {
        let before = self.buffer.len();
        serde_json::to_writer(&mut self.buffer, row)
            .map_err(|err| AppError::internal(format!("写快照失败：{err}")))?;
        self.buffer.push(b'\n');
        self.bytes += (self.buffer.len() - before) as u64;
        if let Some(digest) = &self.digest {
            digest.record(&self.buffer[before..]);
        }
        if self.buffer.len() >= (1 << 16) {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), AppError> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let encoder = self
            .encoder
            .as_mut()
            .ok_or_else(|| AppError::internal("快照文件已经关闭"))?;
        encoder
            .write_all(&self.buffer)
            .map_err(|err| io("写快照文件失败", err))?;
        self.buffer.clear();
        Ok(())
    }

    /// 写完：把压缩流的尾巴补上并落盘。
    fn finish(mut self) -> Result<(), AppError> {
        self.flush()?;
        let encoder = self
            .encoder
            .take()
            .ok_or_else(|| AppError::internal("快照文件已经关闭"))?;
        let writer = encoder.finish().map_err(|err| io("写快照文件失败", err))?;
        let file = writer
            .into_inner()
            .map_err(|err| io("写快照文件失败", err.into_error()))?;
        file.sync_all().map_err(|err| io("快照文件落盘失败", err))?;
        Ok(())
    }
}

async fn write_snapshot(
    path: &Path,
    db: &dyn DbDriver,
    table: &ImageTable,
    header: SnapshotHeader,
    limit_bytes: u64,
) -> Result<(u64, u64), AppError> {
    let mut writing = Writing::open(path, &header)?;
    let table_name = header.table.clone();
    let rows = {
        let mut sink = |rows: Vec<Vec<DbCell>>| -> Result<(), AppError> {
            for row in &rows {
                writing.push(row)?;
            }
            // 体积按压缩前的字节数算：上限的含义不随数据的可压缩程度变化
            if writing.bytes > limit_bytes {
                return Err(too_large(&table_name, (limit_bytes / (1 << 20)).max(1)));
            }
            Ok(())
        };
        db.snapshot_rows(table, &mut sink).await?
    };
    let bytes = writing.bytes;
    writing.finish()?;
    Ok((rows, bytes))
}
