use super::*;
use crate::sql::{Category, Level};

fn parts_of(dialect: Dialect, sql: &str) -> Vec<Part> {
    split(dialect, sql).unwrap_or_else(|err| panic!("{sql:?} 拆不开：{}", err.message))
}

fn texts(dialect: Dialect, sql: &str) -> Vec<String> {
    parts_of(dialect, sql)
        .into_iter()
        .map(|part| part.sql.clone())
        .collect()
}

/// 按前端的切法（UTF-16 码元下标）把每句切出来，必须与后端交还的原文逐字相同。
fn slices_match(sql: &str, parts: &[Part]) -> bool {
    let units: Vec<u16> = sql.encode_utf16().collect();
    parts.iter().all(|part| {
        part.start <= part.end
            && part.end <= units.len()
            && String::from_utf16(&units[part.start..part.end]).is_ok_and(|text| text == part.sql)
    })
}

#[test]
fn each_statement_comes_back_as_its_original_text() {
    let sql = "SELECT 'a;b' /* 注释; */ AS x; -- 行注释;\nSELECT 1;;\nDELETE FROM t WHERE id = 1;";
    let parts = parts_of(Dialect::Postgres, sql);
    assert_eq!(
        texts(Dialect::Postgres, sql),
        [
            "SELECT 'a;b' /* 注释; */ AS x",
            "SELECT 1",
            "DELETE FROM t WHERE id = 1"
        ]
    );
    // 字符串、注释里的分号不是语句的结尾；连续的分号不产生空语句；结尾的分号不算语句的一部分
    assert!(slices_match(sql, &parts), "{parts:#?}");
    assert_eq!(
        parts.iter().map(|part| part.level).collect::<Vec<_>>(),
        [Level::L0, Level::L0, Level::L1]
    );
    assert_eq!(parts[2].category, Category::Dml);
    assert_eq!(parts[2].verb, "DELETE");
    assert_eq!(parts[2].target.as_deref(), Some("t"));
    // 位置一个接一个，按原文的次序
    assert!(parts[0].start < parts[1].start && parts[1].start < parts[2].start);
}

#[test]
fn a_single_statement_keeps_its_text_and_skips_what_surrounds_it() {
    let sql = "-- 头注释\n  SELECT 1 ; ";
    let parts = parts_of(Dialect::Sqlite, sql);
    assert_eq!(texts(Dialect::Sqlite, sql), ["SELECT 1"]);
    assert!(slices_match(sql, &parts), "{parts:#?}");
    // 头注释是 3 + 3 + 1 个码元，再空两格
    assert_eq!((parts[0].start, parts[0].end), (9, 17));
    assert_eq!(parts[0].verb, "SELECT");
    assert!(parts[0].is_query);
    assert_eq!(parts[0].refused, None);
}

#[test]
fn offsets_are_utf16_code_units_like_javascript_strings() {
    let sql = "SELECT '😀', '中文';\nUPDATE t SET a = 1 WHERE id = 2;";
    let parts = parts_of(Dialect::Sqlite, sql);
    assert!(slices_match(sql, &parts), "{parts:#?}");
    // 第一句 18 个码元（表情占两个），加上换行
    assert_eq!(parts[1].start, 19);
    assert_eq!(parts[1].sql, "UPDATE t SET a = 1 WHERE id = 2");
}

#[test]
fn line_endings_tabs_and_indentation_do_not_shift_the_positions() {
    // 每一句的原文保持原样（包括中间的制表符）；语句之间的空白、注释不属于任何一句
    for (sql, expected) in [
        ("SELECT 1;\r\nSELECT 2;\r\n", ["SELECT 1", "SELECT 2"]),
        ("\tSELECT\t1;\n\t\tSELECT 2", ["SELECT\t1", "SELECT 2"]),
        (
            "  \n  SELECT 1  ;\n\n\t SELECT 2\n  ",
            ["SELECT 1", "SELECT 2"],
        ),
        (
            "\r\n\tSELECT 1; -- a\r\n/* b */ SELECT 2\r\n",
            ["SELECT 1", "SELECT 2"],
        ),
    ] {
        let parts = parts_of(Dialect::Postgres, sql);
        assert_eq!(texts(Dialect::Postgres, sql), expected, "{sql:?}");
        assert!(slices_match(sql, &parts), "{sql:?} → {parts:#?}");
    }
}

