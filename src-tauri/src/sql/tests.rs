use super::*;

fn one(dialect: Dialect, sql: &str) -> Analyzed {
    let script = analyze(dialect, sql);
    assert_eq!(
        script.statements.len(),
        1,
        "{sql:?} → {:?}",
        script.statements
    );
    script.statements.into_iter().next().unwrap()
}

fn strings(values: &[String]) -> Vec<&str> {
    values.iter().map(String::as_str).collect()
}

fn level(dialect: Dialect, sql: &str) -> Level {
    one(dialect, sql).level
}

#[test]
fn reads_are_l0_and_marked_as_queries() {
    for sql in [
        "SELECT 1",
        "SELECT * FROM users",
        "select u.id, o.total from users u join orders o on o.user_id = u.id where u.id > 3 order by 1 limit 10",
        "SELECT id, (SELECT count(*) FROM orders o WHERE o.user_id = u.id) FROM users u",
        "WITH big AS (SELECT * FROM orders WHERE total > 100) SELECT count(*) FROM big",
        "WITH RECURSIVE tree AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM tree WHERE n < 10) SELECT sum(n) FROM tree",
        "SELECT id FROM users UNION ALL SELECT id FROM archived_users",
        "VALUES (1, 'a'), (2, 'b')",
        "SELECT 1 WHERE 1 = 0",
    ] {
        let analyzed = one(Dialect::Postgres, sql);
        assert_eq!(analyzed.level, Level::L0, "{sql:?} → {:?}", analyzed.reasons);
        assert_eq!(analyzed.category, Category::Read, "{sql:?}");
        assert!(analyzed.is_query, "{sql:?}");
        assert!(analyzed.refused.is_none(), "{sql:?}");
    }
    assert_eq!(one(Dialect::Postgres, "SELECT 1").verb, "SELECT");
    assert_eq!(
        one(Dialect::Sqlite, "SELECT * FROM t").sql,
        "SELECT * FROM t"
    );
    // 结尾的分号不算语句的一部分
    assert_eq!(one(Dialect::Sqlite, "  SELECT 1 ; ").sql, "SELECT 1");
}

#[test]
fn explain_show_and_describe_are_reads() {
    for (dialect, sql) in [
        (Dialect::Postgres, "EXPLAIN SELECT * FROM t"),
        (Dialect::Mysql, "EXPLAIN SELECT * FROM t"),
        (Dialect::Sqlite, "EXPLAIN QUERY PLAN SELECT * FROM t"),
        (Dialect::Sqlite, "EXPLAIN DELETE FROM t WHERE id = 1"),
        (Dialect::Mysql, "SHOW TABLES"),
        (Dialect::Mysql, "SHOW CREATE TABLE users"),
        (Dialect::Mysql, "DESCRIBE users"),
        (Dialect::Postgres, "SHOW server_version"),
    ] {
        let analyzed = one(dialect, sql);
        assert_eq!(
            analyzed.level,
            Level::L0,
            "{sql:?} → {:?}",
            analyzed.reasons
        );
        assert!(!analyzed.is_query, "{sql:?}");
    }
    assert_eq!(one(Dialect::Mysql, "SHOW TABLES").verb, "SHOW");
}

#[test]
fn pragmas_split_into_read_only_and_everything_else() {
    for sql in [
        "PRAGMA table_info(users)",
        "PRAGMA foreign_key_list(users)",
        "PRAGMA integrity_check",
        "PRAGMA user_version",
        "PRAGMA journal_mode",
    ] {
        let analyzed = one(Dialect::Sqlite, sql);
        assert_eq!(
            analyzed.level,
            Level::L0,
            "{sql:?} → {:?}",
            analyzed.reasons
        );
        assert_eq!(analyzed.category, Category::Read, "{sql:?}");
    }
    for sql in [
        "PRAGMA journal_mode = WAL",
        "PRAGMA user_version = 3",
        "PRAGMA writable_schema = ON",
        "PRAGMA optimize",
        "PRAGMA incremental_vacuum",
    ] {
        let analyzed = one(Dialect::Sqlite, sql);
        assert_eq!(
            analyzed.level,
            Level::L2,
            "{sql:?} → {:?}",
            analyzed.reasons
        );
        assert_eq!(analyzed.category, Category::Admin, "{sql:?}");
    }
    // 外键开关在事务里改不了（闸门的写入都在事务里），查询只读开关由闸门自己管：一律拒绝，不让人误以为生效了
    for (sql, why) in [
        ("PRAGMA foreign_keys = ON", "外键开关"),
        ("PRAGMA foreign_keys = OFF", "外键开关"),
        ("PRAGMA defer_foreign_keys = ON", "外键开关"),
        ("PRAGMA query_only = OFF", "只读模式"),
        ("PRAGMA query_only = ON", "只读模式"),
    ] {
        let analyzed = one(Dialect::Sqlite, sql);
        assert!(
            analyzed
                .refused
                .as_deref()
                .is_some_and(|reason| reason.contains(why)),
            "{sql:?} → {:?}",
            analyzed.refused
        );
        assert_eq!(analyzed.level, Level::L3, "{sql:?}");
    }
    // 读出这些开关的当前值没有问题
    for sql in [
        "PRAGMA foreign_keys",
        "PRAGMA query_only",
        "PRAGMA defer_foreign_keys",
    ] {
        assert_eq!(one(Dialect::Sqlite, sql).level, Level::L0, "{sql:?}");
    }
}

#[test]
fn simple_single_table_writes_are_l1_with_a_shape() {
    let insert = one(
        Dialect::Postgres,
        "INSERT INTO users (name, email) VALUES ('a', 'a@x.io')",
    );
    assert_eq!(insert.level, Level::L1, "{:?}", insert.reasons);
    assert_eq!(insert.category, Category::Dml);
    assert_eq!(insert.verb, "INSERT");
    assert_eq!(insert.target.as_deref(), Some("users"));
    let shape = insert.shape.as_ref().expect("能逐行留镜像");
    assert_eq!(shape.kind, WriteKind::Insert);
    assert_eq!(strings(&shape.insert_columns), ["name", "email"]);

    let update = one(
        Dialect::Mysql,
        "UPDATE `db`.`users` SET name = 'b', score = score + 1 WHERE id = 4 AND deleted_at IS NULL",
    );
    assert_eq!(update.level, Level::L1, "{:?}", update.reasons);
    assert_eq!(update.target.as_deref(), Some("db.users"));
    assert_eq!(strings(&update.tables), ["db.users"]);
    let shape = update.shape.as_ref().expect("能逐行留镜像");
    assert_eq!(shape.kind, WriteKind::Update);
    assert_eq!(strings(&shape.set_columns), ["name", "score"]);
    assert!(shape.predicate.contains("id = 4"), "{}", shape.predicate);
    assert!(
        shape.predicate.contains("deleted_at IS NULL"),
        "{}",
        shape.predicate
    );

    let delete = one(Dialect::Sqlite, "DELETE FROM \"users\" WHERE id = ?");
    assert_eq!(delete.level, Level::L1, "{:?}", delete.reasons);
    assert_eq!(delete.target.as_deref(), Some("users"));
    assert_eq!(delete.placeholders, 1);
    assert_eq!(
        delete.shape.as_ref().map(|shape| shape.kind),
        Some(WriteKind::Delete)
    );

    // 带参数的写法：占位符按方言原样留在条件里
    let update = one(
        Dialect::Postgres,
        "UPDATE t SET a = $1, b = $2 WHERE id = $3 AND name = $4",
    );
    assert_eq!(update.placeholders, 4);
    let shape = update.shape.as_ref().unwrap();
    assert_eq!(shape.predicate, "id = $3 AND name = $4");
    // 子查询只是读别的表：仍然是单表写（子查询里的函数调用另算，见 function_calls_in_row_level_writes_are_l2）
    assert_eq!(
        one(
            Dialect::Postgres,
            "UPDATE t SET a = (SELECT x FROM s WHERE s.id = t.sid) WHERE id = 1"
        )
        .level,
        Level::L1
    );
    // 列清单可以省略；一次写入一行、值直接写在语句里的新增才能逐行留底
    assert!(one(Dialect::Postgres, "INSERT INTO t VALUES (1, 2)")
        .shape
        .is_some());
    // INSERT … SELECT、一次写入多行：事先不知道会写入哪些行
    for sql in [
        "INSERT INTO archive SELECT * FROM events",
        "INSERT INTO t (a, b) VALUES (1, 2), (3, 4)",
    ] {
        let analyzed = one(Dialect::Postgres, sql);
        assert_eq!(
            analyzed.level,
            Level::L2,
            "{sql:?} → {:?}",
            analyzed.reasons
        );
        assert!(analyzed.shape.is_none(), "{sql:?}");
    }
    // 冲突时什么都不做的新增没有改写风险；冲突时会改写已有行的 UPSERT 留不了底
    assert_eq!(
        level(
            Dialect::Postgres,
            "INSERT INTO t (id) VALUES (1) ON CONFLICT DO NOTHING"
        ),
        Level::L1
    );
    assert_eq!(
        level(Dialect::Sqlite, "INSERT OR IGNORE INTO t (id) VALUES (1)"),
        Level::L1
    );
    assert_eq!(
        one(Dialect::Sqlite, "INSERT OR IGNORE INTO t (id) VALUES (1)").level,
        Level::L1
    );
}

