//! 网格编辑 → SQL：把结构化的变更描述变成带参数的语句。
//!
//! 语句骨架由 `drivers::grid` 生成，这里只负责 SQLite 特有的部分：能用哪种值。
//! 执行不在这里：语句交给安全闸门，在留底之后的事务里执行（见 `safety`）。

use crate::{
    drivers::{
        grid::RowLocator, quote_ident, BuiltStatement, DbValue, Dialect, DriverResult,
        TableChangeset, TableColumn, TableStructure,
    },
    error::{AppError, ErrorCode},
};

/// SQLite 只认这几种值，其余类型在拼 SQL 之前就拒绝。
///
/// NaN 也要拦：SQLite 会把它悄悄存成 NULL，那等于把这一格清空。
fn check_value(value: &DbValue, _column: &TableColumn) -> DriverResult<()> {
    match value {
        DbValue::Null | DbValue::Int(_) | DbValue::Text(_) | DbValue::Bytes(_) => Ok(()),
        DbValue::Float(v) if v.is_nan() => Err(AppError::new(
            ErrorCode::Validation,
            "不能写入 NaN：SQLite 会把它存成 NULL，那等于把这一格清空",
        )),
        DbValue::Float(_) => Ok(()),
        _ => Err(AppError::new(
            ErrorCode::Validation,
            "这种类型的值不能写进 SQLite（它只有整数、实数、文本和二进制）",
        )),
    }
}

