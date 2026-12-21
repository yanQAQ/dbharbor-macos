//! SQL Server 数据网格分页、排序与筛选读取。

use super::{
    bind_query,
    error::classify,
    row_text,
    schema::{self, TableColumns},
    MssqlClient,
};
use crate::drivers::{
    grid::{assemble_page, build_select, FetchedRows},
    session::OpError,
    CellKind, ColumnMeta, DbCell, Dialect, ResultSet, TableQuery,
};

pub(crate) fn cell(kind: CellKind, text: Option<String>) -> DbCell {
    match text {
        Some(value) => DbCell {
            kind,
            value: Some(value),
        },
        None => DbCell {
            kind: CellKind::Null,
            value: None,
        },
    }
}

pub(crate) async fn execute(
    client: &mut MssqlClient,
    request: &TableQuery,
) -> Result<ResultSet, OpError> {
    let (info, columns): (_, TableColumns) = schema::table_columns(client, &request.table).await?;
    let (plan, shape) = build_select(
        Dialect::Mssql,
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
        let count_q = bind_query(&plan.count_sql, &plan.count_params);
        let count_row = count_q
            .query(client)
            .await
            .map_err(|err| classify(err, "统计行数"))?
            .into_row()
            .await
            .map_err(|err| classify(err, "统计行数"))?;
        count_row
            .as_ref()
            .and_then(|r| row_text(r, 0).ok().flatten())
            .and_then(|text| text.parse().ok())
            .unwrap_or(0)
    };
    crate::jobs::phase(crate::jobs::Phase::Executing);
    let output_len = shape.output_len;
    let rows_q = bind_query(&plan.rows_sql, &plan.params);
    let rows = rows_q
        .query(client)
        .await
        .map_err(|err| classify(err, "读取数据"))?
        .into_first_result()
        .await
        .map_err(|err| classify(err, "读取数据"))?;

    let cells = rows
        .iter()
        .map(|row| {
            (0..output_len)
                .map(|index| {
                    let text = row_text(row, index).map_err(OpError::from)?;
                    Ok(cell(columns.kinds[index], text))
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