#[test]
fn writes_that_cannot_be_imaged_row_by_row_are_l2() {
    let cases: &[(Dialect, &str, &str)] = &[
        (Dialect::Postgres, "UPDATE users SET name = 'x'", "没有 WHERE"),
        (Dialect::Postgres, "DELETE FROM users", "没有 WHERE"),
        (Dialect::Mysql, "UPDATE t JOIN s ON s.id = t.sid SET t.a = 1 WHERE t.id = 1", "多表 UPDATE"),
        (Dialect::Postgres, "UPDATE t SET a = s.a FROM s WHERE t.id = s.id", "多表 UPDATE"),
        (Dialect::Postgres, "DELETE FROM t USING s WHERE t.id = s.id AND s.flag", "多表 DELETE"),
        (Dialect::Mysql, "DELETE t1 FROM t1 JOIN t2 ON t1.id = t2.id WHERE t2.flag = 1", "多表 DELETE"),
        (Dialect::Mysql, "REPLACE INTO t (id) VALUES (1)", "覆盖式写入"),
        (Dialect::Postgres, "INSERT INTO t (id, n) VALUES (1, 'x') ON CONFLICT (id) DO UPDATE SET n = excluded.n", "UPSERT"),
        (Dialect::Postgres, "UPDATE t SET (a, b) = (1, 2) WHERE id = 1", "元组赋值"),
        (Dialect::Postgres, "TRUNCATE TABLE users", "TRUNCATE"),
        (Dialect::Postgres, "TRUNCATE users, orders CASCADE", "TRUNCATE"),
        (Dialect::Postgres, "SELECT * FROM users FOR UPDATE", "加锁"),
        (Dialect::Mysql, "SELECT * FROM users FOR SHARE", "加锁"),
        (Dialect::Postgres, "WITH gone AS (DELETE FROM users WHERE id = 1 RETURNING *) SELECT count(*) FROM gone", "公共表表达式"),
        (Dialect::Postgres, "WITH gone AS (DELETE FROM users RETURNING *) INSERT INTO log SELECT * FROM gone", "公共表表达式"),
        // 公共表表达式里的写入会真的执行，却不在目标表上
        (Dialect::Postgres, "WITH gone AS (UPDATE users SET n = 1 WHERE id = 1 RETURNING *) SELECT * FROM gone", "公共表表达式"),
        (Dialect::Postgres, "WITH gone AS (DELETE FROM users WHERE id = 1 RETURNING *) UPDATE log SET done = true", "公共表表达式"),
        (Dialect::Postgres, "WITH gone AS (UPDATE users SET n = 1 WHERE id = 1 RETURNING *) INSERT INTO log SELECT * FROM gone", "公共表表达式"),
        (Dialect::Mysql, "UPDATE t SET a = 1 WHERE id = 1 LIMIT 2", "LIMIT"),
        (Dialect::Mysql, "DELETE FROM t WHERE id = 1 ORDER BY id LIMIT 2", "LIMIT"),
        (Dialect::Postgres, "INSERT INTO archive SELECT * FROM events", "来自查询"),
        (Dialect::Sqlite, "INSERT INTO t (a) VALUES (1), (2)", "多行"),
        (Dialect::Sqlite, "SELECT * INTO backup FROM users", "SELECT INTO"),
        (Dialect::Postgres, "CREATE TABLE t (id int PRIMARY KEY)", "表结构"),
        (Dialect::Postgres, "CREATE OR REPLACE VIEW v AS SELECT 1", "视图"),
        (Dialect::Postgres, "CREATE INDEX idx ON t (a)", "索引"),
        (Dialect::Postgres, "CREATE SCHEMA analytics", "模式"),
        (Dialect::Postgres, "CREATE DATABASE shop", "数据库"),
        (Dialect::Postgres, "ALTER TABLE t ADD COLUMN c text", "表结构"),
        (Dialect::Mysql, "ALTER TABLE t RENAME TO s", "表结构"),
        (Dialect::Postgres, "DROP TABLE IF EXISTS t", "删除表"),
        (Dialect::Postgres, "DROP VIEW IF EXISTS v, w", "删除视图"),
        (Dialect::Postgres, "DROP INDEX idx", "删除索引"),
        (Dialect::Postgres, "DROP TRIGGER trg ON t", "删除触发器"),
        (Dialect::Sqlite, "DROP TRIGGER trg", "删除触发器"),
        (Dialect::Postgres, "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$", "新建数据库对象"),
        (Dialect::Postgres, "CREATE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()", "新建数据库对象"),
        (Dialect::Postgres, "CALL refresh_stats()", "存储过程"),
        (Dialect::Postgres, "ANALYZE t", "维护操作"),
        (Dialect::Postgres, "LOCK TABLE t IN ACCESS EXCLUSIVE MODE", "表锁"),
        (Dialect::Postgres, "COMMENT ON TABLE t IS '备注'", "注释"),
    ];
    for (dialect, sql, _) in cases {
        let analyzed = one(*dialect, sql);
        assert_eq!(
            analyzed.level,
            Level::L2,
            "{sql:?} → {:?}",
            analyzed.reasons
        );
        assert!(analyzed.shape.is_none(), "{sql:?} 不该有逐行镜像的结构");
    }
    for (dialect, sql, reason) in cases.iter() {
        assert!(
            one(*dialect, sql)
                .reasons
                .iter()
                .any(|found| found.contains(reason)),
            "{sql:?} 应当说明「{reason}」：{:?}",
            one(*dialect, sql).reasons
        );
    }
}

