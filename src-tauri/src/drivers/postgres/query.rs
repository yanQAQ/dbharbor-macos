//! 数据网格的读取：按表结构生成带参数的分页 / 排序 / 筛选查询，把服务器给的文本变成单元格。

use tokio_postgres::Client;

use super::{error::OpError, schema, TextParams};
use crate::drivers::{
    grid::{assemble_page, build_select, FetchedRows},
    ColumnMeta, Dialect, ResultSet, TableQuery,
};

pub(super) async fn execute(
    client: &Client,
    catalog: schema::Catalog,
    request: &TableQuery,
) -> Result<ResultSet, OpError> {
    let (info, columns) = schema::table_columns(client, catalog, &request.table).await?;
    let (plan, shape) = build_select(
        Dialect::Postgres,
        &info,
        &columns.qualified,
        &columns.sql,
        &columns.locator,
        request,
    )?;

    let total = if request.skip_count {
        0
    } else {
        crate::jobs::phase(crate::jobs::Phase::Counting);
        (client
            .query_one(
                &plan.count_sql,
                &TextParams::build(&plan.count_params)?.as_args(),
            )
            .await
            .map_err(|err| super::error::classify(err, "统计行数"))?
            .get::<_, i64>(0))
        .max(0) as u64
    };
    crate::jobs::phase(crate::jobs::Phase::Executing);
    let output_len = shape.output_len;
    let rows = client
        .query(&plan.rows_sql, &TextParams::build(&plan.params)?.as_args())
        .await
        .map_err(|err| super::error::classify(err, "读取数据"))?;
    // 每一列在 SELECT 里都转成了 text，这里读到的就是服务器给的原样文本
    let cells = rows
        .iter()
        .map(|row| {
            (0..output_len)
                .map(|index| {
                    let text: Option<String> = row
                        .try_get(index)
                        .map_err(|err| super::error::classify(err, "读取数据"))?;
                    schema::cell_from(columns.kinds[index], text)
                })
                .collect::<Result<Vec<_>, OpError>>()
        })
        .collect::<Result<Vec<_>, OpError>>()?;

    let metas = info
        .columns
        .iter()
        .zip(&columns.kinds)
        .map(|(column, kind)| ColumnMeta {
            name: column.name.clone(),
            declared_type: column.declared_type.clone(),
            nullable: column.nullable,
            primary_key: column.primary_key,
            cell_kind: *kind,
        })
        .collect();

    let page = assemble_page(&shape, request, FetchedRows { rows: cells, total });
    Ok(ResultSet {
        columns: metas,
        key_columns: info.key_columns.clone().unwrap_or_default(),
        ..page
    })
}
