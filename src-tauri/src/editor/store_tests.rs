use super::*;

fn open(dir: &tempfile::TempDir) -> EditorStore {
    EditorStore::open(&dir.path().join("nested").join("editor.db")).unwrap()
}

fn draft(connection: &str, sql: &str, outcome: Outcome) -> HistoryDraft {
    HistoryDraft {
        connection_id: connection.to_string(),
        sql: sql.to_string(),
        outcome,
        duration_ms: 12,
        rows: Some(3),
        error: None,
    }
}

#[test]
fn history_round_trips_newest_first_with_connection_filter_and_search() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    assert!(store.history(None, None, 200).unwrap().is_empty());

    let mut first = None;
    for (index, (connection, sql, outcome)) in [
        ("c1", "SELECT 1", Outcome::Ok),
        ("c2", "SELECT * FROM Users WHERE Name = 'Ann'", Outcome::Ok),
        ("c1", "UPDATE t SET a = 1 WHERE id = 1", Outcome::Ok),
        ("c1", "DELETE FROM t", Outcome::Blocked),
        ("c2", "DROP DATABASE shop", Outcome::Unknown),
    ]
    .into_iter()
    .enumerate()
    {
        let mut entry = draft(connection, sql, outcome);
        entry.duration_ms = index as u64 * 7;
        entry.error = (index % 2 == 1).then(|| format!("第 {index} 条的说明"));
        // 同一毫秒里的记录也要有稳定的先后：靠写入的次序
        let added = store.add_history(&entry).unwrap();
        assert_eq!(added.sql, sql);
        if first.is_none() {
            first = Some(added);
        }
    }

    let all = store.history(None, None, 200).unwrap();
    assert_eq!(
        all.iter()
            .map(|entry| entry.sql.as_str())
            .collect::<Vec<_>>(),
        [
            "DROP DATABASE shop",
            "DELETE FROM t",
            "UPDATE t SET a = 1 WHERE id = 1",
            "SELECT * FROM Users WHERE Name = 'Ann'",
            "SELECT 1",
        ]
    );
    let first = first.unwrap();
    let last = all.last().unwrap();
    assert_eq!(
        (last.id.clone(), last.outcome, last.duration_ms, last.rows),
        (first.id, Outcome::Ok, 0, Some(3))
    );
    assert_eq!(last.error, None);
    // 失败说明原样保留；成功的那条即使带了说明也不存
    assert_eq!(all[1].error.as_deref(), Some("第 3 条的说明"));
    assert_eq!(all[2].error.as_deref(), None);
    assert_eq!(all[1].outcome, Outcome::Blocked);
    assert_eq!(all[0].outcome, Outcome::Unknown);

    // 按连接过滤；条数上限
    let mine = store.history(Some("c1"), None, 200).unwrap();
    assert_eq!(mine.len(), 3);
    assert!(mine.iter().all(|entry| entry.connection_id == "c1"));
    assert_eq!(store.history(None, None, 2).unwrap().len(), 2);
    assert!(store.history(Some("nobody"), None, 200).unwrap().is_empty());

    // 搜索：不区分 ASCII 大小写的子串；中文照样能搜；空白关键字等于不搜
    let found = store.history(None, Some("users"), 200).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].sql, "SELECT * FROM Users WHERE Name = 'Ann'");
    assert_eq!(store.history(None, Some("  "), 200).unwrap().len(), 5);
    assert!(store
        .history(None, Some("' OR 1=1 --"), 200)
        .unwrap()
        .is_empty());
    let quoted = store.history(None, Some("Name = 'Ann'"), 200).unwrap();
    assert_eq!(quoted.len(), 1);

    // 清空只动指定的连接
    assert_eq!(store.clear_history(Some("c1")).unwrap(), 3);
    assert_eq!(store.history(None, None, 200).unwrap().len(), 2);
    assert_eq!(store.clear_history(None).unwrap(), 2);
    assert!(store.history(None, None, 200).unwrap().is_empty());

    // 发给前端的形状
    let entry = store
        .add_history(&draft("c1", "SELECT '中文'", Outcome::Error))
        .unwrap();
    let json = serde_json::to_value(&entry).unwrap();
    for key in [
        "id",
        "connectionId",
        "sql",
        "outcome",
        "durationMs",
        "rows",
        "error",
        "createdAt",
    ] {
        assert!(json.get(key).is_some(), "缺 {key}：{json}");
    }
    assert_eq!(json["outcome"], "error");
    assert_eq!(json["rows"], 3);
    assert_eq!(json["sql"], "SELECT '中文'");
}

