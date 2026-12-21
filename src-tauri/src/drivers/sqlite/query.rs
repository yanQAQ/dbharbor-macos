//! 数据网格的读取：按表结构生成带参数的分页 / 排序 / 筛选查询。
//!
//! 语句骨架由 `drivers::grid` 生成，这里只负责 SQLite 特有的列引用方式与取值。

use rusqlite::{params_from_iter, Connection};

use super::{schema, sqlite_error};
use crate::drivers::{
    grid::{assemble_page, build_select, ColumnSql, FetchedRows},
    quote_ident, CellKind, ColumnMeta, DbValue, Dialect, DriverResult, ResultSet, TableColumn,
    TableQuery,
};

pub(crate) fn read_value(value: rusqlite::types::ValueRef<'_>) -> DbValue {
    use rusqlite::types::ValueRef;
    match value {
        ValueRef::Null => DbValue::Null,
        ValueRef::Integer(v) => DbValue::Int(v),
        ValueRef::Real(v) => DbValue::Float(v),
        ValueRef::Text(bytes) => match std::str::from_utf8(bytes) {
            Ok(text) => DbValue::Text(text.to_string()),
            // 不是合法 UTF-8 的 TEXT 放不进字符串，按二进制处理（写回时会是 BLOB 类型）
            Err(_) => DbValue::Bytes(bytes.to_vec()),
        },
        ValueRef::Blob(bytes) => DbValue::Bytes(bytes.to_vec()),
    }
}

/// 新写入的值按列的声明类型决定种类：整列写整数，实数列写实数，其余都按文本。
pub(crate) fn suggested_kind(column: &TableColumn) -> CellKind {
    let upper = column.declared_type.to_ascii_uppercase();
    if upper.contains("INT") {
        CellKind::Int
    } else if ["REAL", "FLOA", "DOUB", "NUM", "DEC"]
        .iter()
        .any(|part| upper.contains(part))
    {
        CellKind::Float
    } else {
        CellKind::Text
    }
}

