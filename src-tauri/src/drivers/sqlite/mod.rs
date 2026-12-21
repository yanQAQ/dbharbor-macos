//! SQLite 驱动（rusqlite + 随包编译的 SQLite，保证各台机器上的行为一致）。
//!
//! rusqlite 的调用是阻塞的：这里把它们挪到 tokio 的阻塞线程池里，一条连接同时只跑一个操作
//! （由 [`SqliteDriver::conn`] 上的锁保证），异步运行时的工作线程不会被文件读写占住。

mod changes;
mod guard;
mod query;
mod schema;

use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use rusqlite::{Connection, OpenFlags};

use crate::{
    drivers::{
        grid::RowLocator,
        guard::{Batch, GuardHook, RawRows},
        quote_ident, BuiltStatement, Captured, DbDriver, DbObject, DbValue, Dialect, DriverResult,
        ImageTable, ResultSet, RowImage, SchemaEntry, SessionLimits, TableChangeset, TableQuery,
        TableStructure, TxPlan,
    },
    error::{AppError, ErrorCode},
};

/// 每执行这么多个虚拟机指令，检查一次语句有没有超时。
const PROGRESS_OPS: i32 = 1_000;
/// 没有语句在计时时的截止时刻。
const NO_DEADLINE: u64 = u64::MAX;

/// 打开方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    /// 以 `SQLITE_OPEN_READ_ONLY` 打开，并额外设置 `PRAGMA query_only = ON`。
    /// 只读由 SQLite 自己强制执行，不依赖我们的判断。
    ReadOnly,
    /// 以读写方式打开，但**不带** `CREATE`：文件不存在时直接报错，绝不悄悄新建一个空库。
    ReadWrite,
}

/// SQLite 自己没有语句超时。这里注册一个进度回调：语句执行期间它被周期性调用，
/// 发现超过了截止时刻就返回"中止"，SQLite 随即以 `SQLITE_INTERRUPT` 打断这条语句。
#[derive(Debug, Clone)]
struct StatementTimer {
    /// 当前语句的截止时刻（相对 `started` 的毫秒数）。
    deadline: Arc<AtomicU64>,
    started: Instant,
    timeout: Duration,
}

impl StatementTimer {
    fn install(conn: &mut Connection, timeout: Duration) -> DriverResult<Self> {
        let timer = Self {
            deadline: Arc::new(AtomicU64::new(NO_DEADLINE)),
            started: Instant::now(),
            timeout,
        };
        let deadline = Arc::clone(&timer.deadline);
        let started = timer.started;
        conn.progress_handler(
            PROGRESS_OPS,
            Some(move || {
                crate::jobs::stopped()
                    || started.elapsed().as_millis() as u64 >= deadline.load(Ordering::Relaxed)
            }),
        )
        .map_err(sqlite_error("设置语句超时失败"))?;
        Ok(timer)
    }

    /// 给一条语句计时。`run` 返回（包括 panic 展开）时都会取消计时，不会误伤后面的语句。
    fn run<T>(&self, run: impl FnOnce() -> T) -> T {
        self.deadline.store(
            (self.started.elapsed() + self.timeout).as_millis() as u64,
            Ordering::Relaxed,
        );
        struct Disarm<'a>(&'a AtomicU64);
        impl Drop for Disarm<'_> {
            fn drop(&mut self) {
                self.0.store(NO_DEADLINE, Ordering::Relaxed);
            }
        }
        let _disarm = Disarm(&self.deadline);
        run()
    }
}

#[derive(Debug)]
pub struct SqliteDriver {
    conn: Arc<Mutex<Connection>>,
    read_only: bool,
    timer: StatementTimer,
}

/// 把统一值类型交给 rusqlite 绑定。值一律走参数，不做任何文本拼接。
impl rusqlite::ToSql for DbValue {
    fn to_sql(&self, assign: rusqlite::types::Assign<'_>) -> rusqlite::Result<()> {
        use rusqlite::types::ValueRef;
        let value = match self {
            DbValue::Null => ValueRef::Null,
            DbValue::Int(v) => ValueRef::Integer(*v),
            // SQLite 没有布尔类型，按整数存
            DbValue::Bool(v) => ValueRef::Integer(i64::from(*v)),
            DbValue::Float(v) => ValueRef::Real(*v),
            DbValue::Text(s) => ValueRef::Text(s.as_bytes()),
            DbValue::Bytes(b) => ValueRef::Blob(b),
            // 这几种值写进 SQLite 之前就被 `changes::check_value` 拦下了，走不到这里
            DbValue::UInt(_) | DbValue::Typed(_, _) => {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                    std::io::Error::other("这种类型的值不能写进 SQLite"),
                )));
            }
        };
        value.to_sql(assign)
    }
}

