//! PostgreSQL 驱动对着 Docker 夹具的集成测试。没有夹具时跳过并说明原因（见 `drivers::fixture`）。
//!
//! 每个测试在自己的模式里建表，互不干扰，可以并行跑。

use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use super::PostgresDriver;
use crate::drivers::fixture::{assert_large_read, large_insert, ApplyForTests};
use crate::{
    drivers::{
        endpoint::{Secrets, ServerTarget, SshAuth, SslMode},
        fixture::DbFixture,
        value::{ColumnFilter, RowDelete, RowInsert, SortSpec},
        CellKind, CellUpdate, DbCell, DbDriver, DbValue, FilterOp, ObjectKind, RowUpdate,
        SessionLimits, StatementKind, TableChangeset, TableQuery,
    },
    error::{AppError, ErrorCode},
};

static SCHEMA_SEQ: AtomicUsize = AtomicUsize::new(0);

fn text(value: &str) -> DbCell {
    DbValue::Text(value.to_string()).to_cell()
}

/// 连上夹具（明文直连），建一个只属于这次调用的模式。没有夹具时返回 `None`（已说明原因）。
async fn setup() -> Option<(PostgresDriver, String)> {
    let fixture = DbFixture::postgres()?;
    let driver = connect(&fixture, SslMode::Disabled, false).await;
    let schema = format!(
        "t_{}_{}",
        std::process::id(),
        SCHEMA_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    driver
        .raw_sql(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    Some((driver, schema))
}

async fn connect(fixture: &DbFixture, ssl: SslMode, read_only: bool) -> PostgresDriver {
    PostgresDriver::connect(&fixture.target(ssl), &fixture.secrets(), read_only)
        .await
        .unwrap()
}

async fn connect_err(fixture: &DbFixture, ssl: SslMode, read_only: bool) -> AppError {
    PostgresDriver::connect(&fixture.target(ssl), &fixture.secrets(), read_only)
        .await
        .unwrap_err()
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

fn sort_by(column: &str, desc: bool) -> Vec<SortSpec> {
    vec![SortSpec {
        column: column.to_string(),
        desc,
    }]
}

fn texts(result: &crate::drivers::ResultSet, column: &str) -> Vec<String> {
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

fn cell(result: &crate::drivers::ResultSet, row: usize, column: &str) -> DbCell {
    let index = result
        .columns
        .iter()
        .position(|c| c.name == column)
        .expect("测试引用的列应存在");
    result.rows[row].cells[index].clone()
}

/// 表里某一列的服务器文本输出：驱动给出的值必须与它逐字相同。
/// 某一列的服务器文本输出，按单元格的承载方式整理：二进制的服务器文本带 `\x` 前缀，单元格里的值不带。
async fn cell_text(
    driver: &PostgresDriver,
    table: &str,
    column: &str,
    kind: CellKind,
    id: i64,
) -> String {
    let text = server_text(driver, table, column, id).await;
    match kind {
        CellKind::Bytes => text.strip_prefix("\\x").unwrap_or(&text).to_string(),
        _ => text,
    }
}

async fn server_text(driver: &PostgresDriver, table: &str, column: &str, id: i64) -> String {
    driver
        .scalar(&format!(
            "SELECT \"{column}\"::text FROM {table} WHERE id = {id}"
        ))
        .await
        .unwrap()
}

fn changeset(
    table: &str,
    updates: Vec<RowUpdate>,
    inserts: Vec<RowInsert>,
    deletes: Vec<RowDelete>,
) -> TableChangeset {
    TableChangeset {
        table: table.to_string(),
        updates,
        inserts,
        deletes,
    }
}

fn insert(table: &str, values: &[(&str, DbCell)]) -> TableChangeset {
    changeset(
        table,
        Vec::new(),
        vec![RowInsert {
            values: values
                .iter()
                .map(|(column, value)| CellUpdate {
                    column: column.to_string(),
                    value: value.clone(),
                })
                .collect(),
        }],
        Vec::new(),
    )
}

fn update(table: &str, key: Vec<DbCell>, set: &[(&str, DbCell)]) -> TableChangeset {
    changeset(
        table,
        vec![RowUpdate {
            key,
            set: set
                .iter()
                .map(|(column, value)| CellUpdate {
                    column: column.to_string(),
                    value: value.clone(),
                })
                .collect(),
        }],
        Vec::new(),
        Vec::new(),
    )
}

fn delete(table: &str, key: Vec<DbCell>) -> TableChangeset {
    changeset(table, Vec::new(), Vec::new(), vec![RowDelete { key }])
}

async fn apply(driver: &PostgresDriver, changes: &TableChangeset) -> usize {
    let statements = driver.build_changes(changes).await.unwrap();
    driver.apply(&statements).await.unwrap().statements
}

#[tokio::test]
async fn connects_lists_objects_and_reads_structures() {
    let Some((driver, s)) = setup().await else {
        return;
    };
    assert!(
        driver.engine_label().starts_with("PostgreSQL"),
        "{}",
        driver.engine_label()
    );

    driver
        .raw_sql(&format!(
            "CREATE TABLE {s}.cities (id integer PRIMARY KEY, name text);
             CREATE TABLE {s}.users (
                 id integer PRIMARY KEY GENERATED BY DEFAULT AS IDENTITY,
                 name text NOT NULL,
                 email text,
                 score real,
                 city_id integer REFERENCES {s}.cities (id));
             CREATE INDEX users_email_idx ON {s}.users (email);
             CREATE VIEW {s}.active_users AS SELECT id, name FROM {s}.users WHERE score > 0;
             INSERT INTO {s}.cities VALUES (1, '上海');
             INSERT INTO {s}.users (name, email, score, city_id) VALUES
                 ('Alice', 'alice@example.com', 9.5, 1),
                 ('Bob', NULL, NULL, NULL)"
        ))
        .await
        .unwrap();

    let objects = driver.list_objects().await.unwrap();
    let listed = |kind: ObjectKind, name: &str| {
        objects
            .iter()
            .any(|object| object.kind == kind && object.name == name)
    };
    assert!(listed(ObjectKind::Table, &format!("{s}.users")));
    assert!(listed(ObjectKind::View, &format!("{s}.active_users")));
    // 系统目录和别的测试的模式不在列表里
    assert!(objects.iter().all(|object| !object.name.starts_with("pg_")));
    // 单独建的索引列出来并带上所属的表；主键背后的索引不列
    let index = objects
        .iter()
        .find(|object| object.name == format!("{s}.users_email_idx"))
        .expect("单独建的索引应当列出");
    assert_eq!(index.kind, ObjectKind::Index);
    assert_eq!(index.table.as_deref(), Some(format!("{s}.users").as_str()));
    assert!(!objects
        .iter()
        .any(|object| object.name.ends_with("users_pkey")));

    let info = driver.table_structure(&format!("{s}.users")).await.unwrap();
    let columns: Vec<&str> = info.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(columns, ["id", "name", "email", "score", "city_id"]);
    assert_eq!(info.key_columns, Some(vec!["id".to_string()]));
    assert!(info.editable && info.autoincrement);
    assert!(info.columns[0].primary_key && info.columns[0].primary_key_position == 1);
    assert_eq!(info.columns[0].declared_type, "integer");
    assert!(!info.columns[1].nullable);
    assert!(info.columns[2].nullable);
    assert!(info.columns[2].default_value.is_none());
    assert_eq!(info.foreign_keys.len(), 1);
    assert_eq!(info.foreign_keys[0].column, "city_id");
    assert_eq!(info.foreign_keys[0].references_table, format!("{s}.cities"));
    // 主键和唯一约束背后的索引归在表的结构里
    assert!(info.indexes.iter().any(|index| index.origin == "pk"));
    assert!(info.indexes.iter().any(|index| index.origin == "c"));

    // 补全用的结构：与对象树是同一批表和视图（不多不少），每张带着全部列。
    // 同一个进程里别的测试在并行建表、删表，两张快照之间清单会变：这个测试自己的那一片必须
    // 一模一样，其余的差异只允许来自本进程其他测试的对象
    let schema = driver.completion_schema().await.unwrap();
    let relations: Vec<&str> = objects
        .iter()
        .filter(|object| matches!(object.kind, ObjectKind::Table | ObjectKind::View))
        .map(|object| object.name.as_str())
        .collect();
    let listed: Vec<&str> = schema.iter().map(|entry| entry.name.as_str()).collect();
    let others = format!("t_{}_", std::process::id());
    assert_partial_lists_agree(&listed, &relations, |name| name.starts_with(&others));
    // 系统目录不在里面
    assert!(listed
        .iter()
        .all(|name| !name.starts_with("pg_catalog.") && !name.starts_with("information_schema.")));
    let own = format!("{s}.");
    let owns = |name: &str| name.starts_with(&own);
    assert_eq!(
        listed.iter().filter(|name| owns(name)).collect::<Vec<_>>(),
        relations
            .iter()
            .filter(|name| owns(name))
            .collect::<Vec<_>>()
    );
    let users = schema
        .iter()
        .find(|entry| entry.name == format!("{s}.users"))
        .expect("补全清单里有 users");
    assert_eq!(users.kind, ObjectKind::Table);
    assert_eq!(users.columns, ["id", "name", "email", "score", "city_id"]);
    let view = schema
        .iter()
        .find(|entry| entry.name == format!("{s}.active_users"))
        .expect("补全清单里有 active_users");
    assert_eq!(view.kind, ObjectKind::View);
    assert_eq!(view.columns, ["id", "name"]);
    // 系统目录和别的账号看不到的关系不在里面
    assert!(schema.iter().all(|entry| !entry.name.starts_with("pg_")));
    // 不带模式名的表名默认在 search_path 上第一个存在的模式里（这里是 public）：数据库自己报的，
    // 不靠"哪个模式下表最多"去猜——别的测试留下的模式各有三张表，比 public 里的还多
    assert_eq!(
        driver.default_schema().await.unwrap().as_deref(),
        Some("public")
    );

    let ddl = driver
        .object_ddl(&crate::drivers::DbObject {
            kind: ObjectKind::Table,
            name: format!("{s}.users"),
            table: None,
            signature: None,
        })
        .await
        .unwrap();
    assert!(ddl.contains(r#"CREATE TABLE "t_"#), "{ddl}");
    assert!(ddl.contains("\"users\" ("), "{ddl}");
    assert!(
        ddl.contains("\"id\" integer GENERATED BY DEFAULT AS IDENTITY NOT NULL"),
        "{ddl}"
    );
    assert!(
        ddl.contains("CONSTRAINT \"users_pkey\" PRIMARY KEY (id)"),
        "{ddl}"
    );
    assert!(ddl.contains("CREATE INDEX users_email_idx ON "), "{ddl}");

    let view = driver
        .object_ddl(&crate::drivers::DbObject {
            kind: ObjectKind::View,
            name: format!("{s}.active_users"),
            table: None,
            signature: None,
        })
        .await
        .unwrap();
    assert!(view.contains("CREATE VIEW"), "{view}");
}

#[tokio::test]
async fn crud_goes_through_parameterized_statements_in_one_transaction() {
    let Some((driver, s)) = setup().await else {
        return;
    };
    let table = format!("{s}.notes");
    driver
        .raw_sql(&format!(
            "CREATE TABLE {table} (
                 id integer PRIMARY KEY,
                 title text NOT NULL,
                 body text,
                 hits integer NOT NULL DEFAULT 0);
             INSERT INTO {table} VALUES (1, '第一篇', '正文', 3), (2, '第二篇', NULL, 0)"
        ))
        .await
        .unwrap();

    let page = driver.query(&query(&table)).await.unwrap();
    assert_eq!(page.total, 2);
    assert_eq!(page.key_columns, ["id"]);
    assert_eq!(texts(&page, "title"), ["第一篇", "第二篇"]);

    // 新增：SQL 用 $n 占位符，值全在参数里；标题里的引号只是数据
    let statements = driver
        .build_changes(&insert(
            &table,
            &[
                ("id", DbValue::Int(3).to_cell()),
                ("title", text("it's \"quoted\"; --")),
                (
                    "body",
                    DbCell {
                        kind: CellKind::Null,
                        value: None,
                    },
                ),
                ("hits", DbValue::Int(10).to_cell()),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(statements.len(), 1);
    assert_eq!(statements[0].kind, StatementKind::Insert);
    assert_eq!(
        statements[0].sql,
        format!(
            "INSERT INTO \"{s}\".\"notes\" (\"id\", \"title\", \"body\", \"hits\") VALUES ($1, $2, $3, $4)"
        )
    );
    assert_eq!(
        statements[0].params[1],
        DbValue::Text("it's \"quoted\"; --".to_string())
    );
    assert_eq!(statements[0].params[2], DbValue::Null);
    let result = driver.apply(&statements).await.unwrap();
    assert_eq!((result.statements, result.rows_affected), (1, 1));

    // 修改与删除
    let key = vec![DbValue::Int(1).to_cell()];
    assert_eq!(
        apply(
            &driver,
            &update(&table, key.clone(), &[("hits", DbValue::Int(4).to_cell())])
        )
        .await,
        1
    );
    assert_eq!(server_text(&driver, &table, "hits", 1).await, "4");
    apply(&driver, &delete(&table, vec![DbValue::Int(2).to_cell()])).await;
    assert_eq!(driver.query(&query(&table)).await.unwrap().total, 2);

    // 定位不到那一行（已被别处删除）：整批撤销，报"不存在"
    let missing = update(
        &table,
        vec![DbValue::Int(2).to_cell()],
        &[("hits", DbValue::Int(9).to_cell())],
    );
    let statements = driver.build_changes(&missing).await.unwrap();
    let err = driver.apply(&statements).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    assert!(err.message.contains("实际影响 0 行"), "{}", err.message);
    assert_eq!(server_text(&driver, &table, "hits", 1).await, "4");

    // 一批里有一条出错，前面已经执行的也一起回滚
    let batch = changeset(
        &table,
        vec![RowUpdate {
            key: key.clone(),
            set: vec![CellUpdate {
                column: "hits".to_string(),
                value: DbValue::Int(100).to_cell(),
            }],
        }],
        vec![RowInsert {
            values: vec![
                CellUpdate {
                    column: "id".to_string(),
                    value: DbValue::Int(1).to_cell(),
                },
                CellUpdate {
                    column: "title".to_string(),
                    value: text("主键冲突"),
                },
            ],
        }],
        Vec::new(),
    );
    let statements = driver.build_changes(&batch).await.unwrap();
    let err = driver.apply(&statements).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Database);
    assert!(err.message.contains("唯一约束"), "{}", err.message);
    assert_eq!(
        server_text(&driver, &table, "hits", 1).await,
        "4",
        "出错时整体回滚"
    );

    // 生成列、不存在的列、没填任何值的新增都被拒绝
    driver
        .raw_sql(&format!(
            "ALTER TABLE {table} ADD COLUMN doubled integer GENERATED ALWAYS AS (hits * 2) STORED"
        ))
        .await
        .unwrap();
    let err = driver
        .build_changes(&update(
            &table,
            key.clone(),
            &[("doubled", DbValue::Int(1).to_cell())],
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation);
    let err = driver
        .build_changes(&update(&table, key.clone(), &[("nope", text("x"))]))
        .await
        .unwrap_err();
    assert!(err.message.contains("没有列"), "{}", err.message);
}

#[tokio::test]
async fn keyset_paging_visits_every_row_once_in_both_directions() {
    let Some((driver, s)) = setup().await else {
        return;
    };
    let table = format!("{s}.numbers");
    driver
        .raw_sql(&format!(
            "CREATE TABLE {table} (id integer PRIMARY KEY, n integer);
             INSERT INTO {table} SELECT g, g FROM generate_series(1, 25) g"
        ))
        .await
        .unwrap();
    let mut page = query(&table);
    page.limit = 10;

    let mut forward: Vec<Vec<String>> = Vec::new();
    loop {
        let result = driver.query(&page).await.unwrap();
        assert_eq!(result.prev_cursor.is_some(), !forward.is_empty());
        forward.push(texts(&result, "n"));
        match result.next_cursor {
            Some(cursor) => page.cursor = Some(cursor),
            None => break,
        }
    }
    assert_eq!(
        forward.iter().map(Vec::len).collect::<Vec<_>>(),
        [10, 10, 5],
        "每页正好 10 行，最后不足一页"
    );
    assert_eq!(forward[0][0], "1");
    assert_eq!(forward[2][4], "25");

    // 原路返回
    let last = driver.query(&page).await.unwrap();
    page.cursor = last.prev_cursor;
    let mut backward = Vec::new();
    while page.cursor.is_some() {
        let result = driver.query(&page).await.unwrap();
        assert!(result.next_cursor.is_some(), "向前翻到的页后面一定还有行");
        backward.push(texts(&result, "n"));
        page.cursor = result.prev_cursor;
    }
    backward.reverse();
    assert_eq!(backward, forward[..2].to_vec());
}

#[tokio::test]
async fn cursor_paging_agrees_with_offset_paging_when_sorts_have_ties_and_nulls() {
    let Some((driver, s)) = setup().await else {
        return;
    };
    let table = format!("{s}.ties");
    driver
        .raw_sql(&format!(
            "CREATE TABLE {table} (id integer PRIMARY KEY, grp integer, label text);
             INSERT INTO {table} (id, grp, label)
             SELECT g, (g % 3), CASE WHEN g % 5 = 0 THEN NULL ELSE 'v' || g END
             FROM generate_series(1, 30) g"
        ))
        .await
        .unwrap();
    // PostgreSQL 升序时 NULL 排最后、降序时排最前
    for (column, desc) in [
        ("grp", false),
        ("grp", true),
        ("label", false),
        ("label", true),
        ("id", true),
    ] {
        let mut offset_page = query(&table);
        offset_page.limit = 4;
        offset_page.sort = sort_by(column, desc);
        let total = driver.query(&offset_page).await.unwrap().total;
        let mut offset_rows = Vec::new();
        let mut offset = 0;
        while offset < total {
            offset_page.offset = offset;
            offset_rows.extend(texts(&driver.query(&offset_page).await.unwrap(), "id"));
            offset += 4;
        }

        let mut cursor_page = offset_page.clone();
        cursor_page.offset = 0;
        let mut cursor_rows = Vec::new();
        loop {
            let result = driver.query(&cursor_page).await.unwrap();
            cursor_rows.extend(texts(&result, "id"));
            match result.next_cursor {
                Some(cursor) => cursor_page.cursor = Some(cursor),
                None => break,
            }
        }
        assert_eq!(
            cursor_rows,
            offset_rows,
            "{column} {}",
            if desc { "降序" } else { "升序" }
        );
    }
}

#[tokio::test]
async fn filters_sorts_and_rejections_match_the_other_drivers() {
    let Some((driver, s)) = setup().await else {
        return;
    };
    let table = format!("{s}.users");
    driver
        .raw_sql(&format!(
            "CREATE TABLE {table} (id integer PRIMARY KEY, name text NOT NULL, email text, note text);
             INSERT INTO {table} VALUES
             (1, 'Alice', 'alice@example.com', '100%_done'),
             (2, 'Bob', NULL, NULL),
             (3, 'Carol', 'carol@example.com', NULL),
             (4, 'Pct', NULL, 'a!b'),
             (5, 'Near', NULL, NULL)"
        ))
        .await
        .unwrap();
    let mut page = query(&table);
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
    // "包含"不区分大小写（PostgreSQL 用 ILIKE），与另外两个驱动一致
    page.filters = vec![on("name", FilterOp::Contains, "ALI")];
    assert_eq!(
        texts(&driver.query(&page).await.unwrap(), "name"),
        ["Alice"]
    );
    page.filters = vec![on("name", FilterOp::Contains, "ali")];
    assert_eq!(
        texts(&driver.query(&page).await.unwrap(), "name"),
        ["Alice"]
    );

    page.filters = vec![on("email", FilterOp::IsNull, "")];
    assert_eq!(
        texts(&driver.query(&page).await.unwrap(), "name"),
        ["Bob", "Pct", "Near"]
    );
    page.filters = vec![on("email", FilterOp::IsNotNull, "")];
    assert_eq!(
        texts(&driver.query(&page).await.unwrap(), "name"),
        ["Alice", "Carol"]
    );
    // % _ ! 是字面字符（MySQL 风格的转义符在这里也只是普通字符）
    page.filters = vec![on("note", FilterOp::Contains, "100%_d")];
    assert_eq!(
        texts(&driver.query(&page).await.unwrap(), "name"),
        ["Alice"]
    );
    page.filters = vec![on("note", FilterOp::Contains, "a!b")];
    assert_eq!(texts(&driver.query(&page).await.unwrap(), "name"), ["Pct"]);
    // 整数列上按文本筛选
    page.filters = vec![on("id", FilterOp::Equals, "3")];
    assert_eq!(
        texts(&driver.query(&page).await.unwrap(), "name"),
        ["Carol"]
    );

    page.filters = Vec::new();
    page.sort = sort_by("NAME", true);
    assert_eq!(
        texts(&driver.query(&page).await.unwrap(), "name"),
        ["Pct", "Near", "Carol", "Bob", "Alice"]
    );

    page.sort = sort_by("1; DROP TABLE users", false);
    assert_eq!(
        driver.query(&page).await.unwrap_err().code,
        ErrorCode::Validation
    );
    page.sort = Vec::new();
    page.filters = vec![on("nope", FilterOp::IsNull, "")];
    assert_eq!(
        driver.query(&page).await.unwrap_err().code,
        ErrorCode::Validation
    );
    // 被拒绝的请求不能留下任何副作用
    assert_eq!(driver.query(&query(&table)).await.unwrap().total, 5);
}

#[tokio::test]
async fn every_type_round_trips_as_the_servers_own_text() {
    let Some((driver, s)) = setup().await else {
        return;
    };
    let table = format!("{s}.kinds");
    driver
        .raw_sql(&format!(
            r#"CREATE TYPE {s}.mood AS ENUM ('sad', 'ok', 'happy');
               CREATE TABLE {table} (
                 id integer PRIMARY KEY,
                 i2 smallint, i4 integer, i8 bigint, f4 real, f8 double precision, n numeric(12,4),
                 txt text, b boolean, by bytea, js json, jsb jsonb, u uuid, d date,
                 t time, tt time with time zone, ts timestamp(6), tstz timestamp(3) with time zone,
                 iv interval, arr integer[], txtarr text[], n_arr numeric(10,4)[],
                 nm name, en {s}.mood, addr inet, tsv tsvector, ch character(5), bv bit varying(8), oid oid);
               INSERT INTO {table} VALUES (
                 1, -32768, 2147483647, 9223372036854775807, 0.1, 0.1, '12345678.1234',
                 E'你好，世界 '' " \\ {{}}', true, '\x00ff41', '{{"a": [1, 2, null], "b": "x"}}',
                 '{{"b": "x", "a": [1, 2, null]}}', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11',
                 '2026-12-31', '12:34:56.789', '12:34:56.789+08', '2026-12-31 23:59:59.999999',
                 '2026-12-31 23:59:59.123+08', '1 year 2 mons 3 days 04:05:06',
                 '{{1,2,NULL,4}}', '{{aa,"bb cc",NULL}}', '{{1.2300,2.5000}}',
                 'name-value', 'happy', '192.168.0.1/24', '''a'' ''and'' ''b'' ''is'' ''c''', 'ab   ', '1011010', 12345)"#
        ))
        .await
        .unwrap();

    let page = driver.query(&query(&table)).await.unwrap();
    let kinds: Vec<(&str, CellKind)> = page
        .columns
        .iter()
        .map(|column| (column.name.as_str(), column.cell_kind))
        .collect();
    for (name, kind) in [
        ("id", CellKind::Int),
        ("i2", CellKind::Int),
        ("i4", CellKind::Int),
        ("i8", CellKind::Int),
        ("oid", CellKind::Uint),
        ("f4", CellKind::Float),
        ("f8", CellKind::Float),
        ("n", CellKind::Numeric),
        ("n_arr", CellKind::Array),
        ("txt", CellKind::Text),
        ("b", CellKind::Bool),
        ("by", CellKind::Bytes),
        ("js", CellKind::Json),
        ("jsb", CellKind::Json),
        ("u", CellKind::Uuid),
        ("d", CellKind::Date),
        ("t", CellKind::Time),
        ("tt", CellKind::Time),
        ("ts", CellKind::DateTime),
        ("tstz", CellKind::DateTime),
        ("iv", CellKind::Interval),
        ("arr", CellKind::Array),
        ("txtarr", CellKind::Array),
        ("en", CellKind::Text),
        ("addr", CellKind::Text),
        ("tsv", CellKind::Text),
        ("bv", CellKind::Text),
    ] {
        assert!(kinds.contains(&(name, kind)), "{name} 的类型 {kinds:?}");
    }

    // 读到的每一个值都与服务器自己的文本输出逐字相同
    for column in &page.columns {
        let got = cell(&page, 0, &column.name).value.clone();
        let want = cell_text(&driver, &table, &column.name, column.cell_kind, 1).await;
        assert_eq!(got, Some(want), "列 {}", column.name);
    }
    let expected = |column: &str| cell(&page, 0, column).value.clone().unwrap();
    assert_eq!(expected("n"), "12345678.1234");
    assert_eq!(expected("i8"), "9223372036854775807");
    assert_eq!(
        expected("by"),
        "00ff41",
        "二进制去掉 \\x 前缀，按十六进制承载"
    );
    assert_eq!(expected("b"), "true");
    assert_eq!(expected("ts"), "2026-12-31 23:59:59.999999");
    // 带时区的时间戳按会话时区输出：不写死，交给上面"与服务器文本一致"的断言
    assert_eq!(expected("iv"), "1 year 2 mons 3 days 04:05:06");
    assert_eq!(expected("arr"), "{1,2,NULL,4}");
    assert_eq!(expected("txtarr"), "{aa,\"bb cc\",NULL}");
    assert_eq!(expected("n_arr"), "{1.2300,2.5000}");
    // jsonb 按键的长短和字典序重新排列，不是输入的次序
    assert_eq!(expected("jsb"), "{\"a\": [1, 2, null], \"b\": \"x\"}");
    assert_eq!(expected("u"), "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11");
    assert_eq!(expected("d"), "2026-12-31");
    assert_eq!(expected("tt"), "12:34:56.789+08");
    assert_eq!(expected("en"), "happy");
    assert_eq!(expected("addr"), "192.168.0.1/24");
    assert_eq!(expected("ch"), "ab");
    assert_eq!(expected("bv"), "1011010");
    assert_eq!(expected("oid"), "12345");

    // 原样写回一行（只换主键）：读到的与第一行逐列相同
    let mut values: Vec<(&str, DbCell)> = Vec::new();
    for (column, cell) in page.columns.iter().zip(&page.rows[0].cells) {
        let cell = if column.name == "id" {
            DbValue::Int(2).to_cell()
        } else {
            cell.clone()
        };
        values.push((column.name.as_str(), cell));
    }
    apply(&driver, &insert(&table, &values)).await;
    for column in page.columns.iter().filter(|column| column.name != "id") {
        assert_eq!(
            server_text(&driver, &table, &column.name, 1).await,
            server_text(&driver, &table, &column.name, 2).await,
            "写回后列 {} 走样了",
            column.name
        );
    }

    // 再写一行用户手输的值：每一种都按服务器的文本语法解析，读回来是规范文本
    let typed = |kind: CellKind, value: &str| DbValue::Typed(kind, value.to_string()).to_cell();
    let second = insert(
        &table,
        &[
            ("id", DbValue::Int(3).to_cell()),
            ("i2", DbValue::Int(-32768).to_cell()),
            ("i4", DbValue::Int(2147483647).to_cell()),
            ("i8", DbValue::Int(i64::MIN).to_cell()),
            ("f4", DbValue::Float(1e30).to_cell()),
            ("f8", DbValue::Float(1e300).to_cell()),
            ("n", typed(CellKind::Numeric, "1.5000")),
            ("n_arr", typed(CellKind::Array, "{9.9900,-0.0100}")),
            ("txt", text("line1\nline2\ttab")),
            ("b", DbValue::Bool(false).to_cell()),
            ("by", DbValue::Bytes(vec![0xde, 0xad, 0xbe, 0xef]).to_cell()),
            ("js", typed(CellKind::Json, "{\"z\":1}")),
            (
                "jsb",
                typed(CellKind::Json, "{\"z\": 1, \"a\": [true, null]}"),
            ),
            (
                "u",
                typed(CellKind::Uuid, "A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11"),
            ),
            ("d", typed(CellKind::Date, "infinity")),
            ("t", typed(CellKind::Time, "23:59:59.999999")),
            ("tt", typed(CellKind::Time, "23:59:59+05:30")),
            (
                "ts",
                typed(CellKind::DateTime, "2026-06-30T00:00:00.000001"),
            ),
            (
                "tstz",
                typed(CellKind::DateTime, "2026-01-02 03:04:05.123456+00:00"),
            ),
            ("iv", typed(CellKind::Interval, "2 days")),
            ("arr", typed(CellKind::Array, "{7,8,NULL}")),
            ("txtarr", typed(CellKind::Array, "{\"b c\",d}")),
            ("nm", text("name")),
            ("en", text("sad")),
            ("addr", text("10.0.0.0/8")),
            ("tsv", text("'x' 'y'")),
            ("ch", text("ab")),
            ("bv", text("0101")),
            ("oid", DbValue::UInt(4294967295).to_cell()),
        ],
    );
    apply(&driver, &second).await;
    let page = driver.query(&query(&table)).await.unwrap();
    let row = page
        .rows
        .iter()
        .position(|row| row.key[0].value.as_deref() == Some("3"))
        .unwrap();
    let got = |column: &str| cell(&page, row, column).value.clone().unwrap();
    assert_eq!(got("n"), "1.5000", "精确小数保留末尾的 0");
    assert_eq!(got("n_arr"), "{9.9900,-0.0100}");
    assert_eq!(got("txt"), "line1\nline2\ttab");
    assert_eq!(got("b"), "false");
    assert_eq!(got("by"), "deadbeef");
    assert_eq!(got("jsb"), "{\"a\": [true, null], \"z\": 1}");
    assert_eq!(got("js"), "{\"z\":1}");
    assert_eq!(got("u"), "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11");
    assert_eq!(got("d"), "infinity");
    assert_eq!(got("t"), "23:59:59.999999");
    assert_eq!(got("tt"), "23:59:59+05:30");
    assert_eq!(got("ts"), "2026-06-30 00:00:00.000001");
    assert_eq!(got("tstz"), "2026-01-02 03:04:05.123+00");
    assert_eq!(got("iv"), "2 days");
    assert_eq!(got("arr"), "{7,8,NULL}");
    assert_eq!(got("txtarr"), "{\"b c\",d}");
    assert_eq!(got("i8"), "-9223372036854775808");
    assert_eq!(got("oid"), "4294967295");
    assert_eq!(got("bv"), "0101");
    // 这一行的每一列同样与服务器文本一致
    for column in &page.columns {
        assert_eq!(
            got(&column.name),
            cell_text(&driver, &table, &column.name, column.cell_kind, 3).await,
            "列 {}",
            column.name
        );
    }

    // 修改：把第一行的小数、时间、数组改成新值，再读回来
    let key = vec![DbValue::Int(1).to_cell()];
    let changes = update(
        &table,
        key,
        &[
            ("n", typed(CellKind::Numeric, "-0.0001")),
            ("ts", typed(CellKind::DateTime, "2000-02-29 12:00:00")),
            ("arr", typed(CellKind::Array, "{}")),
            ("b", DbValue::Bool(false).to_cell()),
            ("txt", DbValue::Null.to_cell()),
        ],
    );
    apply(&driver, &changes).await;
    for (column, want) in [
        ("n", "-0.0001"),
        ("ts", "2000-02-29 12:00:00"),
        ("arr", "{}"),
        ("b", "false"),
        ("txt", ""),
    ] {
        assert_eq!(
            server_text(&driver, &table, column, 1).await,
            want,
            "列 {column}"
        );
    }

    // 写不进这一列的值由服务器拒绝，连接保持可用
    let bad = update(
        &table,
        vec![DbValue::Int(1).to_cell()],
        &[("i2", DbValue::Int(40000).to_cell())],
    );
    let err = driver
        .apply(&driver.build_changes(&bad).await.unwrap())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation, "{}", err.message);
    assert!(driver.list_objects().await.is_ok(), "连接还能用");

    // NaN 与无穷大在 PostgreSQL 里可以存
    let special = insert(
        &table,
        &[
            ("id", DbValue::Int(4).to_cell()),
            ("f8", DbValue::Float(f64::NAN).to_cell()),
            ("f4", DbValue::Float(f64::INFINITY).to_cell()),
        ],
    );
    apply(&driver, &special).await;
    assert_eq!(server_text(&driver, &table, "f8", 4).await, "NaN");
    assert_eq!(server_text(&driver, &table, "f4", 4).await, "Infinity");
}

#[tokio::test]
async fn tables_without_a_primary_key_are_keyed_by_ctid_with_a_guard() {
    let Some((driver, s)) = setup().await else {
        return;
    };
    let table = format!("{s}.tags");
    driver
        .raw_sql(&format!(
            "CREATE TABLE {table} (label text, weight integer);
             INSERT INTO {table} VALUES ('alpha', 1), ('beta', 2)"
        ))
        .await
        .unwrap();
    let info = driver.table_structure(&table).await.unwrap();
    assert!(info.editable);
    assert_eq!(info.key_columns, Some(vec!["ctid".to_string()]));

    let page = driver.query(&query(&table)).await.unwrap();
    assert_eq!(page.columns.len(), 2, "ctid 不作为一列出现");
    assert_eq!(texts(&page, "label"), ["alpha", "beta"]);
    let key = page.rows[0].key.clone();
    // 定位值 = ctid + 全部列
    assert_eq!(key.len(), 3);

    // 定位到的行改得动
    apply(
        &driver,
        &update(
            &table,
            key.clone(),
            &[("weight", DbValue::Int(5).to_cell())],
        ),
    )
    .await;
    assert_eq!(
        driver
            .scalar(&format!(
                "SELECT weight::text FROM {table} WHERE label = 'alpha'"
            ))
            .await
            .unwrap(),
        "5"
    );

    // 别的会话改过这一行之后，旧的定位值不能再命中（ctid 或列的值已经不同）
    let stale = page.rows[1].key.clone();
    driver
        .raw_sql(&format!(
            "UPDATE {table} SET weight = 9 WHERE label = 'beta'"
        ))
        .await
        .unwrap();
    let err = driver
        .apply(
            &driver
                .build_changes(&update(
                    &table,
                    stale,
                    &[("weight", DbValue::Int(1).to_cell())],
                ))
                .await
                .unwrap(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    assert!(err.message.contains("实际影响 0 行"), "{}", err.message);
    assert_eq!(
        driver
            .scalar(&format!(
                "SELECT weight::text FROM {table} WHERE label = 'beta'"
            ))
            .await
            .unwrap(),
        "9"
    );
}

#[tokio::test]
async fn views_and_foreign_tables_are_not_editable() {
    let Some((driver, s)) = setup().await else {
        return;
    };
    let table = format!("{s}.base");
    let view = format!("{s}.v");
    driver
        .raw_sql(&format!(
            "CREATE TABLE {table} (id integer PRIMARY KEY, name text);
             INSERT INTO {table} VALUES (1, 'a'), (2, 'b');
             CREATE VIEW {view} AS SELECT name FROM {table}"
        ))
        .await
        .unwrap();
    let info = driver.table_structure(&view).await.unwrap();
    assert!(!info.editable);
    assert_eq!(info.key_columns, None);
    let page = driver.query(&query(&view)).await.unwrap();
    assert!(page.key_columns.is_empty() && page.rows.iter().all(|row| row.key.is_empty()));
    assert_eq!(texts(&page, "name"), ["a", "b"]);
    // 视图没有定位列，照样能翻页
    let mut paged = query(&view);
    paged.limit = 1;
    let first = driver.query(&paged).await.unwrap();
    paged.cursor = first.next_cursor;
    assert_eq!(texts(&driver.query(&paged).await.unwrap(), "name"), ["b"]);

    let err = driver
        .build_changes(&delete(&view, vec![text("a")]))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation);
    assert!(err.message.contains("不能编辑"), "{}", err.message);
}

#[tokio::test]
async fn names_are_resolved_with_or_without_a_schema() {
    let Some((driver, s)) = setup().await else {
        return;
    };
    let other = format!("{s}_other");
    driver
        .raw_sql(&format!("CREATE SCHEMA {other}"))
        .await
        .unwrap();
    for schema in [&s, &other] {
        driver
            .raw_sql(&format!(
                "CREATE TABLE {schema}.same (id integer PRIMARY KEY);
                 INSERT INTO {schema}.same VALUES (1)"
            ))
            .await
            .unwrap();
    }
    assert_eq!(
        driver
            .query(&query(&format!("{s}.same")))
            .await
            .unwrap()
            .total,
        1,
        "带模式名时唯一"
    );
    let err = driver.query(&query("same")).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation);
    assert!(err.message.contains("有多个"), "{}", err.message);

    for missing in ["nope", "pg_class", "information_schema.tables"] {
        let err = driver.query(&query(missing)).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::NotFound, "{missing}: {}", err.message);
    }
}

#[tokio::test]
async fn read_only_is_enforced_by_the_driver_and_by_the_server() {
    let Some(fixture) = DbFixture::postgres() else {
        return;
    };
    let Some((writer, s)) = setup().await else {
        return;
    };
    let table = format!("{s}.ro");
    writer
        .raw_sql(&format!(
            "CREATE TABLE {table} (id integer PRIMARY KEY, name text);
             INSERT INTO {table} VALUES (1, '原值')"
        ))
        .await
        .unwrap();
    let reader = connect(&fixture, SslMode::Disabled, true).await;

    // 第一道闸：只读连接报出来的结构不可编辑，生成不了修改语句
    assert!(!reader.table_structure(&table).await.unwrap().editable);
    let changes = update(
        &table,
        vec![DbValue::Int(1).to_cell()],
        &[("name", text("改过了"))],
    );
    let err = reader.build_changes(&changes).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::ReadOnly, "{}", err.message);

    // 第二道闸：就算拿着别处生成的语句来执行，驱动也拒绝
    let statements = writer.build_changes(&changes).await.unwrap();
    let err = reader.apply(&statements).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::ReadOnly, "{}", err.message);

    // 第三道闸：绕过驱动直接在连接上执行写语句，服务器拒绝（default_transaction_read_only）
    let err = reader
        .raw_sql(&format!("UPDATE {table} SET name = '绕过' WHERE id = 1"))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ReadOnly, "{}", err.message);
    let err = reader
        .raw_sql(&format!("INSERT INTO {table} VALUES (2, 'x')"))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ReadOnly, "{}", err.message);
    assert_eq!(
        reader.query(&query(&table)).await.unwrap().total,
        1,
        "只读连接能读"
    );
    assert_eq!(server_text(&writer, &table, "name", 1).await, "原值");

    // 另一种方言的语句不执行
    let mut foreign = writer.build_changes(&changes).await.unwrap();
    foreign[0].dialect = crate::drivers::Dialect::Mysql;
    let err = writer.apply(&foreign).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation);
    assert!(
        err.message.contains("不是为这个方言生成"),
        "{}",
        err.message
    );
}

#[tokio::test]
async fn lock_and_statement_timeouts_follow_the_session_limits() {
    let Some(fixture) = DbFixture::postgres() else {
        return;
    };
    let limits = SessionLimits {
        statement_timeout: Duration::from_millis(1500),
        lock_timeout: Duration::from_secs(2),
    };
    let driver = PostgresDriver::connect_with_limits(
        &fixture.target(SslMode::Disabled),
        &fixture.secrets(),
        false,
        limits,
    )
    .await
    .unwrap();
    assert_eq!(driver.scalar("SHOW lock_timeout").await.unwrap(), "2s");
    // PostgreSQL 的 SHOW 只在能整除较大单位时才用秒显示，否则用毫秒
    assert_eq!(
        driver.scalar("SHOW statement_timeout").await.unwrap(),
        "1500ms"
    );

    let defaults = connect(&fixture, SslMode::Disabled, false).await;
    assert_eq!(
        defaults.scalar("SHOW lock_timeout").await.unwrap(),
        "10s",
        "默认的锁超时来自 SessionLimits"
    );
}

#[tokio::test]
async fn ssl_modes_encrypt_verify_and_refuse_as_documented() {
    let Some(fixture) = DbFixture::postgres() else {
        return;
    };
    async fn is_encrypted(driver: &PostgresDriver) -> String {
        driver
            .scalar("SELECT ssl::text FROM pg_stat_ssl WHERE pid = pg_backend_pid()")
            .await
            .unwrap()
    }

    // 禁用：明文
    let plain = connect(&fixture, SslMode::Disabled, false).await;
    assert_eq!(is_encrypted(&plain).await, "false");
    // 优先：服务器支持 TLS 就加密，不校验证书（夹具的证书是私有 CA 签的）
    let preferred = connect(&fixture, SslMode::Preferred, false).await;
    assert_eq!(is_encrypted(&preferred).await, "true");
    // 必填：用公共根证书校验，私有 CA 签的证书过不了；错误要指出下一步
    let err = connect_err(&fixture, SslMode::Required, false).await;
    assert_eq!(err.code, ErrorCode::Tls, "{}", err.message);
    assert!(err.message.contains("自定义 CA"), "{}", err.message);
    // 自定义 CA：对得上就通，并且确实是加密的
    let custom = connect(&fixture, SslMode::CustomCa, false).await;
    assert_eq!(is_encrypted(&custom).await, "true");
    assert!(!custom.list_objects().await.unwrap().is_empty());
    // 填错了 CA：连不上
    let mut wrong = fixture.target(SslMode::CustomCa);
    wrong.ssl.ca_file = Some(fixture.wrong_ca_file.to_string_lossy().into_owned());
    let err = PostgresDriver::connect(&wrong, &fixture.secrets(), false)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Tls, "{}", err.message);
    assert!(err.message.contains("自定义 CA"), "{}", err.message);
    // 主机名校验用的是连接地址：换成证书 SAN 里的另一个名字（localhost）也能过
    let mut other_name = fixture.target(SslMode::CustomCa);
    other_name.host = "localhost".to_string();
    PostgresDriver::connect(&other_name, &fixture.secrets(), false)
        .await
        .unwrap();
}