#[test]
fn drafts_are_replaced_as_a_whole_and_keep_their_order() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    assert!(store.drafts().unwrap().is_empty());

    let tab = |id: &str, connection: Option<&str>, sql: &str, cursor: usize| Draft {
        id: id.to_string(),
        connection_id: connection.map(str::to_string),
        title: format!("查询 {id}"),
        sql: sql.to_string(),
        cursor,
        updated_at: 5,
    };
    store
        .save_drafts(&[
            tab("b", Some("c1"), "SELECT 2", 0),
            tab("a", None, "SELECT 1;\nSELECT 2", 9),
        ])
        .unwrap();
    let drafts = store.drafts().unwrap();
    assert_eq!(
        drafts
            .iter()
            .map(|draft| draft.id.as_str())
            .collect::<Vec<_>>(),
        ["b", "a"],
        "次序就是清单的次序，不是按名字排的"
    );
    assert_eq!(drafts[1].sql, "SELECT 1;\nSELECT 2");
    assert_eq!(drafts[1].cursor, 9);
    assert_eq!(drafts[1].connection_id, None);

    // 重新打开同一个文件，读到的还是这些
    let again = EditorStore::open(&dir.path().join("nested").join("editor.db")).unwrap();
    assert_eq!(again.drafts().unwrap(), drafts);

    // 关掉一个标签、改了另一个：清单替换之后只剩这些
    store
        .save_drafts(&[tab("a", Some("c2"), "SELECT 3", 4)])
        .unwrap();
    let drafts = store.drafts().unwrap();
    assert_eq!(drafts.len(), 1);
    assert_eq!(
        (drafts[0].id.as_str(), drafts[0].sql.as_str()),
        ("a", "SELECT 3")
    );
    assert_eq!(drafts[0].connection_id.as_deref(), Some("c2"));
    store.save_drafts(&[]).unwrap();
    assert!(store.drafts().unwrap().is_empty());
}

#[test]
fn favorites_and_snippets_are_created_updated_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);

    let one = store
        .save_favorite(&FavoriteInput {
            id: None,
            connection_id: Some("c1".to_string()),
            title: "  最近的订单  ".to_string(),
            sql: "SELECT * FROM orders ORDER BY created_at DESC LIMIT 50".to_string(),
        })
        .unwrap();
    assert_eq!(one.title, "最近的订单");
    assert!(!one.id.is_empty());
    let two = store
        .save_favorite(&FavoriteInput {
            id: None,
            connection_id: None,
            title: "表有多大".to_string(),
            sql: "SELECT count(*) FROM users".to_string(),
        })
        .unwrap();
    let listed = store.favorites().unwrap();
    assert_eq!(listed, [one.clone(), two.clone()]);

    // 更新：改标题和内容，id 与创建时间不变；归属可以改成"所有连接"
    let updated = store
        .save_favorite(&FavoriteInput {
            id: Some(one.id.clone()),
            connection_id: None,
            title: "最近的订单（前 100 条）".to_string(),
            sql: "SELECT * FROM orders LIMIT 100".to_string(),
        })
        .unwrap();
    assert_eq!(updated.id, one.id);
    assert_eq!(updated.created_at, one.created_at);
    assert_eq!(updated.connection_id, None);
    assert!(updated.updated_at >= one.updated_at);
    assert_eq!(
        store.favorites().unwrap()[0].sql,
        "SELECT * FROM orders LIMIT 100"
    );
    // 更新一个已经删掉的收藏：报错，不会悄悄新建一个
    store.delete_favorite(&two.id).unwrap();
    let gone = store.save_favorite(&FavoriteInput {
        id: Some(two.id.clone()),
        connection_id: None,
        title: "x".to_string(),
        sql: "SELECT 1".to_string(),
    });
    assert_eq!(gone.unwrap_err().code, ErrorCode::Validation);
    assert_eq!(store.favorites().unwrap().len(), 1);

    let snippet = store
        .save_snippet(&SnippetInput {
            id: None,
            title: "当前时间".to_string(),
            sql: "SELECT now()".to_string(),
        })
        .unwrap();
    let listed = store.snippets().unwrap();
    assert_eq!(listed.as_slice(), std::slice::from_ref(&snippet));
    let edited = store
        .save_snippet(&SnippetInput {
            id: Some(snippet.id.clone()),
            title: "当前时间（UTC）".to_string(),
            sql: "SELECT now() AT TIME ZONE 'UTC'".to_string(),
        })
        .unwrap();
    assert_eq!(edited.created_at, snippet.created_at);
    store.delete_snippet(&snippet.id).unwrap();
    assert!(store.snippets().unwrap().is_empty());
    // 删不存在的片段不算错
    store.delete_snippet("nope").unwrap();
}