fn poisoned() -> AppError {
    AppError::internal("数据库连接状态异常，请重新连接")
}

fn lock(conn: &Mutex<Connection>) -> Result<MutexGuard<'_, Connection>, AppError> {
    conn.lock().map_err(|_| poisoned())
}

// 任务可能排在长查询后面。等待期间也要响应取消，不能打断当前持锁的操作。
fn lock_for_read(conn: &Mutex<Connection>) -> Result<MutexGuard<'_, Connection>, AppError> {
    let Some(job) = crate::jobs::current() else {
        return lock(conn);
    };
    loop {
        job.check()?;
        match conn.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::Poisoned(_)) => return Err(poisoned()),
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(20))
            }
        }
    }
}

impl SqliteDriver {
    /// 用默认的时间上限打开（测试用；应用里走 `open_with_limits`）。
    #[cfg(test)]
    pub(crate) async fn open(path: PathBuf, mode: OpenMode) -> DriverResult<Self> {
        Self::open_with_limits(path, mode, SessionLimits::default()).await
    }

    /// `limits.lock_timeout` 决定文件被别的进程占用时等多久；`limits.statement_timeout` 是单条语句的上限。
    pub async fn open_with_limits(
        path: PathBuf,
        mode: OpenMode,
        limits: SessionLimits,
    ) -> DriverResult<Self> {
        tokio::task::spawn_blocking(move || Self::open_blocking(&path, mode, limits))
            .await
            .map_err(|_| AppError::internal("打开数据库的操作异常终止"))?
    }

    fn open_blocking(path: &Path, mode: OpenMode, limits: SessionLimits) -> DriverResult<Self> {
        if !path.is_file() {
            let reason = if path.exists() {
                format!("不是文件，无法当作数据库打开：{}", path.display())
            } else {
                format!("数据库文件不存在：{}", path.display())
            };
            return Err(AppError::new(ErrorCode::NotFound, reason));
        }

        let flags = match mode {
            OpenMode::ReadOnly => OpenFlags::SQLITE_OPEN_READ_ONLY,
            OpenMode::ReadWrite => OpenFlags::SQLITE_OPEN_READ_WRITE,
        };
        let mut conn =
            Connection::open_with_flags(path, flags).map_err(sqlite_error("无法打开数据库文件"))?;
        conn.busy_timeout(limits.lock_timeout)
            .map_err(sqlite_error("设置数据库忙等待超时失败"))?;
        let timer = StatementTimer::install(&mut conn, limits.statement_timeout)?;
        // SQLite 打开文件时不读文件头：一个根本不是数据库的文件要到第一次查询才报错。
        // 这里主动读一次，让"连接 / 测试连接"当场给出明确的错误，而不是等用户点开表才发现。
        timer
            .run(|| {
                conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| {
                    row.get::<_, i64>(0)
                })
            })
            .map_err(sqlite_error("无法打开数据库文件"))?;
        // 外键检查显式打开：SQLite 自带的默认值取决于编译选项（ bundled 的构建是开的，系统的库多半是关的），
        // 不能听凭运气。关掉的话，违反外键的写入会被数据库悄悄接受，留下孤儿行；
        // 安全闸门也按"检查开着"来评估级联改动（见 `safety::service`）。
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .map_err(sqlite_error("设置外键检查失败"))?;
        if mode == OpenMode::ReadOnly {
            conn.execute_batch("PRAGMA query_only = ON;")
                .map_err(sqlite_error("设置只读模式失败"))?;
        }

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            read_only: mode == OpenMode::ReadOnly,
            timer,
        })
    }

    /// 在阻塞线程池里跑一次不需要修改连接状态的操作（查询、内省）。
    async fn read<T, F>(&self, job: F) -> DriverResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> DriverResult<T> + Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        let timer = self.timer.clone();
        crate::jobs::phase(crate::jobs::Phase::Queued);
        let task = crate::jobs::current();
        tokio::task::spawn_blocking(move || {
            crate::jobs::blocking(task, || {
                let guard = lock_for_read(&conn)?;
                crate::jobs::phase(crate::jobs::Phase::Executing);
                timer.run(|| job(&guard))
            })
        })
        .await
        .map_err(|_| AppError::internal("数据库操作异常终止，请重新连接"))?
    }
}

