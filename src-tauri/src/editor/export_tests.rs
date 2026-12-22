use super::*;
use rusqlite::Connection;

use crate::drivers::guard::RawColumn;

fn col(name: &str) -> RawColumn {
    RawColumn {
        name: name.to_string(),
        declared_type: String::new(),
    }
}

fn cell(kind: CellKind, value: Option<&str>) -> DbCell {
    DbCell {
        kind,
        value: value.map(str::to_string),
    }
}

/// 两种数据库、带特殊字符的结果：NULL、空字符串、引号、逗号、换行、NaN、JSON、二进制、超过 2^53 的整数。
fn sample() -> RawRows {
    RawRows {
        columns: ["id", "name", "note", "score", "ok", "data", "raw", "big"]
            .iter()
            .map(|name| col(name))
            .collect(),
        rows: vec![
            vec![
                cell(CellKind::Int, Some("1")),
                cell(CellKind::Text, Some("Ann")),
                cell(CellKind::Null, None),
                cell(CellKind::Float, Some("1.5")),
                cell(CellKind::Bool, Some("t")),
                cell(CellKind::Json, Some("{\"a\": 1}")),
                cell(CellKind::Bytes, Some("ff00")),
                cell(CellKind::Int, Some("12345678901234567890")),
            ],
            vec![
                cell(CellKind::Int, Some("2")),
                cell(CellKind::Text, Some("it's, \"quoted\"\n第二行")),
                cell(CellKind::Text, Some("")),
                cell(CellKind::Float, Some("NaN")),
                cell(CellKind::Bool, Some("f")),
                cell(CellKind::Json, Some("not json")),
                cell(CellKind::Bytes, None),
                cell(CellKind::Int, Some("-7")),
            ],
        ],
        truncated: false,
    }
}

#[test]
fn csv_follows_rfc_4180_and_keeps_null_apart_from_empty_string() {
    let text = render(ExportFormat::Csv, &sample(), None, Dialect::Sqlite, false).unwrap();
    let expected = concat!(
        "id,name,note,score,ok,data,raw,big\n",
        "1,Ann,,1.5,t,\"{\"\"a\"\": 1}\",ff00,12345678901234567890\n",
        "2,\"it's, \"\"quoted\"\"\n第二行\",\"\",NaN,f,not json,,-7\n",
    );
    assert_eq!(text, expected);
}

/// 往返之后从 SQLite 读出来的一行（id、name、note、score、ok、data、十六进制的 raw、big）。
type ReadBack = (String, String, String, String, i64, String, String, String);

/// 照 CSV 的规则把文本读回来：带引号的字段里可以有逗号、两个一排的引号和换行。
fn parse_csv(text: &str) -> Vec<Vec<Option<String>>> {
    let mut rows = Vec::new();
    let mut row: Vec<Option<String>> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match (quoted, ch) {
            (false, ',') => row.push(Some(std::mem::take(&mut field))),
            (false, '\n') => {
                row.push(Some(std::mem::take(&mut field)));
                rows.push(std::mem::take(&mut row));
            }
            (true, '"') if chars.peek() == Some(&'"') => {
                chars.next();
                field.push('"');
            }
            (true, '"') => quoted = false,
            (false, '"') => quoted = true,
            _ => field.push(ch),
        }
    }
    assert!(row.is_empty() && field.is_empty(), "CSV 应当以换行结尾");
    rows
}

#[test]
fn csv_round_trips_tricky_values() {
    let rows = sample();
    let text = render(ExportFormat::Csv, &rows, None, Dialect::Sqlite, false).unwrap();
    let back = parse_csv(&text);
    assert_eq!(back.len(), 3);
    assert_eq!(
        back[0],
        ["id", "name", "note", "score", "ok", "data", "raw", "big"]
            .map(|n| Some(n.to_string()))
            .to_vec()
    );
    assert_eq!(back[1][1].as_deref(), Some("Ann"));
    // 第二行的名字带逗号、引号、换行
    assert_eq!(back[2][1].as_deref(), Some("it's, \"quoted\"\n第二行"));
    assert_eq!(back[1][2].as_deref(), Some(""));
    assert_eq!(back[2][3].as_deref(), Some("NaN"));
    // NULL 与空字符串在文件里的写法不同：前者是空的字段，后者是 ""
    assert!(
        text.contains("\n2,\"it's, \"\"quoted\"\"\n第二行\",\"\",NaN,"),
        "{text}"
    );
    assert!(text.contains("Ann,,1.5"), "{text}");
    // 只有表头的结果
    let empty = RawRows {
        columns: vec![col("a"), col("b")],
        rows: Vec::new(),
        truncated: false,
    };
    assert_eq!(
        render(ExportFormat::Csv, &empty, None, Dialect::Sqlite, false).unwrap(),
        "a,b\n"
    );
}

#[test]
fn json_uses_native_types_where_they_are_exact() {
    let text = render(ExportFormat::Json, &sample(), None, Dialect::Sqlite, false).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    let rows = value.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], 1);
    assert_eq!(rows[0]["name"], "Ann");
    assert!(rows[0]["note"].is_null());
    assert_eq!(rows[0]["score"], 1.5);
    assert_eq!(rows[0]["ok"], true);
    assert_eq!(rows[0]["data"], serde_json::json!({ "a": 1 }));
    assert_eq!(rows[0]["raw"], "ff00");
    assert_eq!(rows[1]["name"], "it's, \"quoted\"\n第二行");
    assert_eq!(rows[1]["note"], "");
    assert_eq!(rows[1]["score"], "NaN");
    assert_eq!(rows[1]["ok"], false);
    assert_eq!(rows[1]["data"], "not json");
    assert!(rows[1]["raw"].is_null());
    assert_eq!(rows[1]["big"], -7);
    // 超过 2^53 的整数写成数字而不是字符串：文本原样，不经过浮点
    assert!(text.contains("\"big\":12345678901234567890"), "{text}");
    assert!(
        text.starts_with("[\n{") && text.ends_with("}\n]\n"),
        "{text}"
    );
    assert_eq!(
        render(
            ExportFormat::Json,
            &RawRows::default(),
            None,
            Dialect::Sqlite,
            false
        )
        .unwrap(),
        "[\n]\n"
    );
}

