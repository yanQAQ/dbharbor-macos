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
use crate::error::{AppError, ErrorCode};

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

// 浏览时保留无法按 UTF-8 展示的原始字节。结构名与事务镜像仍严格校验，避免损坏的文本写回数据库。
fn display_bytes(kind: CellKind, bytes: &[u8]) -> DbCell {
    match std::str::from_utf8(bytes) {
        Ok(text) => cell(kind, Some(text.to_owned())),
        Err(_) => cell(
            CellKind::Bytes,
            Some(crate::drivers::value::hex_encode(bytes)),
        ),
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
            .as_ref()
            .map(|row| text_column(row, 0))
            .transpose()?
            .flatten()
            .and_then(|text| text.trim().parse::<u64>().ok())
            .ok_or_else(|| AppError::new(ErrorCode::Database, "MySQL 没有返回有效的行数"))?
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
                    let kind = columns.kinds[index];
                    match row.as_ref(index) {
                        Some(mysql::Value::Bytes(bytes)) => Ok(display_bytes(kind, bytes)),
                        _ => Ok(cell(kind, text_column(row, index)?)),
                    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_text_preserves_bytes_and_valid_text_keeps_its_kind() {
        let bad = display_bytes(CellKind::Text, &[0, 0xff, b'X']);
        assert_eq!(bad.kind, CellKind::Bytes);
        assert_eq!(bad.value.as_deref(), Some("00ff58"));
        assert_eq!(
            display_bytes(CellKind::Text, "汉字".as_bytes()).kind,
            CellKind::Text
        );
        assert_eq!(
            display_bytes(CellKind::Bytes, b"FFFF").value.as_deref(),
            Some("FFFF")
        );
    }
}