/// 新建一个空的 SQLite 数据库文件。这是**唯一**会创建数据库文件的入口。
pub fn create_file(path: &Path) -> DriverResult<()> {
    if path.exists() {
        return Err(AppError::new(
            ErrorCode::Validation,
            format!("文件已存在：{}", path.display()),
        ));
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
    .map_err(sqlite_error("无法新建数据库文件"))?;
    // 只是打开并不会在磁盘上生成文件，要写一次让空库真正落盘
    conn.execute_batch("PRAGMA user_version = 0;")
        .map_err(sqlite_error("无法写入新建的数据库文件"))?;
    drop(conn);

    if !path.is_file() {
        return Err(AppError::internal(format!(
            "新建的数据库文件没有生成：{}",
            path.display()
        )));
    }
    Ok(())
}

/// 常见的 SQLite 错误码对应的原因，写成用户看得懂的中文；其余保留 SQLite 的原文
/// （例如 `UNIQUE constraint failed: users.email`，它指出了具体是哪个约束）。
fn explain(err: &rusqlite::Error) -> String {
    use rusqlite::ffi::ErrorCode;
    let rusqlite::Error::SqliteFailure(code, _) = err else {
        return format!("SQLite：{err}");
    };
    match code.code {
        ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => {
            "数据库文件正被其他程序占用，请稍后再试".to_string()
        }
        ErrorCode::OperationInterrupted => "语句超过了允许的执行时间，已中止".to_string(),
        ErrorCode::ReadOnly => "数据库文件或它所在的位置不允许写入".to_string(),
        ErrorCode::NotADatabase => {
            "这个文件不是 SQLite 数据库，可能已损坏或采用了别的格式".to_string()
        }
        ErrorCode::DatabaseCorrupt => "数据库文件已损坏".to_string(),
        ErrorCode::CannotOpen => "找不到或无法打开数据库文件".to_string(),
        ErrorCode::PermissionDenied => "没有访问这个数据库文件的权限".to_string(),
        ErrorCode::DiskFull => "磁盘空间已满".to_string(),
        _ => format!("SQLite：{err}"),
    }
}

/// 统一把驱动错误转成面向用户的错误，并在 details 里带上 SQLite 的错误码供界面分支。
pub(crate) fn sqlite_error(context: &str) -> impl FnOnce(rusqlite::Error) -> AppError + '_ {
    move |err| {
        // details 里放稳定的错误码名字（如 DatabaseBusy），界面可以据此分支
        let (interrupted, code) = match &err {
            rusqlite::Error::SqliteFailure(failure, _)
                if failure.code == rusqlite::ErrorCode::OperationInterrupted =>
            {
                (true, Some("OperationInterrupted".to_string()))
            }
            rusqlite::Error::SqliteFailure(failure, _) => {
                (false, Some(format!("{:?}", failure.code)))
            }
            _ => (false, None),
        };
        // 被进度回调打断的语句是"超时"，不是数据库故障：界面按超时提示
        let context_code = if interrupted {
            ErrorCode::Timeout
        } else {
            ErrorCode::Database
        };
        AppError::with_details(
            context_code,
            format!("{context}（{}）", explain(&err)),
            serde_json::json!({ "sqlite": code }),
        )
    }
}

fn read_only_error() -> AppError {
    AppError::new(ErrorCode::ReadOnly, "这是一个只读连接，不能修改数据")
}

/// 怎么定位这张表里的行：主键、隐式 `rowid`，或者定位不了。
pub(crate) fn locator_of(info: &TableStructure) -> DriverResult<RowLocator> {
    let Some(keys) = info.key_columns.as_deref() else {
        return Ok(RowLocator::None);
    };
    // SQLite 的 rowid 在两次读取之间不会被别的会话改掉（除非 VACUUM），单靠它定位即可
    if matches!(keys, [key] if key == "rowid") {
        return Ok(RowLocator::Hidden {
            select: quote_ident("rowid"),
            expr: quote_ident("rowid"),
            guard: false,
            compare: Vec::new(),
        });
    }
    let columns = keys
        .iter()
        .map(|key| {
            info.columns
                .iter()
                .position(|column| column.name == *key)
                .ok_or_else(|| AppError::internal(format!("定位列「{key}」不在列清单里")))
        })
        .collect::<DriverResult<Vec<_>>>()?;
    Ok(RowLocator::Key { columns })
}