#[tokio::test]
async fn ssh_tunnels_reach_the_database_through_one_or_two_hops() {
    let Some(fixture) = DbFixture::postgres() else {
        return;
    };
    // 数据库只以容器名对 SSH 服务器可见：不走隧道时这个名字在宿主机上解析不到，
    // 所以下面能连上，就说明连接真的经过了 SSH
    let mut direct = fixture.tunnel_target(SshAuth::Password, false);
    direct.ssh = None;
    let err = PostgresDriver::connect(&direct, &fixture.secrets(), false)
        .await
        .unwrap_err();
    // 宿主机上解析不到这个容器名：要么立刻报错，要么卡在解析上直到超时
    assert!(
        matches!(err.code, ErrorCode::Connection | ErrorCode::Timeout),
        "{}",
        err.message
    );

    let connect_tunnel = |target: ServerTarget, secrets: Secrets| async move {
        PostgresDriver::connect(&target, &secrets, false).await
    };
    async fn works(driver: &PostgresDriver) -> String {
        assert!(driver.engine_label().starts_with("PostgreSQL"));
        driver.list_objects().await.unwrap();
        driver.scalar("SELECT current_database()").await.unwrap()
    }

    // 密码认证，一跳
    let driver = connect_tunnel(
        fixture.tunnel_target(SshAuth::Password, false),
        fixture.tunnel_secrets(),
    )
    .await
    .unwrap();
    assert_eq!(works(&driver).await, "dbharbor");
    drop(driver);

    // 私钥（带口令）认证，一跳
    let driver = connect_tunnel(
        fixture.tunnel_target(fixture.key_auth(), false),
        fixture.tunnel_secrets(),
    )
    .await
    .unwrap();
    assert_eq!(works(&driver).await, "dbharbor");

    // 经跳板机：跳板机用密码，内层用密码或私钥
    for auth in [SshAuth::Password, fixture.key_auth()] {
        let driver = connect_tunnel(fixture.tunnel_target(auth, true), fixture.tunnel_secrets())
            .await
            .unwrap();
        assert_eq!(works(&driver).await, "dbharbor");
    }

    // 主机密钥指纹对不上：拒绝连接，并给出配置的与实际看到的指纹
    let mut wrong_key = fixture.tunnel_target(SshAuth::Password, true);
    wrong_key.ssh.as_mut().unwrap().host_key =
        fixture.ssh.as_ref().unwrap().jump_fingerprint.clone();
    let err = connect_tunnel(wrong_key, fixture.tunnel_secrets())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Ssh, "{err:?}");
    assert!(err.message.contains("指纹"), "{}", err.message);
    assert!(
        err.message
            .contains(&fixture.ssh.as_ref().unwrap().inner_fingerprint),
        "{}",
        err.message
    );

    // 凭据不对：指明是哪一跳、哪种凭据
    let with = |change: fn(&mut Secrets)| {
        let mut secrets = fixture.tunnel_secrets();
        change(&mut secrets);
        secrets
    };
    let wrong_ssh_password = with(|secrets| secrets.ssh_password = Some("nope".to_string()));
    let err = connect_tunnel(
        fixture.tunnel_target(SshAuth::Password, true),
        wrong_ssh_password,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Ssh);
    assert!(err.message.contains("认证失败"), "{}", err.message);
    assert!(
        err.message
            .contains(&fixture.ssh.as_ref().unwrap().inner_host),
        "{}",
        err.message
    );

    let wrong_jump_password = with(|secrets| secrets.jump_password = Some("nope".to_string()));
    let err = connect_tunnel(
        fixture.tunnel_target(SshAuth::Password, true),
        wrong_jump_password,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Ssh);
    assert!(err.message.contains("认证失败"), "{}", err.message);
    assert!(
        err.message
            .contains(&fixture.ssh.as_ref().unwrap().jump_host),
        "{}",
        err.message
    );

    let wrong_passphrase = with(|secrets| secrets.ssh_key_passphrase = Some("nope".to_string()));
    let err = connect_tunnel(
        fixture.tunnel_target(fixture.key_auth(), false),
        wrong_passphrase,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Ssh);
    assert!(err.message.contains("口令"), "{}", err.message);

    let no_passphrase = with(|secrets| secrets.ssh_key_passphrase = None);
    let err = connect_tunnel(
        fixture.tunnel_target(fixture.key_auth(), false),
        no_passphrase,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Ssh);
    assert!(err.message.contains("口令保护"), "{}", err.message);

    // 隧道通了，但数据库地址在 SSH 服务器那边不存在：说明问题出在"数据库地址"上
    let mut no_database = fixture.tunnel_target(SshAuth::Password, false);
    no_database.host = "no-such-database".to_string();
    let err = connect_tunnel(no_database, fixture.tunnel_secrets())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Ssh, "{err:?}");
    assert!(err.message.contains("连不到数据库"), "{}", err.message);

    // 指纹没填：配置校验这一关就过不了
    let mut no_fingerprint = fixture.tunnel_target(SshAuth::Password, false);
    no_fingerprint.ssh.as_mut().unwrap().host_key = String::new();
    let err = connect_tunnel(no_fingerprint, fixture.tunnel_secrets())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation, "{}", err.message);
}

