use super::*;

fn file(dir: &tempfile::TempDir, name: &str, content: impl AsRef<[u8]>) -> String {
    let path = dir.path().join(name);
    std::fs::write(&path, content).unwrap();
    path.to_str().unwrap().to_string()
}

fn open(path: &str, options: &ImportOptions) -> ImportFile {
    ImportFile::open(path, None, options).unwrap()
}

/// 全部数据行，连同行号。
fn rows(file: &mut ImportFile) -> Vec<(u64, Vec<Option<String>>)> {
    let mut out = Vec::new();
    while let Some(row) = file.next_row().unwrap() {
        out.push((file.line(), row));
    }
    out
}

fn problem(file: &mut ImportFile) -> ImportProblem {
    loop {
        match file.next_row() {
            Err(problem) => return problem,
            Ok(Some(_)) => {}
            Ok(None) => panic!("文件读完了也没有报错"),
        }
    }
}

fn err(file: Result<ImportFile, AppError>) -> (ErrorCode, String) {
    let err = file.err().expect("应当报错");
    (err.code, err.message)
}

/// 这个文件读不下去的第一处问题：打开时报的，或者读到一半报的。
fn first_problem(dir: &tempfile::TempDir, name: &str, content: &str) -> String {
    let path = file(dir, name, content);
    match ImportFile::open(&path, None, &ImportOptions::default()) {
        Err(err) => {
            assert_eq!(err.code, ErrorCode::Validation, "{name}: {}", err.message);
            err.message
        }
        Ok(mut opened) => {
            let problem = problem(&mut opened);
            assert_eq!(problem.column, "", "{name}: {}", problem.reason);
            problem.describe()
        }
    }
}

// ---------------------------------------------------------------------------
// CSV
// ---------------------------------------------------------------------------

#[test]
fn csv_reads_quoted_fields_and_tells_null_from_an_empty_string() {
    let dir = tempfile::tempdir().unwrap();
    // CRLF 行尾、字段里的引号与换行、`""`（空字符串）、不带引号的空字段（NULL）、中间一个空行
    let path = file(
        &dir,
        "a.csv",
        "id,name,note\r\n1,\"say \"\"hi\"\"\",\"line one\nline two\"\r\n2,,\"\"\r\n\r\n3,\"多行\n备注\",\"a\r\nb\"\r\n",
    );
    let mut csv = open(&path, &ImportOptions::default());
    assert_eq!(csv.columns(), ["id", "name", "note"]);
    assert_eq!(csv.format(), ImportFormat::Csv);
    assert_eq!(csv.delimiter(), Some(","));
    assert_eq!(
        rows(&mut csv),
        vec![
            (
                2,
                vec![
                    Some("1".to_string()),
                    Some("say \"hi\"".to_string()),
                    Some("line one\nline two".to_string()),
                ]
            ),
            // 第一条数据占了两行（字段里带换行），所以这条在第 4 行；空行是第 5 行
            (4, vec![Some("2".to_string()), None, Some(String::new())]),
            (
                6,
                vec![
                    Some("3".to_string()),
                    Some("多行\n备注".to_string()),
                    Some("a\r\nb".to_string()),
                ]
            ),
        ]
    );
    assert_eq!(csv.name(), "a.csv");
}

#[test]
fn csv_empty_strings_can_be_read_as_null() {
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, "a.csv", "a,b\n\"x\",\"\"\n,");
    let options = ImportOptions {
        empty_is_null: true,
        ..ImportOptions::default()
    };
    let mut csv = open(&path, &options);
    assert_eq!(
        rows(&mut csv),
        vec![
            (2, vec![Some("x".to_string()), None]),
            (3, vec![None, None]),
        ]
    );
}

