use super::*;
use crate::{
    drivers::{endpoint::SslMode, fixture::DbFixture, TableQuery},
    jobs::Jobs,
    vault::{ConnectionInput, ConnectionSecrets, MemorySecrets, SettingsService},
};
use std::time::Duration;

fn service(dir: &Path) -> ConnectionService {
    ConnectionService::new(
        dir.join("config"),
        Box::new(MemorySecrets::new()),
        Arc::new(SettingsService::new(dir.join("config"))),
    )
}
async fn connect(cs: &ConnectionService, target: ConnectionTarget, pw: Option<String>) -> String {
    let item = cs
        .save(
            ConnectionInput {
                id: None,
                name: "csv".into(),
                target,
                read_only: true,
                color: None,
                favorite: false,
            },
            pw.map(|p| ConnectionSecrets {
                password: Some(Some(p)),
                ..Default::default()
            }),
        )
        .unwrap();
    cs.connect(&item.id).await.unwrap();
    item.id
}
async fn sqlite(dir: &Path) -> (ConnectionService, String) {
    let path = dir.join("a.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, label TEXT);
        INSERT INTO t VALUES (1,'甲,乙'),(2,'a'||char(10)||'b'),(3,NULL),(4,'');
        CREATE VIEW big AS WITH RECURSIVE r(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM r WHERE i<1020000) SELECT i FROM r;").unwrap();
    drop(db);
    let cs = service(dir);
    let id = connect(
        &cs,
        ConnectionTarget::Sqlite {
            path: path.display().to_string(),
        },
        None,
    )
    .await;
    (cs, id)
}
fn query(dir: &Path, id: &str, sql: &str) -> BulkRequest {
    BulkRequest {
        connection_id: id.into(),
        path: dir.join("data.csv").display().to_string(),
        overwrite: false,
        part_rows: 0,
        resume: false,
        source: BulkSource::Query { sql: sql.into() },
    }
}
#[test]
fn rejects_non_queries() {
    for sql in [
        "DELETE FROM t",
        "SELECT 1; SELECT 2",
        "SELECT 1; DELETE FROM t",
        "ATTACH 'x' AS p",
        "PRAGMA table_info(t)",
        "SELECT ?",
        "EXPLAIN SELECT 1",
    ] {
        assert!(review(Dialect::Sqlite, sql).is_err(), "{sql}");
    }
}
#[tokio::test]
async fn split_csv_checks_existing_parts_and_never_creates_an_empty_tail() {
    let dir = tempfile::tempdir().unwrap();
    let (cs, id) = sqlite(dir.path()).await;
    let jobs = Jobs::default();
    let export = |resume| {
        jobs.run(
            Some("split".into()),
            run(
                &cs,
                BulkRequest {
                    part_rows: 2,
                    resume,
                    ..query(dir.path(), &id, "SELECT * FROM t ORDER BY id")
                },
            ),
        )
    };
    let rep = export(false).await.unwrap();
    assert_eq!((rep.parts, rep.rows), (2, 4));
    assert_eq!(
        fs::read_to_string(&rep.path).unwrap(),
        "id,label\n1,\"甲,乙\"\n2,\"a\nb\"\n"
    );
    let second = dir.path().join("data.part-000002.csv");
    assert_eq!(
        fs::read_to_string(&second).unwrap(),
        "id,label\n3,\n4,\"\"\n"
    );
    assert!(!dir.path().join("data.part-000003.csv").exists());
    fs::remove_file(&second).unwrap();
    assert_eq!(export(true).await.unwrap().verified, 1);
    fs::write(&second, "changed").unwrap();
    assert!(export(true).await.is_err());
    assert_eq!(fs::read_to_string(second).unwrap(), "changed");
    let mut request = query(dir.path(), &id, "");
    request.source = BulkSource::Table {
        table: "t".into(),
        columns: vec!["id".into()],
    };
    let rep = jobs
        .run(Some("table".into()), run(&cs, request))
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(rep.path).unwrap(), "id\n1\n2\n3\n4\n");
}
#[tokio::test]
async fn cancel_before_first_row_releases_reader_and_preserves_target() {
    let dir = tempfile::tempdir().unwrap();
    let (cs, id) = sqlite(dir.path()).await;
    let jobs = Jobs::default();
    let sql="WITH RECURSIVE r(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM r WHERE i<1000000000) SELECT MAX(i) FROM r";
    let mut req = query(dir.path(), &id, sql);
    req.overwrite = true;
    fs::write(&req.path, "old").unwrap();
    let db = cs.session(&id).unwrap();
    for export in [true, false] {
        let task = jobs.run(Some("long".into()), async {
            if export {
                run(
                    &cs,
                    BulkRequest {
                        overwrite: true,
                        ..query(dir.path(), &id, sql)
                    },
                )
                .await
                .map(|_| ())
            } else {
                db.read_raw(sql, &[], 10, true).await.map(|_| ())
            }
        });
        let stop = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(jobs.progress("long").is_some());
            assert!(jobs.cancel("long"));
        };
        let (res, ()) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(task, stop) })
                .await
                .unwrap();
        assert_eq!(res.unwrap_err().code, ErrorCode::Cancelled);
        assert!(jobs.progress("long").is_none());
        assert_eq!(
            db.read_raw("SELECT 1", &[], 1, true)
                .await
                .unwrap()
                .rows
                .len(),
            1
        );
    }
    assert_eq!(fs::read_to_string(&req.path).unwrap(), "old");
    assert!(!fs::read_dir(dir.path()).unwrap().any(|p| p
        .unwrap()
        .file_name()
        .to_string_lossy()
        .ends_with(".tmp")));
}
#[tokio::test]
async fn cancelling_queued_read_leaves_active_query_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (cs, id) = sqlite(dir.path()).await;
    let db = cs.session(&id).unwrap();
    let jobs = Jobs::default();
    let active = jobs.run(
        Some("active".into()),
        db.read_raw("SELECT MAX(i) FROM big", &[], 1, true),
    );
    let second = async {
        while !matches!(jobs.progress("active"),Some(p) if p.phase==Phase::Executing) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let queued = jobs.run(Some("queued".into()), db.read_raw("SELECT 2", &[], 1, true));
        let stop = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            assert_eq!(jobs.progress("queued").unwrap().phase, Phase::Queued);
            assert!(jobs.cancel("queued"));
        };
        let (result, ()) = tokio::join!(queued, stop);
        assert_eq!(result.unwrap_err().code, ErrorCode::Cancelled);
        assert!(jobs.progress("active").is_some());
    };
    let (first, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(active, second)
    })
    .await
    .unwrap();
    assert_eq!(first.unwrap().rows[0][0].value.as_deref(), Some("1020000"));
}

