//! PostgreSQL 上的受保护事务、受保护的读取与整表读取。
//!
//! 留镜像时用 `SELECT … FOR UPDATE` 把行锁住：从留镜像到写入之间，别的会话改不了这些行。
//! PostgreSQL 的 DDL 也能放进事务，所以结构变更同样走这一条路（出错即回滚）。
//!
//! 没有主键的表靠 `ctid` 定位，而 UPDATE 之后行的 `ctid` 会变：写后镜像改用"全部列的期望值"去找。

use async_trait::async_trait;
use futures_core::Stream;
use tokio_postgres::{Client, Transaction};

use super::{error, error::OpError, schema, TextParams};
use crate::drivers::{
    guard::{
        limit_wrap, raw_cell, run_plan, Batch, Executor, GuardHook, ImageTable, RawColumn, RawRows,
        RowImage, TxPlan, WriteStep, BATCH_ROWS,
    },
    Captured, DbCell, DbValue, Dialect,
};

pub(crate) async fn image_table(client: &Client, table: &str) -> Result<ImageTable, OpError> {
    let (info, columns) = schema::table_columns(client, table).await?;
    // 每个可见列的取值表达式就是它的文本形式，比较也用它
    let compare: Vec<String> = columns
        .sql
        .iter()
        .take(info.columns.len())
        .map(|column| column.select.clone())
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

struct PgExec<'a, 'conn> {
    tx: &'a mut Transaction<'conn>,
}

#[async_trait]
impl Executor for PgExec<'_, '_> {
    type Error = OpError;

    async fn read(
        &mut self,
        sql: &str,
        params: &[DbValue],
        table: &ImageTable,
    ) -> Result<Vec<RowImage>, OpError> {
        let rows = self
            .tx
            .query(sql, &TextParams::build(params)?.as_args())
            .await
            .map_err(|err| error::classify(err, "读取数据失败"))?;
        rows.iter()
            .map(|row| {
                (0..table.width())
                    .map(|index| {
                        let text = row
                            .try_get(index)
                            .map_err(|err| error::classify(err, "读取数据失败"))?;
                        schema::cell_from(table.kinds[index], text)
                    })
                    .collect::<Result<Vec<DbCell>, _>>()
            })
            .collect()
    }

    async fn write(&mut self, step: &WriteStep) -> Result<u64, OpError> {
        self.tx
            .execute(&step.sql, &TextParams::build(&step.params)?.as_args())
            .await
            .map_err(|err| error::classify(err, "执行修改失败"))
    }

    async fn last_insert_id(&mut self) -> Result<i64, OpError> {
        let row = self
            .tx
            .query_one("SELECT lastval()", &[])
            .await
            .map_err(|err| error::classify(err, "读取自增主键失败"))?;
        Ok(row.get(0))
    }
}

/// 在一个事务里按计划执行；没走到提交这一步时 `tx` 被丢弃，tokio-postgres 随即回滚。
pub(crate) async fn run(
    client: &mut Client,
    plan: &TxPlan,
    hook: &GuardHook,
) -> Result<Captured, OpError> {
    // 开事务要 `&mut Client`：事务进行期间不能绕过它直接用这条连接
    let mut tx = client
        .transaction()
        .await
        .map_err(|err| error::classify(err, "开始事务"))?;
    let outcome = {
        let mut exec = PgExec { tx: &mut tx };
        run_plan(plan, hook, &mut exec).await
    };
    match outcome {
        Ok(captured) => {
            tx.commit()
                .await
                .map_err(|err| error::classify(err, "提交修改"))?;
            Ok(captured)
        }
        Err(op) => Err(op),
    }
}

/// 列名在这条语句的结果里是否唯一。重名的列没法从外面按名字引用（`SELECT u.id, o.id …`）。
fn unique_names(names: &[String]) -> bool {
    let mut seen = std::collections::HashSet::new();
    names.iter().all(|name| seen.insert(name.as_str()))
}

async fn read(
    client: &mut Client,
    sql: &str,
    params: &[DbValue],
    limit: u64,
    wrap: bool,
) -> Result<RawRows, OpError> {
    let failed = |err| error::classify(err, "执行查询失败");
    let args = TextParams::build(params)?;
    // 先在原语句上预编译一次：拿到输出列的名字和类型（哪怕一行都没有），也让语句本身的问题在这里暴露
    let inner = client.prepare(sql).await.map_err(failed)?;
    let columns: Vec<RawColumn> = inner
        .columns()
        .iter()
        .map(|column| RawColumn {
            name: column.name().to_string(),
            declared_type: column.type_().name().to_string(),
        })
        .collect();
    let width = columns.len();
    let mut rows: Vec<RowImage> = Vec::new();
    let mut truncated = false;
    let mut push = |cells: Vec<DbCell>| {
        if rows.len() as u64 >= limit {
            truncated = true;
        } else {
            rows.push(cells);
        }
    };

    if !wrap {
        // 不包装的语句（EXPLAIN、SHOW）结果全是文本列
        for row in client
            .query(&inner, &args.as_args())
            .await
            .map_err(failed)?
        {
            let mut cells = Vec::with_capacity(width);
            for index in 0..width {
                cells.push(raw_cell(text_of(&row, index)?));
            }
            push(cells);
        }
    } else if unique_names(
        &columns
            .iter()
            .map(|column| column.name.clone())
            .collect::<Vec<_>>(),
    ) {
        // 逐列转成文本：任何类型都以服务器自己的文本写法返回，不必逐个类型做二进制解码
        let list = columns
            .iter()
            .map(|column| {
                format!(
                    "{}::text",
                    crate::drivers::Dialect::Postgres.quote_ident(&column.name)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let text = format!(
            "SELECT {list} FROM ({sql}) AS \"__dbharbor\" LIMIT {}",
            limit.saturating_add(1)
        );
        let statement = client.prepare(&text).await.map_err(failed)?;
        for row in client
            .query(&statement, &args.as_args())
            .await
            .map_err(failed)?
        {
            let mut cells = Vec::with_capacity(width);
            for index in 0..width {
                cells.push(raw_cell(row.try_get(index).map_err(failed)?));
            }
            push(cells);
        }
    } else if params.is_empty() {
        // 结果里有重名的列：外面没法按名字引用。没有参数时改走文本协议，按位置取值
        let fetched = client
            .simple_query(&limit_wrap(Dialect::Postgres, sql, limit.saturating_add(1)))
            .await
            .map_err(failed)?;
        for message in fetched {
            if let tokio_postgres::SimpleQueryMessage::Row(row) = message {
                let mut cells = Vec::with_capacity(width);
                for index in 0..row.columns().len() {
                    cells.push(raw_cell(row.get(index).map(str::to_string)));
                }
                push(cells);
            }
        }
    } else {
        return Err(OpError::fatal(crate::error::AppError::new(
            crate::error::ErrorCode::Validation,
            "这条带参数的查询返回了重名的列，没法逐列取出：请给重名的列各起一个别名",
        )));
    }
    Ok(RawRows {
        columns,
        rows,
        truncated,
    })
}

pub(crate) async fn read_raw(
    client: &mut Client,
    sql: &str,
    params: &[DbValue],
    limit: u64,
    wrap: bool,
) -> Result<RawRows, OpError> {
    // 纵深防御：语句在数据库强制的只读事务里执行，被误判成读的写语句服务器也会拒绝
    client
        .batch_execute("BEGIN TRANSACTION READ ONLY")
        .await
        .map_err(|err| error::classify(err, "开启只读事务"))?;
    let outcome = read(client, sql, params, limit, wrap).await;
    // 读完就结束这个只读事务：连接不能带着它回去
    let finished = client
        .batch_execute("COMMIT")
        .await
        .map_err(|err| error::classify(err, "结束只读事务"));
    let rows = outcome?;
    finished?;
    Ok(rows)
}

/// 不包装的语句（EXPLAIN、SHOW）结果全是文本列；万一遇到别的类型，按常见的几种读。
fn text_of(row: &tokio_postgres::Row, index: usize) -> Result<Option<String>, OpError> {
    if let Ok(text) = row.try_get::<_, Option<String>>(index) {
        return Ok(text);
    }
    macro_rules! as_text {
        ($($ty:ty),*) => {
            $(
                if let Ok(value) = row.try_get::<_, Option<$ty>>(index) {
                    return Ok(value.map(|value| value.to_string()));
                }
            )*
        };
    }
    as_text!(bool, i16, i32, i64, f32, f64);
    Err(OpError::fatal(crate::error::AppError::internal(
        "结果里有读不出来的列类型",
    )))
}

/// 整表读取，逐批送进 `sender`。`sender` 关闭说明调用方不收了：返回"连接不可用"，
/// 让会话层丢弃这条连接，剩下的行不再读。
pub(crate) async fn stream(
    client: &mut Client,
    table: &ImageTable,
    sender: &mut tokio::sync::mpsc::Sender<Batch>,
) -> Result<u64, OpError> {
    let failed = |err| error::classify(err, "读取整表数据");
    // 可重复读的只读事务：整张表读到的是同一时刻的数据。整表读取不受语句超时限制（大表读得慢是正常的），
    // 体积上限由调用方把关
    client
        .batch_execute(
            "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY; \
             SET LOCAL statement_timeout = 0; \
             SET LOCAL lock_timeout = 0;",
        )
        .await
        .map_err(failed)?;
    let outcome = stream_rows(client, table, sender).await;
    match outcome {
        Ok(total) => {
            client.batch_execute("COMMIT").await.map_err(failed)?;
            Ok(total)
        }
        Err(op) if op.connection_lost => {
            // 调用方提前中止：直接返回 connection_lost 让会话层立刻丢弃连接，绝不发 COMMIT 排空剩余行
            Err(op)
        }
        Err(op) => {
            let _ = client.batch_execute("ROLLBACK").await;
            Err(op)
        }
    }
}

async fn stream_rows(
    client: &mut Client,
    table: &ImageTable,
    sender: &mut tokio::sync::mpsc::Sender<Batch>,
) -> Result<u64, OpError> {
    let failed = |err| error::classify(err, "读取整表数据");
    let visible = table.visible();
    let sql = format!(
        "SELECT {} FROM {}",
        table.select[..visible].join(", "),
        table.qualified
    );
    let rows = client
        .query_raw(
            &sql,
            std::iter::empty::<&(dyn tokio_postgres::types::ToSql + Sync)>(),
        )
        .await
        .map_err(failed)?;
    let mut rows = std::pin::pin!(rows);
    let mut batch: Vec<RowImage> = Vec::with_capacity(BATCH_ROWS);
    let mut total = 0u64;
    let abort = || OpError::lost(crate::error::AppError::internal("读取整表数据中止"));
    loop {
        let next = std::future::poll_fn(|cx| Stream::poll_next(rows.as_mut(), cx)).await;
        let Some(row) = next.transpose().map_err(failed)? else {
            break;
        };
        let mut cells = Vec::with_capacity(visible);
        for index in 0..visible {
            let text = row.try_get::<_, Option<String>>(index).map_err(failed)?;
            cells.push(schema::cell_from(table.kinds[index], text)?);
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
    Ok(total)
}

pub(super) async fn stream_csv(
    client: &mut Client,
    sql: &str,
    mut sink: crate::drivers::csv::CsvSink,
) -> Result<(), OpError> {
    use futures_util::TryStreamExt;
    let failed = |e| error::classify(e, "PostgreSQL 流式导出");
    client
        .batch_execute("BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await
        .map_err(failed)?;
    // 单句预编译核对列名。COPY 的目的地固定为客户端，不允许文件或 PROGRAM。
    let statement = client.prepare(sql).await.map_err(failed)?;
    let header = crate::drivers::csv::CsvSink::header(statement.columns().iter().map(|c| c.name()));
    sink.send(header).await?;
    let command = format!("COPY (\n{sql}\n) TO STDOUT WITH (FORMAT CSV)");
    let stream = client.copy_out(command.as_str()).await.map_err(failed)?;
    let mut stream = std::pin::pin!(stream);
    while let Some(row) = stream.try_next().await.map_err(failed)? {
        if let Some(packet) = sink.pg_row(&row) {
            sink.send(packet).await?;
        }
    }
    if let Some(packet) = sink.take() {
        sink.send(packet).await?;
    }
    client.batch_execute("ROLLBACK").await.map_err(failed)
}
