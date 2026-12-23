//! MySQL / MariaDB 上的受保护事务、受保护的读取与整表读取。
//!
//! 留镜像时用 `SELECT … FOR UPDATE` 把行锁住：从留镜像到写入之间，别的会话改不了这些行。
//! 事务提交途中连接断开时结果未知，由会话层标记，绝不自动重来（与网格写入同一条规则）。

use async_trait::async_trait;
use mysql::{consts::ColumnType, prelude::Queryable, Column, Conn, TxOpts};

use super::{error::classify, params, query::cell, text_column};
use crate::{
    drivers::{
        guard::{
            limit_wrap, raw_cell, run_plan, Batch, Executor, GuardHook, ImageTable, RawColumn,
            RawRows, RowImage, TxPlan, WriteStep, BATCH_ROWS,
        },
        session::OpError,
        value::hex_encode,
        Captured, CellKind, DbCell, DbValue, Dialect,
    },
    error::AppError,
};

pub(crate) async fn image_table(conn: &mut Conn, table: &str) -> Result<ImageTable, OpError> {
    let (info, columns) = super::schema::table_columns(conn, table).await?;
    let compare = info
        .columns
        .iter()
        .map(|column| Dialect::Mysql.quote_ident(&column.name))
        .collect();
    let auto_key = info.autoincrement && columns.locator.is_single_key();
    Ok(ImageTable {
        name: table.to_string(),
        info,
        qualified: columns.qualified,
        select: columns
            .sql
            .iter()
            .map(|column| column.select.clone())
            .collect(),
        compare,
        kinds: columns.kinds,
        locator: columns.locator,
        auto_key,
    })
}

struct MysqlExec<'a, 'conn> {
    tx: &'a mut mysql::Transaction<'conn>,
}

#[async_trait]
impl Executor for MysqlExec<'_, '_> {
    type Error = OpError;

    async fn read(
        &mut self,
        sql: &str,
        values: &[DbValue],
        table: &ImageTable,
    ) -> Result<Vec<RowImage>, OpError> {
        let width = table.width();
        let rows: Vec<mysql::Row> = self
            .tx
            .exec_iter(sql, params(values))
            .await
            .map_err(|err| classify(err, "读取数据失败"))?
            .collect()
            .await
            .map_err(|err| classify(err, "读取数据失败"))?;
        rows.iter()
            .map(|row| {
                (0..width)
                    .map(|index| Ok(cell(table.kinds[index], text_column(row, index)?)))
                    .collect()
            })
            .collect()
    }

    async fn write(&mut self, step: &WriteStep) -> Result<u64, OpError> {
        let failed = |err| classify(err, "执行修改失败");
        // 不带参数的语句走文本协议：不少 DDL（DROP TRIGGER、CREATE DATABASE……）只有文本协议支持
        if step.params.is_empty() {
            drain(
                self.tx
                    .query_iter(step.sql.as_str())
                    .await
                    .map_err(failed)?,
            )
            .await
        } else {
            drain(
                self.tx
                    .exec_iter(step.sql.as_str(), params(&step.params))
                    .await
                    .map_err(failed)?,
            )
            .await
        }
    }

    async fn last_insert_id(&mut self) -> Result<i64, OpError> {
        let row: Option<mysql::Row> = self
            .tx
            .query_first("SELECT LAST_INSERT_ID()")
            .await
            .map_err(|err| classify(err, "读取自增主键失败"))?;
        let text = row
            .as_ref()
            .map(|row| text_column(row, 0))
            .transpose()?
            .flatten()
            .unwrap_or_default();
        let id = text
            .parse::<u64>()
            .map_err(|_| OpError::fatal(invalid_id(&text)))?;
        i64::try_from(id).map_err(|_| OpError::fatal(invalid_id(&text)))
    }
}

fn invalid_id(text: &str) -> AppError {
    AppError::internal(format!("服务器没有给出合法的自增主键（{text}）"))
}

/// 一条写语句的影响行数。把结果读到头，连接才能接着用。
async fn drain<P: mysql::prelude::Protocol>(
    mut result: mysql::QueryResult<'_, '_, P>,
) -> Result<u64, OpError> {
    let affected = result.affected_rows();
    result
        .collect::<mysql::Row>()
        .await
        .map_err(|err| classify(err, "执行修改失败"))?;
    Ok(affected)
}