#[test]
fn credentials_never_reach_the_editor_file() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let secret = "top-secret-pw-for-test-only";
    let sql = format!("CREATE ROLE analyst LOGIN PASSWORD '{secret}'");
    let identified = format!("CREATE USER 'ann'@'%' IDENTIFIED BY '{secret}'");

    store
        .add_history(&draft("c1", &sql, Outcome::Error))
        .unwrap();
    store
        .save_drafts(&[Draft {
            id: "tab".to_string(),
            connection_id: Some("c1".to_string()),
            title: "建账号".to_string(),
            sql: format!("-- 草稿\n{identified};"),
            cursor: 3,
            updated_at: 1,
        }])
        .unwrap();
    store
        .save_favorite(&FavoriteInput {
            id: None,
            connection_id: None,
            title: "建账号".to_string(),
            sql: sql.clone(),
        })
        .unwrap();
    store
        .save_snippet(&SnippetInput {
            id: None,
            title: "建账号".to_string(),
            sql: identified.clone(),
        })
        .unwrap();

    // 四样东西都存下了，只是口令换成了占位说明
    assert!(store.history(None, Some("analyst"), 10).unwrap()[0]
        .sql
        .contains("'〈口令已隐藏〉'"));
    assert!(store.drafts().unwrap()[0].sql.contains("'〈口令已隐藏〉'"));
    assert!(store.favorites().unwrap()[0]
        .sql
        .contains("'〈口令已隐藏〉'"));
    assert!(store.snippets().unwrap()[0]
        .sql
        .contains("'〈口令已隐藏〉'"));

    // 不经过 store，直接读文件的字节（连同预写日志）：口令一个字节都不在
    drop(store);
    let mut bytes = Vec::new();
    for name in ["editor.db", "editor.db-wal", "editor.db-shm"] {
        let path = dir.path().join("nested").join(name);
        if path.exists() {
            bytes.extend(std::fs::read(&path).unwrap());
        }
    }
    assert!(!bytes.is_empty());
    assert!(
        !bytes
            .windows(secret.len())
            .any(|window| window == secret.as_bytes()),
        "editor.db 里出现了口令"
    );
    // 不带口令的普通语句原样保存（"password" 作为列名出现、后面不是字符串时不误伤）
    let store = EditorStore::open(&dir.path().join("nested").join("editor.db")).unwrap();
    store
        .save_drafts(&[Draft {
            id: "t".to_string(),
            connection_id: None,
            title: "t".to_string(),
            sql: "SELECT password IS NOT NULL FROM users".to_string(),
            cursor: 0,
            updated_at: 1,
        }])
        .unwrap();
    assert_eq!(
        store.drafts().unwrap()[0].sql,
        "SELECT password IS NOT NULL FROM users"
    );
}

