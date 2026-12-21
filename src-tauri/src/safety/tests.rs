//! 闸门的集成测试：在真实的数据库上走完整的"提议 → 确认 → 留底 → 执行 → 撤销 / 恢复"。
//!
//! SQLite 的测试随时能跑；MySQL 与 PostgreSQL 依赖 Docker 夹具（`scripts/db-fixtures.sh up`），
//! 没有夹具时跳过，CI 上缺夹具算失败。核对数据一律另开一条**不经过闸门**的连接直接读
//! （SQLite 干脆绕开驱动，用 rusqlite），不拿闸门自己的返回值当证据。

use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};

use crate::{
    copy::{CopyCreateRequest, CopyDataRequest, CreateColumnSpec, DataColumnSpec},
    drivers::{
        endpoint::SslMode, fixture::DbFixture, mysql::MysqlDriver, postgres::PostgresDriver,
        CellUpdate, DbDriver, DbObject, DbValue, Dialect, ObjectKind, RawRows, RowDelete,
        RowInsert, RowUpdate, TableChangeset, TableQuery,
    },
    error::{AppError, ErrorCode},
    objects::ManagedKind,
    safety::{
        audit::{SnapshotReason, Source, Status},
        service::{Acknowledgment, Confirmation, ExecutionReport, Proposal, SqlOutcome},
        SafetyService,
    },
    sql::Level,
    vault::{
        ConnectionInput, ConnectionSecrets, ConnectionService, ConnectionTarget, MemorySecrets,
        SettingsService, ThresholdsOverride,
    },
};

/// 核对结果里 NULL 的写法：与任何真实取值都区分得开。
const NULL: &str = "␀";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Engine {
    Sqlite,
    Mysql,
    Postgres,
}

/// 能跑的数据库：SQLite 总有；MySQL / PostgreSQL 看夹具在不在（没有时说明原因并跳过）。
fn engines() -> &'static [Engine] {
    static ENGINES: OnceLock<Vec<Engine>> = OnceLock::new();
    ENGINES.get_or_init(|| {
        let mut out = vec![Engine::Sqlite];
        if DbFixture::mysql().is_some() {
            out.push(Engine::Mysql);
        }
        if DbFixture::postgres().is_some() {
            out.push(Engine::Postgres);
        }
        out
    })
}

/// 核对用的连接：不经过闸门，直接读数据库。
enum Probe {
    /// SQLite：连驱动都不用，直接用 rusqlite 打开文件。
    Sqlite(PathBuf),
    Mysql(Arc<MysqlDriver>),
    Postgres(Arc<PostgresDriver>),
}

/// 一套测试用的环境：临时数据目录（审计库、快照都在里面）、一条经过闸门的连接、一条核对连接。
struct Lab {
    dir: tempfile::TempDir,
    connections: Arc<ConnectionService>,
    settings: Arc<SettingsService>,
    safety: SafetyService,
    engine: Engine,
    dialect: Dialect,
    /// 闸门管理的连接。
    id: String,
    target: ConnectionTarget,
    /// 连上这个库要的凭据：再开一条到同一个库的连接时用。
    secrets: Option<ConnectionSecrets>,
    /// 数据库名：确认 L3 时要输入它。
    db_name: String,
    /// PostgreSQL 每套环境一个模式；MySQL 用夹具的数据库；SQLite 没有这一层。
    scope: String,
    /// 表名前缀，保证并行的测试互不干扰。
    tag: String,
    probe: Probe,
    /// 建过的表，结束时删掉。
    made: Mutex<Vec<String>>,
}

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn short(table: &str) -> String {
    table.rsplit('.').next().unwrap_or(table).to_string()
}

fn text(value: &str) -> DbValue {
    DbValue::Text(value.to_string())
}

fn set(column: &str, value: DbValue) -> CellUpdate {
    CellUpdate {
        column: column.to_string(),
        value: value.to_cell(),
    }
}

/// 按主键修改一行。
fn update(key: i64, values: &[(&str, DbValue)]) -> RowUpdate {
    RowUpdate {
        key: vec![DbValue::Int(key).to_cell()],
        set: values
            .iter()
            .map(|(column, value)| set(column, value.clone()))
            .collect(),
    }
}

fn insert(values: &[(&str, DbValue)]) -> RowInsert {
    RowInsert {
        values: values
            .iter()
            .map(|(column, value)| set(column, value.clone()))
            .collect(),
    }
}

/// 按主键删除一行。
fn delete(key: i64) -> RowDelete {
    RowDelete {
        key: vec![DbValue::Int(key).to_cell()],
    }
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

/// rusqlite 读出来的值统一写成文本。
fn sqlite_text(value: rusqlite::types::ValueRef<'_>) -> String {
    use rusqlite::types::ValueRef;
    match value {
        ValueRef::Null => NULL.to_string(),
        ValueRef::Integer(value) => value.to_string(),
        ValueRef::Real(value) => format!("{value:?}"),
        ValueRef::Text(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        ValueRef::Blob(bytes) => bytes.iter().map(|byte| format!("{byte:02X}")).collect(),
    }
}

/// 查询结果里每一格的文本。
fn cells(rows: &RawRows) -> Vec<Vec<String>> {
    rows.rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.value.clone().unwrap_or_else(|| NULL.to_string()))
                .collect()
        })
        .collect()
}

/// 取整张表（按主键次序），用来拿网格眼里的行键。
fn query(table: &str) -> TableQuery {
    TableQuery {
        table: table.to_string(),
        offset: 0,
        limit: 100,
        sort: Vec::new(),
        filters: Vec::new(),
        cursor: None,
        skip_count: false,
    }
}

impl Lab {
    async fn open(engine: Engine) -> Self {
        Self::open_in(tempfile::tempdir().unwrap(), engine).await
    }

    /// `dir` 里可以已经放了东西（比如一个坏掉的 `harbor.db`）。
    async fn open_in(dir: tempfile::TempDir, engine: Engine) -> Self {
        let settings = Arc::new(SettingsService::new(dir.path().join("config")));
        let connections = Arc::new(ConnectionService::new(
            dir.path().join("config"),
            Box::new(MemorySecrets::new()),
            Arc::clone(&settings),
        ));
        let tag = format!(
            "g_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let secrets_of = |fixture: &DbFixture| {
            Some(ConnectionSecrets {
                password: Some(Some(fixture.password.clone())),
                ..ConnectionSecrets::default()
            })
        };
        let (dialect, target, secrets, scope, probe) = match engine {
            Engine::Sqlite => {
                let path = dir.path().join("gate.db");
                crate::drivers::sqlite::create_file(&path).unwrap();
                (
                    Dialect::Sqlite,
                    ConnectionTarget::Sqlite {
                        path: path.to_string_lossy().into_owned(),
                    },
                    None,
                    String::new(),
                    Probe::Sqlite(path),
                )
            }
            Engine::Mysql => {
                let fixture = DbFixture::mysql().expect("MySQL 夹具");
                let probe = MysqlDriver::connect_for_test(
                    &fixture.target(SslMode::Disabled),
                    &fixture.secrets(),
                    false,
                    Duration::from_secs(30),
                )
                .await
                .unwrap();
                (
                    Dialect::Mysql,
                    ConnectionTarget::Mysql(fixture.target(SslMode::Disabled)),
                    secrets_of(&fixture),
                    fixture.database.clone(),
                    Probe::Mysql(Arc::new(probe)),
                )
            }
            Engine::Postgres => {
                let fixture = DbFixture::postgres().expect("PostgreSQL 夹具");
                let probe = PostgresDriver::connect_for_test(
                    &fixture.target(SslMode::Disabled),
                    &fixture.secrets(),
                    false,
                    Duration::from_secs(30),
                )
                .await
                .unwrap();
                probe
                    .raw_sql(&format!("CREATE SCHEMA {tag}"))
                    .await
                    .unwrap();
                (
                    Dialect::Postgres,
                    ConnectionTarget::Postgres(fixture.target(SslMode::Disabled)),
                    secrets_of(&fixture),
                    tag.clone(),
                    Probe::Postgres(Arc::new(probe)),
                )
            }
        };
        let saved = connections
            .save(
                ConnectionInput {
                    id: None,
                    name: "gate".to_string(),
                    color: None,
                    favorite: false,
                    read_only: false,
                    target: target.clone(),
                },
                secrets.clone(),
            )
            .unwrap();
        connections.connect(&saved.id).await.unwrap();
        let db_name = connections
            .session(&saved.id)
            .unwrap()
            .database_name()
            .await
            .unwrap();
        let safety =
            SafetyService::new(Arc::clone(&connections), Arc::clone(&settings), dir.path());
        Self {
            dir,
            connections,
            settings,
            safety,
            engine,
            dialect,
            id: saved.id,
            target,
            secrets,
            db_name,
            scope,
            tag,
            probe,
            made: Mutex::new(Vec::new()),
        }
    }

    /// 这套环境里一张表在对象树里的名字（闸门与网格都用这种名字）。
    fn table(&self, name: &str) -> String {
        match self.engine {
            Engine::Sqlite => format!("{}_{}", self.tag, name),
            Engine::Mysql => format!("{}.{}_{}", self.scope, self.tag, name),
            Engine::Postgres => format!("{}.{}", self.scope, name),
        }
    }

    /// 二进制字面量的写法。
    fn blob(&self, hex: &str) -> String {
        match self.engine {
            Engine::Postgres => format!("'\\x{hex}'::bytea"),
            _ => format!("X'{hex}'"),
        }
    }

    /// 占位符：PostgreSQL 用 `$n`，其余用 `?`。
    fn placeholders(&self, count: usize) -> Vec<String> {
        (1..=count)
            .map(|index| self.dialect.placeholder(index - 1))
            .collect()
    }

    /// 样本表：自增主键、唯一的文本、整数、浮点、可空文本、二进制、时间。
    /// 里面刻意放了引号、问号、换行、emoji、NULL 和微秒。
    async fn items(&self) -> String {
        let t = self.table("items");
        let ddl = match self.engine {
            Engine::Sqlite => format!(
                "CREATE TABLE {t} (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, score INTEGER, \
                 ratio REAL, note TEXT, payload BLOB, ts TEXT)"
            ),
            Engine::Mysql => format!(
                "CREATE TABLE {t} (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(200) NOT NULL UNIQUE, \
                 score INT, ratio DOUBLE, note VARCHAR(200), payload VARBINARY(64), ts DATETIME(6))"
            ),
            Engine::Postgres => format!(
                "CREATE TABLE {t} (id SERIAL PRIMARY KEY, name TEXT NOT NULL UNIQUE, score INT, \
                 ratio DOUBLE PRECISION, note TEXT, payload BYTEA, ts TIMESTAMP(6))"
            ),
        };
        let seed = format!(
            "INSERT INTO {t} (id, name, score, ratio, note, payload, ts) VALUES \
             (1, 'Alice', 10, 0.1, 'a''b ? \"q\"', {}, '2024-01-02 03:04:05.123456'), \
             (2, 'Bob', NULL, NULL, NULL, NULL, NULL), \
             (3, '张三 🙂', -5, -2.5, 'line\nbreak '' ?', {}, '1999-12-31 23:59:59.999999')",
            self.blob("00FF10"),
            self.blob("DEADBEEF")
        );
        // 显式写了主键的自增表：把序列拨到最大值之后，接下来新增的行才能拿到数据库生成的号
        let advance = match self.engine {
            Engine::Postgres => format!(
                "; SELECT setval(pg_get_serial_sequence('{t}', 'id'), (SELECT max(id) FROM {t}))"
            ),
            _ => String::new(),
        };
        self.exec(&format!("{ddl}; {seed}{advance}")).await;
        self.remember(&t);
        t
    }

    fn remember(&self, table: &str) {
        self.made.lock().unwrap().push(table.to_string());
    }

    /// 整张表每一列的文本：核对用的独立取值。
    fn dump_sql(&self, table: &str) -> String {
        match self.engine {
            Engine::Sqlite => format!("SELECT id, name, score, ratio, note, payload, ts FROM {table} ORDER BY id"),
            Engine::Mysql => format!("SELECT id, name, score, ratio, note, HEX(payload), ts FROM {table} ORDER BY id"),
            Engine::Postgres => format!(
                "SELECT id::text, name, score::text, ratio::text, note, encode(payload, 'hex'), ts::text \
                 FROM {table} ORDER BY id"
            ),
        }
    }

    /// 用核对连接执行语句（准备数据、模拟"别处改了数据"）。
    async fn exec(&self, sql: &str) {
        match &self.probe {
            Probe::Sqlite(path) => {
                rusqlite::Connection::open(path)
                    .unwrap()
                    .execute_batch(sql)
                    .unwrap();
            }
            Probe::Mysql(driver) => driver.raw_sql(sql).await.unwrap(),
            Probe::Postgres(driver) => driver.raw_sql(sql).await.unwrap(),
        }
    }

    /// 用核对连接读出结果，每一格都是文本。
    async fn text(&self, sql: &str) -> Vec<Vec<String>> {
        match &self.probe {
            Probe::Sqlite(path) => {
                let conn = rusqlite::Connection::open(path).unwrap();
                let mut stmt = conn.prepare(sql).unwrap();
                let width = stmt.column_count();
                let mut rows = stmt.query([]).unwrap();
                let mut out = Vec::new();
                while let Some(row) = rows.next().unwrap() {
                    let mut line = Vec::with_capacity(width);
                    for index in 0..width {
                        line.push(sqlite_text(row.get_ref(index).unwrap()));
                    }
                    out.push(line);
                }
                out
            }
            Probe::Mysql(driver) => {
                cells(&driver.read_raw(sql, &[], 1_000_000, false).await.unwrap())
            }
            Probe::Postgres(driver) => {
                cells(&driver.read_raw(sql, &[], 1_000_000, false).await.unwrap())
            }
        }
    }

    /// 样本表的全部数据。
    async fn dump(&self, table: &str) -> Vec<Vec<String>> {
        let sql = self.dump_sql(table);
        self.text(&sql).await
    }

    /// 结束时删掉建过的东西：夹具是大家共用的。
    async fn clean(&self) {
        match &self.probe {
            Probe::Mysql(driver) => {
                // 倒着删：后建的表可能带着指向先建的表的外键
                let made = self.made.lock().unwrap().clone();
                for table in made.into_iter().rev() {
                    let _ = driver
                        .raw_sql(&format!("DROP TABLE IF EXISTS {table}"))
                        .await;
                }
            }
            Probe::Postgres(driver) => {
                let _ = driver
                    .raw_sql(&format!("DROP SCHEMA {} CASCADE", self.scope))
                    .await;
            }
            Probe::Sqlite(_) => {}
        }
    }

    // ---- 走闸门的快捷方式 ---------------------------------------------------

    fn session(&self) -> Arc<dyn DbDriver> {
        self.connections.session(&self.id).unwrap()
    }

    /// 按提议要求的确认方式准备输入。
    fn acknowledgment(&self, proposal: &Proposal) -> Acknowledgment {
        Acknowledgment {
            phrase: match proposal.confirmation {
                Confirmation::None => None,
                Confirmation::TableName => {
                    Some(short(proposal.target.as_deref().unwrap_or(&self.db_name)))
                }
                Confirmation::DatabaseName => Some(self.db_name.clone()),
            },
        }
    }

    async fn confirm(&self, proposal: Proposal) -> Result<ExecutionReport, AppError> {
        let ack = self.acknowledgment(&proposal);
        self.safety.confirm(&proposal.id, &ack).await
    }

    /// 网格编辑：提议并确认。
    async fn grid(&self, changes: TableChangeset) -> ExecutionReport {
        let proposal = self.safety.propose_grid(&self.id, &changes).await.unwrap();
        self.confirm(proposal).await.unwrap()
    }

    /// 人在 SQL 编辑器里执行一句写语句：提议并确认。
    async fn run(&self, sql: &str) -> ExecutionReport {
        match self
            .safety
            .propose_sql(&self.id, Source::Editor, sql, &[])
            .await
            .unwrap()
        {
            SqlOutcome::Proposal { proposal } => self.confirm(*proposal).await.unwrap(),
            SqlOutcome::Results { .. } => panic!("{sql:?} 不是写语句"),
        }
    }

    /// 评估一句写语句，拿到提议（不确认）。
    async fn propose(&self, sql: &str) -> Proposal {
        match self
            .safety
            .propose_sql(&self.id, Source::Editor, sql, &[])
            .await
            .unwrap()
        {
            SqlOutcome::Proposal { proposal } => *proposal,
            SqlOutcome::Results { .. } => panic!("{sql:?} 不是写语句"),
        }
    }

    async fn undo(&self, change_id: &str) -> ExecutionReport {
        self.safety.undo(change_id).await.unwrap()
    }

    /// 被拉黑的函数：三种数据库各挑一个真的存在的。
    fn blacklisted_read(&self) -> &'static str {
        match self.engine {
            Engine::Sqlite => "SELECT randomblob(8)",
            Engine::Mysql => "SELECT sleep(0)",
            Engine::Postgres => "SELECT pg_sleep(0)",
        }
    }

    /// 把连接改成只读（或改回可写）：保存配置会关掉旧会话，再重新连接。
    async fn set_read_only(&self, read_only: bool) {
        self.connections
            .save(
                ConnectionInput {
                    id: Some(self.id.clone()),
                    name: "gate".to_string(),
                    color: None,
                    favorite: false,
                    read_only,
                    target: self.target.clone(),
                },
                None,
            )
            .unwrap();
        self.connections.connect(&self.id).await.unwrap();
    }
}

/// 每个场景都在所有能跑的数据库上各跑一遍。
macro_rules! on_every_engine {
    ($($name:ident => $body:ident),* $(,)?) => {$(
        #[tokio::test]
        async fn $name() {
            for engine in engines() {
                let lab = Lab::open(*engine).await;
                $body(&lab).await;
                lab.clean().await;
            }
        }
    )*};
}

on_every_engine! {
    grid_update_then_undo_is_byte_for_byte => grid_update_then_undo,
    grid_insert_then_undo_and_recycle => grid_insert_then_undo,
    grid_delete_then_undo_reinserts => grid_delete_then_undo,
    sql_update_by_predicate_then_undo => sql_update_by_predicate,
    sql_delete_then_undo_and_recycle_restore => sql_delete_and_recycle,
    sql_insert_one_then_undo => sql_insert_then_undo,
    rows_added_after_assessment_abort_the_write => late_rows_abort,
    undo_refuses_when_a_third_party_changed_the_row => third_party_conflict,
    ai_proposes_writes_but_never_executes_them => ai_proposes,
    read_only_connections_refuse_every_source => read_only_refuses_everything,
    a_failure_mid_execution_rolls_back_everything => mid_execution_failure,
    l2_needs_the_table_name_and_leaves_a_snapshot => l2_table_name,
    l3_needs_the_database_name => l3_database_name,
    snapshots_restore_round_trip => snapshot_restore,
    reverse_script_runs_and_restores => reverse_script_runs,
    proposals_are_one_shot_and_bound_to_the_session => proposal_lifecycle,
    validation_refusals_change_nothing => validation_refusals,
    cascading_deletes_are_l2_and_restore_with_their_children => cascade_children,
    tables_with_triggers_are_l2 => triggers_force_l2,
    dropping_views_triggers_and_indexes_keeps_definitions => ddl_keeps_definitions,
    pk_less_tables_undo_byte_for_byte => pk_less_tables,
    row_threshold_downgrades_to_l2 => row_threshold,
    prune_removes_expired_history_and_snapshot_files => prune,
    generated_rows_go_through_the_gate_and_undo => generate_rows_then_undo,
    generated_rows_can_replace_the_table_behind_a_snapshot => generate_replace,
    bad_rules_are_refused_before_anything_is_generated => generate_refusals,
    referenced_values_are_picked_from_a_sorted_list => reference_sorted,
    object_management_lifecycle_across_engines => object_lifecycle,
    object_management_guards_conflicts_readonly_and_audit => object_guards,
}

// ---------------------------------------------------------------------------
// 网格编辑
// ---------------------------------------------------------------------------

async fn grid_update_then_undo(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    assert_eq!(before.len(), 3, "{:?}", lab.engine);

    // 文本、整数、浮点、二进制、时间都改一遍；把有值的列清成 NULL，把 NULL 填上值
    let report = lab
        .grid(changeset(
            &t,
            vec![
                update(
                    1,
                    &[
                        ("name", text("Alicia '引用' \"q\"")),
                        ("score", DbValue::Int(11)),
                        ("ratio", DbValue::Float(0.1 + 0.2)),
                        (
                            "payload",
                            DbValue::Bytes(vec![0xDE, 0xAD, 0xBE, 0xEF, 0x00]),
                        ),
                        ("ts", text("2025-06-07 08:09:10.000001")),
                    ],
                ),
                update(2, &[("note", text("now set")), ("score", DbValue::Int(0))]),
                update(
                    3,
                    &[
                        ("score", DbValue::Null),
                        ("payload", DbValue::Null),
                        ("ts", DbValue::Null),
                    ],
                ),
            ],
            Vec::new(),
            Vec::new(),
        ))
        .await;
    assert!(report.undoable, "{:?}", lab.engine);
    assert_eq!((report.statements, report.rows_affected), (3, 3));
    assert!(report.snapshots.is_empty(), "逐行留底的操作不留整表快照");

    // 独立核对：确实写进去了，而且写的就是要写的
    let changed = lab.dump(&t).await;
    assert_eq!(changed[0][1], "Alicia '引用' \"q\"", "{:?}", lab.engine);
    assert_eq!(changed[0][2], "11", "{:?}", lab.engine);
    assert_eq!(changed[0][3], "0.30000000000000004", "{:?}", lab.engine);
    assert_eq!(changed[1][4], "now set", "{:?}", lab.engine);
    assert_eq!(changed[2][2], NULL, "{:?}", lab.engine);
    assert_eq!(changed[2][5], NULL, "{:?}", lab.engine);

    // 撤销：每一列都回到写入前的样子
    let undone = lab.undo(&report.change_id).await;
    assert!(undone.undoable);
    assert_eq!(
        lab.dump(&t).await,
        before,
        "{:?}: 撤销之后应当逐字节一致",
        lab.engine
    );

    let detail = lab.safety.change_detail(&report.change_id).unwrap();
    assert_eq!(detail.record.status, Status::Undone);
    assert_eq!(
        detail.record.undone_by.as_deref(),
        Some(undone.change_id.as_str())
    );
    assert_eq!(detail.images.len(), 3);
    assert_eq!(detail.record.rows, 3);
    // 被撤销的那条不再出现在"可以撤销"里，撤销本身可以
    let last = lab.safety.last_undoable(&lab.id).unwrap().unwrap();
    assert_eq!(last.id, undone.change_id);

    // 撤销也能再撤销：回到改过的状态
    lab.undo(&undone.change_id).await;
    assert_eq!(lab.dump(&t).await, changed, "{:?}", lab.engine);
}

async fn grid_insert_then_undo(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    let report = lab
        .grid(changeset(
            &t,
            Vec::new(),
            vec![insert(&[
                ("name", text("Frank")),
                ("score", DbValue::Int(7)),
            ])],
            Vec::new(),
        ))
        .await;
    assert!(report.undoable, "{:?}", lab.engine);
    let after = lab.dump(&t).await;
    assert_eq!(after.len(), 4);
    assert_eq!(after[3][1], "Frank");

    // 撤销新增 = 删掉那一行；被删的行进回收站
    lab.undo(&report.change_id).await;
    assert_eq!(lab.dump(&t).await, before, "{:?}", lab.engine);
    let recycle = lab.safety.recycle(&lab.id).unwrap();
    assert_eq!(recycle.len(), 1, "{:?}", lab.engine);
    assert_eq!(recycle[0].row.cells[1].value.as_deref(), Some("Frank"));
    assert!(recycle[0].restored_at.is_none());
}

async fn grid_delete_then_undo(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    let report = lab
        .grid(changeset(
            &t,
            Vec::new(),
            Vec::new(),
            vec![delete(2), delete(3)],
        ))
        .await;
    assert!(report.undoable, "{:?}", lab.engine);
    assert_eq!(lab.dump(&t).await.len(), 1);

    // 删除的两行都进了回收站
    assert_eq!(
        lab.safety.recycle(&lab.id).unwrap().len(),
        2,
        "{:?}",
        lab.engine
    );

    // 撤销删除：两行原样放回去
    lab.undo(&report.change_id).await;
    assert_eq!(lab.dump(&t).await, before, "{:?}", lab.engine);
    // 回收站里对应的条目随之销掉
    assert!(
        lab.safety.recycle(&lab.id).unwrap().is_empty(),
        "{:?}",
        lab.engine
    );
}

// ---------------------------------------------------------------------------
// SQL 编辑器里的写语句
// ---------------------------------------------------------------------------

/// 人在 SQL 编辑器里带参数执行一句写语句，拿到提议。
async fn propose_with(lab: &Lab, sql: &str, params: &[DbValue]) -> Proposal {
    match lab
        .safety
        .propose_sql(&lab.id, Source::Editor, sql, params)
        .await
        .unwrap()
    {
        SqlOutcome::Proposal { proposal } => *proposal,
        SqlOutcome::Results { .. } => panic!("{sql:?} 不是写语句"),
    }
}

async fn sql_update_by_predicate(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;

    // 带参数的单行 UPDATE：按条件留底，执行后读回写后镜像
    let p = lab.placeholders(3);
    let sql = format!(
        "UPDATE {t} SET score = {}, name = {} WHERE id = {}",
        p[0], p[1], p[2]
    );
    let proposal = propose_with(
        lab,
        &sql,
        &[DbValue::Int(77), text("参数改名"), DbValue::Int(2)],
    )
    .await;
    assert_eq!(
        proposal.level,
        Level::L1,
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert_eq!(proposal.estimated_rows, 1);
    assert!(proposal.undoable, "{:?}", lab.engine);
    assert_eq!(
        proposal.confirmation,
        Confirmation::None,
        "L1 点一次执行即可"
    );
    // 卡片上展示的就是要执行的语句，参数已经渲染成字面量
    assert_eq!(proposal.statements.len(), 1);
    assert!(
        proposal.statements[0].contains("参数改名"),
        "{}",
        proposal.statements[0]
    );
    let report = lab.confirm(proposal).await.unwrap();
    let changed = lab.dump(&t).await;
    assert_eq!(
        (changed[1][1].as_str(), changed[1][2].as_str()),
        ("参数改名", "77"),
        "{:?}",
        lab.engine
    );
    assert_eq!(changed[0], before[0]);
    lab.undo(&report.change_id).await;
    assert_eq!(
        lab.dump(&t).await,
        before,
        "{:?}: 撤销之后应当逐字节一致",
        lab.engine
    );

    // 命中多行、赋值是个算式（对不出新值）：写后镜像按主键读回，照样能撤销
    let sql = format!(
        "UPDATE {t} SET score = score + 100 WHERE score IS NOT NULL AND id >= {}",
        p[0]
    );
    let proposal = propose_with(lab, &sql, &[DbValue::Int(1)]).await;
    assert_eq!(
        proposal.level,
        Level::L1,
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert_eq!(proposal.estimated_rows, 2, "{:?}", lab.engine);
    let report = lab.confirm(proposal).await.unwrap();
    let changed = lab.dump(&t).await;
    assert_eq!(
        (changed[0][2].as_str(), changed[2][2].as_str()),
        ("110", "95"),
        "{:?}",
        lab.engine
    );
    assert_eq!(changed[1], before[1]);
    lab.undo(&report.change_id).await;
    assert_eq!(
        lab.dump(&t).await,
        before,
        "{:?}: 撤销之后应当逐字节一致",
        lab.engine
    );
}

async fn sql_delete_and_recycle(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    let p = lab.placeholders(1);
    let proposal = propose_with(
        lab,
        &format!("DELETE FROM {t} WHERE name = {}", p[0]),
        &[text("Bob")],
    )
    .await;
    assert_eq!(
        proposal.level,
        Level::L1,
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert!(proposal.undoable);
    lab.confirm(proposal).await.unwrap();
    let after = lab.dump(&t).await;
    assert_eq!(after.len(), 2);
    assert!(after.iter().all(|row| row[1] != "Bob"), "{:?}", lab.engine);

    // 被删的行在回收站里；放回原表，数据原样回来（包括主键）
    let recycle = lab.safety.recycle(&lab.id).unwrap();
    assert_eq!(recycle.len(), 1, "{:?}", lab.engine);
    assert_eq!(recycle[0].table_name, t);
    let restored = lab.safety.recycle_restore(&recycle[0].id).await.unwrap();
    assert_eq!(
        lab.dump(&t).await,
        before,
        "{:?}: 放回去的行应当原样",
        lab.engine
    );
    // 条目随之销掉；同一个条目不能放两次
    assert!(
        lab.safety.recycle(&lab.id).unwrap().is_empty(),
        "{:?}",
        lab.engine
    );
    assert_eq!(
        lab.safety
            .recycle_restore(&recycle[0].id)
            .await
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );
    // 放回原表也是一次写入：记进了历史，可以撤销；撤销它删掉的行又回到回收站
    assert!(restored.undoable, "{:?}", lab.engine);
    lab.undo(&restored.change_id).await;
    assert_eq!(lab.dump(&t).await, after, "{:?}", lab.engine);
    assert_eq!(
        lab.safety.recycle(&lab.id).unwrap().len(),
        1,
        "{:?}",
        lab.engine
    );
}

async fn sql_insert_then_undo(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    let p = lab.placeholders(2);
    let sql = format!(
        "INSERT INTO {t} (name, score, note) VALUES ({}, {}, '带 '' 引号')",
        p[0], p[1]
    );
    let proposal = propose_with(lab, &sql, &[text("New"), DbValue::Int(5)]).await;
    assert_eq!(
        proposal.level,
        Level::L1,
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert!(proposal.undoable, "{:?}", lab.engine);
    let report = lab.confirm(proposal).await.unwrap();
    let after = lab.dump(&t).await;
    assert_eq!(after.len(), 4);
    assert_eq!(
        (after[3][1].as_str(), after[3][2].as_str()),
        ("New", "5"),
        "{:?}",
        lab.engine
    );

    // 撤销新增 = 删掉那一行；它进回收站
    lab.undo(&report.change_id).await;
    assert_eq!(
        lab.dump(&t).await,
        before,
        "{:?}: 撤销之后应当逐字节一致",
        lab.engine
    );
    let recycle = lab.safety.recycle(&lab.id).unwrap();
    assert_eq!(recycle.len(), 1, "{:?}", lab.engine);
    assert_eq!(recycle[0].row.cells[1].value.as_deref(), Some("New"));
}

async fn late_rows_abort(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    // 评估时命中 1 行；确认之前别处又插进一行同样满足条件的
    let p = lab.placeholders(1);
    let sql = format!("UPDATE {t} SET score = 0 WHERE score > {}", p[0]);
    let proposal = propose_with(lab, &sql, &[DbValue::Int(5)]).await;
    assert_eq!(proposal.estimated_rows, 1, "{:?}", lab.engine);
    lab.exec(&format!(
        "INSERT INTO {t} (name, score) VALUES ('Late', 50)"
    ))
    .await;
    let mut expected = before.clone();
    expected.push(vec![
        "4".into(),
        "Late".into(),
        "50".into(),
        NULL.into(),
        NULL.into(),
        NULL.into(),
        NULL.into(),
    ]);

    // 多出来的那一行没有留过底：一行都不改
    let err = lab.confirm(proposal).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "{:?}: {err}", lab.engine);
    assert_eq!(lab.dump(&t).await, expected, "{:?}", lab.engine);
    let history = lab.safety.history(Some(&lab.id), 10).unwrap();
    assert_eq!(history[0].status, Status::Failed, "{:?}", lab.engine);
    assert!(!history[0].undoable);
}

// ---------------------------------------------------------------------------
// 冲突、来源限制、只读、中途失败
// ---------------------------------------------------------------------------

async fn third_party_conflict(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    // 第 2 行除了主键和名字都是 NULL：别处改了再改回去，正好与留底一致
    let report = lab
        .grid(changeset(
            &t,
            vec![update(2, &[("name", text("改名"))])],
            Vec::new(),
            Vec::new(),
        ))
        .await;
    let edited = lab.dump(&t).await;

    // 留底之后，别处把同一行的另一列改了：撤销一行都不动
    lab.exec(&format!("UPDATE {t} SET note = 'third party' WHERE id = 2"))
        .await;
    let err = lab.safety.undo(&report.change_id).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "{:?}: {err}", lab.engine);
    // 什么都没有动：别处改的那一列还在，闸门改的那一列也还是改过的值
    let mut expected = edited.clone();
    expected[1][4] = "third party".to_string();
    assert_eq!(lab.dump(&t).await, expected, "{:?}", lab.engine);
    // 这条记录仍然等着被撤销；失败的撤销如实记成"已回滚"
    assert_eq!(
        lab.safety
            .last_undoable(&lab.id)
            .unwrap()
            .map(|record| record.id),
        Some(report.change_id.clone())
    );
    let history = lab.safety.history(Some(&lab.id), 10).unwrap();
    assert_eq!(history.len(), 2, "{:?}", lab.engine);
    assert_eq!(
        (history[0].source, history[0].status),
        (Source::Undo, Status::Failed)
    );

    // 别处把那一列改回去：撤销就能进行了
    lab.exec(&format!("UPDATE {t} SET note = NULL WHERE id = 2"))
        .await;
    lab.undo(&report.change_id).await;
    assert_eq!(
        lab.dump(&t).await,
        before,
        "{:?}: 撤销之后应当逐字节一致",
        lab.engine
    );
}

/// AI 来源的写操作：L1 / L2 拿到的是**提议**，用户不确认就什么都不会发生；L3 与黑名单里的写法
/// 连提议都不出。确认只能经 `SafetyService::confirm`，确认之后与人的写操作一样留底、进历史、可撤销。
async fn ai_proposes(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    let ai = |sql: String| {
        let safety = &lab.safety;
        let id = lab.id.clone();
        async move { safety.propose_sql(&id, Source::Ai, &sql, &[]).await }
    };
    let proposal_of = |outcome: SqlOutcome| match outcome {
        SqlOutcome::Proposal { proposal } => *proposal,
        SqlOutcome::Results { .. } => panic!("写语句不该直接执行"),
    };

    // ---- L1：拿到提议，卡片上就是要执行的那一句；没有人确认，数据一个字节都不变 ----
    let l1 = format!("UPDATE {t} SET score = 1 WHERE id = 1");
    assert_eq!(lab.propose(&l1).await.level, Level::L1, "{:?}", lab.engine);
    let proposal = proposal_of(ai(l1.clone()).await.unwrap());
    assert_eq!(
        (
            proposal.source,
            proposal.level,
            proposal.connection_id.clone()
        ),
        (Source::Ai, Level::L1, lab.id.clone())
    );
    assert_eq!(
        proposal.statements,
        vec![l1.clone()],
        "卡片上看到的就是将要执行的那一句"
    );
    assert_eq!(proposal.confirmation, Confirmation::None);
    assert!(proposal.undoable);
    assert_eq!(lab.dump(&t).await, before, "提议不是执行：{:?}", lab.engine);
    assert!(
        lab.safety.history(Some(&lab.id), 10).unwrap().is_empty(),
        "提议不进历史"
    );

    // 放弃之后提议作废：拿旧编号去确认，什么都不会执行
    lab.safety.discard(&proposal.id);
    let err = lab.confirm(proposal.clone()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::ProposalExpired, "{:?}", lab.engine);
    assert_eq!(lab.dump(&t).await, before, "{:?}", lab.engine);

    // ---- L1：用户确认之后才执行；与人的写操作一样留底、记来源、可撤销 ----
    let proposal = proposal_of(ai(l1.clone()).await.unwrap());
    let proposal_id = proposal.id.clone();
    let report = lab.confirm(proposal).await.unwrap();
    // 闸门自己记着这份提议的执行产生了哪条变更记录（对话循环靠它核对，不看时间先后）；
    // 只问一次，没执行过的提议问不出来
    assert_eq!(
        lab.safety.executed_change_of(&proposal_id).as_deref(),
        Some(report.change_id.as_str()),
        "{:?}",
        lab.engine
    );
    assert_eq!(lab.safety.executed_change_of(&proposal_id), None);
    assert_eq!(
        lab.safety
            .executed_change_of("dbharbor-never-executed-proposal"),
        None
    );
    let mut edited = before.clone();
    edited[0][2] = "1".to_string();
    assert_eq!(lab.dump(&t).await, edited, "{:?}", lab.engine);
    let history = lab.safety.history(Some(&lab.id), 10).unwrap();
    assert_eq!(history.len(), 1, "{:?}", lab.engine);
    assert_eq!(
        (history[0].source, history[0].status, history[0].id.clone()),
        (Source::Ai, Status::Committed, report.change_id.clone()),
        "历史里如实记着这次写入来自 AI"
    );
    assert!(report.undoable);
    lab.safety.undo(&report.change_id).await.unwrap();
    assert_eq!(
        lab.dump(&t).await,
        before,
        "撤销之后与写入前逐字节一致：{:?}",
        lab.engine
    );

    // ---- L2：照样只是提议，而且要亲手输入名字才能执行 ----
    // 整表删除要点名目标表；删表没有单一的目标可点名，改成输入数据库名
    for (sql, confirmation) in [
        (format!("DELETE FROM {t}"), Confirmation::TableName),
        (format!("DROP TABLE {t}"), Confirmation::DatabaseName),
    ] {
        assert_eq!(
            lab.propose(&sql).await.level,
            Level::L2,
            "{sql:?}: {:?}",
            lab.engine
        );
        let for_human = lab.propose(&sql).await.confirmation;
        let proposal = proposal_of(ai(sql.clone()).await.unwrap());
        assert_eq!((proposal.source, proposal.level), (Source::Ai, Level::L2));
        assert_eq!(proposal.statements, vec![sql.clone()]);
        assert_eq!(proposal.confirmation, confirmation, "{sql:?}");
        assert_eq!(proposal.confirmation, for_human, "AI 与人走同一套确认方式");
        assert!(!proposal.undoable, "靠整表快照保护的操作不提供一键撤销");
        lab.safety.discard(&proposal.id);
    }
    assert_eq!(lab.dump(&t).await, before, "{:?}", lab.engine);

    // ---- L3、黑名单、解析不了的：AI 连提议都拿不到 ----
    // 第三列：这条拒绝是不是 AI 专属的（人执行时能拿到提议）
    // 对照组用的是建角色：它和 DROP DATABASE 一样是"人能执行、AI 不能提议"的 L3，但评估它不用
    // 去枚举整个库里的表——并行跑测试时那会撞上别的测试正在建、正在删的表
    let no_such = "dbharbor_no_such_role";
    for (sql, level, ai_specific) in [
        (lab.blacklisted_read().to_string(), Level::L3, true),
        (format!("CREATE ROLE {no_such}"), Level::L3, true),
        ("THIS IS NOT SQL".to_string(), Level::L3, false),
    ] {
        // 先确认分级器给它的确实是 L3
        let analyzed = crate::sql::analyze(lab.dialect, &sql);
        assert_eq!(
            analyzed.level(),
            level,
            "{sql:?}: {:?}",
            analyzed.statements[0].reasons
        );
        if ai_specific {
            // 对照组：同一条语句由人执行时拿得到提议，被拦是专门针对 AI 的
            assert_eq!(
                lab.propose(&sql).await.level,
                Level::L3,
                "{sql:?}: {:?}",
                lab.engine
            );
        }
        let err = ai(sql.clone()).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Blocked, "{sql:?} → {err}");
        if ai_specific {
            assert!(err.message.contains("AI 不能发起"), "{err}");
        }
    }
    // 一次好几条写语句：不出提议（一条都不执行）
    let err = ai(format!(
        "UPDATE {t} SET score = 1 WHERE id = 1; UPDATE {t} SET score = 2 WHERE id = 2"
    ))
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation, "{err}");
    assert_eq!(lab.dump(&t).await, before, "{:?}", lab.engine);
    assert_eq!(
        lab.safety.history(Some(&lab.id), 10).unwrap().len(),
        2,
        "只有那次确认过的写入和它的撤销"
    );

    // ---- 只读查询照常执行，带参数也行 ----
    let outcome = ai(format!("SELECT id FROM {t} ORDER BY id")).await.unwrap();
    match outcome {
        SqlOutcome::Results { results } => {
            assert_eq!(
                cells(&results[0]),
                vec![vec!["1"], vec!["2"], vec!["3"]],
                "{:?}",
                lab.engine
            )
        }
        SqlOutcome::Proposal { .. } => panic!("只读查询不该产生提议"),
    }
    let p = lab.placeholders(1);
    let sql = format!("SELECT name FROM {t} WHERE id = {}", p[0]);
    let outcome = lab
        .safety
        .propose_sql(&lab.id, Source::Ai, &sql, &[DbValue::Int(2)])
        .await
        .unwrap();
    match outcome {
        SqlOutcome::Results { results } => {
            assert_eq!(cells(&results[0]), vec![vec!["Bob"]], "{:?}", lab.engine)
        }
        SqlOutcome::Proposal { .. } => panic!("只读查询不该产生提议"),
    }

    // ---- 兜底：分级器把一条写语句错当成读的时候，还有数据库自己 ----
    // 这里绕过分级器，直接拿写语句去调驱动的只读会话：三个引擎都必须拒绝，数据一个字节都不变
    {
        let session = lab.session();
        let writes = [
            format!("UPDATE {t} SET score = 99 WHERE id = 1"),
            format!("DELETE FROM {t} WHERE id = 2"),
            format!("ALTER TABLE {t} ADD COLUMN dbharbor_extra INT"),
        ];
        for sql in &writes {
            session
                .read_raw(sql, &[], 200, false)
                .await
                .expect_err(&format!("只读会话必须拒绝写语句：{:?} {sql}", lab.engine));
        }
        drop(session);
        assert_eq!(lab.dump(&t).await, before, "{:?}", lab.engine);
    }

    // ---- 只读连接上，AI 的写提议也拿不到 ----
    lab.set_read_only(true).await;
    let err = ai(l1.clone()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Blocked, "{err}");
    assert!(err.message.contains("只读连接"), "{err}");
    assert_eq!(lab.dump(&t).await, before, "{:?}", lab.engine);
}