#[tokio::test]
async fn reads_reconnect_after_the_server_drops_the_connection() {
    let Some((driver, s)) = setup().await else {
        return;
    };
    let table = format!("{s}.keep");
    driver
        .raw_sql(&format!("CREATE TABLE {table} (id integer PRIMARY KEY)"))
        .await
        .unwrap();
    let pid = driver
        .scalar("SELECT pg_backend_pid()::text")
        .await
        .unwrap();

    // 服务器把这条连接踢掉（管理员终止、超时回收、网络抖动都是这个效果）
    let other = PostgresDriver::connect(
        &DbFixture::postgres().unwrap().target(SslMode::Disabled),
        &DbFixture::postgres().unwrap().secrets(),
        false,
    )
    .await
    .unwrap();
    other
        .raw_sql(&format!("SELECT pg_terminate_backend({pid})"))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // 下一次读取自动换一条连接，调用方看不到中断
    let objects = driver.list_objects().await.unwrap();
    assert!(objects.iter().any(|object| object.name == table));
    assert_ne!(
        driver
            .scalar("SELECT pg_backend_pid()::text")
            .await
            .unwrap(),
        pid,
        "确实换了一条新的物理连接"
    );
}

#[tokio::test]
async fn a_write_interrupted_by_a_lost_connection_is_reported_as_unknown_and_not_retried() {
    let Some((driver, s)) = setup().await else {
        return;
    };
    let table = format!("{s}.fragile");
    driver
        .raw_sql(&format!(
            "CREATE TABLE {table} (id integer PRIMARY KEY, name text);
             INSERT INTO {table} VALUES (1, '原值');
             CREATE FUNCTION {s}.kill_self() RETURNS trigger AS $$
               BEGIN PERFORM pg_terminate_backend(pg_backend_pid()); RETURN NEW; END $$ LANGUAGE plpgsql;
             CREATE TRIGGER kill_on_update BEFORE UPDATE ON {table}
               FOR EACH ROW EXECUTE FUNCTION {s}.kill_self()"
        ))
        .await
        .unwrap();

    let changes = update(
        &table,
        vec![DbValue::Int(1).to_cell()],
        &[("name", text("新值"))],
    );
    let statements = driver.build_changes(&changes).await.unwrap();
    let err = driver.apply(&statements).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Connection, "{}", err.message);
    assert!(err.message.contains("写入过程中"), "{}", err.message);
    assert_eq!(
        err.details
            .as_ref()
            .and_then(|details| details.get("outcome"))
            .and_then(|v| v.as_str()),
        Some("unknown")
    );

    // 那次修改没有生效（事务随连接一起没了），也没有被自动重来
    assert_eq!(server_text(&driver, &table, "name", 1).await, "原值");
    // 连接丢弃之后，读操作照常（自动重建）
    assert!(driver.list_objects().await.is_ok());
}