fn sqlite_file_with(path: &Path, statements: &[&str]) {
    let conn = Connection::open(path).unwrap();
    for statement in statements {
        conn.execute_batch(statement).unwrap();
    }
}

#[test]
fn foreign_newer_or_broken_files_are_refused_and_left_alone() {
    // 不是 SQLite 的文件
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("editor.db");
    std::fs::write(&path, b"this is not a database at all, just some text").unwrap();
    assert_eq!(
        EditorStore::open(&path).unwrap_err().code,
        ErrorCode::Config
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"this is not a database at all, just some text"
    );

    // 别人的 SQLite 文件（里面已经有表）
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("editor.db");
    sqlite_file_with(
        &path,
        &["CREATE TABLE theirs (a INTEGER); INSERT INTO theirs VALUES (1);"],
    );
    let err = EditorStore::open(&path).unwrap_err();
    assert!(
        err.message.contains("不是 DBHarbor 的文件"),
        "{}",
        err.message
    );
    let conn = Connection::open(&path).unwrap();
    let tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 1, "没有在里面建表");

    // 更新版本创建的
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("editor.db");
    sqlite_file_with(&path, &[SCHEMA, "PRAGMA user_version = 99;"]);
    let err = EditorStore::open(&path).unwrap_err();
    assert!(err.message.contains("更新版本"), "{}", err.message);
    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 99, "版本号没有被改写");

    // 自己的库但少了一张表
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("editor.db");
    sqlite_file_with(
        &path,
        &[SCHEMA, "DROP TABLE snippets;", "PRAGMA user_version = 1;"],
    );
    let err = EditorStore::open(&path).unwrap_err();
    assert!(err.message.contains("结构不完整"), "{}", err.message);

    // 库里的记录读不出来（结局被改成了不认识的值）：读历史时报错，而不是猜一个
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("editor.db");
    let store = EditorStore::open(&path).unwrap();
    store
        .add_history(&draft("c1", "SELECT 1", Outcome::Ok))
        .unwrap();
    drop(store);
    let conn = Connection::open(&path).unwrap();
    conn.execute("UPDATE query_history SET outcome = 'maybe'", [])
        .unwrap();
    drop(conn);
    let store = EditorStore::open(&path).unwrap();
    assert_eq!(
        store.history(None, None, 10).unwrap_err().code,
        ErrorCode::Config
    );
}

#[test]
fn input_is_validated_before_anything_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);

    let oversized = draft("c1", &"x".repeat(sql::MAX_SQL_BYTES + 1), Outcome::Ok);
    assert_eq!(
        store.add_history(&oversized).unwrap_err().code,
        ErrorCode::Validation
    );
    assert_eq!(
        store
            .add_history(&draft("", "SELECT 1", Outcome::Ok))
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );
    assert!(store.history(None, None, 10).unwrap().is_empty());

    let tab = |id: &str| Draft {
        id: id.to_string(),
        connection_id: None,
        title: "t".to_string(),
        sql: "SELECT 1".to_string(),
        cursor: 0,
        updated_at: 1,
    };
    assert_eq!(
        store.save_drafts(&[tab("")]).unwrap_err().code,
        ErrorCode::Validation
    );
    assert!(store
        .save_drafts(&[tab("dup"), tab("dup")])
        .unwrap_err()
        .message
        .contains("重复"));
    let too_many: Vec<Draft> = (0..=MAX_DRAFTS)
        .map(|index| tab(&format!("t{index}")))
        .collect();
    assert!(store
        .save_drafts(&too_many)
        .unwrap_err()
        .message
        .contains("最多 50 个"));
    let huge = Draft {
        sql: "x".repeat(sql::MAX_SQL_BYTES + 1),
        ..tab("big")
    };
    assert_eq!(
        store.save_drafts(&[huge]).unwrap_err().code,
        ErrorCode::Validation
    );
    assert!(
        store.drafts().unwrap().is_empty(),
        "校验没过的清单一个标签都不存"
    );

    assert!(store
        .save_favorite(&FavoriteInput {
            id: None,
            connection_id: None,
            title: "空的".to_string(),
            sql: "   ".to_string(),
        })
        .is_err());
    assert!(store
        .save_favorite(&FavoriteInput {
            id: None,
            connection_id: None,
            title: "名".repeat(MAX_TITLE_CHARS + 1),
            sql: "SELECT 1".to_string(),
        })
        .is_err());
    assert!(store.favorites().unwrap().is_empty());
    assert!(store
        .save_snippet(&SnippetInput {
            id: None,
            title: "空的".to_string(),
            sql: String::new(),
        })
        .is_err());
    assert!(store.snippets().unwrap().is_empty());

    // 光标落在文本外面：夹到最后，不报错
    store
        .save_drafts(&[Draft {
            cursor: 9_999,
            ..tab("caret")
        }])
        .unwrap();
    assert_eq!(
        store.drafts().unwrap()[0].cursor,
        "SELECT 1".encode_utf16().count()
    );
}