async fn read_only_refuses_everything(lab: &Lab) {
    let t = lab.items().await;
    // 先在可写的连接上留下几样东西：一次可撤销的修改、一条回收站条目、一个快照。
    // 整表的那次修改放在最前面：它改了第 1 行，之后再留底的那一笔才不会被它挡住撤销
    lab.run(&format!("UPDATE {t} SET score = 5")).await;
    let edited = lab
        .grid(changeset(
            &t,
            vec![update(1, &[("score", DbValue::Int(99))])],
            Vec::new(),
            Vec::new(),
        ))
        .await;
    lab.run(&format!("DELETE FROM {t} WHERE id = 3")).await;
    let recycle = lab.safety.recycle(&lab.id).unwrap();
    assert_eq!(recycle.len(), 1, "{:?}", lab.engine);
    let snapshots = lab.safety.snapshots(&lab.id).unwrap();
    assert_eq!(snapshots.len(), 1, "{:?}", lab.engine);
    let snapshot = snapshots[0].clone();
    let frozen = lab.dump(&t).await;

    lab.set_read_only(true).await;
    // 网格、SQL、撤销、回收站、快照恢复：任何来源都不能写
    for err in [
        lab.safety
            .propose_grid(
                &lab.id,
                &changeset(
                    &t,
                    vec![update(2, &[("score", DbValue::Int(1))])],
                    Vec::new(),
                    Vec::new(),
                ),
            )
            .await
            .map(|_| ())
            .unwrap_err(),
        lab.safety
            .propose_sql(
                &lab.id,
                Source::Editor,
                &format!("DELETE FROM {t} WHERE id = 1"),
                &[],
            )
            .await
            .map(|_| ())
            .unwrap_err(),
        lab.safety
            .undo(&edited.change_id)
            .await
            .map(|_| ())
            .unwrap_err(),
        lab.safety
            .recycle_restore(&recycle[0].id)
            .await
            .map(|_| ())
            .unwrap_err(),
        lab.safety
            .propose_restore(&snapshot.id)
            .await
            .map(|_| ())
            .unwrap_err(),
    ] {
        assert_eq!(err.code, ErrorCode::Blocked, "{:?}: {err}", lab.engine);
    }
    // 就算绕过闸门、把写语句当读语句交给驱动，数据库自己也会拒绝
    let err = lab
        .session()
        .read_raw(&format!("DELETE FROM {t} WHERE id = 1"), &[], 10, false)
        .await
        .unwrap_err();
    assert!(
        matches!(err.code, ErrorCode::Database | ErrorCode::ReadOnly),
        "{:?}: {err}",
        lab.engine
    );
    assert_eq!(lab.dump(&t).await, frozen, "{:?}", lab.engine);
    // 读数据、读历史都不受影响
    match lab
        .safety
        .propose_sql(&lab.id, Source::Editor, &format!("SELECT id FROM {t}"), &[])
        .await
        .unwrap()
    {
        SqlOutcome::Results { results } => assert_eq!(results[0].rows.len(), 2, "{:?}", lab.engine),
        SqlOutcome::Proposal { .. } => panic!("只读连接上读不该被拦"),
    }
    assert_eq!(
        lab.safety.history(Some(&lab.id), 10).unwrap().len(),
        3,
        "{:?}",
        lab.engine
    );

    // 数据生成器要写：只读连接上不收；预览是只读的，照常出得来
    let err = lab
        .safety
        .propose_generate(
            &lab.id,
            generated(&t, 3, "只读", LoadMode::Append, items_rules()),
        )
        .await
        .map(|_| ())
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Blocked, "{:?}: {err}", lab.engine);
    // 批量写入的通道自己也不放过：不经入口，直接拿着一份暂存好的行来评估，同样被拒，暂存文件跟着删掉
    let err = lab
        .safety
        .propose_load(
            Source::Import,
            &lab.id,
            LoadRequest {
                target: LoadTarget {
                    table: t.clone(),
                    columns: vec![1],
                    mode: LoadMode::Append,
                },
                staged: stage(lab, &t, &[1], &[vec![Some("只读")]]).await,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Blocked, "{:?}: {err}", lab.engine);
    assert_eq!(staged_files(lab), 0, "{:?}", lab.engine);
    let shown = lab
        .safety
        .preview_generate(
            &lab.id,
            generated(&t, 3, "只读", LoadMode::Append, items_rules()),
        )
        .await
        .unwrap();
    assert_eq!(shown.sample.len(), 3, "{:?}", lab.engine);
    assert_eq!(lab.dump(&t).await, frozen, "{:?}", lab.engine);

    // 改回可写之后一切照旧
    lab.set_read_only(false).await;
    lab.undo(&edited.change_id).await;
    let mut expected = frozen.clone();
    expected[0][2] = "5".to_string();
    assert_eq!(lab.dump(&t).await, expected, "{:?}", lab.engine);
}

async fn mid_execution_failure(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    // 一批修改里有一条会失败（name 上有唯一约束）：前面已经执行的也一起回滚
    let proposal = lab
        .safety
        .propose_grid(
            &lab.id,
            &changeset(
                &t,
                vec![update(1, &[("score", DbValue::Int(123))])],
                vec![insert(&[("name", text("Alice"))])],
                Vec::new(),
            ),
        )
        .await
        .unwrap();
    let err = lab.confirm(proposal).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Database, "{:?}: {err}", lab.engine);
    assert_eq!(
        lab.dump(&t).await,
        before,
        "{:?}: 失败的修改不留痕迹",
        lab.engine
    );
    // 审计里如实记成"已回滚"：没有可撤销的东西，回收站也是空的
    let history = lab.safety.history(Some(&lab.id), 10).unwrap();
    assert_eq!(history.len(), 1, "{:?}", lab.engine);
    assert_eq!(history[0].status, Status::Failed);
    assert!(!history[0].undoable);
    assert!(history[0].error.is_some());
    assert!(lab.safety.last_undoable(&lab.id).unwrap().is_none());
    assert!(lab.safety.recycle(&lab.id).unwrap().is_empty());
    // 失败之后连接照常可用
    lab.run(&format!("UPDATE {t} SET score = 1 WHERE id = 1"))
        .await;
    assert_eq!(lab.dump(&t).await[0][2], "1", "{:?}", lab.engine);
}

// ---------------------------------------------------------------------------
// 确认等级、快照恢复、反向脚本、提议的生命周期
// ---------------------------------------------------------------------------

