//! MySQL / MariaDB 驱动对着 Docker 夹具的集成测试。没有夹具时跳过并说明原因（见 `drivers::fixture`）。
//!
//! 同一套测试对 MySQL 与 MariaDB 各跑一遍（哪个夹具在就用哪个）：两者在整数的显示宽度、JSON 的
//! 规范化、语句超时的变量名上都有差别，驱动必须都照顾到。每个测试用自己的表，互不干扰，可以并行跑。

use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use super::MysqlDriver;
use crate::drivers::fixture::{assert_large_read, large_insert, ApplyForTests};
use crate::{
    drivers::{
        endpoint::{Secrets, ServerTarget, SshAuth, SslMode},
        fixture::DbFixture,
        value::{ColumnFilter, RowDelete, RowInsert, SortSpec},
        CellKind, CellUpdate, ColumnExtras, DbCell, DbDriver, DbObject, DbValue, FilterOp,
        ObjectKind, ResultSet, RowUpdate, SessionLimits, StatementKind, TableChangeset, TableQuery,
    },
    error::{AppError, ErrorCode},
};

static TABLE_SEQ: AtomicUsize = AtomicUsize::new(0);

fn text(value: &str) -> DbCell {
    DbValue::Text(value.to_string()).to_cell()
}

/// 可用的夹具：MySQL 必须有（缺了会跳过，CI 上算失败），MariaDB 可选。
fn engines() -> Vec<DbFixture> {
    [DbFixture::mysql(), DbFixture::mariadb()]
        .into_iter()
        .flatten()
        .collect()
}