#[test]
fn csv_finds_the_delimiter_and_ignores_a_bom() {
    let dir = tempfile::tempdir().unwrap();
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(b"Name;Amount;Note\n\"a;b\";1;2\n");
    let csv = open(&file(&dir, "a.csv", bom), &ImportOptions::default());
    assert_eq!(csv.delimiter(), Some(";"));
    assert_eq!(csv.columns(), ["Name", "Amount", "Note"]);

    // 第一行里制表符、分号各一个：说不清是哪个，取排在前的
    let tie = open(
        &file(&dir, "tie.csv", "a\tb;c\n1\t2;3\n"),
        &ImportOptions::default(),
    );
    assert_eq!(tie.delimiter(), Some("\t"));

    let mut tsv = open(
        &file(&dir, "b.tsv", "a\tb\n1\t2\n"),
        &ImportOptions::default(),
    );
    assert_eq!(tsv.format(), ImportFormat::Tsv);
    assert_eq!(tsv.delimiter(), Some("\t"));
    assert_eq!(
        rows(&mut tsv),
        vec![(2, vec![Some("1".into()), Some("2".into())])]
    );

    // 制表符分得更多时，哪怕扩展名是 .csv 也按制表符读
    let tabs = open(
        &file(&dir, "c.csv", "a\tb\tc\n1\t2\t3\n"),
        &ImportOptions::default(),
    );
    assert_eq!(tabs.delimiter(), Some("\t"));
    assert_eq!(tabs.columns(), ["a", "b", "c"]);
}

#[test]
fn csv_reports_the_line_where_an_unclosed_quote_started() {
    let dir = tempfile::tempdir().unwrap();
    let mut csv = open(
        &file(&dir, "a.csv", "id,name\n1,ok\n2,\"abc\n3,def\n"),
        &ImportOptions::default(),
    );
    let first = csv.next_row().unwrap().unwrap();
    assert_eq!((csv.line(), first[1].as_deref()), (2, Some("ok")));
    let bad = problem(&mut csv);
    assert_eq!((bad.row, bad.column.as_str()), (3, ""));
    assert!(bad.reason.contains("引号没有闭合"), "{}", bad.reason);
}

#[test]
fn csv_without_a_header_names_columns_by_position_and_pads_short_rows() {
    let dir = tempfile::tempdir().unwrap();
    let options = ImportOptions {
        header: false,
        ..ImportOptions::default()
    };
    let mut csv = open(&file(&dir, "a.txt", "1,a\n2,\n"), &options);
    assert_eq!(csv.columns(), ["column1", "column2"]);
    assert_eq!(
        rows(&mut csv),
        vec![
            (1, vec![Some("1".into()), Some("a".into())]),
            (2, vec![Some("2".into()), None]),
        ]
    );

    let mut long = open(&file(&dir, "b.txt", "1,a\n2,b,extra\n"), &options);
    assert_eq!(long.next_row().unwrap().unwrap()[1].as_deref(), Some("a"));
    let bad = problem(&mut long);
    assert_eq!((bad.row, bad.column.as_str()), (2, ""));
    assert!(bad.reason.contains("多出 1 个字段"), "{}", bad.reason);
}

#[test]
fn csv_header_names_are_trimmed_and_nameless_columns_get_a_position_name() {
    let dir = tempfile::tempdir().unwrap();
    let mut csv = open(
        &file(&dir, "a.csv", " id , Name ,,\n1,John,30,x\n"),
        &ImportOptions::default(),
    );
    assert_eq!(csv.columns(), ["id", "Name", "column3", "column4"]);
    assert_eq!(rows(&mut csv)[0].1[0], Some("1".into()));
}

#[test]
fn csv_refuses_what_is_not_utf8() {
    let dir = tempfile::tempdir().unwrap();
    let mut csv = open(
        &file(&dir, "a.csv", b"id,name\n1,\xff\xfe\n"),
        &ImportOptions::default(),
    );
    let bad = problem(&mut csv);
    assert_eq!(bad.row, 2);
    assert!(bad.reason.contains("UTF-8"), "{}", bad.reason);
}

