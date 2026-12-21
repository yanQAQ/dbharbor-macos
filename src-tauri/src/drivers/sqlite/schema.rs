//! SQLite 的结构内省：对象列表、列 / 索引 / 外键、建表语句。
//!
//! 表名一律用绑定参数传给 pragma 表值函数，不拼进 SQL 文本。

use rusqlite::{params, Connection};

use crate::{
    drivers::{
        quote_ident, DbObject, DiagramColumn, DiagramTables, DriverResult, ForeignKey, ObjectKind,
        SchemaEntry, TableColumn, TableIndex, TableStructure,
    },
    error::{AppError, ErrorCode},
};

use super::sqlite_error;

/// `sqlite_` 开头的是 SQLite 自己的内部对象（`sqlite_sequence`、自动索引等），不展示给用户。
/// `_` 在 LIKE 里是通配符，所以用 ESCAPE 明确转义。
const NOT_INTERNAL: &str = "name NOT LIKE 'sqlite~_%' ESCAPE '~'";

fn not_found(table: &str) -> AppError {
    AppError::new(
        ErrorCode::NotFound,
        format!("数据库里没有叫「{table}」的表或视图"),
    )
}

fn kind_of(table_list_type: &str) -> ObjectKind {
    // `table` 与 `virtual`（虚拟表）都当作表
    match table_list_type {
        "view" => ObjectKind::View,
        _ => ObjectKind::Table,
    }
}

pub(crate) fn diagram_tables(conn: &Connection, names: &[String]) -> DriverResult<DiagramTables> {
    let mut tables = DiagramTables::new();
    let selected =
        serde_json::to_string(names).map_err(|err| AppError::internal(err.to_string()))?;
    let mut read = || -> rusqlite::Result<()> {
        let mut columns = conn.prepare(
            r#"SELECT t.name, p.name, p.type, p."notnull", p.pk
               FROM json_each(?1) j JOIN pragma_table_list t ON t.name = j.value
               CROSS JOIN pragma_table_xinfo(t.name, 'main') p
               WHERE t.schema = 'main' AND t.type IN ('table','virtual') AND p.hidden <> 1
               ORDER BY t.name, p.cid"#,
        )?;
        let mut rows = columns.query([&selected])?;
        while let Some(row) = rows.next()? {
            let primary_key = row.get::<_, i64>(4)? > 0;
            tables
                .entry(row.get(0)?)
                .or_default()
                .columns
                .push(DiagramColumn {
                    name: row.get(1)?,
                    declared_type: row.get::<_, String>(2)?.trim().to_string(),
                    nullable: !primary_key && !row.get::<_, bool>(3)?,
                    primary_key,
                });
        }
        let mut keys = conn.prepare(
            r#"SELECT j.value, f."from", f."table", f."to"
               FROM json_each(?1) j CROSS JOIN pragma_foreign_key_list(j.value, 'main') f
               ORDER BY j.value, f.id DESC, f.seq"#,
        )?;
        let mut rows = keys.query([&selected])?;
        while let Some(row) = rows.next()? {
            if let Some(table) = tables.get_mut(&row.get::<_, String>(0)?) {
                table.foreign_keys.push(ForeignKey {
                    column: row.get(1)?,
                    references_table: row.get(2)?,
                    references_column: row.get(3)?,
                });
            }
        }
        Ok(())
    };
    read().map_err(sqlite_error("读取 ER 图结构失败"))?;
    Ok(tables)
}