#[test]
fn numbers_are_written_as_json_numbers_only_when_the_text_is_one() {
    for good in [
        "0",
        "1",
        "-1",
        "123456789012345678901234567890",
        "0.50",
        "-12.5e-3",
        "1E+10",
        "1e3",
    ] {
        assert!(looks_like_number(good), "{good} 应当是数字");
        let text = json_value(&cell(CellKind::Numeric, Some(good)));
        serde_json::from_str::<serde_json::Value>(&text)
            .unwrap_or_else(|err| panic!("{good} → {text}：{err}"));
    }
    for bad in [
        "",
        "007",
        ".5",
        "1.",
        "1e",
        "1.2.3",
        "+1",
        "1 ",
        "NaN",
        "Infinity",
        "-Infinity",
        "0x10",
        "1,5",
    ] {
        assert!(!looks_like_number(bad), "{bad} 不该是数字");
        let text = json_value(&cell(CellKind::Numeric, Some(bad)));
        assert!(text.starts_with('"'), "{bad} → {text}");
    }
}

#[test]
fn sql_export_runs_as_plain_inserts_and_reproduces_the_rows() {
    let rows = sample();
    // SQLite：把导出的脚本交给另一条 SQLite 连接执行，读出来的值与结果逐格相同
    let script = render(
        ExportFormat::Sql,
        &rows,
        Some("archive"),
        Dialect::Sqlite,
        false,
    )
    .unwrap();
    assert!(
        script.starts_with("-- 由 DBHarbor 导出：2 行，8 列\n"),
        "{script}"
    );
    assert!(script.contains("INSERT INTO \"archive\" (\"id\", \"name\", \"note\", \"score\", \"ok\", \"data\", \"raw\", \"big\") VALUES (1, 'Ann', NULL, 1.5, 1, '{\"a\": 1}', X'ff00', 12345678901234567890);"), "{script}");
    assert!(
        script.contains(
            "VALUES (2, 'it''s, \"quoted\"\n第二行', '', 'NaN', 0, 'not json', NULL, -7);"
        ),
        "{script}"
    );
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE archive (id INTEGER, name TEXT, note TEXT, score REAL, ok INTEGER, data TEXT, raw BLOB, big TEXT);
         INSERT INTO archive VALUES (0, 'old', 'old', 0, 0, 'old', x'00', 'old');",
    )
    .unwrap();
    conn.execute_batch(&script).unwrap();
    let mut stmt = conn.prepare("SELECT id, name, note, CAST(score AS TEXT), ok, data, hex(raw), big FROM archive ORDER BY rowid DESC LIMIT 2").unwrap();
    let back: Vec<ReadBack> = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?.to_string(),
                row.get(1)?,
                row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
            ))
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    // // NaN 在 SQLite 里存不进 REAL 列（落成文本），这里只比较读得出来的列
    assert_eq!(back[0].0, "2");
    assert_eq!(back[0].1, "it's, \"quoted\"\n第二行");
    assert_eq!(back[0].2, "");
    assert_eq!(back[0].4, 0);
    assert_eq!(back[0].5, "not json");
    assert_eq!(back[0].6, "");
    assert_eq!(back[0].7, "-7");
    assert_eq!(back[1].0, "1");
    assert_eq!(back[1].1, "Ann");
    assert_eq!(back[1].3, "1.5");
    assert_eq!(back[1].4, 1);
    assert_eq!(back[1].5, "{\"a\": 1}");
    assert_eq!(back[1].6, "FF00");
    // 12345678901234567890 超过了 64 位整数：SQLite 自己存不下（会落成浮点数），所以不在往返里比它；
    // 脚本里的字面量是原样的十进制文本，上面逐字断言过
    assert_eq!(back[1].7.parse::<f64>().unwrap(), 1.2345678901234567e19);
}

#[test]
fn sql_literals_follow_each_dialect() {
    let rows = RawRows {
        columns: vec![col("t"), col("b"), col("raw"), col("path")],
        rows: vec![vec![
            cell(CellKind::Text, Some("x")),
            cell(CellKind::Bool, Some("true")),
            cell(CellKind::Bytes, Some("0AFF")),
            cell(CellKind::Text, Some("C:\\new")),
        ]],
        truncated: false,
    };
    let pg = render(
        ExportFormat::Sql,
        &rows,
        Some("public.orders"),
        Dialect::Postgres,
        false,
    )
    .unwrap();
    assert!(pg.contains("INSERT INTO \"public\".\"orders\" (\"t\", \"b\", \"raw\", \"path\") VALUES ('x', TRUE, '\\x0aff'::bytea, 'C:\\new');"), "{pg}");
    let mysql = render(
        ExportFormat::Sql,
        &rows,
        Some("shop.orders"),
        Dialect::Mysql,
        false,
    )
    .unwrap();
    assert!(mysql.contains("INSERT INTO `shop`.`orders` (`t`, `b`, `raw`, `path`) VALUES ('x', 1, X'0aff', 'C:\\\\new');"), "{mysql}");
    let sqlite = render(
        ExportFormat::Sql,
        &rows,
        Some("orders"),
        Dialect::Sqlite,
        true,
    )
    .unwrap();
    assert!(sqlite.contains("-- 结果超过了查询行数上限"), "{sqlite}");
    assert!(sqlite.contains("INSERT INTO \"orders\" (\"t\", \"b\", \"raw\", \"path\") VALUES ('x', 1, X'0aff', 'C:\\new');"), "{sqlite}");
    // 古怪的值不让导出失败：按字符串写出
    let odd = RawRows {
        columns: vec![col("n")],
        rows: vec![vec![cell(CellKind::Int, Some("not a number"))]],
        truncated: false,
    };
    assert!(
        render(ExportFormat::Sql, &odd, Some("t"), Dialect::Sqlite, false)
            .unwrap()
            .contains("VALUES ('not a number');")
    );

    // 没写表名、表名太长：导不出 SQL
    assert_eq!(
        render(ExportFormat::Sql, &rows, None, Dialect::Sqlite, false)
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );
    assert_eq!(
        render(ExportFormat::Sql, &rows, Some("  "), Dialect::Sqlite, false)
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );
    assert!(render(
        ExportFormat::Sql,
        &rows,
        Some(&"t".repeat(MAX_TABLE_CHARS + 1)),
        Dialect::Sqlite,
        false
    )
    .is_err());
    // 表名里的引号被转义，不会拼出别的标识符
    let sneaky = render(
        ExportFormat::Sql,
        &rows,
        Some("a\"; DROP TABLE x; --"),
        Dialect::Sqlite,
        false,
    )
    .unwrap();
    assert!(
        sneaky.starts_with(
            "-- 由 DBHarbor 导出：1 行，4 列\nINSERT INTO \"a\"\"; DROP TABLE x; --\" (\"t\""
        ),
        "{sneaky}"
    );
}