/// 连上夹具（明文直连），返回驱动和这次调用独占的表名前缀。
async fn setup(fixture: &DbFixture) -> (MysqlDriver, String) {
    let driver = connect(fixture, SslMode::Disabled, false).await;
    let prefix = format!(
        "t_{}_{}",
        std::process::id(),
        TABLE_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    (driver, prefix)
}

async fn connect(fixture: &DbFixture, ssl: SslMode, read_only: bool) -> MysqlDriver {
    MysqlDriver::connect(&fixture.target(ssl), &fixture.secrets(), read_only)
        .await
        .unwrap()
}

async fn connect_err(fixture: &DbFixture, ssl: SslMode, read_only: bool) -> AppError {
    MysqlDriver::connect(&fixture.target(ssl), &fixture.secrets(), read_only)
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

fn index_of(result: &ResultSet, column: &str) -> usize {
    result
        .columns
        .iter()
        .position(|c| c.name == column)
        .expect("测试引用的列应存在")
}

fn texts(result: &ResultSet, column: &str) -> Vec<String> {
    let index = index_of(result, column);
    result
        .rows
        .iter()
        .map(|row| row.cells[index].value.clone().unwrap_or_default())
        .collect()
}

fn cell(result: &ResultSet, row: usize, column: &str) -> DbCell {
    result.rows[row].cells[index_of(result, column)].clone()
}

/// 表里某一列的服务器文本输出（`mysql` 客户端看到的写法）；值为 NULL 时是 `None`。
async fn server_text(driver: &MysqlDriver, table: &str, column: &str, id: i64) -> Option<String> {
    driver
        .scalar(&format!("SELECT `{column}` FROM {table} WHERE id = {id}"))
        .await
        .unwrap()
}

/// 类型测试里每一列在服务器上的规范文本：二进制按十六进制、BIT 按无符号整数、空间数据按 WKT，
/// 其余按 `CAST(col AS CHAR)`；值为 NULL 时是 `None`。
async fn canonical(driver: &MysqlDriver, table: &str, column: &str, id: i64) -> Option<String> {
    let expression = match column {
        "bin" | "vb" | "bl" => format!("HEX(`{column}`)"),
        "bt" => "CAST(`bt` AS UNSIGNED)".to_string(),
        "geo" => "ST_AsText(`geo`)".to_string(),
        other => format!("CAST(`{other}` AS CHAR)"),
    };
    driver
        .scalar(&format!("SELECT {expression} FROM {table} WHERE id = {id}"))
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

async fn apply(driver: &MysqlDriver, changes: &TableChangeset) -> usize {
    let statements = driver.build_changes(changes).await.unwrap();
    driver.apply(&statements).await.unwrap().statements
}

/// 生成 `(1, 1), (2, 2), …`：直接列出来，不依赖哪一家的递归查询。
fn number_tuples(count: u32) -> String {
    (1..=count)
        .map(|g| format!("({g}, {g})"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[tokio::test]
async fn connects_lists_objects_and_reads_structures() {
    for fixture in engines() {
        let db = &fixture.database;
        let (driver, p) = setup(&fixture).await;
        assert!(
            driver.engine_label().starts_with(fixture.label),
            "{}",
            driver.engine_label()
        );

        driver
            .raw_sql(&format!(
                "CREATE TABLE {db}.{p}_cities (id int PRIMARY KEY, name varchar(50) CHARACTER SET utf8mb4);
                 CREATE TABLE {db}.{p}_users (
                     id int PRIMARY KEY AUTO_INCREMENT,
                     name varchar(50) NOT NULL,
                     email varchar(100),
                     score double,
                     city_id int,
                     CONSTRAINT {p}_users_city FOREIGN KEY (city_id) REFERENCES {db}.{p}_cities (id));
                 CREATE INDEX {p}_users_email_idx ON {db}.{p}_users (email);
                 CREATE VIEW {db}.{p}_active_users AS SELECT id, name FROM {db}.{p}_users WHERE score > 0;
                 CREATE TABLE {db}.{p}_log (note varchar(100));
                 CREATE TRIGGER {p}_users_log AFTER INSERT ON {db}.{p}_users
                     FOR EACH ROW INSERT INTO {db}.{p}_log VALUES ('inserted');
                 INSERT INTO {db}.{p}_cities VALUES (1, '上海');
                 INSERT INTO {db}.{p}_users (name, email, score, city_id) VALUES
                     ('Alice', 'alice@example.com', 9.5, 1), ('Bob', NULL, NULL, NULL)"
            ))
            .await
            .unwrap();

        let objects = driver.list_objects().await.unwrap();
        let listed = |kind: ObjectKind, name: &str| {
            objects
                .iter()
                .any(|object| object.kind == kind && object.name == name)
        };
        assert!(listed(ObjectKind::Table, &format!("{db}.{p}_users")));
        assert!(listed(ObjectKind::View, &format!("{db}.{p}_active_users")));
        // 系统库（mysql、information_schema……）不在列表里
        assert!(objects.iter().all(|object| {
            ![
                "mysql.",
                "information_schema.",
                "performance_schema.",
                "sys.",
            ]
            .iter()
            .any(|system| object.name.starts_with(system))
        }));
        // 单独建的索引列出来并带上所属的表；主键背后的索引不列
        let index = objects
            .iter()
            .find(|object| object.name == format!("{db}.{p}_users.{p}_users_email_idx"))
            .expect("单独建的索引应当列出");
        assert_eq!(index.kind, ObjectKind::Index);
        assert_eq!(
            index.table.as_deref(),
            Some(format!("{db}.{p}_users").as_str())
        );
        assert!(!objects
            .iter()
            .any(|object| object.name == format!("{db}.{p}_users.PRIMARY")));
        // 触发器挂在它的表下面
        let trigger = objects
            .iter()
            .find(|object| object.name == format!("{db}.{p}_users_log"))
            .expect("触发器应当列出");
        assert_eq!(trigger.kind, ObjectKind::Trigger);
        assert_eq!(
            trigger.table.as_deref(),
            Some(format!("{db}.{p}_users").as_str())
        );

        let info = driver
            .table_structure(&format!("{db}.{p}_users"))
            .await
            .unwrap();
        let columns: Vec<&str> = info.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(columns, ["id", "name", "email", "score", "city_id"]);
        assert_eq!(info.key_columns, Some(vec!["id".to_string()]));
        assert!(info.editable && info.autoincrement);
        // 整表读取也会临时调整语句超时；缺少该变量的 MySQL 5.6 一样要能读。
        let image = driver
            .image_table(&format!("{db}.{p}_users"))
            .await
            .unwrap();
        let count = driver.snapshot_rows(&image, &mut |_| Ok(())).await.unwrap();
        assert_eq!(count, 2);
        assert!(info.columns[0].primary_key && info.columns[0].primary_key_position == 1);
        // MySQL 8 不再显示整数的位宽（`int`），MariaDB 仍然显示（`int(11)`）
        assert!(
            info.columns[0].declared_type.starts_with("int"),
            "{}",
            info.columns[0].declared_type
        );
        assert!(!info.columns[1].nullable);
        assert!(info.columns[2].nullable);
        assert!(info.columns[2].default_value.is_none());
        assert_eq!(info.foreign_keys.len(), 1);
        assert_eq!(info.foreign_keys[0].column, "city_id");
        assert_eq!(
            info.foreign_keys[0].references_table,
            format!("{db}.{p}_cities")
        );
        assert_eq!(
            info.foreign_keys[0].references_column.as_deref(),
            Some("id")
        );
        // 主键和手动建的索引都归在表的结构里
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
        let from_other_tests = |name: &str| {
            name.split_once('.')
                .is_some_and(|(_, table)| table.starts_with(&format!("t_{}_", std::process::id())))
        };
        assert_partial_lists_agree(&listed, &relations, from_other_tests);
        let own = format!("{db}.{p}_");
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
            .find(|entry| entry.name == format!("{db}.{p}_users"))
            .expect("补全清单里有 users");
        assert_eq!(users.kind, ObjectKind::Table);
        assert_eq!(users.columns, ["id", "name", "email", "score", "city_id"]);
        let view = schema
            .iter()
            .find(|entry| entry.name == format!("{db}.{p}_active_users"))
            .expect("补全清单里有 active_users");
        assert_eq!(view.kind, ObjectKind::View);
        assert_eq!(view.columns, ["id", "name"]);
        // 系统库不在里面
        assert!(schema.iter().all(|entry| !entry.name.starts_with("mysql.")
            && !entry.name.starts_with("information_schema.")));
        // 不带库名的表名默认在当前库下面：由数据库自己报（DATABASE()），不靠"哪个库里表最多"去猜
        assert_eq!(
            driver.default_schema().await.unwrap().as_deref(),
            Some(db.as_str())
        );

        let ddl = driver
            .object_ddl(&DbObject {
                kind: ObjectKind::Table,
                name: format!("{db}.{p}_users"),
                table: None,
                signature: None,
            })
            .await
            .unwrap();
        assert!(ddl.contains("CREATE TABLE"), "{ddl}");
        assert!(ddl.contains("AUTO_INCREMENT"), "{ddl}");
        assert!(ddl.contains(&format!("KEY `{p}_users_email_idx`")), "{ddl}");
        assert!(ddl.contains("FOREIGN KEY"), "{ddl}");

        let view = driver
            .object_ddl(&DbObject {
                kind: ObjectKind::View,
                name: format!("{db}.{p}_active_users"),
                table: None,
                signature: None,
            })
            .await
            .unwrap();
        // 两家都把定义还原成小写关键字的语句（`CREATE ALGORITHM=UNDEFINED … VIEW … AS select …`）
        assert!(view.contains("VIEW"), "{view}");
        assert!(view.to_lowercase().contains("as select"), "{view}");

        let trigger = driver
            .object_ddl(&DbObject {
                kind: ObjectKind::Trigger,
                name: format!("{db}.{p}_users_log"),
                table: Some(format!("{db}.{p}_users")),
                signature: None,
            })
            .await
            .unwrap();
        assert!(
            trigger.contains("TRIGGER") && trigger.contains("inserted"),
            "{trigger}"
        );

        let index = driver
            .object_ddl(&DbObject {
                kind: ObjectKind::Index,
                name: format!("{db}.{p}_users.{p}_users_email_idx"),
                table: Some(format!("{db}.{p}_users")),
                signature: None,
            })
            .await
            .unwrap();
        assert!(index.starts_with("-- 索引"), "{index}");
        assert!(
            index.contains(&format!("KEY `{p}_users_email_idx`")),
            "{index}"
        );

        // 不存在的对象
        for (kind, name) in [
            (ObjectKind::Table, format!("{db}.no_such_table_{p}")),
            (ObjectKind::View, format!("{db}.no_such_view_{p}")),
            (ObjectKind::Trigger, format!("{db}.no_such_trigger_{p}")),
            (ObjectKind::Function, format!("{db}.no_such_func_{p}")),
            (ObjectKind::Procedure, format!("{db}.no_such_proc_{p}")),
        ] {
            let err = driver
                .object_ddl(&DbObject {
                    kind,
                    name: name.clone(),
                    table: None,
                    signature: None,
                })
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::NotFound, "{name}: {}", err.message);
        }
    }
}

#[tokio::test]
async fn crud_goes_through_parameterized_statements_in_one_transaction() {
    for fixture in engines() {
        let db = &fixture.database;
        let (driver, p) = setup(&fixture).await;
        let table = format!("{db}.{p}_notes");
        driver
            .raw_sql(&format!(
                "CREATE TABLE {table} (
                     id int PRIMARY KEY,
                     title varchar(100) NOT NULL,
                     body text,
                     hits int NOT NULL DEFAULT 0) CHARACTER SET utf8mb4;
                 INSERT INTO {table} VALUES (1, '第一篇', '正文', 3), (2, '第二篇', NULL, 0)"
            ))
            .await
            .unwrap();

        let page = driver.query(&query(&table)).await.unwrap();
        assert_eq!(page.total, 2);
        assert_eq!(page.key_columns, ["id"]);
        assert_eq!(texts(&page, "title"), ["第一篇", "第二篇"]);

        // 新增：SQL 用 ? 占位符，值全在参数里；标题里的引号只是数据
        let statements = driver
            .build_changes(&insert(
                &table,
                &[
                    ("id", DbValue::Int(3).to_cell()),
                    ("title", text("it's \"quoted\"; --")),
                    ("body", DbValue::Null.to_cell()),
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
                "INSERT INTO `{db}`.`{p}_notes` (`id`, `title`, `body`, `hits`) VALUES (?, ?, ?, ?)"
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
        let set_hits = |value: i64| {
            update(
                &table,
                key.clone(),
                &[("hits", DbValue::Int(value).to_cell())],
            )
        };
        assert_eq!(apply(&driver, &set_hits(4)).await, 1);
        assert_eq!(
            server_text(&driver, &table, "hits", 1).await,
            Some("4".to_string())
        );
        // 值没变的修改也算命中一行（连接打开了 CLIENT_FOUND_ROWS），不会被当成"行已不存在"
        assert_eq!(apply(&driver, &set_hits(4)).await, 1);
        apply(&driver, &delete(&table, vec![DbValue::Int(2).to_cell()])).await;
        assert_eq!(driver.query(&query(&table)).await.unwrap().total, 2);

        // 定位不到那一行（已被别处删除）：整批撤销，报"不存在"
        let missing = update(
            &table,
            vec![DbValue::Int(2).to_cell()],
            &[("hits", DbValue::Int(9).to_cell())],
        );
        let statements = driver.build_changes(&missing).await.unwrap();
        // 那一行已经被别处改掉：语句命中 0 行，整批回滚，报告"数据与留底对不上"
        let err = driver.apply(&statements).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Conflict);
        assert!(err.message.contains("实际影响 0 行"), "{}", err.message);
        assert_eq!(
            server_text(&driver, &table, "hits", 1).await,
            Some("4".to_string())
        );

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
            Some("4".to_string()),
            "出错时整体回滚"
        );

        // 生成列、不存在的列都被拒绝
        driver
            .raw_sql(&format!(
                "ALTER TABLE {table} ADD COLUMN doubled int GENERATED ALWAYS AS (hits * 2) STORED"
            ))
            .await
            .unwrap();
        let structure = driver.table_structure(&table).await.unwrap();
        assert!(structure.columns[4].generated, "{:?}", structure.columns);
        assert!(!structure.columns[0].generated);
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
            .build_changes(&update(&table, key, &[("nope", text("x"))]))
            .await
            .unwrap_err();
        assert!(err.message.contains("没有列"), "{}", err.message);
    }
}

#[tokio::test]
async fn keyset_paging_visits_every_row_once_in_both_directions() {
    for fixture in engines() {
        let db = &fixture.database;
        let (driver, p) = setup(&fixture).await;
        let table = format!("{db}.{p}_numbers");
        driver
            .raw_sql(&format!(
                "CREATE TABLE {table} (id int PRIMARY KEY, n int);
                 INSERT INTO {table} VALUES {}",
                number_tuples(25)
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

        // 主键是"文本 + 二进制"的复合键：定位值和游标都按各自的类型绑定
        let tags = format!("{db}.{p}_tags");
        driver
            .raw_sql(&format!(
                "CREATE TABLE {tags} (category varchar(20), code varbinary(4), label varchar(20), \
                     PRIMARY KEY (category, code));
                 INSERT INTO {tags} VALUES ('a', x'00ff', '一'), ('a', x'0100', '二'), \
                     ('b', x'0000', '三'), ('b', x'00ff41', '四'), ('c', x'deadbeef', '五')"
            ))
            .await
            .unwrap();
        let structure = driver.table_structure(&tags).await.unwrap();
        assert_eq!(
            structure.key_columns,
            Some(vec!["category".to_string(), "code".to_string()])
        );
        let mut page = query(&tags);
        page.limit = 2;
        let mut seen = Vec::new();
        loop {
            let result = driver.query(&page).await.unwrap();
            for row in &result.rows {
                seen.push((
                    row.key[0].value.clone(),
                    row.key[1].value.clone(),
                    row.cells[2].value.clone(),
                ));
            }
            match result.next_cursor {
                Some(cursor) => page.cursor = Some(cursor),
                None => break,
            }
        }
        assert_eq!(
            seen,
            [
                (Some("a".into()), Some("00FF".into()), Some("一".into())),
                (Some("a".into()), Some("0100".into()), Some("二".into())),
                (Some("b".into()), Some("0000".into()), Some("三".into())),
                (Some("b".into()), Some("00FF41".into()), Some("四".into())),
                (Some("c".into()), Some("DEADBEEF".into()), Some("五".into())),
            ],
            "按（文本主键，二进制主键）的次序各出现一次"
        );
        assert_eq!(
            apply(
                &driver,
                &update(
                    &tags,
                    vec![text("b"), DbValue::Bytes(vec![0x00, 0xff, 0x41]).to_cell()],
                    &[("label", text("改过了"))]
                )
            )
            .await,
            1
        );
        assert_eq!(
            driver
                .scalar(&format!(
                    "SELECT label FROM {tags} WHERE category = 'b' AND code = x'00ff41'"
                ))
                .await
                .unwrap(),
            Some("改过了".to_string())
        );
    }
}

#[tokio::test]
async fn cursor_paging_agrees_with_offset_paging_when_sorts_have_ties_and_nulls() {
    for fixture in engines() {
        let db = &fixture.database;
        let (driver, p) = setup(&fixture).await;
        let table = format!("{db}.{p}_ties");
        let rows: Vec<String> = (1..=30)
            .map(|g| {
                let label = if g % 5 == 0 {
                    "NULL".to_string()
                } else {
                    format!("'v{g}'")
                };
                format!("({g}, {}, {label})", g % 3)
            })
            .collect();
        driver
            .raw_sql(&format!(
                "CREATE TABLE {table} (id int PRIMARY KEY, grp int, label varchar(20)) \
                     CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci;
                 INSERT INTO {table} VALUES {}",
                rows.join(", ")
            ))
            .await
            .unwrap();
        // 两家的服务器都是升序时 NULL 排最前、降序时排最后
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
}

#[tokio::test]
async fn filters_sorts_and_rejections_match_the_other_drivers() {
    for fixture in engines() {
        let db = &fixture.database;
        let (driver, p) = setup(&fixture).await;
        let table = format!("{db}.{p}_users");
        driver
            .raw_sql(&format!(
                "CREATE TABLE {table} (id int PRIMARY KEY, name varchar(50) NOT NULL, email varchar(100), note varchar(100)) \
                     CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci;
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
        // "包含"不区分大小写，与另外两个驱动一致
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
        // % _ ! 是字面字符（这里用 ! 当转义符）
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
}

#[tokio::test]
async fn every_type_round_trips_as_the_servers_own_text() {
    for fixture in engines() {
        let db = &fixture.database;
        let (driver, p) = setup(&fixture).await;
        let table = format!("{db}.{p}_kinds");
        driver
            .raw_sql(&format!(
                r#"CREATE TABLE {table} (
                     id int PRIMARY KEY,
                     ti tinyint, tu tinyint unsigned, si smallint, bi bigint, bu bigint unsigned,
                     de decimal(12,4), fl float, db double,
                     ch char(5), vc varchar(50), tx text,
                     bin binary(3), vb varbinary(8), bl blob,
                     js json,
                     d date, t time(3), dt datetime(6), ts timestamp(3) NULL,
                     yr year, bt bit(8),
                     en enum ('sad', 'ok', 'happy'), st set ('a', 'b', 'c', 'd'),
                     geo point,
                     nul int) CHARACTER SET utf8mb4;
                   INSERT INTO {table} (id, ti, tu, si, bi, bu, de, fl, db, ch, vc, tx, bin, vb, bl, js,
                                       d, t, dt, ts, yr, bt, en, st, geo)
                   VALUES (1, -128, 255, 32767, 9223372036854775807, 18446744073709551615, 12345678.1234,
                           0.1, 0.1, 'ab', '你好，世界 '' " \\ {{}}', 'line1\nline2', x'00ff41', x'decafbad', x'00',
                           '{{"a": [1, 2, null], "b": "x"}}', '2026-12-31', '-838:59:59.000',
                           '2026-12-31 23:59:59.123456', '2026-06-30 12:00:00.5', 2026, b'10110101',
                           'happy', 'a,c', ST_GeomFromText('POINT(1.5 -2.5)'));
                   INSERT INTO {table} (id) VALUES (2)"#
            ))
            .await
            .unwrap();

        let page = driver.query(&query(&table)).await.unwrap();
        assert_eq!(page.total, 2);
        let kinds: Vec<(&str, CellKind)> = page
            .columns
            .iter()
            .map(|column| (column.name.as_str(), column.cell_kind))
            .collect();
        for (name, kind) in [
            ("id", CellKind::Int),
            ("ti", CellKind::Int),
            ("tu", CellKind::Uint),
            ("si", CellKind::Int),
            ("bi", CellKind::Int),
            ("bu", CellKind::Uint),
            ("de", CellKind::Numeric),
            ("fl", CellKind::Float),
            ("db", CellKind::Float),
            ("ch", CellKind::Text),
            ("vc", CellKind::Text),
            ("tx", CellKind::Text),
            ("bin", CellKind::Bytes),
            ("vb", CellKind::Bytes),
            ("bl", CellKind::Bytes),
            // MariaDB 把 JSON 列当作带 json_valid 检查的 LONGTEXT，按文本承载
            (
                "js",
                if fixture.label == "MariaDB" {
                    CellKind::Text
                } else {
                    CellKind::Json
                },
            ),
            ("d", CellKind::Date),
            // TIME 可以是负数、可以超过 24 小时，按文本承载
            ("t", CellKind::Text),
            ("dt", CellKind::DateTime),
            ("ts", CellKind::DateTime),
            ("yr", CellKind::Int),
            ("bt", CellKind::Uint),
            ("en", CellKind::Text),
            ("st", CellKind::Text),
            ("geo", CellKind::Text),
            ("nul", CellKind::Int),
        ] {
            assert!(kinds.contains(&(name, kind)), "{name} 的类型 {kinds:?}");
        }

        // 读到的每一个值都与服务器自己的规范文本逐字相同（`nul` 这一列本来就是 NULL，单独断言）
        let expected = |column: &str| cell(&page, 0, column).value.clone();
        for column in page.columns.iter().filter(|column| column.name != "nul") {
            assert_eq!(
                expected(&column.name),
                canonical(&driver, &table, &column.name, 1).await,
                "列 {}",
                column.name
            );
        }
        assert_eq!(expected("de"), Some("12345678.1234".to_string()));
        assert_eq!(expected("bu"), Some("18446744073709551615".to_string()));
        assert_eq!(
            expected("bin"),
            Some("00FF41".to_string()),
            "二进制按服务器的大写十六进制承载"
        );
        assert_eq!(expected("bl"), Some("00".to_string()));
        assert_eq!(expected("vc"), Some("你好，世界 ' \" \\ {}".to_string()));
        assert_eq!(expected("tx"), Some("line1\nline2".to_string()));
        assert_eq!(expected("d"), Some("2026-12-31".to_string()));
        assert_eq!(expected("t"), Some("-838:59:59.000".to_string()));
        assert_eq!(
            expected("dt"),
            Some("2026-12-31 23:59:59.123456".to_string())
        );
        assert_eq!(expected("yr"), Some("2026".to_string()));
        assert_eq!(expected("bt"), Some("181".to_string()), "BIT 按整数承载");
        assert_eq!(expected("en"), Some("happy".to_string()));
        assert_eq!(expected("st"), Some("a,c".to_string()));
        assert_eq!(expected("geo"), Some("POINT(1.5 -2.5)".to_string()));
        assert_eq!(expected("nul"), None);

        // 全是 NULL 的那一行
        for column in &page.columns {
            let got = cell(&page, 1, &column.name);
            if column.name == "id" {
                assert_eq!(got.value, Some("2".to_string()));
            } else {
                assert_eq!(got.kind, CellKind::Null, "列 {}", column.name);
                assert_eq!(got.value, None, "列 {}", column.name);
            }
        }

        // 原样写回一行（只换主键；空间数据列不能按文本写回，下面单独验证）：读到的与第一行逐列相同
        let values: Vec<(&str, DbCell)> = page
            .columns
            .iter()
            .zip(&page.rows[0].cells)
            .filter(|(column, _)| column.name != "geo")
            .map(|(column, cell)| {
                let cell = if column.name == "id" {
                    DbValue::Int(3).to_cell()
                } else {
                    cell.clone()
                };
                (column.name.as_str(), cell)
            })
            .collect();
        apply(&driver, &insert(&table, &values)).await;
        for column in page.columns.iter().filter(|column| column.name != "id") {
            if column.name == "geo" {
                continue;
            }
            // 二进制和位串可能不是 UTF-8，按服务器的规范表示逐字比较，不能先做有损解码。
            assert_eq!(
                canonical(&driver, &table, &column.name, 1).await,
                canonical(&driver, &table, &column.name, 3).await,
                "写回后列 {} 走样了",
                column.name
            );
        }

        // 空间数据列读得出来，但写不回去：拒绝并说明怎么办
        let err = driver
            .build_changes(&insert(
                &table,
                &[
                    ("id", DbValue::Int(6).to_cell()),
                    ("geo", text("POINT(9 9)")),
                ],
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation, "{}", err.message);
        assert!(err.message.contains("空间数据"), "{}", err.message);
        assert_eq!(
            driver
                .scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .await
                .unwrap(),
            Some("3".to_string()),
            "被拒绝的新增没有执行"
        );

        // 再写一行用户手输的值：每一种都按服务器的文本语法解析，读回来是规范文本
        let typed = |kind: CellKind, value: &str| DbValue::Typed(kind, value.to_string()).to_cell();
        apply(
            &driver,
            &insert(
                &table,
                &[
                    ("id", DbValue::Int(4).to_cell()),
                    ("ti", DbValue::Int(-128).to_cell()),
                    ("tu", DbValue::UInt(255).to_cell()),
                    ("si", DbValue::Int(-32768).to_cell()),
                    ("bi", DbValue::Int(i64::MIN).to_cell()),
                    ("bu", DbValue::UInt(u64::MAX).to_cell()),
                    ("de", typed(CellKind::Numeric, "1.5000")),
                    ("fl", DbValue::Float(1e30).to_cell()),
                    ("db", DbValue::Float(1e300).to_cell()),
                    ("ch", text("ab")),
                    ("vc", text("line1\nline2\ttab 😀")),
                    ("tx", DbValue::Null.to_cell()),
                    ("bin", DbValue::Bytes(vec![0xde, 0xad, 0xbe]).to_cell()),
                    ("vb", DbValue::Bytes(vec![0x00, 0xff]).to_cell()),
                    ("bl", DbValue::Bytes(Vec::new()).to_cell()),
                    ("js", typed(CellKind::Json, "{\"z\": 1}")),
                    ("d", typed(CellKind::Date, "2000-02-29")),
                    ("t", text("25:00:00")),
                    (
                        "dt",
                        typed(CellKind::DateTime, "2026-06-30T00:00:00.000001"),
                    ),
                    ("ts", typed(CellKind::DateTime, "2026-01-02 03:04:05.678")),
                    ("yr", DbValue::Int(1901).to_cell()),
                    ("bt", DbValue::UInt(255).to_cell()),
                    ("en", text("sad")),
                    ("st", text("b,d")),
                    ("nul", DbValue::Int(7).to_cell()),
                ],
            ),
        )
        .await;
        let page = driver.query(&query(&table)).await.unwrap();
        let row = page
            .rows
            .iter()
            .position(|row| row.key[0].value.as_deref() == Some("4"))
            .unwrap();
        let got = |column: &str| cell(&page, row, column).value.clone();
        assert_eq!(
            got("de"),
            Some("1.5000".to_string()),
            "精确小数保留末尾的 0"
        );
        assert_eq!(got("bin"), Some("DEADBE".to_string()));
        assert_eq!(got("vb"), Some("00FF".to_string()));
        assert_eq!(got("bl"), Some(String::new()), "空的二进制值往返后还是空的");
        assert_eq!(got("js"), Some("{\"z\": 1}".to_string()));
        assert_eq!(got("vc"), Some("line1\nline2\ttab 😀".to_string()));
        assert_eq!(got("tx"), None);
        assert_eq!(got("d"), Some("2000-02-29".to_string()));
        assert_eq!(got("t"), Some("25:00:00.000".to_string()));
        assert_eq!(got("dt"), Some("2026-06-30 00:00:00.000001".to_string()));
        assert_eq!(got("ts"), Some("2026-01-02 03:04:05.678".to_string()));
        assert_eq!(got("bi"), Some("-9223372036854775808".to_string()));
        assert_eq!(got("yr"), Some("1901".to_string()));
        assert_eq!(got("bt"), Some("255".to_string()));
        assert_eq!(got("st"), Some("b,d".to_string()));
        assert_eq!(got("nul"), Some("7".to_string()));
        // 这一行的每一列同样与服务器文本一致
        for column in &page.columns {
            if column.name == "geo" {
                continue;
            }
            assert_eq!(
                got(&column.name),
                canonical(&driver, &table, &column.name, 4).await,
                "列 {}",
                column.name
            );
        }

        // 修改：把第一行的小数、时间、集合改成新值，再读回来
        let key = vec![DbValue::Int(1).to_cell()];
        let changes = update(
            &table,
            key.clone(),
            &[
                ("de", typed(CellKind::Numeric, "-0.0001")),
                ("dt", typed(CellKind::DateTime, "2000-02-29 12:00:00")),
                ("st", text("b")),
                ("ch", DbValue::Null.to_cell()),
            ],
        );
        apply(&driver, &changes).await;
        for (column, want) in [
            ("de", Some("-0.0001".to_string())),
            ("dt", Some("2000-02-29 12:00:00.000000".to_string())),
            ("st", Some("b".to_string())),
            ("ch", None),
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
            &[("si", DbValue::Int(40000).to_cell())],
        );
        let err = driver
            .apply(&driver.build_changes(&bad).await.unwrap())
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation, "{}", err.message);
        assert!(driver.list_objects().await.is_ok(), "连接还能用");
    }
}

#[tokio::test]
async fn tables_without_a_primary_key_and_views_are_read_only() {
    for fixture in engines() {
        let db = &fixture.database;
        let (driver, p) = setup(&fixture).await;
        let table = format!("{db}.{p}_tags");
        let view = format!("{db}.{p}_v");
        driver
            .raw_sql(&format!(
                "CREATE TABLE {table} (label varchar(20), weight int);
                 INSERT INTO {table} VALUES ('alpha', 1), ('beta', 2), ('alpha', 1);
                 CREATE TABLE {db}.{p}_base (id int PRIMARY KEY, name varchar(20));
                 INSERT INTO {db}.{p}_base VALUES (1, 'a'), (2, 'b');
                 CREATE VIEW {view} AS SELECT name FROM {db}.{p}_base"
            ))
            .await
            .unwrap();

        // 没有主键的表：MySQL 没有能当行号用的列，读得到、改不了
        let info = driver.table_structure(&table).await.unwrap();
        assert!(!info.editable);
        assert_eq!(info.key_columns, None);
        let page = driver.query(&query(&table)).await.unwrap();
        assert_eq!(texts(&page, "label"), ["alpha", "alpha", "beta"]);
        assert!(page.rows.iter().all(|row| row.key.is_empty()));
        let err = driver
            .build_changes(&update(
                &table,
                vec![text("alpha")],
                &[("weight", DbValue::Int(5).to_cell())],
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(err.message.contains("不能编辑"), "{}", err.message);

        // 视图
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
}

#[tokio::test]
async fn objects_are_named_with_their_database() {
    for fixture in engines() {
        let db = &fixture.database;
        let (driver, p) = setup(&fixture).await;
        driver
            .raw_sql(&format!(
                "CREATE TABLE {db}.{p}_same (id int PRIMARY KEY);
                 INSERT INTO {db}.{p}_same VALUES (1)"
            ))
            .await
            .unwrap();
        assert_eq!(
            driver
                .query(&query(&format!("{db}.{p}_same")))
                .await
                .unwrap()
                .total,
            1
        );
        // 不带库名：MySQL 的表名只在一个库里唯一，没法推断是哪个库
        let err = driver
            .query(&query(&format!("{p}_same")))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(err.message.contains("库名"), "{}", err.message);
        for missing in [format!("{db}.no_such_table_{p}"), "nope.nope".to_string()] {
            let err = driver.query(&query(&missing)).await.unwrap_err();
            assert_eq!(err.code, ErrorCode::NotFound, "{missing}: {}", err.message);
            let err = driver.table_structure(&missing).await.unwrap_err();
            assert_eq!(err.code, ErrorCode::NotFound, "{missing}: {}", err.message);
        }
    }
}

#[tokio::test]
async fn read_only_is_enforced_by_the_driver_and_by_the_server() {
    for fixture in engines() {
        let db = &fixture.database;
        let (writer, p) = setup(&fixture).await;
        let table = format!("{db}.{p}_ro");
        writer
            .raw_sql(&format!(
                "CREATE TABLE {table} (id int PRIMARY KEY, name varchar(20));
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

        // 第三道闸：绕过驱动直接在连接上执行写语句，服务器拒绝
        for sql in [
            format!("UPDATE {table} SET name = '绕过' WHERE id = 1"),
            format!("INSERT INTO {table} VALUES (2, 'x')"),
            format!("DELETE FROM {table} WHERE id = 1"),
        ] {
            let err = reader.raw_sql(&sql).await.unwrap_err();
            assert_eq!(err.code, ErrorCode::ReadOnly, "{sql}: {}", err.message);
        }
        assert_eq!(
            reader.query(&query(&table)).await.unwrap().total,
            1,
            "只读连接能读"
        );
        assert_eq!(
            server_text(&writer, &table, "name", 1).await,
            Some("原值".to_string())
        );

        // 另一种方言的语句不执行
        let mut foreign = writer.build_changes(&changes).await.unwrap();
        foreign[0].dialect = crate::drivers::Dialect::Postgres;
        let err = writer.apply(&foreign).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(
            err.message.contains("不是为这个方言生成"),
            "{}",
            err.message
        );
    }
}

#[tokio::test]
async fn read_only_sessions_refuse_unsafe_updates_and_lock_timeouts_follow_the_limits() {
    for fixture in engines() {
        // 只读会话多一道保险：不按索引定位、也不带 LIMIT 的 UPDATE / DELETE 服务器直接拒绝
        let reader = connect(&fixture, SslMode::Disabled, true).await;
        assert_eq!(
            reader
                .scalar("SELECT @@sql_safe_updates")
                .await
                .unwrap()
                .as_deref(),
            Some("1"),
            "只读会话必须打开 sql_safe_updates"
        );
        assert_eq!(
            reader
                .scalar("SELECT @@transaction_read_only")
                .await
                .unwrap()
                .as_deref(),
            Some("1")
        );

        // 锁超时跟随连接参数：行锁（innodb_lock_wait_timeout）与元数据锁（lock_wait_timeout）都按它设置
        let limits = SessionLimits {
            lock_timeout: Duration::from_millis(2500),
            ..SessionLimits::default()
        };
        let tuned = MysqlDriver::connect_with_limits(
            &fixture.target(SslMode::Disabled),
            &fixture.secrets(),
            false,
            limits,
        )
        .await
        .unwrap();
        for variable in ["innodb_lock_wait_timeout", "lock_wait_timeout"] {
            assert_eq!(
                tuned
                    .scalar(&format!("SELECT @@{variable}"))
                    .await
                    .unwrap()
                    .as_deref(),
                Some("3"),
                "@@{variable} 应当是 3 秒"
            );
        }
        // 读写会话不打开 sql_safe_updates：闸门生成的语句都按主键定位，用不着它，
        // 打开了反而会让编辑器里按非索引列筛选的 UPDATE 被服务器拒绝
        assert_eq!(
            tuned
                .scalar("SELECT @@sql_safe_updates")
                .await
                .unwrap()
                .as_deref(),
            Some("0")
        );
        assert_eq!(
            tuned
                .scalar("SELECT @@transaction_read_only")
                .await
                .unwrap()
                .as_deref(),
            Some("0")
        );
    }
}

#[tokio::test]
async fn ssl_modes_encrypt_verify_and_refuse_as_documented() {
    for fixture in engines() {
        // `SHOW SESSION STATUS` 的第一列是变量名，第二列才是值
        async fn cipher(driver: &MysqlDriver) -> String {
            driver
                .value_at("SHOW SESSION STATUS LIKE 'Ssl_cipher'", 1)
                .await
                .unwrap()
                .unwrap_or_default()
        }

        // 禁用：明文
        let plain = connect(&fixture, SslMode::Disabled, false).await;
        assert_eq!(cipher(&plain).await, "", "禁用时应当是明文");
        // 优先：服务器支持 TLS 就加密，不校验证书（夹具的证书是私有 CA 签的）
        let preferred = connect(&fixture, SslMode::Preferred, false).await;
        assert!(!cipher(&preferred).await.is_empty(), "优先时应当加密");
        // 必填：用公共根证书校验，私有 CA 签的证书过不了；错误要指出下一步
        let err = connect_err(&fixture, SslMode::Required, false).await;
        assert_eq!(err.code, ErrorCode::Tls, "{}", err.message);
        assert!(err.message.contains("自定义 CA"), "{}", err.message);
        // 自定义 CA：对得上就通，并且确实是加密的
        let custom = connect(&fixture, SslMode::CustomCa, false).await;
        assert!(!cipher(&custom).await.is_empty());
        assert!(!custom.list_objects().await.unwrap().is_empty());
        // 填错了 CA：连不上
        let mut wrong = fixture.target(SslMode::CustomCa);
        wrong.ssl.ca_file = Some(fixture.wrong_ca_file.to_string_lossy().into_owned());
        let err = MysqlDriver::connect(&wrong, &fixture.secrets(), false)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Tls, "{}", err.message);
        assert!(err.message.contains("自定义 CA"), "{}", err.message);
    }
}

#[tokio::test]
async fn ssh_tunnels_reach_the_database_through_one_or_two_hops() {
    for fixture in engines() {
        // 数据库只以容器名对 SSH 服务器可见：不走隧道时这个名字在宿主机上解析不到，
        // 所以下面能连上，就说明连接真的经过了 SSH
        let mut direct = fixture.tunnel_target(SshAuth::Password, false);
        direct.ssh = None;
        let err = MysqlDriver::connect(&direct, &fixture.secrets(), false)
            .await
            .unwrap_err();
        assert!(
            matches!(err.code, ErrorCode::Connection | ErrorCode::Timeout),
            "{}",
            err.message
        );

        let connect_tunnel = |target: ServerTarget, secrets: Secrets| async move {
            MysqlDriver::connect(&target, &secrets, false).await
        };
        let label = fixture.label;
        async fn works(driver: &MysqlDriver, label: &str) -> String {
            assert!(
                driver.engine_label().starts_with(label),
                "{}",
                driver.engine_label()
            );
            driver.list_objects().await.unwrap();
            driver
                .scalar("SELECT DATABASE()")
                .await
                .unwrap()
                .expect("DATABASE() 不会是 NULL")
        }

        // 密码认证，一跳
        let driver = connect_tunnel(
            fixture.tunnel_target(SshAuth::Password, false),
            fixture.tunnel_secrets(),
        )
        .await
        .unwrap();
        assert_eq!(works(&driver, label).await, "dbharbor");
        drop(driver);

        // 私钥（带口令）认证，一跳
        let driver = connect_tunnel(
            fixture.tunnel_target(fixture.key_auth(), false),
            fixture.tunnel_secrets(),
        )
        .await
        .unwrap();
        assert_eq!(works(&driver, label).await, "dbharbor");
        drop(driver);

        // 经跳板机：跳板机用密码，内层用密码或私钥
        for auth in [SshAuth::Password, fixture.key_auth()] {
            let driver =
                connect_tunnel(fixture.tunnel_target(auth, true), fixture.tunnel_secrets())
                    .await
                    .unwrap();
            assert_eq!(works(&driver, label).await, "dbharbor");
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

        let wrong_passphrase =
            with(|secrets| secrets.ssh_key_passphrase = Some("nope".to_string()));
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
}

#[tokio::test]
async fn reads_reconnect_after_the_server_drops_the_connection() {
    for fixture in engines() {
        let (driver, p) = setup(&fixture).await;
        let table = format!("{}.{}_keep", fixture.database, p);
        driver
            .raw_sql(&format!("CREATE TABLE {table} (id int PRIMARY KEY)"))
            .await
            .unwrap();
        let id = driver
            .scalar("SELECT CONNECTION_ID()")
            .await
            .unwrap()
            .unwrap();

        // 服务器把这条连接踢掉（管理员终止、超时回收、网络抖动都是这个效果）
        let other = connect(&fixture, SslMode::Disabled, false).await;
        other.raw_sql(&format!("KILL {id}")).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;

        // 下一次读取自动换一条连接，调用方看不到中断
        let objects = driver.list_objects().await.unwrap();
        assert!(objects.iter().any(|object| object.name == table));
        assert_ne!(
            driver
                .scalar("SELECT CONNECTION_ID()")
                .await
                .unwrap()
                .unwrap(),
            id,
            "确实换了一条新的物理连接"
        );
    }
}

#[tokio::test]
async fn a_write_interrupted_by_a_lost_connection_is_reported_as_unknown_and_not_retried() {
    for fixture in engines() {
        let db = &fixture.database;
        let (driver, p) = setup(&fixture).await;
        let table = format!("{db}.{p}_fragile");
        driver
            .raw_sql(&format!(
                "CREATE TABLE {table} (id int PRIMARY KEY, name varchar(20));
                 INSERT INTO {table} VALUES (1, '原值')"
            ))
            .await
            .unwrap();
        // 另一个会话占着这一行：接下来的修改会卡在行锁上，这时把连接踢掉
        let blocker = connect(&fixture, SslMode::Disabled, false).await;
        blocker.raw_sql("START TRANSACTION").await.unwrap();
        blocker
            .raw_sql(&format!("SELECT * FROM {table} WHERE id = 1 FOR UPDATE"))
            .await
            .unwrap();
        let id = driver
            .scalar("SELECT CONNECTION_ID()")
            .await
            .unwrap()
            .unwrap();

        let statements = driver
            .build_changes(&update(
                &table,
                vec![DbValue::Int(1).to_cell()],
                &[("name", text("新值"))],
            ))
            .await
            .unwrap();
        let (result, ()) = tokio::join!(driver.apply(&statements), async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            blocker.raw_sql(&format!("KILL {id}")).await.unwrap();
        });
        let err = result.unwrap_err();
        assert_eq!(err.code, ErrorCode::Connection, "{err}");
        assert!(err.message.contains("写入过程中"), "{}", err.message);
        assert_eq!(
            err.details
                .as_ref()
                .and_then(|details| details.get("outcome"))
                .and_then(|v| v.as_str()),
            Some("unknown")
        );

        // 被踢掉的那个事务里什么也没提交，也没有被自动重来（行锁一直占着，重来只会再卡住）
        assert_eq!(
            server_text(&driver, &table, "name", 1).await,
            Some("原值".to_string())
        );
        blocker.raw_sql("COMMIT").await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            server_text(&driver, &table, "name", 1).await,
            Some("原值".to_string()),
            "没有自动重试"
        );
        // 连接丢弃之后，读操作照常（自动重建）
        assert!(driver.list_objects().await.is_ok());

        // 写入等不到结果（被行锁挡住、超过等待上限）：同样报超时，不自动重来。是客户端放弃等待的，
        // 服务器可能还在执行，结果未知；是服务器取消了语句的，驱动随即回滚，结果已知（没写入）
        let driver = MysqlDriver::connect_for_test(
            &fixture.target(SslMode::Disabled),
            &fixture.secrets(),
            false,
            Duration::from_millis(200),
        )
        .await
        .unwrap();
        blocker.raw_sql("START TRANSACTION").await.unwrap();
        blocker
            .raw_sql(&format!("SELECT * FROM {table} WHERE id = 1 FOR UPDATE"))
            .await
            .unwrap();
        let statements = driver
            .build_changes(&update(
                &table,
                vec![DbValue::Int(1).to_cell()],
                &[("name", text("再改"))],
            ))
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let err = driver.apply(&statements).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Timeout, "{err}");
        assert!(started.elapsed() < Duration::from_secs(3));
        let outcome = err
            .details
            .as_ref()
            .and_then(|details| details.get("outcome"))
            .and_then(|v| v.as_str());
        if err.message.contains("超过了等待上限") {
            assert!(err.message.contains("写入过程中"), "{}", err.message);
            assert_eq!(outcome, Some("unknown"));
        } else {
            assert!(
                err.message.contains("语句执行时间超过上限"),
                "{}",
                err.message
            );
            assert_eq!(outcome, None, "服务器取消的语句结果已知：{err}");
        }
        blocker.raw_sql("COMMIT").await.unwrap();
        assert_eq!(
            server_text(&blocker, &table, "name", 1).await,
            Some("原值".to_string()),
            "没有写入，也没有自动重试"
        );
    }
}

#[tokio::test]
async fn errors_are_translated_and_a_timed_out_statement_leaves_the_connection_usable() {
    for fixture in engines() {
        let db = &fixture.database;
        let driver = MysqlDriver::connect_for_test(
            &fixture.target(SslMode::Disabled),
            &fixture.secrets(),
            false,
            Duration::from_millis(200),
        )
        .await
        .unwrap();
        let p = format!("t_{}_timeout", std::process::id());
        let table = format!("{db}.{p}_t");
        driver
            .raw_sql(&format!(
                "CREATE TABLE {table} (id int PRIMARY KEY, name varchar(20) NOT NULL, email varchar(50) UNIQUE, hits int);
                 CREATE TABLE {db}.{p}_parent (id int PRIMARY KEY);
                 CREATE TABLE {db}.{p}_child (
                     id int PRIMARY KEY,
                     parent_id int,
                     CONSTRAINT {p}_fk FOREIGN KEY (parent_id) REFERENCES {db}.{p}_parent (id));
                 INSERT INTO {table} VALUES (1, 'a', 'a@x', 1), (2, 'b', 'b@x', 2)"
            ))
            .await
            .unwrap();

        // 服务器这一层的语句超时（设的是 200 毫秒）：MariaDB 到点就取消语句并报错；MySQL 的
        // max_execution_time 到点也会打断 SELECT SLEEP()，但不报错、只是提前返回。两边都不会跑满 4 秒
        let started = std::time::Instant::now();
        let outcome = driver.raw_sql("SELECT SLEEP(4)").await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}，结果 {outcome:?}",
            started.elapsed()
        );
        if fixture.label == "MariaDB" {
            let err = outcome.unwrap_err();
            assert_eq!(err.code, ErrorCode::Timeout, "{}", err.message);
            assert!(
                err.message.contains("语句执行时间超过上限"),
                "{}",
                err.message
            );
        } else {
            outcome.unwrap();
        }
        assert_eq!(
            driver.query(&query(&table)).await.unwrap().total,
            2,
            "之后的读取照常"
        );

        // 客户端这一层的等待上限：语句卡在别的会话的行锁上，服务器没有取消它时，驱动在
        // "语句超时 + 2 秒余量"处放弃等待并丢弃这条连接，报超时（MariaDB 会先按 max_statement_time 取消）
        let blocker = connect(&fixture, SslMode::Disabled, false).await;
        blocker.raw_sql("START TRANSACTION").await.unwrap();
        blocker
            .raw_sql(&format!("SELECT * FROM {table} WHERE id = 1 FOR UPDATE"))
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let err = driver
            .raw_sql(&format!("SELECT * FROM {table} WHERE id = 1 FOR UPDATE"))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Timeout, "{}", err.message);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        let by_server = err.message.contains("语句执行时间超过上限");
        let by_client = err.message.contains("超过了等待上限");
        assert_ne!(
            by_server, by_client,
            "必须由服务器或客户端中的一方报超时：{}",
            err.message
        );
        blocker.raw_sql("COMMIT").await.unwrap();
        assert_eq!(
            driver.query(&query(&table)).await.unwrap().total,
            2,
            "超时之后的读取照常（连接丢弃后会重建）"
        );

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
        // 文本写进整数列：服务器拒绝
        let err = apply_err(update(&table, key.clone(), &[("hits", text("不是数字"))])).await;
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(err.message.contains("类型"), "{}", err.message);
        let err = apply_err(insert(
            &format!("{db}.{p}_child"),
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
        let err = MysqlDriver::connect(&fixture.target(SslMode::Disabled), &wrong_password, false)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Connection, "{}", err.message);
        assert!(err.message.contains("登录"), "{}", err.message);

        // 没有这个库
        let mut no_db = fixture.target(SslMode::Disabled);
        no_db.database = "no_such_db".to_string();
        let err = MysqlDriver::connect(&no_db, &fixture.secrets(), false)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Connection);
        assert!(err.message.contains("数据库"), "{}", err.message);

        // 连不上端口
        let mut closed = fixture.target(SslMode::Disabled);
        closed.port = 1;
        let err = MysqlDriver::connect(&closed, &fixture.secrets(), false)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Connection, "{}", err.message);
        assert!(err.message.contains("127.0.0.1:1"), "{}", err.message);
    }
}

#[tokio::test]
async fn reads_a_hundred_thousand_rows_in_one_go() {
    for fixture in engines() {
        let (driver, p) = setup(&fixture).await;
        let db = &fixture.database;
        driver
            .raw_sql(&format!(
                "CREATE TABLE {db}.{p}_big (n INT PRIMARY KEY, label VARCHAR(32)); {}",
                large_insert(&format!("{db}.{p}_big"), "CONCAT('row ', {})")
            ))
            .await
            .unwrap();
        assert_large_read(&driver, fixture.label, &format!("{db}.{p}_big")).await;
    }
}

/// 可写连接上的只读路径（`read_raw`）：写语句一条都不执行，DML 和 DDL 都由**服务器**拒绝。
/// 光有 `START TRANSACTION READ ONLY` 拦不住 DDL——MySQL / MariaDB 的 DDL 会先隐式提交、再在自己的事务里
/// 执行——所以驱动还会临时把会话的默认事务改成只读。这是分级器之外独立的一道：就算一条写语句被误判成读，
/// 走到这里也执行不了。数据另开一条连接核对。
#[tokio::test]
async fn the_read_path_refuses_dml_and_ddl_by_the_server() {
    for fixture in engines() {
        let db = &fixture.database;
        let (driver, p) = setup(&fixture).await;
        let table = format!("{db}.{p}_rp");
        driver
            .raw_sql(&format!(
                "CREATE TABLE {table} (id int PRIMARY KEY, name varchar(20));
                 INSERT INTO {table} VALUES (1, '原值')"
            ))
            .await
            .unwrap();
        let other = connect(&fixture, SslMode::Disabled, false).await;
        for sql in [
            format!("UPDATE {table} SET name = '绕过' WHERE id = 1"),
            format!("INSERT INTO {table} VALUES (2, 'x')"),
            format!("DELETE FROM {table} WHERE id = 1"),
            format!("ALTER TABLE {table} ADD COLUMN extra int"),
            format!("TRUNCATE TABLE {table}"),
            format!("RENAME TABLE {table} TO {table}_renamed"),
            format!("DROP TABLE {table}"),
        ] {
            let err = driver
                .read_raw(&sql, &[], 10, false)
                .await
                .expect_err(&format!("只读路径必须拒绝：{sql}"));
            assert_eq!(
                err.code,
                ErrorCode::ReadOnly,
                "{}：{sql} → {}",
                fixture.label,
                err.message
            );
        }
        // 数据一个字节没变，表也还在（另开一条连接读）
        assert_eq!(
            other
                .scalar(&format!("SELECT name FROM {table} WHERE id = 1"))
                .await
                .unwrap()
                .as_deref(),
            Some("原值")
        );
        assert_eq!(
            other
                .scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .await
                .unwrap()
                .as_deref(),
            Some("1")
        );
        assert_eq!(
            other
                .scalar(&format!(
                    "SELECT COUNT(*) FROM information_schema.columns \
                     WHERE table_schema = '{db}' AND table_name = '{p}_rp'"
                ))
                .await
                .unwrap()
                .as_deref(),
            Some("2"),
            "没有多出列"
        );
        // 读完之后会话的默认事务改回了读写：读照常，写也照常
        let rows = driver
            .read_raw(&format!("SELECT id FROM {table}"), &[], 10, true)
            .await
            .unwrap();
        assert_eq!(rows.rows.len(), 1);
        assert_eq!(
            driver
                .scalar("SELECT @@transaction_read_only")
                .await
                .unwrap()
                .as_deref(),
            Some("0"),
            "会话的默认事务改回了读写"
        );
        driver
            .raw_sql(&format!("INSERT INTO {table} VALUES (3, '正常写入')"))
            .await
            .unwrap();
        assert_eq!(
            other
                .scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .await
                .unwrap()
                .as_deref(),
            Some("2")
        );
    }
}

/// 批量写入的事务要求严格模式：会话原本不是严格的（旧版本或改过 `sql_mode` 的服务器）时，事务里也必须是——
/// 不合列类型的值要报错，不能被服务器悄悄换成零值、截短；事务结束之后会话的 `sql_mode` 原样还回去。
#[tokio::test]
async fn a_strict_transaction_refuses_values_the_server_would_silently_change() {
    use crate::drivers::guard::{Affect, InsertCapture, TxPlan, TxStep, WriteStep};
    use crate::drivers::{Captured, Dialect};
    let hook: crate::drivers::GuardHook = std::sync::Arc::new(|_: &Captured| Ok(()));
    for fixture in engines() {
        let (driver, p) = setup(&fixture).await;
        let other = connect(&fixture, SslMode::Disabled, false).await;
        let table = format!("{p}_strict");
        other
            .raw_sql(&format!(
                "CREATE TABLE {table} (id INT PRIMARY KEY, at TIME, label VARCHAR(4))"
            ))
            .await
            .unwrap();
        let count = || {
            let sql = format!("SELECT COUNT(*) FROM {table}");
            let other = &other;
            async move {
                other
                    .scalar(&sql)
                    .await
                    .unwrap()
                    .as_deref()
                    .map(str::to_string)
            }
        };
        // 这个会话不严格
        driver.raw_sql("SET SESSION sql_mode = ''").await.unwrap();
        assert_eq!(
            driver
                .scalar("SELECT @@session.sql_mode")
                .await
                .unwrap()
                .as_deref(),
            Some("")
        );

        // 对照组：不严格的会话里，同样的值服务器照收不误——换成零值、截短，只给警告。
        // 没有这一组，"被拦下了"说明不了是严格模式起了作用
        driver
            .raw_sql(&format!(
                "INSERT INTO {table} VALUES (1, 'not-a-time', 'too long')"
            ))
            .await
            .unwrap();
        let stored = driver
            .read_raw(
                &format!("SELECT CAST(at AS CHAR), label FROM {table} WHERE id = 1"),
                &[],
                10,
                true,
            )
            .await
            .unwrap();
        assert_eq!(
            stored.rows[0]
                .iter()
                .map(|cell| cell.value.clone())
                .collect::<Vec<_>>(),
            // `too long` 被截成 4 个字符
            vec![Some("00:00:00".to_string()), Some("too ".to_string())],
            "不严格的会话里服务器悄悄改了值"
        );

        let insert = |id: i64, at: &str, label: &str| {
            let mut plan = TxPlan::new("导入", Dialect::Mysql);
            plan.strict();
            plan.push(TxStep::Barrier);
            plan.push(TxStep::Write(WriteStep {
                sql: format!("INSERT INTO {table} (id, at, label) VALUES (?, ?, ?)"),
                params: vec![
                    DbValue::Int(id),
                    DbValue::Text(at.to_string()),
                    DbValue::Text(label.to_string()),
                ],
                expect_affected: Affect::Exactly(1),
                insert: InsertCapture::Given,
            }));
            plan.push(TxStep::Barrier);
            std::sync::Arc::new(plan)
        };

        // 同样的值，在要求严格模式的事务里被服务器拒绝
        let err = driver
            .guarded_write(insert(2, "not-a-time", "正常"), hook.clone())
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation, "{}", err.message);
        assert!(
            err.message.contains("值不符合这一列的类型或范围"),
            "{}",
            err.message
        );
        assert_eq!(
            count().await,
            Some("1".to_string()),
            "整体回滚，什么都没写进去"
        );
        // 事务结束之后会话的 sql_mode 还是从前那一个
        assert_eq!(
            driver
                .scalar("SELECT @@session.sql_mode")
                .await
                .unwrap()
                .as_deref(),
            Some("")
        );

        // 合法的值照常写入；事务里同样临时是严格的
        driver
            .guarded_write(insert(3, "12:30:00", "正常"), hook.clone())
            .await
            .unwrap();
        assert_eq!(count().await, Some("2".to_string()));
        assert_eq!(
            driver
                .scalar("SELECT @@session.sql_mode")
                .await
                .unwrap()
                .as_deref(),
            Some("")
        );

        other.raw_sql(&format!("DROP TABLE {table}")).await.unwrap();
    }
}

/// 内省把每一列在类型、可空、默认值之外还带着什么记了下来（`TableColumn::extras`）：改这一列的类型要把整列的
/// 定义重写一遍，这些写不全的东西会跟着丢，改表的那一步照它决定动不动这一列。
/// 只记确实带着的：`AUTO_INCREMENT`、`ON UPDATE`、`CURRENT_TIMESTAMP` / 表达式的默认值、注释、自己的排序规则。
#[tokio::test]
async fn column_extras_say_what_else_a_column_carries() {
    for fixture in engines() {
        let (driver, prefix) = setup(&fixture).await;
        let table = format!("{}.{}_extras", fixture.database, prefix);
        driver
            .raw_sql(&format!(
                "CREATE TABLE {table} (
                    id INT PRIMARY KEY AUTO_INCREMENT,
                    plain VARCHAR(20) NOT NULL,
                    tagged VARCHAR(20) COMMENT '备注',
                    own VARCHAR(20) COLLATE utf8mb4_bin,
                    touched TIMESTAMP NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
                    stamp TIMESTAMP NULL DEFAULT CURRENT_TIMESTAMP,
                    silent TIMESTAMP NULL ON UPDATE CURRENT_TIMESTAMP,
                    gen VARCHAR(40) AS (CONCAT(plain, '!'))
                )"
            ))
            .await
            .unwrap();
        let structure = driver.table_structure(&table).await.unwrap();
        // （另外带着的东西，默认值原文，是不是生成列）
        let column = |name: &str| {
            let found = structure
                .columns
                .iter()
                .find(|column| column.name == name)
                .unwrap_or_else(|| panic!("没有列 {name}"));
            (
                found
                    .extras
                    .clone()
                    .expect("MySQL / MariaDB 的列都带着 extras"),
                found.default_value.clone(),
                found.generated,
            )
        };
        let nothing = |auto_increment| ColumnExtras {
            auto_increment,
            on_update: false,
            default_generated: false,
            comment: false,
            collation: None,
        };
        assert_eq!(column("id"), (nothing(true), None, false));
        assert_eq!(column("plain"), (nothing(false), None, false));
        assert!(column("tagged").0.comment && !column("tagged").0.is_plain());
        assert_eq!(column("own").0.collation.as_deref(), Some("utf8mb4_bin"));
        assert!(!column("own").0.is_plain());
        // `ON UPDATE`：两家都记
        assert!(column("touched").0.on_update && !column("touched").0.is_plain());
        assert!(column("silent").0.on_update && column("silent").1.is_none());
        // `CURRENT_TIMESTAMP` 的默认值：MySQL 8 把它记成 DEFAULT_GENERATED，MariaDB 不记；默认值本身两家都读得到
        let stamp = column("stamp");
        assert!(!stamp.2, "带默认时间戳的普通列不应被标成生成列");
        assert_eq!(stamp.0.default_generated, fixture.label != "MariaDB");
        assert!(
            stamp.1.as_deref().is_some_and(|default| default
                .to_ascii_lowercase()
                .starts_with("current_timestamp")),
            "{stamp:?}"
        );
        assert!(column("gen").2, "生成列");
        // 发给前端的形状：驼峰，没有的东西不发
        assert_eq!(
            serde_json::to_value(&structure.columns[0].extras).unwrap(),
            serde_json::json!({
                "autoIncrement": true,
                "onUpdate": false,
                "defaultGenerated": false,
                "comment": false
            })
        );
        assert_eq!(
            serde_json::to_value(&structure.columns[3].extras).unwrap(),
            serde_json::json!({
                "autoIncrement": false,
                "onUpdate": false,
                "defaultGenerated": false,
                "comment": false,
                "collation": "utf8mb4_bin"
            })
        );
        driver
            .raw_sql(&format!("DROP TABLE {table}"))
            .await
            .unwrap();
    }
}

/// MySQL 与 MariaDB 的函数、存储过程内省：能列出并取回定义，同名的函数与存储过程互不干扰。
#[tokio::test]
async fn functions_and_procedures_are_listed_with_their_definitions() {
    for fixture in engines() {
        let db = &fixture.database;
        let (driver, p) = setup(&fixture).await;
        let routine = format!("{p}_calc");
        let full = format!("{db}.{routine}");
        driver
            .raw_sql(&format!(
                "CREATE FUNCTION `{db}`.`{routine}`(n INT) RETURNS INT DETERMINISTIC RETURN n * 2"
            ))
            .await
            .unwrap();
        driver
            .raw_sql(&format!(
                "CREATE PROCEDURE `{db}`.`{routine}`(IN n INT) BEGIN SELECT n + 1; END"
            ))
            .await
            .unwrap();

        let objects = driver.list_objects().await.unwrap();
        let func = objects
            .iter()
            .find(|object| object.kind == ObjectKind::Function && object.name == full)
            .expect("函数应当列出");
        assert!(func.table.is_none() && func.signature.is_none());
        let proc = objects
            .iter()
            .find(|object| object.kind == ObjectKind::Procedure && object.name == full)
            .expect("同名的存储过程也应当列出");
        assert!(proc.table.is_none() && proc.signature.is_none());

        let func_ddl = driver.object_ddl(func).await.unwrap();
        assert!(
            func_ddl.contains("FUNCTION") && func_ddl.contains("n * 2"),
            "{func_ddl}"
        );
        let proc_ddl = driver.object_ddl(proc).await.unwrap();
        assert!(
            proc_ddl.contains("PROCEDURE") && proc_ddl.contains("SELECT n + 1"),
            "{proc_ddl}"
        );

        driver
            .raw_sql(&format!("DROP FUNCTION `{db}`.`{routine}`"))
            .await
            .unwrap();
        driver
            .raw_sql(&format!("DROP PROCEDURE `{db}`.`{routine}`"))
            .await
            .unwrap();
    }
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

/// 文本协议与预编译协议都要保住二进制、空串、NULL 和午夜时间。
#[tokio::test]
async fn compat_binary_and_midnight() {
    for fixture in engines() {
        let driver = connect(&fixture, SslMode::Disabled, true).await;
        for args in [vec![], vec![DbValue::Int(1)]] {
            let marker = if args.is_empty() { "1" } else { "?" };
            let sql = format!(
                "SELECT UNHEX('00ff41') AS b, UNHEX('4142') AS ascii_bytes,
                        '' AS empty_text, NULL AS missing,
                        CAST('2025-03-01' AS DATETIME) AS midnight, CAST('2025-03-01' AS DATE) AS day_only,
                        '中文' AS txt, CAST('2025-03-01' AS DATETIME(3)) AS precise WHERE {marker}=1"
            );
            let result = driver.read_raw(&sql, &args, 1, true).await.unwrap();
            let row = &result.rows[0];
            assert_eq!(row[0], DbValue::Bytes(vec![0, 255, 65]).to_cell());
            assert_eq!(row[1], DbValue::Bytes(vec![65, 66]).to_cell());
            assert_eq!(row[2], text(""));
            assert_eq!(row[3], DbValue::Null.to_cell());
            assert_eq!(row[4].value.as_deref(), Some("2025-03-01 00:00:00"));
            assert_eq!(row[5].value.as_deref(), Some("2025-03-01"));
            assert_eq!(row[6], text("中文"));
            assert_eq!(row[7].value.as_deref(), Some("2025-03-01 00:00:00.000"));
        }
    }
}

#[tokio::test]
async fn compat_binary_stream_csv() {
    use crate::drivers::csv::{CsvSink, Packet};
    for fixture in engines() {
        let driver = connect(&fixture, SslMode::Disabled, true).await;
        let (send, mut recv) = tokio::sync::mpsc::channel(4);
        driver
            .stream_csv(
                "SELECT UNHEX('00ff41') AS b, UNHEX('4142') AS a, '' AS e, NULL AS n, '甲,乙' AS t"
                    .into(),
                CsvSink::new(send, 100),
            )
            .await
            .unwrap();
        assert!(matches!(recv.recv().await, Some(Packet::Header(_, 5))));
        let Some(Packet::Data(data, 1)) = recv.recv().await else {
            panic!("缺少一行 CSV")
        };
        assert_eq!(
            String::from_utf8(data).unwrap(),
            "00ff41,4142,\"\",,\"甲,乙\"\n"
        );
    }
}