pub(crate) fn build_statements(
    info: &TableStructure,
    changes: &TableChangeset,
) -> DriverResult<Vec<BuiltStatement>> {
    let locator: RowLocator = super::locator_of(info)?;
    let table_ident = quote_ident(&changes.table);
    crate::drivers::grid::build_statements(
        Dialect::Sqlite,
        info,
        &table_ident,
        &locator,
        changes,
        check_value,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::fixture::{apply_grid, ApplyForTests, TestApply};
    use crate::drivers::sqlite::test_support::{self, scalar};
    use crate::drivers::sqlite::{OpenMode, SqliteDriver};
    use crate::drivers::value::{RowDelete, RowInsert};
    use crate::drivers::{
        CellUpdate, DbCell, DbDriver, RowUpdate, StatementKind, TableQuery,
        MAX_STATEMENTS_PER_CHANGESET,
    };

    fn text(value: &str) -> DbCell {
        DbValue::Text(value.to_string()).to_cell()
    }

    fn int(value: i64) -> DbCell {
        DbValue::Int(value).to_cell()
    }

    fn set(column: &str, value: DbCell) -> CellUpdate {
        CellUpdate {
            column: column.to_string(),
            value,
        }
    }

    fn change(table: &str) -> TableChangeset {
        TableChangeset {
            table: table.to_string(),
            updates: Vec::new(),
            inserts: Vec::new(),
            deletes: Vec::new(),
        }
    }

    fn update(key: Vec<DbCell>, values: Vec<CellUpdate>) -> RowUpdate {
        RowUpdate { key, set: values }
    }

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

    /// users 上一份同时包含改、删、增的提交。
    fn mixed_changes() -> TableChangeset {
        let mut pending = change("users");
        pending.updates.push(update(
            vec![int(2)],
            vec![
                set("name", text("Bobby")),
                set("score", DbValue::Null.to_cell()),
            ],
        ));
        pending.deletes.push(RowDelete { key: vec![int(5)] });
        pending.inserts.push(RowInsert {
            values: vec![set("name", text("Frank"))],
        });
        pending
    }

    /// 走一遍完整的"由结构化变更生成语句 → 事务执行"。
    async fn commit(
        driver: &SqliteDriver,
        pending: &TableChangeset,
    ) -> Result<TestApply, AppError> {
        apply_grid(driver, pending).await
    }

    #[tokio::test]
    async fn update_delete_and_insert_produce_parameterized_sql() {
        let (_dir, _path, driver) = test_support::fixture().await;

        let statements = driver.build_changes(&mixed_changes()).await.unwrap();
        let display: Vec<String> = statements
            .iter()
            .map(BuiltStatement::to_display_sql)
            .collect();
        assert_eq!(
            display,
            [
                r#"DELETE FROM "users" WHERE "id" IS 5"#,
                r#"UPDATE "users" SET "name" = 'Bobby', "score" = NULL WHERE "id" IS 2"#,
                r#"INSERT INTO "users" ("name") VALUES ('Frank')"#,
            ]
        );
        // 执行用的是占位符加参数，不是预览里那段文本
        assert_eq!(
            statements[1].sql,
            r#"UPDATE "users" SET "name" = ?, "score" = ? WHERE "id" IS ?"#
        );
        assert_eq!(
            statements[1].params,
            vec![
                DbValue::Text("Bobby".to_string()),
                DbValue::Null,
                DbValue::Int(2)
            ]
        );
    }

    #[tokio::test]
    async fn apply_really_changes_the_data() {
        let (_dir, _path, driver) = test_support::fixture().await;

        let result = commit(&driver, &mixed_changes()).await.unwrap();
        assert_eq!((result.statements, result.rows_affected), (3, 3));

        assert_eq!(
            scalar(&driver, "SELECT name FROM users WHERE id = 2"),
            "Bobby"
        );
        assert_eq!(
            scalar(
                &driver,
                "SELECT count(*) FROM users WHERE score IS NULL AND id = 2"
            ),
            "1"
        );
        assert_eq!(
            scalar(&driver, "SELECT count(*) FROM users WHERE id = 5"),
            "0"
        );
        // 没填 id 的新行走自增
        assert_eq!(
            scalar(&driver, "SELECT id FROM users WHERE name = 'Frank'"),
            "8"
        );
    }

    #[tokio::test]
    async fn rowid_and_composite_keys_locate_rows() {
        let (_dir, _path, driver) = test_support::fixture().await;

        // tags 没有主键，靠 rowid 定位
        let mut tags = change("tags");
        tags.deletes.push(RowDelete { key: vec![int(2)] });
        tags.updates
            .push(update(vec![int(3)], vec![set("label", text("gamma!"))]));
        commit(&driver, &tags).await.unwrap();
        assert_eq!(scalar(&driver, "SELECT count(*) FROM tags"), "2");
        assert_eq!(
            scalar(&driver, "SELECT label FROM tags WHERE rowid = 3"),
            "gamma!"
        );

        // members 是复合主键
        let mut members = change("members");
        members.updates.push(update(
            vec![int(1), int(2)],
            vec![set("role", text("admin"))],
        ));
        let statements = driver.build_changes(&members).await.unwrap();
        assert_eq!(
            statements[0].to_display_sql(),
            r#"UPDATE "members" SET "role" = 'admin' WHERE "team_id" IS 1 AND "user_id" IS 2"#
        );
        driver.apply(&statements).await.unwrap();
        assert_eq!(
            scalar(
                &driver,
                "SELECT role FROM members WHERE team_id = 1 AND user_id = 2"
            ),
            "admin"
        );

        // kv 是 WITHOUT ROWID 的复合主键表
        let mut kv = change("kv");
        kv.updates.push(update(
            vec![text("a"), text("2")],
            vec![set("v", text("two"))],
        ));
        commit(&driver, &kv).await.unwrap();
        assert_eq!(
            scalar(&driver, "SELECT v FROM kv WHERE k = 'a' AND v = 'two'"),
            "two"
        );
    }

    #[tokio::test]
    async fn read_only_connections_refuse_writes_at_both_layers() {
        let (_dir, path, writer) = test_support::fixture().await;
        drop(writer);
        let ro = SqliteDriver::open(path, OpenMode::ReadOnly).await.unwrap();

        // 第一层：驱动自己拒绝，给用户一个明确的说明
        let err = ro.build_changes(&mixed_changes()).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::ReadOnly);
        assert!(err.message.contains("只读连接"), "{}", err.message);
        assert_eq!(ro.apply(&[]).await.unwrap_err().code, ErrorCode::ReadOnly);

        // 第二层：即使绕过驱动直接往连接上执行，SQLite 自己也会拒绝
        let smuggled = [BuiltStatement {
            kind: StatementKind::Insert,
            sql: "INSERT INTO tags (label) VALUES (?)".to_string(),
            params: vec![DbValue::Text("sneaky".to_string())],
            dialect: Dialect::Sqlite,
        }];
        assert!(ro
            .conn
            .lock()
            .unwrap()
            .execute(
                &smuggled[0].sql,
                rusqlite::params_from_iter(&smuggled[0].params)
            )
            .is_err());
        assert_eq!(scalar(&ro, "SELECT count(*) FROM tags"), "3");
    }

    #[tokio::test]
    async fn a_failing_statement_rolls_back_everything() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut pending = change("users");
        pending
            .updates
            .push(update(vec![int(1)], vec![set("name", text("Changed"))]));
        // email 上有唯一索引，这条插入会失败
        pending.inserts.push(RowInsert {
            values: vec![
                set("name", text("Dup")),
                set("email", text("alice@example.com")),
            ],
        });

        let err = commit(&driver, &pending).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Database);
        assert_eq!(
            scalar(&driver, "SELECT name FROM users WHERE id = 1"),
            "Alice"
        );
        assert_eq!(scalar(&driver, "SELECT count(*) FROM users"), "7");
    }

    #[tokio::test]
    async fn a_missing_row_aborts_the_whole_changeset() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut pending = change("users");
        pending
            .updates
            .push(update(vec![int(1)], vec![set("name", text("Changed"))]));
        pending
            .updates
            .push(update(vec![int(999)], vec![set("name", text("X"))]));

        // 闸门先读那一行的写前镜像：读不到就在写入之前中止，报告的是"数据与留底对不上"
        let err = commit(&driver, &pending).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Conflict);
        assert!(err.message.contains("整体回滚"), "{}", err.message);
        assert_eq!(
            scalar(&driver, "SELECT name FROM users WHERE id = 1"),
            "Alice"
        );
    }

    #[tokio::test]
    async fn deletes_run_before_inserts() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut pending = change("users");
        pending.deletes.push(RowDelete { key: vec![int(7)] });
        pending.inserts.push(RowInsert {
            values: vec![set("id", int(7)), set("name", text("Reborn"))],
        });

        commit(&driver, &pending).await.unwrap();
        assert_eq!(
            scalar(&driver, "SELECT name FROM users WHERE id = 7"),
            "Reborn"
        );
    }

    #[tokio::test]
    async fn values_are_bound_never_interpolated() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let payload = "it's\"; DROP TABLE users;--";
        let mut pending = change("users");
        pending
            .updates
            .push(update(vec![int(1)], vec![set("note", text(payload))]));

        commit(&driver, &pending).await.unwrap();
        assert_eq!(
            scalar(&driver, "SELECT note FROM users WHERE id = 1"),
            payload
        );
        assert_eq!(scalar(&driver, "SELECT count(*) FROM users"), "7");
    }

    #[tokio::test]
    async fn blobs_and_numbers_write_back_exactly() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let expected = vec![
            DbValue::Text(String::new()),
            DbValue::Int(i64::MIN),
            DbValue::Float(1e300),
            DbValue::Bytes(vec![0xde, 0xad, 0xbe, 0xef]),
            DbValue::Text(String::new()),
            DbValue::Text(String::new()),
        ];
        let mut pending = change("kinds");
        pending.updates.push(update(
            vec![int(1)],
            [
                ("n", expected[0].clone()),
                ("big", expected[1].clone()),
                ("ratio", expected[2].clone()),
                ("blob", expected[3].clone()),
                ("json", expected[4].clone()),
                ("long", expected[5].clone()),
            ]
            .into_iter()
            .map(|(column, value)| set(column, value.to_cell()))
            .collect(),
        ));

        commit(&driver, &pending).await.unwrap();
        let result = driver.query(&query("kinds")).await.unwrap();
        let cells: Vec<DbValue> = result.rows[0]
            .cells
            .iter()
            .map(|c| c.to_value().unwrap())
            .collect();
        assert_eq!(cells, expected);
    }

    #[tokio::test]
    async fn inserts_leave_unfilled_columns_to_their_defaults() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut pending = change("members");
        pending.inserts.push(RowInsert {
            values: vec![set("team_id", int(2)), set("user_id", int(4))],
        });

        commit(&driver, &pending).await.unwrap();
        assert_eq!(
            scalar(
                &driver,
                "SELECT role FROM members WHERE team_id = 2 AND user_id = 4"
            ),
            "member"
        );
    }

    #[tokio::test]
    async fn names_with_quotes_are_quoted_in_sql_and_preview() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut pending = change(r#"odd "table""#);
        pending
            .updates
            .push(update(vec![int(2)], vec![set("select", int(5))]));

        let statements = driver.build_changes(&pending).await.unwrap();
        assert_eq!(
            statements[0].sql,
            r#"UPDATE "odd ""table""" SET "select" = ? WHERE "rowid" IS ?"#
        );
        assert_eq!(
            statements[0].to_display_sql(),
            r#"UPDATE "odd ""table""" SET "select" = 5 WHERE "rowid" IS 2"#
        );
        driver.apply(&statements).await.unwrap();
        assert_eq!(
            scalar(
                &driver,
                r#"SELECT "select" FROM "odd ""table""" WHERE rowid = 2"#
            ),
            "5"
        );
    }

    #[tokio::test]
    async fn invalid_changesets_are_rejected_without_touching_data() {
        let (_dir, _path, driver) = test_support::fixture().await;

        let view = {
            let mut c = change("active_users");
            c.updates
                .push(update(Vec::new(), vec![set("name", text("x"))]));
            c
        };
        let generated = {
            let mut c = change("computed");
            c.updates
                .push(update(vec![int(1)], vec![set("doubled", int(1))]));
            c
        };
        let unknown_column = {
            let mut c = change("users");
            c.updates
                .push(update(vec![int(1)], vec![set("nope", text("x"))]));
            c
        };
        let duplicate_column = {
            let mut c = change("users");
            c.updates.push(update(
                vec![int(1)],
                vec![set("name", text("a")), set("NAME", text("b"))],
            ));
            c
        };
        let wrong_key_size = {
            let mut c = change("users");
            c.deletes.push(RowDelete {
                key: vec![int(1), int(2)],
            });
            c
        };
        let empty_set = {
            let mut c = change("users");
            c.updates.push(update(vec![int(1)], Vec::new()));
            c
        };
        let empty_insert = {
            let mut c = change("users");
            c.inserts.push(RowInsert { values: Vec::new() });
            c
        };
        let too_many = {
            let mut c = change("users");
            for _ in 0..=MAX_STATEMENTS_PER_CHANGESET {
                c.deletes.push(RowDelete { key: vec![int(1)] });
            }
            c
        };
        let bad_cell = {
            let mut c = change("users");
            c.updates.push(update(
                vec![int(1)],
                vec![set(
                    "score",
                    DbCell {
                        kind: crate::drivers::value::CellKind::Float,
                        value: Some("abc".to_string()),
                    },
                )],
            ));
            c
        };

        let cases: Vec<(TableChangeset, &str)> = vec![
            (view, "不能编辑"),
            (generated, "生成列"),
            (unknown_column, "没有列"),
            (duplicate_column, "出现了两次"),
            (wrong_key_size, "个主键值"),
            (empty_set, "没有包含任何列"),
            (empty_insert, "没有填写任何值"),
            (change("users"), "没有需要提交"),
            (too_many, "一次最多提交"),
            (bad_cell, "单元格的值无效"),
        ];
        for (pending, fragment) in cases {
            let err = driver.build_changes(&pending).await.unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation, "{fragment}");
            assert!(
                err.message.contains(fragment),
                "「{}」不含「{fragment}」",
                err.message
            );
        }

        assert_eq!(scalar(&driver, "SELECT count(*) FROM users"), "7");
    }
    #[tokio::test]
    async fn values_sqlite_cannot_store_are_rejected_before_any_sql_runs() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let mut pending = change("users");
        let nan = DbCell {
            kind: crate::drivers::CellKind::Float,
            value: Some("NaN".to_string()),
        };
        pending
            .updates
            .push(update(vec![int(1)], vec![set("score", nan)]));
        let err = driver.build_changes(&pending).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(err.message.contains("不能写入 NaN"), "{}", err.message);

        for (kind, value) in [
            (crate::drivers::CellKind::Bool, "true"),
            (crate::drivers::CellKind::Uint, "7"),
            (crate::drivers::CellKind::Date, "2026-12-31"),
            (crate::drivers::CellKind::Json, "{}"),
        ] {
            pending.updates[0].set[0].value = DbCell {
                kind,
                value: Some(value.to_string()),
            };
            let err = driver.build_changes(&pending).await.unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation, "{kind:?}");
            assert!(err.message.contains("不能写进 SQLite"), "{}", err.message);
        }
        assert_eq!(
            scalar(&driver, "SELECT score FROM users WHERE id = 1"),
            "91.5"
        );
    }
}