#[test]
fn csv_limits_how_many_columns_and_how_big_a_field_is() {
    let dir = tempfile::tempdir().unwrap();
    let wide = format!("{}\n", ",".repeat(MAX_COLUMNS));
    let (code, message) = err(ImportFile::open(
        &file(&dir, "wide.csv", wide),
        None,
        &ImportOptions::default(),
    ));
    assert_eq!(code, ErrorCode::Validation);
    assert!(
        message.contains(&format!("超过 {MAX_COLUMNS} 个")),
        "{message}"
    );

    let big = format!("a\n{}\n", "x".repeat(MAX_FIELD_BYTES + 1));
    let mut csv = open(&file(&dir, "big.csv", big), &ImportOptions::default());
    let bad = problem(&mut csv);
    assert!(bad.reason.contains("太大"), "{}", bad.reason);
}

// ---------------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------------

#[test]
fn json_array_keeps_numbers_as_written_and_reads_null_as_none() {
    let dir = tempfile::tempdir().unwrap();
    let path = file(
        &dir,
        "a.json",
        concat!(
            "[\n  {\"id\": 1, \"big\": 123456789012345678901, \"price\": 1.50, \"on\": true, ",
            "\"off\": false, \"n\": null, \"tags\": [1, \"a\"], \"o\": {\"k\": \"v\"}, ",
            "\"s\": \"a\\\"b\\u4e2d\"},\n  {\"id\": 2}\n]\n"
        ),
    );
    let mut json = open(&path, &ImportOptions::default());
    assert_eq!(json.format(), ImportFormat::Json);
    assert_eq!(json.delimiter(), None);
    assert_eq!(
        json.columns(),
        ["id", "big", "price", "on", "off", "n", "tags", "o", "s"]
    );
    let (line, first) = rows(&mut json).remove(0);
    assert_eq!(line, 2);
    // 数字是原文：大整数、`1.50` 都没有变；嵌套的值给原文；字符串去掉引号和转义
    assert_eq!(
        first,
        vec![
            Some("1".into()),
            Some("123456789012345678901".into()),
            Some("1.50".into()),
            Some("true".into()),
            Some("false".into()),
            None,
            Some("[1, \"a\"]".into()),
            Some("{\"k\": \"v\"}".into()),
            Some("a\"b中".into()),
        ]
    );
}

#[test]
fn json_records_may_leave_out_columns_of_the_first_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut json = open(
        &file(
            &dir,
            "a.json",
            "[{\"id\": 1, \"n\": \"a\"}, {\"id\": 2}, {}]",
        ),
        &ImportOptions::default(),
    );
    assert_eq!(
        rows(&mut json),
        vec![
            (1, vec![Some("1".into()), Some("a".into())]),
            (1, vec![Some("2".into()), None]),
            (1, vec![None, None]),
        ]
    );
}

#[test]
fn json_records_may_not_add_columns_or_repeat_a_key() {
    let dir = tempfile::tempdir().unwrap();
    let mut extra = open(
        &file(&dir, "a.json", "[{\"a\": 1},\n {\"a\": 2, \"b\": 3}]"),
        &ImportOptions::default(),
    );
    let bad = problem(&mut extra);
    assert_eq!((bad.row, bad.column.as_str()), (2, "b"));
    assert!(bad.reason.contains("第一条记录里没有"), "{}", bad.reason);

    // 第一条记录里就重复：还没开始读数据就报错
    let (_, message) = err(ImportFile::open(
        &file(&dir, "b.json", "{\"a\": 1, \"a\": 2}"),
        None,
        &ImportOptions::default(),
    ));
    assert!(
        message.contains("第 1 行的「a」列名在这条记录里出现了两次"),
        "{message}"
    );
}

