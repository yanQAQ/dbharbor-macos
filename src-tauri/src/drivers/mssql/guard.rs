//! SQL Server 受保护事务、只读隔离查询（`BEGIN TRAN … ROLLBACK`）与整表流式读取。

use async_trait::async_trait;
use futures_util::StreamExt;
use tiberius::QueryItem;

use super::{bind_query, error::classify, query::cell, row_text, MssqlClient};
use crate::{
    drivers::{
        guard::{
            raw_cell, run_plan, Batch, Executor, GuardHook, ImageTable, RawColumn, RawRows,
            RowImage, TxPlan, WriteStep, BATCH_ROWS,
        },
        session::OpError,
        Captured, DbValue, Dialect,
    },
    error::{AppError, ErrorCode},
};

pub(crate) async fn image_table(
    client: &mut MssqlClient,
    table: &str,
) -> Result<ImageTable, OpError> {
    let (info, columns) = super::schema::table_columns(client, table).await?;
    let compare = info
        .columns
        .iter()
        .zip(&columns.system_types)
        .map(|(column, sys_ty)| {
            let ident = Dialect::Mssql.quote_ident(&column.name);
            let base = sys_ty.to_ascii_lowercase();
            if base == "image" {
                format!("CONVERT(VARBINARY(MAX), {ident})")
            } else if matches!(
                base.as_str(),
                "xml" | "text" | "ntext" | "geography" | "geometry"
            ) {
                format!("CAST({ident} AS NVARCHAR(MAX))")
            } else {
                ident
            }
        })
        .collect();
    // 只有"单列主键且该主键列本身是 IDENTITY"时才可用 SCOPE_IDENTITY() 反查主键
    let auto_key = matches!(
        &columns.locator,
        crate::drivers::grid::RowLocator::Key { columns: pk }
            if pk.len() == 1
                && info
                    .columns
                    .get(pk[0])
                    .and_then(|c| c.extras.as_ref())
                    .is_some_and(|e| e.auto_increment)
    );
    Ok(ImageTable {
        name: columns.canonical,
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

/// 解析 `INSERT INTO <table> (<col1>, <col2>, ...)` 的列名列表（正确处理 `[a]]b]`、`[price ($)]`、`"col"`）。
fn parse_insert_column_list(after_table: &str) -> Option<Vec<String>> {
    let trimmed = after_table.trim_start();
    let bytes = trimmed.as_bytes();
    if bytes.first() != Some(&b'(') {
        return None;
    }
    let mut i = 1usize;
    let mut cols = Vec::new();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        if bytes[i] == b')' {
            return Some(cols);
        }
        let name = if bytes[i] == b'[' {
            i += 1;
            let mut out = String::new();
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b']' {
                    if bytes.get(i + 1) == Some(&b']') {
                        out.push(']');
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    let ch = trimmed[i..].chars().next()?;
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            if !closed {
                return None;
            }
            out
        } else if bytes[i] == b'"' {
            i += 1;
            let mut out = String::new();
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if bytes.get(i + 1) == Some(&b'"') {
                        out.push('"');
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    let ch = trimmed[i..].chars().next()?;
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            if !closed {
                return None;
            }
            out
        } else {
            let start = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b','
                && bytes[i] != b')'
            {
                i += 1;
            }
            trimmed[start..i].to_string()
        };
        cols.push(name);
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) == Some(&b',') {
            i += 1;
        } else if bytes.get(i) == Some(&b')') {
            return Some(cols);
        } else {
            return None;
        }
    }
    None
}

/// 若一条 `INSERT INTO [schema].[table] ([col1], ...)` 显式包含了带有 `IDENTITY` 的列，
/// 返回该表的限定名以便在执行前后开关 `SET IDENTITY_INSERT ... ON/OFF`。
fn identity_insert_target<'a>(sql: &str, tables: &'a [ImageTable]) -> Option<&'a str> {
    let trimmed = sql.trim_start();
    if !trimmed
        .get(..11)
        .is_some_and(|head| head.eq_ignore_ascii_case("insert into"))
    {
        return None;
    }
    let after = trimmed[11..].trim_start();
    for table in tables {
        if !table.info.autoincrement {
            continue;
        }
        let Some(rest) = after.strip_prefix(&table.qualified) else {
            continue;
        };
        let Some(col_names) = parse_insert_column_list(rest) else {
            continue;
        };
        let mentions_identity = table.info.columns.iter().any(|col| {
            col.extras.as_ref().is_some_and(|e| e.auto_increment)
                && col_names
                    .iter()
                    .any(|given| given.eq_ignore_ascii_case(&col.name))
        });
        if mentions_identity {
            return Some(table.qualified.as_str());
        }
    }
    None
}

/// 跳过前导空白与注释，判断 SQL 是否以 `CREATE` / `ALTER` / `DROP` 开头（无参 DDL）。
fn is_batch_ddl(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if bytes.get(i..i + 2) == Some(b"--") {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes.get(i..i + 2) == Some(b"/*") {
            i += 2;
            while i + 1 < bytes.len() && bytes.get(i..i + 2) != Some(b"*/") {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            break;
        }
    }
    let rest = &sql[i..];
    let kw: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase();
    matches!(kw.as_str(), "CREATE" | "ALTER" | "DROP")
}

struct MssqlExec<'a> {
    client: &'a mut MssqlClient,
    tables: &'a [ImageTable],
    /// 同作用域内 `INSERT …; SELECT @@ROWCOUNT, SCOPE_IDENTITY()` 捕获的自增主键。
    last_id: Option<i64>,
}

#[async_trait]
impl Executor for MssqlExec<'_> {
    type Error = OpError;

    async fn read(
        &mut self,
        sql: &str,
        values: &[DbValue],
        table: &ImageTable,
    ) -> Result<Vec<RowImage>, OpError> {
        let width = table.width();
        let rows = bind_query(sql, values)
            .query(self.client)
            .await
            .map_err(|err| classify(err, "读取数据失败"))?
            .into_first_result()
            .await
            .map_err(|err| classify(err, "读取数据失败"))?;
        rows.iter()
            .map(|row| {
                (0..width)
                    .map(|index| Ok(cell(table.kinds[index], row_text(row, index)?)))
                    .collect()
            })
            .collect()
    }

    async fn write(&mut self, step: &WriteStep) -> Result<u64, OpError> {
        let identity_table = identity_insert_target(&step.sql, self.tables);
        if let Some(target) = identity_table {
            self.client
                .simple_query(format!("SET IDENTITY_INSERT {target} ON"))
                .await
                .map_err(|err| classify(err, "开启 IDENTITY_INSERT"))?
                .into_results()
                .await
                .map_err(|err| classify(err, "开启 IDENTITY_INSERT"))?;
        }

        let exec_res = if matches!(step.insert, crate::drivers::guard::InsertCapture::Generated) {
            // `sp_executesql` 会建立独立作用域，单独查 `SCOPE_IDENTITY()` 会返回 NULL；
            // 必须在同一批次内紧接 `INSERT` 立刻捕获 `@@ROWCOUNT` 与 `SCOPE_IDENTITY()`。
            // 分号前加 `\n` 防末尾 `--` 单行注释吞掉 SELECT；取最后一个结果集防触发器结果集抢占。
            let combined = format!(
                "{}\n; SELECT CAST(@@ROWCOUNT AS BIGINT), CAST(SCOPE_IDENTITY() AS BIGINT)",
                step.sql.trim_end().trim_end_matches(';')
            );
            let result_sets = bind_query(&combined, &step.params)
                .query(self.client)
                .await
                .map_err(|err| classify(err, "执行新增失败"))?
                .into_results()
                .await
                .map_err(|err| classify(err, "读取新增结果失败"))?;
            let row = result_sets.last().and_then(|rows| rows.last());
            let count = row
                .and_then(|r| row_text(r, 0).ok().flatten())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            self.last_id = row
                .and_then(|r| row_text(r, 1).ok().flatten())
                .and_then(|s| s.parse::<i64>().ok());
            Ok(count)
        } else if step.params.is_empty()
            && matches!(step.expect_affected, crate::drivers::guard::Affect::Any)
            && is_batch_ddl(&step.sql)
        {
            // SQL Server 要求 CREATE [OR ALTER] VIEW/TRIGGER/FUNCTION/PROCEDURE/SCHEMA 必须位于无参数声明的独立批次中；
            // tiberius::Query::execute 会固定包一层 `sp_executesql @params=N''` 导致 Error 156，故无参 DDL 走 simple_query
            self.last_id = None;
            self.client
                .simple_query(&step.sql)
                .await
                .map_err(|err| classify(err, "执行 DDL 失败"))?
                .into_results()
                .await
                .map_err(|err| classify(err, "执行 DDL 失败"))?;
            Ok(0)
        } else {
            self.last_id = None;
            bind_query(&step.sql, &step.params)
                .execute(self.client)
                .await
                .map(|res| res.total())
                .map_err(|err| classify(err, "执行修改失败"))
        };

        if let Some(target) = identity_table {
            let off_ok = match self
                .client
                .simple_query(format!("SET IDENTITY_INSERT {target} OFF"))
                .await
            {
                Ok(stream) => stream.into_results().await.is_ok(),
                Err(_) => false,
            };
            // IDENTITY_INSERT 是会话级状态，不会被 ROLLBACK 清除；关闭失败必须丢弃物理连接防 8107 污染
            if !off_ok {
                return Err(match exec_res {
                    Err(err) => OpError::lost(err.error),
                    Ok(_) => OpError::lost(AppError::new(
                        ErrorCode::Connection,
                        "关闭 SQL Server IDENTITY_INSERT 失败，已断开连接以防会话状态污染",
                    )),
                });
            }
        }

        exec_res
    }

    async fn last_insert_id(&mut self) -> Result<i64, OpError> {
        self.last_id.ok_or_else(|| {
            OpError::fatal(AppError::internal(
                "SQL Server 没有返回有效的自增主键（SCOPE_IDENTITY() 为空）",
            ))
        })
    }
}

/// 在显式事务（`SET XACT_ABORT ON; BEGIN TRANSACTION`）内按计划执行；任何一步出错即整体回滚。
pub(crate) async fn run(
    client: &mut MssqlClient,
    plan: &TxPlan,
    hook: &GuardHook,
) -> Result<Captured, OpError> {
    client
        .simple_query("SET XACT_ABORT ON; BEGIN TRANSACTION")
        .await
        .map_err(|err| classify(err, "开启事务"))?
        .into_results()
        .await
        .map_err(|err| classify(err, "开启事务"))?;

    let mut exec = MssqlExec {
        client,
        tables: &plan.tables,
        last_id: None,
    };
    let outcome = run_plan(plan, hook, &mut exec).await;
    match outcome {
        Ok(captured) => {
            client
                .simple_query("COMMIT TRANSACTION")
                .await
                .map_err(|err| classify(err, "提交事务"))?
                .into_results()
                .await
                .map_err(|err| classify(err, "提交事务"))?;
            Ok(captured)
        }
        Err(err) => {
            if !err.connection_lost {
                let rolled_back = match client
                    .simple_query("IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION")
                    .await
                {
                    Ok(stream) => stream.into_results().await.is_ok(),
                    Err(_) => false,
                };
                if !rolled_back {
                    return Err(OpError::lost(err.error));
                }
            }
            Err(err)
        }
    }
}

/// 在强制回滚的只读事务中执行只读 SQL：
/// - 每次执行前开启 `BEGIN TRANSACTION`，结束后**无条件 `ROLLBACK TRANSACTION`**，从数据库层保证零写入；
/// - `wrap = true` 时利用 `SET ROWCOUNT (limit + 1)` 限流（兼容 `SELECT ... ORDER BY` 而不受派生表限制），
///   并在结束后无条件还原 `SET ROWCOUNT 0`（还原失败则丢弃连接，避免污染后续请求）。
pub(crate) async fn read_raw(
    client: &mut MssqlClient,
    sql: &str,
    params: &[DbValue],
    limit: u64,
    wrap: bool,
) -> Result<RawRows, OpError> {
    let cap = limit.saturating_add(1);
    let begin_sql = if wrap {
        let rc = cap.min(i32::MAX as u64);
        format!(
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED; SET ROWCOUNT {rc}; BEGIN TRANSACTION"
        )
    } else {
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED; BEGIN TRANSACTION".to_string()
    };
    client
        .simple_query(begin_sql)
        .await
        .map_err(|err| classify(err, "开启只读事务"))?
        .into_results()
        .await
        .map_err(|err| classify(err, "开启只读事务"))?;

    let result = exec_raw_stream(client, sql, params, limit).await;

    // 无论成败，必须还原 ROWCOUNT 并无条件回滚事务
    let cleanup = client
        .simple_query("SET ROWCOUNT 0; IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION")
        .await;
    let cleanup_ok = match cleanup {
        Ok(stream) => stream.into_results().await.is_ok(),
        Err(_) => false,
    };

    if !cleanup_ok {
        return Err(match result {
            Err(err) => OpError::lost(err.error),
            Ok(_) => OpError::lost(AppError::new(
                ErrorCode::Connection,
                "SQL Server 只读会话还原失败，已断开连接以防状态污染",
            )),
        });
    }

    result
}

async fn exec_raw_stream(
    client: &mut MssqlClient,
    sql: &str,
    params: &[DbValue],
    limit: u64,
) -> Result<RawRows, OpError> {
    let cap = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut columns: Vec<RawColumn> = Vec::new();
    let mut rows = Vec::new();
    let mut truncated = false;

    let mut stream = if params.is_empty() {
        client
            .simple_query(sql)
            .await
            .map_err(|err| classify(err, "执行查询"))?
    } else {
        bind_query(sql, params)
            .query(client)
            .await
            .map_err(|err| classify(err, "执行查询"))?
    };

    while let Some(item) = stream.next().await {
        match item.map_err(|err| classify(err, "读取查询结果"))? {
            QueryItem::Metadata(meta) if meta.result_index() == 0 => {
                columns = meta
                    .columns()
                    .iter()
                    .map(|col| RawColumn {
                        name: col.name().to_string(),
                        declared_type: format!("{:?}", col.column_type()),
                    })
                    .collect();
            }
            QueryItem::Row(row) if row.result_index() == 0 => {
                if rows.len() >= cap {
                    truncated = true;
                    // 继续排空流（因 SET ROWCOUNT = limit + 1，至多只剩 0-1 行）以保持 TDS 连接干净
                    continue;
                }
                let width = if columns.is_empty() {
                    row.len()
                } else {
                    columns.len()
                };
                let mut cells = Vec::with_capacity(width);
                for idx in 0..width {
                    cells.push(raw_cell(row_text(&row, idx)?));
                }
                rows.push(cells);
            }
            _ => {}
        }
    }

    Ok(RawRows {
        columns,
        rows,
        truncated,
    })
}

pub(crate) async fn snapshot_rows(
    client: &mut MssqlClient,
    table: &ImageTable,
    tx: tokio::sync::mpsc::Sender<Batch>,
) -> Result<u64, OpError> {
    let sql = format!(
        "SELECT {} FROM {}",
        table.select.join(", "),
        table.qualified
    );
    let width = table.width();
    let mut stream = client
        .simple_query(sql)
        .await
        .map_err(|err| classify(err, "读取整表快照"))?;
    let mut batch = Vec::with_capacity(BATCH_ROWS);
    let mut total = 0u64;

    while let Some(item) = stream.next().await {
        match item.map_err(|err| classify(err, "读取整表快照"))? {
            QueryItem::Row(row) => {
                let mut image = Vec::with_capacity(width);
                for idx in 0..width {
                    image.push(cell(table.kinds[idx], row_text(&row, idx)?));
                }
                batch.push(image);
                total += 1;
                if batch.len() >= BATCH_ROWS {
                    let send_batch = std::mem::replace(&mut batch, Vec::with_capacity(BATCH_ROWS));
                    if tx.send(Ok(send_batch)).await.is_err() {
                        return Err(OpError::lost(AppError::new(
                            ErrorCode::Io,
                            "整表读取已中止",
                        )));
                    }
                }
            }
            QueryItem::Metadata(_) => {}
        }
    }
    if !batch.is_empty() && tx.send(Ok(batch)).await.is_err() {
        return Err(OpError::lost(AppError::new(
            ErrorCode::Io,
            "整表读取已中止",
        )));
    }
    Ok(total)
}

pub(crate) async fn stream_table(
    client: &mut MssqlClient,
    table: &ImageTable,
    tx: tokio::sync::mpsc::Sender<Vec<RowImage>>,
) -> Result<u64, OpError> {
    let sql = format!(
        "SELECT {} FROM {}",
        table.select.join(", "),
        table.qualified
    );
    let width = table.width();
    let mut stream = client
        .simple_query(sql)
        .await
        .map_err(|err| classify(err, "流式导出整表"))?;
    let mut batch = Vec::with_capacity(BATCH_ROWS);
    let mut total = 0u64;

    while let Some(item) = stream.next().await {
        match item.map_err(|err| classify(err, "流式导出整表"))? {
            QueryItem::Row(row) => {
                let mut image = Vec::with_capacity(width);
                for idx in 0..width {
                    image.push(cell(table.kinds[idx], row_text(&row, idx)?));
                }
                batch.push(image);
                total += 1;
                if batch.len() >= BATCH_ROWS {
                    let send_batch = std::mem::replace(&mut batch, Vec::with_capacity(BATCH_ROWS));
                    if tx.send(send_batch).await.is_err() {
                        return Err(OpError::lost(AppError::new(
                            ErrorCode::Io,
                            "导出任务已中止",
                        )));
                    }
                }
            }
            QueryItem::Metadata(_) => {}
        }
    }
    if !batch.is_empty() && tx.send(batch).await.is_err() {
        return Err(OpError::lost(AppError::new(
            ErrorCode::Io,
            "导出任务已中止",
        )));
    }
    Ok(total)
}

pub(super) async fn stream_csv(
    client: &mut MssqlClient,
    sql: &str,
    mut sink: crate::drivers::csv::CsvSink,
) -> Result<(), OpError> {
    let failed = |e| classify(e, "SQL Server 流式导出");
    client
        .simple_query("SET XACT_ABORT ON; BEGIN TRANSACTION")
        .await
        .map_err(failed)?
        .into_results()
        .await
        .map_err(failed)?;
    let mut stream = client.simple_query(sql).await.map_err(failed)?;
    while let Some(item) = stream.next().await {
        match item.map_err(failed)? {
            QueryItem::Metadata(meta) => {
                let header =
                    crate::drivers::csv::CsvSink::header(meta.columns().iter().map(|c| c.name()));
                sink.send(header).await?;
            }
            QueryItem::Row(row) => {
                for i in 0..row.len() {
                    sink.cell(i, row_text(&row, i)?.as_deref());
                }
                if let Some(packet) = sink.end_row() {
                    sink.send(packet).await?;
                }
            }
        }
    }
    drop(stream);
    if let Some(packet) = sink.take() {
        sink.send(packet).await?;
    }
    client
        .simple_query("ROLLBACK TRANSACTION")
        .await
        .map_err(failed)?
        .into_results()
        .await
        .map_err(failed)?;
    Ok(())
}