#[async_trait]
impl DbDriver for SqliteDriver {
    fn engine_label(&self) -> String {
        format!("SQLite {}", rusqlite::version())
    }

    async fn list_objects(&self) -> DriverResult<Vec<DbObject>> {
        self.read(schema::list_objects).await
    }

    async fn completion_schema(&self) -> DriverResult<Vec<SchemaEntry>> {
        self.read(schema::completion_schema).await
    }

    async fn table_structure(&self, table: &str) -> DriverResult<TableStructure> {
        let read_only = self.read_only;
        let table = table.to_string();
        self.read(move |conn| {
            let mut info = schema::load_structure(conn, &table)?;
            info.editable &= !read_only;
            Ok(info)
        })
        .await
    }

    async fn diagram_tables(&self, names: &[String]) -> DriverResult<super::DiagramTables> {
        let names = names.to_vec();
        self.read(move |conn| schema::diagram_tables(conn, &names))
            .await
    }

    async fn object_ddl(&self, object: &DbObject) -> DriverResult<String> {
        let object = object.clone();
        self.read(move |conn| schema::object_ddl(conn, &object))
            .await
    }

    async fn query(&self, query: &TableQuery) -> DriverResult<ResultSet> {
        let query = query.clone();
        self.read(move |conn| query::execute(conn, &query)).await
    }

    async fn build_changes(&self, changes: &TableChangeset) -> DriverResult<Vec<BuiltStatement>> {
        if self.read_only {
            return Err(read_only_error());
        }
        let changes = changes.clone();
        self.read(move |conn| {
            let info = schema::load_structure(conn, &changes.table)?;
            changes::build_statements(&info, &changes)
        })
        .await
    }

    fn dialect(&self) -> Dialect {
        Dialect::Sqlite
    }

    async fn database_name(&self) -> DriverResult<String> {
        self.read(|conn| {
            Ok(conn
                .path()
                .and_then(|path| std::path::Path::new(path).file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "memory".to_string()))
        })
        .await
    }

    async fn image_table(&self, table: &str) -> DriverResult<ImageTable> {
        let table = table.to_string();
        self.read(move |conn| guard::image_table(conn, &table))
            .await
    }

    async fn guarded_write(
        &self,
        plan: std::sync::Arc<TxPlan>,
        hook: GuardHook,
    ) -> DriverResult<Captured> {
        if self.read_only {
            return Err(read_only_error());
        }
        guard::guarded_write(self, plan, hook).await
    }

    async fn read_raw(
        &self,
        sql: &str,
        params: &[DbValue],
        limit: u64,
        wrap: bool,
    ) -> DriverResult<RawRows> {
        let sql = sql.to_string();
        let params = params.to_vec();
        self.read(move |conn| guard::read_raw(conn, &sql, &params, limit, wrap))
            .await
    }

    async fn snapshot_rows(
        &self,
        table: &ImageTable,
        sink: &mut (dyn FnMut(Vec<RowImage>) -> DriverResult<()> + Send),
    ) -> DriverResult<u64> {
        let conn = Arc::clone(&self.conn);
        let table = table.clone();
        // 读取在阻塞线程池里，调用方的 `sink` 留在异步这一侧：中间用一个只容一批的通道衔接。
        // 通道满了读线程就等（不把整张表堆进内存）；这一侧不收了（`sink` 报错后通道被丢弃），
        // 读线程下一次发送就失败并停下。
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<Batch>(1);
        let reading = tokio::task::spawn_blocking(move || {
            let conn = lock(&conn)?;
            guard::stream_rows(&conn, &table, |batch| {
                sender
                    .blocking_send(batch)
                    .map_err(|_| AppError::internal("读取整表数据中止"))
            })
        });
        let sinking = async move {
            while let Some(batch) = receiver.recv().await {
                sink(batch?)?;
            }
            Ok::<(), AppError>(())
        };
        let (read, sunk) = tokio::join!(reading, sinking);
        sunk?;
        read.map_err(|_| AppError::internal("数据库操作异常终止，请重新连接"))?
    }

    async fn stream_csv(
        &self,
        sql: String,
        sink: crate::drivers::csv::CsvSink,
    ) -> DriverResult<()> {
        if !self.read_only {
            return Err(read_only_error());
        }
        self.read(move |conn| guard::stream_csv(conn, &sql, sink))
            .await
    }