#[test]
fn files_are_written_whole_or_not_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out").join("result.csv");
    // 所在的文件夹不存在：报错，不替用户建文件夹
    assert_eq!(
        check_target(path.to_str().unwrap(), false)
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );
    std::fs::create_dir(dir.path().join("out")).unwrap();

    let target = check_target(path.to_str().unwrap(), false).unwrap();
    assert_eq!(write_atomically(&target, "a,b\n1,2\n").unwrap(), 8);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "a,b\n1,2\n");
    assert_eq!(
        std::fs::read_dir(dir.path().join("out")).unwrap().count(),
        1,
        "不留临时文件"
    );

    // 已经有同名文件：不声明覆盖就被拒绝，文件原样；声明了才替换
    assert!(check_target(path.to_str().unwrap(), false)
        .unwrap_err()
        .message
        .contains("同名文件"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "a,b\n1,2\n");
    let target = check_target(path.to_str().unwrap(), true).unwrap();
    write_atomically(&target, "x").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "x");
    assert_eq!(
        std::fs::read_dir(dir.path().join("out")).unwrap().count(),
        1
    );
}

#[test]
fn the_target_is_validated() {
    let dir = tempfile::tempdir().unwrap();
    let dir_text = dir.path().to_str().unwrap();
    for bad in ["", "   ", "result.csv", "relative/to/here.csv"] {
        assert_eq!(
            check_target(bad, true).unwrap_err().code,
            ErrorCode::Validation,
            "{bad:?}"
        );
    }
    assert!(check_target(dir_text, false)
        .unwrap_err()
        .message
        .contains("文件夹"));
    let missing = dir.path().join("missing").join("result.csv");
    assert!(check_target(missing.to_str().unwrap(), true)
        .unwrap_err()
        .message
        .contains("不存在"));
    let good = check_target(&format!("{dir_text}/结果 (1).csv"), false).unwrap();
    assert_eq!(good, dir.path().join("结果 (1).csv"));
    // 前后的空白不算路径的一部分
    assert_eq!(
        check_target(&format!("  {dir_text}/a.csv \n"), false).unwrap(),
        dir.path().join("a.csv")
    );
}