#[test]
fn empty_or_comment_only_text_has_no_statements() {
    for sql in [
        "",
        "   ",
        "\n",
        ";",
        ";;;",
        "-- 只有注释",
        "/* 注释 */ ;",
        "  ; -- 尾注释\n",
    ] {
        assert!(split(Dialect::Mysql, sql).unwrap().is_empty(), "{sql:?}");
    }
}

#[test]
fn dollar_quoted_bodies_are_one_statement() {
    let sql = "CREATE FUNCTION bump(n int) RETURNS int LANGUAGE plpgsql AS $$\n\
               BEGIN\n  UPDATE counters SET value = value + n WHERE id = 1;\n  RETURN 1;\nEND;\n$$;\n\
               SELECT bump(2);\n\
               CREATE FUNCTION tag() RETURNS text LANGUAGE sql AS $body$ SELECT ';'; $body$;";
    let parts = parts_of(Dialect::Postgres, sql);
    assert_eq!(parts.len(), 3, "{parts:#?}");
    assert!(slices_match(sql, &parts));
    assert!(parts[0].sql.starts_with("CREATE FUNCTION bump"));
    assert!(parts[0].sql.ends_with("END;\n$$"));
    assert_eq!(parts[1].sql, "SELECT bump(2)");
    assert_eq!(parts[1].level, Level::L0);
    assert_eq!(
        parts[2].sql,
        "CREATE FUNCTION tag() RETURNS text LANGUAGE sql AS $body$ SELECT ';'; $body$"
    );
    assert_eq!(parts[2].level, Level::L2);
}

#[test]
fn begin_end_bodies_are_one_statement() {
    // SQLite 的触发器：语句体里的分号、CASE … END 都不算语句的结尾
    let sqlite = "CREATE TRIGGER customers_log AFTER INSERT ON customers\n\
                  BEGIN\n\
                  \x20 UPDATE audit SET n = CASE WHEN NEW.score > 80 THEN 1 ELSE 0 END WHERE id = NEW.id;\n\
                  \x20 INSERT INTO log (note) VALUES ('a;b');\n\
                  END;\n\
                  SELECT * FROM log;";
    let parts = parts_of(Dialect::Sqlite, sqlite);
    assert_eq!(parts.len(), 2, "{parts:#?}");
    assert!(slices_match(sqlite, &parts));
    assert_eq!(parts[0].verb, "CREATE");
    assert_eq!(parts[0].level, Level::L2);
    assert!(parts[0].sql.ends_with("END"), "{}", parts[0].sql);
    assert_eq!(parts[1].sql, "SELECT * FROM log");

    // PostgreSQL 的 SQL 标准函数体（BEGIN ATOMIC … END）：语句体里的分号不算语句的结尾
    let atomic = "CREATE FUNCTION pair() RETURNS int LANGUAGE SQL\n\
                  BEGIN ATOMIC\n\
                  \x20 SELECT 1;\n\
                  \x20 SELECT CASE WHEN 1 = 1 THEN 2 ELSE 3 END;\n\
                  END;\n\
                  SELECT pair();";
    let parts = parts_of(Dialect::Postgres, atomic);
    assert_eq!(parts.len(), 2, "{parts:#?}");
    assert!(slices_match(atomic, &parts));
    assert_eq!(parts[0].verb, "CREATE");
    assert!(parts[0].sql.ends_with("END"), "{}", parts[0].sql);
    assert_eq!(parts[1].sql, "SELECT pair()");

    // MySQL / MariaDB 的存储过程：语句体里 IF、CASE、LOOP、WHILE、REPEAT 各自由 END … 收尾，
    // 整体算一条高风险 DDL，后面的语句照常各自定位、各自定级
    let mysql = "CREATE PROCEDURE refresh_stats()\n\
                 BEGIN\n\
                 \x20 DECLARE done INT DEFAULT 0;\n\
                 \x20 IF done THEN SET done = 1; ELSEIF done = 0 THEN SET done = 2; END IF;\n\
                 \x20 CASE done WHEN 0 THEN SET done = 3; ELSE SET done = 4; END CASE;\n\
                 \x20 WHILE done < 10 DO SET done = done + 1; END WHILE;\n\
                 \x20 REPEAT SET done = done - 1; UNTIL done = 0 END REPEAT;\n\
                 \x20 lp: LOOP SET done = done + 1; IF done > 5 THEN LEAVE lp; END IF; END LOOP lp;\n\
                 END;\n\
                 CALL refresh_stats();\n\
                 UPDATE t SET a = 1 WHERE id = 1;";
    let parts = parts_of(Dialect::Mysql, mysql);
    assert_eq!(parts.len(), 3, "{parts:#?}");
    assert!(slices_match(mysql, &parts));
    assert!(parts[0].sql.starts_with("CREATE PROCEDURE"));
    assert!(parts[0].sql.ends_with("END"), "{}", parts[0].sql);
    assert_eq!(parts[0].level, Level::L2);
    assert_eq!(parts[0].refused, None);
    assert_eq!(parts[1].sql, "CALL refresh_stats()");
    assert_eq!(parts[1].verb, "CALL");
    assert_eq!(parts[1].level, Level::L2);
    assert_eq!(parts[2].sql, "UPDATE t SET a = 1 WHERE id = 1");
    assert_eq!(parts[2].level, Level::L1);

    // IF 也是 MySQL 的函数名：后面跟括号时不是控制结构，不会把语句体"撑开"
    let function = "CREATE FUNCTION sign_of(a INT) RETURNS INT DETERMINISTIC\n\
                    \x20 RETURN IF(a > 0, 1, IF(a < 0, -1, 0));\n\
                    SELECT sign_of(3);";
    let parts = parts_of(Dialect::Mysql, function);
    assert_eq!(parts.len(), 2, "{parts:#?}");
    assert!(slices_match(function, &parts));
    assert_eq!(parts[0].sql, "CREATE FUNCTION sign_of(a INT) RETURNS INT DETERMINISTIC\n  RETURN IF(a > 0, 1, IF(a < 0, -1, 0))");
    assert_eq!(parts[0].level, Level::L2);
    assert_eq!(parts[0].refused, None);
    assert_eq!(parts[1].sql, "SELECT sign_of(3)");
    assert_eq!(parts[1].level, Level::L0);
}