#[test]
fn ndjson_reads_one_object_per_line_and_reports_the_bad_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = file(
        &dir,
        "a.ndjson",
        "{\"a\": 1}\n\n{\"a\": 2}\n{\"a\":\n 1}\n{bad}\n{\"a\": 3}\n",
    );
    let mut json = open(&path, &ImportOptions::default());
    assert_eq!(json.format(), ImportFormat::NdJson);
    let mut good = Vec::new();
    let bad = loop {
        match json.next_row() {
            Ok(Some(row)) => good.push((json.line(), row)),
            Ok(None) => panic!("文件读完了也没有报错"),
            Err(problem) => break problem,
        }
    };
    assert_eq!(
        good,
        vec![
            (1, vec![Some("1".into())]),
            (3, vec![Some("2".into())]),
            (4, vec![Some("1".into())]),
        ]
    );
    assert_eq!((bad.row, bad.column.as_str()), (6, ""));
    assert!(bad.reason.contains("不是合法的 JSON"), "{}", bad.reason);
}

#[test]
fn json_that_is_not_an_array_of_objects_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let cases: [(&str, &str); 7] = [
        ("a.json", "[{\"a\": 1}"),
        ("b.json", "[1]"),
        ("c.json", "[{\"a\": 1}] trailing"),
        ("d.json", "{\"a\": 1}\n[1]"),
        ("e.json", "[{\"a\": \"\\x\"}]"),
        ("f.json", "12"),
        ("g.json", ""),
    ];
    let expected = [
        "少了 `]`",
        "每一项都要是一个对象",
        "结束之后还有内容",
        "每一条记录都要是一个对象",
        "不是合法的 JSON",
        "要以 `[` 或 `{` 开头",
        "文件是空的",
    ];
    for ((name, content), needle) in cases.iter().zip(expected) {
        let message = first_problem(&dir, name, content);
        assert!(message.contains(needle), "{name}: {message}");
    }
}

// ---------------------------------------------------------------------------
// 格式与路径
// ---------------------------------------------------------------------------

#[test]
fn json_limits_the_size_of_a_record_even_inside_a_string() {
    let dir = tempfile::tempdir().unwrap();
    let big = format!("{{\"a\": \"{}\"}}\n", "x".repeat(MAX_RECORD_BYTES));
    // 第一条记录在打开文件时就读：读不下去了，打开这一步就报错
    let (code, message) = err(ImportFile::open(
        &file(&dir, "big.ndjson", big),
        None,
        &ImportOptions::default(),
    ));
    assert_eq!(code, ErrorCode::Validation);
    assert!(message.contains("这一条记录太大"), "{message}");

    // 差几个字节就够了：上限之内的照常读
    let fits = format!("{{\"a\": \"{}\"}}\n", "x".repeat(MAX_RECORD_BYTES - 16));
    let mut rows = open(&file(&dir, "fits.ndjson", fits), &ImportOptions::default());
    let row = rows.next_row().unwrap().unwrap();
    assert_eq!(row[0].as_deref().map(str::len), Some(MAX_RECORD_BYTES - 16));
}

#[test]
fn json_must_be_utf8() {
    let dir = tempfile::tempdir().unwrap();
    let mut content = b"{\"a\": \"".to_vec();
    content.push(0xff);
    content.extend_from_slice(b"\"}\n");
    let path = dir.path().join("bad.ndjson");
    std::fs::write(&path, content).unwrap();
    let (code, message) = err(ImportFile::open(
        path.to_str().unwrap(),
        None,
        &ImportOptions::default(),
    ));
    assert_eq!(code, ErrorCode::Validation);
    assert!(message.contains("UTF-8"), "{message}");
}

#[test]
fn format_comes_from_the_extension_then_from_the_content_unless_given() {
    let dir = tempfile::tempdir().unwrap();
    // 认不出的扩展名：按内容判断
    let json = open(
        &file(&dir, "a.txt", "[{\"a\": 1}]"),
        &ImportOptions::default(),
    );
    assert_eq!(json.format(), ImportFormat::Json);
    let csv = open(
        &file(&dir, "b.txt", "a,b\n1,2\n"),
        &ImportOptions::default(),
    );
    assert_eq!(csv.format(), ImportFormat::Csv);
    let none = open(&file(&dir, "c", "{\"a\": 1}\n"), &ImportOptions::default());
    assert_eq!(none.format(), ImportFormat::NdJson);
    // 扩展名说是 JSON，内容其实是一行一个对象：按内容读，如实报告
    let lines = open(
        &file(&dir, "d.json", "{\"a\": 1}\n{\"a\": 2}\n"),
        &ImportOptions::default(),
    );
    assert_eq!(lines.format(), ImportFormat::NdJson);
    // 明确给了格式就以它为准
    let forced = ImportFile::open(
        &file(&dir, "e.json", "a,b\n1,2\n"),
        Some(ImportFormat::Tsv),
        &ImportOptions::default(),
    )
    .unwrap();
    assert_eq!(
        (forced.format(), forced.delimiter()),
        (ImportFormat::Tsv, Some("\t"))
    );
}