pub(crate) fn list_objects(conn: &Connection) -> DriverResult<Vec<DbObject>> {
    let mut objects = Vec::new();

    // 虚拟表自己的内部影子表（如全文索引的 `_data`、`_idx`）直接写会损坏索引，不列出
    let mut stmt = conn
        .prepare(&format!(
            "SELECT name, type FROM pragma_table_list \
             WHERE schema = 'main' AND type <> 'shadow' AND {NOT_INTERNAL} \
             ORDER BY name COLLATE NOCASE"
        ))
        .map_err(sqlite_error("读取对象列表失败"))?;
    let tables = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, kind_of(&row.get::<_, String>(1)?)))
        })
        .map_err(sqlite_error("读取对象列表失败"))?;
    for table in tables {
        let (name, kind) = table.map_err(sqlite_error("读取对象列表失败"))?;
        objects.push(DbObject {
            kind,
            name,
            table: None,
            signature: None,
        });
    }

    let mut stmt = conn
        .prepare(&format!(
            "SELECT type, name, tbl_name FROM sqlite_master \
             WHERE type IN ('index', 'trigger') AND {NOT_INTERNAL} \
             ORDER BY name COLLATE NOCASE"
        ))
        .map_err(sqlite_error("读取对象列表失败"))?;
    let children = stmt
        .query_map([], |row| {
            let kind = match row.get::<_, String>(0)?.as_str() {
                "trigger" => ObjectKind::Trigger,
                _ => ObjectKind::Index,
            };
            Ok(DbObject {
                kind,
                name: row.get::<_, String>(1)?,
                table: Some(row.get::<_, String>(2)?),
                signature: None,
            })
        })
        .map_err(sqlite_error("读取对象列表失败"))?;
    for child in children {
        objects.push(child.map_err(sqlite_error("读取对象列表失败"))?);
    }

    Ok(objects)
}