    async fn stream_table(
        &self,
        table: &ImageTable,
        tx: tokio::sync::mpsc::Sender<Vec<RowImage>>,
    ) -> DriverResult<u64> {
        let conn = Arc::clone(&self.conn);
        let table = table.clone();
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<Batch>(1);
        let task = crate::jobs::current();
        let reading = tokio::task::spawn_blocking(move || {
            crate::jobs::blocking(task, || {
                crate::jobs::phase(crate::jobs::Phase::Queued);
                let conn = lock_for_read(&conn)?;
                crate::jobs::phase(crate::jobs::Phase::Executing);
                guard::stream_rows(&conn, &table, |batch| {
                    sender
                        .blocking_send(batch)
                        .map_err(|_| AppError::internal("读取整表数据中止"))
                })
            })
        });
        let forwarding = async move {
            while let Some(batch) = receiver.recv().await {
                if tx.send(batch?).await.is_err() {
                    return Err(AppError::internal("导出写入线程已中止"));
                }
            }
            Ok::<(), AppError>(())
        };
        let (read, fwd) = tokio::join!(reading, forwarding);
        fwd?;
        read.map_err(|_| AppError::internal("数据库操作异常终止，请重新连接"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn open_rw(path: &Path) -> SqliteDriver {
        SqliteDriver::open(path.to_path_buf(), OpenMode::ReadWrite)
            .await
            .unwrap()
    }

    async fn open_rw_err(path: &Path) -> AppError {
        SqliteDriver::open(path.to_path_buf(), OpenMode::ReadWrite)
            .await
            .unwrap_err()
    }

    /// 可写连接上的只读路径（`read_raw`）：写语句一条都不执行，DML 和 DDL 都由数据库自己拒绝
    /// （临时的 `PRAGMA query_only`）。这是分级器之外独立的一道：就算一条写语句被误判成读，
    /// 走到这里也执行不了。数据直接读文件核对。
    #[tokio::test]
    async fn the_read_path_refuses_dml_and_ddl_even_on_a_read_write_connection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rp.db");
        create_file(&path).unwrap();
        let driver = open_rw(&path).await;
        test_support::raw_sql(
            &driver,
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT);
                 INSERT INTO items VALUES (1, '原值')",
        );
        for sql in [
            "UPDATE items SET name = '绕过' WHERE id = 1",
            "INSERT INTO items VALUES (2, 'x')",
            "DELETE FROM items WHERE id = 1",
            "ALTER TABLE items ADD COLUMN extra INTEGER",
            "DROP TABLE items",
        ] {
            let err = driver
                .read_raw(sql, &[], 10, false)
                .await
                .expect_err(&format!("只读路径必须拒绝：{sql}"));
            assert!(
                err.message.contains("不允许写入"),
                "{sql} → {}",
                err.message
            );
        }
        // 直接读文件：数据一个字节没变，表也还在
        let file = rusqlite::Connection::open(&path).unwrap();
        let name: String = file
            .query_row("SELECT name FROM items WHERE id = 1", [], |row| row.get(0))
            .unwrap();
        assert_eq!(name, "原值");
        let count: i64 = file
            .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let columns: i64 = file
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('items')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(columns, 2, "没有多出列");
        // 读完之后只读模式切回去了：照常可读可写
        let rows = driver
            .read_raw("SELECT id FROM items", &[], 10, true)
            .await
            .unwrap();
        assert_eq!(rows.rows.len(), 1);
        test_support::raw_sql(&driver, "INSERT INTO items VALUES (3, '正常写入')");
        let count: i64 = file
            .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }

    #[tokio::test]
    async fn create_file_makes_a_real_empty_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.db");

        create_file(&path).unwrap();
        assert!(path.is_file(), "新建后文件应当存在");
        assert!(
            std::fs::metadata(&path).unwrap().len() > 0,
            "空库也应有文件头"
        );

        let driver = open_rw(&path).await;
        assert_eq!(
            driver.engine_label(),
            format!("SQLite {}", rusqlite::version())
        );
        assert!(driver.list_objects().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn create_file_refuses_to_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.db");
        create_file(&path).unwrap();
        let before = std::fs::read(&path).unwrap();

        let err = create_file(&path).unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert_eq!(std::fs::read(&path).unwrap(), before, "已有文件不能被动过");
    }

    #[tokio::test]
    async fn opening_a_missing_file_never_creates_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.db");

        for mode in [OpenMode::ReadOnly, OpenMode::ReadWrite] {
            let err = SqliteDriver::open(path.clone(), mode).await.unwrap_err();
            assert_eq!(err.code, ErrorCode::NotFound, "{mode:?}");
            assert!(err.message.contains("数据库文件不存在"), "{}", err.message);
        }
        assert!(!path.exists(), "打开不存在的文件不能顺手新建");
    }