async fn l2_table_name(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    // 没有 WHERE 的 UPDATE：事先不知道会改到多少行，靠整表快照保护，要输入表名
    let proposal = lab.propose(&format!("UPDATE {t} SET score = 0")).await;
    assert_eq!(
        proposal.level,
        Level::L2,
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert_eq!(proposal.confirmation, Confirmation::TableName);
    assert_eq!(proposal.estimated_rows, 3, "{:?}", lab.engine);
    assert!(!proposal.undoable, "整表快照保护的操作不能逐行撤销");
    assert!(
        proposal
            .protections
            .iter()
            .any(|line| line.contains("整表快照")),
        "{:?}",
        proposal.protections
    );
    // 输错表名：不执行，提议也作废了，历史里不留记录
    let err = lab
        .safety
        .confirm(
            &proposal.id,
            &Acknowledgment {
                phrase: Some("nope".to_string()),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Confirmation, "{:?}", lab.engine);
    assert_eq!(lab.dump(&t).await, before, "{:?}", lab.engine);
    let err = lab
        .safety
        .confirm(&proposal.id, &lab.acknowledgment(&proposal))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ProposalExpired, "{:?}", lab.engine);
    assert!(
        lab.safety.history(Some(&lab.id), 10).unwrap().is_empty(),
        "{:?}",
        lab.engine
    );

    // 重新发起、输入表名：执行，执行前留了整表快照
    let report = lab.run(&format!("UPDATE {t} SET score = 0")).await;
    assert!(!report.undoable);
    assert_eq!(report.snapshots.len(), 1);
    let snapshots = lab.safety.snapshots(&lab.id).unwrap();
    assert_eq!(snapshots.len(), 1, "{:?}", lab.engine);
    assert_eq!(
        (snapshots[0].rows, snapshots[0].table_name.as_str()),
        (3, t.as_str())
    );
    assert!(snapshots[0].file_exists);
    assert!(
        lab.dir
            .path()
            .join("snapshots")
            .join(&snapshots[0].file)
            .is_file(),
        "快照文件要真的落在磁盘上"
    );
    let detail = lab.safety.change_detail(&report.change_id).unwrap();
    assert_eq!(detail.record.level, Level::L2);
    assert_eq!(detail.record.snapshot_ids, vec![snapshots[0].id.clone()]);
    assert_eq!(detail.record.statements.len(), 1);
    assert_eq!(detail.record.statements[0].affected, 3);
    assert!(detail.images.is_empty(), "整表快照保护的操作没有逐行镜像");

    // 没有单一下目标的 L2：改用数据库名确认；新建的东西还不存在，没有快照可留
    let extra = format!("{}_extra", lab.tag);
    let (create, drop): (String, &str) = match lab.engine {
        Engine::Sqlite => ("PRAGMA user_version = 7".to_string(), ""),
        // 夹具里的账号没有建库的权限：挑一句不依赖任何表的 L2
        Engine::Mysql => (format!("DROP TRIGGER IF EXISTS {extra}"), ""),
        Engine::Postgres => (format!("CREATE SCHEMA {extra}"), "DROP SCHEMA"),
    };
    let proposal = lab.propose(&create).await;
    assert_eq!(
        proposal.level,
        Level::L2,
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert_eq!(
        proposal.confirmation,
        Confirmation::DatabaseName,
        "{:?}",
        lab.engine
    );
    assert!(proposal.tables.is_empty(), "{:?}", proposal.tables);
    assert!(
        proposal
            .protections
            .iter()
            .any(|line| line.contains("没有可以事先留下的后路")),
        "{:?}",
        proposal.protections
    );
    lab.confirm(proposal).await.unwrap();
    if lab.engine == Engine::Sqlite {
        let outcome = lab
            .safety
            .propose_sql(&lab.id, Source::Editor, "PRAGMA user_version", &[])
            .await
            .unwrap();
        match outcome {
            SqlOutcome::Results { results } => assert_eq!(cells(&results[0]), vec![vec!["7"]]),
            SqlOutcome::Proposal { .. } => panic!("读 PRAGMA 不该产生提议"),
        }
    } else if !drop.is_empty() {
        lab.exec(&format!("{drop} {extra}")).await;
    }
}

async fn l3_database_name(lab: &Lab) {
    // 被拉黑的函数按最高风险处理：要输入数据库名
    let proposal = lab.propose(lab.blacklisted_read()).await;
    assert_eq!(
        proposal.level,
        Level::L3,
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert_eq!(proposal.confirmation, Confirmation::DatabaseName);
    assert_eq!(proposal.blacklisted.len(), 1, "{:?}", lab.engine);
    assert!(
        proposal
            .reasons
            .iter()
            .any(|reason| reason.contains("黑名单")),
        "{:?}",
        proposal.reasons
    );
    let err = lab
        .safety
        .confirm(
            &proposal.id,
            &Acknowledgment {
                phrase: Some("items".to_string()),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Confirmation, "{:?}", lab.engine);
    let proposal = lab.propose(lab.blacklisted_read()).await;
    let report = lab.confirm(proposal).await.unwrap();
    let record = lab.safety.change_detail(&report.change_id).unwrap().record;
    assert_eq!(
        (record.level, record.status),
        (Level::L3, Status::Committed)
    );
}

async fn snapshot_restore(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    // 一次 L2 留下快照，之后再做几笔逐行的修改
    let report = lab.run(&format!("UPDATE {t} SET score = 0")).await;
    lab.run(&format!("DELETE FROM {t} WHERE id = 2")).await;
    lab.run(&format!("UPDATE {t} SET name = 'Renamed' WHERE id = 3"))
        .await;
    let mid = lab.dump(&t).await;
    assert_ne!(mid, before);
    let first = report.snapshots[0].clone();
    let first_file = lab.safety.snapshots(&lab.id).unwrap()[0].file.clone();

    // 从快照恢复：清空并换回快照里的行；恢复之前再留一份当前内容
    let proposal = lab.safety.propose_restore(&first).await.unwrap();
    assert_eq!(proposal.level, Level::L2, "{:?}", lab.engine);
    assert_eq!(
        proposal.confirmation,
        Confirmation::TableName,
        "{:?}",
        lab.engine
    );
    assert!(
        proposal.reasons[0].contains("2 行") && proposal.reasons[0].contains("3 行"),
        "{:?}",
        proposal.reasons
    );
    let restored = lab.confirm(proposal).await.unwrap();
    assert_eq!(
        lab.dump(&t).await,
        before,
        "{:?}: 恢复之后回到快照时的样子",
        lab.engine
    );
    assert_eq!(restored.snapshots.len(), 1, "恢复之前留了当前内容的快照");
    let snapshots = lab.safety.snapshots(&lab.id).unwrap();
    assert_eq!(snapshots.len(), 2, "{:?}", lab.engine);
    assert_eq!(
        (snapshots[0].reason, snapshots[0].rows),
        (SnapshotReason::BeforeRestore, 2)
    );
    let before_restore = snapshots[0].clone();

    // 恢复本身也能反悔：从那份快照恢复回去
    let proposal = lab
        .safety
        .propose_restore(&before_restore.id)
        .await
        .unwrap();
    lab.confirm(proposal).await.unwrap();
    assert_eq!(lab.dump(&t).await, mid, "{:?}", lab.engine);

    // 快照的说明可以取到：表被删掉之后靠它重建
    let header = lab.safety.snapshot_header(&first).unwrap();
    assert_eq!(
        (header.table.as_str(), header.columns.len()),
        (t.as_str(), 7)
    );
    assert!(!header.ddl.is_empty(), "{:?}", lab.engine);
    // 表结构变了之后不能恢复，以免写错列
    lab.exec(&format!("ALTER TABLE {t} ADD COLUMN extra TEXT"))
        .await;
    let err = lab.safety.propose_restore(&first).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "{:?}: {err}", lab.engine);
    // 删掉快照：登记与文件一起消失
    let file = lab.dir.path().join("snapshots").join(&first_file);
    assert!(file.is_file(), "{:?}", lab.engine);
    lab.safety.delete_snapshot(&first).unwrap();
    assert!(!file.exists(), "{:?}", lab.engine);
    assert!(lab
        .safety
        .snapshots(&lab.id)
        .unwrap()
        .iter()
        .all(|s| s.id != first));
}

async fn reverse_script_runs(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    lab.grid(changeset(
        &t,
        vec![
            update(1, &[("name", text("改名"))]),
            update(2, &[("score", DbValue::Int(8))]),
        ],
        Vec::new(),
        Vec::new(),
    ))
    .await;
    let history = lab.safety.history(Some(&lab.id), 1).unwrap();
    let script = lab.safety.reverse_script(&history[0].id).await.unwrap();
    let statements: Vec<&str> = script
        .split(";\n")
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(statements.len(), 2, "{script}");
    // 表在语句里带着模式 / 库名，各自引用：按对象树里名字的最后一段比对
    assert!(
        statements
            .iter()
            .all(|line| line.contains("UPDATE") && line.contains(&short(&t))),
        "{script}"
    );
    // 反向脚本是这个数据库认得的 SQL：逐句经闸门执行，数据回到写前的样子
    for statement in statements {
        let outcome = lab
            .safety
            .propose_sql(&lab.id, Source::Editor, statement, &[])
            .await
            .unwrap_or_else(|err| panic!("{statement}\n→ {err:?}"));
        match outcome {
            SqlOutcome::Proposal { proposal } => {
                lab.confirm(*proposal).await.unwrap();
            }
            SqlOutcome::Results { .. } => panic!("{statement:?} 不是写语句"),
        }
    }
    assert_eq!(
        lab.dump(&t).await,
        before,
        "{:?}: 撤销之后应当逐字节一致",
        lab.engine
    );
    // 已经撤销过的记录不再给反向脚本
    let edit = lab
        .grid(changeset(
            &t,
            vec![update(3, &[("score", DbValue::Int(1))])],
            Vec::new(),
            Vec::new(),
        ))
        .await;
    lab.undo(&edit.change_id).await;
    assert_eq!(
        lab.safety
            .reverse_script(&edit.change_id)
            .await
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );
    assert_eq!(lab.dump(&t).await, before, "{:?}", lab.engine);
}

async fn proposal_lifecycle(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    let change = changeset(
        &t,
        vec![update(1, &[("score", DbValue::Int(42))])],
        Vec::new(),
        Vec::new(),
    );
    // 没连接时不能提议
    lab.connections.disconnect(&lab.id);
    assert_eq!(
        lab.safety
            .propose_grid(&lab.id, &change)
            .await
            .unwrap_err()
            .code,
        ErrorCode::NotConnected
    );
    lab.connections.connect(&lab.id).await.unwrap();

    // 提议里展示的就是要执行的
    let proposal = lab.safety.propose_grid(&lab.id, &change).await.unwrap();
    assert_eq!(proposal.level, Level::L1, "{:?}", lab.engine);
    assert_eq!(proposal.statements.len(), 1);
    assert!(
        proposal.statements[0].starts_with("UPDATE"),
        "{}",
        proposal.statements[0]
    );
    // 放弃之后提议作废
    lab.safety.discard(&proposal.id);
    assert_eq!(
        lab.safety
            .confirm(&proposal.id, &lab.acknowledgment(&proposal))
            .await
            .unwrap_err()
            .code,
        ErrorCode::ProposalExpired
    );
    // 连接重新建立过：旧提议里的会话已经不是当前会话，之前的评估不能作数
    let proposal = lab.safety.propose_grid(&lab.id, &change).await.unwrap();
    lab.set_read_only(false).await;
    assert_eq!(
        lab.safety
            .confirm(&proposal.id, &lab.acknowledgment(&proposal))
            .await
            .unwrap_err()
            .code,
        ErrorCode::ProposalExpired
    );
    assert_eq!(lab.dump(&t).await, before, "{:?}", lab.engine);
    // 确认是一次性的；执行的正是提议里展示的那条语句
    let proposal = lab.safety.propose_grid(&lab.id, &change).await.unwrap();
    let report = lab.confirm(proposal.clone()).await.unwrap();
    assert_eq!(report.rows_affected, 1, "{:?}", lab.engine);
    assert_eq!(
        lab.safety
            .confirm(&proposal.id, &lab.acknowledgment(&proposal))
            .await
            .unwrap_err()
            .code,
        ErrorCode::ProposalExpired
    );
    let detail = lab.safety.change_detail(&report.change_id).unwrap();
    assert_eq!(detail.record.statements.len(), 1);
    assert_eq!(detail.record.statements[0].sql, proposal.statements[0]);
    assert_eq!(detail.record.statements[0].affected, 1);
}

// ---------------------------------------------------------------------------
// 输入校验、连带效应、没有主键的表、阈值、清理
// ---------------------------------------------------------------------------

async fn validation_refusals(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    let p = lab.placeholders(2);
    let none: Vec<DbValue> = Vec::new();
    for (sql, params, code) in [
        // 多条写语句、占位符与参数对不上：校验不过
        (
            format!("UPDATE {t} SET score = 1; DELETE FROM {t}"),
            Vec::new(),
            ErrorCode::Validation,
        ),
        (
            format!("UPDATE {t} SET score = {} WHERE id = {}", p[0], p[1]),
            Vec::new(),
            ErrorCode::Validation,
        ),
        // 解析不了、事务控制、切库：对任何来源都不执行
        (format!("UPDATE {t} SET"), Vec::new(), ErrorCode::Blocked),
        ("COMMIT".to_string(), Vec::new(), ErrorCode::Blocked),
        ("USE other".to_string(), Vec::new(), ErrorCode::Blocked),
        ("   ;  ".to_string(), none, ErrorCode::Validation),
    ] {
        let err = lab
            .safety
            .propose_sql(&lab.id, Source::Editor, &sql, &params)
            .await
            .unwrap_err();
        assert_eq!(err.code, code, "{sql:?} → {err}");
    }
    assert_eq!(lab.dump(&t).await, before, "{:?}", lab.engine);
    assert!(
        lab.safety.history(Some(&lab.id), 10).unwrap().is_empty(),
        "{:?}",
        lab.engine
    );
    // 不存在的连接、提议、记录：都是明确的错误，不是 panic
    assert_eq!(
        lab.safety
            .propose_sql("nope", Source::Editor, "SELECT 1", &[])
            .await
            .unwrap_err()
            .code,
        ErrorCode::NotConnected
    );
    assert_eq!(
        lab.safety.undo("nope").await.unwrap_err().code,
        ErrorCode::NotFound
    );
    assert_eq!(
        lab.safety
            .confirm("nope", &Acknowledgment::default())
            .await
            .unwrap_err()
            .code,
        ErrorCode::ProposalExpired
    );
}

async fn cascade_children(lab: &Lab) {
    let parent = lab.table("parent");
    let child = lab.table("child");
    // 子表带着 ON DELETE CASCADE：SQLite 默认不检查外键，MySQL / PostgreSQL 删父行时会连带删掉子行
    lab.exec(&format!(
        "CREATE TABLE {parent} (id INT PRIMARY KEY, label VARCHAR(50)); \
         CREATE TABLE {child} (id INT PRIMARY KEY, parent_id INT, label VARCHAR(50), \
             FOREIGN KEY (parent_id) REFERENCES {parent} (id) ON DELETE CASCADE); \
         INSERT INTO {parent} (id, label) VALUES (1, 'one'), (2, 'two'); \
         INSERT INTO {child} (id, parent_id, label) VALUES (10, 1, 'a'), (11, 1, 'b'), (12, 2, 'c')"
    ))
    .await;
    lab.remember(&parent);
    lab.remember(&child);
    let parents = format!("SELECT label FROM {parent} ORDER BY id");
    let children = format!("SELECT label FROM {child} ORDER BY id");
    let parents_before = lab.text(&parents).await;
    let children_before = lab.text(&children).await;
    assert_eq!(
        (parents_before.len(), children_before.len()),
        (2, 3),
        "{:?}",
        lab.engine
    );

    if lab.engine == Engine::Sqlite {
        // 外键开关由 DBHarbor 管理：语句里关掉它，闸门按"级联改动会发生"做的评估就错了
        for statement in [
            "PRAGMA foreign_keys = OFF",
            "PRAGMA foreign_keys = ON",
            "PRAGMA defer_foreign_keys = ON",
        ] {
            let err = lab
                .safety
                .propose_sql(&lab.id, Source::Editor, statement, &[])
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Blocked, "{statement}");
        }
    }

    // 删除父表的行会级联删掉子表的行：那不是这条语句直接写的，只能靠整表快照保护
    let proposal = lab
        .propose(&format!("DELETE FROM {parent} WHERE id = 1"))
        .await;
    assert_eq!(
        proposal.level,
        Level::L2,
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert_eq!(proposal.confirmation, Confirmation::TableName);
    assert!(!proposal.undoable);
    assert!(
        proposal
            .reasons
            .iter()
            .any(|reason| reason.contains("级联外键")),
        "{:?}",
        proposal.reasons
    );
    assert_eq!(proposal.tables, vec![child.clone(), parent.clone()]);
    let report = lab.confirm(proposal).await.unwrap();
    assert_eq!(report.snapshots.len(), 2, "{:?}", lab.engine);
    assert_eq!(lab.text(&parents).await.len(), 1);
    assert_eq!(lab.text(&children).await.len(), 1, "级联删掉了子表的两行");

    // 同一次操作留下的几张快照一起恢复、在一个事务里：先清子表再清父表，写回时反过来
    let proposal = lab
        .safety
        .propose_restore(&report.snapshots[0])
        .await
        .unwrap();
    assert_eq!(proposal.tables, vec![child.clone(), parent.clone()]);
    assert_eq!(proposal.statements.len(), 4, "{:?}", proposal.statements);
    lab.confirm(proposal).await.unwrap();
    assert_eq!(lab.text(&parents).await, parents_before, "{:?}", lab.engine);
    assert_eq!(
        lab.text(&children).await,
        children_before,
        "{:?}",
        lab.engine
    );

    // 改到主键的 UPDATE 同样升级；不碰主键的 UPDATE 仍然逐行留底
    let proposal = lab
        .propose(&format!("UPDATE {parent} SET id = 20 WHERE id = 2"))
        .await;
    assert_eq!(
        proposal.level,
        Level::L2,
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    let proposal = lab
        .propose(&format!("UPDATE {parent} SET label = 'uno' WHERE id = 2"))
        .await;
    assert_eq!(
        proposal.level,
        Level::L1,
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert!(proposal.undoable);
}

async fn triggers_force_l2(lab: &Lab) {
    let t = lab.items().await;
    let log = lab.table("tlog");
    // 一个往别的表里写的触发器
    let trigger = match lab.engine {
        Engine::Sqlite => format!(
            "CREATE TRIGGER {tag}_log AFTER UPDATE ON {t} BEGIN INSERT INTO {log} (note) VALUES ('updated'); END",
            tag = lab.tag
        ),
        Engine::Mysql => format!(
            "CREATE TRIGGER `{tag}_log` AFTER UPDATE ON {t} FOR EACH ROW INSERT INTO {log} (note) VALUES ('updated')",
            tag = lab.tag
        ),
        Engine::Postgres => format!(
            "CREATE FUNCTION {scope}.{tag}_log_fn() RETURNS trigger LANGUAGE plpgsql \
             AS $$ BEGIN INSERT INTO {log} (note) VALUES ('updated'); RETURN NEW; END $$; \
             CREATE TRIGGER {tag}_log AFTER UPDATE ON {t} FOR EACH ROW EXECUTE FUNCTION {scope}.{tag}_log_fn()",
            tag = lab.tag,
            scope = lab.scope
        ),
    };
    lab.exec(&format!(
        "CREATE TABLE {log} (note VARCHAR(200)); {trigger}"
    ))
    .await;
    lab.remember(&log);

    // 表上有触发器：一次写入可能连带改动别的表，逐行撤销不完整，只能整表快照
    let proposal = lab
        .propose(&format!("UPDATE {t} SET score = 1 WHERE id = 1"))
        .await;
    assert_eq!(
        proposal.level,
        Level::L2,
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert!(proposal
        .reasons
        .iter()
        .any(|reason| reason.contains("触发器")));
    assert_eq!(proposal.confirmation, Confirmation::TableName);
    let report = lab.confirm(proposal).await.unwrap();
    assert_eq!(report.snapshots.len(), 1, "{:?}", lab.engine);
    assert_eq!(
        lab.text(&format!("SELECT note FROM {log}")).await,
        vec![vec!["updated"]]
    );
    // 网格编辑同样
    let proposal = lab
        .safety
        .propose_grid(
            &lab.id,
            &changeset(
                &t,
                vec![update(2, &[("score", DbValue::Int(2))])],
                Vec::new(),
                Vec::new(),
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        proposal.level,
        Level::L2,
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert!(!proposal.undoable);
    let report = lab.confirm(proposal).await.unwrap();
    assert!(!report.undoable, "{:?}", lab.engine);
    // 高风险的网格删除照样按行留镜像：被删的行进回收站
    let proposal = lab
        .safety
        .propose_grid(
            &lab.id,
            &changeset(&t, Vec::new(), Vec::new(), vec![delete(3)]),
        )
        .await
        .unwrap();
    assert_eq!(proposal.level, Level::L2, "{:?}", lab.engine);
    let report = lab.confirm(proposal).await.unwrap();
    assert!(!report.undoable, "{:?}", lab.engine);
    assert_eq!(report.snapshots.len(), 1, "{:?}", lab.engine);
    let deleted = lab.safety.recycle(&lab.id).unwrap();
    assert_eq!(
        deleted.iter().filter(|entry| entry.table_name == t).count(),
        1,
        "{:?}",
        lab.engine
    );
    // 要删的行已经不在了：执行时核对行数不符，整体中止
    let before = lab.dump(&t).await;
    let stale = lab
        .safety
        .propose_grid(
            &lab.id,
            &changeset(&t, Vec::new(), Vec::new(), vec![delete(999_999)]),
        )
        .await
        .unwrap();
    assert_eq!(stale.level, Level::L2, "{:?}", lab.engine);
    let err = lab
        .safety
        .confirm(&stale.id, &lab.acknowledgment(&stale))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "{:?}: {err}", lab.engine);
    assert_eq!(
        lab.dump(&t).await,
        before,
        "{:?}: 什么都没有改动",
        lab.engine
    );
}

async fn pk_less_tables(lab: &Lab) {
    let t = lab.table("nopk");
    lab.exec(&format!(
        "CREATE TABLE {t} (label VARCHAR(50), n INT); \
         INSERT INTO {t} (label, n) VALUES ('a', 1), ('b', 2), ('c', 3)"
    ))
    .await;
    lab.remember(&t);
    let all = format!("SELECT label, n FROM {t} ORDER BY label");
    let before = lab.text(&all).await;
    if lab.engine == Engine::Mysql {
        // MySQL 没有主键的表既没有主键也没有行号可定位：按条件写它只能靠整表快照
        let proposal = lab
            .propose(&format!("UPDATE {t} SET n = 0 WHERE label = 'a'"))
            .await;
        assert_eq!(
            proposal.level,
            Level::L2,
            "{:?}: {:?}",
            lab.engine,
            proposal.reasons
        );
        assert!(proposal
            .reasons
            .iter()
            .any(|reason| reason.contains("没有主键")));
        assert!(!proposal.undoable);
        return;
    }

    // SQLite 的 rowid、PostgreSQL 的 ctid：网格照样能定位，撤销照样逐字节一致
    let page = lab.session().query(&query(&t)).await.unwrap();
    assert_eq!(page.rows.len(), 3, "{:?}", lab.engine);
    let report = lab
        .grid(TableChangeset {
            table: t.clone(),
            updates: vec![RowUpdate {
                key: page.rows[0].key.clone(),
                set: vec![set("n", DbValue::Int(10))],
            }],
            inserts: Vec::new(),
            deletes: vec![RowDelete {
                key: page.rows[1].key.clone(),
            }],
        })
        .await;
    assert!(report.undoable, "{:?}", lab.engine);
    assert_eq!(
        lab.text(&all).await,
        vec![vec!["a", "10"], vec!["c", "3"]],
        "{:?}",
        lab.engine
    );
    lab.undo(&report.change_id).await;
    assert_eq!(
        lab.text(&all).await,
        before,
        "{:?}: 撤销之后应当逐字节一致",
        lab.engine
    );

    // 新增一行：SQLite 靠 rowid 找得回来；PostgreSQL 的新行 ctid 无从得知，闸门不放过这种新增
    let proposed = lab
        .safety
        .propose_grid(
            &lab.id,
            &changeset(
                &t,
                Vec::new(),
                vec![insert(&[("label", text("new")), ("n", DbValue::Int(9))])],
                Vec::new(),
            ),
        )
        .await;
    match lab.engine {
        Engine::Sqlite => {
            let report = lab.confirm(proposed.unwrap()).await.unwrap();
            assert!(report.undoable);
            assert_eq!(lab.text(&all).await.len(), 4);
            lab.undo(&report.change_id).await;
            assert_eq!(lab.text(&all).await, before);
        }
        _ => assert_eq!(
            proposed.unwrap_err().code,
            ErrorCode::Validation,
            "{:?}",
            lab.engine
        ),
    }
}

async fn ddl_keeps_definitions(lab: &Lab) {
    let t = lab.items().await;
    let view = lab.table("dv");
    let log = lab.table("dlog");
    let (trigger, drop_trigger, drop_index): (String, String, String) = match lab.engine {
        Engine::Sqlite => (
            format!(
                "CREATE TRIGGER {tag}_dtr AFTER UPDATE ON {t} BEGIN INSERT INTO {log} (note) VALUES ('u'); END",
                tag = lab.tag
            ),
            format!("DROP TRIGGER {tag}_dtr", tag = lab.tag),
            format!("DROP INDEX {tag}_dix", tag = lab.tag),
        ),
        Engine::Mysql => (
            format!(
                "CREATE TRIGGER `{tag}_dtr` AFTER UPDATE ON {t} FOR EACH ROW INSERT INTO {log} (note) VALUES ('u')",
                tag = lab.tag
            ),
            format!("DROP TRIGGER `{tag}_dtr`", tag = lab.tag),
            // MySQL 删索引走 ALTER TABLE：保护它的就是表的整表快照
            format!("ALTER TABLE {t} DROP INDEX `{tag}_dix`", tag = lab.tag),
        ),
        Engine::Postgres => (
            format!(
                "CREATE OR REPLACE FUNCTION {scope}.{tag}_dtr_fn() RETURNS trigger LANGUAGE plpgsql \
                 AS $$ BEGIN INSERT INTO {log} (note) VALUES ('u'); RETURN NEW; END $$; \
                 CREATE TRIGGER {tag}_dtr AFTER UPDATE ON {t} FOR EACH ROW EXECUTE FUNCTION {scope}.{tag}_dtr_fn()",
                tag = lab.tag,
                scope = lab.scope
            ),
            format!("DROP TRIGGER {tag}_dtr ON {t}", tag = lab.tag),
            // 索引在测试用的模式里：连接的搜索路径不包含它，语句得写全名
            format!("DROP INDEX {scope}.{tag}_dix", tag = lab.tag, scope = lab.scope),
        ),
    };
    lab.exec(&format!(
        "CREATE VIEW {view} AS SELECT id, name FROM {t}; \
         CREATE INDEX {}_dix ON {t} (name); \
         CREATE TABLE {log} (note VARCHAR(50)); {trigger}",
        lab.tag
    ))
    .await;
    lab.remember(&log);

    // 删视图：没有行可留，留下的是定义
    let proposal = lab.propose(&format!("DROP VIEW {view}")).await;
    assert_eq!(proposal.level, Level::L2, "{:?}", proposal.reasons);
    assert_eq!(proposal.tables, vec![view.clone()]);
    assert!(
        proposal
            .protections
            .iter()
            .any(|line| line.contains("留下定义")),
        "{:?}",
        proposal.protections
    );
    let report = lab.confirm(proposal).await.unwrap();
    assert_eq!(report.snapshots.len(), 1);
    let header = lab.safety.snapshot_header(&report.snapshots[0]).unwrap();
    assert!(header.is_definition(), "{:?}", lab.engine);
    assert!(header.ddl.contains("VIEW"), "{}", header.ddl);
    assert!(header.columns.is_empty());
    assert_eq!(
        lab.safety
            .propose_restore(&report.snapshots[0])
            .await
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );

    // SQLite 没有 CREATE OR REPLACE VIEW：其余两种数据库覆盖视图之前留下旧定义
    if lab.engine != Engine::Sqlite {
        lab.exec(&format!("CREATE VIEW {view} AS SELECT id, name FROM {t}"))
            .await;
        // PostgreSQL 不允许替换后少列：新的定义多出一列
        let proposal = lab
            .propose(&format!(
                "CREATE OR REPLACE VIEW {view} AS SELECT id, name, score FROM {t}"
            ))
            .await;
        let report = lab.confirm(proposal).await.unwrap();
        let header = lab.safety.snapshot_header(&report.snapshots[0]).unwrap();
        assert!(
            header.is_definition() && header.ddl.contains("name"),
            "{}",
            header.ddl
        );
        assert!(
            !header.ddl.contains("score"),
            "留下的应当是旧定义：{}",
            header.ddl
        );
    }

    // 删触发器
    let proposal = lab.propose(&drop_trigger).await;
    assert_eq!(proposal.level, Level::L2, "{:?}", proposal.reasons);
    let report = lab.confirm(proposal).await.unwrap();
    let header = lab.safety.snapshot_header(&report.snapshots[0]).unwrap();
    assert!(header.ddl.contains("TRIGGER"), "{}", header.ddl);

    // 删索引：SQLite / PostgreSQL 留索引的定义；MySQL 走表的快照，建表语句里带着索引
    let proposal = lab.propose(&drop_index).await;
    let report = lab.confirm(proposal).await.unwrap();
    let header = lab.safety.snapshot_header(&report.snapshots[0]).unwrap();
    if lab.engine == Engine::Mysql {
        assert!(
            !header.is_definition() && header.ddl.contains("dix"),
            "{}",
            header.ddl
        );
    } else {
        assert!(
            header.is_definition() && header.ddl.contains("INDEX"),
            "{}",
            header.ddl
        );
    }

    // 删表时挂在表上的触发器跟着没了：定义附在表的快照里（PostgreSQL 重建的建表语句本来就带着触发器）
    lab.exec(&trigger).await;
    lab.remember(&t);
    let drop_table = if lab.engine == Engine::Postgres {
        // PostgreSQL 里视图依赖着这张表：带上 CASCADE 才能删，连带删掉的视图同样留下定义
        format!("DROP TABLE {t} CASCADE")
    } else {
        format!("DROP TABLE {t}")
    };
    let proposal = lab.propose(&drop_table).await;
    assert!(
        proposal
            .reasons
            .iter()
            .any(|reason| reason.contains("删除表")),
        "{:?}",
        proposal.reasons
    );
    let cascades = proposal
        .reasons
        .iter()
        .any(|reason| reason.contains("CASCADE"));
    let tables = proposal.tables.clone();
    let report = lab.confirm(proposal).await.unwrap();
    let mut headers = Vec::new();
    for id in &report.snapshots {
        headers.push(lab.safety.snapshot_header(id).unwrap());
    }
    let table = headers
        .iter()
        .find(|header| !header.is_definition())
        .expect("表的快照");
    assert!(table.ddl.contains("TRIGGER"), "{}", table.ddl);
    if lab.engine == Engine::Postgres {
        assert!(cascades, "{:?}", lab.engine);
        assert!(tables.contains(&view), "{tables:?}");
        let dependent = headers
            .iter()
            .find(|header| header.is_definition())
            .expect("连带删掉的视图的定义");
        assert!(dependent.ddl.contains("VIEW"), "{}", dependent.ddl);
    }

    // 函数与存储过程：MySQL / PostgreSQL 删除前留下定义；SQLite 不支持直接拒绝
    if lab.engine == Engine::Sqlite {
        for statement in [
            "DROP FUNCTION nope",
            "DROP PROCEDURE nope",
            "DROP SEQUENCE nope_seq",
        ] {
            let err = lab
                .safety
                .propose_sql(&lab.id, Source::Editor, statement, &[])
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Blocked, "{statement}: {err}");
        }
        let err = lab
            .safety
            .propose_sql(&lab.id, Source::Editor, "DROP DATABASE nope", &[])
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Blocked);
    } else {
        // 序列的定义仍然取不到：不执行
        let err = lab
            .safety
            .propose_sql(&lab.id, Source::Editor, "DROP SEQUENCE nope_seq", &[])
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Blocked, "{err}");

        // 删函数、删存储过程：执行前留下定义快照
        let (create_fn, drop_fn, create_pr, drop_pr) = match lab.engine {
            Engine::Mysql => (
                format!(
                    "CREATE FUNCTION `{scope}`.`{tag}_fn`(n INT) RETURNS INT DETERMINISTIC RETURN n + 10",
                    scope = lab.scope,
                    tag = lab.tag
                ),
                format!("DROP FUNCTION `{scope}`.`{tag}_fn`", scope = lab.scope, tag = lab.tag),
                format!(
                    "CREATE PROCEDURE `{scope}`.`{tag}_pr`(IN n INT) BEGIN SELECT n; END",
                    scope = lab.scope,
                    tag = lab.tag
                ),
                format!("DROP PROCEDURE `{scope}`.`{tag}_pr`", scope = lab.scope, tag = lab.tag),
            ),
            Engine::Postgres => (
                format!(
                    "CREATE FUNCTION {scope}.{tag}_fn(n int) RETURNS int LANGUAGE sql AS $$ SELECT n + 10 $$",
                    scope = lab.scope,
                    tag = lab.tag
                ),
                format!("DROP FUNCTION {scope}.{tag}_fn(int)", scope = lab.scope, tag = lab.tag),
                format!(
                    "CREATE PROCEDURE {scope}.{tag}_pr(IN n int) LANGUAGE plpgsql AS $$ BEGIN PERFORM n; END; $$",
                    scope = lab.scope,
                    tag = lab.tag
                ),
                format!("DROP PROCEDURE {scope}.{tag}_pr(int)", scope = lab.scope, tag = lab.tag),
            ),
            Engine::Sqlite => unreachable!(),
        };
        lab.exec(&create_fn).await;
        lab.exec(&create_pr).await;

        let proposal = lab.propose(&drop_fn).await;
        assert_eq!(proposal.level, Level::L2, "{:?}", proposal.reasons);
        assert!(
            proposal
                .protections
                .iter()
                .any(|line| line.contains("留下定义")),
            "{:?}",
            proposal.protections
        );
        let report = lab.confirm(proposal).await.unwrap();
        assert_eq!(report.snapshots.len(), 1);
        let header = lab.safety.snapshot_header(&report.snapshots[0]).unwrap();
        assert!(
            header.is_definition() && header.ddl.contains("FUNCTION"),
            "{}",
            header.ddl
        );

        let proposal = lab.propose(&drop_pr).await;
        assert_eq!(proposal.level, Level::L2, "{:?}", proposal.reasons);
        let report = lab.confirm(proposal).await.unwrap();
        assert_eq!(report.snapshots.len(), 1);
        let header = lab.safety.snapshot_header(&report.snapshots[0]).unwrap();
        assert!(
            header.is_definition() && header.ddl.contains("PROCEDURE"),
            "{}",
            header.ddl
        );

        // PostgreSQL 额外验证：重载函数按签名精准留底、以及 DROP FUNCTION … CASCADE 顺带留住依赖触发器和视图
        if lab.engine == Engine::Postgres {
            let scope = &lab.scope;
            let tag = &lab.tag;
            lab.exec(&format!(
                "CREATE FUNCTION {scope}.{tag}_ov(n int) RETURNS int LANGUAGE sql AS $$ SELECT n + 1 $$; \
                 CREATE FUNCTION {scope}.{tag}_ov(a int, b text) RETURNS text LANGUAGE sql AS $$ SELECT b || a::text $$; \
                 CREATE VIEW {scope}.{tag}_ov_view AS SELECT {scope}.{tag}_ov(1) AS v; \
                 CREATE TABLE {scope}.{tag}_ov_t (id int); \
                 CREATE FUNCTION {scope}.{tag}_ov_trg_fn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$; \
                 CREATE TRIGGER {tag}_ov_trg BEFORE INSERT ON {scope}.{tag}_ov_t FOR EACH ROW EXECUTE FUNCTION {scope}.{tag}_ov_trg_fn();"
            ))
            .await;

            // 只删双参重载：单参重载照常存在
            let proposal = lab
                .propose(&format!("DROP FUNCTION {scope}.{tag}_ov(int, text)"))
                .await;
            let report = lab.confirm(proposal).await.unwrap();
            assert_eq!(report.snapshots.len(), 1);
            let header = lab.safety.snapshot_header(&report.snapshots[0]).unwrap();
            assert!(header.ddl.contains("b text"), "{}", header.ddl);

            // CASCADE 删单参重载：顺带把依赖它的视图也留下定义
            let proposal = lab
                .propose(&format!("DROP FUNCTION {scope}.{tag}_ov(int) CASCADE"))
                .await;
            assert!(
                proposal.reasons.iter().any(|r| r.contains("CASCADE")),
                "{:?}",
                proposal.reasons
            );
            let report = lab.confirm(proposal).await.unwrap();
            assert_eq!(report.snapshots.len(), 2, "函数 + 依赖视图都要留定义");
            let ddls: Vec<String> = report
                .snapshots
                .iter()
                .map(|id| lab.safety.snapshot_header(id).unwrap().ddl)
                .collect();
            assert!(ddls.iter().any(|d| d.contains("FUNCTION")), "{ddls:?}");
            assert!(ddls.iter().any(|d| d.contains("VIEW")), "{ddls:?}");

            // CASCADE 删触发器函数：顺带把依赖它的触发器留下定义
            let proposal = lab
                .propose(&format!("DROP FUNCTION {scope}.{tag}_ov_trg_fn() CASCADE"))
                .await;
            let report = lab.confirm(proposal).await.unwrap();
            assert_eq!(
                report.snapshots.len(),
                2,
                "触发器函数 + 依赖触发器都要留定义"
            );
            let ddls: Vec<String> = report
                .snapshots
                .iter()
                .map(|id| lab.safety.snapshot_header(id).unwrap().ddl)
                .collect();
            assert!(ddls.iter().any(|d| d.contains("FUNCTION")), "{ddls:?}");
            assert!(ddls.iter().any(|d| d.contains("TRIGGER")), "{ddls:?}");
        }
    }
}

async fn row_threshold(lab: &Lab) {
    let t = lab.items().await;
    lab.settings
        .save_override(
            &lab.id,
            ThresholdsOverride {
                affected_row_threshold: Some(1),
                ..ThresholdsOverride::default()
            },
        )
        .unwrap();
    // 阈值是 1 行：改两行的网格编辑、命中两行的 UPDATE 都升到 L2
    let proposal = lab
        .safety
        .propose_grid(
            &lab.id,
            &changeset(
                &t,
                vec![
                    update(1, &[("score", DbValue::Int(1))]),
                    update(2, &[("score", DbValue::Int(1))]),
                ],
                Vec::new(),
                Vec::new(),
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        proposal.level,
        Level::L2,
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert!(proposal
        .reasons
        .iter()
        .any(|reason| reason.contains("阈值")));
    assert!(!proposal.undoable);
    let proposal = lab
        .propose(&format!("UPDATE {t} SET score = 1 WHERE score IS NOT NULL"))
        .await;
    assert_eq!(
        (proposal.level, proposal.estimated_rows),
        (Level::L2, 2),
        "{:?}",
        lab.engine
    );
    // 只改一行：仍然是 L1
    let proposal = lab
        .propose(&format!("UPDATE {t} SET score = 1 WHERE id = 3"))
        .await;
    assert_eq!(
        proposal.level,
        Level::L1,
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
}

/// 快照目录里的文件名。
fn snapshot_files(lab: &Lab) -> Vec<String> {
    std::fs::read_dir(lab.dir.path().join("snapshots"))
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

async fn prune(lab: &Lab) {
    let t = lab.items().await;
    lab.run(&format!("UPDATE {t} SET score = 0")).await;
    lab.run(&format!("DELETE FROM {t} WHERE id = 2")).await;
    lab.grid(changeset(
        &t,
        vec![update(1, &[("name", text("x"))])],
        Vec::new(),
        Vec::new(),
    ))
    .await;
    let usage = lab.safety.usage().unwrap();
    assert_eq!((usage.changes, usage.snapshots), (3, 1), "{:?}", lab.engine);
    assert!(
        usage.snapshot_bytes > 0 && usage.audit_bytes > 0,
        "{usage:?}"
    );
    // 刚写了一半就崩溃留下的文件：还很新，不当作遗留
    let orphan = lab.dir.path().join("snapshots").join("orphan.ndjson.gz");
    std::fs::write(&orphan, b"half-written").unwrap();
    assert_eq!(snapshot_files(lab).len(), 2, "{:?}", lab.engine);
    // 还在保留期内：什么都不删
    let report = lab.safety.prune().unwrap();
    assert_eq!(
        (report.removed_changes, report.removed_snapshots),
        (0, 0),
        "{report:?}"
    );
    assert_eq!(
        lab.safety.history(Some(&lab.id), 10).unwrap().len(),
        3,
        "{:?}",
        lab.engine
    );

    // 过了保留期：记录、回收站条目、快照文件一起清掉；放够久的遗留文件也一并删
    let long_ago = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(365 * 24 * 60 * 60);
    std::fs::File::options()
        .write(true)
        .open(&orphan)
        .unwrap()
        .set_modified(long_ago)
        .unwrap();
    lab.safety.audit().unwrap().backdate().unwrap();
    let report = lab.safety.prune().unwrap();
    assert_eq!(
        (report.removed_changes, report.removed_snapshots),
        (3, 2),
        "{report:?}"
    );
    assert!(
        snapshot_files(lab).is_empty(),
        "快照文件要从磁盘上删掉：{:?}",
        snapshot_files(lab)
    );
    assert!(lab.safety.history(Some(&lab.id), 10).unwrap().is_empty());
    assert!(lab.safety.snapshots(&lab.id).unwrap().is_empty());
    assert!(
        lab.safety.recycle(&lab.id).unwrap().is_empty(),
        "回收站条目跟着记录一起清"
    );
    assert!(lab.safety.last_undoable(&lab.id).unwrap().is_none());
    let usage = lab.safety.usage().unwrap();
    assert_eq!(
        (usage.changes, usage.snapshots, usage.snapshot_bytes),
        (0, 0, 0)
    );
    // 审计库照常可用
    lab.run(&format!("UPDATE {t} SET score = 7 WHERE id = 1"))
        .await;
    assert_eq!(
        lab.safety.history(Some(&lab.id), 10).unwrap().len(),
        1,
        "{:?}",
        lab.engine
    );
}

/// 审计库打不开、不是自己的、或者坏了：写入全部暂停，读取照常，文件一个字节都不动。
#[tokio::test]
async fn a_broken_audit_database_pauses_every_write() {
    // 别人的 SQLite 文件：里面有一张无关的表
    let foreign = {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("foreign.db");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE stuff (x)")
            .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        drop(dir);
        bytes
    };
    for (what, bytes) in [
        (
            "不是数据库的文件",
            &b"this is not a sqlite file at all, really"[..],
        ),
        ("别人的数据库", foreign.as_slice()),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("harbor.db"), bytes).unwrap();
        let lab = Lab::open_in(dir, Engine::Sqlite).await;
        let t = lab.items().await;
        let before = lab.dump(&t).await;

        let err = lab
            .safety
            .propose_grid(
                &lab.id,
                &changeset(
                    &t,
                    vec![update(1, &[("score", DbValue::Int(1))])],
                    Vec::new(),
                    Vec::new(),
                ),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Config, "{what} → {err}");
        assert!(err.message.contains("审计库不可用"), "{what} → {err}");
        let err = lab
            .safety
            .propose_sql(&lab.id, Source::Editor, &format!("DELETE FROM {t}"), &[])
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Config, "{what} → {err}");
        // 数据生成器同样：审计不了就不生成，也不留暂存文件
        let err = lab
            .safety
            .propose_generate(
                &lab.id,
                generated(&t, 3, "审计", LoadMode::Append, items_rules()),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Config, "{what} → {err}");
        assert!(err.message.contains("审计库不可用"), "{what} → {err}");
        assert_eq!(staged_files(&lab), 0, "{what}：审计不了就不生成");
        // 可视化改表同样：审计不了就不评估
        let err = lab
            .safety
            .propose_alter(&lab.id, &t, &[add("audit_extra", "TEXT", true, None)])
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Config, "{what} → {err}");
        assert!(err.message.contains("审计库不可用"), "{what} → {err}");
        // 批量写入的通道自己也不放过：不经入口，直接拿着一份暂存好的行来评估，同样被拒
        let err = lab
            .safety
            .propose_load(
                Source::Import,
                &lab.id,
                LoadRequest {
                    target: LoadTarget {
                        table: t.clone(),
                        columns: vec![1],
                        mode: LoadMode::Append,
                    },
                    staged: stage(&lab, &t, &[1], &[vec![Some("审计不了")]]).await,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Config, "{what} → {err}");
        assert_eq!(
            staged_files(&lab),
            0,
            "{what}：通道自己拒绝时也不留暂存文件"
        );
        assert_eq!(
            lab.safety.history(Some(&lab.id), 10).unwrap_err().code,
            ErrorCode::Config
        );
        assert_eq!(lab.safety.usage().unwrap_err().code, ErrorCode::Config);
        // 读取照常
        assert_eq!(lab.dump(&t).await, before, "{what}");
        assert!(matches!(
            lab.safety
                .propose_sql(&lab.id, Source::Editor, &format!("SELECT id FROM {t}"), &[])
                .await,
            Ok(SqlOutcome::Results { .. })
        ));
        // 文件原样：没有被重建，也没有被改写
        assert_eq!(
            std::fs::read(lab.dir.path().join("harbor.db")).unwrap(),
            bytes,
            "{what}"
        );
    }
}

/// 删掉整个模式：里面的每张表都要先留快照（MySQL 的夹具账号没有建库权限，这里只跑 PostgreSQL）。
#[tokio::test]
async fn dropping_a_scope_snapshots_every_table_inside() {
    if !engines().contains(&Engine::Postgres) {
        return;
    }
    let lab = Lab::open(Engine::Postgres).await;
    let scope = format!("{}_doomed", lab.tag);
    lab.exec(&format!(
        "CREATE SCHEMA {scope}; \
         CREATE TABLE {scope}.one (id INT PRIMARY KEY, v VARCHAR(20)); \
         INSERT INTO {scope}.one (id, v) VALUES (1, 'x'); \
         CREATE TABLE {scope}.two (id INT PRIMARY KEY); \
         CREATE VIEW {scope}.onesy AS SELECT v FROM {scope}.one; \
         CREATE FUNCTION {scope}.helper() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$; \
         CREATE SEQUENCE {scope}.seq"
    ))
    .await;

    let proposal = lab.propose(&format!("DROP SCHEMA {scope} CASCADE")).await;
    assert_eq!(proposal.level, Level::L3, "{:?}", proposal.reasons);
    assert_eq!(proposal.confirmation, Confirmation::DatabaseName);
    assert!(
        proposal.tables.contains(&format!("{scope}.one"))
            && proposal.tables.contains(&format!("{scope}.onesy"))
            && proposal.tables.contains(&format!("{scope}.helper()")),
        "{:?}",
        proposal.tables
    );
    // 提议里说清楚了快照覆盖什么、不覆盖什么（视图和函数现在都留底，序列不留底）
    assert!(
        proposal
            .reasons
            .iter()
            .any(|reason| reason.contains("另有 1 个序列")),
        "{:?}",
        proposal.reasons
    );
    let report = lab.confirm(proposal).await.unwrap();
    assert_eq!(report.snapshots.len(), 4, "{:?}", report.snapshots);
    assert_eq!(
        lab.text(&format!(
            "SELECT count(*) FROM pg_namespace WHERE nspname = '{scope}'"
        ))
        .await,
        vec![vec!["0"]],
        "模式确实没了"
    );
    // 快照还在：表带着建表语句，视图与函数带着定义；表没了也认得出怎么重建
    let snapshots = lab.safety.snapshots(&lab.id).unwrap();
    assert_eq!(snapshots.len(), 4);
    let mut views = 0;
    let mut functions = 0;
    let mut tables = 0;
    for snapshot in &snapshots {
        let header = lab.safety.snapshot_header(&snapshot.id).unwrap();
        if header.is_definition() {
            if header.ddl.contains("VIEW") {
                views += 1;
            } else if header.ddl.contains("FUNCTION") {
                functions += 1;
            } else {
                panic!("未知定义快照：{}", header.ddl);
            }
            assert!(header.columns.is_empty());
            // 定义快照没有数据可"恢复"
            assert_eq!(
                lab.safety
                    .propose_restore(&snapshot.id)
                    .await
                    .unwrap_err()
                    .code,
                ErrorCode::Validation
            );
        } else {
            tables += 1;
            assert!(header.ddl.contains("CREATE TABLE"), "{}", header.ddl);
        }
    }
    assert_eq!((tables, views, functions), (2, 1, 1));
    lab.clean().await;
}

#[tokio::test]
async fn foreign_keys_without_cascades_are_not_side_effects() {
    let lab = Lab::open(Engine::Sqlite).await;
    let parent = lab.table("noparent");
    let child = lab.table("nochild");
    lab.exec(&format!(
        "CREATE TABLE {parent} (id INT PRIMARY KEY); \
         CREATE TABLE {child} (id INT PRIMARY KEY, parent_id INT, \
             FOREIGN KEY (parent_id) REFERENCES {parent} (id)); \
         INSERT INTO {parent} (id) VALUES (1), (2); INSERT INTO {child} (id, parent_id) VALUES (10, 1)"
    ))
    .await;
    // 没有 ON DELETE CASCADE：删掉没有子行的父行什么都不会连带发生，逐行留底就够了
    let proposal = lab
        .propose(&format!("DELETE FROM {parent} WHERE id = 2"))
        .await;
    assert_eq!(proposal.level, Level::L1, "{:?}", proposal.reasons);
    assert!(proposal.undoable);
    let report = lab.confirm(proposal).await.unwrap();
    assert!(report.undoable);
    lab.undo(&report.change_id).await;
    // 有子行的父行：外键检查拦住这次删除，事务整体回滚，什么都没有改动
    let proposal = lab
        .propose(&format!("DELETE FROM {parent} WHERE id = 1"))
        .await;
    let err = lab.confirm(proposal).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Database, "{err}");
    let failed = lab.safety.history(Some(&lab.id), 10).unwrap();
    assert!(
        failed.iter().any(|record| record.status == Status::Failed),
        "{:?}",
        lab.engine
    );
    assert_eq!(
        lab.text(&format!("SELECT id FROM {parent} ORDER BY id"))
            .await,
        vec![vec!["1"], vec!["2"]]
    );
}

/// 语句里带着口令（建账号、改口令）：提议、历史、审计库的文件里都不能留下它。
/// 三种数据库里只有 PostgreSQL 的夹具账号建得了角色，这里只跑 PostgreSQL。
#[tokio::test]
async fn credentials_never_reach_the_history_or_the_audit_file() {
    if !engines().contains(&Engine::Postgres) {
        return;
    }
    let lab = Lab::open(Engine::Postgres).await;
    let role = format!("{}_withpw", lab.tag);
    let secret = format!("S3cret-{}-x", lab.tag);
    let sql = format!("CREATE ROLE {role} LOGIN PASSWORD '{secret}'");

    // 给人看的提议里，口令已经换成占位说明
    let proposal = lab.propose(&sql).await;
    assert_eq!(proposal.level, Level::L3, "{:?}", proposal.reasons);
    assert_eq!(proposal.confirmation, Confirmation::DatabaseName);
    assert!(
        proposal.statements[0].contains("'〈口令已隐藏〉'"),
        "{}",
        proposal.statements[0]
    );
    assert!(!format!("{proposal:?}").contains(&secret), "{proposal:?}");
    lab.confirm(proposal).await.unwrap();

    // 同一句再执行一次会失败：失败的那条记录同样只有脱敏后的语句
    let proposal = lab.propose(&sql).await;
    let err = lab.confirm(proposal).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Database, "{err}");
    let history = lab.safety.history(Some(&lab.id), 10).unwrap();
    assert_eq!(history.len(), 2, "{history:?}");
    assert_eq!(history[0].status, Status::Failed);
    assert!(!format!("{history:?}").contains(&secret), "{history:?}");
    for record in &history {
        let detail = lab.safety.change_detail(&record.id).unwrap();
        assert!(!format!("{detail:?}").contains(&secret), "{detail:?}");
    }

    // 不经过闸门，直接看审计库的文件（连同预写日志）：整个文件里找不到口令
    for entry in std::fs::read_dir(lab.dir.path()).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.starts_with("harbor.db") {
            let bytes = std::fs::read(&path).unwrap();
            assert!(
                !bytes
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes()),
                "{name} 里有口令"
            );
        }
    }

    lab.exec(&format!("DROP ROLE {role}")).await;
    lab.clean().await;
}

/// 提交途中连接断了：审计里如实记成"结果未知"，不猜成功也不猜失败；连接换了一条新的，照常可用。
/// 用触发器让自己这条连接在写入时断掉（与驱动测试同一个办法，结果确定），这里只跑 PostgreSQL。
#[tokio::test]
async fn a_write_interrupted_by_a_lost_connection_is_recorded_as_unknown() {
    if !engines().contains(&Engine::Postgres) {
        return;
    }
    let lab = Lab::open(Engine::Postgres).await;
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    lab.exec(&format!(
        "CREATE FUNCTION {scope}.kill_self() RETURNS trigger AS $$
           BEGIN PERFORM pg_terminate_backend(pg_backend_pid()); RETURN NEW; END $$ LANGUAGE plpgsql;
         CREATE TRIGGER kill_on_update BEFORE UPDATE ON {t}
           FOR EACH ROW EXECUTE FUNCTION {scope}.kill_self()",
        scope = lab.scope
    ))
    .await;

    let proposal = lab
        .propose(&format!("UPDATE {t} SET score = 99 WHERE id = 1"))
        .await;
    let err = lab.confirm(proposal).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Connection, "{err}");
    assert_eq!(
        err.details
            .as_ref()
            .and_then(|details| details.get("outcome"))
            .and_then(|outcome| outcome.as_str()),
        Some("unknown")
    );
    // 审计里是"未知"：有没有生效要用户自己核对
    let history = lab.safety.history(Some(&lab.id), 10).unwrap();
    assert_eq!(history.len(), 1, "{history:?}");
    assert_eq!(history[0].status, Status::Unknown);
    assert!(!history[0].undoable);
    assert!(history[0].error.is_some());
    // 这次写入实际没有生效（事务随连接一起没了）：核对连接读出来与之前逐格相同
    assert_eq!(lab.dump(&t).await, before);
    // 连接换了一条新的：读和写照常
    assert!(matches!(
        lab.safety
            .propose_sql(&lab.id, Source::Editor, &format!("SELECT id FROM {t}"), &[])
            .await,
        Ok(SqlOutcome::Results { .. })
    ));
    lab.exec(&format!("DROP TRIGGER kill_on_update ON {t}"))
        .await;
    lab.run(&format!("UPDATE {t} SET score = 1 WHERE id = 1"))
        .await;
    assert_eq!(lab.dump(&t).await[0][2], "1");
    lab.clean().await;
}

// ---------------------------------------------------------------------------
// 批量写入：导入走的那条路（safety::load）
// ---------------------------------------------------------------------------

use crate::drivers::{CellKind, DbCell};
use crate::safety::{
    load::{
        batch_rows, column_kind, typed_cell, LoadMode, LoadRequest, LoadTarget, MAX_LOAD_ROWS,
        MAX_STAGED_BYTES, SINGLE_ROW_CAP,
    },
    snapshot::{Staged, StagingStore},
};

/// 暂存目录里还剩几个文件。提议被执行、放弃或过期之后应当一个不剩。
fn staged_files(lab: &Lab) -> usize {
    std::fs::read_dir(lab.dir.path().join("staging"))
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".ndjson.gz"))
                .count()
        })
        .unwrap_or(0)
}