/// 解析测试生成的 ZIP 文件并校验每个条目的 CRC-32 与 Deflate 解压内容（零外部 crate 独立验证）。
fn read_and_verify_zip(bytes: &[u8]) -> std::collections::HashMap<String, String> {
    use flate2::{read::DeflateDecoder, Crc};
    use std::io::Read;

    assert!(bytes.len() >= 22, "ZIP 太短");
    let eocd_pos = bytes
        .windows(4)
        .rposition(|w| w == 0x0605_4b50u32.to_le_bytes())
        .expect("找不到 ZIP EOCD");
    let count = u16::from_le_bytes([bytes[eocd_pos + 10], bytes[eocd_pos + 11]]) as usize;
    let cd_size =
        u32::from_le_bytes(bytes[eocd_pos + 12..eocd_pos + 16].try_into().unwrap()) as usize;
    let cd_offset =
        u32::from_le_bytes(bytes[eocd_pos + 16..eocd_pos + 20].try_into().unwrap()) as usize;
    assert_eq!(
        cd_offset + cd_size,
        eocd_pos,
        "中央目录大小与 EOCD 偏移一致"
    );

    let mut out = std::collections::HashMap::new();
    let mut pos = cd_offset;
    for _ in 0..count {
        assert_eq!(&bytes[pos..pos + 4], &0x0201_4b50u32.to_le_bytes());
        let method = u16::from_le_bytes([bytes[pos + 10], bytes[pos + 11]]);
        assert_eq!(method, 8, "应使用 Deflate 压缩");
        let crc_expected = u32::from_le_bytes(bytes[pos + 16..pos + 20].try_into().unwrap());
        let comp_size = u32::from_le_bytes(bytes[pos + 20..pos + 24].try_into().unwrap()) as usize;
        let uncomp_size =
            u32::from_le_bytes(bytes[pos + 24..pos + 28].try_into().unwrap()) as usize;
        let name_len = u16::from_le_bytes([bytes[pos + 28], bytes[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([bytes[pos + 30], bytes[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([bytes[pos + 32], bytes[pos + 33]]) as usize;
        let local_off = u32::from_le_bytes(bytes[pos + 42..pos + 46].try_into().unwrap()) as usize;
        let name = std::str::from_utf8(&bytes[pos + 46..pos + 46 + name_len])
            .unwrap()
            .to_string();
        pos += 46 + name_len + extra_len + comment_len;

        // 核对本地文件头回填的 CRC 与大小
        assert_eq!(
            &bytes[local_off..local_off + 4],
            &0x0403_4b50u32.to_le_bytes()
        );
        let l_crc = u32::from_le_bytes(bytes[local_off + 14..local_off + 18].try_into().unwrap());
        let l_comp =
            u32::from_le_bytes(bytes[local_off + 18..local_off + 22].try_into().unwrap()) as usize;
        let l_uncomp =
            u32::from_le_bytes(bytes[local_off + 22..local_off + 26].try_into().unwrap()) as usize;
        let l_name_len =
            u16::from_le_bytes([bytes[local_off + 26], bytes[local_off + 27]]) as usize;
        let l_extra_len =
            u16::from_le_bytes([bytes[local_off + 28], bytes[local_off + 29]]) as usize;
        assert_eq!(
            (l_crc, l_comp, l_uncomp),
            (crc_expected, comp_size, uncomp_size)
        );

        let data_start = local_off + 30 + l_name_len + l_extra_len;
        let compressed = &bytes[data_start..data_start + comp_size];
        let mut decoder = DeflateDecoder::new(compressed);
        let mut plain = Vec::new();
        decoder.read_to_end(&mut plain).unwrap();
        assert_eq!(plain.len(), uncomp_size);
        let mut crc = Crc::new();
        crc.update(&plain);
        assert_eq!(crc.sum(), crc_expected, "条目 {name} CRC-32 必须一致");
        out.insert(name, String::from_utf8(plain).unwrap());
    }
    assert_eq!(pos, eocd_pos);
    out
}

#[test]
fn ndjson_and_csv_options_work_faithfully() {
    let text = render(
        ExportFormat::Ndjson,
        &sample(),
        None,
        Dialect::Sqlite,
        false,
    )
    .unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    let r0: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    let r1: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(r0["id"], 1);
    assert!(r0["note"].is_null());
    assert_eq!(r0["data"], serde_json::json!({ "a": 1 }));
    assert!(lines[0].contains("\"big\":12345678901234567890"));
    assert_eq!(r1["note"], "");
    assert_eq!(r1["ok"], false);
    assert_eq!(
        render(
            ExportFormat::Ndjson,
            &RawRows::default(),
            None,
            Dialect::Sqlite,
            false
        )
        .unwrap(),
        ""
    );

    // 自定义分隔符 + 去掉表头
    let tsv = render_with_options(
        ExportFormat::Csv,
        &sample(),
        None,
        Dialect::Sqlite,
        false,
        false,
        '\t',
    )
    .unwrap();
    assert!(tsv.starts_with("1\tAnn\t\t1.5\tt\t"), "{tsv}");
    assert_eq!(parse_delimiter(Some("tab")).unwrap(), '\t');
    assert_eq!(parse_delimiter(Some(";")).unwrap(), ';');
    assert_eq!(parse_delimiter(Some("|")).unwrap(), '|');
    assert_eq!(
        parse_delimiter(Some("x")).unwrap_err().code,
        ErrorCode::Validation
    );
}

#[test]
fn xlsx_helpers_cover_col_refs_sheet_names_and_excel_number_bounds() {
    use super::super::xlsx::{
        escape_ooxml_text, excel_col_ref, fits_excel_number, sanitize_sheet_name,
    };

    assert_eq!(excel_col_ref(0), "A");
    assert_eq!(excel_col_ref(25), "Z");
    assert_eq!(excel_col_ref(26), "AA");
    assert_eq!(excel_col_ref(701), "ZZ");
    assert_eq!(excel_col_ref(702), "AAA");
    assert_eq!(excel_col_ref(16_383), "XFD");

    assert_eq!(sanitize_sheet_name("orders"), "orders");
    assert_eq!(sanitize_sheet_name("History"), "Sheet1");
    assert_eq!(sanitize_sheet_name("'a:b\\c/d?e*f[g]h'"), "abcdefgh");
    assert_eq!(sanitize_sheet_name("' ' 'a' ' '"), "a");
    assert_eq!(
        sanitize_sheet_name(&format!("{}' 'b", "a".repeat(29))),
        "a".repeat(29)
    );
    assert_eq!(sanitize_sheet_name("ok\u{FFFE}\u{FFFF}"), "ok");
    assert_eq!(sanitize_sheet_name("   "), "Sheet1");
    let long = "表".repeat(40);
    assert_eq!(sanitize_sheet_name(&long).encode_utf16().count(), 31);

    // 15 位有效数字以内走数值，16 位及以上（雪花 ID / 高精度小数）、非规格化小数、超大指数零走文本
    assert!(fits_excel_number("0"));
    assert!(fits_excel_number("0.00"));
    assert!(fits_excel_number("123456789012345"));
    assert!(fits_excel_number("-12.50"));
    assert!(!fits_excel_number("1234567890123456"));
    assert!(!fits_excel_number("12345678901234567890"));
    assert!(!fits_excel_number("1e400"));
    assert!(!fits_excel_number("1e-400"));
    assert!(!fits_excel_number("1e-320"));
    assert!(!fits_excel_number("0e9999999999"));
    assert!(!fits_excel_number("NaN"));

    // XML 1.0 + OOXML ST_Xstring 转义：控制字符与字面 _x000A_ 不混淆
    assert_eq!(
        escape_ooxml_text("a&b<c>d\"e'f\x00\x07\r\n_x000A_"),
        "a&amp;b&lt;c&gt;d&quot;e&apos;f_x0000__x0007_\n_x005F_x000A_"
    );
}

#[test]
fn xlsx_export_writes_valid_ooxml_zip_preserving_precision_nulls_and_truncation_warning() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("report.xlsx");
    let mut rows = sample();
    let huge = "x".repeat(MAX_XLSX_CELL_UTF16 + 50);
    rows.rows.push(vec![
        cell(CellKind::Int, Some("123456789012345")),
        cell(CellKind::Text, Some(&huge)),
        cell(CellKind::Text, Some("ctrl:\x00\x0B_x000A_")),
        cell(CellKind::Numeric, Some("12345678901234567.89")),
        cell(CellKind::Bool, Some("true")),
        cell(CellKind::Text, Some("=SUM(A1:A2)")),
        cell(CellKind::Null, None),
        cell(CellKind::Text, Some("")),
    ]);

    let req = ExportRequest {
        path: out.to_string_lossy().into_owned(),
        format: ExportFormat::Xlsx,
        table: None,
        connection_id: None,
        overwrite: false,
        truncated: false,
        include_header: true,
        delimiter: None,
        sheet_name: Some("shop/orders:2026".to_string()),
    };
    let report = export_raw_rows_to_file(&req, &rows, Dialect::Sqlite, None).unwrap();
    assert_eq!(report.rows, 3);
    assert_eq!(report.columns, 8);
    assert!(report.bytes > 0);
    assert_eq!(report.warnings.len(), 1, "超长单元格应上报截断警告");
    assert!(report.warnings[0].contains("1 个单元格"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&out).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    let entries = read_and_verify_zip(&fs::read(&out).unwrap());
    for name in [
        "[Content_Types].xml",
        "_rels/.rels",
        "xl/workbook.xml",
        "xl/_rels/workbook.xml.rels",
        "xl/styles.xml",
        "xl/worksheets/sheet1.xml",
    ] {
        assert!(entries.contains_key(name), "缺少 OOXML 条目 {name}");
    }
    assert!(entries["xl/workbook.xml"].contains(r#"name="shoporders2026""#));
    let sheet = &entries["xl/worksheets/sheet1.xml"];
    // 表头冻结窗格 + 粗体样式 s="1"
    assert!(sheet.contains(r#"state="frozen""#));
    assert!(sheet
        .contains(r#"<c r="A1" s="1" t="inlineStr"><is><t xml:space="preserve">id</t></is></c>"#));
    // 第 1 行数据（Excel 行 2）：id=1 数值、note=NULL 省略 C2、ok=t 布尔 1、big=20 位整数改 inlineStr 保精度
    assert!(sheet.contains(r#"<c r="A2" t="n"><v>1</v></c>"#));
    assert!(
        !sheet.contains(r#"<c r="C2""#),
        "NULL 单元格应省略：{sheet}"
    );
    assert!(sheet.contains(r#"<c r="E2" t="b"><v>1</v></c>"#));
    assert!(sheet.contains(
        r#"<c r="H2" t="inlineStr"><is><t xml:space="preserve">12345678901234567890</t></is></c>"#
    ));
    // 第 2 行数据（Excel 行 3）：note="" 显式空 inlineStr、score=NaN 写 inlineStr
    assert!(sheet.contains(r#"<c r="C3" t="inlineStr"><is><t xml:space="preserve"></t></is></c>"#));
    assert!(
        sheet.contains(r#"<c r="D3" t="inlineStr"><is><t xml:space="preserve">NaN</t></is></c>"#)
    );
    // 第 3 行数据（Excel 行 4）：15 位整数写数值、19 位高精度小数写 inlineStr、控制字符与 _x000A_ 正确转义、公式前缀写 inlineStr 不执行
    assert!(sheet.contains(r#"<c r="A4" t="n"><v>123456789012345</v></c>"#));
    assert!(sheet.contains(r#"<c r="C4" t="inlineStr"><is><t xml:space="preserve">ctrl:_x0000__x000B__x005F_x000A_</t></is></c>"#));
    assert!(sheet.contains(
        r#"<c r="D4" t="inlineStr"><is><t xml:space="preserve">12345678901234567.89</t></is></c>"#
    ));
    assert!(sheet.contains(
        r#"<c r="F4" t="inlineStr"><is><t xml:space="preserve">=SUM(A1:A2)</t></is></c>"#
    ));
}

#[test]
fn target_validation_blocks_control_chars_trailing_slash_and_sqlite_self_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("live.db");
    fs::write(&src, b"sqlite").unwrap();

    assert_eq!(
        check_target_with_source(
            &format!("{}/bad\nname.csv", dir.path().display()),
            false,
            None
        )
        .unwrap_err()
        .code,
        ErrorCode::Validation
    );
    assert_eq!(
        check_target_with_source(&format!("{}/sub/", dir.path().display()), true, None)
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );
    assert_eq!(
        check_target_with_source(&src.to_string_lossy(), true, Some(&src))
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );
    assert_eq!(
        check_target_with_source(&format!("{}-wal", src.to_string_lossy()), true, Some(&src))
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );
    #[cfg(any(target_os = "macos", windows))]
    {
        let upper_wal = dir.path().join("LIVE.DB-WAL");
        assert_eq!(
            check_target_with_source(&upper_wal.to_string_lossy(), true, Some(&src))
                .unwrap_err()
                .code,
            ErrorCode::Validation
        );
    }
}

/// 钉住线上 JSON 枚举与与浏览器预览替身（`scripts/check-mock-parity.mjs`）共享的对账样例。
#[test]
fn wire_format_and_parity_samples_for_export() {
    for (variant, expected) in [
        (ExportFormat::Csv, "csv"),
        (ExportFormat::Json, "json"),
        (ExportFormat::Ndjson, "ndjson"),
        (ExportFormat::Sql, "sql"),
        (ExportFormat::Xlsx, "xlsx"),
    ] {
        let v = serde_json::to_value(variant).unwrap();
        assert_eq!(v, expected);
        let back: ExportFormat = serde_json::from_value(v).unwrap();
        assert_eq!(back, variant);
    }

    let req = TableExportRequest {
        connection_id: "c1".to_string(),
        table: "public.orders".to_string(),
        path: "/tmp/orders.xlsx".to_string(),
        format: ExportFormat::Xlsx,
        columns: vec!["id".to_string(), "name".to_string()],
        include_header: true,
        delimiter: None,
        overwrite: false,
    };
    let json = serde_json::to_value(&req).unwrap();
    assert_eq!(json["connectionId"], "c1");
    assert_eq!(json["format"], "xlsx");
    assert_eq!(json["includeHeader"], true);

    // 共享校验文案与渲染结果对账（审核回归 #2 / #4 / #8 / #9 / #11）
    assert_eq!(
        parse_delimiter(Some("x")).unwrap_err().message,
        "不支持的 CSV 分隔符「x」，仅支持逗号（,）、制表符（Tab）、分号（;）或竖线（|）"
    );
    let avail = vec!["id".to_string(), "name".to_string()];
    assert_eq!(
        resolve_selected_columns(&avail, &["id".to_string(), "id".to_string()])
            .unwrap_err()
            .message,
        "导出列清单里重复选择了列「id」"
    );
    assert_eq!(
        resolve_selected_columns(&avail, &["missing".to_string()])
            .unwrap_err()
            .message,
        "表中不存在要导出的列「missing」"
    );

    // 审核回归 #2：Bytes 含单引号注入必须回退字符串转义，绝不原样插入 X'...' / '\x...'::bytea
    let evil_bytes = RawRows {
        columns: vec![col("id"), col("raw")],
        rows: vec![vec![
            cell(CellKind::Int, Some("+1")),
            cell(CellKind::Bytes, Some("'); DROP TABLE users; --")),
        ]],
        truncated: false,
    };
    let pg_sql = render(
        ExportFormat::Sql,
        &evil_bytes,
        Some("public.t"),
        Dialect::Postgres,
        false,
    )
    .unwrap();
    assert!(
        pg_sql.contains("VALUES ('+1', '''); DROP TABLE users; --');"),
        "Bytes 注入与 +1 整数必须安全转义：{pg_sql}"
    );
    let my_sql = render(
        ExportFormat::Sql,
        &evil_bytes,
        Some("shop.t"),
        Dialect::Mysql,
        false,
    )
    .unwrap();
    assert!(
        my_sql.contains("VALUES ('+1', '''); DROP TABLE users; --');"),
        "{my_sql}"
    );
    // 审核回归 #8：JSON / NDJSON 中 +1 与 007 必须按字符串写出，生成严格合法的 RFC 8259 JSON
    let odd_int = RawRows {
        columns: vec![col("a"), col("b"), col("big")],
        rows: vec![vec![
            cell(CellKind::Int, Some("+1")),
            cell(CellKind::Int, Some("007")),
            cell(CellKind::Int, Some("12345678901234567890")),
        ]],
        truncated: false,
    };
    let nd = render(ExportFormat::Ndjson, &odd_int, None, Dialect::Sqlite, false).unwrap();
    assert_eq!(
        nd,
        "{\"a\":\"+1\",\"b\":\"007\",\"big\":12345678901234567890}\n"
    );
    let parsed_nd: serde_json::Value = serde_json::from_str(nd.trim()).unwrap();
    assert_eq!(parsed_nd["a"], "+1");
    assert_eq!(parsed_nd["b"], "007");

    // 审核回归 #9：validate_sql_table 拒绝控制字符、空分段、三段点号
    for bad_tbl in ["t\n--", ".orders", "public.", "a..b", "a.b.c"] {
        assert_eq!(
            render(
                ExportFormat::Sql,
                &odd_int,
                Some(bad_tbl),
                Dialect::Postgres,
                false
            )
            .unwrap_err()
            .code,
            ErrorCode::Validation,
            "{bad_tbl:?} 应被拒绝"
        );
    }

    // 审核回归 #11：0 列空表且 include_header=true 时不写出冻结第 1 行窗格
    let dir = tempfile::tempdir().unwrap();
    let empty_xlsx = dir.path().join("empty.xlsx");
    let empty_req = ExportRequest {
        path: empty_xlsx.to_string_lossy().into_owned(),
        format: ExportFormat::Xlsx,
        table: None,
        connection_id: None,
        overwrite: false,
        truncated: false,
        include_header: true,
        delimiter: None,
        sheet_name: None,
    };
    export_raw_rows_to_file(&empty_req, &RawRows::default(), Dialect::Sqlite, None).unwrap();
    let empty_entries = read_and_verify_zip(&fs::read(&empty_xlsx).unwrap());
    assert!(
        !empty_entries["xl/worksheets/sheet1.xml"].contains("frozen"),
        "0 列空表不应冻结第 1 行"
    );
}

#[tokio::test]
async fn table_export_streams_tables_and_views_across_engines() {
    use crate::{
        drivers::{
            endpoint::{ServerTarget, SslMode, SslSettings},
            guard::{Affect, InsertCapture, TxPlan, TxStep, WriteStep},
        },
        vault::{ConnectionInput, ConnectionSecrets, MemorySecrets, SettingsService},
    };
    use std::sync::Arc;

    let sql_plan = |dialect: Dialect, stmts: Vec<String>| -> Arc<TxPlan> {
        let mut plan = TxPlan::new("测试", dialect);
        plan.push(TxStep::Barrier);
        for sql in stmts {
            plan.push(TxStep::Write(WriteStep {
                sql,
                params: Vec::new(),
                expect_affected: Affect::Any,
                insert: InsertCapture::Given,
            }));
        }
        plan.push(TxStep::Barrier);
        Arc::new(plan)
    };

    let dir = tempfile::tempdir().unwrap();
    let settings = Arc::new(SettingsService::new(dir.path().join("config")));
    let connections = Arc::new(ConnectionService::new(
        dir.path().join("config"),
        Box::new(MemorySecrets::new()),
        Arc::clone(&settings),
    ));

    // 1. SQLite（只读连接！验证整表 + 视图流式导出 5 种格式 + 列子集 + 禁覆盖源库）
    let src_db = dir.path().join("export_src.db");
    crate::drivers::sqlite::create_file(&src_db).unwrap();
    {
        let conn = Connection::open(&src_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE orders (id INTEGER PRIMARY KEY, item TEXT NOT NULL, note TEXT, big TEXT);
             INSERT INTO orders VALUES
               (1, '拿铁', NULL, '1234567890123456789'),
               (2, '美式, \"大杯\"', '', '42');
             CREATE VIEW orders_view AS SELECT id, item FROM orders WHERE id >= 1;",
        )
        .unwrap();
    }
    let sq = connections
        .save(
            ConnectionInput {
                id: None,
                name: "只读导出库".to_string(),
                color: None,
                favorite: false,
                read_only: true,
                target: ConnectionTarget::Sqlite {
                    path: src_db.to_string_lossy().into_owned(),
                },
            },
            None,
        )
        .unwrap();
    connections.connect(&sq.id).await.unwrap();

    // 覆盖源 SQLite 库自身必须被拒
    let self_err = export_table_streaming(
        &connections,
        TableExportRequest {
            connection_id: sq.id.clone(),
            table: "orders".to_string(),
            path: src_db.to_string_lossy().into_owned(),
            format: ExportFormat::Csv,
            columns: Vec::new(),
            include_header: true,
            delimiter: None,
            overwrite: true,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(self_err.code, ErrorCode::Validation);

    // 整表导出为 TSV（列子集逆序：item, id）
    let tsv_out = dir.path().join("orders.tsv");
    let tsv_rep = export_table_streaming(
        &connections,
        TableExportRequest {
            connection_id: sq.id.clone(),
            table: "orders".to_string(),
            path: tsv_out.to_string_lossy().into_owned(),
            format: ExportFormat::Csv,
            columns: vec!["item".to_string(), "id".to_string()],
            include_header: true,
            delimiter: Some("\t".to_string()),
            overwrite: false,
        },
    )
    .await
    .unwrap();
    assert_eq!((tsv_rep.rows, tsv_rep.columns), (2, 2));
    assert_eq!(
        fs::read_to_string(&tsv_out).unwrap(),
        "item\tid\n拿铁\t1\n\"美式, \"\"大杯\"\"\"\t2\n"
    );

    // 整表导出为 NDJSON
    let nd_out = dir.path().join("orders.ndjson");
    let nd_rep = export_table_streaming(
        &connections,
        TableExportRequest {
            connection_id: sq.id.clone(),
            table: "orders".to_string(),
            path: nd_out.to_string_lossy().into_owned(),
            format: ExportFormat::Ndjson,
            columns: Vec::new(),
            include_header: true,
            delimiter: None,
            overwrite: false,
        },
    )
    .await
    .unwrap();
    assert_eq!((nd_rep.rows, nd_rep.columns), (2, 4));
    let nd_lines: Vec<serde_json::Value> = fs::read_to_string(&nd_out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(nd_lines.len(), 2);
    assert!(nd_lines[0]["note"].is_null());
    assert_eq!(nd_lines[1]["note"], "");

    // 整表导出为 SQL 并在全新 SQLite 库里原样回放
    let sql_out = dir.path().join("orders.sql");
    let sql_rep = export_table_streaming(
        &connections,
        TableExportRequest {
            connection_id: sq.id.clone(),
            table: "orders".to_string(),
            path: sql_out.to_string_lossy().into_owned(),
            format: ExportFormat::Sql,
            columns: Vec::new(),
            include_header: true,
            delimiter: None,
            overwrite: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(sql_rep.rows, 2);
    let sql_text = fs::read_to_string(&sql_out).unwrap();
    assert!(sql_text.ends_with("-- 共导出 2 行\n"));
    let replay = Connection::open_in_memory().unwrap();
    replay
        .execute_batch("CREATE TABLE orders (id INTEGER PRIMARY KEY, item TEXT NOT NULL, note TEXT, big TEXT);")
        .unwrap();
    replay.execute_batch(&sql_text).unwrap();
    let count: i64 = replay
        .query_row("SELECT count(*) FROM orders", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 2);

    // 视图导出为 XLSX
    let xlsx_out = dir.path().join("orders_view.xlsx");
    let xlsx_rep = export_table_streaming(
        &connections,
        TableExportRequest {
            connection_id: sq.id.clone(),
            table: "orders_view".to_string(),
            path: xlsx_out.to_string_lossy().into_owned(),
            format: ExportFormat::Xlsx,
            columns: Vec::new(),
            include_header: true,
            delimiter: None,
            overwrite: false,
        },
    )
    .await
    .unwrap();
    assert_eq!((xlsx_rep.rows, xlsx_rep.columns), (2, 2));
    let entries = read_and_verify_zip(&fs::read(&xlsx_out).unwrap());
    assert!(entries["xl/workbook.xml"].contains(r#"name="orders_view""#));
    assert!(entries["xl/worksheets/sheet1.xml"].contains("拿铁"));

    // 2. Live PostgreSQL & MySQL 夹具整表流式导出（存在夹具时运行）
    if let Some(pg_fix) = crate::drivers::fixture::DbFixture::postgres() {
        let pg_conn = connections
            .save(
                ConnectionInput {
                    id: None,
                    name: "pg-export-fix".to_string(),
                    color: None,
                    favorite: false,
                    read_only: false,
                    target: ConnectionTarget::Postgres(ServerTarget {
                        host: pg_fix.host.clone(),
                        port: pg_fix.port,
                        user: pg_fix.user.clone(),
                        database: pg_fix.database.clone(),
                        ssl: SslSettings {
                            mode: SslMode::Disabled,
                            ca_file: None,
                        },
                        ssh: None,
                    }),
                },
                Some(ConnectionSecrets {
                    password: Some(Some(pg_fix.password.clone())),
                    ..ConnectionSecrets::default()
                }),
            )
            .unwrap();
        connections.connect(&pg_conn.id).await.unwrap();
        let pg_ro = connections
            .save(
                ConnectionInput {
                    id: None,
                    name: "pg-export-ro".to_string(),
                    color: None,
                    favorite: false,
                    read_only: true,
                    target: ConnectionTarget::Postgres(ServerTarget {
                        host: pg_fix.host.clone(),
                        port: pg_fix.port,
                        user: pg_fix.user.clone(),
                        database: pg_fix.database.clone(),
                        ssl: SslSettings {
                            mode: SslMode::Disabled,
                            ca_file: None,
                        },
                        ssh: None,
                    }),
                },
                Some(ConnectionSecrets {
                    password: Some(Some(pg_fix.password.clone())),
                    ..ConnectionSecrets::default()
                }),
            )
            .unwrap();
        connections.connect(&pg_ro.id).await.unwrap();

        let schema = format!("exp_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let session = connections.session(&pg_conn.id).unwrap();
        let _ = session
            .guarded_write(
                sql_plan(
                    Dialect::Postgres,
                    vec![
                        format!("CREATE SCHEMA {schema}"),
                        format!("CREATE TABLE {schema}.items (id BIGINT PRIMARY KEY, label TEXT, amount NUMERIC(12,2))"),
                        format!("INSERT INTO {schema}.items VALUES (123456789012345678, 'PG项', 99.50), (2, NULL, 0.00)"),
                    ],
                ),
                Arc::new(|_| Ok(())),
            )
            .await
            .unwrap();

        let pg_xlsx = dir.path().join("pg_items.xlsx");
        let rep = export_table_streaming(
            &connections,
            TableExportRequest {
                connection_id: pg_ro.id.clone(),
                table: format!("{schema}.items"),
                path: pg_xlsx.to_string_lossy().into_owned(),
                format: ExportFormat::Xlsx,
                columns: Vec::new(),
                include_header: true,
                delimiter: None,
                overwrite: false,
            },
        )
        .await
        .unwrap();
        assert_eq!((rep.rows, rep.columns), (2, 3));
        let zip_entries = read_and_verify_zip(&fs::read(&pg_xlsx).unwrap());
        let sheet = &zip_entries["xl/worksheets/sheet1.xml"];
        assert!(sheet.contains("PG项"));
        // 18 位 BIGINT 必须写成 inlineStr 防 Excel 丢精度
        assert!(sheet.contains(
            r#"t="inlineStr"><is><t xml:space="preserve">123456789012345678</t></is></c>"#
        ));

        let _ = session
            .guarded_write(
                sql_plan(
                    Dialect::Postgres,
                    vec![format!("DROP SCHEMA {schema} CASCADE")],
                ),
                Arc::new(|_| Ok(())),
            )
            .await;
    }

    if let Some(my_fix) = crate::drivers::fixture::DbFixture::mysql() {
        let my_conn = connections
            .save(
                ConnectionInput {
                    id: None,
                    name: "my-export-fix".to_string(),
                    color: None,
                    favorite: false,
                    read_only: false,
                    target: ConnectionTarget::Mysql(ServerTarget {
                        host: my_fix.host.clone(),
                        port: my_fix.port,
                        user: my_fix.user.clone(),
                        database: my_fix.database.clone(),
                        ssl: SslSettings {
                            mode: SslMode::Disabled,
                            ca_file: None,
                        },
                        ssh: None,
                    }),
                },
                Some(ConnectionSecrets {
                    password: Some(Some(my_fix.password.clone())),
                    ..ConnectionSecrets::default()
                }),
            )
            .unwrap();
        connections.connect(&my_conn.id).await.unwrap();
        let my_ro = connections
            .save(
                ConnectionInput {
                    id: None,
                    name: "my-export-ro".to_string(),
                    color: None,
                    favorite: false,
                    read_only: true,
                    target: ConnectionTarget::Mysql(ServerTarget {
                        host: my_fix.host.clone(),
                        port: my_fix.port,
                        user: my_fix.user.clone(),
                        database: my_fix.database.clone(),
                        ssl: SslSettings {
                            mode: SslMode::Disabled,
                            ca_file: None,
                        },
                        ssh: None,
                    }),
                },
                Some(ConnectionSecrets {
                    password: Some(Some(my_fix.password.clone())),
                    ..ConnectionSecrets::default()
                }),
            )
            .unwrap();
        connections.connect(&my_ro.id).await.unwrap();

        let tbl = format!("exp_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let full = format!("{}.{tbl}", my_fix.database);
        let session = connections.session(&my_conn.id).unwrap();
        for stmt in [
            format!(
                "CREATE TABLE `{}`.`{tbl}` (id BIGINT PRIMARY KEY, label VARCHAR(64))",
                my_fix.database
            ),
            format!(
                "INSERT INTO `{}`.`{tbl}` VALUES (1, 'MySQL项'), (2, '')",
                my_fix.database
            ),
        ] {
            let _ = session
                .guarded_write(sql_plan(Dialect::Mysql, vec![stmt]), Arc::new(|_| Ok(())))
                .await
                .unwrap();
        }

        let my_ndjson = dir.path().join("my_items.ndjson");
        let rep = export_table_streaming(
            &connections,
            TableExportRequest {
                connection_id: my_ro.id.clone(),
                table: full,
                path: my_ndjson.to_string_lossy().into_owned(),
                format: ExportFormat::Ndjson,
                columns: Vec::new(),
                include_header: true,
                delimiter: None,
                overwrite: false,
            },
        )
        .await
        .unwrap();
        assert_eq!((rep.rows, rep.columns), (2, 2));
        let body = fs::read_to_string(&my_ndjson).unwrap();
        assert!(body.contains("MySQL项") && body.lines().count() == 2);

        let _ = session
            .guarded_write(
                sql_plan(
                    Dialect::Mysql,
                    vec![format!(
                        "DROP TABLE IF EXISTS `{}`.`{tbl}`",
                        my_fix.database
                    )],
                ),
                Arc::new(|_| Ok(())),
            )
            .await;
    }
}

/// P9 性能基准（默认 `#[ignore]`，由 `scripts/benchmark.py` 以 `--release --ignored --nocapture` 运行）：
/// 测量 10 万行 SQLite 查询（`read_raw`）、JSON 序列化与流式整表导出（CSV / NDJSON / XLSX）的真实耗时与产物大小。
#[tokio::test]
#[ignore]
async fn benchmark_100k_sqlite_query_and_streaming_export() {
    use crate::vault::{ConnectionInput, MemorySecrets, SettingsService};
    use std::sync::Arc;
    use std::time::Instant;

    const ROWS: usize = 100_000;
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("bench_100k.db");
    crate::drivers::sqlite::create_file(&db_path).unwrap();

    // 预生成 10 万行 5 列测试数据（单事务批量写入）
    let t_seed = Instant::now();
    {
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA synchronous = OFF;
             PRAGMA journal_mode = MEMORY;
             CREATE TABLE bench_100k (
                 id INTEGER PRIMARY KEY,
                 label TEXT NOT NULL,
                 amount REAL NOT NULL,
                 flag INTEGER NOT NULL,
                 created_at TEXT NOT NULL
             );",
        )
        .unwrap();
        let tx = conn.transaction().unwrap();
        {
            let mut stmt = tx
                .prepare("INSERT INTO bench_100k (id, label, amount, flag, created_at) VALUES (?1, ?2, ?3, ?4, ?5)")
                .unwrap();
            for i in 1..=ROWS {
                let id = i as i64;
                let label = format!("item-{i:06}-样本");
                let amount = (i as f64) * 1.25;
                let flag = (i % 2) as i64;
                let created_at = format!(
                    "2026-12-19T{:02}:{:02}:{:02}Z",
                    (i / 3600) % 24,
                    (i / 60) % 60,
                    i % 60
                );
                stmt.execute(rusqlite::params![id, label, amount, flag, created_at])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    let seed_ms = t_seed.elapsed().as_secs_f64() * 1000.0;

    let settings = Arc::new(SettingsService::new(dir.path().join("config")));
    let connections = Arc::new(ConnectionService::new(
        dir.path().join("config"),
        Box::new(MemorySecrets::new()),
        Arc::clone(&settings),
    ));
    let conn = connections
        .save(
            ConnectionInput {
                id: None,
                name: "bench-100k".to_string(),
                color: None,
                favorite: false,
                read_only: true,
                target: ConnectionTarget::Sqlite {
                    path: db_path.to_string_lossy().into_owned(),
                },
            },
            None,
        )
        .unwrap();
    connections.connect(&conn.id).await.unwrap();
    let session = connections.session(&conn.id).unwrap();

    // 1. 10 万行只读查询 + IPC JSON 序列化
    let t_read = Instant::now();
    let raw = session
        .read_raw(
            "SELECT id, label, amount, flag, created_at FROM bench_100k",
            &[],
            ROWS as u64,
            true,
        )
        .await
        .unwrap();
    let read_ms = t_read.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(raw.rows.len(), ROWS);
    assert!(!raw.truncated);

    let t_json = Instant::now();
    let serialized = serde_json::to_string(&raw).unwrap();
    let json_ms = t_json.elapsed().as_secs_f64() * 1000.0;
    let json_bytes = serialized.len();
    drop(serialized);
    drop(raw);

    // 2. 流式整表导出：CSV / NDJSON / XLSX
    let csv_path = dir.path().join("bench_100k.csv");
    let t_csv = Instant::now();
    let csv_rep = export_table_streaming(
        &connections,
        TableExportRequest {
            connection_id: conn.id.clone(),
            table: "bench_100k".to_string(),
            path: csv_path.to_string_lossy().into_owned(),
            format: ExportFormat::Csv,
            columns: Vec::new(),
            include_header: true,
            delimiter: None,
            overwrite: false,
        },
    )
    .await
    .unwrap();
    let csv_ms = t_csv.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(csv_rep.rows, ROWS);

    let ndjson_path = dir.path().join("bench_100k.ndjson");
    let t_ndjson = Instant::now();
    let ndjson_rep = export_table_streaming(
        &connections,
        TableExportRequest {
            connection_id: conn.id.clone(),
            table: "bench_100k".to_string(),
            path: ndjson_path.to_string_lossy().into_owned(),
            format: ExportFormat::Ndjson,
            columns: Vec::new(),
            include_header: true,
            delimiter: None,
            overwrite: false,
        },
    )
    .await
    .unwrap();
    let ndjson_ms = t_ndjson.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(ndjson_rep.rows, ROWS);

    let xlsx_path = dir.path().join("bench_100k.xlsx");
    let t_xlsx = Instant::now();
    let xlsx_rep = export_table_streaming(
        &connections,
        TableExportRequest {
            connection_id: conn.id.clone(),
            table: "bench_100k".to_string(),
            path: xlsx_path.to_string_lossy().into_owned(),
            format: ExportFormat::Xlsx,
            columns: Vec::new(),
            include_header: true,
            delimiter: None,
            overwrite: false,
        },
    )
    .await
    .unwrap();
    let xlsx_ms = t_xlsx.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(xlsx_rep.rows, ROWS);
    // 验证 10 万行 XLSX ZIP 尾部中央目录签名存在
    let xlsx_head_tail = fs::read(&xlsx_path).unwrap();
    assert!(xlsx_head_tail.starts_with(b"PK\x03\x04"));
    assert!(xlsx_head_tail
        .windows(4)
        .rposition(|w| w == 0x0605_4b50u32.to_le_bytes())
        .is_some());

    let summary = serde_json::json!({
        "rows": ROWS,
        "columns": 5,
        "seedMs": (seed_ms * 10.0).round() / 10.0,
        "readMs": (read_ms * 10.0).round() / 10.0,
        "jsonMs": (json_ms * 10.0).round() / 10.0,
        "jsonBytes": json_bytes,
        "csvMs": (csv_ms * 10.0).round() / 10.0,
        "csvBytes": csv_rep.bytes,
        "ndjsonMs": (ndjson_ms * 10.0).round() / 10.0,
        "ndjsonBytes": ndjson_rep.bytes,
        "xlsxMs": (xlsx_ms * 10.0).round() / 10.0,
        "xlsxBytes": xlsx_rep.bytes,
    });
    println!("BENCH_100K_JSON={summary}");
}