    #[tokio::test]
    async fn a_directory_is_rejected_with_a_clear_message() {
        let dir = tempfile::tempdir().unwrap();
        let err = open_rw_err(dir.path()).await;
        assert_eq!(err.code, ErrorCode::NotFound);
        assert!(err.message.contains("不是文件"), "{}", err.message);
    }

    #[tokio::test]
    async fn a_file_that_is_not_a_database_fails_to_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "这不是一个数据库，只是一段普通文字。").unwrap();

        let err = open_rw_err(&path).await;
        assert_eq!(err.code, ErrorCode::Database);
        assert!(
            err.message.contains("不是 SQLite 数据库"),
            "{}",
            err.message
        );
    }

    #[tokio::test]
    async fn statements_that_exceed_the_timeout_are_interrupted_and_the_connection_survives() {
        let (dir, path, writer) = crate::drivers::sqlite::test_support::fixture().await;
        drop(writer);
        let limits = SessionLimits {
            statement_timeout: Duration::from_millis(300),
            lock_timeout: Duration::from_secs(5),
        };
        let driver = SqliteDriver::open_with_limits(path, OpenMode::ReadWrite, limits)
            .await
            .unwrap();

        // 一条跑不到头的递归查询
        let endless = "WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM c WHERE x < 100000000000) \
                       SELECT count(*) FROM c";
        let started = Instant::now();
        let err = driver
            .read(move |conn| {
                conn.query_row(endless, [], |row| row.get::<_, i64>(0))
                    .map_err(sqlite_error("读取数据失败"))
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Timeout, "{}", err.message);
        assert!(
            err.message.contains("超过了允许的执行时间"),
            "{}",
            err.message
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "应当在超时后很快返回，实际用了 {:?}",
            started.elapsed()
        );

        // 连接还能用；计时已经取消，正常的查询不会被上一条语句的超时误伤
        // （样例库：11 张表、1 个视图、2 个索引、1 个触发器）
        assert_eq!(driver.list_objects().await.unwrap().len(), 15);
        assert!(dir.path().join("sample.db").is_file());
    }

    #[test]
    fn sqlite_errors_are_explained_in_chinese_and_keep_the_code() {
        let busy = sqlite_error("执行失败")(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        ));
        assert_eq!(busy.code, ErrorCode::Database);
        assert_eq!(
            busy.message,
            "执行失败（数据库文件正被其他程序占用，请稍后再试）"
        );
        assert_eq!(
            busy.details,
            Some(serde_json::json!({ "sqlite": "DatabaseBusy" }))
        );

        // 没有专门翻译的错误保留 SQLite 原文，因为它指出了具体是哪个约束
        let other = sqlite_error("执行失败")(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
            Some("UNIQUE constraint failed: users.email".to_string()),
        ));
        assert_eq!(
            other.message,
            "执行失败（SQLite：UNIQUE constraint failed: users.email）"
        );
    }
}

/// 驱动测试共用的夹具。
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::{create_file, OpenMode, SqliteDriver};

    pub const JSON_TEXT: &str = r#"{"a":1,"b":[true,null]}"#;

    /// 一份覆盖 P1 各种形状的样例库：自增主键、无主键、复合主键 WITHOUT ROWID、生成列、
    /// 外键与默认值、带引号和空格的名字、视图、索引、触发器、全文索引（含影子表）、各种特殊值。
    pub const SAMPLE_DB: &str = r#"