#[tokio::test]
async fn errors_are_translated_and_a_timed_out_statement_leaves_the_connection_usable() {
    let Some(fixture) = DbFixture::postgres() else {
        return;
    };
    let driver = PostgresDriver::connect_for_test(
        &fixture.target(SslMode::Disabled),
        &fixture.secrets(),
        false,
        std::time::Duration::from_secs(1),
    )
    .await
    .unwrap();
    let s = format!("t_{}_timeout", std::process::id());
    driver.raw_sql(&format!("CREATE SCHEMA {s}")).await.unwrap();
    let table = format!("{s}.t");
    driver
        .raw_sql(&format!(
            "CREATE TABLE {table} (id integer PRIMARY KEY, name text NOT NULL, email text UNIQUE);
             CREATE TABLE {s}.parent (id integer PRIMARY KEY);
             CREATE TABLE {s}.child (id integer PRIMARY KEY, parent_id integer REFERENCES {s}.parent (id));
             INSERT INTO {table} VALUES (1, 'a', 'a@x'), (2, 'b', 'b@x')"
        ))
        .await
        .unwrap();

    // 服务器在 1 秒处取消语句：报超时，连接还能继续用
    let started = std::time::Instant::now();
    let err = driver.raw_sql("SELECT pg_sleep(4)").await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Timeout, "{}", err.message);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(driver.query(&query(&table)).await.unwrap().total, 2);

    let key = vec![DbValue::Int(1).to_cell()];
    let apply_err = |changes: TableChangeset| {
        let driver = &driver;
        async move {
            let statements = driver.build_changes(&changes).await.unwrap();
            driver.apply(&statements).await.unwrap_err()
        }
    };
    let err = apply_err(update(&table, key.clone(), &[("email", text("b@x"))])).await;
    assert_eq!(err.code, ErrorCode::Database);
    assert!(err.message.contains("唯一约束"), "{}", err.message);
    let err = apply_err(update(
        &table,
        key.clone(),
        &[("name", DbValue::Null.to_cell())],
    ))
    .await;
    assert_eq!(err.code, ErrorCode::Validation);
    assert!(err.message.contains("不允许为空"), "{}", err.message);
    let err = apply_err(insert(
        &format!("{s}.child"),
        &[
            ("id", DbValue::Int(1).to_cell()),
            ("parent_id", DbValue::Int(9).to_cell()),
        ],
    ))
    .await;
    assert_eq!(err.code, ErrorCode::Database);
    assert!(err.message.contains("外键约束"), "{}", err.message);
    // 出错之后连接照常可用
    assert!(driver.list_objects().await.is_ok());

    // 密码不对
    let mut wrong_password = fixture.secrets();
    wrong_password.password = Some("nope".to_string());
    let err = PostgresDriver::connect(&fixture.target(SslMode::Disabled), &wrong_password, false)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Connection, "{}", err.message);
    assert!(err.message.contains("登录"), "{}", err.message);

    let mut no_db = fixture.target(SslMode::Disabled);
    no_db.database = "no_such_db".to_string();
    let err = PostgresDriver::connect(&no_db, &fixture.secrets(), false)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Connection);
    assert!(err.message.contains("数据库"), "{}", err.message);
}

