//! SQLite 上的受保护事务、受保护的读取与整表读取。
//!
//! SQLite 的调用是同步的，rusqlite 的事务又只能在创建它的线程上使用。一次受保护的事务因此
//! 分成两头：事务本身（连同连接锁）从头到尾留在一个阻塞线程上，只听通道里的指令；步骤机跑在
//! 异步这一侧，通过通道发指令、等结果。异步一侧被取消或出错时通道随之关闭，阻塞线程发现后
//! 丢弃事务，rusqlite 立即回滚——不会留下一个敞着的事务。
//!
//! `BEGIN IMMEDIATE` 在事务开始时就拿到写入锁，所以读镜像不需要（也不支持）`FOR UPDATE`。

use std::sync::Arc;

use async_trait::async_trait;
use rusqlite::{params_from_iter, Connection, Transaction, TransactionBehavior};
use tokio::sync::{mpsc, oneshot};

use super::{lock, query::read_value, schema, sqlite_error, SqliteDriver, StatementTimer};
use crate::{
    drivers::{
        guard::{
            limit_wrap, run_plan, Batch, Executor, GuardHook, ImageTable, RawColumn, RawRows,
            RowImage, TxPlan, WriteStep, BATCH_ROWS,
        },
        quote_ident, Captured, DbCell, DbValue, Dialect, DriverResult,
    },
    error::AppError,
};

pub(crate) fn image_table(conn: &Connection, table: &str) -> DriverResult<ImageTable> {
    let info = schema::load_structure(conn, table)?;
    let locator = super::locator_of(&info)?;
    // 单列的 INTEGER PRIMARY KEY 就是 rowid 的别名：没填它时数据库自动分配
    let auto_key = match &locator {
        super::RowLocator::Hidden { guard: false, .. } => true,
        super::RowLocator::Key { columns } => {
            columns.len() == 1
                && info.columns[columns[0]]
                    .declared_type
                    .eq_ignore_ascii_case("INTEGER")
        }
        _ => false,
    };
    let mut select: Vec<String> = info
        .columns
        .iter()
        .map(|column| quote_ident(&column.name))
        .collect();
    let compare = select.clone();
    if matches!(locator, super::RowLocator::Hidden { .. }) {
        select.push(quote_ident("rowid"));
    }
    Ok(ImageTable {
        name: table.to_string(),
        info,
        qualified: quote_ident(table),
        select,
        compare,
        kinds: Vec::new(),
        locator,
        auto_key,
    })
}

/// 取一行里的前 `width` 列。
fn cells_of(row: &rusqlite::Row<'_>, width: usize) -> rusqlite::Result<Vec<DbCell>> {
    (0..width)
        .map(|index| Ok(read_value(row.get_ref(index)?).to_cell()))
        .collect()
}

// ---------------------------------------------------------------------------
// 受保护的事务
// ---------------------------------------------------------------------------

/// 异步一侧发给事务线程的指令。
enum Command {
    Read {
        sql: String,
        params: Vec<DbValue>,
        width: usize,
        reply: oneshot::Sender<DriverResult<Vec<RowImage>>>,
    },
    Write(Box<WriteStep>, oneshot::Sender<DriverResult<u64>>),
    InsertId(oneshot::Sender<DriverResult<i64>>),
    Commit(oneshot::Sender<DriverResult<()>>),
}

fn closed() -> AppError {
    AppError::internal("数据库事务意外中止，请重新连接后刷新数据")
}

/// 步骤机眼里的执行器：每一步都变成一条指令，发给事务线程并等结果。
struct SqliteExec {
    commands: mpsc::Sender<Command>,
}

#[async_trait]
impl Executor for SqliteExec {
    type Error = AppError;

    async fn read(
        &mut self,
        sql: &str,
        params: &[DbValue],
        table: &ImageTable,
    ) -> DriverResult<Vec<RowImage>> {
        let (reply, done) = oneshot::channel();
        self.commands
            .send(Command::Read {
                sql: sql.to_string(),
                params: params.to_vec(),
                width: table.width(),
                reply,
            })
            .await
            .map_err(|_| closed())?;
        done.await.map_err(|_| closed())?
    }

    async fn write(&mut self, step: &WriteStep) -> DriverResult<u64> {
        let (reply, done) = oneshot::channel();
        self.commands
            .send(Command::Write(Box::new(step.clone()), reply))
            .await
            .map_err(|_| closed())?;
        done.await.map_err(|_| closed())?
    }

    async fn last_insert_id(&mut self) -> DriverResult<i64> {
        let (reply, done) = oneshot::channel();
        self.commands
            .send(Command::InsertId(reply))
            .await
            .map_err(|_| closed())?;
        done.await.map_err(|_| closed())?
    }
}