/// 在一个事务里按计划执行；出错就回滚，连接断了的话回滚发不出去，服务器会自己丢弃这个事务。
///
/// 计划要求严格模式时（`TxPlan::strict`，批量写入用）：这个会话的 `sql_mode` 先记下来、临时加上
/// `STRICT_ALL_TABLES`，事务结束后还原。旧版本或改过设置的服务器默认不是严格的——不合列类型的值
/// 会被它悄悄换成零值、截短，只给一个警告。
pub(crate) async fn run(
    conn: &mut Conn,
    plan: &TxPlan,
    hook: &GuardHook,
) -> Result<Captured, OpError> {
    let saved_mode = if plan.strict {
        Some(strict_mode_on(conn).await?)
    } else {
        None
    };
    let outcome = run_transaction(conn, plan, hook).await;
    if let Some(mode) = saved_mode {
        if let Err(lost) = restore_mode(conn, &mode).await {
            // 改不回来，这条连接的状态就不明了了：一律当作连接不可用。原来的失败原因一并带上
            return Err(match outcome {
                Err(op) => OpError::lost(AppError::new(
                    op.error.code,
                    format!(
                        "{}（还原会话的 sql_mode 也失败了：{}）",
                        op.error.message, lost.error.message
                    ),
                )),
                Ok(_) => lost,
            });
        }
    }
    outcome
}

/// 记下会话现在的 `sql_mode`，并在它上面加上严格模式。返回记下的那一个。
async fn strict_mode_on(conn: &mut Conn) -> Result<String, OpError> {
    let failed = |err| classify(err, "切换到严格模式");
    let row: Option<mysql::Row> = conn
        .query_first("SELECT @@session.sql_mode")
        .await
        .map_err(failed)?;
    let mode = row
        .as_ref()
        .map(|row| text_column(row, 0))
        .transpose()?
        .flatten()
        .ok_or_else(|| OpError::fatal(invalid_mode()))?;
    // 已经是严格的就不动它
    conn.query_drop(
        "SET SESSION sql_mode = IF(FIND_IN_SET('STRICT_ALL_TABLES', @@session.sql_mode), \
         @@session.sql_mode, CONCAT_WS(',', NULLIF(@@session.sql_mode, ''), 'STRICT_ALL_TABLES'))",
    )
    .await
    .map_err(failed)?;
    Ok(mode)
}

/// 把会话的 `sql_mode` 还原成 `mode`。还原不了说明这条连接不能再用（之后的写入可能在非严格模式下被悄悄改值）。
async fn restore_mode(conn: &mut Conn, mode: &str) -> Result<(), OpError> {
    conn.exec_drop("SET SESSION sql_mode = ?", (mode,))
        .await
        .map_err(|err| OpError::lost(classify(err, "还原会话的 sql_mode").error))
}

fn invalid_mode() -> AppError {
    AppError::internal("服务器没有给出会话的 sql_mode")
}

async fn run_transaction(
    conn: &mut Conn,
    plan: &TxPlan,
    hook: &GuardHook,
) -> Result<Captured, OpError> {
    let mut tx = conn
        .start_transaction(TxOpts::new())
        .await
        .map_err(|err| classify(err, "开始事务"))?;
    let outcome = {
        let mut exec = MysqlExec { tx: &mut tx };
        run_plan(plan, hook, &mut exec).await
    };
    match outcome {
        Ok(captured) => {
            tx.commit().await.map_err(|err| classify(err, "提交修改"))?;
            Ok(captured)
        }
        Err(op) => {
            let _ = tx.rollback().await;
            Err(op)
        }
    }
}

/// 文本协议也用 Bytes 传数字和日期。只有二进制字符串（字符集 63）、位串和空间等
/// 原始数据按十六进制显示。遇到标成文本的无效 UTF-8 也要保留原字节。
fn wire_text<'a>(column: &Column, bytes: &'a [u8]) -> Option<&'a str> {
    use ColumnType::*;
    let ty = column.column_type();
    let binary = matches!(ty, MYSQL_TYPE_BIT | MYSQL_TYPE_GEOMETRY | MYSQL_TYPE_VECTOR)
        || (column.character_set() == 63
            && (ty.is_character_type()
                || matches!(
                    ty,
                    MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB
                )));
    if binary {
        None
    } else {
        std::str::from_utf8(bytes).ok()
    }
}