#[test]
fn paths_are_checked_before_anything_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let options = ImportOptions::default();
    let (code, message) = err(ImportFile::open("", None, &options));
    assert_eq!(
        (code, message.as_str()),
        (ErrorCode::Validation, "请选择要导入的文件")
    );

    let (code, message) = err(ImportFile::open("relative/a.csv", None, &options));
    assert_eq!(code, ErrorCode::Validation);
    assert!(message.contains("绝对路径"), "{message}");

    let missing = dir.path().join("nope.csv");
    let (code, message) = err(ImportFile::open(missing.to_str().unwrap(), None, &options));
    assert_eq!(code, ErrorCode::Validation);
    assert!(message.contains("已经不在了"), "{message}");

    // 文件夹、设备都不是普通文件：不看内容直接拒绝
    let (code, message) = err(ImportFile::open(
        dir.path().to_str().unwrap(),
        None,
        &options,
    ));
    assert_eq!(code, ErrorCode::Validation);
    assert!(message.contains("不是普通文件"), "{message}");
    #[cfg(unix)]
    {
        let (code, _) = err(ImportFile::open("/dev/zero", None, &options));
        assert_eq!(code, ErrorCode::Validation);

        // 文件名里的空格是文件名的一部分：不替人去掉首尾的空白（末尾带空格的文件名照样打得开）
        let spaced = dir.path().join("名字末尾有空格 ");
        std::fs::write(&spaced, "a\n1\n").unwrap();
        assert_eq!(
            open(spaced.to_str().unwrap(), &options).name(),
            "名字末尾有空格 "
        );
    }
    // 只有空白的路径等于没选
    let (code, message) = err(ImportFile::open("   ", None, &options));
    assert_eq!(
        (code, message.as_str()),
        (ErrorCode::Validation, "请选择要导入的文件")
    );

    // 超过大小上限：不读内容就拒绝（稀疏文件，不真的占磁盘）
    let huge = dir.path().join("huge.csv");
    std::fs::write(&huge, "a\n1\n").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&huge)
        .unwrap()
        .set_len(MAX_FILE_BYTES + 1)
        .unwrap();
    let (code, message) = err(ImportFile::open(huge.to_str().unwrap(), None, &options));
    assert_eq!(code, ErrorCode::Validation);
    assert!(
        message.contains(&format!("文件太大（超过 {} MB）", MAX_FILE_BYTES >> 20)),
        "{message}"
    );
    std::fs::remove_file(&huge).unwrap();

    // 符号链接：指向普通文件的照常读，指向文件夹的拒绝
    #[cfg(unix)]
    {
        file(&dir, "real.csv", "a\n1\n");
        std::os::unix::fs::symlink(dir.path().join("real.csv"), dir.path().join("link.csv"))
            .unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("link-dir.csv")).unwrap();
        let linked = open(dir.path().join("link.csv").to_str().unwrap(), &options);
        assert_eq!(linked.name(), "link.csv");
        let (code, message) = err(ImportFile::open(
            dir.path().join("link-dir.csv").to_str().unwrap(),
            None,
            &options,
        ));
        assert_eq!(code, ErrorCode::Validation);
        assert!(message.contains("不是普通文件"), "{message}");
    }
}