/// 把几行文本值按目标列的类型校验后暂存起来。`rows` 的每一行与 `columns`（列的下标）一一对应。
async fn stage(lab: &Lab, table: &str, columns: &[usize], rows: &[Vec<Option<&str>>]) -> Staged {
    let image = lab.session().image_table(table).await.unwrap();
    let store = StagingStore::new(lab.dir.path().join("staging"));
    let names: Vec<String> = columns
        .iter()
        .map(|&index| image.info.columns[index].name.clone())
        .collect();
    let mut staging = store.create(table, names).unwrap();
    for row in rows {
        assert_eq!(row.len(), columns.len(), "每一行的格数要与列数一致");
        let cells: Vec<DbCell> = row
            .iter()
            .zip(columns)
            .map(|(text, &index)| typed_cell(column_kind(&image, index), *text).unwrap())
            .collect();
        staging.push(&cells, MAX_STAGED_BYTES).unwrap();
    }
    staging.finish().unwrap()
}

/// 评估一次批量写入，拿到提议（不确认）。
async fn load(
    lab: &Lab,
    table: &str,
    columns: &[usize],
    rows: &[Vec<Option<&str>>],
    mode: LoadMode,
) -> Proposal {
    let staged = stage(lab, table, columns, rows).await;
    lab.safety
        .propose_load(
            Source::Import,
            &lab.id,
            LoadRequest {
                target: LoadTarget {
                    table: table.to_string(),
                    columns: columns.to_vec(),
                    mode,
                },
                staged,
            },
        )
        .await
        .unwrap()
}

/// `items` 表里某一列的文本值，按主键排序。
async fn names(lab: &Lab, table: &str, column: &str) -> Vec<Vec<String>> {
    lab.text(&format!("SELECT {column} FROM {table} ORDER BY id"))
        .await
}

/// 一行要导入的数据：主键、名字、分数、比例、备注。其余的列（二进制、时间）不写。
fn imported(
    id: i64,
    name: &str,
    score: Option<i64>,
    ratio: Option<&str>,
    note: Option<&str>,
) -> Vec<Option<String>> {
    vec![
        Some(id.to_string()),
        Some(name.to_string()),
        score.map(|value| value.to_string()),
        ratio.map(str::to_string),
        note.map(str::to_string),
    ]
}

/// 文本行：`imported` 的借用版。
fn owned(rows: &[Vec<Option<String>>]) -> Vec<Vec<Option<&str>>> {
    rows.iter()
        .map(|row| row.iter().map(|cell| cell.as_deref()).collect())
        .collect()
}

/// 主键值都在数据里的批量写入：低风险、逐行留底、可以撤销；行数不多，卡片上是摘要加样例。
async fn load_with_keys(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    let data = vec![
        imported(11, "导入甲", Some(1), Some("0.5"), None),
        imported(12, "导入乙 '引号' ?", None, Some("-1.25"), Some("备注")),
        imported(13, "导入丙 🙂", Some(-7), None, Some("多行\n文本")),
    ];
    let rows = owned(&data);
    let proposal = load(lab, &t, &[0, 1, 2, 3, 4], &rows, LoadMode::Append).await;
    assert_eq!(
        (
            proposal.level,
            proposal.undoable,
            proposal.estimated_rows as usize
        ),
        (Level::L1, true, 3),
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert_eq!(proposal.source, Source::Import);
    assert_eq!(proposal.confirmation, Confirmation::None);
    assert!(proposal.tables.contains(&t), "{:?}", proposal.tables);
    // 卡片上：一条摘要，带样例和行数——执行的正是它描述的那三行
    assert_eq!(proposal.statements.len(), 1, "{:?}", proposal.statements);
    let summary = &proposal.statements[0];
    for part in ["INSERT INTO", "导入甲", "导入丙 🙂", "共 3 行", "一个事务"] {
        assert!(summary.contains(part), "摘要里缺少「{part}」：{summary}");
    }
    assert!(staged_files(lab) == 1, "等确认的提议，它的暂存文件应当在");
    let report = lab.confirm(proposal).await.unwrap();
    assert_eq!(report.rows_affected, 3);
    assert!(report.undoable && report.snapshots.is_empty());
    assert_eq!(staged_files(lab), 0, "执行完之后暂存文件应当删掉");
    // 独立核对：三行都在，值就是交上去的那些。核对语句在 PostgreSQL 上按输出列（文本）排序，
    // 导入的主键会排到原有行的前面，所以按主键把新导入的行挑出来再比
    let after = lab.dump(&t).await;
    assert_eq!(after.len(), before.len() + 3, "{after:?}");
    let original: Vec<i64> = before.iter().map(|row| row[0].parse().unwrap()).collect();
    let (mut kept, mut added): (Vec<Vec<String>>, Vec<Vec<String>>) = after
        .into_iter()
        .partition(|row| original.contains(&row[0].parse().unwrap()));
    kept.sort();
    let mut before_sorted = before.clone();
    before_sorted.sort();
    assert_eq!(
        kept, before_sorted,
        "{:?}: {kept:?} 对比 {before_sorted:?}",
        lab.engine
    );
    added.sort();
    assert_eq!(
        added.iter().map(|row| row[1].clone()).collect::<Vec<_>>(),
        vec!["导入甲", "导入乙 '引号' ?", "导入丙 🙂"]
    );
    assert_eq!(added[1][3], "-1.25", "{added:?}");
    // 历史里：一条记录，语句是那条摘要，影响行数是全部的行
    let detail = lab.safety.change_detail(&report.change_id).unwrap();
    assert_eq!(detail.record.statements.len(), 1);
    assert_eq!(detail.record.statements[0].affected, 3);
    assert_eq!(detail.record.source, Source::Import);
    assert_eq!(detail.record.kind, "insert");
    // 撤销：三行都没了，表与导入之前逐格相同
    lab.undo(&report.change_id).await;
    assert_eq!(lab.dump(&t).await, before_sorted);
}

/// 主键由数据库生成、行数不多：逐行写入、逐行读回，同样可以撤销。
async fn load_without_keys(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    let data: Vec<Vec<Option<String>>> = (0..4)
        .map(|index| {
            vec![
                Some(format!("生成 {index}")),
                Some(index.to_string()),
                None,
                None,
            ]
        })
        .collect();
    let rows = owned(&data);
    let proposal = load(lab, &t, &[1, 2, 3, 4], &rows, LoadMode::Append).await;
    assert_eq!(
        (proposal.level, proposal.undoable),
        (Level::L1, true),
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert!(
        proposal
            .reasons
            .iter()
            .any(|reason| reason.contains("读回")),
        "{:?}",
        proposal.reasons
    );
    assert!(
        proposal.statements[0].contains("逐行写入"),
        "{}",
        proposal.statements[0]
    );
    let report = lab.confirm(proposal).await.unwrap();
    assert_eq!(report.rows_affected, 4);
    // 主键是数据库接着往下生成的
    let ids = lab
        .text(&format!("SELECT id FROM {t} ORDER BY id DESC LIMIT 4"))
        .await;
    assert_eq!(
        ids,
        vec![vec!["7"], vec!["6"], vec!["5"], vec!["4"]],
        "{ids:?}"
    );
    assert_eq!(staged_files(lab), 0);
    lab.undo(&report.change_id).await;
    assert_eq!(lab.dump(&t).await, before);
}

/// 没有主键可用、行数又多：按批写入，不留逐行镜像，保护全靠执行前的整表快照；不能撤销，只能从快照恢复。
async fn big_load_without_keys(lab: &Lab) {
    let t = lab.table("plain");
    lab.exec(&format!("CREATE TABLE {t} (label VARCHAR(40), n INT)"))
        .await;
    lab.remember(&t);
    lab.exec(&format!("INSERT INTO {t} VALUES ('原有', 0)"))
        .await;
    let data: Vec<Vec<Option<String>>> = (0..SINGLE_ROW_CAP + 1)
        .map(|index| vec![Some(format!("行 {index}")), Some(index.to_string())])
        .collect();
    let rows = owned(&data);
    let proposal = load(lab, &t, &[0, 1], &rows, LoadMode::Append).await;
    assert_eq!(
        (
            proposal.level,
            proposal.undoable,
            proposal.tables.contains(&t)
        ),
        (Level::L2, false, true),
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert_eq!(proposal.confirmation, Confirmation::TableName);
    assert!(
        proposal
            .reasons
            .iter()
            .any(|reason| reason.contains("没法读回核对")),
        "{:?}",
        proposal.reasons
    );
    let report = lab.confirm(proposal).await.unwrap();
    assert_eq!(report.rows_affected as usize, SINGLE_ROW_CAP as usize + 1);
    assert_eq!(report.snapshots.len(), 1, "{:?}", report.snapshots);
    let count = lab.text(&format!("SELECT count(*) FROM {t}")).await;
    // 原有的 1 行加上导入的行
    assert_eq!(count, vec![vec![(SINGLE_ROW_CAP + 2).to_string()]]);
    // 不能撤销：撤了会只撤一半；从快照恢复回去
    let err = lab.safety.undo(&report.change_id).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation);
    let proposal = lab
        .safety
        .propose_restore(&report.snapshots[0])
        .await
        .unwrap();
    let report = lab.confirm(proposal).await.unwrap();
    // 删掉原有的 1 行加导入的 501 行，再从快照写回 1 行
    assert_eq!(report.rows_affected as usize, SINGLE_ROW_CAP as usize + 3);
    let after = lab.text(&format!("SELECT label FROM {t}")).await;
    assert_eq!(after, vec![vec!["原有"]]);
}

/// 服务器（这里是触发器）在写入的途中把值改了：读回核对当场发现，整体回滚，一行都不留。
async fn changed_behind_the_write(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    // 触发器把每一行新插入的 name 换掉
    let trigger = match lab.engine {
        Engine::Sqlite => format!(
            "CREATE TRIGGER {tag}_rewrite AFTER INSERT ON {t} \
             BEGIN UPDATE {t} SET name = '被改了' WHERE id = NEW.id; END",
            tag = lab.tag
        ),
        Engine::Mysql => format!(
            "CREATE TRIGGER `{tag}_rewrite` BEFORE INSERT ON {t} FOR EACH ROW SET NEW.name = '被改了'",
            tag = lab.tag
        ),
        Engine::Postgres => format!(
            "CREATE FUNCTION {scope}.{tag}_rewrite_fn() RETURNS trigger LANGUAGE plpgsql \
             AS $$ BEGIN NEW.name := '被改了'; RETURN NEW; END $$; \
             CREATE TRIGGER {tag}_rewrite BEFORE INSERT ON {t} FOR EACH ROW \
             EXECUTE FUNCTION {scope}.{tag}_rewrite_fn()",
            tag = lab.tag,
            scope = lab.scope
        ),
    };
    lab.exec(&trigger).await;
    let data = vec![imported(21, "交上去的", Some(1), None, None)];
    let rows = owned(&data);
    let proposal = load(lab, &t, &[0, 1, 2, 3, 4], &rows, LoadMode::Append).await;
    // 表上有触发器：高风险，整表快照
    assert_eq!(proposal.level, Level::L2, "{:?}", proposal.reasons);
    let err = lab.confirm(proposal).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "{:?}: {err}", lab.engine);
    for part in [
        "第 1 行的「name」对不上",
        "交上去的是「交上去的」",
        "表里现在是「被改了」",
    ] {
        assert!(
            err.message.contains(part),
            "缺少「{part}」：{}",
            err.message
        );
    }
    // 独立核对：一行都没写进去，与之前逐格相同
    assert_eq!(lab.dump(&t).await, before);
    let history = lab.safety.history(Some(&lab.id), 10).unwrap();
    assert_eq!(history.len(), 1, "{history:?}");
    assert_eq!(history[0].status, Status::Failed);
    assert!(!history[0].undoable);
    assert_eq!(staged_files(lab), 0);
}

/// 中途有一行写不进去（最后一批里撞了已有的主键）：前面已经写进去的几批一起回滚。
async fn unwritable_row(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    // 250 行：第一批 200 行写得进去，第二批撞上已有的 id = 1
    let mut data: Vec<Vec<Option<String>>> = (0..249)
        .map(|index| {
            imported(
                1000 + index,
                &format!("批量 {index}"),
                Some(index),
                None,
                None,
            )
        })
        .collect();
    data.push(imported(1, "撞车", None, None, None));
    let rows = owned(&data);
    let proposal = load(lab, &t, &[0, 1, 2, 3, 4], &rows, LoadMode::Append).await;
    assert!(
        proposal.statements[0].contains("共 250 行"),
        "{}",
        proposal.statements[0]
    );
    assert!(
        proposal.statements[0].contains("分 2 批"),
        "{}",
        proposal.statements[0]
    );
    let err = lab.confirm(proposal).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Database, "{err}");
    assert_eq!(lab.dump(&t).await, before, "一行都不能留下");
    assert_eq!(staged_files(lab), 0);
    // 不写主键的那一列（NOT NULL，没有默认值）：同样整体回滚
    let data: Vec<Vec<Option<String>>> = (0..3)
        .map(|index| vec![Some(index.to_string()), None])
        .collect();
    let rows = owned(&data);
    let proposal = load(lab, &t, &[2, 4], &rows, LoadMode::Append).await;
    assert!(lab.confirm(proposal).await.is_err());
    assert_eq!(lab.dump(&t).await, before);
}

/// "清空后导入"：现有的行先被清掉，保护靠执行前的整表快照。
async fn load_replace(lab: &Lab) {
    let t = lab.items().await;
    let original = lab.dump(&t).await;
    let data = vec![imported(50, "清空之后", Some(9), None, None)];
    let rows = owned(&data);
    let proposal = load(lab, &t, &[0, 1, 2, 3, 4], &rows, LoadMode::Replace).await;
    assert_eq!(proposal.level, Level::L2, "{:?}", proposal.reasons);
    assert_eq!(proposal.confirmation, Confirmation::TableName);
    assert!(
        proposal.statements[0].starts_with("DELETE FROM"),
        "{:?}",
        proposal.statements
    );
    assert!(
        proposal
            .reasons
            .iter()
            .any(|reason| reason.contains("现有的 3 行")),
        "{:?}",
        proposal.reasons
    );
    let report = lab.confirm(proposal).await.unwrap();
    // 清掉 3 行、写入 1 行
    assert_eq!(report.rows_affected, 4);
    assert_eq!(report.snapshots.len(), 1);
    assert!(!report.undoable);
    let after = names(lab, &t, "name").await;
    assert_eq!(after, vec![vec!["清空之后"]]);
    let proposal = lab
        .safety
        .propose_restore(&report.snapshots[0])
        .await
        .unwrap();
    lab.confirm(proposal).await.unwrap();
    assert_eq!(lab.dump(&t).await, original);
}

/// 逐行留底的行数上限：超过之后照样读回核对，但不留逐行镜像——高风险、整表快照、不能撤销。
async fn beyond_the_row_cap(lab: &Lab) {
    let t = lab.items().await;
    lab.settings
        .save_override(
            &lab.id,
            ThresholdsOverride {
                affected_row_threshold: Some(1),
                ..ThresholdsOverride::default()
            },
        )
        .unwrap();
    let data = vec![
        imported(31, "甲", None, None, None),
        imported(32, "乙", None, None, None),
    ];
    let rows = owned(&data);
    let proposal = load(lab, &t, &[0, 1, 2, 3, 4], &rows, LoadMode::Append).await;
    assert_eq!(proposal.level, Level::L2, "{:?}", proposal.reasons);
    assert!(!proposal.undoable);
    assert!(
        proposal
            .reasons
            .iter()
            .any(|reason| reason.contains("上限 1 行")),
        "{:?}",
        proposal.reasons
    );
    let report = lab.confirm(proposal).await.unwrap();
    assert_eq!(report.snapshots.len(), 1);
    // 没留镜像照样核对：读回的行就是交上去的值
    let found = names(lab, &t, "name").await;
    assert!(found.contains(&vec!["甲".to_string()]) && found.contains(&vec!["乙".to_string()]));
    assert!(lab.safety.undo(&report.change_id).await.is_err());
}

/// 评估阶段的各种拒绝：只读连接、生成列、重复的列、空数据、超过行数上限。没有一样碰到数据库。
async fn refusals_before_the_database(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    let data = vec![imported(41, "甲", None, None, None)];
    let rows = owned(&data);

    // 只读连接
    lab.set_read_only(true).await;
    let staged = stage(lab, &t, &[0, 1, 2, 3, 4], &rows).await;
    let err = lab
        .safety
        .propose_load(
            Source::Import,
            &lab.id,
            LoadRequest {
                target: LoadTarget {
                    table: t.clone(),
                    columns: vec![0, 1, 2, 3, 4],
                    mode: LoadMode::Append,
                },
                staged,
            },
        )
        .await
        .unwrap_err();
    // 闸门对只读连接的拒绝统一是 Blocked（与网格编辑、SQL 写入同一句话）
    assert_eq!(err.code, ErrorCode::Blocked, "{err}");
    assert!(err.message.contains("只读连接"), "{}", err.message);
    assert_eq!(staged_files(lab), 0, "被拒绝的提议不留暂存文件");
    lab.set_read_only(false).await;

    /// 评估时拒绝：错误是 `Validation`，说明里带着 `needle`，暂存文件不留。
    /// 数据按 `staged_columns` 暂存，评估时说的是 `columns`。
    async fn refuse(
        lab: &Lab,
        table: &str,
        rows: &[Vec<Option<&str>>],
        staged_columns: &[usize],
        columns: Vec<usize>,
        needle: &str,
    ) {
        let staged = stage(lab, table, staged_columns, rows).await;
        let err = lab
            .safety
            .propose_load(
                Source::Import,
                &lab.id,
                LoadRequest {
                    target: LoadTarget {
                        table: table.to_string(),
                        columns,
                        mode: LoadMode::Append,
                    },
                    staged,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation, "{err}");
        assert!(
            err.message.contains(needle),
            "缺少「{needle}」：{}",
            err.message
        );
        assert_eq!(staged_files(lab), 0);
    }
    let rows = owned(&data);
    // 同一列写两次
    refuse(
        lab,
        &t,
        &rows,
        &[0, 1, 2, 3, 4],
        vec![0, 1, 1],
        "出现了两次",
    )
    .await;
    // 没说是哪些列
    refuse(
        lab,
        &t,
        &rows,
        &[0, 1, 2, 3, 4],
        Vec::new(),
        "没有指定要写入哪些列",
    )
    .await;
    // 空数据：暂存阶段就拒绝
    let image = lab.session().image_table(&t).await.unwrap();
    let store = StagingStore::new(lab.dir.path().join("staging"));
    let staging = store
        .create(&t, vec![image.info.columns[0].name.clone()])
        .unwrap();
    let err = staging.finish().unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation);
    assert!(err.message.contains("没有可以写入的行"), "{err}");
    assert_eq!(staged_files(lab), 0);
    // 行数超过硬上限
    let mut staging = store
        .create(&t, vec![image.info.columns[1].name.clone()])
        .unwrap();
    for index in 0..=MAX_LOAD_ROWS {
        let cell = typed_cell(CellKind::Text, Some(&format!("行 {index}"))).unwrap();
        staging.push(&[cell], u64::MAX).unwrap();
    }
    let staged = staging.finish().unwrap();
    let err = lab
        .safety
        .propose_load(
            Source::Import,
            &lab.id,
            LoadRequest {
                target: LoadTarget {
                    table: t.clone(),
                    columns: vec![1],
                    mode: LoadMode::Append,
                },
                staged,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation, "{err}");
    assert!(err.message.contains("一次最多写入 1000000 行"), "{err}");
    assert_eq!(staged_files(lab), 0);
    // 放弃一份提议：暂存文件跟着删
    let proposal = load(lab, &t, &[0, 1, 2, 3, 4], &rows, LoadMode::Append).await;
    assert_eq!(staged_files(lab), 1);
    lab.safety.discard(&proposal.id);
    assert_eq!(staged_files(lab), 0);
    // 连接过期也作废：拿放弃了的提议去确认，什么都不执行
    let err = lab
        .safety
        .confirm(&proposal.id, &Acknowledgment::default())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ProposalExpired);
    assert_eq!(lab.dump(&t).await, before);
    assert!(
        lab.safety.history(Some(&lab.id), 10).unwrap().is_empty(),
        "评估阶段不记历史"
    );
}

/// 一行里有一个值不合列的类型：评估阶段（暂存的时候）就报错，说不清是哪一行哪一列的错不收。
#[test]
fn a_value_that_does_not_fit_the_column_is_refused_with_its_row_and_column() {
    assert_eq!(
        typed_cell(CellKind::Int, Some("不是数字")),
        Err("单元格的值无效：不是合法的 64 位整数".to_string())
    );
    assert_eq!(
        typed_cell(CellKind::Numeric, Some("1,000")),
        Err("单元格的值无效：不是合法的十进制数".to_string())
    );
    assert_eq!(
        typed_cell(CellKind::Date, Some("2026/12/31")),
        Err("单元格的值无效：日期应写成 2026-12-31 这样的形式".to_string())
    );
    assert_eq!(
        typed_cell(CellKind::Json, Some("{不是 JSON")),
        Err("单元格的值无效：不是合法的 JSON".to_string())
    );
    // 合法的照常通过；NULL 不看类型
    assert_eq!(
        typed_cell(CellKind::Int, Some("-7")).unwrap(),
        DbValue::Int(-7).to_cell()
    );
    assert_eq!(
        typed_cell(CellKind::Int, None).unwrap(),
        DbValue::Null.to_cell()
    );
    assert_eq!(
        typed_cell(CellKind::Text, Some("什么 都 行")).unwrap().kind,
        CellKind::Text
    );
}

// ---------------------------------------------------------------------------
// 导入：从文件到提议（safety::load::propose_import）
// ---------------------------------------------------------------------------

use crate::import::{ImportMapping, ImportOptions, ImportPreviewRequest, ImportRequest};

/// 在临时目录里写一个导入文件，给出它的绝对路径。
fn import_file(lab: &Lab, name: &str, content: impl AsRef<[u8]>) -> String {
    let path = lab.dir.path().join("imports").join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
    path.to_str().unwrap().to_string()
}

/// 照着预览给出的列写映射：`to` 与预览的列一一对应。
fn mapping(columns: &[&str], to: &[Option<usize>]) -> Vec<ImportMapping> {
    columns
        .iter()
        .zip(to)
        .map(|(from, &to)| ImportMapping {
            from: (*from).to_string(),
            to,
        })
        .collect()
}

fn import_request(
    path: &str,
    table: &str,
    mapping: Vec<ImportMapping>,
    mode: LoadMode,
) -> ImportRequest {
    ImportRequest {
        path: path.to_string(),
        format: None,
        options: ImportOptions::default(),
        table: table.to_string(),
        mapping,
        mode,
    }
}

/// 预览一个文件（列名和前几行）。
fn look_at(path: &str) -> crate::import::ImportPreview {
    crate::import::preview(&ImportPreviewRequest {
        path: path.to_string(),
        format: None,
        options: ImportOptions::default(),
    })
    .unwrap()
}

/// 一个 CSV 从预览到确认：值照文件里的写进去，低风险、可以撤销。
async fn import_csv(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    // 引号里的逗号、换行、两个引号；不带引号的空字段是 NULL；`""` 是空字符串
    let path = import_file(
        lab,
        "new.csv",
        "id,name,score,ratio,note\n21,导入甲,1,0.5,\n22,\"导入乙, 带逗号\",,,\"\"\n23,\"多行\n备注\",-7,-1.25,\"a\"\"b\"\n",
    );
    let shown = look_at(&path);
    assert_eq!(shown.columns, ["id", "name", "score", "ratio", "note"]);
    assert_eq!(
        (shown.format, shown.delimiter.as_deref()),
        (crate::import::ImportFormat::Csv, Some(","))
    );
    assert_eq!(
        shown.sample[1],
        vec![
            Some("22".to_string()),
            Some("导入乙, 带逗号".to_string()),
            None,
            None,
            Some(String::new()),
        ]
    );
    assert_eq!(lab.dump(&t).await, before, "预览不改任何东西");

    let request = import_request(
        &path,
        &t,
        mapping(
            &["id", "name", "score", "ratio", "note"],
            &[Some(0), Some(1), Some(2), Some(3), Some(4)],
        ),
        LoadMode::Append,
    );
    let proposal = lab.safety.propose_import(&lab.id, request).await.unwrap();
    assert_eq!(
        (
            proposal.level,
            proposal.undoable,
            proposal.estimated_rows as usize,
            proposal.source,
        ),
        (Level::L1, true, 3, Source::Import),
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert_eq!(proposal.statements.len(), 1, "{:?}", proposal.statements);
    assert!(
        proposal.statements[0].contains("共 3 行"),
        "{}",
        proposal.statements[0]
    );
    assert_eq!(staged_files(lab), 1, "等确认的提议，它的暂存文件应当在");
    let report = lab.confirm(proposal).await.unwrap();
    assert_eq!(report.rows_affected, 3);
    assert_eq!(staged_files(lab), 0, "执行完之后暂存文件应当删掉");
    // 独立核对：三行都在，值就是文件里的那些
    let added = lab
        .text(&format!(
            "SELECT id, name, score, ratio, note FROM {t} WHERE id IN (21, 22, 23) ORDER BY id"
        ))
        .await;
    assert_eq!(
        added,
        vec![
            vec!["21", "导入甲", "1", "0.5", NULL],
            vec!["22", "导入乙, 带逗号", NULL, NULL, ""],
            vec!["23", "多行\n备注", "-7", "-1.25", "a\"b"],
        ],
        "{:?}",
        lab.engine
    );
    lab.undo(&report.change_id).await;
    assert_eq!(lab.dump(&t).await, before);
}

/// 数据库在第二批里拒绝了一行（撞唯一约束）：第一批已经写进去的一起回滚，一行不留。
async fn import_rolls_back(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    let mut content = String::from("id,name\n");
    for index in 0..250 {
        content.push_str(&format!("{},名字 {index}\n", 1000 + index));
    }
    // 最后一个名字与现有的第 1 行相同：唯一约束不容它
    content.push_str("1250,Alice\n");
    let path = import_file(lab, "dup.csv", &content);
    let request = import_request(
        &path,
        &t,
        mapping(&["id", "name"], &[Some(0), Some(1)]),
        LoadMode::Append,
    );
    let proposal = lab.safety.propose_import(&lab.id, request).await.unwrap();
    assert_eq!(proposal.estimated_rows, 251);
    let err = lab.confirm(proposal).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Database, "{err}");
    assert_eq!(
        lab.dump(&t).await,
        before,
        "{:?}: 一行都不能留下",
        lab.engine
    );
    assert_eq!(staged_files(lab), 0, "执行过的提议不留暂存文件");

    // 文件改对了之后，同一张表照样能导入
    let fixed = content.replace("1250,Alice", "1250,新名字");
    let path = import_file(lab, "fixed.csv", fixed);
    let request = import_request(
        &path,
        &t,
        mapping(&["id", "name"], &[Some(0), Some(1)]),
        LoadMode::Append,
    );
    let proposal = lab.safety.propose_import(&lab.id, request).await.unwrap();
    let report = lab.confirm(proposal).await.unwrap();
    assert_eq!(report.rows_affected, 251);
    // 历史里就是卡片上那一条摘要，影响行数是全部的 251 行——不是最后一批的 51 行
    let detail = lab.safety.change_detail(&report.change_id).unwrap();
    assert_eq!(detail.record.statements.len(), 1);
    assert_eq!(detail.record.statements[0].affected, 251);
    lab.undo(&report.change_id).await;
    assert_eq!(lab.dump(&t).await, before);
}

/// 对不上目标列类型的值在碰数据库之前就报出来，逐处说明是哪一行哪一列；什么都没留下。
async fn import_reports_what_does_not_fit(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    let path = import_file(
        lab,
        "bad.csv",
        "id,name,score,ratio\n81,甲,不是数字,\n82,乙,1,不是数\n",
    );
    let request = import_request(
        &path,
        &t,
        mapping(
            &["id", "name", "score", "ratio"],
            &[Some(0), Some(1), Some(2), Some(3)],
        ),
        LoadMode::Append,
    );
    if lab.engine == Engine::Sqlite {
        // SQLite 的列没有固定类型：文字照样存进整数列，由数据库说了算，评估时不拦。
        // 写进去的是什么，核对连接读出来的就是什么
        let proposal = lab.safety.propose_import(&lab.id, request).await.unwrap();
        let report = lab.confirm(proposal).await.unwrap();
        let rows = lab
            .text(&format!(
                "SELECT id, score, ratio FROM {t} WHERE id IN (81, 82) ORDER BY id"
            ))
            .await;
        assert_eq!(
            rows,
            vec![vec!["81", "不是数字", NULL], vec!["82", "1", "不是数"]]
        );
        lab.undo(&report.change_id).await;
        assert_eq!(lab.dump(&t).await, before);
        return;
    }
    let err = lab
        .safety
        .propose_import(&lab.id, request)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation, "{err}");
    assert!(err.message.contains("2 处对不上"), "{}", err.message);
    let problems = err.details.unwrap()["problems"]
        .as_array()
        .cloned()
        .unwrap();
    let at = |index: usize| {
        (
            problems[index]["row"].as_u64(),
            problems[index]["column"].as_str().unwrap().to_string(),
            problems[index]["value"].as_str().unwrap().to_string(),
            problems[index]["reason"].as_str().unwrap().to_string(),
        )
    };
    // 列名那一行算第 1 行：两处问题分别在第 2、3 行，指向的是目标表的列
    let first = at(0);
    assert_eq!(
        (first.0, first.1.as_str(), first.2.as_str()),
        (Some(2), "score", "不是数字")
    );
    assert!(first.3.contains("整数"), "{}", first.3);
    let second = at(1);
    assert_eq!(
        (second.0, second.1.as_str(), second.2.as_str()),
        (Some(3), "ratio", "不是数")
    );
    assert!(second.3.contains("数值"), "{}", second.3);
    assert_eq!(lab.dump(&t).await, before);
    assert_eq!(staged_files(lab), 0, "被拒绝的导入不留暂存文件");
    assert!(
        lab.safety.history(Some(&lab.id), 50).unwrap().is_empty(),
        "评估就被拒绝的导入不进历史"
    );
}

/// 文件、映射、目标与预览时对不上，或者这条连接不能写：评估时就拒绝，数据库没被碰。
async fn import_refusals(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    let path = import_file(lab, "a.csv", "id,name\n51,甲\n");

    async fn refuse(lab: &Lab, request: ImportRequest, needle: &str) {
        let err = lab
            .safety
            .propose_import(&lab.id, request)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation, "{err}");
        assert!(
            err.message.contains(needle),
            "缺少「{needle}」：{}",
            err.message
        );
        assert_eq!(staged_files(lab), 0);
    }

    // 文件的列比预览时多了一列
    refuse(
        lab,
        import_request(&path, &t, mapping(&["id"], &[Some(0)]), LoadMode::Append),
        "预览时 1 列，现在 2 列",
    )
    .await;
    // 文件被改过：第 2 列的名字变了
    refuse(
        lab,
        import_request(
            &path,
            &t,
            mapping(&["id", "nope"], &[Some(0), Some(1)]),
            LoadMode::Append,
        ),
        "第 2 列预览时叫「nope」，现在是「name」",
    )
    .await;
    // 目标列不在表里
    refuse(
        lab,
        import_request(
            &path,
            &t,
            mapping(&["id", "name"], &[Some(0), Some(99)]),
            LoadMode::Append,
        ),
        "不在目标表里",
    )
    .await;
    // 同一列写两次
    refuse(
        lab,
        import_request(
            &path,
            &t,
            mapping(&["id", "name"], &[Some(0), Some(0)]),
            LoadMode::Append,
        ),
        "出现了两次",
    )
    .await;
    // 一列都不导入
    refuse(
        lab,
        import_request(
            &path,
            &t,
            mapping(&["id", "name"], &[None, None]),
            LoadMode::Append,
        ),
        "没有选择要导入的列",
    )
    .await;
    // 目标不是表
    let view = lab.table("not_a_table");
    lab.exec(&format!("CREATE VIEW {view} AS SELECT * FROM {t}"))
        .await;
    refuse(
        lab,
        import_request(
            &path,
            &view,
            mapping(&["id", "name"], &[Some(0), Some(1)]),
            LoadMode::Append,
        ),
        "不是表",
    )
    .await;
    lab.exec(&format!("DROP VIEW {view}")).await;
    // 文件已经不在了
    std::fs::remove_file(&path).unwrap();
    refuse(
        lab,
        import_request(
            &path,
            &t,
            mapping(&["id", "name"], &[Some(0), Some(1)]),
            LoadMode::Append,
        ),
        "已经不在了",
    )
    .await;
    assert_eq!(lab.dump(&t).await, before);
    assert!(
        lab.safety.history(Some(&lab.id), 50).unwrap().is_empty(),
        "被拒绝的导入不进历史"
    );

    // 只读连接：与网格编辑、SQL 写入同一句话
    let path = import_file(lab, "b.csv", "id,name\n61,甲\n");
    lab.set_read_only(true).await;
    let err = lab
        .safety
        .propose_import(
            &lab.id,
            import_request(
                &path,
                &t,
                mapping(&["id", "name"], &[Some(0), Some(1)]),
                LoadMode::Append,
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Blocked, "{err}");
    assert!(err.message.contains("只读连接"), "{}", err.message);
    assert_eq!(staged_files(lab), 0);
    lab.set_read_only(false).await;
    assert_eq!(lab.dump(&t).await, before);
}