fn append_fraction(text: &mut String, micros: u32, scale: u8) -> Result<(), AppError> {
    if micros > 999_999 {
        return Err(AppError::new(
            crate::error::ErrorCode::Database,
            "MySQL 返回的微秒数超出范围",
        ));
    }
    // DATETIME(3) 的午夜也带 .000。若声明精度不足以表示收到的值，保留完整微秒。
    let scale = if scale <= 6 && micros.is_multiple_of(10u32.pow(6 - u32::from(scale))) {
        scale
    } else if micros != 0 {
        6
    } else {
        0
    };
    if scale > 0 {
        text.push('.');
        text.push_str(&format!("{micros:06}")[..usize::from(scale)]);
    }
    Ok(())
}

fn wire_cell(column: &Column, value: Option<&mysql::Value>) -> Result<DbCell, AppError> {
    let text = match value {
        None => return Err(AppError::internal("MySQL 返回的列数不足")),
        Some(mysql::Value::NULL) => None,
        Some(mysql::Value::Bytes(bytes)) => match wire_text(column, bytes) {
            Some(text) => Some(text.to_owned()),
            None => {
                return Ok(DbCell {
                    kind: CellKind::Bytes,
                    value: Some(hex_encode(bytes)),
                })
            }
        },
        Some(mysql::Value::Int(value)) => Some(value.to_string()),
        Some(mysql::Value::UInt(value)) => Some(value.to_string()),
        Some(mysql::Value::Float(value)) => Some(
            DbValue::Float(f64::from(*value))
                .to_cell()
                .value
                .unwrap_or_default(),
        ),
        Some(mysql::Value::Double(value)) => {
            Some(DbValue::Float(*value).to_cell().value.unwrap_or_default())
        }
        Some(mysql::Value::Date(year, month, day, hour, minute, second, micros)) => {
            let mut text = format!("{year:04}-{month:02}-{day:02}");
            // 二进制协议的 DATE 和午夜 DATETIME 可能只带年月日，必须看列类型。
            if !matches!(
                column.column_type(),
                ColumnType::MYSQL_TYPE_DATE | ColumnType::MYSQL_TYPE_NEWDATE
            ) {
                text.push_str(&format!(" {hour:02}:{minute:02}:{second:02}"));
                append_fraction(&mut text, *micros, column.decimals())?;
            }
            Some(text)
        }
        Some(mysql::Value::Time(negative, days, hours, minutes, seconds, micros)) => {
            let mut text = format!(
                "{:02}:{minutes:02}:{seconds:02}",
                u64::from(*days) * 24 + u64::from(*hours)
            );
            append_fraction(&mut text, *micros, column.decimals())?;
            Some(if *negative { format!("-{text}") } else { text })
        }
    };
    Ok(raw_cell(text))
}

async fn read(
    conn: &mut Conn,
    sql: &str,
    values: &[DbValue],
    limit: u64,
    wrap: bool,
) -> Result<RawRows, OpError> {
    let text = if wrap {
        limit_wrap(Dialect::Mysql, sql, limit.saturating_add(1))
    } else {
        sql.to_string()
    };
    let failed = |err| classify(err, "执行查询失败");
    // 没有参数就走文本协议：不必预编译，值按服务器的文本原样返回
    if values.is_empty() {
        collect(conn.query_iter(text.as_str()).await.map_err(failed)?, limit).await
    } else {
        collect(
            conn.exec_iter(text.as_str(), params(values))
                .await
                .map_err(failed)?,
            limit,
        )
        .await
    }
}

/// 逐行读出一个结果集，最多 `limit` 行：即使包不了 LIMIT，结果也是有界的。
async fn collect<P: mysql::prelude::Protocol>(
    mut result: mysql::QueryResult<'_, '_, P>,
    limit: u64,
) -> Result<RawRows, OpError> {
    let fields = result.columns().unwrap_or_default();
    let columns: Vec<RawColumn> = fields
        .iter()
        .map(|column| RawColumn {
            name: column.name_str().into_owned(),
            declared_type: format!("{:?}", column.column_type()),
        })
        .collect();
    let width = columns.len();
    let mut rows: Vec<RowImage> = Vec::new();
    let mut truncated = false;
    while let Some(row) = result
        .next()
        .await
        .map_err(|err| classify(err, "读取数据失败"))?
    {
        if rows.len() as u64 >= limit {
            truncated = true;
            break;
        }
        let mut cells = Vec::with_capacity(width);
        for (index, column) in fields.iter().enumerate() {
            cells.push(wire_cell(column, row.as_ref(index))?);
        }
        rows.push(cells);
    }
    result
        .drop_result()
        .await
        .map_err(|err| classify(err, "读取数据失败"))?;
    Ok(RawRows {
        columns,
        rows,
        truncated,
    })
}