/// 管道（没人写的 FIFO）也是"不是普通文件"：打开它不能停下来等——先查再打开的话，中间被换成管道就会一直挂着。
#[cfg(unix)]
#[test]
fn a_pipe_is_refused_instead_of_waited_on() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("pipe.csv");
    assert!(std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    let (code, message) = err(ImportFile::open(
        fifo.to_str().unwrap(),
        None,
        &ImportOptions::default(),
    ));
    assert_eq!(code, ErrorCode::Validation);
    assert!(message.contains("不是普通文件"), "{message}");
}

#[test]
fn the_delimiter_option_must_be_one_plain_character() {
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, "a.csv", "a,b\n1,2\n");
    for (delimiter, needle) in [
        ("ab", "一个字符"),
        ("\"", "引号或换行"),
        ("\n", "引号或换行"),
        ("\t,", "一个字符"),
    ] {
        let options = ImportOptions {
            delimiter: Some(delimiter.to_string()),
            ..ImportOptions::default()
        };
        let (code, message) = err(ImportFile::open(&path, None, &options));
        assert_eq!(code, ErrorCode::Validation);
        assert!(message.contains(needle), "{delimiter:?}: {message}");
    }
    let options = ImportOptions {
        delimiter: Some(" ".to_string()),
        ..ImportOptions::default()
    };
    // 只有空格等于没给：按第一行判断
    assert_eq!(open(&path, &options).delimiter(), Some(","));
    // 制表符不会被当成"没给"
    let tabbed = ImportOptions {
        delimiter: Some("\t".to_string()),
        ..ImportOptions::default()
    };
    let tabs = open(&file(&dir, "b.csv", "a\tb\n1\t2\n"), &tabbed);
    assert_eq!(
        (tabs.format(), tabs.delimiter()),
        (ImportFormat::Csv, Some("\t"))
    );
}

// ---------------------------------------------------------------------------
// 预览与报错
// ---------------------------------------------------------------------------

#[test]
fn preview_shows_twenty_rows_and_cuts_long_values() {
    let dir = tempfile::tempdir().unwrap();
    let mut content = String::from("id,note\n");
    for index in 0..(PREVIEW_ROWS + 5) {
        content.push_str(&format!("{index},{}\n", "长".repeat(500)));
    }
    let request = ImportPreviewRequest {
        path: file(&dir, "a.csv", &content),
        format: None,
        options: ImportOptions::default(),
    };
    let shown = preview(&request).unwrap();
    assert_eq!(shown.name, "a.csv");
    assert_eq!(shown.bytes as usize, content.len());
    assert_eq!(shown.columns, ["id", "note"]);
    assert_eq!(shown.format, ImportFormat::Csv);
    assert_eq!(shown.delimiter.as_deref(), Some(","));
    assert_eq!(shown.sample.len(), PREVIEW_ROWS);
    let last = shown.sample.last().unwrap();
    assert_eq!(last[0].as_deref(), Some("19"));
    let note = last[1].as_ref().unwrap();
    assert_eq!(note.chars().count(), PREVIEW_CHARS + 1);
    assert!(note.ends_with('…'));
}

#[test]
fn preview_tells_which_line_it_could_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let request = ImportPreviewRequest {
        path: file(&dir, "a.csv", "id\n1\n2\n\"broken\n"),
        format: None,
        options: ImportOptions::default(),
    };
    let err = preview(&request).err().unwrap();
    assert_eq!(err.code, ErrorCode::Validation);
    assert!(err.message.contains("第 4 行"), "{}", err.message);
    let details = err.details.unwrap();
    assert_eq!(details["problems"][0]["row"], 4);
}