#[test]
fn a_transaction_begin_is_not_a_statement_body() {
    // 顶层的 BEGIN 是事务控制，不是语句体：后面的语句照常拆开
    let sql = "BEGIN;\nSELECT 1;\nCOMMIT;";
    let parts = parts_of(Dialect::Postgres, sql);
    assert_eq!(
        texts(Dialect::Postgres, sql),
        ["BEGIN", "SELECT 1", "COMMIT"]
    );
    assert!(slices_match(sql, &parts));
    // 括号里的 CASE … END 与分号也不影响边界
    let sql =
        "CREATE TABLE t (a int, ok int CHECK (CASE WHEN a > 0 THEN 1 ELSE 0 END = 1));\nSELECT 2;";
    let parts = parts_of(Dialect::Postgres, sql);
    assert_eq!(parts.len(), 2, "{parts:#?}");
    assert!(slices_match(sql, &parts));
}

#[test]
fn each_part_carries_its_own_verdict() {
    let sql = "SELECT 1;\nBEGIN;\nSET statement_timeout = 0;\nPRAGMA foreign_keys = OFF;\nEXPLAIN ANALYZE SELECT 1;\nSELECT 2;";
    let parts = parts_of(Dialect::Sqlite, sql);
    assert!(slices_match(sql, &parts));
    assert_eq!(parts.len(), 6, "{parts:#?}");
    assert_eq!(parts[0].level, Level::L0);
    assert_eq!(parts[1].level, Level::L3);
    assert!(
        parts[1]
            .refused
            .as_deref()
            .is_some_and(|reason| reason.contains("事务")),
        "{:?}",
        parts[1].refused
    );
    assert!(parts[2]
        .refused
        .as_deref()
        .is_some_and(|reason| reason.contains("会话参数")));
    assert!(parts[3]
        .refused
        .as_deref()
        .is_some_and(|reason| reason.contains("外键开关")));
    // EXPLAIN ANALYZE 会真的执行里面的语句：按内层语句分级，动词留给界面决定怎么展示
    assert_eq!(parts[4].verb, "EXPLAIN ANALYZE");
    assert_eq!(parts[4].level, Level::L1);
    assert_eq!(parts[5].sql, "SELECT 2");
    // 拆开之后每句单独定级，不再带"多语句脚本"的升级
    assert!(parts
        .iter()
        .all(|part| !part.reasons.iter().any(|reason| reason.contains("多语句"))));

    let sql = "SELECT pg_sleep(1);\nUPDATE t SET a = 1;\nDROP DATABASE shop;";
    let parts = parts_of(Dialect::Postgres, sql);
    assert_eq!(
        parts.iter().map(|part| part.level).collect::<Vec<_>>(),
        [Level::L3, Level::L2, Level::L3]
    );
    assert_eq!(parts[0].blacklisted.len(), 1);
    assert!(parts[0].reasons[0].contains("黑名单"));
    assert!(parts[1]
        .reasons
        .iter()
        .any(|reason| reason.contains("没有 WHERE")));
    assert!(parts[2]
        .reasons
        .iter()
        .any(|reason| reason.contains("数据库")));
}