#[tokio::test]
async fn reads_a_hundred_thousand_rows_in_one_go() {
    let Some((driver, s)) = setup().await else {
        return;
    };
    driver
        .raw_sql(&format!(
            "CREATE TABLE {s}.big (n integer PRIMARY KEY, label text); {}",
            large_insert(&format!("{s}.big"), "'row ' || ({})")
        ))
        .await
        .unwrap();
    assert_large_read(&driver, "PostgreSQL", &format!("{s}.big")).await;
}

/// 补全清单与对象树（都是表和视图）对得上：除了本进程里其他测试正在建、删的对象，两边是同一批。
fn assert_partial_lists_agree(
    listed: &[&str],
    relations: &[&str],
    from_other_tests: impl Fn(&str) -> bool,
) {
    let extra: Vec<&&str> = listed
        .iter()
        .filter(|name| !relations.contains(name) && !from_other_tests(name))
        .collect();
    let missing: Vec<&&str> = relations
        .iter()
        .filter(|name| !listed.contains(name) && !from_other_tests(name))
        .collect();
    assert!(
        extra.is_empty() && missing.is_empty(),
        "补全清单与对象树不一致：多了 {extra:?}，少了 {missing:?}"
    );
}

/// 可写连接上的只读路径（`read_raw`）：写语句一条都不执行，DML 和 DDL 都由**服务器**拒绝
/// （`BEGIN TRANSACTION READ ONLY`）。这是分级器之外独立的一道：就算一条写语句被误判成读，走到这里也执行不了。
/// 数据另开一条连接核对。
#[tokio::test]
async fn the_read_path_refuses_dml_and_ddl_by_the_server() {
    let Some(fixture) = DbFixture::postgres() else {
        return;
    };
    let Some((driver, s)) = setup().await else {
        return;
    };
    let table = format!("{s}.rp");
    driver
        .raw_sql(&format!(
            "CREATE TABLE {table} (id integer PRIMARY KEY, name text);
             INSERT INTO {table} VALUES (1, '原值')"
        ))
        .await
        .unwrap();
    let other = connect(&fixture, SslMode::Disabled, false).await;
    for sql in [
        format!("UPDATE {table} SET name = '绕过' WHERE id = 1"),
        format!("INSERT INTO {table} VALUES (2, 'x')"),
        format!("DELETE FROM {table} WHERE id = 1"),
        format!("ALTER TABLE {table} ADD COLUMN extra integer"),
        format!("TRUNCATE TABLE {table}"),
        format!("ALTER TABLE {table} RENAME TO rp_renamed"),
        format!("DROP TABLE {table}"),
    ] {
        let err = driver
            .read_raw(&sql, &[], 10, false)
            .await
            .expect_err(&format!("只读路径必须拒绝：{sql}"));
        assert_eq!(err.code, ErrorCode::ReadOnly, "{sql} → {}", err.message);
    }
    // 数据一个字节没变，表也还在（另开一条连接读）
    assert_eq!(server_text(&other, &table, "name", 1).await, "原值");
    assert_eq!(
        other
            .scalar(&format!("SELECT CAST(COUNT(*) AS text) FROM {table}"))
            .await
            .unwrap(),
        "1"
    );
    let structure = other.table_structure(&table).await.unwrap();
    assert_eq!(structure.columns.len(), 2, "没有多出列");
    // 读完之后照常可读可写
    let rows = driver
        .read_raw(&format!("SELECT id FROM {table}"), &[], 10, true)
        .await
        .unwrap();
    assert_eq!(rows.rows.len(), 1);
    driver
        .raw_sql(&format!("INSERT INTO {table} VALUES (3, '正常写入')"))
        .await
        .unwrap();
    assert_eq!(
        other
            .scalar(&format!("SELECT CAST(COUNT(*) AS text) FROM {table}"))
            .await
            .unwrap(),
        "2"
    );
}