/// 全部表与视图的可见列名，补全用。与 `list_objects` 列出的是同一批表和视图。
pub(crate) fn completion_schema(conn: &Connection) -> DriverResult<Vec<SchemaEntry>> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT t.name, t.type, p.name \
             FROM pragma_table_list t JOIN pragma_table_xinfo(t.name) p \
             WHERE t.schema = 'main' AND t.type IN ('table', 'view', 'virtual') \
               AND t.{NOT_INTERNAL} \
               AND p.\"hidden\" <> 1 \
             ORDER BY t.name COLLATE NOCASE, p.cid"
        ))
        .map_err(sqlite_error("读取列信息失败"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(sqlite_error("读取列信息失败"))?;
    let mut entries: Vec<SchemaEntry> = Vec::new();
    for row in rows {
        let (table, kind, column) = row.map_err(sqlite_error("读取列信息失败"))?;
        match entries.last_mut() {
            // 结果按表排好了：同一张表的列连在一起
            Some(entry) if entry.name == table => entry.columns.push(column),
            _ => entries.push(SchemaEntry {
                kind: kind_of(&kind),
                name: table,
                columns: vec![column],
            }),
        }
    }
    Ok(entries)
}

struct RawColumn {
    name: String,
    declared_type: String,
    not_null: bool,
    default_value: Option<String>,
    pk_position: i64,
    hidden: i64,
}

fn load_columns(conn: &Connection, table: &str) -> DriverResult<Vec<RawColumn>> {
    let mut stmt = conn
        .prepare(
            "SELECT name, type, \"notnull\", dflt_value, pk, hidden \
             FROM pragma_table_xinfo(?1) ORDER BY cid",
        )
        .map_err(sqlite_error("读取列信息失败"))?;
    let columns = stmt
        .query_map([table], |row| {
            Ok(RawColumn {
                name: row.get::<_, String>(0)?,
                declared_type: row.get::<_, String>(1)?.trim().to_string(),
                not_null: row.get::<_, i64>(2)? != 0,
                default_value: row.get::<_, Option<String>>(3)?,
                pk_position: row.get::<_, i64>(4)?,
                hidden: row.get::<_, i64>(5)?,
            })
        })
        .map_err(sqlite_error("读取列信息失败"))?;

    let mut out = Vec::new();
    for column in columns {
        let column = column.map_err(sqlite_error("读取列信息失败"))?;
        // hidden = 1 是虚拟表的内部列（如全文索引的 rank），不能当作普通列；
        // hidden = 2 / 3 是生成列，可以看但不能写
        if column.hidden == 1 {
            continue;
        }
        out.push(column);
    }
    Ok(out)
}

fn load_indexes(conn: &Connection, table: &str) -> DriverResult<Vec<TableIndex>> {
    let mut stmt = conn
        .prepare("SELECT name, \"unique\", origin FROM pragma_index_list(?1) ORDER BY seq")
        .map_err(sqlite_error("读取索引信息失败"))?;
    let indexes = stmt
        .query_map([table], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)? != 0,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(sqlite_error("读取索引信息失败"))?;
    let mut out = Vec::new();
    for index in indexes {
        let (name, unique, origin) = index.map_err(sqlite_error("读取索引信息失败"))?;
        let columns = index_columns(conn, &name)?;
        out.push(TableIndex {
            name,
            unique,
            origin,
            columns,
        });
    }
    Ok(out)
}

fn index_columns(conn: &Connection, index: &str) -> DriverResult<Vec<Option<String>>> {
    let mut stmt = conn
        .prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno")
        .map_err(sqlite_error("读取索引列失败"))?;
    let columns = stmt
        .query_map([index], |row| row.get::<_, Option<String>>(0))
        .map_err(sqlite_error("读取索引列失败"))?;
    columns
        .collect::<Result<Vec<_>, _>>()
        .map_err(sqlite_error("读取索引列失败"))
}

fn load_foreign_keys(conn: &Connection, table: &str) -> DriverResult<Vec<ForeignKey>> {
    let mut stmt = conn
        .prepare(
            // SQLite 给外键编号时是倒着的（最后定义的 id 最小），按 id 倒序才是定义顺序
    "SELECT \"from\", \"table\", \"to\" FROM pragma_foreign_key_list(?1) ORDER BY id DESC, seq",
        )
        .map_err(sqlite_error("读取外键失败"))?;
    let keys = stmt
        .query_map([table], |row| {
            Ok(ForeignKey {
                column: row.get::<_, String>(0)?,
                references_table: row.get::<_, String>(1)?,
                references_column: row.get::<_, Option<String>>(2)?,
            })
        })
        .map_err(sqlite_error("读取外键失败"))?;
    keys.collect::<Result<Vec<_>, _>>()
        .map_err(sqlite_error("读取外键失败"))
}

/// 隐式 `rowid` 在这张表上是否可用（虚拟表不一定有）。
fn has_rowid(conn: &Connection, table: &str) -> bool {
    conn.prepare(&format!("SELECT rowid FROM {} LIMIT 0", quote_ident(table)))
        .is_ok()
}

/// 决定用什么定位一行：有主键用主键；否则用隐式 `rowid`。
///
/// 用不了就返回 `None`，这张表随之不可编辑——宁可不给改，也不能改错行。
fn key_columns(
    conn: &Connection,
    table: &str,
    kind: ObjectKind,
    without_rowid: bool,
    columns: &[TableColumn],
) -> Option<Vec<String>> {
    if kind != ObjectKind::Table {
        return None;
    }

    let mut pk: Vec<(i64, &str)> = columns
        .iter()
        .filter(|column| column.primary_key)
        .map(|column| (column.primary_key_position, column.name.as_str()))
        .collect();
    if !pk.is_empty() {
        pk.sort();
        return Some(pk.into_iter().map(|(_, name)| name.to_string()).collect());
    }

    if without_rowid {
        return None;
    }

    // 如果表里有列恰好叫 rowid / _rowid_ / oid，这些名字指向的是那一列而不是隐式 rowid，
    // 它不保证唯一，所以不能拿来定位
    let shadowed = columns.iter().any(|column| {
        matches!(
            column.name.to_ascii_lowercase().as_str(),
            "rowid" | "_rowid_" | "oid"
        )
    });
    if shadowed || !has_rowid(conn, table) {
        return None;
    }
    Some(vec!["rowid".to_string()])
}

/// 建表语句里是否出现 `AUTOINCREMENT`。只用于"结构"页的标注。
fn has_autoincrement(conn: &Connection, table: &str) -> DriverResult<bool> {
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = ?1 AND type = 'table'",
            [table],
            |row| row.get(0),
        )
        .map_err(sqlite_error("读取建表语句失败"))?;
    Ok(sql.is_some_and(|sql| sql.to_ascii_uppercase().contains("AUTOINCREMENT")))
}

