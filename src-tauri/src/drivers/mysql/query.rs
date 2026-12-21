//! 数据网格的读取：按表结构生成带参数的分页 / 排序 / 筛选查询，把服务器给的文本变成单元格。

use mysql::{prelude::Queryable, Conn};

use super::{
    error::classify,
    params,
    schema::{self, TableColumns},
    text_column,
};
use crate::drivers::{
    grid::{assemble_page, build_select, FetchedRows},
    session::OpError,
    CellKind, ColumnMeta, DbCell, Dialect, ResultSet, TableQuery,
};

pub(crate) fn cell(kind: CellKind, text: Option<String>) -> DbCell {
    // 取值语句已经让服务器按规范文本给出这一列，这里不需要再转换；NULL 的类型就是 NULL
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

pub(crate) async fn execute(conn: &mut Conn, request: &TableQuery) -> Result<ResultSet, OpError> {
    let (info, columns): (_, TableColumns) = schema::table_columns(conn, &request.table).await?;
    let (plan, shape) = build_select(
        Dialect::Mysql,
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
        let count_row: Option<mysql::Row> = conn
            .exec_first(&plan.count_sql, params(&plan.count_params))
            .await
            .map_err(|err| classify(err, "统计行数"))?;
        count_row
            .and_then(|row| text_column(&row, 0).ok().flatten())
            .and_then(|text| text.parse().ok())
            .unwrap_or(0)
    };
    crate::jobs::phase(crate::jobs::Phase::Executing);
    let output_len = shape.output_len;
    let rows = conn
        .exec_iter(plan.rows_sql.as_str(), params(&plan.params))
        .await
        .map_err(|err| classify(err, "读取数据"))?
        .collect::<mysql::Row>()
        .await
        .map_err(|err| classify(err, "读取数据"))?;
    let cells = rows
        .iter()
        .map(|row| {
            (0..output_len)
                .map(|index| {
                    let text = text_column(row, index).map_err(OpError::from)?;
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