/// 事务线程：开着事务等指令，直到提交或者通道关闭（那时丢弃事务，随即回滚）。
fn serve(
    conn: &mut Connection,
    timer: &StatementTimer,
    mut commands: mpsc::Receiver<Command>,
) -> DriverResult<()> {
    // IMMEDIATE：一开始就拿到写入锁，读到的镜像到写入之间不会有别人插进来改
    let tx = timer
        .run(|| conn.transaction_with_behavior(TransactionBehavior::Immediate))
        .map_err(sqlite_error("开启事务失败"))?;
    while let Some(command) = commands.blocking_recv() {
        match command {
            Command::Read {
                sql,
                params,
                width,
                reply,
            } => {
                let _ = reply.send(timer.run(|| read_rows(&tx, &sql, &params, width)));
            }
            Command::Write(step, reply) => {
                let _ = reply.send(timer.run(|| write_row(&tx, &step)));
            }
            Command::InsertId(reply) => {
                let _ = reply.send(timer.run(|| last_insert_rowid(&tx)));
            }
            Command::Commit(reply) => {
                // 提交之后这条连接上不再有未完成的事务
                let _ = reply.send(
                    timer
                        .run(|| tx.commit())
                        .map_err(sqlite_error("提交事务失败")),
                );
                return Ok(());
            }
        }
    }
    // 走到这里说明通道关闭了：`tx` 在这里被丢弃，rusqlite 随即回滚
    Ok(())
}