/// 在数据库强制的只读里执行一条语句。
///
/// 纵深防御有两层，缺一不可（在 MySQL 8.0 与 MariaDB 11.4 的夹具上实测）：
///
/// - 语句在 `START TRANSACTION READ ONLY` 里执行：被误判成读的写语句（INSERT / UPDATE / DELETE……）
///   服务器会拒绝；
/// - 会话的**默认事务**也临时改成只读：DDL（ALTER、DROP、TRUNCATE、RENAME……）会先隐式提交、再在它
///   自己的事务里执行，光靠上面那一层拦不住；会话默认只读之后，DDL 自己的那个事务也是只读的，
///   服务器照样拒绝。
///
/// 读完把会话的默认事务改回读写；改不回来，这条连接就不能再用了（否则之后的写入会被莫名拒绝）。
pub(crate) async fn read_raw(
    conn: &mut Conn,
    sql: &str,
    values: &[DbValue],
    limit: u64,
    wrap: bool,
) -> Result<RawRows, OpError> {
    let failed = |err| classify(err, "开启只读事务");
    conn.query_drop("SET SESSION TRANSACTION READ ONLY")
        .await
        .map_err(failed)?;
    conn.query_drop("START TRANSACTION READ ONLY")
        .await
        .map_err(failed)?;
    let outcome = read(conn, sql, values, limit, wrap).await;
    // 读完就结束这个只读事务：连接不能带着它回去
    let finished = conn
        .query_drop("COMMIT")
        .await
        .map_err(|err| classify(err, "结束只读事务"));
    // 会话的默认事务改回读写。改不回来，这条连接的状态就不明了：一律当作连接不可用
    conn.query_drop("SET SESSION TRANSACTION READ WRITE")
        .await
        .map_err(|err| OpError::lost(classify(err, "恢复读写模式").error))?;
    let rows = outcome?;
    finished?;
    Ok(rows)
}

/// 整表读取，逐批送进 `sender`。`sender` 关闭说明调用方不收了：返回"连接不可用"，
/// 让会话层丢弃这条连接，剩下的行不再读。
///
/// `timeout_setting` 是建连接时设置单条语句超时用的那条语句（MySQL 与 MariaDB 的变量名不同）。
pub(crate) async fn stream(
    conn: &mut Conn,
    table: &ImageTable,
    timeout_setting: &str,
    sender: &mut tokio::sync::mpsc::Sender<Batch>,
) -> Result<u64, OpError> {
    // 一致性快照：整张表读到的是同一时刻的数据。整表读取不受语句超时限制（大表读得慢是正常的），
    // 体积上限由调用方把关；读完把超时设置回去。
    let failed = |err| classify(err, "读取整表数据");
    let timeout_variable = timeout_setting
        .trim_start_matches("SET SESSION ")
        .split_whitespace()
        .next()
        .unwrap_or("max_execution_time");
    let changed_timeout =
        super::try_set_statement_timeout(conn, format!("SET SESSION {timeout_variable} = 0"))
            .await
            .map_err(failed)?;
    conn.query_drop("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY")
        .await
        .map_err(failed)?;
    let outcome = stream_rows(conn, table, sender).await;
    match outcome {
        Ok(total) => {
            conn.query_drop("COMMIT").await.map_err(failed)?;
            if changed_timeout {
                conn.query_drop(timeout_setting).await.map_err(failed)?;
            }
            Ok(total)
        }
        Err(op) if op.connection_lost => {
            // 调用方提前中止：直接返回 connection_lost 让会话层立刻丢弃连接，绝不发 COMMIT 排空剩余行
            Err(op)
        }
        Err(op) => {
            let _ = conn.query_drop("ROLLBACK").await;
            if changed_timeout {
                let _ = conn.query_drop(timeout_setting).await;
            }
            Err(op)
        }
    }
}