#[tokio::test]
async fn cancellation_keeps_only_published_parts() {
    let dir = tempfile::tempdir().unwrap();
    let (cs, id) = sqlite(dir.path()).await;
    let jobs = Jobs::default();
    let req = BulkRequest {
        part_rows: 10_000,
        ..query(dir.path(), &id, "SELECT i FROM big")
    };
    let export = jobs.run(Some("parts".into()), run(&cs, req));
    let cancel = async {
        while !matches!(jobs.progress("parts"),Some(p) if p.parts>0) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(jobs.cancel("parts"));
    };
    let (res, ()) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(export, cancel)
    })
    .await
    .unwrap();
    assert_eq!(res.unwrap_err().code, ErrorCode::Cancelled);
    let first = dir.path().join("data.part-000001.csv");
    assert!(fs::read_to_string(first).unwrap().ends_with("10000\n"));
    for entry in fs::read_dir(dir.path()).unwrap() {
        let path = entry.unwrap().path();
        assert!(!path.to_string_lossy().ends_with(".tmp"));
        if path.extension().is_some_and(|s| s == "csv") {
            assert_eq!(fs::read_to_string(path).unwrap().lines().count(), 10_001);
        }
    }
}

#[tokio::test]
async fn reader_exits_when_writer_stops_and_fast_grid_has_cursors() {
    let dir = tempfile::tempdir().unwrap();
    let (cs, id) = sqlite(dir.path()).await;
    let db = cs.session(&id).unwrap();
    let image = db.image_table("big").await.unwrap();
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    tokio::time::timeout(Duration::from_secs(2), db.stream_table(&image, tx))
        .await
        .unwrap()
        .unwrap_err();
    let mut q = TableQuery {
        table: "t".into(),
        limit: 2,
        offset: 0,
        filters: vec![],
        sort: vec![],
        cursor: None,
        skip_count: true,
    };
    let page = db.query(&q).await.unwrap();
    assert!(!page.total_exact && page.next_cursor.is_some());
    q.cursor = page.next_cursor;
    q.offset = 2;
    let page = db.query(&q).await.unwrap();
    assert!(page.next_cursor.is_none() && page.prev_cursor.is_some());
    q.skip_count = false;
    assert_eq!(db.query(&q).await.unwrap().total, 4);
}
#[tokio::test]
async fn live_sql_csv_and_cancel() {
    for (engine, fixture) in [
        ("pg", DbFixture::postgres()),
        ("my", DbFixture::mysql()),
        ("ms", DbFixture::mssql()),
    ] {
        let Some(f) = fixture else { continue };
        let dir = tempfile::tempdir().unwrap();
        let cs = service(dir.path());
        let server = f.target(SslMode::Disabled);
        let target = match engine {
            "pg" => ConnectionTarget::Postgres(server),
            "my" => ConnectionTarget::Mysql(server),
            _ => ConnectionTarget::Mssql(server),
        };
        let id = connect(&cs, target, Some(f.password)).await;
        let jobs = Jobs::default();
        let req = query(
            dir.path(),
            &id,
            "SELECT 1 AS id, 'a,b' AS label UNION ALL SELECT 2, 'test' ORDER BY id",
        );
        let rep = jobs.run(Some("csv".into()), run(&cs, req)).await.unwrap();
        assert_eq!(rep.rows, 2);
        assert_eq!(
            fs::read_to_string(rep.path).unwrap(),
            "id,label\n1,\"a,b\"\n2,test\n"
        );
        let db = cs.session(&id).unwrap();
        let (sql, wrap) = match engine {
            "pg" => ("SELECT pg_sleep(8)", true),
            "my" => ("SELECT SLEEP(8)", true),
            _ => ("WAITFOR DELAY '00:00:08'; SELECT 1", false),
        };
        let task = jobs.run(Some("wait".into()), db.read_raw(sql, &[], 10, wrap));
        let cancel = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(jobs.cancel("wait"));
        };
        let (res, ()) =
            tokio::time::timeout(Duration::from_secs(4), async { tokio::join!(task, cancel) })
                .await
                .unwrap();
        assert_eq!(res.unwrap_err().code, ErrorCode::Cancelled);
        assert_eq!(
            db.read_raw("SELECT 1 AS n", &[], 1, true)
                .await
                .unwrap()
                .rows
                .len(),
            1
        );
    }
}
#[tokio::test]
#[ignore = "1 亿行双表结果集，临时文件约 1.2 GiB"]
async fn hundred_million_join_csv() {
    use std::io::{Seek, SeekFrom};
    let dir = tempfile::tempdir().unwrap();
    let (cs, id) = sqlite(dir.path()).await;
    rusqlite::Connection::open(dir.path().join("a.db"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE nums(i INTEGER PRIMARY KEY);
            INSERT INTO nums SELECT i FROM big LIMIT 10000;
            CREATE TABLE dim(k INTEGER PRIMARY KEY, v TEXT);
            INSERT INTO dim SELECT i, 'xy' FROM nums;",
        )
        .unwrap();
    let mut req = query(
        dir.path(),
        &id,
        "SELECT (a.i-1)*10000 + b.k AS id,b.v FROM nums a CROSS JOIN dim b",
    );
    req.part_rows = 10_000_000;
    let path = PathBuf::from(&req.path);
    let start = std::time::Instant::now();
    let rep = Jobs::default()
        .run(Some("join".into()), run(&cs, req))
        .await
        .unwrap();
    println!("bulk {rep:?} elapsed={:?}", start.elapsed());
    assert_eq!((rep.rows, rep.parts), (100_000_000, 10));
    let mut bytes = 0;
    for i in 1..=rep.parts {
        let mut f = File::open(part_path(&path, i)).unwrap();
        let first = format!("id,v\n{},xy\n", (i - 1) * 10_000_000 + 1);
        let last = format!("{},xy\n", i * 10_000_000);
        let mut buf = vec![0; first.len()];
        f.read_exact(&mut buf).unwrap();
        assert_eq!(buf, first.as_bytes());
        f.seek(SeekFrom::End(-(last.len() as i64))).unwrap();
        buf.resize(last.len(), 0);
        f.read_exact(&mut buf).unwrap();
        assert_eq!(buf, last.as_bytes());
        bytes += f.metadata().unwrap().len();
    }
    assert_eq!(bytes, rep.bytes);
    // 1..99,999,999 按位数分组，末行 ID 九位，另计每行的 ",xy\n" 以及每卷表头。
    let digits = (1..=8)
        .map(|n| 9 * 10_u64.pow(n - 1) * u64::from(n))
        .sum::<u64>()
        + 9;
    assert_eq!(bytes, digits + rep.rows * 4 + rep.parts * 5);
}

#[tokio::test]
#[ignore = "显式大表基准"]
async fn large_csv_beyond_preview_cap() {
    let dir = tempfile::tempdir().unwrap();
    let (cs, id) = sqlite(dir.path()).await;
    let jobs = Jobs::default();
    let req = query(dir.path(), &id, "SELECT i FROM big");
    let start = std::time::Instant::now();
    let rep = jobs.run(Some("big".into()), run(&cs, req)).await.unwrap();
    println!("bulk {rep:?} elapsed={:?}", start.elapsed());
    assert_eq!(rep.rows, 1_020_000);
    assert_eq!(
        fs::read_to_string(rep.path).unwrap().lines().count(),
        1_020_001
    );
    let limited = TableExportRequest {
        connection_id: id,
        table: "big".into(),
        path: dir.path().join("limited.csv").display().to_string(),
        format: ExportFormat::Csv,
        columns: vec![],
        include_header: true,
        delimiter: None,
        overwrite: false,
    };
    let err = tokio::time::timeout(
        Duration::from_secs(30),
        export_table_streaming(&cs, limited),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation);
}

/// 由 scripts/benchmark-join.py 启动专用本机容器。每次运行都逐行检查键和维表值。
#[tokio::test]
#[ignore = "需要独立的双表基准数据"]
async fn isolated_server_join_csv() {
    use crate::drivers::endpoint::{ServerTarget, SslSettings};
    use std::{env, io::BufRead};
    let engine = env::var("DBHARBOR_BENCH_ENGINE").unwrap();
    let server = ServerTarget {
        host: "127.0.0.1".into(),
        port: env::var("DBHARBOR_BENCH_PORT").unwrap().parse().unwrap(),
        user: "reader".into(),
        database: "factdb".into(),
        ssl: SslSettings {
            mode: SslMode::Disabled,
            ca_file: None,
        },
        ssh: None,
    };
    let (target, sql, table) = match engine.as_str() {
        "pg" => (
            ConnectionTarget::Postgres(server),
            "SELECT f.id,f.k,d.label FROM public.fact f JOIN public.dim d ON d.id=f.k",
            "public.v_all",
        ),
        "mysql" => (
            ConnectionTarget::Mysql(server),
            "SELECT f.id,f.k,d.label FROM factdb.fact f JOIN dimdb.dim d ON d.id=f.k",
            "factdb.v_all",
        ),
        _ => panic!("不支持的基准引擎"),
    };
    let dir = tempfile::tempdir().unwrap();
    let cs = service(dir.path());
    let id = connect(
        &cs,
        target,
        Some(env::var("DBHARBOR_BENCH_PASSWORD").unwrap()),
    )
    .await;
    const N: usize = 1_020_000;
    for round in 1..=3 {
        let folder = tempfile::tempdir().unwrap();
        let req = BulkRequest {
            part_rows: 500_000,
            ..query(folder.path(), &id, sql)
        };
        let path = PathBuf::from(&req.path);
        let start = std::time::Instant::now();
        let result = Jobs::default()
            .run(Some("remote".into()), run(&cs, req))
            .await
            .unwrap();
        let elapsed = start.elapsed();
        assert_eq!((result.rows, result.parts), (N as u64, 3));
        let mut seen = vec![false; N];
        for part in 1..=3 {
            let mut r = BufReader::new(File::open(part_path(&path, part)).unwrap());
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            assert_eq!(line, "id,k,label\n");
            let mut count = 0;
            loop {
                line.clear();
                if r.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let (id, rest) = line.split_once(',').unwrap();
                let id = id.parse::<usize>().unwrap();
                assert!(!std::mem::replace(&mut seen[id - 1], true));
                let k = id * 17 % 10000 + 1;
                assert_eq!(rest, format!("{k},item-{k:05}\n"));
                count += 1;
            }
            assert_eq!(count, if part < 3 { 500_000 } else { 20_000 });
        }
        assert!(seen.into_iter().all(|b| b));
        println!(
            "{engine} run={round} rows={} bytes={} elapsed_ms={}",
            result.rows,
            result.bytes,
            elapsed.as_millis()
        );
    }
    let limited = TableExportRequest {
        connection_id: id.clone(),
        table: table.into(),
        path: dir.path().join("limited.csv").display().to_string(),
        format: ExportFormat::Csv,
        columns: vec![],
        include_header: true,
        delimiter: None,
        overwrite: false,
    };
    let start = std::time::Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(60),
        export_table_streaming(&cs, limited),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation);
    assert!(!dir.path().join("limited.csv").exists());
    assert_eq!(
        cs.session(&id)
            .unwrap()
            .read_raw("SELECT 1 AS n", &[], 1, true)
            .await
            .unwrap()
            .rows
            .len(),
        1
    );
    println!(
        "{engine} regular_limit_exit_ms={}",
        start.elapsed().as_millis()
    );
}