CREATE TABLE users (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    email TEXT UNIQUE,
    score REAL,
    profile JSON,
    avatar BLOB,
    note TEXT
);
CREATE TABLE teams (id INTEGER PRIMARY KEY, name TEXT);
CREATE TABLE members (
    team_id INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id),
    role TEXT NOT NULL DEFAULT 'member',
    joined_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    CONSTRAINT members_pk PRIMARY KEY (team_id, user_id)
);
CREATE TABLE computed (n INTEGER, doubled INTEGER GENERATED ALWAYS AS (n * 2) STORED);
CREATE TABLE kv (k TEXT, v TEXT, PRIMARY KEY (k, v)) WITHOUT ROWID;
CREATE TABLE kinds (n TEXT, big INTEGER, ratio REAL, blob BLOB, json JSON, long TEXT);
CREATE TABLE numbers (n INTEGER PRIMARY KEY);
CREATE TABLE ties (id INTEGER PRIMARY KEY, grp TEXT);
CREATE TABLE tags (label TEXT NOT NULL);
CREATE TABLE "odd ""table""" ("with space" TEXT, "select" INTEGER);
CREATE VIRTUAL TABLE notes USING fts5(body);
CREATE VIEW active_users AS SELECT id, name FROM users WHERE score > 50;
CREATE INDEX users_score ON users(score);
CREATE UNIQUE INDEX users_email_idx ON users(email);
CREATE TRIGGER users_log AFTER INSERT ON users
BEGIN SELECT 1; END;

INSERT INTO users (id, name, email, score, profile, avatar, note) VALUES
    (1, 'Alice', 'alice@example.com', 91.5, '{"theme":"dark"}', X'89504E47', '第一条备注'),
    (2, 'Bob', NULL, 12.25, '{"theme":"light"}', NULL, NULL),
    (3, 'Carol', 'carol@example.com', 60, NULL, X'00', '多行
文本'),
    (4, 'Dave', 'dave@example.com', 75, '{"theme":"dark","locale":"zh"}', NULL, NULL),
    (5, 'Eve', NULL, NULL, NULL, NULL, NULL),
    (6, 'Pct', NULL, NULL, NULL, NULL, '增长 100%_done'),
    (7, 'Near', NULL, 1, NULL, NULL, '100Xdone');
INSERT INTO teams (id, name) VALUES (1, '核心'), (2, '外部');
INSERT INTO members (team_id, user_id) VALUES (1, 1), (1, 2), (2, 3);
INSERT INTO computed (n) VALUES (21), (5);
INSERT INTO kv VALUES ('a', '1'), ('a', '2'), ('b', '1');
INSERT INTO kinds VALUES
    (NULL, 9223372036854775807, 0.1, X'00FF41', '{"a":1,"b":[true,null]}',
        replace(printf('%.5000c', 'x'), 'x', '长'));
INSERT INTO numbers (n) VALUES (1), (2), (3), (4), (5), (6), (7), (8);
INSERT INTO ties VALUES (1, 'x'), (2, 'x'), (3, 'x'), (4, 'y'), (5, 'y');
INSERT INTO tags (label) VALUES ('alpha'), ('beta'), ('gamma');
INSERT INTO "odd ""table""" VALUES ('a', 1), ('b', 2);
INSERT INTO notes (rowid, body) VALUES (1, 'hello world'), (2, '再见');
"#;

    /// 建一个临时文件数据库并灌入 [`SAMPLE_DB`]。
    ///
    /// 返回的 `TempDir` 必须在数据库使用期间一直存活，否则目录连同数据库文件会被清掉。
    pub async fn fixture() -> (TempDir, PathBuf, SqliteDriver) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.db");
        create_file(&path).unwrap();
        let driver = SqliteDriver::open(path.clone(), OpenMode::ReadWrite)
            .await
            .unwrap();
        raw_sql(&driver, SAMPLE_DB);
        (dir, path, driver)
    }

    /// 绕过驱动接口直接执行 SQL，用来准备数据或断言结果。
    pub fn raw_sql(driver: &SqliteDriver, sql: &str) {
        driver.conn.lock().unwrap().execute_batch(sql).unwrap();
    }

    /// 取第一条查询结果的第一列并转成文本，用来断言"数据确实变了"。
    pub fn scalar(driver: &SqliteDriver, sql: &str) -> String {
        let value = driver
            .conn
            .lock()
            .unwrap()
            .query_row(sql, [], |row| row.get::<_, rusqlite::types::Value>(0))
            .unwrap();
        match value {
            rusqlite::types::Value::Null => "NULL".to_string(),
            rusqlite::types::Value::Integer(v) => v.to_string(),
            rusqlite::types::Value::Real(v) => v.to_string(),
            rusqlite::types::Value::Text(v) => v,
            rusqlite::types::Value::Blob(v) => format!("{v:x?}"),
        }
    }
}