pub(crate) fn load_structure(conn: &Connection, table: &str) -> DriverResult<TableStructure> {
    // 影子表和 sqlite_ 内部表不在对象树里，但仍能按名字直接访问，所以在入口处一并拦住
    let row = conn.query_row(
        "SELECT type, wr, type <> 'shadow' AND name NOT LIKE 'sqlite~_%' ESCAPE '~' \
         FROM pragma_table_list WHERE schema = 'main' AND name = ?1",
        [table],
        |row| {
            Ok((
                kind_of(&row.get::<_, String>(0)?),
                row.get::<_, i64>(1)? == 1,
                row.get::<_, bool>(2)?,
            ))
        },
    );
    let (kind, without_rowid) = match row {
        Ok((kind, without_rowid, true)) => (kind, without_rowid),
        Ok(_) | Err(rusqlite::Error::QueryReturnedNoRows) => return Err(not_found(table)),
        Err(err) => return Err(sqlite_error("读取表结构失败")(err)),
    };

    let columns: Vec<TableColumn> = load_columns(conn, table)?
        .into_iter()
        .map(|raw| TableColumn {
            primary_key: raw.pk_position > 0,
            nullable: !raw.not_null && raw.pk_position == 0,
            name: raw.name,
            declared_type: raw.declared_type,
            primary_key_position: raw.pk_position,
            default_value: raw.default_value,
            generated: raw.hidden != 0,
            extras: None,
        })
        .collect();

    let key_columns = key_columns(conn, table, kind, without_rowid, &columns);
    let indexes = if kind == ObjectKind::Table {
        load_indexes(conn, table)?
    } else {
        Vec::new()
    };
    let foreign_keys = if kind == ObjectKind::Table {
        load_foreign_keys(conn, table)?
    } else {
        Vec::new()
    };
    let autoincrement = if kind == ObjectKind::Table {
        has_autoincrement(conn, table)?
    } else {
        false
    };

    let editable = key_columns.is_some();
    Ok(TableStructure {
        kind,
        columns,
        indexes,
        foreign_keys,
        key_columns,
        editable,
        autoincrement,
    })
}