use super::join::{JoinKind, JoinPlan};
fn plan(right_id: &str, left_sql: &str, right_sql: &str) -> JoinPlan {
    JoinPlan {
        right_id: right_id.to_string(),
        left_sql: left_sql.to_string(),
        right_sql: right_sql.to_string(),
        left_keys: vec!["k".into()],
        right_keys: vec!["k".into()],
        kind: JoinKind::Inner,
        memory_mib: 128,
    }
}
async fn measured_join(cs: &ConnectionService, request: BulkRequest) -> BulkReport {
    let jobs = Jobs::default();
    let start = std::time::Instant::now();
    let export = jobs.run(Some("measure".into()), run(cs, request));
    let observer = async {
        let mut first = false;
        let mut last = 0;
        loop {
            tokio::time::sleep(Duration::from_millis(if first { 1000 } else { 10 })).await;
            if let Some(p) = jobs.progress("measure") {
                let elapsed = start.elapsed().as_millis();
                if (!first && p.rows > 0) || elapsed - last > 15000 {
                    println!("elapsed_ms={elapsed} phase={:?} right={} left={} input_bytes={} rows={} encoded_bytes={} spill={}",p.phase,p.right_rows,p.left_rows,p.input_bytes,p.rows,p.bytes,p.spilled);
                    last = elapsed;
                    first = p.rows > 0;
                }
            }
        }
    };
    let result = tokio::select! {report=export=>report.unwrap(),_=observer=>unreachable!()};
    println!(
        "completed_ms={} rows={} file_bytes={}",
        start.elapsed().as_millis(),
        result.rows,
        result.bytes
    );
    result
}