pub(crate) fn execute(conn: &Connection, query: &TableQuery) -> DriverResult<ResultSet> {
    let info = schema::load_structure(conn, &query.table)?;
    let columns: Vec<ColumnSql> = info
        .columns
        .iter()
        .map(|column| {
            let quoted = quote_ident(&column.name);
            ColumnSql {
                select: quoted.clone(),
                order: quoted.clone(),
                text: None,
            }
        })
        .collect();
    let locator = super::locator_of(&info)?;
    let table_ident = quote_ident(&query.table);
    let (plan, shape) = build_select(
        Dialect::Sqlite,
        &info,
        &table_ident,
        &columns,
        &locator,
        query,
    )?;

    let total = if query.skip_count {
        0
    } else {
        crate::jobs::phase(crate::jobs::Phase::Counting);
        (conn
            .query_row(
                &plan.count_sql,
                params_from_iter(&plan.count_params),
                |row| row.get::<_, i64>(0),
            )
            .map_err(sqlite_error("统计行数失败"))?)
        .max(0) as u64
    };
    crate::jobs::phase(crate::jobs::Phase::Executing);
    let output_len = shape.output_len;
    let mut stmt = conn
        .prepare(&plan.rows_sql)
        .map_err(sqlite_error("读取数据失败"))?;
    let rows = stmt
        .query_map(params_from_iter(&plan.params), |row| {
            (0..output_len)
                .map(|i| Ok(read_value(row.get_ref(i)?).to_cell()))
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(sqlite_error("读取数据失败"))?;
    let rows = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(sqlite_error("读取数据失败"))?;
    drop(stmt);

    let key_columns = info.key_columns.clone().unwrap_or_default();
    let columns = info
        .columns
        .iter()
        .map(|column| ColumnMeta {
            name: column.name.clone(),
            declared_type: column.declared_type.clone(),
            nullable: column.nullable,
            primary_key: column.primary_key,
            cell_kind: suggested_kind(column),
        })
        .collect();

    let page = assemble_page(&shape, query, FetchedRows { rows, total });
    Ok(ResultSet {
        columns,
        key_columns,
        ..page
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::sqlite::test_support;
    use crate::drivers::value::{ColumnFilter, FilterOp, SortSpec};
    use crate::drivers::{DbCell, DbDriver, PageCursor};
    use crate::error::ErrorCode;

    fn query(table: &str) -> TableQuery {
        TableQuery {
            table: table.to_string(),
            offset: 0,
            limit: 500,
            sort: Vec::new(),
            filters: Vec::new(),
            cursor: None,
            skip_count: false,
        }
    }

    fn sort_by(column: &str, desc: bool) -> Vec<SortSpec> {
        vec![SortSpec {
            column: column.to_string(),
            desc,
        }]
    }

    /// 取出某一列所有单元格的线上文本，方便断言顺序。
    fn texts(result: &ResultSet, column: &str) -> Vec<String> {
        let index = result
            .columns
            .iter()
            .position(|c| c.name == column)
            .expect("测试引用的列应存在");
        result
            .rows
            .iter()
            .map(|row| row.cells[index].value.clone().unwrap_or_default())
            .collect()
    }

    #[tokio::test]
    async fn returns_rows_columns_and_primary_key_values() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let result = driver.query(&query("users")).await.unwrap();

        let column_names: Vec<&str> = result.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            column_names,
            ["id", "name", "email", "score", "profile", "avatar", "note"]
        );
        assert_eq!(result.key_columns, ["id"]);
        assert_eq!(result.total, 7);
        assert_eq!(
            texts(&result, "name"),
            ["Alice", "Bob", "Carol", "Dave", "Eve", "Pct", "Near"]
        );

        assert_eq!(result.columns[0].declared_type, "INTEGER");
        assert!(result.columns[0].primary_key);
        assert!(!result.columns[1].nullable);
        assert!(result.columns[2].nullable);
        // 每一列顺带告诉前端：往这一列写新值时该用哪种类型
        assert_eq!(result.columns[0].cell_kind, CellKind::Int);
        assert_eq!(result.columns[3].cell_kind, CellKind::Float);
        assert_eq!(result.columns[5].cell_kind, CellKind::Text);
        assert_eq!(result.columns[6].cell_kind, CellKind::Text);
    }

    #[tokio::test]
    async fn keys_carry_real_values_not_row_numbers() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut page = query("users");
        page.offset = 1;
        page.limit = 2;
        page.sort = sort_by("score", true);
        let result = driver.query(&page).await.unwrap();

        // DESC 时 NULL 排最后；分数相同的还没有，所以按 id 稳定
        assert_eq!(texts(&result, "name"), ["Dave", "Carol"]);
        let keys: Vec<&str> = result
            .rows
            .iter()
            .map(|row| row.key[0].value.as_deref().unwrap())
            .collect();
        assert_eq!(keys, ["4", "3"]);
    }

    #[tokio::test]
    async fn tables_without_a_primary_key_are_keyed_by_rowid() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let result = driver.query(&query("tags")).await.unwrap();
        assert_eq!(result.key_columns, ["rowid"]);
        assert_eq!(texts(&result, "label"), ["alpha", "beta", "gamma"]);
        let rowids: Vec<&str> = result
            .rows
            .iter()
            .map(|row| row.key[0].value.as_deref().unwrap())
            .collect();
        assert_eq!(rowids, ["1", "2", "3"]);
        // rowid 只用于定位，不作为一列出现
        assert_eq!(result.columns.len(), 1);
    }

    #[tokio::test]
    async fn special_values_round_trip_untouched() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let result = driver.query(&query("kinds")).await.unwrap();

        let cell = |name: &str| {
            let index = result.columns.iter().position(|c| c.name == name).unwrap();
            result.rows[0].cells[index].clone()
        };
        assert_eq!(cell("n"), DbValue::Null.to_cell());
        assert_eq!(
            cell("big"),
            DbValue::Int(i64::MAX).to_cell(),
            "64 位整数不能丢精度"
        );
        assert_eq!(cell("ratio"), DbValue::Float(0.1).to_cell());
        assert_eq!(
            cell("blob"),
            DbValue::Bytes(vec![0x00, 0xff, 0x41]).to_cell()
        );
        assert_eq!(
            cell("json"),
            DbValue::Text(test_support::JSON_TEXT.to_string()).to_cell()
        );
        assert_eq!(cell("long"), DbValue::Text("长".repeat(5000)).to_cell());
    }

    #[tokio::test]
    async fn offset_and_limit_page_through_the_rows() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut page = query("numbers");
        page.limit = 3;
        for offset in [0, 3] {
            page.offset = offset;
            let start = offset + 1;
            let expected: Vec<String> = (start..start + 3).map(|n| n.to_string()).collect();
            assert_eq!(texts(&driver.query(&page).await.unwrap(), "n"), expected);
        }
        page.offset = 6;
        let last = driver.query(&page).await.unwrap();
        assert_eq!((last.total, last.rows.len()), (8, 2));
        assert!(last.next_cursor.is_none(), "最后一页后面没有行");
        assert!(last.prev_cursor.is_some(), "不在第一页时给出上一页的游标");
        page.offset = 100;
        assert!(driver.query(&page).await.unwrap().rows.is_empty());
    }

    #[tokio::test]
    async fn offset_pages_carry_cursors_for_sequential_browsing() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut page = query("numbers");
        page.limit = 3;

        // 第一页：没有上一页，有下一页
        let first = driver.query(&page).await.unwrap();
        assert!(first.prev_cursor.is_none());
        assert!(first.next_cursor.is_some());

        // 偏移量跳到中间：前后都给出游标
        page.offset = 3;
        let middle = driver.query(&page).await.unwrap();
        assert_eq!(texts(&middle, "n"), ["4", "5", "6"]);
        assert!(middle.prev_cursor.is_some() && middle.next_cursor.is_some());
    }

    #[tokio::test]
    async fn cursor_paging_visits_every_row_once_in_both_directions() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut page = query("numbers");
        page.limit = 3;

        // 向后翻到底：每页正好 3 行（多取的那一行不能出现在结果里），最后不足一页
        let mut forward: Vec<Vec<String>> = Vec::new();
        loop {
            let result = driver.query(&page).await.unwrap();
            assert!(result.rows.len() <= 3);
            assert_eq!(result.prev_cursor.is_some(), !forward.is_empty());
            forward.push(texts(&result, "n"));
            match result.next_cursor.clone() {
                Some(cursor) => page.cursor = Some(cursor),
                None => break,
            }
        }
        assert_eq!(
            forward,
            vec![
                ["1", "2", "3"].map(String::from).to_vec(),
                ["4", "5", "6"].map(String::from).to_vec(),
                ["7", "8"].map(String::from).to_vec(),
            ]
        );

        // 原路返回：每次带上结果给出的上一页游标
        let last = driver.query(&page).await.unwrap();
        page.cursor = last.prev_cursor;
        let mut backward: Vec<Vec<String>> = Vec::new();
        while page.cursor.is_some() {
            let result = driver.query(&page).await.unwrap();
            // 向前翻到的页后面一定还有行
            assert!(result.next_cursor.is_some());
            backward.push(texts(&result, "n"));
            page.cursor = result.prev_cursor.clone();
        }
        backward.reverse();
        assert_eq!(backward, forward[..2].to_vec());
    }

    #[tokio::test]
    async fn cursor_paging_agrees_with_offset_paging_on_sorts_with_ties_and_nulls() {
        let (_dir, _path, driver) = test_support::fixture().await;
        // ties：排序列大量同值；users：按 email 排序时 NULL 在最前（SQLite 升序 NULL 在前）
        for (table, sort_column, desc, column) in [
            ("ties", "grp", false, "id"),
            ("ties", "grp", true, "id"),
            ("users", "score", true, "name"),
            ("users", "email", false, "name"),
            ("users", "email", true, "name"),
            ("users", "note", false, "name"),
        ] {
            let mut offset_page = query(table);
            offset_page.limit = 2;
            offset_page.sort = sort_by(sort_column, desc);

            let mut offset_rows = Vec::new();
            let mut cursor_rows = Vec::new();
            let total = driver.query(&offset_page).await.unwrap().total;
            for offset in (0..total).step_by(2) {
                offset_page.offset = offset;
                offset_rows.extend(texts(&driver.query(&offset_page).await.unwrap(), column));
            }
            let mut cursor_page = offset_page.clone();
            cursor_page.offset = 0;
            loop {
                let result = driver.query(&cursor_page).await.unwrap();
                cursor_rows.extend(texts(&result, column));
                match result.next_cursor {
                    Some(cursor) => cursor_page.cursor = Some(cursor),
                    None => break,
                }
            }
            assert_eq!(
                cursor_rows,
                offset_rows,
                "{table} 按 {sort_column} {}",
                if desc { "降序" } else { "升序" }
            );
        }
    }

    #[tokio::test]
    async fn cursors_with_the_wrong_shape_are_rejected() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut page = query("users");
        page.limit = 2;
        // users 没有指定排序时只按 id 排：游标必须正好一项
        page.cursor = Some(PageCursor::After(vec![
            DbValue::Int(1).to_cell(),
            DbValue::Int(2).to_cell(),
        ]));
        let err = driver.query(&page).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(err.message.contains("翻页位置"), "{}", err.message);

        page.cursor = Some(PageCursor::After(vec![DbCell {
            kind: CellKind::Int,
            value: Some("不是整数".to_string()),
        }]));
        assert_eq!(
            driver.query(&page).await.unwrap_err().code,
            ErrorCode::Validation
        );
    }

    #[tokio::test]
    async fn pagination_is_stable_when_many_rows_share_a_sort_value() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut page = query("ties");
        page.limit = 2;
        page.sort = sort_by("grp", false);
        let mut seen = Vec::new();
        for offset in [0, 2, 4] {
            page.offset = offset;
            seen.extend(texts(&driver.query(&page).await.unwrap(), "id"));
        }
        // grp 相同的行有确定的次序，翻页不重复也不遗漏
        assert_eq!(seen, ["1", "2", "3", "4", "5"]);
    }

    #[tokio::test]
    async fn sorting_uses_the_requested_direction() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut page = query("users");
        page.sort = sort_by("name", true);
        let expected = ["Pct", "Near", "Eve", "Dave", "Carol", "Bob", "Alice"];
        assert_eq!(texts(&driver.query(&page).await.unwrap(), "name"), expected);
    }

    #[tokio::test]
    async fn column_names_in_sort_and_filter_ignore_case() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut page = query("users");
        page.sort = sort_by("NAME", false);
        page.filters = vec![ColumnFilter {
            column: "Name".to_string(),
            op: FilterOp::Equals,
            value: "Bob".to_string(),
        }];
        assert_eq!(texts(&driver.query(&page).await.unwrap(), "name"), ["Bob"]);
    }

    #[tokio::test]
    async fn unknown_columns_are_rejected_before_any_sql_runs() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut page = query("users");
        page.sort = sort_by("1; DROP TABLE users", false);
        assert_eq!(
            driver.query(&page).await.unwrap_err().code,
            ErrorCode::Validation
        );

        page.sort.clear();
        page.filters = vec![ColumnFilter {
            column: "nope".to_string(),
            op: FilterOp::IsNull,
            value: String::new(),
        }];
        assert_eq!(
            driver.query(&page).await.unwrap_err().code,
            ErrorCode::Validation
        );

        // 被拒绝的请求不能留下任何副作用
        assert_eq!(driver.query(&query("users")).await.unwrap().total, 7);
    }

    #[tokio::test]
    async fn filters_cover_all_operators_and_treat_wildcards_literally() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut page = query("users");
        let on = |column: &str, op: FilterOp, value: &str| ColumnFilter {
            column: column.to_string(),
            op,
            value: value.to_string(),
        };

        page.filters = vec![on("name", FilterOp::Contains, "o")];
        assert_eq!(
            texts(&driver.query(&page).await.unwrap(), "name"),
            ["Bob", "Carol"]
        );
        // SQLite 的 LIKE 对 ASCII 字母不区分大小写
        page.filters = vec![on("name", FilterOp::Contains, "ALI")];
        assert_eq!(
            texts(&driver.query(&page).await.unwrap(), "name"),
            ["Alice"]
        );

        page.filters = vec![on("name", FilterOp::Equals, "Alice")];
        assert_eq!(
            texts(&driver.query(&page).await.unwrap(), "name"),
            ["Alice"]
        );

        page.filters = vec![on("email", FilterOp::IsNull, "")];
        assert_eq!(
            texts(&driver.query(&page).await.unwrap(), "name"),
            ["Bob", "Eve", "Pct", "Near"]
        );
        page.filters = vec![on("email", FilterOp::IsNotNull, "")];
        assert_eq!(
            texts(&driver.query(&page).await.unwrap(), "name"),
            ["Alice", "Carol", "Dave"]
        );

        // 多个筛选条件之间是"并且"
        page.filters = vec![
            on("name", FilterOp::Contains, "a"),
            on("score", FilterOp::IsNull, ""),
        ];
        assert!(driver.query(&page).await.unwrap().rows.is_empty());

        // % _ \ 是字面字符
        page.filters = vec![on("note", FilterOp::Contains, "100%_d")];
        assert_eq!(texts(&driver.query(&page).await.unwrap(), "name"), ["Pct"]);

        // 整数列上按文本筛选：SQLite 按列的亲和性转换，所以能匹配上
        page.filters = vec![on("id", FilterOp::Equals, "3")];
        assert_eq!(
            texts(&driver.query(&page).await.unwrap(), "name"),
            ["Carol"]
        );

        // 筛选条件不影响游标：带着筛选条件翻页，总数是筛选后的行数
        page.filters = vec![on("name", FilterOp::Contains, "a")];
        page.limit = 2;
        let result = driver.query(&page).await.unwrap();
        assert_eq!(result.total, 4, "Alice、Carol、Dave、Near");
        let mut all = texts(&result, "name");
        let mut cursor_page = page.clone();
        cursor_page.cursor = result.next_cursor;
        while cursor_page.cursor.is_some() {
            let next = driver.query(&cursor_page).await.unwrap();
            assert_eq!(next.total, 4);
            all.extend(texts(&next, "name"));
            cursor_page.cursor = next.next_cursor;
        }
        assert_eq!(all, ["Alice", "Carol", "Dave", "Near"]);
    }

    #[tokio::test]
    async fn views_are_readable_and_carry_no_key() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let result = driver.query(&query("active_users")).await.unwrap();
        assert!(result.key_columns.is_empty());
        assert!(result.rows.iter().all(|row| row.key.is_empty()));
        assert_eq!(texts(&result, "name"), ["Alice", "Carol", "Dave"]);

        // 视图没有定位列，游标由全部列组成，照样能翻页
        let mut page = query("active_users");
        page.limit = 2;
        let first = driver.query(&page).await.unwrap();
        let next_cursor = first.next_cursor.expect("视图后面还有行");
        assert_eq!(next_cursor.values().len(), 2, "游标 = 排序列 + 全部列");
        page.cursor = Some(next_cursor);
        assert_eq!(texts(&driver.query(&page).await.unwrap(), "name"), ["Dave"]);
    }

    #[tokio::test]
    async fn limit_is_bounded() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut page = query("numbers");
        page.limit = 0;
        assert_eq!(
            driver.query(&page).await.unwrap_err().code,
            ErrorCode::Validation
        );
        page.limit = crate::drivers::MAX_PAGE_SIZE + 1;
        assert_eq!(
            driver.query(&page).await.unwrap_err().code,
            ErrorCode::Validation
        );
        page.limit = crate::drivers::MAX_PAGE_SIZE;
        assert!(driver.query(&page).await.is_ok());
    }

    #[tokio::test]
    async fn missing_tables_and_internal_objects_are_not_found() {
        let (_dir, _path, driver) = test_support::fixture().await;
        for table in ["nope", "sqlite_master", "notes_data"] {
            let err = driver.query(&query(table)).await.unwrap_err();
            assert_eq!(err.code, ErrorCode::NotFound, "{table}");
        }
    }

    #[tokio::test]
    async fn names_with_quotes_and_spaces_are_handled_as_identifiers() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut page = query(r#"odd "table""#);
        page.filters = vec![ColumnFilter {
            column: "select".to_string(),
            op: FilterOp::Equals,
            value: "2".to_string(),
        }];
        let result = driver.query(&page).await.unwrap();

        let names: Vec<&str> = result.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["with space", "select"]);
        assert_eq!(result.key_columns, ["rowid"]);
        assert_eq!(texts(&result, "with space"), ["b"]);
    }

    #[tokio::test]
    async fn virtual_tables_are_listed_but_their_shadow_tables_are_not() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let result = driver.query(&query("notes")).await.unwrap();
        assert_eq!(result.key_columns, ["rowid"]);
        assert_eq!(texts(&result, "body"), ["hello world", "再见"]);
    }

    #[tokio::test]
    async fn invalid_utf8_text_comes_back_as_bytes() {
        let (_dir, _path, driver) = test_support::fixture().await;
        test_support::raw_sql(
            &driver,
            "INSERT INTO kinds (n) VALUES (CAST(x'ff4142' AS TEXT))",
        );
        let result = driver.query(&query("kinds")).await.unwrap();
        let index = result.columns.iter().position(|c| c.name == "n").unwrap();
        let bytes: Vec<&DbCell> = result
            .rows
            .iter()
            .map(|row| &row.cells[index])
            .filter(|cell| cell.kind == CellKind::Bytes)
            .collect();
        assert_eq!(bytes, [&DbValue::Bytes(vec![0xff, 0x41, 0x42]).to_cell()]);
    }
}