fn read_rows(
    tx: &Transaction<'_>,
    sql: &str,
    params: &[DbValue],
    width: usize,
) -> DriverResult<Vec<RowImage>> {
    let mut stmt = tx.prepare(sql).map_err(sqlite_error("读取数据失败"))?;
    let rows = stmt
        .query_map(params_from_iter(params), |row| cells_of(row, width))
        .map_err(sqlite_error("读取数据失败"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(sqlite_error("读取数据失败"))
}

fn write_row(tx: &Transaction<'_>, step: &WriteStep) -> DriverResult<u64> {
    let mut prepared = tx
        .prepare(&step.sql)
        .map_err(sqlite_error("执行修改失败"))?;
    // 被拉黑的查询按最高风险走到这里：它们有结果集，把行读到头，不算影响行数
    if prepared.column_names().next().is_none() {
        let affected = prepared
            .execute(params_from_iter(&step.params))
            .map_err(sqlite_error("执行修改失败"))?;
        return u64::try_from(affected)
            .map_err(|_| AppError::internal("影响行数超出了能表示的范围"));
    }
    let mut rows = prepared
        .query(params_from_iter(&step.params))
        .map_err(sqlite_error("执行修改失败"))?;
    while rows.next().map_err(sqlite_error("读取数据失败"))?.is_some() {}
    Ok(0)
}

fn last_insert_rowid(tx: &Transaction<'_>) -> DriverResult<i64> {
    tx.query_row("SELECT last_insert_rowid()", [], |row| row.get(0))
        .map_err(sqlite_error("读取自增主键失败"))
}

pub(super) async fn guarded_write(
    driver: &SqliteDriver,
    plan: Arc<TxPlan>,
    hook: GuardHook,
) -> DriverResult<Captured> {
    let conn = Arc::clone(&driver.conn);
    let timer = driver.timer.clone();
    let (sender, commands) = mpsc::channel::<Command>(1);
    let serving = tokio::task::spawn_blocking(move || {
        let mut conn = lock(&conn)?;
        serve(&mut conn, &timer, commands)
    });
    let mut exec = SqliteExec {
        commands: sender.clone(),
    };
    let outcome = run_plan(&plan, &hook, &mut exec).await;
    match outcome {
        Ok(captured) => {
            let (reply, done) = oneshot::channel();
            sender
                .send(Command::Commit(reply))
                .await
                .map_err(|_| closed())?;
            done.await.map_err(|_| closed())??;
            drop(exec);
            drop(sender);
            serving
                .await
                .map_err(|_| AppError::internal("数据库操作异常终止，请重新连接"))??;
            Ok(captured)
        }
        // `sender` 随之丢弃：事务线程发现通道关闭就回滚并结束
        Err(op) => Err(op.error),
    }
}

// ---------------------------------------------------------------------------
// 受保护的读取
// ---------------------------------------------------------------------------

/// 执行一条只读语句，结果最多 `limit` 行。
fn read(
    conn: &Connection,
    sql: &str,
    params: &[DbValue],
    limit: u64,
    wrap: bool,
) -> DriverResult<RawRows> {
    let text = if wrap {
        limit_wrap(Dialect::Sqlite, sql, limit.saturating_add(1))
    } else {
        sql.to_string()
    };
    let mut stmt = conn.prepare(&text).map_err(sqlite_error("执行查询失败"))?;
    let columns: Vec<RawColumn> = stmt
        .column_names()
        .map(|name| RawColumn {
            name: name.to_string(),
            declared_type: String::new(),
        })
        .collect();
    let width = columns.len();
    let mut rows = stmt
        .query(params_from_iter(params))
        .map_err(sqlite_error("执行查询失败"))?;
    let mut out: Vec<Vec<DbCell>> = Vec::new();
    let mut truncated = false;
    // 逐行读，读到上限就停：即使包不了 LIMIT，结果也是有界的
    while let Some(row) = rows.next().map_err(sqlite_error("读取数据失败"))? {
        if out.len() as u64 >= limit {
            truncated = true;
            break;
        }
        out.push(cells_of(row, width).map_err(sqlite_error("读取数据失败"))?);
    }
    Ok(RawRows {
        columns,
        rows: out,
        truncated,
    })
}

pub(super) fn read_raw(
    conn: &Connection,
    sql: &str,
    params: &[DbValue],
    limit: u64,
    wrap: bool,
) -> DriverResult<RawRows> {
    // 纵深防御：读写打开的连接也只允许这条语句读。临时切到 query_only，读完在同一把连接锁里切回来；
    // 切不回来就保持只读（宁可后面的写入被拒，也不放过一条被误判成读的语句）。
    let was_read_only: bool = conn
        .query_row("PRAGMA query_only", [], |row| row.get(0))
        .map_err(sqlite_error("设置只读模式失败"))?;
    if !was_read_only {
        conn.execute_batch("PRAGMA query_only = ON;")
            .map_err(sqlite_error("设置只读模式失败"))?;
    }
    let outcome = read(conn, sql, params, limit, wrap);
    if !was_read_only {
        conn.execute_batch("PRAGMA query_only = OFF;")
            .map_err(sqlite_error("恢复读写模式失败"))?;
    }
    outcome
}

// ---------------------------------------------------------------------------
// 整表读取
// ---------------------------------------------------------------------------

/// 逐批读出一张表的全部可见列，交给 `send`；`send` 报错（调用方不收了）就停。返回读到的行数。
pub(crate) fn stream_rows(
    conn: &Connection,
    table: &ImageTable,
    mut send: impl FnMut(Batch) -> Result<(), AppError>,
) -> DriverResult<u64> {
    let visible = table.visible();
    // 单条 SELECT 本身就是一个只读事务：读到的是同一时刻的数据
    let sql = format!(
        "SELECT {} FROM {}",
        table.select[..visible].join(", "),
        table.qualified
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(sqlite_error("读取整表数据失败"))?;
    let mut rows = stmt.query([]).map_err(sqlite_error("读取整表数据失败"))?;
    let mut batch: Vec<RowImage> = Vec::with_capacity(BATCH_ROWS);
    let mut total = 0u64;
    while let Some(row) = rows.next().map_err(sqlite_error("读取整表数据失败"))? {
        batch.push(cells_of(row, visible).map_err(sqlite_error("读取整表数据失败"))?);
        if batch.len() == BATCH_ROWS {
            total += batch.len() as u64;
            send(Ok(std::mem::take(&mut batch)))?;
        }
    }
    if !batch.is_empty() {
        total += batch.len() as u64;
        send(Ok(batch))?;
    }
    Ok(total)
}

pub(super) fn stream_csv(
    conn: &Connection,
    sql: &str,
    mut sink: crate::drivers::csv::CsvSink,
) -> DriverResult<()> {
    use crate::drivers::csv::CsvSink;
    let failed = |e| sqlite_error("读取 CSV 数据失败")(e);
    let mut stmt = conn.prepare(sql).map_err(failed)?;
    if !stmt.readonly() {
        return Err(super::read_only_error());
    }
    let width = stmt.column_count();
    sink.send_sync(CsvSink::header(stmt.column_names()))?;
    let mut rows = stmt.query([]).map_err(failed)?;
    while let Some(row) = rows.next().map_err(failed)? {
        for i in 0..width {
            let value = row.get_ref(i).map_err(failed)?;
            match value {
                rusqlite::types::ValueRef::Integer(n) => sink.integer(i, n),
                rusqlite::types::ValueRef::Text(bytes) => match std::str::from_utf8(bytes) {
                    Ok(text) => sink.cell(i, Some(text)),
                    Err(_) => sink.cell(i, read_value(value).to_cell().value.as_deref()),
                },
                _ => sink.cell(i, read_value(value).to_cell().value.as_deref()),
            }
        }
        if let Some(packet) = sink.end_row() {
            sink.send_sync(packet)?;
        }
    }
    if let Some(packet) = sink.take() {
        sink.send_sync(packet)?;
    }
    Ok(())
}