#[tokio::test]
#[ignore = "通过 scripts/benchmark-wide.py 准备 100 万至 1 亿行物理宽表"]
async fn wide_cross_source_csv() {
    let root = PathBuf::from(std::env::var("DBHARBOR_WIDE_DIR").unwrap());
    let expected = std::env::var("DBHARBOR_WIDE_ROWS")
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let cs = service(&root);
    let fixture = DbFixture::postgres().expect("需要 PostgreSQL 夹具");
    let right = connect(
        &cs,
        ConnectionTarget::Postgres(fixture.target(SslMode::Disabled)),
        Some(fixture.password),
    )
    .await;
    let id = connect(
        &cs,
        ConnectionTarget::Sqlite {
            path: root.join("wide.sqlite").display().to_string(),
        },
        None,
    )
    .await;
    let fields = (0..15)
        .map(|i| format!("repeat('{}',64) AS p{i}", char::from(b'A' + i)))
        .collect::<Vec<_>>()
        .join(",");
    let join = plan(
        &right,
        "SELECT * FROM fact ORDER BY id",
        &format!("SELECT k,{fields} FROM generate_series(1,10000) AS seq(k)"),
    );
    let mut req = query(&root, &id, "");
    req.source = BulkSource::Join { plan: join };
    req.path = root.join("joined.csv.gz").display().to_string();
    let rep = measured_join(&cs, req).await;
    assert_eq!(rep.rows, expected);
}