/// 一行一个对象的 JSON，选"先清空再导入"：高风险，要输入表名，执行前留整表快照；之后能从快照恢复。
async fn import_ndjson_replace(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    // 转义的引号与中文、`null`、缺掉的键
    let path = import_file(
        lab,
        "rows.json",
        "{\"id\": 71, \"name\": \"丁 \\u4e2d \\\"引号\\\"\", \"score\": 3, \"ratio\": 1.50, \"note\": null}\n\
         {\"id\": 72, \"name\": \"戊\"}\n",
    );
    let shown = look_at(&path);
    assert_eq!(shown.format, crate::import::ImportFormat::NdJson);
    assert_eq!(shown.columns, ["id", "name", "score", "ratio", "note"]);
    assert_eq!(
        shown.sample,
        vec![
            vec![
                Some("71".to_string()),
                Some("丁 中 \"引号\"".to_string()),
                Some("3".to_string()),
                Some("1.50".to_string()),
                None,
            ],
            vec![
                Some("72".to_string()),
                Some("戊".to_string()),
                None,
                None,
                None,
            ],
        ]
    );
    let request = import_request(
        &path,
        &t,
        mapping(
            &["id", "name", "score", "ratio", "note"],
            &[Some(0), Some(1), Some(2), Some(3), Some(4)],
        ),
        LoadMode::Replace,
    );
    let proposal = lab.safety.propose_import(&lab.id, request).await.unwrap();
    assert_eq!(
        (proposal.level, proposal.confirmation),
        (Level::L2, Confirmation::TableName),
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert!(
        proposal.statements[0].starts_with("DELETE FROM"),
        "{:?}",
        proposal.statements
    );
    let report = lab.confirm(proposal).await.unwrap();
    // 清掉原有的 3 行，再写入 2 行
    assert_eq!(report.rows_affected, 5);
    assert_eq!((report.snapshots.len(), report.undoable), (1, false));
    assert_eq!(staged_files(lab), 0);
    let after = names(lab, &t, "name").await;
    assert_eq!(after, vec![vec!["丁 中 \"引号\""], vec!["戊"]]);
    let proposal = lab
        .safety
        .propose_restore(&report.snapshots[0])
        .await
        .unwrap();
    lab.confirm(proposal).await.unwrap();
    assert_eq!(lab.dump(&t).await, before);
}

/// 等确认的那份提议的暂存文件。
fn waiting_staging_file(lab: &Lab) -> std::path::PathBuf {
    std::fs::read_dir(lab.dir.path().join("staging"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|path| path.to_string_lossy().ends_with(".ndjson.gz"))
        .unwrap()
}

/// 暂存文件压缩前的每一行。
fn staged_lines(file: &std::path::Path) -> Vec<String> {
    use flate2::read::GzDecoder;
    use std::io::Read;

    let mut text = String::new();
    GzDecoder::new(std::fs::File::open(file).unwrap())
        .read_to_string(&mut text)
        .unwrap();
    text.lines().map(str::to_string).collect()
}

/// 把几行压缩写回暂存文件：模拟评估之后文件被改。
fn rewrite_staged(file: &std::path::Path, lines: &[String]) {
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;

    let mut encoded = GzEncoder::new(Vec::new(), Compression::fast());
    encoded.write_all(lines.join("\n").as_bytes()).unwrap();
    std::fs::write(file, encoded.finish().unwrap()).unwrap();
}

/// 暂存文件在评估之后被改过（多出一行）：确认时发现与评估的行数不一样，什么都不写。
async fn tampered_staging(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    let data = vec![imported(91, "甲", None, None, None)];
    let rows = owned(&data);
    let proposal = load(lab, &t, &[0, 1, 2, 3, 4], &rows, LoadMode::Append).await;
    // 评估之后被人多塞进去一行
    let file = waiting_staging_file(lab);
    let mut lines = staged_lines(&file);
    assert_eq!(lines.len(), 2, "说明一行、数据一行：{lines:?}");
    let extra = lines[1].clone();
    lines.push(extra);
    rewrite_staged(&file, &lines);

    let err = lab.confirm(proposal).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "{err}");
    assert!(err.message.contains("评估之后变了"), "{}", err.message);
    assert_eq!(lab.dump(&t).await, before);
    assert_eq!(staged_files(lab), 0, "作废的提议不留暂存文件");
}

/// 暂存文件在评估之后被改过，行数没变、换了一个值：确认时读出来的摘要对不上评估时记下的，什么都不写。
/// 只看行数是不够的——卡片上给人看的是评估时的那几行，写进去的也只能是它们。
async fn tampered_value(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    let data = vec![imported(91, "甲", None, None, None)];
    let rows = owned(&data);
    let proposal = load(lab, &t, &[0, 1, 2, 3, 4], &rows, LoadMode::Append).await;
    let file = waiting_staging_file(lab);
    let mut lines = staged_lines(&file);
    assert_eq!(lines.len(), 2, "说明一行、数据一行：{lines:?}");
    assert!(lines[1].contains("甲"), "{}", lines[1]);
    lines[1] = lines[1].replacen("甲", "乙", 1);
    rewrite_staged(&file, &lines);

    let err = lab.confirm(proposal).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "{err}");
    assert!(err.message.contains("评估之后变了"), "{}", err.message);
    assert!(
        !err.message.contains("行）"),
        "行数一样的改动不该报成行数问题：{}",
        err.message
    );
    assert_eq!(lab.dump(&t).await, before);
    assert_eq!(staged_files(lab), 0, "作废的提议不留暂存文件");
    assert!(
        lab.text(&format!("SELECT count(*) FROM {t} WHERE id = 91"))
            .await[0][0]
            == "0",
        "被改过的值没有写进去"
    );
}

/// 暂存目录里放够久的遗留文件（提议还等着确认时应用被强退）清掉；刚写的不动——它多半还在等确认。
async fn staging_prune(lab: &Lab) {
    use std::time::{Duration, SystemTime};

    let t = lab.items().await;
    let data = vec![imported(96, "甲", None, None, None)];
    let rows = owned(&data);
    let fresh = stage(lab, &t, &[0, 1, 2, 3, 4], &rows).await;
    let stale = "00000000-0000-0000-0000-000000000000.ndjson.gz";
    std::fs::copy(dir_of(lab).join(&fresh.file), dir_of(lab).join(stale)).unwrap();
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(2 * 24 * 3600);
    std::fs::OpenOptions::new()
        .write(true)
        .open(dir_of(lab).join(stale))
        .unwrap()
        .set_modified(old)
        .unwrap();
    assert_eq!(staged_files(lab), 2);

    lab.safety.prune().unwrap();

    assert!(
        !dir_of(lab).join(stale).exists(),
        "放够久的遗留文件应当清掉"
    );
    assert!(
        dir_of(lab).join(&fresh.file).exists(),
        "刚写的暂存文件不该动"
    );
    assert_eq!(staged_files(lab), 1);
    drop(fresh);
    assert_eq!(staged_files(lab), 0);

    fn dir_of(lab: &Lab) -> std::path::PathBuf {
        lab.dir.path().join("staging")
    }
}

/// 暂存超过了大小上限：报错，写了一半的文件跟着删掉，不留东西。上限本身是 1 GiB，这里把上限调小来走这条分支。
#[tokio::test]
async fn staging_over_its_size_limit_is_refused_and_leaves_nothing_behind() {
    let lab = Lab::open(Engine::Sqlite).await;
    let store = StagingStore::new(lab.dir.path().join("staging"));
    let mut staging = store.create("items", vec!["name".to_string()]).unwrap();
    let err = staging
        .push(&[typed_cell(CellKind::Text, Some("一行")).unwrap()], 1)
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation, "{err}");
    assert!(err.message.contains("太大"), "{}", err.message);
    assert!(err.message.contains("没有执行任何操作"), "{}", err.message);
    assert_eq!(
        staging
            .push(&[DbValue::Null.to_cell()], 1)
            .unwrap_err()
            .code,
        ErrorCode::Validation,
        "超了之后不能再往里写"
    );
    drop(staging);
    assert_eq!(staged_files(&lab), 0, "写了一半的文件删掉");
    lab.clean().await;
}

/// 一批多少行：列少时是 200 行；列多时按单条语句的参数上限缩小，一条语句的参数不会超过上限。
#[test]
fn batches_shrink_so_one_statement_stays_within_the_parameter_limit() {
    assert_eq!(batch_rows(0), 200);
    assert_eq!(batch_rows(1), 200);
    assert_eq!(batch_rows(150), 200);
    assert_eq!(batch_rows(151), 198);
    assert_eq!(batch_rows(4096), 7);
    // 列比上限还多：至少一行
    assert_eq!(batch_rows(100_000), 1);
}

/// 对不上的地方满了一定数目就不再往下读文件：报出来的是上限那么多处，数据库没被碰，也不留暂存文件。
/// SQLite 的列没有固定类型，评估时拦不住任何值（见 `import_reports_what_does_not_fit`），这个场景只跑服务型数据库。
async fn problems_are_capped_and_reading_stops(lab: &Lab) {
    use crate::import::MAX_PROBLEMS;

    let t = lab.items().await;
    if lab.engine == Engine::Sqlite {
        return;
    }
    let before = lab.dump(&t).await;
    let mut content = String::from("id,name,score\n");
    for id in 201..=245 {
        content.push_str(&format!("{id},名字{id},不是数字\n"));
    }
    let path = import_file(lab, "many.csv", content);
    let request = import_request(
        &path,
        &t,
        mapping(&["id", "name", "score"], &[Some(0), Some(1), Some(2)]),
        LoadMode::Append,
    );
    let err = lab
        .safety
        .propose_import(&lab.id, request)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation, "{err}");
    assert!(err.message.contains("只列出了前面几处"), "{}", err.message);
    let problems = err.details.unwrap()["problems"]
        .as_array()
        .cloned()
        .unwrap();
    assert_eq!(problems.len(), MAX_PROBLEMS);
    // 列名那一行算第 1 行：最后一处是第 20 行数据，之后的行没有再读
    let last = problems.last().unwrap();
    assert_eq!(
        (last["row"].as_u64(), last["value"].as_str()),
        (Some(MAX_PROBLEMS as u64 + 1), Some("不是数字"))
    );
    assert_eq!(lab.dump(&t).await, before);
    assert_eq!(staged_files(lab), 0, "被拒绝的导入不留暂存文件");
}

/// 一张表有哪些列：另开一条不经过闸门的连接问系统表。
async fn column_names(lab: &Lab, table: &str) -> Vec<Vec<String>> {
    let short = table.rsplit('.').next().unwrap_or(table);
    match lab.engine {
        Engine::Sqlite => {
            lab.text(&format!(
                "SELECT \"name\" FROM pragma_table_info('{short}') ORDER BY 1"
            ))
            .await
        }
        Engine::Mysql => {
            lab.text(&format!(
                "SELECT column_name FROM information_schema.columns \
                 WHERE table_schema = DATABASE() AND table_name = '{short}' ORDER BY 1"
            ))
            .await
        }
        Engine::Postgres => {
            lab.text(&format!(
                "SELECT column_name FROM information_schema.columns \
                 WHERE table_schema = '{}' AND table_name = '{short}' ORDER BY 1",
                lab.scope
            ))
            .await
        }
    }
}

/// 一张表有哪些索引：另开一条不经过闸门的连接问系统表。
async fn index_names(lab: &Lab, table: &str) -> Vec<Vec<String>> {
    let short = table.rsplit('.').next().unwrap_or(table);
    match lab.engine {
        Engine::Sqlite => {
            lab.text(&format!(
                "SELECT \"name\" FROM pragma_index_list('{short}') ORDER BY 1"
            ))
            .await
        }
        Engine::Mysql => {
            lab.text(&format!(
                "SELECT DISTINCT index_name FROM information_schema.statistics \
                 WHERE table_schema = DATABASE() AND table_name = '{short}' ORDER BY 1"
            ))
            .await
        }
        Engine::Postgres => {
            lab.text(&format!(
                "SELECT indexname FROM pg_indexes \
                 WHERE schemaname = '{}' AND tablename = '{short}' ORDER BY 1",
                lab.scope
            ))
            .await
        }
    }
}

/// Schema 对比生成的迁移脚本经闸门执行。对比本身只读；脚本交给闸门之后出来的是 L2 提议，卡片上的语句就是脚本里
/// 那几句，来源记为"结构对比"，确认时要输入的是目标表的名字；输入表名确认之后目标表真的变了——列由另开一条不经过
/// 闸门的连接查系统表核对，再对比一次只剩拼不出语句的那几处。
async fn schema_diff_script_goes_through_the_gate(lab: &Lab) {
    use crate::schema::compare;

    let parent = lab.table("diff_parent");
    let source = lab.table("diff_source");
    let target = lab.table("diff_target");
    // 源表多一列 score、多一列带外键的 parent_id、多一个索引，name 不许为空；目标表多一个旧列 legacy、多一个普通索引
    lab.exec(&format!("CREATE TABLE {parent} (id INT PRIMARY KEY)"))
        .await;
    lab.exec(&format!(
        "CREATE TABLE {source} (id INT PRIMARY KEY, name VARCHAR(50) NOT NULL, score INT, parent_id INT, \
         FOREIGN KEY (parent_id) REFERENCES {parent} (id))"
    ))
    .await;
    lab.exec(&format!(
        "CREATE TABLE {target} (id INT PRIMARY KEY, name VARCHAR(50), legacy INT)"
    ))
    .await;
    lab.exec(&format!(
        "CREATE INDEX {}_diff_by_score ON {source} (score)",
        lab.tag
    ))
    .await;
    lab.exec(&format!(
        "CREATE INDEX {}_diff_by_legacy ON {target} (legacy)",
        lab.tag
    ))
    .await;
    if lab.engine == Engine::Mysql {
        // MySQL / MariaDB 的索引名只要一张表里不重复：别的表占着同样的名字，新索引照样用源表的名字
        let other = lab.table("diff_other");
        lab.exec(&format!("CREATE TABLE {other} (score INT)")).await;
        lab.exec(&format!(
            "CREATE INDEX {}_diff_by_score ON {other} (score)",
            lab.tag
        ))
        .await;
        lab.remember("diff_other");
    }
    lab.remember("diff_parent");
    lab.remember("diff_source");
    lab.remember("diff_target");
    let before = column_names(lab, &target).await;
    assert_eq!(
        before,
        vec![vec!["id"], vec!["legacy"], vec!["name"]],
        "{:?}",
        lab.engine
    );

    // 对比：只读，数据库没被碰
    let session = lab.session();
    let diff = compare(&*session, &source, &*session, &target)
        .await
        .unwrap();
    // 先删依赖它的索引，再删列，然后加列、建索引，最后才是外键
    let position = |needle: &str| {
        diff.script
            .iter()
            .position(|one| one.to_uppercase().contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} 不在脚本里：{:?}", diff.script))
    };
    assert!(
        diff.script[position("DROP INDEX")]
            .to_uppercase()
            .contains("DIFF_BY_LEGACY"),
        "{:?}",
        diff.script
    );
    assert!(position("DROP INDEX") < position("DROP COLUMN"));
    assert!(position("DROP COLUMN") < position(" ADD COLUMN "));
    assert!(position(" ADD COLUMN ") < position("CREATE INDEX"));
    // 新索引的名字：源表在同一条连接、同一个库里（这里就是），它的索引名被它自己占着，按表和列另起一个；
    // MySQL / MariaDB 上索引名一张表里唯一，别的表占着同样的名字也不要紧，照样用源表的名字
    let create = &diff.script[position("CREATE INDEX")];
    let wanted = if lab.engine == Engine::Mysql {
        format!("{}_diff_by_score", lab.tag)
    } else {
        "diff_target_score_idx".to_string()
    };
    assert!(create.contains(&wanted), "{create}");
    let key = diff
        .script
        .iter()
        .position(|one| one.to_uppercase().contains("FOREIGN KEY"));
    match (lab.engine, key) {
        // SQLite 不能给已有的表加外键：这一处只列出来，不生成语句
        (Engine::Sqlite, None) => {}
        (_, Some(key)) => assert!(position("CREATE INDEX") < key, "{:?}", diff.script),
        (engine, None) => panic!("{engine:?} 上应该生成加外键的语句：{:?}", diff.script),
    }
    assert_eq!(column_names(lab, &target).await, before, "对比不改任何东西");

    // 交给闸门：一个提议，卡片上的语句就是脚本里那几句，来源记为"结构对比"，确认时要输入目标表的名字
    let check = |proposal: &Proposal, statements: &[String]| {
        assert_eq!(
            (proposal.source, proposal.level),
            (Source::Schema, Level::L2),
            "{:?}",
            proposal.reasons
        );
        assert_eq!(
            (proposal.confirmation, proposal.target.as_deref()),
            (Confirmation::TableName, Some(target.as_str())),
            "确认时要输入的是目标表的名字"
        );
        assert_eq!(
            proposal.statements.as_slice(),
            statements,
            "卡片上的语句就是脚本里的那几句"
        );
    };
    if lab.engine == Engine::Mysql {
        // MySQL / MariaDB 上每条结构变更自己提交：几条放在一起不收，一条一条来
        let err = lab
            .safety
            .propose_schema(&lab.id, &diff.script)
            .await
            .unwrap_err();
        assert!(err.message.contains("自己提交"), "{err}");
        assert_eq!(
            column_names(lab, &target).await,
            before,
            "被拒绝的脚本什么都没做"
        );
        for statement in &diff.script {
            let proposal = lab
                .safety
                .propose_schema(&lab.id, std::slice::from_ref(statement))
                .await
                .unwrap();
            check(&proposal, std::slice::from_ref(statement));
            lab.confirm(proposal).await.unwrap();
        }
    } else {
        let proposal = lab
            .safety
            .propose_schema(&lab.id, &diff.script)
            .await
            .unwrap();
        check(&proposal, &diff.script);
        lab.confirm(proposal).await.unwrap();
    }

    assert_eq!(
        column_names(lab, &target).await,
        vec![vec!["id"], vec!["name"], vec!["parent_id"], vec!["score"]],
        "{:?}",
        lab.engine
    );
    // 再对比一次：PostgreSQL 上可空改得了、外键也加上了，一处不剩；MySQL 上 name 只带着类型和可空，
    // 改可空那一句是把整列的定义重写了一遍（`MODIFY COLUMN`），也改得了，同样一处不剩；
    // SQLite 上可空和外键两处拼不出语句，还在
    let again = compare(&*session, &source, &*session, &target)
        .await
        .unwrap();
    let left = match lab.engine {
        Engine::Postgres | Engine::Mysql => 0,
        Engine::Sqlite => 2,
    };
    assert_eq!(
        again.changes.len(),
        left,
        "{:?}: {:?}",
        lab.engine,
        again.changes
    );
    assert!(again.script.is_empty(), "{:?}", again.script);
    let history = lab.safety.history(Some(&lab.id), 5).unwrap();
    let mine = history
        .iter()
        .filter(|record| record.source == Source::Schema)
        .collect::<Vec<_>>();
    assert!(
        mine.iter().all(|record| record.status == Status::Committed),
        "{mine:?}"
    );
    // 审计里记下的就是目标表
    assert!(
        mine.iter()
            .all(|record| record.table_name.as_deref() == Some(target.as_str())),
        "{mine:?}"
    );
}

/// 迁移脚本这条路只收修改表结构的语句，只读连接上不收；脚本里有一句出错时整批回滚、结构一点没变
/// （另开连接核对）。MySQL / MariaDB 上一次只收一条，谈不上"半路出错"，那两个数据库只核对前两件事。
async fn schema_script_refuses_other_statements_and_rolls_back_as_a_whole(lab: &Lab) {
    use crate::schema::compare;

    let session = lab.session();
    let source = lab.table("diff_origin");
    let target = lab.table("diff_victim");
    lab.exec(&format!(
        "CREATE TABLE {source} (id INT PRIMARY KEY, score INT)"
    ))
    .await;
    lab.exec(&format!("CREATE TABLE {target} (id INT PRIMARY KEY)"))
        .await;
    lab.remember("diff_origin");
    lab.remember("diff_victim");
    let intact = vec![vec!["id".to_string()]];

    // 不是修改表结构的语句：这条路不收，它是又一条执行任意 SQL 的口子就糟了
    for (sql, needle) in [
        (format!("DELETE FROM {target}"), "修改表结构"),
        (format!("DROP TABLE {target}"), "修改表结构"),
        ("SELECT 1".to_string(), "修改表结构"),
    ] {
        let err = lab
            .safety
            .propose_schema(&lab.id, &[sql])
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Blocked, "{err}");
        assert!(err.message.contains(needle), "{err}");
    }
    // 一项里塞了两句：也不收（每一项只能是单独一条语句，逐条分级才说得清）
    let err = lab
        .safety
        .propose_schema(
            &lab.id,
            &[format!(
                "ALTER TABLE {target} ADD COLUMN a INT; DROP TABLE {target}"
            )],
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation, "{err}");
    assert!(err.message.contains("单独一条语句"), "{err}");
    let err = lab.safety.propose_schema(&lab.id, &[]).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation, "{err}");
    assert_eq!(column_names(lab, &target).await, intact);

    // 只读连接上不能改结构
    lab.set_read_only(true).await;
    let err = lab
        .safety
        .propose_schema(&lab.id, &[format!("ALTER TABLE {target} ADD COLUMN a INT")])
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Blocked, "{err}");
    lab.set_read_only(false).await;
    assert_eq!(column_names(lab, &target).await, intact);

    // 空的一项：说清楚是空的，不说成"一项里塞了两句"
    let err = lab
        .safety
        .propose_schema(&lab.id, &["  ".to_string()])
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation, "{err}");
    assert!(err.message.contains("空的一项"), "{err}");

    // 语句里用到黑名单函数：与 SQL 编辑器一样按最高风险出提议（只有 AI 来源才直接拒绝），确认要输入库名
    let proposal = lab
        .safety
        .propose_schema(
            &lab.id,
            &[format!(
                "ALTER TABLE {target} ADD COLUMN c INT DEFAULT pg_sleep(1)"
            )],
        )
        .await
        .unwrap();
    assert_eq!(
        (proposal.level, proposal.confirmation),
        (Level::L3, Confirmation::DatabaseName),
        "{proposal:?}"
    );
    assert_eq!(proposal.blacklisted.len(), 1, "{:?}", proposal.blacklisted);
    assert!(proposal.blacklisted[0].starts_with("pg_sleep"));
    assert_eq!(column_names(lab, &target).await, intact);

    // 视图没有可以迁移的结构：不对比
    let view = lab.table("diff_victim_view");
    lab.exec(&format!("CREATE VIEW {view} AS SELECT id FROM {target}"))
        .await;
    let err = compare(&*session, &view, &*session, &target)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation, "{err}");
    assert!(err.message.contains("不是表"), "{err}");
    lab.exec(&format!("DROP VIEW {view}")).await;

    if lab.engine == Engine::Mysql {
        return;
    }
    // 确认时输入哪张表的名字：各句指向同一张表，就是它；各句指向不同的表、删的索引不在这张表上、或者一句都没写表名
    // （只有 DROP INDEX），认不出单独一张表，退回输入库名
    lab.exec(&format!(
        "CREATE INDEX {}_diff_victim_by_id ON {target} (id)",
        lab.tag
    ))
    .await;
    lab.exec(&format!(
        "CREATE INDEX {}_diff_origin_by_score ON {source} (score)",
        lab.tag
    ))
    .await;
    let alter = format!("ALTER TABLE {target} ADD COLUMN a INT");
    let also_alter = format!("ALTER TABLE {target} ADD COLUMN b INT");
    // DROP INDEX 不写表名：SQLite、PostgreSQL 的写法
    let bare = |name: &str| match lab.engine {
        Engine::Postgres => format!("DROP INDEX \"{}\".\"{name}\"", lab.scope),
        _ => format!("DROP INDEX \"{name}\""),
    };
    let on_target = bare(&format!("{}_diff_victim_by_id", lab.tag));
    let elsewhere = bare(&format!("{}_diff_origin_by_score", lab.tag));
    async fn mode(lab: &Lab, statements: &[String]) -> (Confirmation, Option<String>) {
        let proposal = lab
            .safety
            .propose_schema(&lab.id, statements)
            .await
            .unwrap();
        (proposal.confirmation, proposal.target)
    }
    let named = (Confirmation::TableName, Some(target.clone()));
    let unnamed = (Confirmation::DatabaseName, None);
    assert_eq!(
        mode(lab, &[alter.clone(), also_alter.clone()]).await,
        named,
        "各句指向同一张表"
    );
    assert_eq!(
        mode(
            lab,
            &[
                alter.clone(),
                format!("ALTER TABLE {source} ADD COLUMN b INT")
            ]
        )
        .await,
        unnamed,
        "各句指向不同的表"
    );
    assert_eq!(
        mode(lab, std::slice::from_ref(&on_target)).await,
        unnamed,
        "只有 DROP INDEX：认不出是哪张表"
    );
    assert_eq!(
        mode(lab, &[alter.clone(), on_target.clone()]).await,
        named,
        "DROP INDEX 的索引就在这张表上"
    );
    assert_eq!(
        mode(lab, &[alter.clone(), elsewhere.clone()]).await,
        unnamed,
        "DROP INDEX 的索引在别的表上"
    );
    assert_eq!(
        mode(lab, &[alter.clone(), on_target.clone(), elsewhere.clone()]).await,
        unnamed,
        "删的索引一个在这张表上、一个在别的表上"
    );
    assert_eq!(column_names(lab, &target).await, intact);

    // 第二句才命中黑名单函数：合并后的提议上看得到，等级跟着升到 L3
    let proposal = lab
        .safety
        .propose_schema(
            &lab.id,
            &[
                alter.clone(),
                format!("ALTER TABLE {target} ADD COLUMN c INT DEFAULT pg_sleep(1)"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(proposal.level, Level::L3, "{proposal:?}");
    assert_eq!(proposal.blacklisted.len(), 1, "{:?}", proposal.blacklisted);
    assert_eq!(proposal.confirmation, Confirmation::DatabaseName);

    // 半路出错：前面的删索引、加列都成功，最后一句删一个不存在的列——整批回滚，删掉的索引还在、加上的列也没了
    let diff = compare(&*session, &source, &*session, &target)
        .await
        .unwrap();
    assert!(!diff.script.is_empty(), "{:?}", diff.script);
    let indexes_before = index_names(lab, &target).await;
    let mut script = diff.script.clone();
    script.push(format!("ALTER TABLE {target} DROP COLUMN no_such_column"));
    let proposal = lab.safety.propose_schema(&lab.id, &script).await.unwrap();
    assert_eq!(proposal.statements.len(), script.len());
    let err = lab.confirm(proposal).await.unwrap_err();
    // PostgreSQL 把"列不存在"归成输入不对，别的数据库归成数据库报错
    assert!(
        matches!(err.code, ErrorCode::Database | ErrorCode::Validation),
        "{err}"
    );
    assert!(err.message.contains("no_such_column"), "{err}");
    assert_eq!(
        column_names(lab, &target).await,
        intact,
        "半路出错，列一点没变"
    );
    assert_eq!(
        index_names(lab, &target).await,
        indexes_before,
        "半路出错，脚本里删掉的索引还在"
    );
    let history = lab.safety.history(Some(&lab.id), 5).unwrap();
    assert!(
        history
            .iter()
            .any(|record| record.source == Source::Schema && record.status == Status::Failed),
        "{history:?}"
    );

    // 源表和目标表在不同的连接上（同一个库再开一条）：对比结果与同一条连接上的一样，也是只读
    let same = compare(&*session, &source, &*session, &target)
        .await
        .unwrap();
    let second = lab
        .connections
        .save(
            ConnectionInput {
                id: None,
                name: "gate-again".to_string(),
                color: None,
                favorite: false,
                read_only: false,
                target: lab.target.clone(),
            },
            lab.secrets.clone(),
        )
        .unwrap();
    lab.connections.connect(&second.id).await.unwrap();
    let other = lab.connections.session(&second.id).unwrap();
    let across = compare(&*other, &source, &*session, &target).await.unwrap();
    assert_eq!(across.script, same.script, "{:?}", across);
    assert_eq!(across.changes, same.changes, "{:?}", across);
    lab.connections.disconnect(&second.id);
    lab.connections.delete(&second.id).unwrap();
}

on_every_engine! {
    load_with_keys_is_low_risk_and_undoable => load_with_keys,

    load_without_keys_uses_generated_ids_and_is_undoable => load_without_keys,
    a_big_load_without_keys_takes_a_snapshot => big_load_without_keys,
    a_value_changed_behind_the_write_rolls_the_whole_load_back => changed_behind_the_write,
    a_row_that_cannot_be_written_rolls_back_the_batches_before_it => unwritable_row,
    load_replace_clears_the_table_under_a_snapshot => load_replace,
    loads_beyond_the_row_cap_keep_a_snapshot_instead_of_row_images => beyond_the_row_cap,
    loads_that_cannot_be_assessed_are_refused_before_touching_the_database => refusals_before_the_database,
    import_a_csv_through_the_gate => import_csv,
    import_rolls_back_when_the_database_refuses_a_row => import_rolls_back,
    import_reports_values_that_do_not_fit_before_touching_the_database => import_reports_what_does_not_fit,
    import_that_does_not_match_the_preview_is_refused => import_refusals,
    import_ndjson_replacing_the_table_under_a_snapshot => import_ndjson_replace,
    a_staging_file_changed_after_assessment_makes_the_proposal_useless => tampered_staging,
    a_staging_file_with_a_changed_value_is_refused_the_same_way => tampered_value,
    staging_files_left_behind_are_pruned_and_fresh_ones_kept => staging_prune,
    problems_are_capped_and_reading_stops_after_them => problems_are_capped_and_reading_stops,
    a_schema_diff_script_runs_through_the_gate_and_is_shown_in_full => schema_diff_script_goes_through_the_gate,
    a_schema_script_takes_only_structure_changes_and_rolls_back_as_a_whole => schema_script_refuses_other_statements_and_rolls_back_as_a_whole,
    a_table_is_altered_visually_through_the_gate => alter_through_the_gate,
    a_table_that_changed_after_assessment_is_left_alone => stale_structure_is_left_alone,
    alter_requests_that_cannot_be_done_safely_are_refused => alter_refusals,
}

// ---------------------------------------------------------------------------
// 可视化改表：前端交上来的是"改了什么"，语句由后端按内省到的现状拼出来（`alter`），
// 经迁移脚本那条路过闸门（`SafetyService::propose_alter`）
// ---------------------------------------------------------------------------

use crate::alter::{AlterColumn, AlterOp, DefaultChange};

/// 样本表 `vis`：主键、不许为空的 name、可空的 score 和 note、一个要删的旧列 legacy、指向 `vis_parent` 的
/// parent_id，一个手动建的索引。两行数据，score 都有值（改成不许为空时数据库不用替它猜）。
async fn visual_table(lab: &Lab) -> (String, String) {
    let parent = lab.table("vis_parent");
    let t = lab.table("vis");
    lab.exec(&format!("CREATE TABLE {parent} (id INT PRIMARY KEY)"))
        .await;
    let id = match lab.engine {
        Engine::Mysql => "INT PRIMARY KEY AUTO_INCREMENT",
        _ => "INT PRIMARY KEY",
    };
    lab.exec(&format!(
        "CREATE TABLE {t} (id {id}, name VARCHAR(50) NOT NULL, score INT, note VARCHAR(200), \
         legacy INT, parent_id INT)"
    ))
    .await;
    lab.exec(&format!(
        "CREATE INDEX {}_vis_by_score ON {t} (score)",
        lab.tag
    ))
    .await;
    lab.exec(&format!("INSERT INTO {parent} (id) VALUES (1)"))
        .await;
    lab.exec(&format!(
        "INSERT INTO {t} (id, name, score, legacy, parent_id) VALUES (1, '甲', 10, 7, 1), (2, '乙', 20, 8, NULL)"
    ))
    .await;
    lab.remember(&t);
    lab.remember(&parent);
    (parent, t)
}

fn add(name: &str, declared_type: &str, nullable: bool, default: Option<&str>) -> AlterOp {
    AlterOp::AddColumn {
        column: AlterColumn {
            name: name.to_string(),
            declared_type: declared_type.to_string(),
            nullable,
            default_value: default.map(str::to_string),
        },
    }
}

/// 一次把六种改动都做了：加列、删索引、改列（类型、可空、默认值）、建唯一索引、删列、加外键。
fn visual_ops(lab: &Lab) -> Vec<AlterOp> {
    vec![
        // 现有的两行都是 NULL：唯一索引建得起来
        add("email", "varchar(120)", true, None),
        AlterOp::DropIndex {
            name: format!("{}_vis_by_score", lab.tag),
        },
        AlterOp::ModifyColumn {
            name: "score".to_string(),
            declared_type: Some("bigint".to_string()),
            nullable: Some(false),
            default: Some(DefaultChange::Set("0".to_string())),
        },
        AlterOp::AddIndex {
            name: Some(format!("{}_vis_by_email", lab.tag)),
            unique: true,
            columns: vec!["email".to_string()],
        },
        AlterOp::DropColumn {
            name: "legacy".to_string(),
        },
        AlterOp::AddForeignKey {
            column: "parent_id".to_string(),
            references_table: lab.table("vis_parent"),
            references_column: Some("id".to_string()),
        },
    ]
}

/// 一张表每一列的类型、可空、默认值（NULL 记作 ␀）：另开一条不经过闸门的连接问系统表。
async fn column_facts(lab: &Lab, table: &str) -> Vec<Vec<String>> {
    let short = short(table);
    match lab.engine {
        Engine::Sqlite => {
            lab.text(&format!(
                "SELECT \"name\", \"type\", \"notnull\", COALESCE(\"dflt_value\", '{NULL}') \
                 FROM pragma_table_info('{short}') ORDER BY \"cid\""
            ))
            .await
        }
        Engine::Mysql => {
            lab.text(&format!(
                "SELECT LOWER(column_name), LOWER(column_type), is_nullable, \
                 COALESCE(LOWER(column_default), '{NULL}') FROM information_schema.columns \
                 WHERE table_schema = DATABASE() AND table_name = '{short}' ORDER BY ordinal_position"
            ))
            .await
        }
        Engine::Postgres => {
            lab.text(&format!(
                "SELECT a.attname, format_type(a.atttypid, a.atttypmod), \
                 CASE WHEN a.attnotnull THEN 'NO' ELSE 'YES' END, \
                 COALESCE(pg_get_expr(d.adbin, d.adrelid), '{NULL}') \
                 FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                 WHERE a.attrelid = '{table}'::regclass AND a.attnum > 0 AND NOT a.attisdropped \
                 ORDER BY a.attnum"
            ))
            .await
        }
    }
}

/// 指向一张表的外键有几个：另开一条不经过闸门的连接问系统表。
async fn foreign_keys_toward(lab: &Lab, table: &str, referenced: &str) -> usize {
    match lab.engine {
        Engine::Sqlite => lab
            .text(&format!(
                "SELECT count(*) FROM pragma_foreign_key_list('{}') WHERE \"table\" = '{}'",
                short(table),
                short(referenced)
            ))
            .await[0][0]
            .parse()
            .unwrap(),
        Engine::Mysql => lab
            .text(&format!(
                "SELECT count(*) FROM information_schema.key_column_usage \
                 WHERE table_schema = DATABASE() AND table_name = '{}' AND referenced_table_name = '{}'",
                short(table),
                short(referenced)
            ))
            .await[0][0]
            .parse()
            .unwrap(),
        Engine::Postgres => lab
            .text(&format!(
                "SELECT count(*) FROM information_schema.table_constraints \
                 WHERE table_schema = '{}' AND table_name = '{}' AND constraint_type = 'FOREIGN KEY'",
                lab.scope,
                short(table)
            ))
            .await[0][0]
            .parse()
            .unwrap(),
    }
}

/// 可视化改表经闸门执行。预览只读；评估出来的提议是 L2、来源记为"结构对比"（按内省结果生成的那一类）、
/// 确认时要输入表名、卡片上的语句就是计划里这一次要执行的那几条；确认之后表真的变了——列、索引、外键由另开一条
/// 不经过闸门的连接查系统表核对。MySQL / MariaDB 上一次只执行一条，照界面的样子一步做完再做下一步。
async fn alter_through_the_gate(lab: &Lab) {
    let (parent, t) = visual_table(lab).await;
    let ops = visual_ops(lab);
    let columns_before = column_facts(lab, &t).await;
    let indexes_before = index_names(lab, &t).await;
    let history_before = lab.safety.history(Some(&lab.id), 100).unwrap().len();
    let snapshots_before = snapshot_files(lab).len();

    // 预览：只读。表没被碰，历史和快照都没多
    let plan = lab.safety.preview_alter(&lab.id, &t, &ops).await.unwrap();
    assert_eq!(
        plan.dialect,
        match lab.engine {
            Engine::Sqlite => "sqlite",
            Engine::Mysql => "mysql",
            Engine::Postgres => "postgres",
        }
    );
    let position = |needle: &str| {
        plan.script
            .iter()
            .position(|one| one.to_uppercase().contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} 不在计划里：{:?}", plan.script))
    };
    assert!(position("DROP INDEX") < position("DROP COLUMN"));
    assert!(position("DROP COLUMN") < position(" ADD COLUMN "));
    assert!(position(" ADD COLUMN ") < position("CREATE UNIQUE INDEX"));
    assert_eq!(column_facts(lab, &t).await, columns_before);
    assert_eq!(index_names(lab, &t).await, indexes_before);
    assert_eq!(
        lab.safety.history(Some(&lab.id), 100).unwrap().len(),
        history_before
    );
    assert_eq!(snapshot_files(lab).len(), snapshots_before);
    let unsupported = plan
        .changes
        .iter()
        .filter(|one| one.statement.is_none())
        // MySQL 上类型和可空一起改：可空那一处跟着改类型的那一句，不算做不了
        .filter(|one| !one.note.as_deref().unwrap_or("").contains("跟着上面"))
        .count();
    match lab.engine {
        // SQLite 改不了列（类型、可空、默认值三处）、加不了外键：只列出来
        Engine::Sqlite => assert_eq!(unsupported, 4, "{:?}", plan.changes),
        // PostgreSQL 什么都不缺；MySQL 上 score 只带着类型和可空，改得动
        _ => assert_eq!(unsupported, 0, "{:?}", plan.changes),
    }

    // 界面上 MySQL / MariaDB 是执行完关掉对话框重新打开、按新的结构再做下一步：这里一步只带一步的改动。
    // 其余数据库上全部语句在一个事务里，一次做完
    let steps: Vec<Vec<AlterOp>> = if lab.engine == Engine::Mysql {
        ops.iter().map(|op| vec![op.clone()]).collect()
    } else {
        vec![ops.clone()]
    };
    let mut executed = 0;
    for step in &steps {
        // 这一步拼不出语句（比如 SQLite 上的外键、MySQL 上已经做过的那句）就过去
        while let Ok(plan) = lab.safety.preview_alter(&lab.id, &t, step).await {
            if plan.batch.is_empty() {
                break;
            }
            let proposal = lab.safety.propose_alter(&lab.id, &t, step).await.unwrap();
            assert_eq!(
                (proposal.source, proposal.level, proposal.undoable),
                (Source::Schema, Level::L2, false),
                "{:?}: {:?}",
                lab.engine,
                proposal.reasons
            );
            assert_eq!(proposal.confirmation, Confirmation::TableName);
            assert_eq!(proposal.target.as_deref(), Some(t.as_str()));
            assert_eq!(
                proposal.statements, plan.batch,
                "卡片上的语句就是计划里这一次要执行的那几条"
            );
            if lab.engine == Engine::Mysql {
                assert_eq!(plan.batch.len(), 1, "{:?}", plan.batch);
            } else {
                assert_eq!(plan.batch, plan.script);
            }
            lab.confirm(proposal).await.unwrap();
            executed += 1;
            if lab.engine != Engine::Mysql {
                break;
            }
        }
    }
    // SQLite、PostgreSQL 各一次做完；MySQL 上六步七条语句（改列是两句：重写定义、设默认值）
    assert_eq!(executed, if lab.engine == Engine::Mysql { 7 } else { 1 });

    // 独立核对：旧列和旧索引没了，新列、新索引在；score 按要求的改了（SQLite 改不了，照旧）；外键 PG、MySQL 加上了
    let columns: Vec<String> = column_facts(lab, &t)
        .await
        .iter()
        .map(|row| row[0].clone())
        .collect();
    assert_eq!(
        columns,
        ["id", "name", "score", "note", "parent_id", "email"],
        "{:?}",
        lab.engine
    );
    let facts = column_facts(lab, &t).await;
    let fact = |name: &str| {
        facts
            .iter()
            .find(|row| row[0] == name)
            .unwrap_or_else(|| panic!("没有列 {name}：{facts:?}"))
    };
    match lab.engine {
        Engine::Sqlite => {
            assert_eq!(
                fact("score").as_slice(),
                ["score", "INT", "0", NULL].map(String::from).as_slice()
            );
            assert_eq!(
                fact("email").as_slice(),
                ["email", "varchar(120)", "0", NULL]
                    .map(String::from)
                    .as_slice()
            );
        }
        // PostgreSQL 自己把 varchar 叫 character varying
        Engine::Postgres => {
            assert_eq!(
                fact("score").as_slice(),
                ["score", "bigint", "NO", "0"].map(String::from).as_slice()
            );
            assert_eq!(
                fact("email").as_slice(),
                ["email", "character varying(120)", "YES", NULL]
                    .map(String::from)
                    .as_slice()
            );
        }
        Engine::Mysql => {
            assert_eq!(
                fact("score").as_slice(),
                ["score", "bigint", "NO", "0"].map(String::from).as_slice()
            );
            assert_eq!(
                fact("email").as_slice(),
                ["email", "varchar(120)", "YES", NULL]
                    .map(String::from)
                    .as_slice()
            );
        }
    }
    let indexes = index_names(lab, &t).await;
    assert!(
        indexes.contains(&vec![format!("{}_vis_by_email", lab.tag)]),
        "{:?}",
        indexes
    );
    assert!(
        !indexes.contains(&vec![format!("{}_vis_by_score", lab.tag)]),
        "{:?}",
        indexes
    );
    assert_eq!(
        foreign_keys_toward(lab, &t, &parent).await,
        if lab.engine == Engine::Sqlite { 0 } else { 1 }
    );
    // 数据还在
    assert_eq!(
        lab.text(&format!("SELECT id, name, score FROM {t} ORDER BY id"))
            .await,
        vec![
            ["1", "甲", "10"].map(String::from).to_vec(),
            ["2", "乙", "20"].map(String::from).to_vec(),
        ]
    );
    // 再预览一次：这些改动都做过了（新列已经在表里）
    let again = lab.safety.preview_alter(&lab.id, &t, &ops).await;
    assert_eq!(again.unwrap_err().code, ErrorCode::Validation);
    // 审计：每一次都是来源 schema、已提交、表名是这张表
    let history = lab.safety.history(Some(&lab.id), 100).unwrap();
    let mine = history
        .iter()
        .filter(|record| record.source == Source::Schema)
        .collect::<Vec<_>>();
    assert_eq!(mine.len(), executed, "{mine:?}");
    assert!(
        mine.iter().all(|record| record.status == Status::Committed
            && record.table_name.as_deref() == Some(t.as_str())),
        "{mine:?}"
    );
    assert_eq!(
        lab.safety.history(Some(&lab.id), 100).unwrap().len(),
        history_before + executed
    );

    if lab.engine != Engine::Mysql {
        return;
    }
    // MySQL / MariaDB：自增列改类型，定义重写时自增照旧带着——改完不写主键照样拿得到号
    let proposal = lab
        .safety
        .propose_alter(
            &lab.id,
            &t,
            &[AlterOp::ModifyColumn {
                name: "id".to_string(),
                declared_type: Some("bigint".to_string()),
                nullable: None,
                default: None,
            }],
        )
        .await
        .unwrap();
    assert!(
        proposal.statements[0].contains("AUTO_INCREMENT"),
        "{:?}",
        proposal.statements
    );
    lab.confirm(proposal).await.unwrap();
    let id_column = lab
        .text(&format!(
            "SELECT LOWER(column_type), extra FROM information_schema.columns \
             WHERE table_schema = DATABASE() AND table_name = '{}' AND column_name = 'id'",
            short(&t)
        ))
        .await;
    assert_eq!(id_column[0][0], "bigint");
    assert!(id_column[0][1].contains("auto_increment"), "{id_column:?}");
    lab.exec(&format!("INSERT INTO {t} (name) VALUES ('丙')"))
        .await;
    assert_eq!(
        lab.text(&format!("SELECT id FROM {t} WHERE name = '丙'"))
            .await[0][0],
        "3"
    );
    // 带着默认值和 ON UPDATE 的列：定义重写不全，不生成语句、什么都不做，它一点没变
    lab.exec(&format!(
        "ALTER TABLE {t} ADD COLUMN changed DATETIME NOT NULL \
         DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP"
    ))
    .await;
    let plan = lab
        .safety
        .preview_alter(
            &lab.id,
            &t,
            &[AlterOp::ModifyColumn {
                name: "changed".to_string(),
                declared_type: Some("timestamp".to_string()),
                nullable: None,
                default: None,
            }],
        )
        .await
        .unwrap();
    assert!(plan.changes[0].statement.is_none(), "{:?}", plan.changes);
    assert!(
        plan.changes[0]
            .note
            .as_deref()
            .unwrap_or("")
            .contains("整列的定义"),
        "{:?}",
        plan.changes[0].note
    );
    let err = lab
        .safety
        .propose_alter(
            &lab.id,
            &t,
            &[AlterOp::ModifyColumn {
                name: "changed".to_string(),
                declared_type: Some("timestamp".to_string()),
                nullable: None,
                default: None,
            }],
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation);
    assert!(err.message.contains("没有可以执行的语句"), "{err}");
    let changed = lab
        .text(&format!(
            "SELECT LOWER(column_type), LOWER(column_default), extra FROM information_schema.columns \
             WHERE table_schema = DATABASE() AND table_name = '{}' AND column_name = 'changed'",
            short(&t)
        ))
        .await;
    assert_eq!(changed[0][0], "datetime", "{changed:?}");
    assert!(
        changed[0][1].starts_with("current_timestamp") && changed[0][2].contains("on update"),
        "{changed:?}"
    );
}

/// 评估之后别的会话动过这张表：确认时闸门核对结构，对不上就拒绝，什么都不执行、什么都不留
/// （刚留的快照收走，审计里不记）。改表的提议和 Schema 对比的迁移脚本都是这样。
async fn stale_structure_is_left_alone(lab: &Lab) {
    let t = lab.table("vis_stale");
    lab.exec(&format!(
        "CREATE TABLE {t} (id INT PRIMARY KEY, note VARCHAR(50))"
    ))
    .await;
    lab.exec(&format!("INSERT INTO {t} (id, note) VALUES (1, '甲')"))
        .await;
    lab.remember(&t);
    let intact = vec![vec!["id".to_string()], vec!["note".to_string()]];
    let files = snapshot_files(lab).len();
    let listed = lab.safety.snapshots(&lab.id).unwrap().len();
    let history = lab.safety.history(Some(&lab.id), 100).unwrap().len();

    // 改表：评估之后别的会话加了一列
    let proposal = lab
        .safety
        .propose_alter(
            &lab.id,
            &t,
            &[AlterOp::DropColumn {
                name: "note".to_string(),
            }],
        )
        .await
        .unwrap();
    let id = proposal.id.clone();
    lab.exec(&format!("ALTER TABLE {t} ADD COLUMN extra INT"))
        .await;
    let err = lab.confirm(proposal).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "{:?}", lab.engine);
    assert!(
        err.message.contains("评估之后变过"),
        "{:?}: {err}",
        lab.engine
    );
    // 那一列还在；别的会话加的那一列也在
    let names: Vec<String> = column_names(lab, &t)
        .await
        .into_iter()
        .map(|row| row[0].clone())
        .collect();
    assert_eq!(names, ["extra", "id", "note"].map(String::from));
    assert_eq!(snapshot_files(lab).len(), files, "刚留的快照收走了");
    assert_eq!(lab.safety.snapshots(&lab.id).unwrap().len(), listed);
    assert_eq!(
        lab.safety.history(Some(&lab.id), 100).unwrap().len(),
        history,
        "被拒绝的执行不进历史"
    );
    // 提议是一次性的：被拒绝过就不能再拿来执行
    let err = lab
        .safety
        .confirm(&id, &Acknowledgment { phrase: None })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ProposalExpired);

    // Schema 对比的迁移脚本：表的结构只要与评估时不同就不执行（哪怕别的会话做的只是把它加了又删）
    let proposal = lab
        .safety
        .propose_schema(&lab.id, &[format!("ALTER TABLE {t} DROP COLUMN note")])
        .await
        .unwrap();
    lab.exec(&format!("ALTER TABLE {t} DROP COLUMN extra"))
        .await;
    let err = lab.confirm(proposal).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "{:?}: {err}", lab.engine);
    assert!(err.message.contains("评估之后变过"), "{err}");
    assert_eq!(column_names(lab, &t).await, intact);
    assert_eq!(snapshot_files(lab).len(), files);
    assert_eq!(
        lab.safety.history(Some(&lab.id), 100).unwrap().len(),
        history
    );
    // 按现在的结构重新评估就执行得了
    let proposal = lab
        .safety
        .propose_schema(&lab.id, &[format!("ALTER TABLE {t} DROP COLUMN note")])
        .await
        .unwrap();
    lab.confirm(proposal).await.unwrap();
    assert_eq!(column_names(lab, &t).await, vec![vec!["id".to_string()]]);

    // 这一批只有一条不写表名的语句（SQLite、PostgreSQL 的 `DROP INDEX`）：改表的提议知道要改的是哪张表，
    // 确认时照样核对结构、照样要输入这张表的名字
    // 索引名不带库 / 模式前缀（MySQL 上带了是语法错误）；对象树里的名字按引擎带前缀，改表的入口两种写法都认
    let index = format!("{}_vis_stale_by_id", lab.tag);
    lab.exec(&format!("CREATE INDEX {index} ON {t} (id)")).await;
    let proposal = lab
        .safety
        .propose_alter(
            &lab.id,
            &t,
            &[AlterOp::DropIndex {
                name: index.clone(),
            }],
        )
        .await
        .unwrap();
    assert_eq!(
        (proposal.confirmation, proposal.target.as_deref()),
        (Confirmation::TableName, Some(t.as_str())),
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    lab.exec(&format!("ALTER TABLE {t} ADD COLUMN again INT"))
        .await;
    let err = lab.confirm(proposal).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "{:?}: {err}", lab.engine);
    assert!(err.message.contains("评估之后变过"), "{err}");
    assert!(
        index_names(lab, &t).await.contains(&vec![index.clone()]),
        "索引还在"
    );
    // 按现在的结构重新评估就执行得了
    let proposal = lab
        .safety
        .propose_alter(
            &lab.id,
            &t,
            &[AlterOp::DropIndex {
                name: index.clone(),
            }],
        )
        .await
        .unwrap();
    lab.confirm(proposal).await.unwrap();
    assert!(!index_names(lab, &t).await.contains(&vec![index]));
}