#[test]
fn a_broken_statement_is_marked_and_the_others_are_still_located() {
    let sql = "SELEC 1;\nSELECT 2;\nUPDATE t SET";
    let parts = parts_of(Dialect::Postgres, sql);
    assert!(slices_match(sql, &parts));
    assert_eq!(parts.len(), 3, "{parts:#?}");
    assert!(parts[0]
        .refused
        .as_deref()
        .is_some_and(|reason| reason.contains("无法解析")));
    assert_eq!(parts[0].level, Level::L3);
    assert_eq!(parts[1].sql, "SELECT 2");
    assert_eq!(parts[1].level, Level::L0);
    assert!(parts[2].refused.is_some());

    // 连词元都分不出来：整段当成一句，结论是"无法解析"
    let parts = parts_of(Dialect::Postgres, "SELECT 'abc");
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].sql, "SELECT 'abc");
    assert!(parts[0].refused.is_some());
}

#[test]
fn oversized_input_is_left_whole_and_refused() {
    let long = format!("SELECT '{}'", "x".repeat(crate::sql::MAX_SQL_BYTES));
    let parts = parts_of(Dialect::Sqlite, &long);
    assert_eq!(parts.len(), 1);
    assert_eq!(
        (parts[0].start, parts[0].end),
        (0, long.encode_utf16().count())
    );
    assert!(parts[0]
        .refused
        .as_deref()
        .is_some_and(|reason| reason.contains("太长")));
}

#[test]
fn the_shape_of_the_wire_is_what_the_frontend_expects() {
    let parts = parts_of(Dialect::Postgres, "UPDATE t SET a = 1 WHERE id = 1;");
    let json = serde_json::to_value(&parts).unwrap();
    let first = json.as_array().unwrap().first().unwrap();
    for key in [
        "start",
        "end",
        "sql",
        "verb",
        "category",
        "level",
        "reasons",
        "tables",
        "isQuery",
        "refused",
        "hasCredentials",
        "placeholders",
    ] {
        assert!(first.get(key).is_some(), "缺 {key}：{first}");
    }
    assert_eq!(first["level"], "l1");
    assert_eq!(first["category"], "dml");
    assert!(first.get("shape").is_none(), "写语句的结构不发给前端");
}

#[test]
fn boundaries_that_disagree_with_the_parser_are_an_error_not_a_guess() {
    let script = analyze(Dialect::Postgres, "SELECT 1; SELECT 2");
    assert_eq!(script.statements.len(), 2);
    let stray = Part {
        start: 0,
        end: 8,
        analyzed: script.statements[0].clone(),
    };
    let err = reconcile(&script, vec![stray]).unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation);
    assert!(err.message.contains("拆开"), "{}", err.message);

    // 整段本身就解析失败时不受这个限制：逐片给出各自的结论
    let broken = analyze(Dialect::Postgres, "SELEC 1; SELECT 2");
    assert!(broken.refused().is_some());
    let parts = locate(Dialect::Postgres, "SELEC 1; SELECT 2").unwrap();
    assert_eq!(parts.len(), 2);
    assert!(reconcile(&broken, parts.clone()).is_ok());
    assert!(parts[0].refused.is_some());
    assert_eq!(parts[1].level, Level::L0);
}

#[test]
fn a_piece_holding_more_than_one_statement_is_refused() {
    // 拆分器要是把两句并成了一片，这一片不会被当成一句放行
    let glued = piece(Dialect::Postgres, "SELECT 1; SELECT 2");
    assert_eq!(glued.level, Level::L3);
    assert!(
        glued
            .refused
            .as_deref()
            .is_some_and(|reason| reason.contains("拆开")),
        "{:?}",
        glued.refused
    );
    assert_eq!(piece(Dialect::Postgres, "SELECT 1").level, Level::L0);
}