pub(crate) fn object_ddl(conn: &Connection, object: &DbObject) -> DriverResult<String> {
    let kind = match object.kind {
        ObjectKind::Table => "table",
        ObjectKind::View => "view",
        ObjectKind::Index => "index",
        ObjectKind::Trigger => "trigger",
        ObjectKind::Function | ObjectKind::Procedure => {
            return Err(AppError::new(
                ErrorCode::NotFound,
                "SQLite 不支持存储函数或存储过程",
            ))
        }
    };
    let sql = conn.query_row(
        // 不对外展示的对象（sqlite_ 内部对象、全文索引等的影子表）按名字也拿不到建表语句
        "SELECT sql FROM sqlite_master \
         WHERE type = ?1 AND name = ?2 AND name NOT LIKE 'sqlite~_%' ESCAPE '~' \
           AND NOT EXISTS (\
             SELECT 1 FROM pragma_table_list \
             WHERE schema = 'main' AND name = ?2 AND type = 'shadow')",
        params![kind, object.name],
        |row| row.get::<_, Option<String>>(0),
    );
    match sql {
        Ok(Some(sql)) if !sql.trim().is_empty() => Ok(format!("{};", sql.trim_end())),
        // 自动创建的索引没有 sql；内部对象不展示，所以这里一律当作找不到
        Ok(_) | Err(rusqlite::Error::QueryReturnedNoRows) => Err(AppError::new(
            ErrorCode::NotFound,
            format!("找不到对象「{}」的建表语句", object.name),
        )),
        Err(err) => Err(sqlite_error("读取建表语句失败")(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::sqlite::test_support;
    use crate::drivers::sqlite::{OpenMode, SqliteDriver};
    use crate::drivers::DbDriver;

    fn column_names(info: &TableStructure) -> Vec<&str> {
        info.columns
            .iter()
            .map(|column| column.name.as_str())
            .collect()
    }

    #[tokio::test]
    async fn lists_tables_views_indexes_and_triggers_but_not_internals() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let objects = driver.list_objects().await.unwrap();
        let listed: Vec<(&str, ObjectKind, Option<&str>)> = objects
            .iter()
            .map(|object| (object.name.as_str(), object.kind, object.table.as_deref()))
            .collect();

        // 表与虚拟表
        for table in [
            "computed",
            "kinds",
            "kv",
            "members",
            "notes",
            "numbers",
            "tags",
            "teams",
            "ties",
            "users",
            "odd \"table\"",
        ] {
            assert!(
                listed.contains(&(table, ObjectKind::Table, None)),
                "缺少表 {table}：{listed:?}"
            );
        }
        assert_eq!(
            listed.iter().filter(|o| o.1 == ObjectKind::Table).count(),
            11
        );
        assert!(listed.contains(&("active_users", ObjectKind::View, None)));

        // 命名的索引和触发器挂在所属的表下面
        assert!(listed.contains(&("users_score", ObjectKind::Index, Some("users"))));
        assert!(listed.contains(&("users_email_idx", ObjectKind::Index, Some("users"))));
        assert!(listed.contains(&("users_log", ObjectKind::Trigger, Some("users"))));

        // SQLite 自己的表、自动索引、全文索引的影子表都不展示
        for hidden in [
            "sqlite_sequence",
            "sqlite_autoindex_users_1",
            "notes_data",
            "notes_idx",
            "notes_config",
        ] {
            assert!(!listed.iter().any(|o| o.0 == hidden), "不应出现 {hidden}");
        }
    }

    #[tokio::test]
    async fn completion_schema_lists_the_same_relations_as_the_object_tree_with_their_columns() {
        let (_dir, _path, driver) = test_support::fixture().await;
        let objects = driver.list_objects().await.unwrap();
        let schema = driver.completion_schema().await.unwrap();
        // 与对象树是同一批表和视图（不多不少、次序相同），索引和触发器不在其中
        let relations: Vec<&str> = objects
            .iter()
            .filter(|object| matches!(object.kind, ObjectKind::Table | ObjectKind::View))
            .map(|object| object.name.as_str())
            .collect();
        let listed: Vec<&str> = schema.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(listed, relations);
        assert_eq!(listed.len(), 12, "{listed:?}");

        let entry = |name: &str| schema.iter().find(|entry| entry.name == name);
        let users = entry("users").unwrap();
        assert_eq!(users.kind, ObjectKind::Table);
        assert_eq!(
            users.columns,
            ["id", "name", "email", "score", "profile", "avatar", "note"]
        );
        assert_eq!(entry("active_users").unwrap().kind, ObjectKind::View);
        assert_eq!(entry("active_users").unwrap().columns, ["id", "name"]);
        // 生成列补得出来；带引号和空格的列名原样保留
        assert_eq!(entry("computed").unwrap().columns, ["n", "doubled"]);
        assert_eq!(
            entry("odd \"table\"").unwrap().columns,
            ["with space", "select"]
        );
        // 全文索引虚拟表的内部列（rank 等）不算
        let notes = entry("notes").unwrap();
        assert!(notes.columns.contains(&"body".to_string()), "{notes:?}");
        assert!(
            !notes.columns.iter().any(|column| column == "rank"),
            "{notes:?}"
        );
        // SQLite 没有库 / 模式这一层：表名都是不带前缀的
        assert_eq!(driver.default_schema().await.unwrap(), None);
    }

    #[tokio::test]
    async fn reads_a_hundred_thousand_rows_in_one_go() {
        use crate::drivers::fixture::assert_large_read;
        let (_dir, _path, driver) = test_support::fixture().await;
        test_support::raw_sql(
            &driver,
            &format!(
                "CREATE TABLE big (n INTEGER PRIMARY KEY, label TEXT); {}",
                crate::drivers::fixture::large_insert("big", "'row ' || ({})")
            ),
        );
        assert_large_read(&driver, "SQLite", "big").await;
    }

    #[tokio::test]
    async fn column_details_come_from_the_table_definition() {
        let (_dir, _path, driver) = test_support::fixture().await;

        let members = driver.table_structure("members").await.unwrap();
        assert_eq!(
            column_names(&members),
            ["team_id", "user_id", "role", "joined_at"]
        );
        assert!(!members.columns[0].nullable && members.columns[0].primary_key);
        assert_eq!(members.columns[0].primary_key_position, 1);
        assert_eq!(members.columns[1].primary_key_position, 2);
        assert_eq!(
            members.columns[2].default_value.as_deref(),
            Some("'member'")
        );
        assert_eq!(
            members.columns[3].default_value.as_deref(),
            Some("CURRENT_TIMESTAMP")
        );
        assert_eq!(
            members.key_columns.as_deref(),
            Some(&["team_id".to_string(), "user_id".to_string()][..])
        );
        assert!(members.editable && !members.autoincrement);

        let users = driver.table_structure("users").await.unwrap();
        assert_eq!(users.columns[0].declared_type, "INTEGER");
        assert_eq!(users.columns[4].declared_type, "JSON");
        assert!(users.columns[2].nullable, "email 可以是 NULL");
        assert!(!users.columns[1].nullable, "name 是 NOT NULL");
        assert!(users.autoincrement);
        assert_eq!(users.key_columns.as_deref(), Some(&["id".to_string()][..]));

        // 生成列能看，但标记成不可写
        let computed = driver.table_structure("computed").await.unwrap();
        assert_eq!(column_names(&computed), ["n", "doubled"]);
        assert!(computed.columns[1].generated && !computed.columns[0].generated);
    }

    #[tokio::test]
    async fn indexes_foreign_keys_and_row_keys_follow_the_schema() {
        let (_dir, _path, driver) = test_support::fixture().await;

        let indexes = |info: &TableStructure| -> Vec<(String, bool, String, Vec<Option<String>>)> {
            info.indexes
                .iter()
                .map(|index| {
                    (
                        index.name.clone(),
                        index.unique,
                        index.origin.clone(),
                        index.columns.clone(),
                    )
                })
                .collect()
        };

        let users = driver.table_structure("users").await.unwrap();
        let user_indexes = indexes(&users);
        let find = |name: &str| {
            user_indexes
                .iter()
                .find(|index| index.0 == name)
                .cloned()
                .unwrap_or_else(|| panic!("缺少索引 {name}"))
        };
        assert_eq!(
            find("users_score"),
            (
                "users_score".into(),
                false,
                "c".into(),
                vec![Some("score".into())]
            )
        );
        assert_eq!(
            find("users_email_idx"),
            (
                "users_email_idx".into(),
                true,
                "c".into(),
                vec![Some("email".into())]
            )
        );
        assert_eq!(
            find("sqlite_autoindex_users_1"),
            (
                "sqlite_autoindex_users_1".into(),
                true,
                "u".into(),
                vec![Some("email".into())]
            )
        );
        assert_eq!(
            users.foreign_keys,
            Vec::<ForeignKey>::new(),
            "users 不引用别的表"
        );

        let members = driver.table_structure("members").await.unwrap();
        // 命名约束不会给自动索引命名，SQLite 仍然叫它 sqlite_autoindex_<表名>_<序号>
        assert_eq!(
            indexes(&members),
            vec![(
                "sqlite_autoindex_members_1".into(),
                true,
                "pk".into(),
                vec![Some("team_id".into()), Some("user_id".into())]
            )]
        );
        let fk = |column: &str, table: &str| ForeignKey {
            column: column.into(),
            references_table: table.into(),
            references_column: Some("id".into()),
        };
        assert_eq!(
            members.foreign_keys,
            vec![fk("team_id", "teams"), fk("user_id", "users")]
        );

        // 没有主键的表用 rowid 定位；WITHOUT ROWID 表只有主键
        assert_eq!(
            driver
                .table_structure("tags")
                .await
                .unwrap()
                .key_columns
                .as_deref(),
            Some(&["rowid".to_string()][..])
        );
        let kv = driver.table_structure("kv").await.unwrap();
        assert_eq!(column_names(&kv), ["k", "v"]);
        assert_eq!(
            kv.key_columns.as_deref(),
            Some(&["k".to_string(), "v".to_string()][..])
        );
        // WITHOUT ROWID 表的主键在 index_list 里同样会出现，来源是 pk
        assert_eq!(
            indexes(&kv),
            vec![(
                "sqlite_autoindex_kv_1".into(),
                true,
                "pk".into(),
                vec![Some("k".into()), Some("v".into())]
            )]
        );
    }

    #[tokio::test]
    async fn views_and_read_only_connections_are_not_editable() {
        let (_dir, path, writer) = test_support::fixture().await;
        let view = writer.table_structure("active_users").await.unwrap();
        assert_eq!(view.kind, ObjectKind::View);
        assert!(view.key_columns.is_none() && !view.editable && !view.autoincrement);
        assert!(view.indexes.is_empty() && view.foreign_keys.is_empty());
        drop(writer);

        let ro = SqliteDriver::open(path, OpenMode::ReadOnly).await.unwrap();
        let users = ro.table_structure("users").await.unwrap();
        // 定位列还在（界面要靠它），只是这条连接上不允许编辑
        assert_eq!(users.key_columns.as_deref(), Some(&["id".to_string()][..]));
        assert!(!users.editable);
    }

    #[tokio::test]
    async fn ddl_is_returned_verbatim_with_a_semicolon() {
        let (_dir, _path, driver) = test_support::fixture().await;
        async fn ddl(driver: &SqliteDriver, kind: ObjectKind, name: &str) -> String {
            driver
                .object_ddl(&DbObject {
                    kind,
                    name: name.to_string(),
                    table: None,
                    signature: None,
                })
                .await
                .unwrap()
        }

        assert!(ddl(&driver, ObjectKind::Table, "users")
            .await
            .starts_with("CREATE TABLE users (\n"));
        assert!(ddl(&driver, ObjectKind::Table, "users")
            .await
            .ends_with(");"));
        assert_eq!(
            ddl(&driver, ObjectKind::View, "active_users").await,
            "CREATE VIEW active_users AS SELECT id, name FROM users WHERE score > 50;"
        );
        assert_eq!(
            ddl(&driver, ObjectKind::Index, "users_score").await,
            "CREATE INDEX users_score ON users(score);"
        );
        assert!(ddl(&driver, ObjectKind::Trigger, "users_log")
            .await
            .starts_with("CREATE TRIGGER users_log AFTER INSERT ON users"));
        assert!(ddl(&driver, ObjectKind::Table, r#"odd "table""#)
            .await
            .starts_with("CREATE TABLE \"odd \"\"table\"\"\""));
    }

    #[tokio::test]
    async fn internal_or_missing_objects_are_not_found() {
        let (_dir, _path, driver) = test_support::fixture().await;
        for table in ["nope", "sqlite_sequence", "notes_data", "notes_idx"] {
            let err = driver.table_structure(table).await.unwrap_err();
            assert_eq!(err.code, ErrorCode::NotFound, "{table}");
        }
        for (kind, name) in [
            (ObjectKind::Table, "nope"),
            (ObjectKind::Index, "sqlite_autoindex_users_1"),
            (ObjectKind::Table, "notes_data"),
            (ObjectKind::Function, "nope"),
            (ObjectKind::Procedure, "nope"),
        ] {
            let err = driver
                .object_ddl(&DbObject {
                    kind,
                    name: name.to_string(),
                    table: None,
                    signature: None,
                })
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::NotFound, "{name}");
        }
    }
}