/// 不安全的改动在拼语句之前就被拒（预览和评估是同一套检查）：名字撞上现有的列、类型名里夹着别的东西、
/// 删主键里的列、索引和外键指向不存在的东西；视图没有可以改的结构；只读连接上预览可以、评估不行。
/// 什么都没变，历史里一条不多。
async fn alter_refusals(lab: &Lab) {
    let (_parent, t) = visual_table(lab).await;
    let columns_before = column_facts(lab, &t).await;
    let indexes_before = index_names(lab, &t).await;
    let history_before = lab.safety.history(Some(&lab.id), 100).unwrap().len();
    let primary_index = match lab.engine {
        Engine::Postgres => "vis_pkey".to_string(),
        Engine::Mysql => "PRIMARY".to_string(),
        Engine::Sqlite => format!("sqlite_autoindex_{}_1", short(&t)),
    };
    let name = t.as_str();
    let refuse = |ops: Vec<AlterOp>, expected: &'static str| async move {
        for outcome in [
            lab.safety.preview_alter(&lab.id, name, &ops).await.err(),
            lab.safety.propose_alter(&lab.id, name, &ops).await.err(),
        ] {
            let err = outcome.unwrap_or_else(|| panic!("{:?} {ops:?}：应当被拒", lab.engine));
            assert_eq!(err.code, ErrorCode::Validation, "{:?}: {err}", lab.engine);
            assert!(
                err.message.contains(expected),
                "{:?}: {err} 里没有「{expected}」",
                lab.engine
            );
        }
    };
    refuse(vec![], "没有要做的改动").await;
    refuse(vec![add("NAME", "int", true, None)], "已经是这张表的列").await;
    // 类型名里夹着默认值：拼语句的那一步没把它当成约束的，由复核拦下
    if lab.engine == Engine::Sqlite {
        // SQLite 的类型名是自由文本：拼语句那一步不拼、只列出来，预览是一份空计划，评估被拒
        let plan = lab
            .safety
            .preview_alter(&lab.id, &t, &[add("c", "int DEFAULT 7", true, None)])
            .await
            .unwrap();
        assert!(plan.script.is_empty() && plan.batch.is_empty(), "{plan:?}");
        let err = lab
            .safety
            .propose_alter(&lab.id, &t, &[add("c", "int DEFAULT 7", true, None)])
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(
            err.message.contains("这些改动在这种数据库上做不了"),
            "{err}"
        );
    } else {
        refuse(vec![add("c", "int DEFAULT 7", true, None)], "对不上").await;
    }
    refuse(
        vec![add("c", "int", true, Some("0) , DROP COLUMN name"))],
        "对不上",
    )
    .await;
    refuse(
        vec![AlterOp::DropColumn {
            name: "id".to_string(),
        }],
        "主键里的列",
    )
    .await;
    refuse(
        vec![AlterOp::DropIndex {
            name: primary_index,
        }],
        "主键的索引",
    )
    .await;
    refuse(
        vec![AlterOp::DropIndex {
            name: "no_such_index".to_string(),
        }],
        "没有叫「no_such_index」的索引",
    )
    .await;
    refuse(
        vec![AlterOp::AddIndex {
            name: None,
            unique: false,
            columns: vec!["nope".to_string()],
        }],
        "「nope」不是这张表的列",
    )
    .await;
    refuse(
        vec![AlterOp::AddForeignKey {
            column: "parent_id".to_string(),
            references_table: lab.table("vis_nowhere"),
            references_column: None,
        }],
        "没有叫「",
    )
    .await;
    refuse(
        vec![AlterOp::ModifyColumn {
            name: "gone".to_string(),
            declared_type: None,
            nullable: None,
            default: Some(DefaultChange::Drop),
        }],
        "不是这张表的列",
    )
    .await;
    // 视图没有可以改的结构
    let view = lab.table("vis_view");
    lab.exec(&format!("CREATE VIEW {view} AS SELECT * FROM {t}"))
        .await;
    let err = lab
        .safety
        .preview_alter(&lab.id, &view, &[add("c", "int", true, None)])
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation);
    assert!(err.message.contains("不是表"), "{err}");
    lab.exec(&format!("DROP VIEW {view}")).await;
    // 只读连接：预览可以（只是读内省），评估不行
    lab.set_read_only(true).await;
    lab.safety
        .preview_alter(&lab.id, &t, &[add("c", "int", true, None)])
        .await
        .unwrap();
    let err = lab
        .safety
        .propose_alter(&lab.id, &t, &[add("c", "int", true, None)])
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Blocked, "{err}");
    assert!(err.message.contains("只读连接"), "{err}");
    lab.set_read_only(false).await;
    // 什么都没变
    assert_eq!(column_facts(lab, &t).await, columns_before);
    assert_eq!(index_names(lab, &t).await, indexes_before);
    assert_eq!(
        lab.safety.history(Some(&lab.id), 100).unwrap().len(),
        history_before
    );
}

// ---------------------------------------------------------------------------
// 数据生成器：按规则造出行，走批量写入那条路（safety::load::propose_generate）
// ---------------------------------------------------------------------------

use crate::generate::{Alphabet, ColumnRule, GenerateRequest, Generator, MAX_ROWS};

fn generated(
    table: &str,
    rows: u64,
    seed: &str,
    mode: LoadMode,
    rules: Vec<Option<ColumnRule>>,
) -> GenerateRequest {
    GenerateRequest {
        table: table.to_string(),
        rows,
        mode,
        columns: rules,
        seed: Some(seed.to_string()),
    }
}

fn rule(generator: Generator) -> Option<ColumnRule> {
    Some(ColumnRule {
        generator,
        null_percent: 0,
    })
}

/// `items` 表七列的规则：序号、姓名、整数、小数、留一半为空的文本、不写、日期时间。
fn items_rules() -> Vec<Option<ColumnRule>> {
    vec![
        rule(Generator::Sequence {
            start: "500".to_string(),
            step: "1".to_string(),
        }),
        rule(Generator::Name),
        rule(Generator::IntRange {
            min: "1".to_string(),
            max: "100".to_string(),
        }),
        rule(Generator::FloatRange {
            min: "0".to_string(),
            max: "1".to_string(),
            digits: 2,
        }),
        Some(ColumnRule {
            generator: Generator::Text {
                min_len: 5,
                max_len: 12,
                alphabet: Alphabet::Letters,
            },
            null_percent: 50,
        }),
        None,
        rule(Generator::DateTime {
            from: "2024-01-01".to_string(),
            to: "2024-12-31".to_string(),
        }),
    ]
}

/// 生成的序号（500 起）：另开连接读回来的。
async fn generated_ids(lab: &Lab, table: &str) -> Vec<String> {
    lab.text(&format!(
        "SELECT id FROM {table} WHERE id >= 500 ORDER BY id"
    ))
    .await
    .into_iter()
    .map(|row| row[0].clone())
    .collect()
}

async fn refused(lab: &Lab, request: GenerateRequest, expected: &str) {
    // 预览和评估是同一套检查：两处都报输入错误
    for err in [
        lab.safety
            .preview_generate(&lab.id, request.clone())
            .await
            .err(),
        lab.safety.propose_generate(&lab.id, request).await.err(),
    ] {
        let err = err.unwrap_or_else(|| panic!("{:?}：应当被拒", lab.engine));
        assert_eq!(err.code, ErrorCode::Validation, "{:?}: {err}", lab.engine);
        assert!(
            err.message.contains(expected),
            "{:?}: {err} 里没有「{expected}」",
            lab.engine
        );
    }
}

/// 预览与提议用的是同一份规则和种子：预览里看到的头几行就是写进去的头几行。低风险、可以撤销。
async fn generate_rows_then_undo(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    let request = generated(&t, 12, "种子-1", LoadMode::Append, items_rules());

    // 预览：只读；同样的种子给同样的前几行
    let shown = lab
        .safety
        .preview_generate(&lab.id, request.clone())
        .await
        .unwrap();
    assert_eq!(shown.seed, "种子-1");
    assert_eq!(
        shown.columns,
        ["id", "name", "score", "ratio", "note", "ts"],
        "{:?}",
        lab.engine
    );
    assert_eq!(shown.sample.len(), 5);
    assert_eq!(shown.sample[0][0].as_deref(), Some("500"));
    assert_eq!(shown.sample[4][0].as_deref(), Some("504"));
    for row in &shown.sample {
        // 留一半为空的列：要么是空的，要么是 5 到 12 个小写字母
        match row[4].as_deref() {
            None => {}
            Some(note) => {
                assert!(
                    (5..=12).contains(&note.len()) && note.chars().all(|c| c.is_ascii_lowercase()),
                    "{note:?}"
                );
            }
        }
        // 没有规则的列（payload）不在预览里：上面 `columns` 只有六个名字
        assert_eq!(row.len(), 6);
    }
    assert_eq!(
        lab.safety
            .preview_generate(&lab.id, request.clone())
            .await
            .unwrap(),
        shown,
        "{:?}",
        lab.engine
    );
    assert_eq!(lab.dump(&t).await, before, "预览不改任何东西");
    assert_eq!(staged_files(lab), 0, "预览不留暂存文件");

    // 评估：来源是数据生成器，卡片上一条摘要写着行数
    let proposal = lab.safety.propose_generate(&lab.id, request).await.unwrap();
    assert_eq!(
        (
            proposal.level,
            proposal.undoable,
            proposal.estimated_rows as usize,
            proposal.source,
        ),
        (Level::L1, true, 12, Source::Generate),
        "{:?}: {:?}",
        lab.engine,
        proposal.reasons
    );
    assert_eq!(proposal.statements.len(), 1, "{:?}", proposal.statements);
    assert!(
        proposal.statements[0].contains("共 12 行"),
        "{}",
        proposal.statements[0]
    );
    assert_eq!(staged_files(lab), 1, "等确认的提议，它的暂存文件应当在");
    let report = lab.confirm(proposal).await.unwrap();
    assert_eq!(report.rows_affected, 12);
    assert_eq!(staged_files(lab), 0, "执行完之后暂存文件应当删掉");

    // 独立核对：十二个序号连着；写进去的第一行就是预览里的第一行（同一个种子）
    assert_eq!(
        generated_ids(lab, &t).await,
        (500..512).map(|id| id.to_string()).collect::<Vec<_>>(),
        "{:?}",
        lab.engine
    );
    let first = lab
        .text(&format!("SELECT name, score FROM {t} WHERE id = 500"))
        .await;
    assert_eq!(first[0][0], shown.sample[0][1].as_deref().unwrap());
    assert_eq!(first[0][1], shown.sample[0][2].as_deref().unwrap());
    let notes: usize = lab
        .text(&format!("SELECT count(note) FROM {t} WHERE id >= 500"))
        .await[0][0]
        .parse()
        .unwrap();
    assert!(
        notes > 0 && notes < 12,
        "{:?}: 留一半为空的列里有 {notes} 个不是空的",
        lab.engine
    );
    // 审计里这次写入的来源是数据生成器，影响行数是全部的 12 行
    let detail = lab.safety.change_detail(&report.change_id).unwrap();
    assert_eq!(detail.record.source, Source::Generate);
    assert_eq!(detail.record.statements[0].affected, 12);
    lab.undo(&report.change_id).await;
    assert_eq!(lab.dump(&t).await, before);
}

/// 先清空再生成是高风险：要输入表名，执行前留整表快照；执行后表里只剩生成的行。
async fn generate_replace(lab: &Lab) {
    let t = lab.items().await;
    let proposal = lab
        .safety
        .propose_generate(
            &lab.id,
            generated(&t, 4, "种子-2", LoadMode::Replace, items_rules()),
        )
        .await
        .unwrap();
    assert_eq!(proposal.level, Level::L2, "{:?}", proposal.reasons);
    assert_eq!(proposal.confirmation, Confirmation::TableName);
    assert!(
        proposal.statements[0].starts_with("DELETE FROM"),
        "{:?}",
        proposal.statements
    );
    let report = lab.confirm(proposal).await.unwrap();
    // 清掉 3 行、写入 4 行
    assert_eq!(report.rows_affected, 7);
    assert_eq!(report.snapshots.len(), 1);
    assert!(!report.undoable);
    assert_eq!(
        generated_ids(lab, &t).await,
        (500..504).map(|id| id.to_string()).collect::<Vec<_>>(),
        "{:?}",
        lab.engine
    );
    assert_eq!(
        lab.text(&format!("SELECT count(*) FROM {t}")).await[0][0],
        "4",
        "{:?}",
        lab.engine
    );
}

/// "引用另一张表的值"的候选值排好序：同一个种子挑到哪些值，只看那一列里有哪些值——
/// 不看数据库按什么次序返回，也不看它们是按什么次序写进去的。
/// 被引用的列名要加引号才写得出来的时候（保留字、空格、双引号），语句里照方言引用内省到的列名。
async fn reference_sorted(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;
    let source = lab.table("gen_unsorted");
    lab.exec(&format!(
        "CREATE TABLE {source} (id INT, label VARCHAR(32))"
    ))
    .await;
    lab.remember(&source);
    // 故意不按大小写进去
    lab.exec(&format!(
        "INSERT INTO {source} (label) VALUES ('丙'), ('甲'), ('乙')"
    ))
    .await;
    let mut rules = vec![None; 7];
    rules[0] = rule(Generator::Sequence {
        start: "500".to_string(),
        step: "1".to_string(),
    });
    rules[1] = rule(Generator::Reference {
        table: source.clone(),
        column: "label".to_string(),
    });
    let shown = lab
        .safety
        .preview_generate(&lab.id, generated(&t, 5, "排序", LoadMode::Append, rules))
        .await
        .unwrap();
    assert_eq!(shown.columns, ["id", "name"], "{:?}", lab.engine);
    // 对照值：xoshiro256** 在种子「排序」下 below(3) 依次是 2、2、1、1、2（另写的一个程序算出来的）；
    // 候选值排好是 丙、乙、甲（按码点）
    let picked: Vec<&str> = shown
        .sample
        .iter()
        .map(|row| row[1].as_deref().unwrap())
        .collect();
    assert_eq!(
        picked,
        ["甲", "甲", "乙", "乙", "甲"],
        "{:?}: {picked:?}",
        lab.engine
    );
    // 只是读：目标表、被引用的表都没有变
    assert_eq!(lab.dump(&t).await, before, "{:?}", lab.engine);
    assert_eq!(
        lab.text(&format!("SELECT count(*) FROM {source}")).await[0][0],
        "3",
        "{:?}",
        lab.engine
    );
    assert_eq!(staged_files(lab), 0);

    // 被引用的列名在每一种数据库里都得加引号才写得出来（保留字、空格、双引号）：读候选值的语句里
    // 用的是内省到的列名、按方言引用。请求里写的是它的大写，走的是不分大小写那一步
    let odd_column = "from \"x";
    let odd = lab.table("gen_odd_column");
    let quoted = lab.dialect.quote_ident(odd_column);
    lab.exec(&format!(
        "CREATE TABLE {odd} (id INT, {quoted} VARCHAR(32))"
    ))
    .await;
    lab.remember(&odd);
    lab.exec(&format!(
        "INSERT INTO {odd} ({quoted}) VALUES ('奇'), ('偶')"
    ))
    .await;
    let mut rules = vec![None; 7];
    rules[0] = rule(Generator::Sequence {
        start: "500".to_string(),
        step: "1".to_string(),
    });
    rules[1] = rule(Generator::Reference {
        table: odd.clone(),
        column: odd_column.to_uppercase(),
    });
    let shown = lab
        .safety
        .preview_generate(&lab.id, generated(&t, 5, "排序", LoadMode::Append, rules))
        .await
        .unwrap();
    assert_eq!(shown.columns, ["id", "name"], "{:?}", lab.engine);
    assert!(
        shown
            .sample
            .iter()
            .all(|row| matches!(row[1].as_deref(), Some("奇" | "偶"))),
        "{:?}: {:?}",
        lab.engine,
        shown.sample
    );
    assert_eq!(staged_files(lab), 0);
}