#[test]
fn pruning_drops_expired_history_and_entries_of_deleted_connections() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    store
        .add_history(&draft("keep", "SELECT 1", Outcome::Ok))
        .unwrap();
    store
        .add_history(&draft("gone", "SELECT 2", Outcome::Ok))
        .unwrap();
    store
        .save_favorite(&FavoriteInput {
            id: None,
            connection_id: Some("gone".to_string()),
            title: "删掉的连接的收藏".to_string(),
            sql: "SELECT 3".to_string(),
        })
        .unwrap();
    store
        .save_favorite(&FavoriteInput {
            id: None,
            connection_id: None,
            title: "所有连接都能用".to_string(),
            sql: "SELECT 4".to_string(),
        })
        .unwrap();

    // 保留期 30 天：刚写的都还在；已经删掉的连接（gone）名下的清掉，"所有连接"的收藏不动
    store.prune(30, &["keep".to_string()]).unwrap();
    let history = store.history(None, None, 10).unwrap();
    assert_eq!(
        history
            .iter()
            .map(|entry| entry.connection_id.as_str())
            .collect::<Vec<_>>(),
        ["keep"]
    );
    let favorites = store.favorites().unwrap();
    assert_eq!(favorites.len(), 1);
    assert_eq!(favorites[0].title, "所有连接都能用");

    // 保留期 0 天：过了 cutoff 的都清掉（写入时间早于现在）
    std::thread::sleep(std::time::Duration::from_millis(5));
    store.prune(0, &["keep".to_string()]).unwrap();
    assert!(store.history(None, None, 10).unwrap().is_empty());
}

#[test]
fn history_keeps_only_the_newest_rows() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    for index in 0..8 {
        store
            .add_history_capped(&draft("c1", &format!("SELECT {index}"), Outcome::Ok), 5)
            .unwrap();
    }
    let kept: Vec<String> = store
        .history(None, None, 100)
        .unwrap()
        .into_iter()
        .map(|entry| entry.sql)
        .collect();
    assert_eq!(
        kept,
        ["SELECT 7", "SELECT 6", "SELECT 5", "SELECT 4", "SELECT 3"]
    );
}

#[test]
fn the_store_is_usable_from_several_threads_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(open(&dir));
    let threads: Vec<_> = (0..4)
        .map(|thread| {
            let store = std::sync::Arc::clone(&store);
            std::thread::spawn(move || {
                for index in 0..25 {
                    store
                        .add_history(&draft(
                            &format!("c{thread}"),
                            &format!("SELECT {index}"),
                            Outcome::Ok,
                        ))
                        .unwrap();
                    store.drafts().unwrap();
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(store.history(None, None, 1_000).unwrap().len(), 100);
}