/// 可视化改表（`alter`）拼出来的那几种语句，逐条都按高风险走：修改表结构的语句执行前留整表快照、要输入表名，
/// 建索引和删索引留下索引的定义。`DROP INDEX` 不写表名，分级器认不出它改的是哪张表——闸门在内省里确认
/// 它就在要改的那张表上（见 `SafetyService::propose_schema`）。
#[test]
fn every_statement_the_visual_alter_emits_is_l2() {
    let cases: &[(Dialect, &str, &str, &str)] = &[
        (
            Dialect::Postgres,
            r#"ALTER TABLE "s"."t" ADD COLUMN "c" int NOT NULL DEFAULT 0"#,
            "表结构",
            "s.t",
        ),
        (
            Dialect::Postgres,
            r#"ALTER TABLE "s"."t" DROP COLUMN "c""#,
            "表结构",
            "s.t",
        ),
        (
            Dialect::Postgres,
            r#"ALTER TABLE "s"."t" ALTER COLUMN "c" TYPE bigint"#,
            "表结构",
            "s.t",
        ),
        (
            Dialect::Postgres,
            r#"ALTER TABLE "s"."t" ALTER COLUMN "c" SET NOT NULL"#,
            "表结构",
            "s.t",
        ),
        (
            Dialect::Postgres,
            r#"ALTER TABLE "s"."t" ALTER COLUMN "c" SET DEFAULT 'x'"#,
            "表结构",
            "s.t",
        ),
        (
            Dialect::Postgres,
            r#"ALTER TABLE "s"."t" ALTER COLUMN "c" DROP DEFAULT"#,
            "表结构",
            "s.t",
        ),
        (
            Dialect::Postgres,
            r#"ALTER TABLE "s"."t" ADD CONSTRAINT "t_c_fkey" FOREIGN KEY ("c") REFERENCES "s"."o" ("id")"#,
            "表结构",
            "s.t",
        ),
        (
            Dialect::Postgres,
            r#"ALTER TABLE "s"."t" DROP CONSTRAINT "u""#,
            "表结构",
            "s.t",
        ),
        (Dialect::Postgres, r#"DROP INDEX "s"."i""#, "删除索引", ""),
        (
            Dialect::Postgres,
            r#"CREATE UNIQUE INDEX "i" ON "s"."t" ("a")"#,
            "索引",
            "s.t",
        ),
        (
            Dialect::Mysql,
            "ALTER TABLE `d`.`t` ADD COLUMN `c` varchar(10) NOT NULL",
            "表结构",
            "d.t",
        ),
        (
            Dialect::Mysql,
            "ALTER TABLE `d`.`t` DROP COLUMN `c`",
            "表结构",
            "d.t",
        ),
        (
            Dialect::Mysql,
            "ALTER TABLE `d`.`t` MODIFY COLUMN `c` bigint NOT NULL AUTO_INCREMENT",
            "表结构",
            "d.t",
        ),
        (
            Dialect::Mysql,
            "ALTER TABLE `d`.`t` ALTER COLUMN `c` SET DEFAULT 'x'",
            "表结构",
            "d.t",
        ),
        (
            Dialect::Mysql,
            "ALTER TABLE `d`.`t` ALTER COLUMN `c` DROP DEFAULT",
            "表结构",
            "d.t",
        ),
        (
            Dialect::Mysql,
            "ALTER TABLE `d`.`t` ADD CONSTRAINT `k` FOREIGN KEY (`c`) REFERENCES `d`.`o` (`id`)",
            "表结构",
            "d.t",
        ),
        (
            Dialect::Mysql,
            "ALTER TABLE `d`.`t` DROP INDEX `i`",
            "表结构",
            "d.t",
        ),
        (
            Dialect::Mysql,
            "CREATE UNIQUE INDEX `i` ON `d`.`t` (`a`)",
            "索引",
            "d.t",
        ),
        (
            Dialect::Sqlite,
            r#"ALTER TABLE "t" ADD COLUMN "c" TEXT NOT NULL DEFAULT 'n'"#,
            "表结构",
            "t",
        ),
        (
            Dialect::Sqlite,
            r#"ALTER TABLE "t" DROP COLUMN "c""#,
            "表结构",
            "t",
        ),
        (Dialect::Sqlite, r#"DROP INDEX "i""#, "删除索引", ""),
        (
            Dialect::Sqlite,
            r#"CREATE INDEX "i" ON "t" ("a")"#,
            "索引",
            "t",
        ),
    ];
    for (dialect, sql, reason, table) in cases {
        let analyzed = one(*dialect, sql);
        assert_eq!(
            analyzed.level,
            Level::L2,
            "{sql:?} → {:?}",
            analyzed.reasons
        );
        assert!(
            analyzed.reasons.iter().any(|found| found.contains(reason)),
            "{sql:?} 应当说明「{reason}」：{:?}",
            analyzed.reasons
        );
        // 点名的表：`DROP INDEX` 没有写
        let tables = if table.is_empty() {
            Vec::new()
        } else {
            vec![table.to_string()]
        };
        assert_eq!(analyzed.tables, tables, "{sql:?}");
        assert!(analyzed.shape.is_none(), "{sql:?} 不该有逐行镜像的结构");
        assert!(
            analyzed.refused.is_none(),
            "{sql:?} → {:?}",
            analyzed.refused
        );
    }
    // 索引留下的是定义：执行之前先把它记下来
    let dropped = one(Dialect::Postgres, r#"DROP INDEX "s"."i""#);
    assert_eq!(dropped.definitions.len(), 1, "{dropped:?}");
}

#[test]
fn dropping_views_indexes_triggers_and_routines_keeps_their_definitions() {
    // 视图、索引、触发器、函数、存储过程没有"行"可留：执行前留下的是它们的定义
    let view = one(Dialect::Postgres, "DROP VIEW IF EXISTS analytics.v, w");
    assert!(view.tables.is_empty(), "{:?}", view.tables);
    assert_eq!(
        view.definitions,
        vec![
            Definition {
                kind: "view",
                name: "analytics.v".into(),
                owner: None,
                args: None,
            },
            Definition {
                kind: "view",
                name: "w".into(),
                owner: None,
                args: None,
            },
        ]
    );
    let mview = one(
        Dialect::Postgres,
        "DROP MATERIALIZED VIEW analytics.mv CASCADE",
    );
    assert_eq!(mview.level, Level::L2);
    assert!(mview.cascade);
    assert_eq!(
        mview.definitions,
        vec![Definition {
            kind: "view",
            name: "analytics.mv".into(),
            owner: None,
            args: None,
        }]
    );
    let trigger = one(Dialect::Postgres, "DROP TRIGGER trg ON public.t CASCADE");
    assert_eq!(trigger.verb, "DROP");
    assert!(trigger.cascade, "DROP TRIGGER … CASCADE 必须标记 cascade");
    assert_eq!(
        trigger.definitions,
        vec![Definition {
            kind: "trigger",
            name: "trg".into(),
            owner: Some("public.t".into()),
            args: None,
        }]
    );
    let index = one(Dialect::Sqlite, "DROP INDEX IF EXISTS main.ix");
    assert_eq!(
        index.definitions,
        vec![Definition {
            kind: "index",
            name: "main.ix".into(),
            owner: None,
            args: None,
        }]
    );
    // 函数与存储过程：PostgreSQL 记下输入参数类型用于区分重载，MySQL 不重载不记参数
    let pg_fn = one(
        Dialect::Postgres,
        "DROP FUNCTION public.add(a int, b text, OUT c bool) CASCADE",
    );
    assert_eq!(pg_fn.level, Level::L2);
    assert!(pg_fn.cascade);
    assert!(pg_fn.refused.is_none());
    assert_eq!(
        pg_fn.definitions,
        vec![Definition {
            kind: "function",
            name: "public.add".into(),
            owner: None,
            args: Some("INT, TEXT".into()),
        }]
    );
    let pg_proc = one(
        Dialect::Postgres,
        "DROP PROCEDURE public.refresh_stats(IN x int)",
    );
    assert_eq!(pg_proc.level, Level::L2);
    assert!(pg_proc.refused.is_none());
    assert_eq!(
        pg_proc.definitions,
        vec![Definition {
            kind: "procedure",
            name: "public.refresh_stats".into(),
            owner: None,
            args: Some("INT".into()),
        }]
    );
    let mysql_fn = one(Dialect::Mysql, "DROP FUNCTION `shop`.`calc`");
    assert_eq!(mysql_fn.level, Level::L2);
    assert_eq!(
        mysql_fn.definitions,
        vec![Definition {
            kind: "function",
            name: "shop.calc".into(),
            owner: None,
            args: None,
        }]
    );
    let mysql_proc = one(Dialect::Mysql, "DROP PROCEDURE IF EXISTS `shop`.`rebuild`");
    assert_eq!(mysql_proc.level, Level::L2);
    assert_eq!(
        mysql_proc.definitions,
        vec![Definition {
            kind: "procedure",
            name: "shop.rebuild".into(),
            owner: None,
            args: None,
        }]
    );
    // 覆盖已有的视图之前同样留下旧定义
    let replaced = one(
        Dialect::Mysql,
        "CREATE OR REPLACE ALGORITHM = MERGE VIEW v AS SELECT 1",
    );
    assert_eq!(replaced.verb, "CREATE VIEW");
    assert_eq!(replaced.created, Some(ObjectKind::View));
    assert!(replaced.or_replace);
    assert_eq!(replaced.definitions.len(), 1, "{:?}", replaced.reasons);
    // 删表仍然按表留快照，不混进"定义"里
    assert!(one(Dialect::Mysql, "DROP TABLE `shop`.`orders`")
        .definitions
        .is_empty());
}

#[test]
fn objects_whose_definition_cannot_be_kept_are_refused() {
    let cases: &[(Dialect, &str)] = &[
        (Dialect::Postgres, "DROP SEQUENCE orders_id_seq"),
        (Dialect::Postgres, "DROP TYPE mood"),
        (Dialect::Postgres, "DROP DOMAIN positive_int"),
        (Dialect::Postgres, "DROP RULE r ON t"),
        (Dialect::Postgres, "DROP POLICY p ON t"),
    ];
    for (dialect, sql) in cases {
        let analyzed = one(*dialect, sql);
        assert_eq!(analyzed.level, Level::L3, "{sql:?}");
        assert!(
            analyzed
                .refused
                .as_deref()
                .is_some_and(|reason| reason.contains("取不到")),
            "{sql:?} → {:?}",
            analyzed.refused
        );
    }
    // SQLite 不支持存储函数和存储过程
    for sql in [
        "DROP FUNCTION f",
        "DROP PROCEDURE p",
        "CREATE FUNCTION f() RETURNS int RETURN 1",
        "CREATE PROCEDURE p() BEGIN SELECT 1; END",
    ] {
        let analyzed = one(Dialect::Sqlite, sql);
        assert_eq!(analyzed.level, Level::L3, "{sql:?}");
        assert!(analyzed.refused.is_some(), "{sql:?}");
    }
    // SQLite 没有数据库 / 模式这一层
    let sqlite = one(Dialect::Sqlite, "DROP DATABASE shop");
    assert!(sqlite
        .refused
        .as_deref()
        .is_some_and(|reason| reason.contains("没有数据库或模式")));
    assert!(one(Dialect::Sqlite, "DROP SCHEMA shop").refused.is_some());
    // MySQL 的 DROP SCHEMA 就是 DROP DATABASE：同样按删库对待
    assert_eq!(
        one(Dialect::Mysql, "DROP SCHEMA IF EXISTS shop").level,
        Level::L3
    );
}

#[test]
fn routine_and_trigger_definitions_are_recognized_and_fail_closed() {
    // MySQL：SHOW CREATE 输出的带 DEFINER 的函数 / 存储过程 / 触发器，以及复合语句体
    let my_fn = one(
        Dialect::Mysql,
        "CREATE DEFINER=`dbharbor`@`%` FUNCTION `shop`.`double_it`(a INT) RETURNS int DETERMINISTIC RETURN a * 2",
    );
    assert_eq!(
        (my_fn.level, my_fn.category, my_fn.created),
        (Level::L2, Category::Ddl, Some(ObjectKind::Function))
    );
    assert!(my_fn.refused.is_none());
    assert_eq!(my_fn.definitions[0].name, "shop.double_it");

    let my_proc = one(
        Dialect::Mysql,
        "CREATE DEFINER='root'@'localhost' PROCEDURE `shop`.`refresh`(IN n INT) main_blk: BEGIN DROP TABLE IF EXISTS tmp; IF n > 0 THEN SELECT IF(n > 1, 2, 1); END IF; END main_blk",
    );
    assert_eq!(
        (my_proc.level, my_proc.created),
        (Level::L2, Some(ObjectKind::Procedure))
    );
    assert!(my_proc.refused.is_none());
    assert_eq!(my_proc.definitions[0].name, "shop.refresh");

    let my_trg = one(
        Dialect::Mysql,
        "CREATE DEFINER=`dbharbor`@`%` TRIGGER `shop`.`log_ins` AFTER INSERT ON `shop`.`orders` FOR EACH ROW BEGIN INSERT INTO `shop`.`log` VALUES (NEW.id); END",
    );
    assert_eq!(
        (my_trg.level, my_trg.created),
        (Level::L2, Some(ObjectKind::Trigger))
    );
    assert!(my_trg.refused.is_none());
    assert_eq!(my_trg.definitions[0].owner.as_deref(), Some("shop.orders"));

    // PostgreSQL：CREATE OR REPLACE PROCEDURE / SECURITY DEFINER 函数 / OR REPLACE 触发器
    let pg_proc = one(
        Dialect::Postgres,
        "CREATE OR REPLACE PROCEDURE public.touch(IN x int, OUT y text) LANGUAGE plpgsql AS $$ BEGIN y := x::text; END; $$",
    );
    assert_eq!(
        (pg_proc.level, pg_proc.created, pg_proc.or_replace),
        (Level::L2, Some(ObjectKind::Procedure), true)
    );
    assert!(pg_proc.refused.is_none());
    assert_eq!(pg_proc.definitions[0].name, "public.touch");
    assert_eq!(pg_proc.definitions[0].args.as_deref(), Some("INT"));

    let pg_fn = one(
        Dialect::Postgres,
        "CREATE OR REPLACE FUNCTION public.greet(a text DEFAULT 'hi') RETURNS text LANGUAGE sql SECURITY DEFINER AS $fn$ SELECT a $fn$",
    );
    assert_eq!(
        (pg_fn.level, pg_fn.created, pg_fn.or_replace),
        (Level::L2, Some(ObjectKind::Function), true)
    );
    assert!(pg_fn.refused.is_none());
    assert_eq!(pg_fn.definitions[0].args.as_deref(), Some("TEXT"));

    // SQLite：带 IF NOT EXISTS 的触发器
    let sq_trg = one(
        Dialect::Sqlite,
        "CREATE TRIGGER IF NOT EXISTS log_u AFTER INSERT ON users BEGIN INSERT INTO log VALUES (NEW.id); END",
    );
    assert_eq!(
        (sq_trg.level, sq_trg.created),
        (Level::L2, Some(ObjectKind::Trigger))
    );
    assert!(sq_trg.refused.is_none());
    assert_eq!(sq_trg.definitions[0].owner.as_deref(), Some("users"));

    // 黑名单藏在引号语言、E'…'、$$c$$、非受信任语言、单引号函数体、嵌套 $$ 函数体或 MySQL 过程体里：一样升到 L3 并记入黑名单
    for (dialect, sql, needle) in [
        (
            Dialect::Postgres,
            "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE 'c' AS 'lib', 'sym'",
            "LANGUAGE C",
        ),
        (
            Dialect::Postgres,
            "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE E'c' AS 'lib', 'sym'",
            "LANGUAGE C",
        ),
        (
            Dialect::Postgres,
            "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE $$c$$ AS 'lib', 'sym'",
            "LANGUAGE C",
        ),
        (
            Dialect::Postgres,
            "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE U&'c' AS 'lib', 'sym'",
            "LANGUAGE C",
        ),
        (
            Dialect::Postgres,
            "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE internal AS 'int4in'",
            "LANGUAGE internal",
        ),
        (
            Dialect::Postgres,
            "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE plpython3u AS $$ return 1 $$",
            "plpython3u",
        ),
        (
            Dialect::Postgres,
            "CREATE OR REPLACE FUNCTION f() RETURNS text LANGUAGE sql AS 'SELECT pg_read_file(''/etc/passwd'')'",
            "pg_read_file",
        ),
        (
            Dialect::Postgres,
            "CREATE OR REPLACE PROCEDURE p() LANGUAGE plpgsql AS E'BEGIN PERFORM pg_sleep(5); END;'",
            "pg_sleep",
        ),
        (
            Dialect::Postgres,
            "CREATE OR REPLACE PROCEDURE p() LANGUAGE plpgsql AS $outer$ BEGIN EXECUTE $inner$ SELECT pg_read_file('/etc/passwd') $inner$; END; $outer$",
            "pg_read_file",
        ),
        (
            Dialect::Postgres,
            "CREATE OR REPLACE PROCEDURE p() LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(5); END; $$",
            "pg_sleep",
        ),
        (
            Dialect::Mysql,
            "CREATE PROCEDURE p() BEGIN SELECT SLEEP(5); END",
            "sleep",
        ),
    ] {
        let analyzed = one(dialect, sql);
        assert_eq!(analyzed.level, Level::L3, "{sql:?}");
        assert!(
            analyzed.blacklisted.iter().any(|hit| hit.contains(needle)),
            "{sql:?} → {:?}",
            analyzed.blacklisted
        );
    }

    // 合法的复杂 MySQL 控制流：带括号的 IF (...) THEN、REPEAT() 字符串函数、LOOP 内紧跟 IF、带引号的关键字标识符
    for (dialect, good) in [
        (
            Dialect::Mysql,
            "CREATE PROCEDURE p(IN x INT) BEGIN IF (x > 0) THEN SELECT REPEAT('a', 3); END IF; lp: LOOP IF x > 0 THEN LEAVE lp; END IF; END LOOP; END",
        ),
        (
            Dialect::Mysql,
            "CREATE TRIGGER t AFTER UPDATE ON `case` FOR EACH ROW BEGIN SELECT `end` FROM `case`; END",
        ),
        (
            Dialect::Sqlite,
            r#"CREATE TRIGGER IF NOT EXISTS t AFTER UPDATE OF "on", col ON "case" BEGIN SELECT "end" FROM "case"; END"#,
        ),
    ] {
        let analyzed = one(dialect, good);
        assert!(analyzed.refused.is_none(), "{good:?} → {:?}", analyzed.refused);
        assert_eq!(analyzed.level, Level::L2, "{good:?}");
    }

    // PostgreSQL 未加引号的标识符折成小写，加双引号的保留大小写
    let pg_folded = one(
        Dialect::Postgres,
        "CREATE OR REPLACE VIEW PUBLIC.MyView AS SELECT 1",
    );
    assert_eq!(pg_folded.definitions[0].name, "public.myview");
    let pg_quoted = one(
        Dialect::Postgres,
        r#"CREATE OR REPLACE VIEW "public"."MyView" AS SELECT 1"#,
    );
    assert_eq!(pg_quoted.definitions[0].name, "public.MyView");

    // 失败即关闭：夹带第二句、带引号的 "case"/"end" 伪造块、裸 CASE 偷渡分号、括号/块不平衡、END 后拖尾巴、缺体，全部拒绝
    for (dialect, bad) in [
        (Dialect::Mysql, "CREATE PROCEDURE p() BEGIN SELECT 1; END; DROP TABLE users"),
        (Dialect::Mysql, "CREATE PROCEDURE p() BEGIN SELECT 1; END DROP TABLE users"),
        (Dialect::Mysql, "CREATE PROCEDURE p() BEGIN SELECT 1;"),
        (Dialect::Mysql, "CREATE PROCEDURE p() BEGIN SELECT 1; END END"),
        (Dialect::Mysql, "CREATE PROCEDURE p() BEGIN SELECT 1; END stray"),
        (Dialect::Mysql, "CREATE PROCEDURE p() lbl: BEGIN SELECT 1; END other"),
        (Dialect::Mysql, "CREATE PROCEDURE `case`() BEGIN SELECT 1; END; DROP TABLE users; SELECT `end`"),
        (Dialect::Mysql, "CREATE FUNCTION f() RETURNS INT RETURN CASE WHEN 1 THEN 1; DROP TABLE users; END"),
        (Dialect::Mysql, "CREATE FUNCTION f() RETURNS int"),
        (Dialect::Postgres, "CREATE OR REPLACE PROCEDURE p() LANGUAGE plpgsql AS $$ BEGIN END; $$; DROP TABLE users"),
        (Dialect::Postgres, r#"CREATE OR REPLACE PROCEDURE public."case"() LANGUAGE sql AS $$ SELECT 1 $$; DROP TABLE users; SELECT 1 AS "end""#),
        (Dialect::Postgres, "CREATE OR REPLACE FUNCTION public.f() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$ CASE; DROP TABLE users; END"),
        (Dialect::Postgres, "CREATE OR REPLACE PROCEDURE p() LANGUAGE plpgsql"),
        (Dialect::Sqlite, "CREATE TRIGGER t AFTER INSERT ON u BEGIN SELECT 1; END; DROP TABLE u"),
        (Dialect::Sqlite, r#"CREATE TRIGGER IF NOT EXISTS "case" AFTER INSERT ON u BEGIN SELECT 1; END; DROP TABLE u; SELECT "end""#),
        (Dialect::Sqlite, "CREATE TRIGGER IF NOT EXISTS t AFTER INSERT ON u BEGIN END"),
        (Dialect::Sqlite, "CREATE TRIGGER IF NOT EXISTS t AFTER INSERT ON u"),
    ] {
        let script = analyze(dialect, bad);
        assert!(
            script.refused().is_some() || script.statements.len() > 1,
            "不能当成单条合法定义放行：{bad:?} → {script:?}"
        );
    }
}

#[test]
fn l1_and_l2_are_separated_by_where_and_shape() {
    // EXPLAIN ANALYZE 会真的执行：只读的语句留在 L1，写入按整表快照保护
    let explained = one(Dialect::Postgres, "EXPLAIN ANALYZE SELECT * FROM t");
    assert_eq!(explained.level, Level::L1, "{:?}", explained.reasons);
    assert_eq!(explained.verb, "EXPLAIN ANALYZE");
    let explained_write = one(
        Dialect::Postgres,
        "EXPLAIN ANALYZE DELETE FROM t WHERE id = 1",
    );
    assert_eq!(
        explained_write.level,
        Level::L2,
        "{:?}",
        explained_write.reasons
    );
    assert_eq!(explained_write.category, Category::Dml);
    assert!(explained_write.shape.is_none());
    assert_eq!(
        level(Dialect::Postgres, "EXPLAIN ANALYZE UPDATE t SET a = 1"),
        Level::L2
    );
    assert_eq!(
        level(Dialect::Postgres, "EXPLAIN ANALYZE SELECT pg_sleep(1)"),
        Level::L3
    );
    // 同一条 UPDATE：带 WHERE 是 L1，去掉就成了 L2
    assert_eq!(
        level(Dialect::Postgres, "UPDATE t SET a = 1 WHERE id = 1"),
        Level::L1
    );
    assert_eq!(
        level(Dialect::Postgres, "UPDATE t SET a = 1 WHERE TRUE"),
        Level::L1
    );
    assert_eq!(level(Dialect::Postgres, "UPDATE t SET a = 1"), Level::L2);
    assert_eq!(
        level(Dialect::Postgres, "DELETE FROM t WHERE id = 1"),
        Level::L1
    );
    assert_eq!(level(Dialect::Postgres, "DELETE FROM t"), Level::L2);
}

#[test]
fn catastrophic_statements_are_l3() {
    for sql in [
        "DROP DATABASE shop",
        "DROP SCHEMA public CASCADE",
        "CREATE ROLE analyst LOGIN PASSWORD 'pw'",
        "ALTER ROLE analyst WITH SUPERUSER",
        "DROP ROLE analyst",
        "DROP USER alice",
        "GRANT ALL ON DATABASE shop TO alice",
        "REVOKE SELECT ON users FROM alice",
        "GRANT analyst TO alice",
        "KILL 1234",
        "CREATE EXTENSION pg_stat_statements",
        "DROP EXTENSION pg_stat_statements",
        "CREATE SERVER foreign_srv FOREIGN DATA WRAPPER postgres_fdw",
    ] {
        let analyzed = one(Dialect::Postgres, sql);
        assert_eq!(
            analyzed.level,
            Level::L3,
            "{sql:?} → {:?}",
            analyzed.reasons
        );
        assert!(
            analyzed.refused.is_none(),
            "{sql:?} 在编辑器里经数据库名确认后可以执行"
        );
    }
    assert!(one(Dialect::Postgres, "DROP DATABASE shop")
        .reasons
        .iter()
        .any(|r| r.contains("数据库")));
    assert_eq!(one(Dialect::Mysql, "KILL QUERY 7").level, Level::L3);
    assert_eq!(one(Dialect::Mysql, "FLUSH PRIVILEGES").level, Level::L3);
    // 建账号的几种写法 sqlparser 认不全：认不了的按"无法解析"拒绝，同样不会被执行
    for sql in [
        "CREATE USER alice WITH PASSWORD 'pw'",
        "CREATE USER alice PASSWORD 'pw'",
    ] {
        let analyzed = one(Dialect::Postgres, sql);
        assert_eq!(analyzed.level, Level::L3, "{sql:?}");
        assert!(analyzed.refused.is_some(), "{sql:?}");
    }
    assert_eq!(
        one(Dialect::Mysql, "DROP DATABASE `shop`").verb,
        "DROP DATABASE"
    );
    assert_eq!(
        one(Dialect::Postgres, "GRANT analyst TO alice").verb,
        "权限"
    );
    assert_eq!(
        one(
            Dialect::Postgres,
            "CREATE SERVER foreign_srv FOREIGN DATA WRAPPER postgres_fdw"
        )
        .level,
        Level::L3
    );
    // 普通的 DROP TABLE 不是 L3
    assert_eq!(level(Dialect::Postgres, "DROP TABLE t"), Level::L2);
    assert_eq!(level(Dialect::Postgres, "TRUNCATE big"), Level::L2);
}

#[test]
fn blacklisted_functions_are_l3_even_when_disguised() {
    for (dialect, sql, name) in [
        (Dialect::Postgres, "SELECT pg_sleep(10)", "pg_sleep"),
        (Dialect::Postgres, "SELECT PG_SLEEP(10)", "pg_sleep"),
        (Dialect::Postgres, "SELECT \"pg_sleep\"(10)", "pg_sleep"),
        (
            Dialect::Postgres,
            "SELECT pg_catalog.pg_sleep(10)",
            "pg_sleep",
        ),
        (
            Dialect::Postgres,
            "SELECT /* pg_sleep(0) */ 1 + pg_sleep(10) -- done",
            "pg_sleep",
        ),
        (
            Dialect::Postgres,
            "SELECT * FROM t WHERE id IN (SELECT pg_sleep_for('1 hour'))",
            "pg_sleep_for",
        ),
        (Dialect::Mysql, "SELECT SLEEP(10)", "sleep"),
        (
            Dialect::Mysql,
            "SELECT BENCHMARK(1e9, MD5('x'))",
            "benchmark",
        ),
        (Dialect::Mysql, "SELECT GET_LOCK('x', 10)", "get_lock"),
        (Dialect::Mysql, "SELECT IS_USED_LOCK('x')", "is_used_lock"),
        (
            Dialect::Postgres,
            "SELECT pg_advisory_lock(1)",
            "pg_advisory_lock",
        ),
        (
            Dialect::Postgres,
            "SELECT pg_try_advisory_xact_lock(1)",
            "pg_try_advisory_xact_lock",
        ),
        (
            Dialect::Postgres,
            "SELECT pg_read_file('/etc/passwd')",
            "pg_read_file",
        ),
        (
            Dialect::Postgres,
            "SELECT lo_import('/etc/passwd')",
            "lo_import",
        ),
        (
            Dialect::Postgres,
            "SELECT pg_terminate_backend(123)",
            "pg_terminate_backend",
        ),
        (
            Dialect::Mysql,
            "SELECT LOAD_FILE('/etc/passwd')",
            "load_file",
        ),
        (
            Dialect::Mysql,
            "SELECT sys_exec('cat /etc/passwd')",
            "sys_exec",
        ),
        (
            Dialect::Sqlite,
            "SELECT load_extension('evil.so')",
            "load_extension",
        ),
        (
            Dialect::Sqlite,
            "SELECT readfile('/etc/passwd')",
            "readfile",
        ),
        (
            Dialect::Sqlite,
            "SELECT writefile('/tmp/x', 'y')",
            "writefile",
        ),
        (
            Dialect::Sqlite,
            "SELECT randomblob(1000000000)",
            "randomblob",
        ),
        (
            Dialect::Mysql,
            "SELECT * FROM t INTO OUTFILE '/tmp/t.txt'",
            "INTO OUTFILE",
        ),
        (
            Dialect::Mysql,
            "SELECT * FROM t INTO DUMPFILE '/tmp/t.bin'",
            "INTO OUTFILE",
        ),
        (
            Dialect::Postgres,
            "CREATE FUNCTION f() RETURNS int LANGUAGE C AS 'lib', 'sym'",
            "LANGUAGE C",
        ),
    ] {
        let analyzed = one(dialect, sql);
        assert_eq!(
            analyzed.level,
            Level::L3,
            "{sql:?} → {:?}",
            analyzed.reasons
        );
        assert!(
            analyzed.blacklisted.iter().any(|hit| hit.contains(name)),
            "{sql:?} → {:?}",
            analyzed.blacklisted
        );
    }
    // 名字相近的正常函数不误伤
    for sql in [
        "SELECT pg_typeof(1)",
        "SELECT pg_sleep_count()",
        "SELECT sleeper(1)",
        "SELECT loading(1)",
        "SELECT lock(1)",
    ] {
        let analyzed = one(Dialect::Postgres, sql);
        assert!(
            analyzed.blacklisted.is_empty(),
            "{sql:?} → {:?}",
            analyzed.blacklisted
        );
        assert_eq!(analyzed.level, Level::L0, "{sql:?}");
    }
}

#[test]
fn some_statements_are_refused_for_every_source() {
    for (dialect, sql, needle) in [
        (Dialect::Postgres, "SELEC 1", "无法解析"),
        (Dialect::Postgres, "UPDATE t SET", "无法解析"),
        (Dialect::Mysql, "DROP", "无法解析"),
        (Dialect::Postgres, "SELECT 1 FROM", "无法解析"),
        (Dialect::Postgres, ")))", "无法解析"),
        (Dialect::Postgres, "BEGIN", "事务"),
        (Dialect::Postgres, "START TRANSACTION READ WRITE", "事务"),
        (Dialect::Postgres, "COMMIT", "事务"),
        (Dialect::Postgres, "ROLLBACK", "事务"),
        (Dialect::Postgres, "SAVEPOINT sp1", "事务"),
        (Dialect::Postgres, "SET statement_timeout = 0", "会话参数"),
        (Dialect::Postgres, "SET lock_timeout = 0", "会话参数"),
        (
            Dialect::Postgres,
            "SET default_transaction_read_only = off",
            "会话参数",
        ),
        (
            Dialect::Postgres,
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
            "会话参数",
        ),
        (
            Dialect::Mysql,
            "SET SESSION TRANSACTION READ WRITE",
            "会话参数",
        ),
        (
            Dialect::Mysql,
            "SET GLOBAL max_execution_time = 0",
            "会话参数",
        ),
        (Dialect::Postgres, "RESET statement_timeout", "会话参数"),
        (Dialect::Postgres, "SET TRANSACTION READ WRITE", "会话参数"),
        (
            Dialect::Postgres,
            "COPY users TO '/tmp/users.csv'",
            "导入导出",
        ),
        (
            Dialect::Postgres,
            "COPY users FROM '/tmp/users.csv'",
            "导入导出",
        ),
        (
            Dialect::Mysql,
            "LOAD DATA INFILE '/tmp/users.csv' INTO TABLE users",
            "无法解析",
        ),
        (Dialect::Mysql, "USE shop", "切换数据库"),
        (
            Dialect::Sqlite,
            "ATTACH DATABASE '/etc/passwd' AS p",
            "挂接",
        ),
        (Dialect::Postgres, "PREPARE plan AS SELECT 1", "会话"),
        (Dialect::Postgres, "EXECUTE plan", "会话"),
        (Dialect::Postgres, "DECLARE c CURSOR FOR SELECT 1", "会话"),
        (Dialect::Postgres, "FETCH 1 FROM c", "会话"),
        (Dialect::Postgres, "LISTEN channel", "会话"),
    ] {
        let analyzed = one(dialect, sql);
        assert_eq!(
            analyzed.level,
            Level::L3,
            "{sql:?} → {:?}",
            analyzed.reasons
        );
        let refused = analyzed.refused.as_deref().unwrap_or_default();
        assert!(refused.contains(needle), "{sql:?} → {refused:?}");
    }
}

#[test]
fn unparsable_sql_is_the_highest_risk_and_refused() {
    for sql in [
        "",
        "   ",
        "hello",
        "UPDATE t SET a = 1 WHERE",
        "SELECT * FROM",
        ";",
    ] {
        let script = analyze(Dialect::Postgres, sql);
        if sql.trim().trim_matches(';').is_empty() {
            assert!(script.statements.is_empty(), "{sql:?}");
            assert_eq!(script.level(), Level::L0);
        } else {
            let analyzed = &script.statements[0];
            assert_eq!(analyzed.level, Level::L3, "{sql:?}");
            assert_eq!(analyzed.category, Category::Unknown, "{sql:?}");
            assert!(analyzed.refused.is_some(), "{sql:?}");
            assert!(script.refused().is_some());
        }
    }
    // 方言不对也算解析失败：PostgreSQL 不认反引号
    let script = analyze(Dialect::Postgres, "SELECT `id` FROM t");
    assert!(script.refused().is_some());
    // 解析失败但看得出的黑名单函数照样记下来
    let analyzed = one(Dialect::Postgres, "SELEC pg_sleep(10)");
    assert_eq!(analyzed.level, Level::L3);
    assert!(analyzed
        .blacklisted
        .iter()
        .any(|hit| hit.contains("pg_sleep")));
}

#[test]
fn oversized_or_far_too_nested_sql_is_refused() {
    let long = format!("SELECT '{}'", "x".repeat(MAX_SQL_BYTES));
    let analyzed = one(Dialect::Sqlite, &long);
    assert!(analyzed.refused.as_deref().unwrap().contains("太长"));

    let nested = format!(
        "SELECT {}1{}",
        "(".repeat(MAX_PAREN_DEPTH + 1),
        ")".repeat(MAX_PAREN_DEPTH + 1)
    );
    let analyzed = one(Dialect::Sqlite, &nested);
    assert!(
        analyzed.refused.as_deref().unwrap().contains("嵌套太深"),
        "{:?}",
        analyzed.refused
    );
    // 深度没到上限的照常处理
    let ok = format!("SELECT {}1{}", "(".repeat(20), ")".repeat(20));
    assert_eq!(level(Dialect::Sqlite, &ok), Level::L0);
}

#[test]
fn multi_statement_scripts_are_l2_unless_every_statement_reads() {
    let script = analyze(Dialect::Postgres, "SELECT 1; SELECT 2 FROM t;");
    assert!(script.is_read_only());
    assert_eq!(script.statements.len(), 2);
    assert_eq!(script.level(), Level::L0);

    let script = analyze(
        Dialect::Postgres,
        "UPDATE t SET a = 1 WHERE id = 1; DELETE FROM s WHERE id = 2;",
    );
    assert!(!script.is_read_only());
    assert_eq!(script.level(), Level::L2);
    for analyzed in &script.statements {
        assert_eq!(analyzed.level, Level::L2, "{:?}", analyzed.reasons);
        assert!(analyzed
            .reasons
            .iter()
            .any(|reason| reason.contains("多语句脚本")));
    }
    // 多句时每句的文本由解析器重新生成，语义等价
    assert_eq!(script.statements[0].sql, "UPDATE t SET a = 1 WHERE id = 1");

    // 多句里夹着一句被拒绝的：整个脚本都执行不了
    let script = analyze(Dialect::Postgres, "SELECT 1; COMMIT;");
    assert!(script.refused().is_some());
}

#[test]
fn credentials_are_detected_and_masked() {
    let analyzed = one(
        Dialect::Postgres,
        "CREATE USER alice WITH PASSWORD 's3cret'",
    );
    assert!(analyzed.has_credentials);
    let analyzed = one(Dialect::Postgres, "CREATE ROLE analyst LOGIN PASSWORD 'pw'");
    assert!(analyzed.has_credentials);
    let analyzed = one(
        Dialect::Postgres,
        "ALTER ROLE analyst WITH PASSWORD 'other'",
    );
    assert!(analyzed.has_credentials);
    assert!(!one(Dialect::Postgres, "CREATE ROLE r").has_credentials);
    assert!(!one(Dialect::Postgres, "INSERT INTO t VALUES ('password')").has_credentials);

    assert_eq!(
        mask_credentials("CREATE USER alice WITH PASSWORD 's3cret'"),
        "CREATE USER alice WITH PASSWORD '〈口令已隐藏〉'"
    );
    assert_eq!(
        mask_credentials("IDENTIFIED BY 'it''s'"),
        "IDENTIFIED BY '〈口令已隐藏〉'"
    );
    assert_eq!(
        mask_credentials("SET PASSWORD FOR a = 'x', ELSE 'y'"),
        "SET PASSWORD FOR a = '〈口令已隐藏〉', ELSE 'y'"
    );
    assert_eq!(mask_credentials("SELECT 'password'"), "SELECT 'password'");
    assert_eq!(mask_credentials("PASSWORD NULL"), "PASSWORD NULL");
    assert_eq!(
        mask_credentials("ALTER USER u IDENTIFIED BY 'a' PASSWORD 'b'"),
        "ALTER USER u IDENTIFIED BY '〈口令已隐藏〉' PASSWORD '〈口令已隐藏〉'"
    );
}

#[test]
fn placeholders_are_counted_per_dialect() {
    assert_eq!(
        one(Dialect::Mysql, "SELECT * FROM t WHERE a = ? AND b = ?").placeholders,
        2
    );
    assert_eq!(one(Dialect::Sqlite, "SELECT ?").placeholders, 1);
    assert_eq!(
        one(
            Dialect::Postgres,
            "SELECT * FROM t WHERE a = $1 AND b = $2 AND c = $1"
        )
        .placeholders,
        2
    );
    // 问号在字符串里不算占位符
    assert_eq!(
        one(Dialect::Mysql, "SELECT 'a?b', ? FROM t").placeholders,
        1
    );
}

#[test]
fn tables_and_targets_are_collected_from_the_statement() {
    let analyzed = one(
        Dialect::Postgres,
        "SELECT * FROM public.users u JOIN orders o ON o.uid = u.id, (SELECT * FROM items) i",
    );
    assert_eq!(
        strings(&analyzed.tables),
        ["public.users", "orders", "items"]
    );
    assert!(analyzed.target.is_none());

    let analyzed = one(
        Dialect::Postgres,
        "DELETE FROM s.t WHERE id IN (SELECT id FROM other)",
    );
    assert_eq!(analyzed.target.as_deref(), Some("s.t"));
    assert_eq!(strings(&analyzed.tables), ["s.t"]);

    let analyzed = one(Dialect::Postgres, "ALTER TABLE public.t DROP COLUMN c");
    assert_eq!(strings(&analyzed.tables), ["public.t"]);
    assert_eq!(analyzed.verb, "ALTER TABLE");

    let analyzed = one(Dialect::Postgres, "DROP TABLE a.b, c");
    assert_eq!(strings(&analyzed.tables), ["a.b", "c"]);
}

#[test]
fn harmless_session_statements_are_l1() {
    assert_eq!(
        level(Dialect::Postgres, "SET search_path TO analytics, public"),
        Level::L1
    );
    assert_eq!(level(Dialect::Postgres, "RESET search_path"), Level::L1);
    assert_eq!(level(Dialect::Postgres, "DISCARD ALL"), Level::L1);
    assert_eq!(level(Dialect::Postgres, "SET TIME ZONE 'UTC'"), Level::L1);
    assert_eq!(level(Dialect::Mysql, "SET NAMES utf8mb4"), Level::L1);
    assert_eq!(
        level(Dialect::Postgres, "SET LOCAL work_mem = '64MB'"),
        Level::L1
    );
}

#[test]
fn levels_compare_and_label() {
    assert!(Level::L0 < Level::L1 && Level::L1 < Level::L2 && Level::L2 < Level::L3);
    assert_eq!(Level::L3.label(), "灾难性 / 越权");
    // 发给前端的 JSON 形状
    let json =
        serde_json::to_string(&one(Dialect::Postgres, "UPDATE t SET a = 1 WHERE id = 1")).unwrap();
    assert!(json.contains(r#""level":"l1""#), "{json}");
    assert!(json.contains(r#""category":"dml""#), "{json}");
    assert!(!json.contains("shape"), "写语句的结构不发给前端：{json}");
}

#[test]
fn function_calls_in_row_level_writes_are_l2() {
    // 函数（尤其是用户自定义的）可能连带改动别的表：逐行留底覆盖不到，按高风险处理、执行前留快照
    let cases: &[(Dialect, &str)] = &[
        (
            Dialect::Postgres,
            "UPDATE users SET name = UPPER(name) WHERE id = 1",
        ),
        (Dialect::Mysql, "UPDATE users SET seen = NOW() WHERE id = 1"),
        (
            Dialect::Postgres,
            "UPDATE users SET n = nextval('s') WHERE id = 1",
        ),
        (
            Dialect::Postgres,
            "DELETE FROM users WHERE writes_somewhere(id)",
        ),
        (
            Dialect::Sqlite,
            "DELETE FROM users WHERE id = (SELECT max(id) FROM users) AND lower(name) = 'x'",
        ),
        (
            Dialect::Sqlite,
            "INSERT INTO users (name) VALUES (upper('a'))",
        ),
    ];
    for (dialect, sql) in cases {
        let analyzed = one(*dialect, sql);
        assert_eq!(
            analyzed.level,
            Level::L2,
            "{sql:?} → {:?}",
            analyzed.reasons
        );
        assert!(analyzed.shape.is_none(), "{sql:?}");
        assert!(
            analyzed
                .reasons
                .iter()
                .any(|reason| reason.contains("用到了函数")),
            "{sql:?} → {:?}",
            analyzed.reasons
        );
    }
    // 括号不等于调用：普通的条件、字面量清单、带引号的表名、只读的子查询都还是低风险
    let simple: &[(Dialect, &str)] = &[
        (
            Dialect::Postgres,
            "UPDATE users SET a = 1 WHERE (a = 1 OR b = 2) AND c IS NOT NULL",
        ),
        (Dialect::Mysql, "DELETE FROM users WHERE id IN (1, 2, 3)"),
        (
            Dialect::Sqlite,
            "INSERT INTO users (name, score) VALUES ('x', 1)",
        ),
        (
            Dialect::Postgres,
            "INSERT INTO \"users\" (name) VALUES ('x')",
        ),
        // 带库名的表（反引号或不带引号）后面跟的是列清单，不是函数调用
        (
            Dialect::Mysql,
            "INSERT INTO `db`.`users` (name) VALUES ('x')",
        ),
        (Dialect::Mysql, "INSERT INTO db.users (name) VALUES ('x')"),
        (
            Dialect::Postgres,
            "UPDATE t SET a = CAST(b AS integer) WHERE id = 1",
        ),
        (
            Dialect::Mysql,
            "UPDATE t SET a = INTERVAL 1 DAY WHERE id = 1",
        ),
        (
            Dialect::Mysql,
            "DELETE FROM users WHERE id IN (SELECT user_id FROM banned)",
        ),
        (
            Dialect::Postgres,
            "DELETE FROM users WHERE EXISTS (SELECT 1 FROM banned WHERE banned.user_id = users.id)",
        ),
    ];
    for (dialect, sql) in simple {
        let analyzed = one(*dialect, sql);
        assert_eq!(
            analyzed.level,
            Level::L1,
            "{sql:?} → {:?}",
            analyzed.reasons
        );
        assert!(analyzed.shape.is_some(), "{sql:?}");
    }
}