#[tokio::test]
async fn join_keys_and_spill_match_in_memory_and_protect_sources() {
    use flate2::read::GzDecoder;
    let dir = tempfile::tempdir().unwrap();
    let (cs, id) = sqlite(dir.path()).await;
    let b = dir.path().join("b.db");
    rusqlite::Connection::open(&b).unwrap().execute_batch("CREATE TABLE dim(k TEXT,part TEXT,x TEXT);
        INSERT INTO dim VALUES ('9007199254740993','a,b','甲'),('9007199254740993','a,b','a'||char(10)||'b'),
        (NULL,'a,b','null'),('','a,b','empty'),('x'||char(34),'z','quote');
        WITH RECURSIVE r(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM r WHERE i<9000)
        INSERT INTO dim SELECT 'pad'||i, 'z','padding' FROM r;").unwrap();
    let right = connect(
        &cs,
        ConnectionTarget::Sqlite {
            path: b.display().to_string(),
        },
        None,
    )
    .await;
    let jobs = Jobs::default();
    let mut p=plan(&right,"SELECT 'a,b' AS part,'9007199254740993' AS k UNION ALL SELECT 'a,b',NULL UNION ALL SELECT 'a,b','' UNION ALL SELECT 'z','x'||char(34) UNION ALL SELECT 'q','missing'","SELECT * FROM dim ORDER BY rowid");
    p.left_keys.push("part".into());
    p.right_keys.push("part".into());
    p.kind = JoinKind::Left;
    let preview = jobs
        .run(Some("p".into()), join::preview(&cs, &id, p.clone()))
        .await
        .unwrap();
    assert_eq!(preview.rows.len(), 6);
    assert_eq!(preview.rows[0][4].value.as_deref(), Some("甲"));
    assert_eq!(preview.rows[1][4].value.as_deref(), Some("a\nb"));
    assert_eq!(preview.rows[2][4].value, None);
    assert_eq!(preview.rows[3][4].value.as_deref(), Some("empty"));
    assert_eq!(preview.rows[4][4].value.as_deref(), Some("quote"));
    assert_eq!(preview.rows[5][4].value, None);
    p.memory_mib = 1;
    let disk = jobs
        .run(Some("disk".into()), join::preview(&cs, &id, p.clone()))
        .await
        .unwrap();
    assert_eq!(disk, preview);
    p.kind = JoinKind::Inner;
    let mut req = query(dir.path(), &id, "");
    req.path = b.display().to_string();
    req.overwrite = true;
    req.source = BulkSource::Join { plan: p.clone() };
    assert!(jobs.run(Some("safe".into()), run(&cs, req)).await.is_err());
    let mut req = query(dir.path(), &id, "");
    req.path.push_str(".gz");
    req.source = BulkSource::Join { plan: p.clone() };
    let rep = jobs.run(Some("zip".into()), run(&cs, req)).await.unwrap();
    assert_eq!(rep.rows, 4);
    let mut csv = String::new();
    GzDecoder::new(File::open(rep.path).unwrap())
        .read_to_string(&mut csv)
        .unwrap();
    assert!(csv.starts_with("L.part,L.k,R.k,R.part,R.x\n"));
    assert!(csv.contains("\"a\nb\""));
    assert!(!csv.contains("missing"));
    p.right_sql = "DELETE FROM dim".into();
    assert!(jobs
        .run(Some("blocked".into()), join::preview(&cs, &id, p.clone()))
        .await
        .is_err());
    p.right_sql = "SELECT * FROM dim".into();
    p.left_sql = "UPDATE t SET label='no'".into();
    assert!(jobs
        .run(Some("blocked".into()), join::preview(&cs, &id, p))
        .await
        .is_err());
}

#[tokio::test]
async fn join_preview_limits_expansion_and_split_resume() {
    let dir = tempfile::tempdir().unwrap();
    let (cs, id) = sqlite(dir.path()).await;
    let path = dir.path().join("b.db");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE b(k int);INSERT INTO b VALUES(1),(1)")
        .unwrap();
    let right = connect(
        &cs,
        ConnectionTarget::Sqlite {
            path: path.display().to_string(),
        },
        None,
    )
    .await;
    let jobs = Jobs::default();
    let mut p = plan(&right, "SELECT i,1 AS k FROM big", "SELECT k FROM b");
    let preview = jobs
        .run(Some("prev".into()), join::preview(&cs, &id, p.clone()))
        .await
        .unwrap();
    assert!(preview.truncated);
    assert_eq!(preview.rows.len(), 100);
    p.left_sql = "SELECT id,1 AS k FROM t ORDER BY id".into();
    let req = |resume| BulkRequest {
        source: BulkSource::Join { plan: p.clone() },
        part_rows: 3,
        resume,
        ..query(dir.path(), &id, "")
    };
    let rep = jobs
        .run(Some("split".into()), run(&cs, req(false)))
        .await
        .unwrap();
    assert_eq!((rep.parts, rep.rows), (3, 8));
    fs::remove_file(dir.path().join("data.part-000003.csv")).unwrap();
    let rep = jobs
        .run(Some("resume".into()), run(&cs, req(true)))
        .await
        .unwrap();
    assert_eq!(rep.verified, 2);
    assert_eq!(
        fs::read_to_string(dir.path().join("data.part-000003.csv")).unwrap(),
        "L.id,L.k,R.k\n4,1,1\n4,1,1\n"
    );
}

#[tokio::test]
async fn join_live_servers() {
    let (Some(pg), Some(my), Some(ms)) = (
        DbFixture::postgres(),
        DbFixture::mysql(),
        DbFixture::mssql(),
    ) else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let cs = service(dir.path());
    let left = connect(
        &cs,
        ConnectionTarget::Postgres(pg.target(SslMode::Disabled)),
        Some(pg.password),
    )
    .await;
    let right = connect(
        &cs,
        ConnectionTarget::Mysql(my.target(SslMode::Disabled)),
        Some(my.password),
    )
    .await;
    let third = connect(
        &cs,
        ConnectionTarget::Mssql(ms.target(SslMode::Disabled)),
        Some(ms.password),
    )
    .await;
    let jobs = Jobs::default();
    let a = "SELECT 1 AS k, 'x,y' AS label UNION ALL SELECT 2, 'b' ORDER BY k";
    let b = "SELECT 2 AS k, 'beta' AS v UNION ALL SELECT 1, 'alpha'";
    for (id, r) in [(&left, &right), (&right, &third), (&third, &left)] {
        let preview = jobs
            .run(
                Some("servers".into()),
                join::preview(&cs, id, plan(r, a, b)),
            )
            .await
            .unwrap();
        assert_eq!(preview.rows.len(), 2);
        assert_eq!(preview.rows[0][3].value.as_deref(), Some("alpha"));
    }
}

#[tokio::test]
#[ignore = "通过 scripts/benchmark-network.py 对 PostgreSQL → MySQL 联合查询注入可控网络延迟和故障"]
async fn weak_link_join_csv() {
    use std::{env, io::BufRead};
    let mode = env::var("DBHARBOR_LINK_CASE").unwrap();
    let count = env::var("DBHARBOR_LINK_ROWS")
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cs = service(dir.path());
    let pg = DbFixture::postgres().unwrap();
    let my = DbFixture::mysql().unwrap();
    let left = connect(
        &cs,
        ConnectionTarget::Postgres(pg.target(SslMode::Disabled)),
        Some(pg.password),
    )
    .await;
    let right = connect(
        &cs,
        ConnectionTarget::Mysql(my.target(SslMode::Disabled)),
        Some(my.password),
    )
    .await;
    let d="(SELECT 0 AS n UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9)";
    if mode == "wide" {
        let payload = (0..15)
            .map(|i| format!("REPEAT('{}',64) AS p{i}", char::from(b'A' + i)))
            .collect::<Vec<_>>()
            .join(",");
        let labels = (0..14)
            .map(|i| format!("'value-{i:02}' AS c{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT {labels},a.n+10*b.n+100*c.n+1000*d.n+1 AS k,{payload}
             FROM {d} a CROSS JOIN {d} b CROSS JOIN {d} c CROSS JOIN {d} d"
        );
        let input = format!(
            "SELECT i AS id, ((i-1)%10000)+1 AS k FROM generate_series(1,{count}) AS seq(i)"
        );
        let mut req = query(dir.path(), &left, "");
        req.path.push_str(".gz");
        req.source = BulkSource::Join {
            plan: plan(&right, &input, &sql),
        };
        let rep = measured_join(&cs, req).await;
        assert_eq!(rep.rows, count);
        verify_wide_rows(&rep, count);
        return;
    }
    let sql=format!("SELECT a.n+10*b.n+100*c.n+1 AS k, a.n AS label FROM {d} a CROSS JOIN {d} b CROSS JOIN {d} c");
    let input=format!("SELECT i AS id, ((i-1)%1000)+1 AS k,repeat('a',112) AS title FROM generate_series(1,{count}) AS seq(i)");
    let mut req = query(dir.path(), &left, "");
    req.source = BulkSource::Join {
        plan: plan(&right, &input, &sql),
    };
    if mode == "cut" || mode == "cancel" {
        req.overwrite = true;
        let path = PathBuf::from(&req.path);
        fs::write(&path, "old").unwrap();
        let jobs = Jobs::default();
        let start = std::time::Instant::now();
        let op = jobs.run(Some("stop".into()), run(&cs, req));
        let stop = async {
            loop {
                tokio::time::sleep(Duration::from_millis(20)).await;
                if let Some(p) = jobs.progress("stop") {
                    if mode == "cancel" && p.rows >= 4096 {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        let requested = std::time::Instant::now();
                        assert!(jobs.cancel("stop"));
                        return requested;
                    }
                }
            }
        };
        let test = async {
            tokio::pin!(op);
            tokio::select! {
                res=&mut op=>{assert_eq!(mode,"cut");res.unwrap_err()},
                when=stop=>{let err=op.await.unwrap_err();assert_eq!(err.code,ErrorCode::Cancelled);println!("cancel_ms={}",when.elapsed().as_millis());err}
            }
        };
        let e = tokio::time::timeout(Duration::from_secs(40), test)
            .await
            .unwrap();
        println!(
            "failure={:?} elapsed_ms={}",
            e.code,
            start.elapsed().as_millis()
        );
        assert_eq!(fs::read_to_string(path).unwrap(), "old");
        assert!(fs::read_dir(dir.path()).unwrap().all(|p| !p
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".tmp")));
        assert_eq!(
            cs.session(&left)
                .unwrap()
                .read_raw("SELECT 1 AS n", &[], 1, true)
                .await
                .unwrap()
                .rows
                .len(),
            1
        );
        return;
    }
    let rep = measured_join(&cs, req).await;
    assert_eq!(rep.rows, count);
    let mut r = BufReader::new(File::open(rep.path).unwrap());
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    assert_eq!(line, "L.id,L.k,L.title,R.k,R.label\n");
    let payload = "a".repeat(112);
    for i in 1..=count {
        line.clear();
        r.read_line(&mut line).unwrap();
        let k = (i - 1) % 1000 + 1;
        assert_eq!(line, format!("{i},{k},{payload},{k},{}\n", (i - 1) % 10));
    }
    assert_eq!(r.read_line(&mut line).unwrap(), 0);
}

// 逐字节检查每一行，包括行号和两侧的键。只缓存 1 万个不同的尾部。
fn verify_wide_rows(report: &BulkReport, count: u64) {
    use flate2::read::GzDecoder;
    use std::io::BufRead;
    let start = std::time::Instant::now();
    let mut file = BufReader::with_capacity(
        1 << 20,
        GzDecoder::new(BufReader::new(File::open(&report.path).unwrap())),
    );
    let mut line = Vec::new();
    let mut bytes = file.read_until(b'\n', &mut line).unwrap();
    assert_eq!(line.split(|b| *b == b',').count(), 32);
    let labels = (0..14)
        .map(|i| format!(",value-{i:02}"))
        .collect::<String>();
    let payload = (0..15)
        .map(|i| format!(",{}", char::from(b'A' + i).to_string().repeat(64)))
        .collect::<String>();
    let tails = (1..=10000)
        .map(|k| format!(",{k}{labels},{k}{payload}\n").into_bytes())
        .collect::<Vec<_>>();
    let mut buf = itoa::Buffer::new();
    for i in 1..=count {
        line.clear();
        bytes += file.read_until(b'\n', &mut line).unwrap();
        let id = buf.format(i).as_bytes();
        assert!(
            line.starts_with(id) && line[id.len()..] == tails[((i - 1) % 10000) as usize],
            "第 {i} 行不符"
        );
    }
    assert!(file.fill_buf().unwrap().is_empty());
    println!(
        "verified_rows={count} raw_bytes={bytes} verification_ms={}",
        start.elapsed().as_millis()
    );
}