#[test]
fn problems_name_their_line_and_column_and_are_capped_in_the_message() {
    let one = ImportProblem {
        row: 3,
        column: "price".to_string(),
        value: Some("abc".to_string()),
        reason: "不是合法的 64 位整数".to_string(),
    };
    assert_eq!(one.describe(), "第 3 行的「price」不是合法的 64 位整数");
    let err = problems_error(vec![one.clone()]);
    assert_eq!(
        err.message,
        "文件里有一处对不上：第 3 行的「price」不是合法的 64 位整数。没有执行任何操作"
    );

    let no_column = ImportProblem {
        row: 12,
        column: String::new(),
        value: None,
        reason: "有字段的引号没有闭合".to_string(),
    };
    assert_eq!(no_column.describe(), "第 12 行：有字段的引号没有闭合");
    let err = problems_error(vec![no_column, one]);
    assert_eq!(err.message, "文件里有 2 处对不上。没有执行任何操作");
    let details = err.details.unwrap();
    assert_eq!(details["problems"].as_array().unwrap().len(), 2);

    let many: Vec<ImportProblem> = (0..MAX_PROBLEMS)
        .map(|index| ImportProblem {
            row: index as u64 + 1,
            column: String::new(),
            value: None,
            reason: "x".to_string(),
        })
        .collect();
    let err = problems_error(many);
    assert!(err.message.contains("只列出了前面几处"), "{}", err.message);
}

#[test]
fn cut_keeps_short_text_as_it_is() {
    assert_eq!(cut("abc", 5), "abc");
    assert_eq!(cut("abcdef", 5), "abcde…");
    // 按字符数截，不按字节
    assert_eq!(cut("中文中文", 3), "中文中…");
}

// ---------------------------------------------------------------------------
// 线上形状：字段名与枚举值
// ---------------------------------------------------------------------------

#[test]
fn options_default_to_a_header_row_and_no_delimiter() {
    let options: ImportOptions = serde_json::from_str("{}").unwrap();
    assert_eq!(options, ImportOptions::default());
    assert!(options.header && !options.empty_is_null && options.delimiter.is_none());
    let options: ImportOptions =
        serde_json::from_str(r#"{"header": false, "emptyIsNull": true}"#).unwrap();
    assert!(!options.header && options.empty_is_null);
}

#[test]
fn formats_and_fields_use_the_names_the_frontend_sends() {
    for (text, format) in [
        ("\"csv\"", ImportFormat::Csv),
        ("\"tsv\"", ImportFormat::Tsv),
        ("\"json\"", ImportFormat::Json),
        ("\"nd_json\"", ImportFormat::NdJson),
    ] {
        assert_eq!(serde_json::from_str::<ImportFormat>(text).unwrap(), format);
    }
    let request: ImportRequest = serde_json::from_value(serde_json::json!({
        "path": "/tmp/a.csv",
        "format": null,
        "options": {"header": true, "emptyIsNull": false, "delimiter": null},
        "table": "public.items",
        "mapping": [{"from": "id", "to": 0}, {"from": "note", "to": null}],
        "mode": "replace"
    }))
    .unwrap();
    assert_eq!(request.format, None);
    assert_eq!(request.table, "public.items");
    assert_eq!(
        request.mapping,
        vec![
            ImportMapping {
                from: "id".to_string(),
                to: Some(0)
            },
            ImportMapping {
                from: "note".to_string(),
                to: None
            }
        ]
    );
    assert_eq!(request.mode, LoadMode::Replace);
    assert_eq!(request.options, ImportOptions::default());

    let problem = serde_json::to_value(ImportProblem {
        row: 3,
        column: "price".to_string(),
        value: None,
        reason: "不是合法的 64 位整数".to_string(),
    })
    .unwrap();
    assert_eq!(
        problem,
        serde_json::json!({"row": 3, "column": "price", "value": null, "reason": "不是合法的 64 位整数"})
    );

    let shown = serde_json::to_value(ImportPreview {
        name: "a.csv".to_string(),
        bytes: 12,
        format: ImportFormat::Csv,
        delimiter: Some(",".to_string()),
        columns: vec!["a".to_string()],
        sample: vec![vec![Some("1".to_string()), None]],
    })
    .unwrap();
    assert_eq!(
        shown,
        serde_json::json!({
            "name": "a.csv", "bytes": 12, "format": "csv", "delimiter": ",",
            "columns": ["a"], "sample": [["1", null]]
        })
    );
}