async fn stream_rows(
    conn: &mut Conn,
    table: &ImageTable,
    sender: &mut tokio::sync::mpsc::Sender<Batch>,
) -> Result<u64, OpError> {
    let visible = table.visible();
    let sql = format!(
        "SELECT {} FROM {}",
        table.select[..visible].join(", "),
        table.qualified
    );
    let mut result = conn
        .query_iter(sql.as_str())
        .await
        .map_err(|err| classify(err, "读取整表数据"))?;
    let mut batch: Vec<RowImage> = Vec::with_capacity(BATCH_ROWS);
    let mut total = 0u64;
    let abort = || OpError::lost(AppError::internal("读取整表数据中止"));
    loop {
        let row = result
            .next()
            .await
            .map_err(|err| classify(err, "读取整表数据"))?;
        let Some(row) = row else {
            break;
        };
        let mut cells = Vec::with_capacity(visible);
        for index in 0..visible {
            cells.push(cell(table.kinds[index], text_column(&row, index)?));
        }
        batch.push(cells);
        if batch.len() == BATCH_ROWS {
            total += batch.len() as u64;
            if sender.send(Ok(std::mem::take(&mut batch))).await.is_err() {
                return Err(abort());
            }
        }
    }
    if !batch.is_empty() {
        total += batch.len() as u64;
        if sender.send(Ok(batch)).await.is_err() {
            return Err(abort());
        }
    }
    result
        .drop_result()
        .await
        .map_err(|err| classify(err, "读取整表数据"))?;
    Ok(total)
}

pub(super) async fn stream_csv(
    conn: &mut Conn,
    sql: &str,
    mut sink: crate::drivers::csv::CsvSink,
) -> Result<(), OpError> {
    let failed = |e| classify(e, "MySQL 流式导出");
    conn.query_drop("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY")
        .await
        .map_err(failed)?;
    let mut result = conn.query_iter(sql).await.map_err(failed)?;
    let columns = result.columns().unwrap_or_default();
    let header = crate::drivers::csv::CsvSink::header(columns.iter().map(|c| c.name_str()));
    sink.send(header).await?;
    while let Some(row) = result.next().await.map_err(failed)? {
        for (i, column) in columns.iter().enumerate() {
            match row.as_ref(i) {
                // 全量导出的正常文本直接借用，避免为每个字段分配字符串。
                Some(mysql::Value::Bytes(bytes)) => match wire_text(column, bytes) {
                    Some(text) => sink.cell(i, Some(text)),
                    None => sink.cell(i, Some(&hex_encode(bytes))),
                },
                value => sink.cell(i, wire_cell(column, value)?.value.as_deref()),
            }
        }
        if let Some(packet) = sink.end_row() {
            sink.send(packet).await?;
        }
    }
    result.drop_result().await.map_err(failed)?;
    if let Some(packet) = sink.take() {
        sink.send(packet).await?;
    }
    conn.query_drop("ROLLBACK").await.map_err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_values_never_replace_invalid_bytes_or_drop_midnight() {
        let text = Column::new(ColumnType::MYSQL_TYPE_VAR_STRING).with_character_set(45);
        let bad = mysql::Value::Bytes(vec![0xff, 0]);
        assert_eq!(
            wire_cell(&text, Some(&bad)).unwrap(),
            DbValue::Bytes(vec![255, 0]).to_cell()
        );
        let dt = Column::new(ColumnType::MYSQL_TYPE_DATETIME).with_decimals(3);
        let zero = mysql::Value::Date(0, 0, 0, 0, 0, 0, 0);
        assert_eq!(
            wire_cell(&dt, Some(&zero)).unwrap().value.as_deref(),
            Some("0000-00-00 00:00:00.000")
        );
        let precise = mysql::Value::Date(2025, 1, 1, 0, 0, 0, 123456);
        assert_eq!(
            wire_cell(&dt, Some(&precise)).unwrap().value.as_deref(),
            Some("2025-01-01 00:00:00.123456")
        );
        let invalid = mysql::Value::Date(2025, 1, 1, 0, 0, 0, 1_000_000);
        assert!(wire_cell(&dt, Some(&invalid)).is_err());
        assert!(wire_cell(&dt, None).is_err());
    }
}