/// 规则本身的问题在碰数据库之前就报出来（预览和评估是同一套检查），什么都没留下。
async fn generate_refusals(lab: &Lab) {
    let t = lab.items().await;
    let before = lab.dump(&t).await;

    // 不许为空的列不能留空
    let mut rules = items_rules();
    rules[1] = Some(ColumnRule {
        generator: Generator::Name,
        null_percent: 50,
    });
    refused(
        lab,
        generated(&t, 10, "s", LoadMode::Append, rules),
        "不允许为空，不能留空",
    )
    .await;
    // 行数：至少 1 行、至多 MAX_ROWS 行
    for rows in [0, MAX_ROWS + 1] {
        refused(
            lab,
            generated(&t, rows, "s", LoadMode::Append, items_rules()),
            "一次生成 1 到",
        )
        .await;
    }
    // 规则要与目标表的列一一对应：表变了就重新打开
    let short = items_rules()[..6].to_vec();
    refused(
        lab,
        generated(&t, 3, "s", LoadMode::Append, short),
        "对不上",
    )
    .await;
    // 规则自己的参数
    let mut rules = items_rules();
    rules[2] = rule(Generator::IntRange {
        min: "9".to_string(),
        max: "1".to_string(),
    });
    refused(
        lab,
        generated(&t, 3, "s", LoadMode::Append, rules),
        "比最大值",
    )
    .await;
    let mut rules = items_rules();
    rules[0] = rule(Generator::Sequence {
        start: i64::MAX.to_string(),
        step: "1".to_string(),
    });
    refused(
        lab,
        generated(&t, 12, "s", LoadMode::Append, rules),
        "超出了 64 位整数",
    )
    .await;
    // 规则一条都没有
    refused(
        lab,
        generated(&t, 3, "s", LoadMode::Append, vec![None; 7]),
        "没有选择要生成的列",
    )
    .await;
    // 目标不是表
    let view = lab.table("gen_not_a_table");
    lab.exec(&format!("CREATE VIEW {view} AS SELECT * FROM {t}"))
        .await;
    refused(
        lab,
        generated(&view, 3, "s", LoadMode::Append, items_rules()),
        "只能往表里生成数据",
    )
    .await;
    lab.exec(&format!("DROP VIEW {view}")).await;
    // 引用的列不存在
    let mut rules = items_rules();
    rules[4] = rule(Generator::Reference {
        table: t.clone(),
        column: "no_such".to_string(),
    });
    refused(
        lab,
        generated(&t, 3, "s", LoadMode::Append, rules),
        "里没有叫「no_such」的列",
    )
    .await;
    // 引用的表不存在
    let mut rules = items_rules();
    rules[4] = rule(Generator::Reference {
        table: lab.table("gen_no_such_table").clone(),
        column: "id".to_string(),
    });
    let err = lab
        .safety
        .propose_generate(&lab.id, generated(&t, 3, "s", LoadMode::Append, rules))
        .await
        .err()
        .unwrap_or_else(|| panic!("{:?}：引用不存在的表应当被拒", lab.engine));
    assert_eq!(err.code, ErrorCode::NotFound, "{:?}: {err}", lab.engine);
    // 引用的列里一个值都没有
    let empty = lab.table("gen_empty");
    lab.exec(&format!("CREATE TABLE {empty} (id INT)")).await;
    lab.remember(&empty);
    let mut rules = items_rules();
    rules[4] = rule(Generator::Reference {
        table: empty.clone(),
        column: "id".to_string(),
    });
    refused(
        lab,
        generated(&t, 3, "s", LoadMode::Append, rules),
        "一个值都没有",
    )
    .await;
    // 规则造出来的值对不上目标列的类型：MySQL、PostgreSQL 在碰数据库之前就逐处报出来；
    // SQLite 的列没有固定类型，由数据库说了算
    let mut rules = items_rules();
    rules[2] = rule(Generator::Name);
    if lab.engine == Engine::Sqlite {
        let proposal = lab
            .safety
            .propose_generate(&lab.id, generated(&t, 3, "s", LoadMode::Append, rules))
            .await
            .unwrap();
        let report = lab.confirm(proposal).await.unwrap();
        lab.undo(&report.change_id).await;
    } else {
        let err = lab
            .safety
            .propose_generate(&lab.id, generated(&t, 3, "s", LoadMode::Append, rules))
            .await
            .err()
            .unwrap_or_else(|| panic!("{:?}：整数列里的姓名应当被拒", lab.engine));
        assert_eq!(err.code, ErrorCode::Validation, "{:?}: {err}", lab.engine);
        assert!(err.message.contains("对不上"), "{:?}: {err}", lab.engine);
        let problems = err.details.unwrap()["problems"]
            .as_array()
            .cloned()
            .unwrap();
        assert_eq!(problems[0]["row"], 1);
        assert_eq!(problems[0]["column"], "score");
    }
    assert_eq!(
        lab.dump(&t).await,
        before,
        "{:?}: 什么都不能留下",
        lab.engine
    );
    assert_eq!(staged_files(lab), 0);

    // 引用另一张表（这里是同一张表的另一列）里现有的值：生成的值都在那一列现有的值里
    let existing: Vec<String> = lab
        .text(&format!(
            "SELECT DISTINCT note FROM {t} WHERE note IS NOT NULL"
        ))
        .await
        .into_iter()
        .map(|row| row[0].clone())
        .collect();
    assert_eq!(existing.len(), 2, "{:?}", lab.engine);
    let mut rules = items_rules();
    rules[4] = rule(Generator::Reference {
        table: t.clone(),
        column: "NOTE".to_string(),
    });
    let proposal = lab
        .safety
        .propose_generate(&lab.id, generated(&t, 6, "s", LoadMode::Append, rules))
        .await
        .unwrap();
    let report = lab.confirm(proposal).await.unwrap();
    assert_eq!(report.rows_affected, 6);
    let picked: Vec<String> = lab
        .text(&format!(
            "SELECT DISTINCT note FROM {t} WHERE id >= 500 AND note IS NOT NULL"
        ))
        .await
        .into_iter()
        .map(|row| row[0].clone())
        .collect();
    assert!(!picked.is_empty(), "{:?}", lab.engine);
    assert!(
        picked.iter().all(|note| existing.contains(note)),
        "{:?}: {picked:?} 不在 {existing:?} 里",
        lab.engine
    );
    lab.undo(&report.change_id).await;
    assert_eq!(lab.dump(&t).await, before);

    // 被引用的那一列里不同的值超过上限：直接报错，不悄悄只取前面的一部分（五个 0–9 自乘正好是十万个不同的值，再多一个）
    let big = lab.table("gen_many_values");
    let digits = "WITH digits (n) AS (SELECT 0 AS n UNION ALL SELECT 1 UNION ALL SELECT 2 \
                 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 \
                 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9)";
    let pick = "SELECT 1 + a.n + 10 * b.n + 100 * c.n + 1000 * d.n + 10000 * e.n \
            FROM digits a, digits b, digits c, digits d, digits e";
    // MySQL 的 WITH 写在 INSERT INTO 之后，另两种写在前
    let fill = if lab.engine == Engine::Mysql {
        format!("INSERT INTO {big} (v) {digits} {pick}; INSERT INTO {big} (v) VALUES (100001)")
    } else {
        format!("{digits} INSERT INTO {big} (v) {pick}; INSERT INTO {big} (v) VALUES (100001)")
    };
    lab.exec(&format!("CREATE TABLE {big} (v INT); {fill}"))
        .await;
    lab.remember(&big);
    assert_eq!(
        lab.text(&format!("SELECT count(DISTINCT v) FROM {big}"))
            .await[0][0],
        "100001",
        "{:?}",
        lab.engine
    );
    let mut rules = items_rules();
    rules[4] = rule(Generator::Reference {
        table: big.clone(),
        column: "v".to_string(),
    });
    refused(
        lab,
        generated(&t, 3, "s", LoadMode::Append, rules.clone()),
        "里不同的值超过 100000 个",
    )
    .await;
    assert_eq!(staged_files(lab), 0);
    // 删到恰好十万个就可以
    lab.exec(&format!("DELETE FROM {big} WHERE v = 100001"))
        .await;
    let shown = lab
        .safety
        .preview_generate(&lab.id, generated(&t, 5, "上限", LoadMode::Append, rules))
        .await
        .unwrap();
    for row in &shown.sample {
        let value: i64 = row[4].as_deref().unwrap().parse().unwrap();
        assert!((1..=100_000).contains(&value), "{:?}: {row:?}", lab.engine);
    }

    // 要引用的列名不分大小写对上两列：不算找到，免得读错列（只有 PostgreSQL 造得出只差大小写的两个列名）
    if lab.engine == Engine::Postgres {
        let two = lab.table("gen_two_cases");
        lab.exec(&format!("CREATE TABLE {two} (\"Ab\" INT, \"AB\" INT)"))
            .await;
        lab.remember(&two);
        let mut rules = items_rules();
        rules[4] = rule(Generator::Reference {
            table: two.clone(),
            column: "ab".to_string(),
        });
        refused(
            lab,
            generated(&t, 3, "s", LoadMode::Append, rules),
            "里没有叫「ab」的列",
        )
        .await;
    }
}

// ---------------------------------------------------------------------------
// 对象管理（视图 / 触发器 / 函数 / 存储过程）
// ---------------------------------------------------------------------------

async fn object_lifecycle(lab: &Lab) {
    let t = lab.items().await;
    let log = lab.table("obj_log");
    lab.exec(&format!("CREATE TABLE {log} (note VARCHAR(64))"))
        .await;
    lab.remember(&log);

    // 1. 模板：SQLite 不支持函数和存储过程；其余方言全部可生成模板
    let view_tpl = lab
        .safety
        .object_template(&lab.id, ManagedKind::View, Some(&t))
        .await
        .unwrap();
    assert_eq!(view_tpl.kind, ManagedKind::View);
    assert!(view_tpl.sql.contains("CREATE VIEW"), "{}", view_tpl.sql);
    let trg_tpl = lab
        .safety
        .object_template(&lab.id, ManagedKind::Trigger, Some(&t))
        .await
        .unwrap();
    assert_eq!(trg_tpl.kind, ManagedKind::Trigger);
    assert!(trg_tpl.sql.contains("CREATE TRIGGER"), "{}", trg_tpl.sql);
    if lab.engine == Engine::Sqlite {
        for kind in [ManagedKind::Function, ManagedKind::Procedure] {
            let err = lab
                .safety
                .object_template(&lab.id, kind, None)
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation);
        }
    } else {
        for kind in [ManagedKind::Function, ManagedKind::Procedure] {
            let tpl = lab
                .safety
                .object_template(&lab.id, kind, None)
                .await
                .unwrap();
            assert_eq!(tpl.kind, kind);
        }
    }

    // 2. 视图：新建 → 查 DDL → 编辑定义（含快照与审计来源 Source::Object）→ 删除（含快照）
    let view_name = lab.table("obj_v");
    let create_view = format!("CREATE VIEW {view_name} AS SELECT id, name FROM {t}");
    let proposal = lab
        .safety
        .propose_object_create(&lab.id, ManagedKind::View, &create_view)
        .await
        .unwrap();
    assert_eq!(proposal.source, Source::Object);
    assert_eq!(proposal.level, Level::L2);
    assert_eq!(proposal.confirmation, Confirmation::TableName);
    let created = lab.confirm(proposal).await.unwrap();
    let detail = lab.safety.change_detail(&created.change_id).unwrap();
    assert_eq!(detail.record.source, Source::Object);

    let view_obj = lab
        .session()
        .list_objects()
        .await
        .unwrap()
        .into_iter()
        .find(|o| o.kind == ObjectKind::View && o.name == view_name)
        .expect("新建的视图应出现在对象树里");

    let draft = lab
        .safety
        .object_edit_draft(&lab.id, &view_obj)
        .await
        .unwrap();
    assert!(draft.can_replace, "{:?}: {:?}", lab.engine, draft.notice);
    let updated_view_sql = match lab.engine {
        Engine::Sqlite => format!("CREATE VIEW {view_name} AS SELECT id, name, score FROM {t}"),
        Engine::Mysql | Engine::Postgres => {
            format!("CREATE OR REPLACE VIEW {view_name} AS SELECT id, name, score FROM {t}")
        }
    };
    let proposal = lab
        .safety
        .propose_object_replace(&lab.id, &view_obj, &updated_view_sql, &draft.current_ddl)
        .await
        .unwrap();
    assert_eq!(proposal.source, Source::Object);
    assert_eq!(proposal.level, Level::L2);
    if lab.engine == Engine::Sqlite {
        assert_eq!(
            proposal.statements.len(),
            2,
            "SQLite 应为同事务内 DROP + CREATE"
        );
    } else {
        assert_eq!(proposal.statements.len(), 1);
    }
    let replaced = lab.confirm(proposal).await.unwrap();
    assert_eq!(replaced.snapshots.len(), 1);
    let snap = lab.safety.snapshot_header(&replaced.snapshots[0]).unwrap();
    assert!(snap.is_definition() && snap.ddl.contains("VIEW") && !snap.ddl.contains("score"));
    let new_ddl = lab.session().object_ddl(&view_obj).await.unwrap();
    assert!(new_ddl.contains("score"), "{:?}: {new_ddl}", lab.engine);

    // SQLite 原子性验证：编辑时第 2 条 CREATE VIEW 失败（SQLite 不支持 FOR UPDATE），
    // 第 1 条 DROP VIEW 整体回滚，原视图完好无损
    if lab.engine == Engine::Sqlite {
        let draft_before_fail = lab
            .safety
            .object_edit_draft(&lab.id, &view_obj)
            .await
            .unwrap();
        let bad_sql = format!("CREATE VIEW {view_name} AS SELECT id FROM {t} FOR UPDATE");
        let proposal = lab
            .safety
            .propose_object_replace(&lab.id, &view_obj, &bad_sql, &draft_before_fail.current_ddl)
            .await
            .unwrap();
        let err = lab.confirm(proposal).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Database, "{err}");
        let still_there = lab.session().object_ddl(&view_obj).await.unwrap();
        assert_eq!(
            still_there, draft_before_fail.current_ddl,
            "SQLite 重建视图失败时必须回滚 DROP VIEW，保留原定义"
        );
    }

    // 删除视图：走对象管理通道，删前留定义快照
    let proposal = lab
        .safety
        .propose_object_drop(&lab.id, &view_obj, false)
        .await
        .unwrap();
    assert_eq!(proposal.source, Source::Object);
    let dropped = lab.confirm(proposal).await.unwrap();
    assert_eq!(dropped.snapshots.len(), 1);
    assert!(
        !lab.session()
            .list_objects()
            .await
            .unwrap()
            .iter()
            .any(|o| o.kind == ObjectKind::View && o.name == view_name),
        "{:?}: 视图应已删除",
        lab.engine
    );

    // 3. 触发器：三引擎新建；SQLite / PG 原地替换；MySQL 拒绝原地替换；三引擎删除
    let trg_short = format!("{}_obj_trg", lab.tag);
    let trg_fn_name = format!("{}.{}_obj_trg_fn", lab.scope, lab.tag);
    let (create_trg, replace_trg, expected_trg_name) = match lab.engine {
        Engine::Sqlite => (
            format!(
                "CREATE TRIGGER {trg_short} AFTER INSERT ON {t} BEGIN INSERT INTO {log} (note) VALUES ('v1'); END"
            ),
            format!(
                "CREATE TRIGGER {trg_short} AFTER INSERT ON {t} BEGIN INSERT INTO {log} (note) VALUES ('v2'); END"
            ),
            trg_short.clone(),
        ),
        Engine::Mysql => (
            format!(
                "CREATE TRIGGER `{scope}`.`{trg_short}` AFTER INSERT ON {t} FOR EACH ROW BEGIN INSERT INTO {log} (note) VALUES ('v1'); END",
                scope = lab.scope
            ),
            String::new(),
            format!("{}.{trg_short}", lab.scope),
        ),
        Engine::Postgres => {
            // 先通过对象管理创建一个触发器函数
            let fn_sql = format!(
                "CREATE FUNCTION {trg_fn_name}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO {log} (note) VALUES ('v1'); RETURN NEW; END; $$"
            );
            let p = lab
                .safety
                .propose_object_create(&lab.id, ManagedKind::Function, &fn_sql)
                .await
                .unwrap();
            lab.confirm(p).await.unwrap();
            (
                format!(
                    "CREATE TRIGGER {trg_short} AFTER INSERT ON {t} FOR EACH ROW EXECUTE FUNCTION {trg_fn_name}()"
                ),
                format!(
                    "CREATE OR REPLACE TRIGGER {trg_short} BEFORE INSERT ON {t} FOR EACH ROW EXECUTE FUNCTION {trg_fn_name}()"
                ),
                format!("{}.{trg_short}", lab.scope),
            )
        }
    };
    let proposal = lab
        .safety
        .propose_object_create(&lab.id, ManagedKind::Trigger, &create_trg)
        .await
        .unwrap();
    lab.confirm(proposal).await.unwrap();
    let trg_obj = lab
        .session()
        .list_objects()
        .await
        .unwrap()
        .into_iter()
        .find(|o| o.kind == ObjectKind::Trigger && o.name == expected_trg_name)
        .expect("新建的触发器应出现在对象树里");

    let trg_draft = lab
        .safety
        .object_edit_draft(&lab.id, &trg_obj)
        .await
        .unwrap();
    if lab.engine == Engine::Mysql {
        assert!(!trg_draft.can_replace);
        let err = lab
            .safety
            .propose_object_replace(
                &lab.id,
                &trg_obj,
                &trg_draft.editable_sql,
                &trg_draft.current_ddl,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
    } else {
        assert!(trg_draft.can_replace, "{:?}", lab.engine);
        let proposal = lab
            .safety
            .propose_object_replace(&lab.id, &trg_obj, &replace_trg, &trg_draft.current_ddl)
            .await
            .unwrap();
        let rep = lab.confirm(proposal).await.unwrap();
        assert_eq!(rep.snapshots.len(), 1);
        let updated = lab.session().object_ddl(&trg_obj).await.unwrap();
        if lab.engine == Engine::Sqlite {
            assert!(updated.contains("'v2'"), "{updated}");
        } else {
            assert!(updated.contains("BEFORE INSERT"), "{updated}");
        }
    }

    // 4. 函数与存储过程（MySQL & PostgreSQL）：新建 / 编辑 / 重载 / CASCADE 删除
    if lab.engine == Engine::Mysql {
        // 先删上面建的触发器，清理现场
        let p = lab
            .safety
            .propose_object_drop(&lab.id, &trg_obj, false)
            .await
            .unwrap();
        lab.confirm(p).await.unwrap();

        let fn_name = format!("{}.{}_obj_fn", lab.scope, lab.tag);
        let pr_name = format!("{}.{}_obj_pr", lab.scope, lab.tag);
        let p = lab
            .safety
            .propose_object_create(
                &lab.id,
                ManagedKind::Function,
                &format!(
                    "CREATE FUNCTION `{scope}`.`{tag}_obj_fn`(n INT) RETURNS INT DETERMINISTIC BEGIN RETURN n * 2; END",
                    scope = lab.scope,
                    tag = lab.tag
                ),
            )
            .await
            .unwrap();
        lab.confirm(p).await.unwrap();
        let p = lab
            .safety
            .propose_object_create(
                &lab.id,
                ManagedKind::Procedure,
                &format!(
                    "CREATE PROCEDURE `{scope}`.`{tag}_obj_pr`(IN n INT) BEGIN SELECT n + 1; END",
                    scope = lab.scope,
                    tag = lab.tag
                ),
            )
            .await
            .unwrap();
        lab.confirm(p).await.unwrap();

        let objects = lab.session().list_objects().await.unwrap();
        let fn_obj = objects
            .iter()
            .find(|o| o.kind == ObjectKind::Function && o.name == fn_name)
            .cloned()
            .expect("MySQL 函数应在对象树里");
        let pr_obj = objects
            .iter()
            .find(|o| o.kind == ObjectKind::Procedure && o.name == pr_name)
            .cloned()
            .expect("MySQL 存储过程应在对象树里");

        for obj in [&fn_obj, &pr_obj] {
            let draft = lab.safety.object_edit_draft(&lab.id, obj).await.unwrap();
            assert!(!draft.can_replace);
            let err = lab
                .safety
                .propose_object_replace(&lab.id, obj, &draft.editable_sql, &draft.current_ddl)
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation);

            let p = lab
                .safety
                .propose_object_drop(&lab.id, obj, false)
                .await
                .unwrap();
            let rep = lab.confirm(p).await.unwrap();
            assert_eq!(rep.snapshots.len(), 1);
            let snap = lab.safety.snapshot_header(&rep.snapshots[0]).unwrap();
            assert!(snap.is_definition());
        }
    } else if lab.engine == Engine::Postgres {
        // 触发器函数 CASCADE 删除：顺带把上面建的触发器一并删除并留下两份定义快照
        let trg_fn_obj = lab
            .session()
            .list_objects()
            .await
            .unwrap()
            .into_iter()
            .find(|o| o.kind == ObjectKind::Function && o.name == trg_fn_name)
            .expect("触发器函数");
        let p = lab
            .safety
            .propose_object_drop(&lab.id, &trg_fn_obj, true)
            .await
            .unwrap();
        let rep = lab.confirm(p).await.unwrap();
        assert_eq!(
            rep.snapshots.len(),
            2,
            "CASCADE 删触发器函数应同时留函数和触发器定义"
        );

        // 重载函数：新建单参与双参重载
        let ov_name = format!("{}.{}_calc", lab.scope, lab.tag);
        for sql in [
            format!("CREATE FUNCTION {ov_name}(n integer) RETURNS integer LANGUAGE sql AS $$ SELECT n + 1 $$"),
            format!("CREATE FUNCTION {ov_name}(a integer, b text) RETURNS text LANGUAGE sql AS $$ SELECT b || a::text $$"),
        ] {
            let p = lab
                .safety
                .propose_object_create(&lab.id, ManagedKind::Function, &sql)
                .await
                .unwrap();
            lab.confirm(p).await.unwrap();
        }
        let objects = lab.session().list_objects().await.unwrap();
        let ov1 = objects
            .iter()
            .find(|o| {
                o.kind == ObjectKind::Function
                    && o.name == ov_name
                    && o.signature.as_deref() == Some("n integer")
            })
            .cloned()
            .expect("单参重载");
        let ov2 = objects
            .iter()
            .find(|o| {
                o.kind == ObjectKind::Function
                    && o.name == ov_name
                    && o.signature.as_deref() == Some("a integer, b text")
            })
            .cloned()
            .expect("双参重载");

        // 编辑单参重载：试图改参数类型为 text 时被拒绝（避免悄悄变成新重载）
        let ov1_draft = lab.safety.object_edit_draft(&lab.id, &ov1).await.unwrap();
        assert!(ov1_draft.can_replace);
        let err = lab
            .safety
            .propose_object_replace(
                &lab.id,
                &ov1,
                &format!("CREATE OR REPLACE FUNCTION {ov_name}(n text) RETURNS text LANGUAGE sql AS $$ SELECT n $$"),
                &ov1_draft.current_ddl,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation, "{err}");

        // 保持签名原地替换单参重载：只替换单参，双参完好
        let p = lab
            .safety
            .propose_object_replace(
                &lab.id,
                &ov1,
                &format!("CREATE OR REPLACE FUNCTION {ov_name}(n integer) RETURNS integer LANGUAGE sql AS $$ SELECT n + 100 $$"),
                &ov1_draft.current_ddl,
            )
            .await
            .unwrap();
        let rep = lab.confirm(p).await.unwrap();
        assert_eq!(rep.snapshots.len(), 1);
        assert!(lab
            .session()
            .object_ddl(&ov1)
            .await
            .unwrap()
            .contains("+ 100"));

        // 只删双参重载：单参仍在
        let p = lab
            .safety
            .propose_object_drop(&lab.id, &ov2, false)
            .await
            .unwrap();
        lab.confirm(p).await.unwrap();
        let remaining: Vec<DbObject> = lab
            .session()
            .list_objects()
            .await
            .unwrap()
            .into_iter()
            .filter(|o| o.kind == ObjectKind::Function && o.name == ov_name)
            .collect();
        assert_eq!(remaining, vec![ov1.clone()]);
        let p = lab
            .safety
            .propose_object_drop(&lab.id, &ov1, false)
            .await
            .unwrap();
        lab.confirm(p).await.unwrap();

        // 存储过程：新建 → 原地替换 → 删除
        let pr_name = format!("{}.{}_proc", lab.scope, lab.tag);
        let p = lab
            .safety
            .propose_object_create(
                &lab.id,
                ManagedKind::Procedure,
                &format!("CREATE PROCEDURE {pr_name}(IN x integer) LANGUAGE plpgsql AS $$ BEGIN PERFORM x; END; $$"),
            )
            .await
            .unwrap();
        lab.confirm(p).await.unwrap();
        let pr_obj = lab
            .session()
            .list_objects()
            .await
            .unwrap()
            .into_iter()
            .find(|o| o.kind == ObjectKind::Procedure && o.name == pr_name)
            .expect("PostgreSQL 存储过程");
        let pr_draft = lab
            .safety
            .object_edit_draft(&lab.id, &pr_obj)
            .await
            .unwrap();
        assert!(pr_draft.can_replace);
        let p = lab
            .safety
            .propose_object_replace(
                &lab.id,
                &pr_obj,
                &format!("CREATE OR REPLACE PROCEDURE {pr_name}(IN x integer) LANGUAGE plpgsql AS $$ BEGIN PERFORM x + 1; END; $$"),
                &pr_draft.current_ddl,
            )
            .await
            .unwrap();
        lab.confirm(p).await.unwrap();
        assert!(lab
            .session()
            .object_ddl(&pr_obj)
            .await
            .unwrap()
            .contains("x + 1"));
        let p = lab
            .safety
            .propose_object_drop(&lab.id, &pr_obj, false)
            .await
            .unwrap();
        lab.confirm(p).await.unwrap();

        // 物化视图：can_replace = false，但支持新建与删除
        let mv_name = format!("{}.{}_mv", lab.scope, lab.tag);
        let p = lab
            .safety
            .propose_object_create(
                &lab.id,
                ManagedKind::View,
                &format!("CREATE MATERIALIZED VIEW {mv_name} AS SELECT id FROM {t}"),
            )
            .await
            .unwrap();
        lab.confirm(p).await.unwrap();
        let mv_obj = lab
            .session()
            .list_objects()
            .await
            .unwrap()
            .into_iter()
            .find(|o| o.kind == ObjectKind::View && o.name == mv_name)
            .expect("物化视图");
        let mv_draft = lab
            .safety
            .object_edit_draft(&lab.id, &mv_obj)
            .await
            .unwrap();
        assert!(!mv_draft.can_replace);
        let p = lab
            .safety
            .propose_object_drop(&lab.id, &mv_obj, false)
            .await
            .unwrap();
        assert!(
            p.statements[0].starts_with("DROP MATERIALIZED VIEW"),
            "{:?}",
            p.statements
        );
        lab.confirm(p).await.unwrap();

        // PostgreSQL 混写大小写视图：去掉引号编辑被拒（防止误写小写视图）；CASCADE 删混写大小写父视图时顺带给子视图留快照
        let mixed_parent = format!("{}.\"MyParent\"", lab.scope);
        let mixed_child = format!("{}.\"MyChild\"", lab.scope);
        lab.exec(&format!(
            "CREATE VIEW {mixed_parent} AS SELECT id FROM {t}; \
             CREATE VIEW {mixed_child} AS SELECT id FROM {mixed_parent};"
        ))
        .await;
        let mixed_obj = lab
            .session()
            .list_objects()
            .await
            .unwrap()
            .into_iter()
            .find(|o| o.kind == ObjectKind::View && o.name == format!("{}.MyParent", lab.scope))
            .expect("混写大小写视图");
        let mixed_draft = lab
            .safety
            .object_edit_draft(&lab.id, &mixed_obj)
            .await
            .unwrap();
        let err = lab
            .safety
            .propose_object_replace(
                &lab.id,
                &mixed_obj,
                &format!(
                    "CREATE OR REPLACE VIEW {}.MyParent AS SELECT id, name FROM {t}",
                    lab.scope
                ),
                &mixed_draft.current_ddl,
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            ErrorCode::Validation,
            "未加引号的混写大小写名不能替换带引号的对象：{err}"
        );
        // DROP DATABASE 评估时（不确认）也应把非系统模式的视图纳入待快照清单
        let drop_db = lab.propose(&format!("DROP DATABASE {}", lab.db_name)).await;
        assert!(
            drop_db
                .tables
                .iter()
                .any(|name| name == &format!("{}.MyParent", lab.scope)),
            "PG DROP DATABASE 必须涵盖用户视图：{:?}",
            drop_db.tables
        );
        lab.safety.discard(&drop_db.id);

        let p = lab
            .safety
            .propose_object_drop(&lab.id, &mixed_obj, true)
            .await
            .unwrap();
        let rep = lab.confirm(p).await.unwrap();
        assert_eq!(
            rep.snapshots.len(),
            2,
            "CASCADE 删混写大小写父视图应同时留父子两份视图快照"
        );

        // PostgreSQL 表名与触发器名里带字面量 `.` 时同样能精准读取 DDL
        let dotted_tbl = format!("{}.\"tbl.dot\"", lab.scope);
        lab.exec(&format!(
            "CREATE TABLE {dotted_tbl} (id int); \
             CREATE FUNCTION {scope}.{tag}_dot_fn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$; \
             CREATE TRIGGER \"trg.dot\" BEFORE INSERT ON {dotted_tbl} FOR EACH ROW EXECUTE FUNCTION {scope}.{tag}_dot_fn();",
            scope = lab.scope,
            tag = lab.tag
        ))
        .await;
        let dot_trg = lab
            .session()
            .list_objects()
            .await
            .unwrap()
            .into_iter()
            .find(|o| o.kind == ObjectKind::Trigger && o.name == format!("{}.trg.dot", lab.scope))
            .expect("带点号的触发器");
        let dot_ddl = lab.session().object_ddl(&dot_trg).await.unwrap();
        assert!(dot_ddl.contains("trg.dot"), "{dot_ddl}");
    } else {
        // SQLite：删掉上面建的触发器，并验证视图上的 INSTEAD OF 触发器在编辑 / 删除视图时都会留快照并提示
        let p = lab
            .safety
            .propose_object_drop(&lab.id, &trg_obj, false)
            .await
            .unwrap();
        lab.confirm(p).await.unwrap();

        let io_view = lab.table("io_v");
        let io_trg = format!("{}_io_trg", lab.tag);
        lab.exec(&format!(
            "CREATE VIEW {io_view} AS SELECT id, name FROM {t}; \
             CREATE TRIGGER {io_trg} INSTEAD OF INSERT ON {io_view} BEGIN SELECT 1; END;"
        ))
        .await;
        let io_obj = DbObject {
            kind: ObjectKind::View,
            name: io_view.clone(),
            table: None,
            signature: None,
        };
        let io_draft = lab
            .safety
            .object_edit_draft(&lab.id, &io_obj)
            .await
            .unwrap();
        let p = lab
            .safety
            .propose_object_replace(
                &lab.id,
                &io_obj,
                &format!("CREATE VIEW {io_view} AS SELECT id, name, score FROM {t}"),
                &io_draft.current_ddl,
            )
            .await
            .unwrap();
        assert!(
            p.reasons.iter().any(|r| r.contains("INSTEAD OF")),
            "{:?}",
            p.reasons
        );
        let rep = lab.confirm(p).await.unwrap();
        assert_eq!(rep.snapshots.len(), 2, "视图 + INSTEAD OF 触发器都要留快照");

        lab.exec(&format!(
            "CREATE TRIGGER {io_trg} INSTEAD OF INSERT ON {io_view} BEGIN SELECT 1; END;"
        ))
        .await;
        let p = lab
            .safety
            .propose_object_drop(&lab.id, &io_obj, false)
            .await
            .unwrap();
        let rep = lab.confirm(p).await.unwrap();
        assert_eq!(
            rep.snapshots.len(),
            2,
            "删视图时视图 + INSTEAD OF 触发器都要留快照"
        );
    }
}

async fn object_guards(lab: &Lab) {
    let t = lab.items().await;
    let view_name = lab.table("guard_v");
    lab.exec(&format!("CREATE VIEW {view_name} AS SELECT id FROM {t}"))
        .await;
    let view_obj = lab
        .session()
        .list_objects()
        .await
        .unwrap()
        .into_iter()
        .find(|o| o.kind == ObjectKind::View && o.name == view_name)
        .expect("测试视图");

    // 1. 夹带语句 / 类型不符 / 编辑时改名，一律在提议阶段拒绝
    let err = lab
        .safety
        .propose_object_create(&lab.id, ManagedKind::View, &format!("DROP TABLE {t}"))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Blocked);
    let err = lab
        .safety
        .propose_object_create(
            &lab.id,
            ManagedKind::View,
            &format!("CREATE VIEW {view_name}_2 AS SELECT 1; DROP TABLE {t}"),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation);
    let draft = lab
        .safety
        .object_edit_draft(&lab.id, &view_obj)
        .await
        .unwrap();
    let other_view = lab.table("other_v");
    let rename_sql = if lab.engine == Engine::Sqlite {
        format!("CREATE VIEW {other_view} AS SELECT id FROM {t}")
    } else {
        format!("CREATE OR REPLACE VIEW {other_view} AS SELECT id FROM {t}")
    };
    let err = lab
        .safety
        .propose_object_replace(&lab.id, &view_obj, &rename_sql, &draft.current_ddl)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Validation);

    // 2. 并发冲突（提议时）：打开编辑后别的会话改了定义，用旧 expected_ddl 提交时被 Conflict 拒绝
    let alter_v2 = match lab.engine {
        Engine::Sqlite => {
            format!("DROP VIEW {view_name}; CREATE VIEW {view_name} AS SELECT id, name FROM {t}")
        }
        Engine::Mysql | Engine::Postgres => {
            format!("CREATE OR REPLACE VIEW {view_name} AS SELECT id, name FROM {t}")
        }
    };
    lab.exec(&alter_v2).await;
    let edit_sql = if lab.engine == Engine::Sqlite {
        format!("CREATE VIEW {view_name} AS SELECT id, score FROM {t}")
    } else {
        format!("CREATE OR REPLACE VIEW {view_name} AS SELECT id, score FROM {t}")
    };
    let err = lab
        .safety
        .propose_object_replace(&lab.id, &view_obj, &edit_sql, &draft.current_ddl)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "{:?}: {err}", lab.engine);

    // 3. 并发冲突（确认时）：提议后别的会话改了定义，确认时拒绝且不留快照、不记历史
    let fresh_draft = lab
        .safety
        .object_edit_draft(&lab.id, &view_obj)
        .await
        .unwrap();
    let edit_v3 = if lab.engine == Engine::Sqlite {
        format!("CREATE VIEW {view_name} AS SELECT id, name, score FROM {t}")
    } else {
        format!("CREATE OR REPLACE VIEW {view_name} AS SELECT id, name, score FROM {t}")
    };
    let proposal = lab
        .safety
        .propose_object_replace(&lab.id, &view_obj, &edit_v3, &fresh_draft.current_ddl)
        .await
        .unwrap();
    let snaps_before = lab.safety.snapshots(&lab.id).unwrap().len();
    let history_before = lab.safety.history(Some(&lab.id), 20).unwrap().len();
    let other_session_sql = match lab.engine {
        Engine::Sqlite => {
            format!(
                "DROP VIEW {view_name}; CREATE VIEW {view_name} AS SELECT id, name, note FROM {t}"
            )
        }
        Engine::Mysql | Engine::Postgres => {
            format!("CREATE OR REPLACE VIEW {view_name} AS SELECT id, name, note FROM {t}")
        }
    };
    lab.exec(&other_session_sql).await;
    let err = lab.confirm(proposal).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "{:?}: {err}", lab.engine);
    assert_eq!(lab.safety.snapshots(&lab.id).unwrap().len(), snaps_before);
    assert_eq!(
        lab.safety.history(Some(&lab.id), 20).unwrap().len(),
        history_before
    );
    assert!(
        lab.session()
            .object_ddl(&view_obj)
            .await
            .unwrap()
            .contains("note"),
        "冲突拒绝后不能覆盖别的会话的改动"
    );

    // 4. 删除提议后别的会话先删掉了该对象：确认时返回 Conflict，不留快照
    let drop_proposal = lab
        .safety
        .propose_object_drop(&lab.id, &view_obj, false)
        .await
        .unwrap();
    lab.exec(&format!("DROP VIEW {view_name}")).await;
    let err = lab.confirm(drop_proposal).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "{:?}: {err}", lab.engine);
    assert_eq!(lab.safety.snapshots(&lab.id).unwrap().len(), snaps_before);

    // 5. 只读连接：模板与编辑草稿可读；创建 / 替换 / 删除一律被拦
    lab.exec(&format!("CREATE VIEW {view_name} AS SELECT id FROM {t}"))
        .await;
    lab.set_read_only(true).await;
    assert!(lab
        .safety
        .object_template(&lab.id, ManagedKind::View, Some(&t))
        .await
        .is_ok());
    let ro_draft = lab
        .safety
        .object_edit_draft(&lab.id, &view_obj)
        .await
        .unwrap();
    assert_eq!(
        lab.safety
            .propose_object_create(
                &lab.id,
                ManagedKind::View,
                &format!("CREATE VIEW {view_name}_ro AS SELECT 1")
            )
            .await
            .unwrap_err()
            .code,
        ErrorCode::Blocked
    );
    assert_eq!(
        lab.safety
            .propose_object_replace(
                &lab.id,
                &view_obj,
                &ro_draft.editable_sql,
                &ro_draft.current_ddl
            )
            .await
            .unwrap_err()
            .code,
        ErrorCode::Blocked
    );
    assert_eq!(
        lab.safety
            .propose_object_drop(&lab.id, &view_obj, false)
            .await
            .unwrap_err()
            .code,
        ErrorCode::Blocked
    );
    lab.set_read_only(false).await;
    lab.exec(&format!("DROP VIEW {view_name}")).await;
}