/// PostgreSQL 的函数与存储过程内省：支持同名重载，按参数签名区分并取回各自的定义。
#[tokio::test]
async fn functions_and_procedures_including_overloads_are_listed_with_definitions() {
    let Some((driver, s)) = setup().await else {
        return;
    };
    driver
        .raw_sql(&format!(
            "CREATE FUNCTION {s}.combine(a int, b int) RETURNS int LANGUAGE sql AS $$ SELECT a + b $$;
             CREATE FUNCTION {s}.combine(a text, b text) RETURNS text LANGUAGE sql AS $$ SELECT a || '-' || b $$;
             CREATE PROCEDURE {s}.touch(IN x int) LANGUAGE plpgsql AS $$ BEGIN PERFORM x; END; $$;
             CREATE TABLE {s}.items (id int PRIMARY KEY);
             CREATE FUNCTION {s}.noop_trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END; $$;
             CREATE TRIGGER items_trg AFTER INSERT ON {s}.items FOR EACH ROW EXECUTE FUNCTION {s}.noop_trg();"
        ))
        .await
        .unwrap();

    let objects = driver.list_objects().await.unwrap();
    let overloads: Vec<&crate::drivers::DbObject> = objects
        .iter()
        .filter(|object| {
            object.kind == ObjectKind::Function && object.name == format!("{s}.combine")
        })
        .collect();
    assert_eq!(overloads.len(), 2, "{overloads:?}");
    let int_fn = overloads
        .iter()
        .find(|object| object.signature.as_deref() == Some("a integer, b integer"))
        .expect("整数重载");
    let text_fn = overloads
        .iter()
        .find(|object| object.signature.as_deref() == Some("a text, b text"))
        .expect("文本重载");
    let int_ddl = driver.object_ddl(int_fn).await.unwrap();
    assert!(
        int_ddl.contains("SELECT a + b") && int_ddl.ends_with(';'),
        "{int_ddl}"
    );
    let text_ddl = driver.object_ddl(text_fn).await.unwrap();
    assert!(
        text_ddl.contains("a || '-' || b") && text_ddl.ends_with(';'),
        "{text_ddl}"
    );

    // 同名重载不带签名时明确拒绝，不猜哪一个
    let err = driver
        .object_ddl(&crate::drivers::DbObject {
            kind: ObjectKind::Function,
            name: format!("{s}.combine"),
            table: None,
            signature: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation, "{}", err.message);

    // 存储过程
    let proc = objects
        .iter()
        .find(|object| object.kind == ObjectKind::Procedure && object.name == format!("{s}.touch"))
        .expect("存储过程应当列出");
    assert_eq!(proc.signature.as_deref(), Some("IN x integer"));
    let proc_ddl = driver.object_ddl(proc).await.unwrap();
    assert!(
        proc_ddl.contains("CREATE OR REPLACE PROCEDURE") && proc_ddl.contains("PERFORM x"),
        "{proc_ddl}"
    );

    // 不带 table 的触发器也能按模式查到定义（修掉了原来引用不存在的 pg_trigger.tgnamespace）
    let trg_ddl = driver
        .object_ddl(&crate::drivers::DbObject {
            kind: ObjectKind::Trigger,
            name: format!("{s}.items_trg"),
            table: None,
            signature: None,
        })
        .await
        .unwrap();
    assert!(trg_ddl.contains("CREATE TRIGGER items_trg"), "{trg_ddl}");

    // 不存在的函数 / 存储过程
    for kind in [ObjectKind::Function, ObjectKind::Procedure] {
        let err = driver
            .object_ddl(&crate::drivers::DbObject {
                kind,
                name: format!("{s}.no_such_routine"),
                table: None,
                signature: Some(String::new()),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::NotFound, "{}", err.message);
    }
}

/// 用同一套用例验证不同代的 PostgreSQL 目录。最旧的测试库没有 identity 和存储过程。
#[tokio::test]
async fn compat_catalog_and_columnless_checks() {
    let Some((driver, s)) = setup().await else {
        return;
    };
    let version: i32 = driver
        .scalar("SHOW server_version_num")
        .await
        .unwrap()
        .parse()
        .unwrap();
    let table = format!("{s}.compat");
    let identity = if version >= 100000 {
        "GENERATED BY DEFAULT AS IDENTITY"
    } else {
        ""
    };
    let extra = if version >= 180000 {
        ", result int GENERATED ALWAYS AS (id+1) VIRTUAL"
    } else if version >= 120000 {
        ", result int GENERATED ALWAYS AS (id+1) STORED"
    } else {
        ""
    };
    let include = if version >= 110000 {
        " INCLUDE (id)"
    } else {
        ""
    };
    driver.raw_sql(&format!(
        "CREATE TYPE {s}.bool AS ENUM ('pending', 'finished');
         CREATE TABLE {table} (id int {identity} PRIMARY KEY, payload bytea {extra},
                               status {s}.bool DEFAULT 'pending', CONSTRAINT no_column CHECK (true));
         CREATE INDEX compat_ix ON {table} (payload){include};
         CREATE FUNCTION {s}.inc(i integer) RETURNS integer LANGUAGE sql AS 'SELECT i+1';
         INSERT INTO {table}(id,payload) VALUES (1,decode('00ff','hex'))"
    )).await.unwrap();
    let objects = driver.list_objects().await.unwrap();
    let function = objects
        .iter()
        .find(|o| o.name == format!("{s}.inc"))
        .unwrap();
    assert_eq!(function.kind, ObjectKind::Function);
    assert!(driver
        .object_ddl(function)
        .await
        .unwrap()
        .contains("SELECT i+1"));
    // 带参数类型别名的对象变更也必须定位到同一个函数。
    let lookup = driver
        .read_raw(
            super::RESOLVE_ROUTINE_SQL,
            &[
                DbValue::Text(format!("{s}.inc(int)")),
                DbValue::Text("f".into()),
            ],
            2,
            false,
        )
        .await
        .unwrap();
    assert_eq!(lookup.rows.len(), 1);
    assert_eq!(lookup.rows[0][0].value.as_ref(), Some(&function.name));
    assert_eq!(lookup.rows[0][1].value, function.signature);
    let object = objects.iter().find(|o| o.name == table).unwrap();
    let info = driver.table_structure(&table).await.unwrap();
    assert_eq!(info.key_columns, Some(vec!["id".to_string()]));
    assert_eq!(info.autoincrement, version >= 100000);
    let index = info
        .indexes
        .iter()
        .find(|i| i.name.ends_with(".compat_ix"))
        .unwrap();
    assert_eq!(index.columns[0].as_deref(), Some("payload"));
    if version >= 110000 {
        assert_eq!(index.columns[1], None);
    }
    let ddl = driver.object_ddl(object).await.unwrap();
    assert!(ddl.contains("no_column"));
    assert_eq!(ddl.contains("AS IDENTITY"), version >= 100000);
    let result = driver.query(&query(&table)).await.unwrap();
    assert_eq!(cell(&result, 0, "payload").value.as_deref(), Some("00ff"));
    assert_eq!(cell(&result, 0, "status"), text("pending"));
    if version >= 120000 {
        assert!(info.columns[2].generated);
        assert!(
            ddl.contains(if version >= 180000 {
                " VIRTUAL"
            } else {
                " STORED"
            }),
            "{ddl}"
        );
        assert_eq!(cell(&result, 0, "result").value.as_deref(), Some("2"));
    }
    driver
        .raw_sql(&format!("DROP SCHEMA {s} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn compat_duplicate_columns_with_parameters() {
    let Some(fixture) = DbFixture::postgres() else {
        return;
    };
    let driver = connect(&fixture, SslMode::Disabled, true).await;
    let result = driver
        .read_raw(
            "SELECT $1::integer AS x, NULL::text AS x, '汉字'::text AS x FROM generate_series(1, 2)",
            &[DbValue::Int(42)],
            1,
            true,
        )
        .await
        .unwrap();
    assert!(result.truncated);
    assert!(result.columns.iter().all(|c| c.name == "x"));
    assert_eq!(result.rows.len(), 1);
    assert_eq!(
        result.rows[0],
        vec![
            DbValue::Int(42).to_cell(),
            DbValue::Null.to_cell(),
            text("汉字")
        ]
    );
}