#[tokio::test]
async fn broken_audit_db_blocks_object_management_writes() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("harbor.db"), b"not a sqlite database").unwrap();
    let lab = Lab::open_in(dir, Engine::Sqlite).await;
    let t = lab.items().await;
    lab.exec(&format!("CREATE VIEW broken_v AS SELECT id FROM {t}"))
        .await;
    let view_obj = DbObject {
        kind: ObjectKind::View,
        name: "broken_v".to_string(),
        table: None,
        signature: None,
    };
    let draft = lab
        .safety
        .object_edit_draft(&lab.id, &view_obj)
        .await
        .unwrap();
    // 审计库损坏时，对象管理的三条写入提议入口全部失败关闭
    assert!(lab
        .safety
        .propose_object_create(
            &lab.id,
            ManagedKind::View,
            &format!("CREATE VIEW broken_v2 AS SELECT id FROM {t}")
        )
        .await
        .is_err());
    assert!(lab
        .safety
        .propose_object_replace(
            &lab.id,
            &view_obj,
            &format!("CREATE VIEW broken_v AS SELECT id, name FROM {t}"),
            &draft.current_ddl
        )
        .await
        .is_err());
    assert!(lab
        .safety
        .propose_object_drop(&lab.id, &view_obj, false)
        .await
        .is_err());
    lab.clean().await;
}

// ---------------------------------------------------------------------------
// 跨库复制与类型映射集成测试（真实跨引擎 SQLite / MySQL / PostgreSQL）
// ---------------------------------------------------------------------------

async fn confirm_proposal(
    safety: &SafetyService,
    proposal: Proposal,
) -> Result<ExecutionReport, AppError> {
    let phrase = match proposal.confirmation {
        Confirmation::None => None,
        Confirmation::TableName => proposal
            .target
            .as_deref()
            .or_else(|| proposal.tables.first().map(String::as_str))
            .map(short),
        Confirmation::DatabaseName => Some(proposal.database_name.clone()),
    };
    safety
        .confirm(&proposal.id, &Acknowledgment { phrase })
        .await
}

#[tokio::test]
async fn cross_db_copy_end_to_end_across_sqlite_mysql_postgres() {
    let dir = tempfile::tempdir().unwrap();
    let settings = Arc::new(SettingsService::new(dir.path().join("config")));
    let connections = Arc::new(ConnectionService::new(
        dir.path().join("config"),
        Box::new(MemorySecrets::new()),
        Arc::clone(&settings),
    ));
    let safety = SafetyService::new(Arc::clone(&connections), Arc::clone(&settings), dir.path());
    let tag = format!(
        "cp_{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );

    // 1. 两个 SQLite 文件：验证建表 + 数据复制（含 BLOB / NULL / 浮点）+ 撤销 + Replace 覆盖与快照
    let sq_src_path = dir.path().join("copy_src.db");
    let sq_dst_path = dir.path().join("copy_dst.db");
    crate::drivers::sqlite::create_file(&sq_src_path).unwrap();
    crate::drivers::sqlite::create_file(&sq_dst_path).unwrap();
    {
        let conn = rusqlite::Connection::open(&sq_src_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE items (
                id INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                price REAL,
                raw BLOB
             );
             INSERT INTO items VALUES (1, 'alpha', 12.5, X'DEADBEEF');
             INSERT INTO items VALUES (2, 'beta', NULL, NULL);",
        )
        .unwrap();
    }
    let sq_src = connections
        .save(
            ConnectionInput {
                id: None,
                name: "sq-src".to_string(),
                color: None,
                favorite: false,
                read_only: false,
                target: ConnectionTarget::Sqlite {
                    path: sq_src_path.to_string_lossy().into_owned(),
                },
            },
            None,
        )
        .unwrap();
    let sq_dst = connections
        .save(
            ConnectionInput {
                id: None,
                name: "sq-dst".to_string(),
                color: None,
                favorite: false,
                read_only: false,
                target: ConnectionTarget::Sqlite {
                    path: sq_dst_path.to_string_lossy().into_owned(),
                },
            },
            None,
        )
        .unwrap();
    connections.connect(&sq_src.id).await.unwrap();
    connections.connect(&sq_dst.id).await.unwrap();

    let preview = safety
        .preview_copy_create(CopyCreateRequest {
            source_connection_id: sq_src.id.clone(),
            source_table: "items".to_string(),
            target_connection_id: sq_dst.id.clone(),
            target_schema: None,
            target_table: "items_copied".to_string(),
            columns: None,
        })
        .await
        .unwrap();
    assert_eq!(preview.source_rows, 2);
    assert_eq!(preview.sample_rows.len(), 2);
    assert!(!preview.target_exists);
    assert!(preview.create_sql.is_some());

    let create_prop = safety
        .propose_copy_create(CopyCreateRequest {
            source_connection_id: sq_src.id.clone(),
            source_table: "items".to_string(),
            target_connection_id: sq_dst.id.clone(),
            target_schema: None,
            target_table: "items_copied".to_string(),
            columns: None,
        })
        .await
        .unwrap();
    assert_eq!(create_prop.source, Source::Copy);
    assert_eq!(create_prop.level, Level::L2);
    assert_eq!(create_prop.confirmation, Confirmation::TableName);
    let create_rep = confirm_proposal(&safety, create_prop).await.unwrap();
    let create_detail = safety.change_detail(&create_rep.change_id).unwrap();
    assert_eq!(create_detail.record.source, Source::Copy);
    assert_eq!(create_detail.record.status, Status::Committed);

    let mapping: Vec<DataColumnSpec> = ["id", "name", "price", "raw"]
        .into_iter()
        .map(|name| DataColumnSpec {
            source_name: name.to_string(),
            target_name: name.to_string(),
        })
        .collect();
    let data_prop = safety
        .propose_copy_data(CopyDataRequest {
            source_connection_id: sq_src.id.clone(),
            source_table: "items".to_string(),
            target_connection_id: sq_dst.id.clone(),
            target_table: "items_copied".to_string(),
            mapping: mapping.clone(),
            mode: crate::safety::load::LoadMode::Append,
        })
        .await
        .unwrap();
    assert_eq!(data_prop.source, Source::Copy);
    assert_eq!(data_prop.level, Level::L1);
    assert!(data_prop.undoable);
    let data_rep = confirm_proposal(&safety, data_prop).await.unwrap();
    assert_eq!(data_rep.rows_affected, 2);

    // 绕开驱动直接用 rusqlite 核对目标表数据（含 BLOB 与 NULL）
    {
        let conn = rusqlite::Connection::open(&sq_dst_path).unwrap();
        let mut stmt = conn
            .prepare("SELECT id, name, price, raw FROM items_copied ORDER BY id")
            .unwrap();
        let got: Vec<Vec<String>> = stmt
            .query_map([], |r| {
                Ok(vec![
                    sqlite_text(r.get_ref(0)?),
                    sqlite_text(r.get_ref(1)?),
                    sqlite_text(r.get_ref(2)?),
                    sqlite_text(r.get_ref(3)?),
                ])
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            got,
            vec![
                vec!["1", "alpha", "12.5", "DEADBEEF"],
                vec!["2", "beta", NULL, NULL],
            ]
        );
    }

    // 一键撤销复制的数据
    safety.undo(&data_rep.change_id).await.unwrap();
    {
        let conn = rusqlite::Connection::open(&sq_dst_path).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM items_copied", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "撤销跨库复制后目标表应为空");
    }

    // 已有表预览 + Replace 模式写入（L2 + 执行前整表快照）
    {
        let conn = rusqlite::Connection::open(&sq_dst_path).unwrap();
        conn.execute("INSERT INTO items_copied VALUES (99, 'old', 1.0, NULL)", [])
            .unwrap();
    }
    let exist_prev = safety
        .preview_copy_existing(&sq_src.id, "items", &sq_dst.id, "items_copied")
        .await
        .unwrap();
    assert_eq!(exist_prev.source_rows, 2);
    assert_eq!(exist_prev.target_rows, 1);
    assert_eq!(exist_prev.mappings.len(), 4);

    let replace_prop = safety
        .propose_copy_data(CopyDataRequest {
            source_connection_id: sq_src.id.clone(),
            source_table: "items".to_string(),
            target_connection_id: sq_dst.id.clone(),
            target_table: "items_copied".to_string(),
            mapping,
            mode: crate::safety::load::LoadMode::Replace,
        })
        .await
        .unwrap();
    assert_eq!(replace_prop.level, Level::L2);
    let replace_rep = confirm_proposal(&safety, replace_prop).await.unwrap();
    assert_eq!(replace_rep.snapshots.len(), 1);
    {
        let conn = rusqlite::Connection::open(&sq_dst_path).unwrap();
        let ids: Vec<i64> = conn
            .prepare("SELECT id FROM items_copied ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(ids, vec![1, 2]);
    }

    // 2. MySQL ↔ PostgreSQL ↔ SQLite 真实跨引擎复制（仅在夹具可用时运行，CI 中始终运行）
    let (Some(my_fix), Some(pg_fix)) = (DbFixture::mysql(), DbFixture::postgres()) else {
        return;
    };
    let my_probe = MysqlDriver::connect_for_test(
        &my_fix.target(SslMode::Disabled),
        &my_fix.secrets(),
        false,
        Duration::from_secs(30),
    )
    .await
    .unwrap();
    let pg_probe = PostgresDriver::connect_for_test(
        &pg_fix.target(SslMode::Disabled),
        &pg_fix.secrets(),
        false,
        Duration::from_secs(30),
    )
    .await
    .unwrap();
    let my_db = my_fix.database.clone();
    let pg_schema = tag.clone();
    pg_probe
        .raw_sql(&format!("CREATE SCHEMA \"{pg_schema}\""))
        .await
        .unwrap();

    let my_conn = connections
        .save(
            ConnectionInput {
                id: None,
                name: "my-copy".to_string(),
                color: None,
                favorite: false,
                read_only: false,
                target: ConnectionTarget::Mysql(my_fix.target(SslMode::Disabled)),
            },
            Some(ConnectionSecrets {
                password: Some(Some(my_fix.password.clone())),
                ..ConnectionSecrets::default()
            }),
        )
        .unwrap();
    let pg_conn = connections
        .save(
            ConnectionInput {
                id: None,
                name: "pg-copy".to_string(),
                color: None,
                favorite: false,
                read_only: false,
                target: ConnectionTarget::Postgres(pg_fix.target(SslMode::Disabled)),
            },
            Some(ConnectionSecrets {
                password: Some(Some(pg_fix.password.clone())),
                ..ConnectionSecrets::default()
            }),
        )
        .unwrap();
    connections.connect(&my_conn.id).await.unwrap();
    connections.connect(&pg_conn.id).await.unwrap();

    let my_src_tbl = format!("{tag}_src");
    let my_src_qual = format!("{my_db}.{my_src_tbl}");
    let my_from_pg_tbl = format!("{tag}_from_pg");
    let my_dt_tbl = format!("{tag}_dt_only");
    let my_bad_bool_tbl = format!("{tag}_bad_bool");

    my_probe
        .raw_sql(&format!(
            "CREATE TABLE `{my_db}`.`{my_src_tbl}` (
                id BIGINT UNSIGNED NOT NULL PRIMARY KEY,
                active TINYINT(1) NOT NULL,
                cnt INT UNSIGNED NOT NULL,
                amount DECIMAL(12, 2) NOT NULL,
                payload JSON,
                raw LONGBLOB,
                created_at DATETIME NOT NULL,
                title VARCHAR(80) NOT NULL
             );
             INSERT INTO `{my_db}`.`{my_src_tbl}` VALUES
                (9000000000000000001, 1, 3000000000, 1234.50, '{{\"k\":1}}', X'DEADBEEF', '2026-12-19 10:20:30', 'hello'),
                (9000000000000000002, 0, 42, -0.05, NULL, NULL, '2026-01-02 03:04:05', 'world');"
        ))
        .await
        .unwrap();

    // 2a. MySQL → PostgreSQL 新建表并复制数据
    let m2p_prev = safety
        .preview_copy_create(CopyCreateRequest {
            source_connection_id: my_conn.id.clone(),
            source_table: my_src_qual.clone(),
            target_connection_id: pg_conn.id.clone(),
            target_schema: Some(pg_schema.clone()),
            target_table: "from_mysql".to_string(),
            columns: None,
        })
        .await
        .unwrap();
    assert!(m2p_prev.available_schemas.contains(&pg_schema));
    let m2p_sql = m2p_prev.create_sql.as_deref().unwrap();
    assert!(m2p_sql.contains("\"id\" NUMERIC(20, 0) NOT NULL"));
    assert!(m2p_sql.contains("\"active\" BOOLEAN NOT NULL"));
    assert!(m2p_sql.contains("\"cnt\" BIGINT NOT NULL"));
    assert!(m2p_sql.contains("\"payload\" JSONB"));
    assert!(m2p_sql.contains("\"raw\" BYTEA"));

    let p = safety
        .propose_copy_create(CopyCreateRequest {
            source_connection_id: my_conn.id.clone(),
            source_table: my_src_qual.clone(),
            target_connection_id: pg_conn.id.clone(),
            target_schema: Some(pg_schema.clone()),
            target_table: "from_mysql".to_string(),
            columns: None,
        })
        .await
        .unwrap();
    confirm_proposal(&safety, p).await.unwrap();

    let m2p_mapping: Vec<DataColumnSpec> = [
        "id",
        "active",
        "cnt",
        "amount",
        "payload",
        "raw",
        "created_at",
        "title",
    ]
    .into_iter()
    .map(|name| DataColumnSpec {
        source_name: name.to_string(),
        target_name: name.to_string(),
    })
    .collect();
    let p = safety
        .propose_copy_data(CopyDataRequest {
            source_connection_id: my_conn.id.clone(),
            source_table: my_src_qual.clone(),
            target_connection_id: pg_conn.id.clone(),
            target_table: format!("{pg_schema}.from_mysql"),
            mapping: m2p_mapping.clone(),
            mode: crate::safety::load::LoadMode::Append,
        })
        .await
        .unwrap();
    assert_eq!(p.source, Source::Copy);
    let rep = confirm_proposal(&safety, p).await.unwrap();
    assert_eq!(rep.rows_affected, 2);

    // 独立探针直接读 PostgreSQL 核对数值、布尔、JSONB 与 BYTEA
    let pg_check = pg_probe
        .scalar(&format!(
            "SELECT id::text || '|' || active::text || '|' || cnt::text || '|' || amount::text || '|' || encode(raw, 'hex') \
             FROM \"{pg_schema}\".\"from_mysql\" ORDER BY id LIMIT 1"
        ))
        .await
        .unwrap();
    assert_eq!(
        pg_check,
        "9000000000000000001|true|3000000000|1234.50|deadbeef"
    );

    // MySQL TINYINT(1) 含非 0/1 值 2 时，写进 PG BOOLEAN 必须在碰目标库前报错
    my_probe
        .raw_sql(&format!(
            "CREATE TABLE `{my_db}`.`{my_bad_bool_tbl}` (id BIGINT UNSIGNED PRIMARY KEY, active TINYINT(1) NOT NULL);
             INSERT INTO `{my_db}`.`{my_bad_bool_tbl}` VALUES (1, 2);"
        ))
        .await
        .unwrap();
    let bad_err = safety
        .propose_copy_data(CopyDataRequest {
            source_connection_id: my_conn.id.clone(),
            source_table: format!("{my_db}.{my_bad_bool_tbl}"),
            target_connection_id: pg_conn.id.clone(),
            target_table: format!("{pg_schema}.from_mysql"),
            mapping: vec![
                DataColumnSpec {
                    source_name: "id".to_string(),
                    target_name: "id".to_string(),
                },
                DataColumnSpec {
                    source_name: "active".to_string(),
                    target_name: "active".to_string(),
                },
            ],
            mode: crate::safety::load::LoadMode::Append,
        })
        .await
        .unwrap_err();
    assert_eq!(bad_err.code, ErrorCode::Validation, "{bad_err}");

    // 2b. PostgreSQL → MySQL（TEXT 主键自动映成 VARCHAR(255)、TIMESTAMPTZ 映成 VARCHAR(64)、BOOLEAN→TINYINT(1)、TIME→TIME(6) 回读校验）
    pg_probe
        .raw_sql(&format!(
            "CREATE TABLE \"{pg_schema}\".\"pg_src\" (
                code TEXT PRIMARY KEY,
                enabled BOOLEAN NOT NULL,
                uid UUID NOT NULL,
                updated_at TIMESTAMPTZ NOT NULL,
                clock TIME NOT NULL,
                meta JSONB,
                raw BYTEA,
                price NUMERIC(28, 8) NOT NULL
             );
             INSERT INTO \"{pg_schema}\".\"pg_src\" VALUES
                ('SKU-1', true, '550e8400-e29b-41d4-a716-446655440000', '2026-12-19 08:30:00+00', '12:34:56', '{{\"ok\":true}}', E'\\\\xdeadbeef', 12345678901234567890.12345678);"
        ))
        .await
        .unwrap();

    let p = safety
        .propose_copy_create(CopyCreateRequest {
            source_connection_id: pg_conn.id.clone(),
            source_table: format!("{pg_schema}.pg_src"),
            target_connection_id: my_conn.id.clone(),
            target_schema: Some(my_db.clone()),
            target_table: my_from_pg_tbl.clone(),
            columns: None,
        })
        .await
        .unwrap();
    confirm_proposal(&safety, p).await.unwrap();

    let pg_cols: Vec<DataColumnSpec> = [
        "code",
        "enabled",
        "uid",
        "updated_at",
        "clock",
        "meta",
        "raw",
        "price",
    ]
    .into_iter()
    .map(|name| DataColumnSpec {
        source_name: name.to_string(),
        target_name: name.to_string(),
    })
    .collect();
    let p = safety
        .propose_copy_data(CopyDataRequest {
            source_connection_id: pg_conn.id.clone(),
            source_table: format!("{pg_schema}.pg_src"),
            target_connection_id: my_conn.id.clone(),
            target_table: format!("{my_db}.{my_from_pg_tbl}"),
            mapping: pg_cols.clone(),
            mode: crate::safety::load::LoadMode::Append,
        })
        .await
        .unwrap();
    let rep = confirm_proposal(&safety, p).await.unwrap();
    assert_eq!(rep.rows_affected, 1);

    let my_check = my_probe
        .scalar(&format!(
            "SELECT CONCAT(code, '|', enabled, '|', uid, '|', TIME_FORMAT(clock, '%H:%i:%s'), '|', HEX(raw), '|', CAST(price AS CHAR)) \
             FROM `{my_db}`.`{my_from_pg_tbl}` WHERE code = 'SKU-1'"
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        my_check,
        "SKU-1|1|550e8400-e29b-41d4-a716-446655440000|12:34:56|DEADBEEF|12345678901234567890.12345678"
    );

    // 审核回归 #5：PostgreSQL 无前缀名 vs public.表名 指向同一张表时必须拦截自复制
    let pg_self_tbl = format!("{tag}_self");
    pg_probe
        .raw_sql(&format!(
            "CREATE TABLE \"public\".\"{pg_self_tbl}\" (id INT PRIMARY KEY);
             INSERT INTO \"public\".\"{pg_self_tbl}\" VALUES (1);"
        ))
        .await
        .unwrap();
    let self_err = safety
        .propose_copy_data(CopyDataRequest {
            source_connection_id: pg_conn.id.clone(),
            source_table: pg_self_tbl.clone(),
            target_connection_id: pg_conn.id.clone(),
            target_table: format!("public.{pg_self_tbl}"),
            mapping: vec![DataColumnSpec {
                source_name: "id".to_string(),
                target_name: "id".to_string(),
            }],
            mode: crate::safety::load::LoadMode::Append,
        })
        .await
        .unwrap_err();
    assert_eq!(self_err.code, ErrorCode::Validation, "{self_err}");
    let _ = pg_probe
        .raw_sql(&format!(
            "DROP TABLE IF EXISTS \"public\".\"{pg_self_tbl}\""
        ))
        .await;

    // PG TIMESTAMPTZ 直接往 MySQL DATETIME 写会被拦截，不悄悄丢时区
    my_probe
        .raw_sql(&format!(
            "CREATE TABLE `{my_db}`.`{my_dt_tbl}` (code VARCHAR(64) PRIMARY KEY, updated_at DATETIME NOT NULL);"
        ))
        .await
        .unwrap();
    let tz_err = safety
        .propose_copy_data(CopyDataRequest {
            source_connection_id: pg_conn.id.clone(),
            source_table: format!("{pg_schema}.pg_src"),
            target_connection_id: my_conn.id.clone(),
            target_table: format!("{my_db}.{my_dt_tbl}"),
            mapping: vec![
                DataColumnSpec {
                    source_name: "code".to_string(),
                    target_name: "code".to_string(),
                },
                DataColumnSpec {
                    source_name: "updated_at".to_string(),
                    target_name: "updated_at".to_string(),
                },
            ],
            mode: crate::safety::load::LoadMode::Append,
        })
        .await
        .unwrap_err();
    assert_eq!(tz_err.code, ErrorCode::Validation, "{tz_err}");

    // 2c. PostgreSQL → SQLite：高精度 NUMERIC(28,8) 保 TEXT 不丢精度，BYTEA 保 BLOB，BOOLEAN 存 1
    let p = safety
        .propose_copy_create(CopyCreateRequest {
            source_connection_id: pg_conn.id.clone(),
            source_table: format!("{pg_schema}.pg_src"),
            target_connection_id: sq_dst.id.clone(),
            target_schema: None,
            target_table: "from_pg".to_string(),
            columns: None,
        })
        .await
        .unwrap();
    confirm_proposal(&safety, p).await.unwrap();
    let p = safety
        .propose_copy_data(CopyDataRequest {
            source_connection_id: pg_conn.id.clone(),
            source_table: format!("{pg_schema}.pg_src"),
            target_connection_id: sq_dst.id.clone(),
            target_table: "from_pg".to_string(),
            mapping: pg_cols,
            mode: crate::safety::load::LoadMode::Append,
        })
        .await
        .unwrap();
    confirm_proposal(&safety, p).await.unwrap();
    {
        let conn = rusqlite::Connection::open(&sq_dst_path).unwrap();
        let row: (String, i64, String, String) = conn
            .query_row(
                "SELECT code, enabled, hex(raw), price FROM from_pg WHERE code = 'SKU-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (
                "SKU-1".to_string(),
                1,
                "DEADBEEF".to_string(),
                "12345678901234567890.12345678".to_string()
            )
        );
    }

    // 清理夹具里的临时表与模式
    let _ = my_probe
        .raw_sql(&format!(
            "DROP TABLE IF EXISTS `{my_db}`.`{my_src_tbl}`, `{my_db}`.`{my_from_pg_tbl}`, `{my_db}`.`{my_dt_tbl}`, `{my_db}`.`{my_bad_bool_tbl}`"
        ))
        .await;
    let _ = pg_probe
        .raw_sql(&format!("DROP SCHEMA IF EXISTS \"{pg_schema}\" CASCADE"))
        .await;
}

#[tokio::test]
async fn cross_db_copy_guards_readonly_conflict_self_copy_injection_and_audit() {
    let dir = tempfile::tempdir().unwrap();
    let settings = Arc::new(SettingsService::new(dir.path().join("config")));
    let connections = Arc::new(ConnectionService::new(
        dir.path().join("config"),
        Box::new(MemorySecrets::new()),
        Arc::clone(&settings),
    ));
    let safety = SafetyService::new(Arc::clone(&connections), Arc::clone(&settings), dir.path());

    let src_path = dir.path().join("ro_src.db");
    let dst_path = dir.path().join("ro_dst.db");
    crate::drivers::sqlite::create_file(&src_path).unwrap();
    crate::drivers::sqlite::create_file(&dst_path).unwrap();
    {
        let conn = rusqlite::Connection::open(&src_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE empty_t (id INTEGER PRIMARY KEY, name TEXT);
             INSERT INTO t VALUES (1, 'ok');",
        )
        .unwrap();
        let dst = rusqlite::Connection::open(&dst_path).unwrap();
        dst.execute_batch("CREATE TABLE existing (id INTEGER PRIMARY KEY, name TEXT);")
            .unwrap();
    }

    // 源连接只读，目标连接先设为只读
    let src_ro = connections
        .save(
            ConnectionInput {
                id: None,
                name: "src-ro".to_string(),
                color: None,
                favorite: false,
                read_only: true,
                target: ConnectionTarget::Sqlite {
                    path: src_path.to_string_lossy().into_owned(),
                },
            },
            None,
        )
        .unwrap();
    let dst_ro = connections
        .save(
            ConnectionInput {
                id: None,
                name: "dst-ro".to_string(),
                color: None,
                favorite: false,
                read_only: true,
                target: ConnectionTarget::Sqlite {
                    path: dst_path.to_string_lossy().into_owned(),
                },
            },
            None,
        )
        .unwrap();
    let dst_rw = connections
        .save(
            ConnectionInput {
                id: None,
                name: "dst-rw".to_string(),
                color: None,
                favorite: false,
                read_only: false,
                target: ConnectionTarget::Sqlite {
                    path: dst_path.to_string_lossy().into_owned(),
                },
            },
            None,
        )
        .unwrap();
    connections.connect(&src_ro.id).await.unwrap();
    connections.connect(&dst_ro.id).await.unwrap();
    connections.connect(&dst_rw.id).await.unwrap();

    // 1. 目标只读：允许预览，拒绝全部写提议
    assert!(safety
        .preview_copy_create(CopyCreateRequest {
            source_connection_id: src_ro.id.clone(),
            source_table: "t".to_string(),
            target_connection_id: dst_ro.id.clone(),
            target_schema: None,
            target_table: "new_t".to_string(),
            columns: None,
        })
        .await
        .is_ok());
    assert!(safety
        .preview_copy_existing(&src_ro.id, "t", &dst_ro.id, "existing")
        .await
        .is_ok());
    assert_eq!(
        safety
            .propose_copy_create(CopyCreateRequest {
                source_connection_id: src_ro.id.clone(),
                source_table: "t".to_string(),
                target_connection_id: dst_ro.id.clone(),
                target_schema: None,
                target_table: "new_t".to_string(),
                columns: None,
            })
            .await
            .unwrap_err()
            .code,
        ErrorCode::Blocked
    );
    assert_eq!(
        safety
            .propose_copy_data(CopyDataRequest {
                source_connection_id: src_ro.id.clone(),
                source_table: "t".to_string(),
                target_connection_id: dst_ro.id.clone(),
                target_table: "existing".to_string(),
                mapping: vec![DataColumnSpec {
                    source_name: "id".to_string(),
                    target_name: "id".to_string(),
                }],
                mode: crate::safety::load::LoadMode::Append,
            })
            .await
            .unwrap_err()
            .code,
        ErrorCode::Blocked
    );

    // 2. 源只读 + 目标可写：允许复制到已有表
    let ok_prop = safety
        .propose_copy_data(CopyDataRequest {
            source_connection_id: src_ro.id.clone(),
            source_table: "t".to_string(),
            target_connection_id: dst_rw.id.clone(),
            target_table: "existing".to_string(),
            mapping: vec![
                DataColumnSpec {
                    source_name: "id".to_string(),
                    target_name: "id".to_string(),
                },
                DataColumnSpec {
                    source_name: "name".to_string(),
                    target_name: "name".to_string(),
                },
            ],
            mode: crate::safety::load::LoadMode::Append,
        })
        .await
        .unwrap();
    confirm_proposal(&safety, ok_prop).await.unwrap();

    // 3. 禁止复制到自身
    assert_eq!(
        safety
            .preview_copy_existing(&dst_rw.id, "existing", &dst_rw.id, "existing")
            .await
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );
    assert_eq!(
        safety
            .propose_copy_data(CopyDataRequest {
                source_connection_id: dst_rw.id.clone(),
                source_table: "existing".to_string(),
                target_connection_id: dst_rw.id.clone(),
                target_table: "existing".to_string(),
                mapping: vec![DataColumnSpec {
                    source_name: "id".to_string(),
                    target_name: "id".to_string(),
                }],
                mode: crate::safety::load::LoadMode::Append,
            })
            .await
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );

    // 4. 目标表已存在时 propose_copy_create 报 Conflict
    assert_eq!(
        safety
            .propose_copy_create(CopyCreateRequest {
                source_connection_id: src_ro.id.clone(),
                source_table: "t".to_string(),
                target_connection_id: dst_rw.id.clone(),
                target_schema: None,
                target_table: "existing".to_string(),
                columns: None,
            })
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );

    // 5. 类型名注入拦截
    assert_eq!(
        safety
            .propose_copy_create(CopyCreateRequest {
                source_connection_id: src_ro.id.clone(),
                source_table: "t".to_string(),
                target_connection_id: dst_rw.id.clone(),
                target_schema: None,
                target_table: "evil_t".to_string(),
                columns: Some(vec![CreateColumnSpec {
                    source_name: "id".to_string(),
                    target_name: "id".to_string(),
                    target_type: "INTEGER DEFAULT 1".to_string(),
                    nullable: false,
                    primary_key: true,
                    include: true,
                }]),
            })
            .await
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );

    // 6. 空源表拒绝复制数据
    assert_eq!(
        safety
            .propose_copy_data(CopyDataRequest {
                source_connection_id: src_ro.id.clone(),
                source_table: "empty_t".to_string(),
                target_connection_id: dst_rw.id.clone(),
                target_table: "existing".to_string(),
                mapping: vec![DataColumnSpec {
                    source_name: "id".to_string(),
                    target_name: "id".to_string(),
                }],
                mode: crate::safety::load::LoadMode::Append,
            })
            .await
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );

    // 8. 审核回归 #1：评估后目标表结构被改（新增列），确认时必须以 Conflict 拒绝且不写入
    {
        let conn = rusqlite::Connection::open(&src_path).unwrap();
        conn.execute("INSERT INTO t VALUES (2, 'drift')", [])
            .unwrap();
    }
    let drift_prop = safety
        .propose_copy_data(CopyDataRequest {
            source_connection_id: src_ro.id.clone(),
            source_table: "t".to_string(),
            target_connection_id: dst_rw.id.clone(),
            target_table: "existing".to_string(),
            mapping: vec![
                DataColumnSpec {
                    source_name: "id".to_string(),
                    target_name: "id".to_string(),
                },
                DataColumnSpec {
                    source_name: "name".to_string(),
                    target_name: "name".to_string(),
                },
            ],
            mode: crate::safety::load::LoadMode::Replace,
        })
        .await
        .unwrap();
    {
        let dst = rusqlite::Connection::open(&dst_path).unwrap();
        dst.execute_batch("ALTER TABLE existing ADD COLUMN extra TEXT;")
            .unwrap();
    }
    let drift_err = confirm_proposal(&safety, drift_prop).await.unwrap_err();
    assert_eq!(drift_err.code, ErrorCode::Conflict, "{drift_err}");
    {
        let dst = rusqlite::Connection::open(&dst_path).unwrap();
        let count: i64 = dst
            .query_row("SELECT count(*) FROM existing", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            count, 1,
            "结构漂移被拒后目标表应保持原样（仅第 2 步写入的 1 行）"
        );
    }

    // 9. 审核回归 #2：SQLite 带点表名 "a.b" 挂触发器 → 升至 L2 留快照且要求确认完整表名 "a.b"
    {
        let dst = rusqlite::Connection::open(&dst_path).unwrap();
        dst.execute_batch(
            r#"CREATE TABLE "a.b" (id INTEGER PRIMARY KEY, name TEXT);
               CREATE TABLE trig_log (note TEXT);
               CREATE TRIGGER trg_ab AFTER INSERT ON "a.b" BEGIN
                   INSERT INTO trig_log VALUES (NEW.name);
               END;"#,
        )
        .unwrap();
    }
    let dot_prop = safety
        .propose_copy_data(CopyDataRequest {
            source_connection_id: src_ro.id.clone(),
            source_table: "t".to_string(),
            target_connection_id: dst_rw.id.clone(),
            target_table: "a.b".to_string(),
            mapping: vec![
                DataColumnSpec {
                    source_name: "id".to_string(),
                    target_name: "id".to_string(),
                },
                DataColumnSpec {
                    source_name: "name".to_string(),
                    target_name: "name".to_string(),
                },
            ],
            mode: crate::safety::load::LoadMode::Append,
        })
        .await
        .unwrap();
    assert_eq!(
        dot_prop.level,
        Level::L2,
        "带点表名挂触发器不得漏检降级为 L1"
    );
    assert_eq!(dot_prop.confirmation, Confirmation::TableName);
    assert_eq!(dot_prop.confirmation_phrase.as_deref(), Some("a.b"));
    // 仅输入点号后半段 "b" 必须被拒
    let bad_ack = safety
        .confirm(
            &dot_prop.id,
            &Acknowledgment {
                phrase: Some("b".to_string()),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(bad_ack.code, ErrorCode::Confirmation, "{bad_ack}");
    // 重新提议并输入完整表名 "a.b" → 成功并留下 1 份快照
    let dot_prop2 = safety
        .propose_copy_data(CopyDataRequest {
            source_connection_id: src_ro.id.clone(),
            source_table: "t".to_string(),
            target_connection_id: dst_rw.id.clone(),
            target_table: "a.b".to_string(),
            mapping: vec![
                DataColumnSpec {
                    source_name: "id".to_string(),
                    target_name: "id".to_string(),
                },
                DataColumnSpec {
                    source_name: "name".to_string(),
                    target_name: "name".to_string(),
                },
            ],
            mode: crate::safety::load::LoadMode::Append,
        })
        .await
        .unwrap();
    let dot_rep = safety
        .confirm(
            &dot_prop2.id,
            &Acknowledgment {
                phrase: Some("a.b".to_string()),
            },
        )
        .await
        .unwrap();
    assert_eq!(dot_rep.rows_affected, 2);
    assert_eq!(dot_rep.snapshots.len(), 1);

    // 7. 审计库损坏：建表与数据复制全部 fail-closed
    let broken_dir = tempfile::tempdir().unwrap();
    std::fs::write(broken_dir.path().join("harbor.db"), b"not sqlite").unwrap();
    let broken_lab = Lab::open_in(broken_dir, Engine::Sqlite).await;
    let items = broken_lab.items().await;
    assert!(broken_lab
        .safety
        .propose_copy_create(CopyCreateRequest {
            source_connection_id: broken_lab.id.clone(),
            source_table: items.clone(),
            target_connection_id: broken_lab.id.clone(),
            target_schema: None,
            target_table: "items_2".to_string(),
            columns: None,
        })
        .await
        .is_err());
    broken_lab
        .exec("CREATE TABLE dst_broken (id INTEGER PRIMARY KEY, name TEXT)")
        .await;
    assert!(broken_lab
        .safety
        .propose_copy_data(CopyDataRequest {
            source_connection_id: broken_lab.id.clone(),
            source_table: items,
            target_connection_id: broken_lab.id.clone(),
            target_table: "dst_broken".to_string(),
            mapping: vec![DataColumnSpec {
                source_name: "id".to_string(),
                target_name: "id".to_string(),
            }],
            mode: crate::safety::load::LoadMode::Append,
        })
        .await
        .is_err());
    broken_lab.clean().await;
}
