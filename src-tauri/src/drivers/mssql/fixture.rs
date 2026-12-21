//! SQL Server 单元测试、对抗审计回归测试与真实 Docker 夹具端到端集成测试。
//!
//! 真实夹具测试遵循独立验证原则：所有写入与恢复完成后另开一条独立的 `MssqlDriver` 连接
//! 核对数据库真实状态，并核对本地审计库 `harbor.db` 的持久化记录。

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use super::{format_numeric, MssqlDriver};
use crate::{
    alter::{self, AlterColumn, AlterContext, AlterOp},
    copy::{self, CopyCreateRequest, CopyDataRequest, DataColumnSpec},
    drivers::{
        endpoint::{Secrets, ServerTarget, SslMode},
        fixture::DbFixture,
        value::{ColumnFilter, RowDelete, RowInsert, SortSpec},
        CellKind, CellUpdate, DbCell, DbDriver, DbObject, DbValue, Dialect, FilterOp, ObjectKind,
        RowUpdate, TableChangeset, TableColumn, TableIndex, TableQuery, TableStructure,
    },
    editor::export::{self, ExportFormat},
    error::ErrorCode,
    objects::{self, ManagedKind},
    safety::{
        audit::Source,
        load::LoadMode,
        service::{Acknowledgment, Confirmation, SqlOutcome},
        SafetyService,
    },
    sql::{self, Category, Level},
    vault::{
        ConnectionInput, ConnectionSecrets, ConnectionService, ConnectionTarget, MemorySecrets,
        SettingsService,
    },
};

static SCHEMA_SEQ: AtomicUsize = AtomicUsize::new(0);

fn col(name: &str, ty: &str, nullable: bool, pk: bool, pk_pos: i64) -> TableColumn {
    TableColumn {
        name: name.to_string(),
        declared_type: ty.to_string(),
        nullable,
        primary_key: pk,
        primary_key_position: pk_pos,
        default_value: None,
        generated: false,
        extras: None,
    }
}

fn make_services(dir: &std::path::Path) -> (Arc<ConnectionService>, SafetyService) {
    let config_dir = dir.join("config");
    let settings = Arc::new(SettingsService::new(config_dir.clone()));
    let connections = Arc::new(ConnectionService::new(
        config_dir,
        Box::new(MemorySecrets::new()),
        Arc::clone(&settings),
    ));
    let safety = SafetyService::new(Arc::clone(&connections), settings, dir);
    (connections, safety)
}

fn save_mssql_conn(
    connections: &ConnectionService,
    name: &str,
    target: ServerTarget,
    password: &str,
    read_only: bool,
) -> String {
    connections
        .save(
            ConnectionInput {
                id: None,
                name: name.to_string(),
                color: Some("blue".to_string()),
                favorite: false,
                read_only,
                target: ConnectionTarget::Mssql(target),
            },
            Some(ConnectionSecrets {
                password: Some(Some(password.to_string())),
                ..ConnectionSecrets::default()
            }),
        )
        .unwrap()
        .id
}

fn ack_for(proposal: &crate::safety::service::Proposal) -> Acknowledgment {
    match proposal.confirmation {
        Confirmation::None => Acknowledgment { phrase: None },
        Confirmation::TableName | Confirmation::DatabaseName => Acknowledgment {
            phrase: proposal.confirmation_phrase.clone(),
        },
    }
}

fn unique_schema() -> String {
    format!(
        "t_{}_{}",
        std::process::id(),
        SCHEMA_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

async fn drop_schema_cascade(driver: &MssqlDriver, schema: &str) {
    // SQL Server DROP SCHEMA 要求先删模式里的所有对象
    let sql = format!(
        "DECLARE @sql NVARCHAR(MAX) = N''; \
         SELECT @sql += N'ALTER TABLE ' + QUOTENAME(s.name) + N'.' + QUOTENAME(t.name) + N' DROP CONSTRAINT ' + QUOTENAME(fk.name) + N';' \
         FROM sys.foreign_keys fk \
         JOIN sys.tables t ON t.object_id = fk.parent_object_id \
         JOIN sys.schemas s ON s.schema_id = t.schema_id \
         WHERE s.name = N'{schema}'; \
         EXEC sp_executesql @sql; \
         SET @sql = N''; \
         SELECT @sql += CASE o.type \
           WHEN 'V' THEN N'DROP VIEW ' \
           WHEN 'P' THEN N'DROP PROCEDURE ' \
           WHEN 'FN' THEN N'DROP FUNCTION ' \
           WHEN 'IF' THEN N'DROP FUNCTION ' \
           WHEN 'TF' THEN N'DROP FUNCTION ' \
           WHEN 'U' THEN N'DROP TABLE ' \
           END + QUOTENAME(s.name) + N'.' + QUOTENAME(o.name) + N';' \
         FROM sys.objects o \
         JOIN sys.schemas s ON s.schema_id = o.schema_id \
         WHERE s.name = N'{schema}' AND o.type IN ('V','P','FN','IF','TF','U'); \
         EXEC sp_executesql @sql; \
         IF EXISTS (SELECT 1 FROM sys.schemas WHERE name = N'{schema}') DROP SCHEMA [{schema}];"
    );
    let _ = driver.raw_sql(&sql).await;
}

// ===========================================================================
// 1. 纯逻辑单元测试与全部 18 项对抗审计回归测试（不依赖 Docker）
// ===========================================================================

#[test]
fn tsql_analyzer_classifies_queries_dml_ddl_blacklist_and_session_guards() {
    // 1. 只读查询（含 TOP / OFFSET FETCH / 方括号标识符）
    let s = sql::analyze(
        Dialect::Mssql,
        "SELECT TOP (10) [id], [name] FROM [dbo].[users] ORDER BY [id] ASC",
    );
    assert!(s.is_read_only(), "{s:?}");
    assert_eq!(s.statements[0].placeholders, 0);

    // 2. 表级加锁提示：顶层 WITH、子查询、无 WITH 语法、TABLOCK、REPEATABLEREAD 全部升 L2（不再算只读）
    for locked_sql in [
        "SELECT [id] FROM [dbo].[users] WITH (UPDLOCK, ROWLOCK) WHERE [id] = 1",
        "SELECT 1 WHERE EXISTS (SELECT 1 FROM [dbo].[users] WITH (TABLOCKX))",
        "SELECT (SELECT TOP 1 [id] FROM [dbo].[users] WITH (XLOCK))",
        "SELECT [id] FROM [dbo].[users] (TABLOCKX)",
        "SELECT [id] FROM [dbo].[users] WITH (TABLOCK)",
        "SELECT [id] FROM [dbo].[users] WITH (REPEATABLEREAD)",
    ] {
        let locked = sql::analyze(Dialect::Mssql, locked_sql);
        assert!(
            !locked.is_read_only(),
            "必须拒绝只读放行: {locked_sql} -> {locked:?}"
        );
        assert_eq!(locked.level(), Level::L2, "{locked_sql}: {locked:?}");
    }
    // PostgreSQL 子查询内的 FOR UPDATE 同样必须升 L2
    let pg_sub_lock = sql::analyze(
        Dialect::Postgres,
        "SELECT 1 WHERE EXISTS (SELECT 1 FROM users FOR UPDATE)",
    );
    assert!(!pg_sub_lock.is_read_only(), "{pg_sub_lock:?}");
    assert_eq!(pg_sub_lock.level(), Level::L2);

    // 3. 单表带 WHERE 的 UPDATE（含 @P1/@P2 占位符）为 L1 并带 WriteShape
    let upd = sql::analyze(
        Dialect::Mssql,
        "UPDATE [dbo].[users] SET [name] = @P1 WHERE [id] = @P2",
    );
    assert_eq!(upd.level(), Level::L1);
    assert_eq!(upd.statements[0].placeholders, 2);
    assert!(upd.statements[0].shape.is_some());

    // 4. 带 OUTPUT 的 DML 升级 L2 且不留逐行镜像
    let out_dml = sql::analyze(
        Dialect::Mssql,
        "DELETE FROM [dbo].[users] OUTPUT DELETED.[id] WHERE [id] = 1",
    );
    assert_eq!(out_dml.level(), Level::L2);
    assert!(out_dml.statements[0].shape.is_none());

    // 5. 危险 T-SQL：黑名单 + 会话参数保护 + 绝不把 L3 降级为 L1
    for danger in [
        "EXEC master..xp_cmdshell 'whoami'",
        "WAITFOR DELAY '00:00:05'",
        "BULK INSERT [dbo].[t] FROM '/etc/passwd'",
        "EXEC sp_execute_external_script @language = N'Python'",
        "EXEC sp_executesql N'DROP TABLE [dbo].[users]'",
        "SHUTDOWN WITH NOWAIT",
        "DBCC CHECKDB",
    ] {
        let res = sql::analyze(Dialect::Mssql, danger);
        assert_eq!(res.level(), Level::L3, "{danger}: {res:?}");
        assert!(
            !res.statements[0].blacklisted.is_empty(),
            "必须命中黑名单: {danger} -> {res:?}"
        );
    }

    // SET 夹带 OPENROWSET 绝不可被降级为 L1
    let set_openrowset = sql::analyze(
        Dialect::Mssql,
        "SET @x = (SELECT * FROM OPENROWSET('SQLNCLI', 'x', 'SELECT 1'))",
    );
    assert_eq!(set_openrowset.level(), Level::L3, "{set_openrowset:?}");
    assert!(!set_openrowset.statements[0].blacklisted.is_empty());

    // 破坏长连接与闸门语义的 SET 选项一律拒绝
    for bad_set in [
        "SET ROWCOUNT 0",
        "SET XACT_ABORT OFF",
        "SET NOCOUNT ON",
        "SET TEXTSIZE 1",
        "SET STATISTICS XML ON",
        "SET QUOTED_IDENTIFIER OFF",
        "SET ARITHABORT OFF",
        "SET ANSI_NULLS OFF",
        "SET DATEFORMAT dmy",
        "USE master",
    ] {
        let res = sql::analyze(Dialect::Mssql, bad_set);
        assert!(res.refused().is_some(), "必须拒绝: {bad_set} -> {res:?}");
    }

    // 6. WITH ... MERGE 必须提取目标表（不能逃逸快照）
    let cte_merge = sql::analyze(
        Dialect::Mssql,
        "WITH s AS (SELECT 1 AS id) MERGE INTO [dbo].[users] AS t USING s ON t.id = s.id WHEN MATCHED THEN DELETE",
    );
    assert!(
        cte_merge.statements[0]
            .tables
            .iter()
            .any(|t| t == "dbo.users")
            || cte_merge.refused().is_some(),
        "WITH MERGE 必须记录目标表或拒绝: {cte_merge:?}"
    );

    // 7. 触发器/过程体内偷渡动态 EXEC / SHUTDOWN 必须命中黑名单并升 L3
    let trig_exec = sql::analyze(
        Dialect::Mssql,
        "CREATE OR ALTER TRIGGER [dbo].[tr_evil] ON [dbo].[users] AFTER INSERT AS BEGIN EXEC('xp_cmdshell ''whoami'''); END;",
    );
    assert_eq!(trig_exec.level(), Level::L3, "{trig_exec:?}");
    assert!(
        !trig_exec.statements[0].blacklisted.is_empty(),
        "{trig_exec:?}"
    );

    // 8. T-SQL ALTER TABLE ... ALTER COLUMN 严格单句兜底 + 拒绝多余子句与括号逃逸
    let alt = sql::analyze(
        Dialect::Mssql,
        "ALTER TABLE [dbo].[users] ALTER COLUMN [name] NVARCHAR(100) NOT NULL",
    );
    assert!(alt.refused().is_none(), "{alt:?}");
    assert_eq!(alt.statements[0].verb, "ALTER TABLE");
    assert_eq!(alt.statements[0].category, Category::Ddl);
    assert_eq!(alt.statements[0].tables, vec!["dbo.users"]);

    for bad_alt in [
        "ALTER TABLE [dbo].[users] ALTER COLUMN [name] NVARCHAR(100) DEFAULT 'x'",
        "ALTER TABLE [dbo].[users] ALTER COLUMN [name] INT ) AS ( SELECT 1",
        "ALTER TABLE [dbo].[users] ALTER COLUMN [name] INT ) WITH (SYSTEM_VERSIONING = ON",
        "ALTER TABLE [dbo].[users] ALTER COLUMN [name] INT ) ON [PRIMARY] (",
    ] {
        let res = sql::analyze(Dialect::Mssql, bad_alt);
        assert!(
            res.refused().is_some(),
            "畸形 ALTER COLUMN 必须拒绝: {bad_alt} -> {res:?}"
        );
    }

    // 9. T-SQL 对象定义（含 BEGIN TRAN、BEGIN TRY ... END TRY BEGIN CATCH ... END CATCH）
    for (kind, sample) in [
        (
            ObjectKind::View,
            "CREATE OR ALTER VIEW [dbo].[v_users] AS SELECT [id], [name] FROM [dbo].[users];",
        ),
        (
            ObjectKind::Trigger,
            "CREATE OR ALTER TRIGGER [dbo].[tr_users] ON [dbo].[users] AFTER INSERT AS BEGIN SET NOCOUNT ON; SELECT 1; END;",
        ),
        (
            ObjectKind::Function,
            "CREATE OR ALTER FUNCTION [dbo].[fn_inc](@n INT) RETURNS INT AS BEGIN RETURN @n + 1; END;",
        ),
        (
            ObjectKind::Procedure,
            "CREATE OR ALTER PROCEDURE [dbo].[sp_echo] @n INT AS BEGIN SET NOCOUNT ON; IF @n > 0 BEGIN SELECT @n; END; END;",
        ),
        (
            ObjectKind::Procedure,
            "CREATE OR ALTER PROCEDURE [dbo].[sp_tran] AS BEGIN BEGIN TRAN; SELECT 1; COMMIT; END;",
        ),
        (
            ObjectKind::Procedure,
            "CREATE OR ALTER PROCEDURE [dbo].[sp_try] AS BEGIN TRY SELECT 1; END TRY BEGIN CATCH SELECT 2; END CATCH;",
        ),
    ] {
        let parsed = sql::analyze(Dialect::Mssql, sample);
        assert!(parsed.refused().is_none(), "{kind:?}: {sample} -> {parsed:?}");
        assert_eq!(parsed.statements.len(), 1);
        assert_eq!(parsed.statements[0].created, Some(kind));
        assert!(parsed.statements[0].or_replace, "{kind:?}: {parsed:?}");
        assert_eq!(parsed.statements[0].placeholders, 0);
        // 拆分器也必须把它认作恰好 1 条语句
        let parts = crate::sql::split(Dialect::Mssql, sample).expect("split ok");
        assert_eq!(parts.len(), 1, "拆分器错切了: {sample}");
    }

    // 10. 多句偷渡分号（含 END CATCH 后偷渡）必须被拒绝或拆出多句
    for smuggle in [
        "CREATE PROCEDURE [dbo].[sp_bad] AS BEGIN SELECT 1; END; DROP TABLE [dbo].[users];",
        "CREATE PROCEDURE [dbo].[sp_bad2] AS BEGIN TRY SELECT 1; END TRY BEGIN CATCH SELECT 2; END CATCH; DROP TABLE [dbo].[users];",
    ] {
        let res = sql::analyze(Dialect::Mssql, smuggle);
        assert!(
            res.refused().is_some() || res.statements.len() > 1,
            "{smuggle}: {res:?}"
        );
    }
}

#[test]
fn tsql_numeric_formatting_alter_objects_copy_and_export_rules_work() {
    // 0. tiberius Numeric 精确格式化（规避 tiberius 0.12 Display 输出 -12.-34）
    use tiberius::numeric::Numeric;
    assert_eq!(format_numeric(Numeric::new_with_scale(-1234, 2)), "-12.34");
    assert_eq!(format_numeric(Numeric::new_with_scale(-50, 2)), "-0.50");
    assert_eq!(format_numeric(Numeric::new_with_scale(-5, 2)), "-0.05");
    assert_eq!(format_numeric(Numeric::new_with_scale(0, 2)), "0.00");
    assert_eq!(format_numeric(Numeric::new_with_scale(42, 0)), "42");
    assert_eq!(
        format_numeric(Numeric::new_with_scale(123456, 4)),
        "12.3456"
    );

    // 1. Alter Table（ADD 不带 COLUMN、ALTER COLUMN、DROP INDEX ... ON ...）
    let structure = TableStructure {
        kind: ObjectKind::Table,
        columns: vec![
            col("id", "INT", false, true, 1),
            col("name", "NVARCHAR(50)", false, false, 0),
        ],
        indexes: vec![TableIndex {
            name: "idx_name".to_string(),
            unique: false,
            origin: "c".to_string(),
            columns: vec![Some("name".to_string())],
        }],
        foreign_keys: Vec::new(),
        key_columns: Some(vec!["id".to_string()]),
        editable: true,
        autoincrement: true,
    };
    let ctx = AlterContext {
        dialect: Dialect::Mssql,
        structure: &structure,
        table: "[dbo].[users]",
        short_table: "users",
        taken: &[],
        catalog: &[],
    };
    let plan = alter::plan(
        &ctx,
        &[
            AlterOp::DropIndex {
                name: "idx_name".to_string(),
            },
            AlterOp::AddColumn {
                column: AlterColumn {
                    name: "bio".to_string(),
                    declared_type: "NVARCHAR(200)".to_string(),
                    nullable: true,
                    default_value: None,
                },
            },
            AlterOp::ModifyColumn {
                name: "name".to_string(),
                declared_type: Some("NVARCHAR(120)".to_string()),
                nullable: Some(true),
                default: None,
            },
        ],
    )
    .expect("MSSQL alter plan");
    assert_eq!(plan.dialect, "mssql");
    assert_eq!(
        plan.script,
        vec![
            "DROP INDEX [idx_name] ON [dbo].[users]",
            "ALTER TABLE [dbo].[users] ADD [bio] NVARCHAR(200)",
            "ALTER TABLE [dbo].[users] ALTER COLUMN [name] NVARCHAR(120) NULL",
        ]
    );
    assert_eq!(plan.batch, plan.script);

    // 2. Objects 模板、前导注释 CREATE OR ALTER 改写、DROP 语句
    for kind in [
        ManagedKind::View,
        ManagedKind::Trigger,
        ManagedKind::Function,
        ManagedKind::Procedure,
    ] {
        let tpl = objects::template(Dialect::Mssql, kind, Some("dbo"), Some("dbo.users")).unwrap();
        let validated = objects::validate_create(Dialect::Mssql, kind, &tpl.sql).unwrap();
        assert_eq!(validated.created, Some(kind.as_object_kind()));
        let obj = DbObject {
            kind: kind.as_object_kind(),
            name: format!("dbo.new_{}", kind.as_def_kind()),
            table: (kind == ManagedKind::Trigger).then(|| "dbo.users".to_string()),
            signature: None,
        };
        let commented = format!("-- 头部注释\n/* 块注释 */\n{}", tpl.sql);
        let draft = objects::edit_draft(Dialect::Mssql, &obj, &commented).unwrap();
        assert!(draft.can_replace);
        assert!(
            draft.editable_sql.contains("CREATE OR ALTER "),
            "{}",
            draft.editable_sql
        );
        let replace = objects::validate_replace(
            Dialect::Mssql,
            &obj,
            &tpl.sql,
            Some("dbo"),
            &draft.editable_sql,
        )
        .unwrap();
        assert_eq!(replace.statements.len(), 1);
        let drop = objects::drop_sql(Dialect::Mssql, &obj, &tpl.sql, false).unwrap();
        assert!(drop.starts_with("DROP "), "{drop}");
    }

    // 3. Cross-DB Copy：类型映射（含 SQL Server timestamp=rowversion → BYTEA）
    assert_eq!(
        copy::map_column_type(Dialect::Postgres, Dialect::Mssql, "boolean", false).target_type,
        "BIT"
    );
    assert_eq!(
        copy::map_column_type(Dialect::Postgres, Dialect::Mssql, "uuid", false).target_type,
        "UNIQUEIDENTIFIER"
    );
    assert_eq!(
        copy::map_column_type(Dialect::Postgres, Dialect::Mssql, "bytea", false).target_type,
        "VARBINARY(MAX)"
    );
    assert_eq!(
        copy::map_column_type(Dialect::Postgres, Dialect::Mssql, "text", true).target_type,
        "NVARCHAR(255)"
    );
    assert_eq!(
        copy::map_column_type(Dialect::Mssql, Dialect::Postgres, "uniqueidentifier", false)
            .target_type,
        "UUID"
    );
    assert_eq!(
        copy::map_column_type(Dialect::Mssql, Dialect::Postgres, "bit", false).target_type,
        "BOOLEAN"
    );
    assert_eq!(
        copy::map_column_type(Dialect::Mssql, Dialect::Postgres, "timestamp", false).target_type,
        "BYTEA"
    );
    let create_plan = copy::build_create_plan(
        Dialect::Postgres,
        Dialect::Mssql,
        &structure,
        Some("dbo"),
        "users_copy",
        None,
    )
    .expect("MSSQL create plan");
    assert!(create_plan
        .create_sql
        .contains("CREATE TABLE [dbo].[users_copy]"));

    // 4. SQL 导出格式（N'...' Unicode 字符串与 0x... 二进制字面量）
    let rows = crate::drivers::RawRows {
        columns: vec![
            crate::drivers::guard::RawColumn {
                name: "title".to_string(),
                declared_type: "NVARCHAR(50)".to_string(),
            },
            crate::drivers::guard::RawColumn {
                name: "raw".to_string(),
                declared_type: "VARBINARY(16)".to_string(),
            },
            crate::drivers::guard::RawColumn {
                name: "ok".to_string(),
                declared_type: "BIT".to_string(),
            },
        ],
        rows: vec![vec![
            DbCell {
                kind: CellKind::Text,
                value: Some("你好'世界".to_string()),
            },
            DbCell {
                kind: CellKind::Bytes,
                value: Some("deadbeef".to_string()),
            },
            DbCell {
                kind: CellKind::Bool,
                value: Some("true".to_string()),
            },
        ]],
        truncated: false,
    };
    let exported = export::render(
        ExportFormat::Sql,
        &rows,
        Some("dbo.items"),
        Dialect::Mssql,
        false,
    )
    .unwrap();
    assert!(
        exported.contains(
            "INSERT INTO [dbo].[items] ([title], [raw], [ok]) VALUES (N'你好''世界', 0xdeadbeef, 1);"
        ),
        "{exported}"
    );
}

// ===========================================================================
// 2. 真实 Docker 夹具端到端集成测试（dbharbor-mssql + TLS + 双跳 SSH）
// ===========================================================================

#[tokio::test]
async fn auth_tls_modes_and_double_jump_ssh_tunnel_work_against_real_mssql() {
    let Some(f) = DbFixture::mssql() else {
        return;
    };

    // 1. 错误密码必须被拒绝且报错绝不泄露密码
    let bad_pw = "wrong-mssql-secret-999";
    let err = MssqlDriver::connect(
        &f.target(SslMode::Disabled),
        &Secrets {
            password: Some(bad_pw.to_string()),
            ..Secrets::default()
        },
        false,
    )
    .await
    .expect_err("错误密码必须被拒");
    assert_eq!(err.code, ErrorCode::Connection, "{err:?}");
    assert!(!err.message.contains(bad_pw), "报错不能泄露密码");

    // 2. Disabled 明文直连
    let plain = MssqlDriver::connect(&f.target(SslMode::Disabled), &f.secrets(), false)
        .await
        .expect("Disabled 模式应可连上");
    assert!(
        plain.engine_label().contains("SQL"),
        "引擎标签应包含 SQL: {}",
        plain.engine_label()
    );
    let ping = plain
        .read_raw("SELECT 1 AS ok", &[], 10, false)
        .await
        .unwrap();
    assert_eq!(ping.rows[0][0].value.as_deref(), Some("1"));

    // 3. Preferred 优先加密（容忍自签名/私有 CA，绝不 panic）
    let pref = MssqlDriver::connect(&f.target(SslMode::Preferred), &f.secrets(), false)
        .await
        .expect("Preferred 模式应走 TLS 成功且不 panic");
    let enc = pref
        .read_raw(
            "SELECT encrypt_option FROM sys.dm_exec_connections WHERE session_id = @@SPID",
            &[],
            10,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        enc.rows[0][0].value.as_deref(),
        Some("TRUE"),
        "Preferred 模式在服务端支持 TLS 时应实际加密连接"
    );

    // 4. Required（系统公共根证书）：面对测试私有 CA 必须失败（Tls）
    let req_err = MssqlDriver::connect(&f.target(SslMode::Required), &f.secrets(), false)
        .await
        .expect_err("Required 面对私有 CA 必须报错");
    assert_eq!(req_err.code, ErrorCode::Tls, "{req_err:?}");

    // 5. CustomCa 正确 CA 成功，错误 CA 必须失败，多证书链给出明确错误
    let custom = MssqlDriver::connect(&f.target(SslMode::CustomCa), &f.secrets(), false)
        .await
        .expect("CustomCa 配正确 CA 必须成功");
    let custom_enc = custom
        .read_raw(
            "SELECT encrypt_option FROM sys.dm_exec_connections WHERE session_id = @@SPID",
            &[],
            10,
            false,
        )
        .await
        .unwrap();
    assert_eq!(custom_enc.rows[0][0].value.as_deref(), Some("TRUE"));

    let mut wrong_ca = f.target(SslMode::CustomCa);
    wrong_ca.ssl.ca_file = Some(f.wrong_ca_file.to_string_lossy().into_owned());
    let wrong_err = MssqlDriver::connect(&wrong_ca, &f.secrets(), false)
        .await
        .expect_err("错误 CA 必须拒绝");
    assert_eq!(wrong_err.code, ErrorCode::Tls, "{wrong_err:?}");

    // 多证书 PEM 文件提前给出清晰 fail-closed 提示
    let tmp = tempfile::tempdir().unwrap();
    let multi_pem = tmp.path().join("multi.pem");
    let ca_text = std::fs::read_to_string(&f.ca_file).unwrap();
    std::fs::write(&multi_pem, format!("{ca_text}\n{ca_text}")).unwrap();
    let mut multi_target = f.target(SslMode::CustomCa);
    multi_target.ssl.ca_file = Some(multi_pem.to_string_lossy().into_owned());
    let multi_err = MssqlDriver::connect(&multi_target, &f.secrets(), false)
        .await
        .expect_err("多证书 PEM 必须明确拒绝");
    assert_eq!(multi_err.code, ErrorCode::Tls, "{multi_err:?}");

    // 6. 双跳 SSH 隧道（jump -> inner -> dbharbor-mssql）+ CustomCa SNI/SAN 校验
    if f.ssh.is_some() {
        let tunnel_target = f.tunnel_target(f.key_auth(), true);
        let tunnel_driver = MssqlDriver::connect(&tunnel_target, &f.tunnel_secrets(), false)
            .await
            .expect("双跳 SSH 隧道 + CustomCa 校验 dbharbor-mssql SAN 必须成功");
        let r = tunnel_driver
            .read_raw("SELECT DB_NAME()", &[], 10, false)
            .await
            .unwrap();
        assert_eq!(r.rows[0][0].value.as_deref(), Some("dbharbor"));
    }
}

#[tokio::test]
async fn introspection_grid_sorting_cursor_types_null_binary_and_readonly_rollback_work() {
    let Some(f) = DbFixture::mssql() else {
        return;
    };
    let driver = MssqlDriver::connect(&f.target(SslMode::CustomCa), &f.secrets(), false)
        .await
        .unwrap();
    let verifier = MssqlDriver::connect(&f.target(SslMode::CustomCa), &f.secrets(), false)
        .await
        .unwrap();
    let schema = unique_schema();
    drop_schema_cascade(&driver, &schema).await;

    let full_dept = format!("{schema}.departments");
    let full_emp = format!("{schema}.employees");
    let full_view = format!("{schema}.v_emps");

    driver
        .raw_sql(&format!("CREATE SCHEMA [{schema}]"))
        .await
        .unwrap();
    driver
        .raw_sql(&format!(
            "CREATE TABLE [{schema}].[departments] ( \
                [id] INT IDENTITY(10, 5) NOT NULL PRIMARY KEY, \
                [code] NVARCHAR(32) NOT NULL CONSTRAINT [UQ_{schema}_code] UNIQUE, \
                [title] NVARCHAR(80) NOT NULL \
            )"
        ))
        .await
        .unwrap();
    driver
        .raw_sql(&format!(
            "CREATE TABLE [{schema}].[employees] ( \
                [id] INT IDENTITY(1, 1) NOT NULL PRIMARY KEY, \
                [dept_id] INT NOT NULL REFERENCES [{schema}].[departments]([id]), \
                [full_name] NVARCHAR(100) NOT NULL, \
                [amount] DECIMAL(12, 2) NULL, \
                [wage] MONEY NULL, \
                [active] BIT NOT NULL, \
                [bin_val] VARBINARY(16) NULL, \
                [uid_val] UNIQUEIDENTIFIER NULL, \
                [hired_at] DATETIME2(3) NULL, \
                [tz_at] DATETIMEOFFSET(3) NULL, \
                [n] INT NOT NULL DEFAULT 1, \
                [doubled] AS ([n] * 2) \
            )"
        ))
        .await
        .unwrap();
    // 含 INCLUDE 列的二级索引（验证 sys.index_columns key_ordinal > 0 & is_included_column = 0）
    driver
        .raw_sql(&format!(
            "CREATE INDEX [IX_{schema}_emp_name] ON [{schema}].[employees] ([full_name]) INCLUDE ([wage])"
        ))
        .await
        .unwrap();
    driver
        .raw_sql(&format!(
            "CREATE VIEW [{schema}].[v_emps] AS SELECT [id], [full_name], [wage] FROM [{schema}].[employees]"
        ))
        .await
        .unwrap();
    driver
        .raw_sql(&format!(
            "CREATE FUNCTION [{schema}].[fn_double](@x INT) RETURNS INT AS BEGIN RETURN @x * 2; END"
        ))
        .await
        .unwrap();
    driver
        .raw_sql(&format!(
            "CREATE PROCEDURE [{schema}].[sp_count] AS BEGIN SELECT COUNT(*) FROM [{schema}].[employees]; END"
        ))
        .await
        .unwrap();

    // 插入含中文、通配符 [test]%_、负小数、4 位小数 MONEY、NULL 与非空 VARBINARY、非 UTC DATETIMEOFFSET 的测试行
    driver
        .raw_sql(&format!(
            "INSERT INTO [{schema}].[departments] ([code], [title]) VALUES (N'ENG', N'研发部')"
        ))
        .await
        .unwrap();
    driver
        .raw_sql(&format!(
            "INSERT INTO [{schema}].[employees] \
             ([dept_id], [full_name], [amount], [wage], [active], [bin_val], [uid_val], [hired_at], [tz_at], [n]) \
             VALUES \
             (10, N'林知行 [test]%_', -12.34, 12.3456, 1, 0xDEADBEEF, '550e8400-e29b-41d4-a716-446655440001', '2026-06-15T09:30:00.123', '2026-06-15T20:00:00.000+08:00', 7), \
             (10, N'陈墨', -0.50, 99.0001, 0, NULL, '550e8400-e29b-41d4-a716-446655440002', '2026-06-16T10:00:00.000', '2026-06-16T08:15:00.000-05:00', 3), \
             (10, N'赵清', 100.00, 50.2500, 1, 0xCAFE, '550e8400-e29b-41d4-a716-446655440003', '2026-06-17T11:00:00.000', '2026-06-17T12:00:00.000+00:00', 5)"
        ))
        .await
        .unwrap();

    // 1. 内省核对
    assert_eq!(
        driver.default_schema().await.unwrap().as_deref(),
        Some("dbo")
    );
    let objs = driver.list_objects().await.unwrap();
    assert!(objs
        .iter()
        .any(|o| o.kind == ObjectKind::Table && o.name == full_emp));
    assert!(objs
        .iter()
        .any(|o| o.kind == ObjectKind::View && o.name == full_view));
    assert!(objs
        .iter()
        .any(|o| o.kind == ObjectKind::Function && o.name == format!("{schema}.fn_double")));
    assert!(objs
        .iter()
        .any(|o| o.kind == ObjectKind::Procedure && o.name == format!("{schema}.sp_count")));

    let emp_struct = driver.table_structure(&full_emp).await.unwrap();
    assert!(emp_struct.editable);
    assert!(emp_struct.autoincrement);
    assert_eq!(emp_struct.key_columns, Some(vec!["id".to_string()]));
    assert!(emp_struct
        .columns
        .iter()
        .any(|c| c.name == "doubled" && c.generated));
    // INCLUDE 列 wage 绝不可混入索引键列
    let sec_idx = emp_struct
        .indexes
        .iter()
        .find(|i| i.name == format!("IX_{schema}_emp_name"))
        .expect("二级索引应存在");
    assert_eq!(sec_idx.columns, vec![Some("full_name".to_string())]);
    // 唯一约束 origin 应为 "u"
    let dept_struct = driver.table_structure(&full_dept).await.unwrap();
    assert!(dept_struct
        .indexes
        .iter()
        .any(|i| i.name == format!("UQ_{schema}_code") && i.origin == "u"));

    // DDL 保真度：实际 IDENTITY(10,5) 与计算列 AS
    let dept_ddl = driver
        .object_ddl(&DbObject {
            kind: ObjectKind::Table,
            name: full_dept.clone(),
            table: None,
            signature: None,
        })
        .await
        .unwrap();
    assert!(dept_ddl.contains("IDENTITY(10,5)"), "{dept_ddl}");
    let emp_ddl = driver
        .object_ddl(&DbObject {
            kind: ObjectKind::Table,
            name: full_emp.clone(),
            table: None,
            signature: None,
        })
        .await
        .unwrap();
    assert!(emp_ddl.contains("[doubled] AS"), "{emp_ddl}");

    // 2. 数据网格：按主键列 DESC 排序（验证不会触发 SQL Server Error 169！）+ 游标翻页
    let page1 = driver
        .query(&TableQuery {
            table: full_emp.clone(),
            offset: 0,
            limit: 2,
            sort: vec![SortSpec {
                column: "id".to_string(),
                desc: true,
            }],
            filters: Vec::new(),
            cursor: None,
            skip_count: false,
        })
        .await
        .expect("按主键列排序不可触发 Error 169");
    assert_eq!(page1.total, 3);
    assert_eq!(page1.rows.len(), 2);
    assert_eq!(page1.rows[0].cells[0].value.as_deref(), Some("3"));
    assert_eq!(page1.rows[1].cells[0].value.as_deref(), Some("2"));
    let next_cursor = page1.next_cursor.clone().expect("应有下一页游标");

    let page2 = driver
        .query(&TableQuery {
            table: full_emp.clone(),
            offset: 0,
            limit: 2,
            sort: vec![SortSpec {
                column: "id".to_string(),
                desc: true,
            }],
            filters: Vec::new(),
            cursor: Some(next_cursor),
            skip_count: false,
        })
        .await
        .unwrap();
    assert_eq!(page2.rows.len(), 1);
    assert_eq!(page2.rows[0].cells[0].value.as_deref(), Some("1"));
    // 验证 MONEY 保留完整 4 位小数（12.3456）、VARBINARY 小写 hex（deadbeef）
    assert_eq!(page2.rows[0].cells[3].value.as_deref(), Some("-12.34"));
    assert_eq!(page2.rows[0].cells[4].value.as_deref(), Some("12.3456"));
    assert_eq!(page2.rows[0].cells[5].value.as_deref(), Some("true"));
    assert_eq!(page2.rows[0].cells[6].value.as_deref(), Some("deadbeef"));

    // 视图按任意列排序同样不能触发 Error 169
    let view_sorted = driver
        .query(&TableQuery {
            table: full_view.clone(),
            offset: 0,
            limit: 10,
            sort: vec![SortSpec {
                column: "full_name".to_string(),
                desc: false,
            }],
            filters: Vec::new(),
            cursor: None,
            skip_count: false,
        })
        .await
        .expect("视图排序不可触发 Error 169");
    assert_eq!(view_sorted.rows.len(), 3);

    // LIKE `[test]%_` 转义筛选：必须只命中包含字面 `[test]%_` 的第 1 行
    let filtered = driver
        .query(&TableQuery {
            table: full_emp.clone(),
            offset: 0,
            limit: 10,
            sort: Vec::new(),
            filters: vec![ColumnFilter {
                column: "full_name".to_string(),
                op: FilterOp::Contains,
                value: "[test]%_".to_string(),
            }],
            cursor: None,
            skip_count: false,
        })
        .await
        .unwrap();
    assert_eq!(filtered.total, 1);
    assert_eq!(filtered.rows[0].cells[0].value.as_deref(), Some("1"));

    // 3. read_raw：负 DECIMAL 与 DATETIMEOFFSET 时区本地时间正确格式化 + 强制 ROLLBACK 零写入
    let raw_types = driver
        .read_raw(
            &format!("SELECT [amount], [tz_at] FROM [{schema}].[employees] ORDER BY [id]"),
            &[],
            10,
            true,
        )
        .await
        .unwrap();
    assert_eq!(raw_types.rows[0][0].value.as_deref(), Some("-12.34"));
    assert_eq!(
        raw_types.rows[0][1].value.as_deref(),
        Some("2026-06-15 20:00:00 +08:00")
    );
    assert_eq!(raw_types.rows[1][0].value.as_deref(), Some("-0.50"));
    assert_eq!(
        raw_types.rows[1][1].value.as_deref(),
        Some("2026-06-16 08:15:00 -05:00")
    );

    // 直接往 read_raw 发 INSERT：外层无条件 ROLLBACK，独立连接核对行数零增加！
    let _ = driver
        .read_raw(
            &format!(
                "INSERT INTO [{schema}].[departments] ([code], [title]) VALUES (N'EVIL', N'不该落盘')"
            ),
            &[],
            10,
            false,
        )
        .await;
    let check_cnt = verifier
        .read_raw(
            &format!("SELECT COUNT(*) FROM [{schema}].[departments]"),
            &[],
            10,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        check_cnt.rows[0][0].value.as_deref(),
        Some("1"),
        "read_raw 必须无条件 ROLLBACK，绝不能让任何写入落盘"
    );

    drop_schema_cascade(&driver, &schema).await;
}

#[tokio::test]
async fn safety_gate_crud_undo_identity_restore_alter_objects_copy_and_readonly_work_end_to_end() {
    let Some(f) = DbFixture::mssql() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let (connections, safety) = make_services(tmp.path());

    let rw_id = save_mssql_conn(
        &connections,
        "test-mssql-rw",
        f.target(SslMode::CustomCa),
        &f.password,
        false,
    );
    let ro_id = save_mssql_conn(
        &connections,
        "test-mssql-ro",
        f.target(SslMode::CustomCa),
        &f.password,
        true,
    );
    connections.connect(&rw_id).await.unwrap();
    connections.connect(&ro_id).await.unwrap();

    // 另开独立连接核对真实落盘状态
    let verifier = MssqlDriver::connect(&f.target(SslMode::CustomCa), &f.secrets(), false)
        .await
        .unwrap();
    let schema = unique_schema();
    drop_schema_cascade(&verifier, &schema).await;

    verifier
        .raw_sql(&format!("CREATE SCHEMA [{schema}]"))
        .await
        .unwrap();
    let full_items = format!("{schema}.items");
    verifier
        .raw_sql(&format!(
            "CREATE TABLE [{schema}].[items] ( \
                [id] INT IDENTITY(1, 1) NOT NULL PRIMARY KEY, \
                [name] NVARCHAR(100) NOT NULL, \
                [wage] MONEY NULL, \
                [payload] VARBINARY(16) NULL \
            )"
        ))
        .await
        .unwrap();
    // 故意加一个返回结果集的 AFTER INSERT 触发器，验证 SCOPE_IDENTITY() 仍能准确取到最后一个结果集！
    verifier
        .raw_sql(&format!(
            "CREATE TRIGGER [{schema}].[tr_items_echo] ON [{schema}].[items] AFTER INSERT AS BEGIN SELECT 999 AS trig_noise; END"
        ))
        .await
        .unwrap();
    verifier
        .raw_sql(&format!(
            "CREATE INDEX [IX_{schema}_name] ON [{schema}].[items] ([name])"
        ))
        .await
        .unwrap();

    // 1. 网格 L1 新增（含 VARBINARY NULL + 触发器噪声结果集）-> 独立验证 -> 撤销删回 0 行
    let ins_prop = safety
        .propose_grid(
            &rw_id,
            &TableChangeset {
                table: full_items.clone(),
                updates: Vec::new(),
                inserts: vec![RowInsert {
                    values: vec![
                        CellUpdate {
                            column: "name".to_string(),
                            value: DbValue::Text("首条记录".to_string()).to_cell(),
                        },
                        CellUpdate {
                            column: "wage".to_string(),
                            value: DbCell {
                                kind: CellKind::Numeric,
                                value: Some("12.3456".to_string()),
                            },
                        },
                        CellUpdate {
                            column: "payload".to_string(),
                            value: DbCell {
                                kind: CellKind::Null,
                                value: None,
                            },
                        },
                    ],
                }],
                deletes: Vec::new(),
            },
        )
        .await
        .expect("含 VARBINARY NULL 的网格新增提议必须成功");
    // 表上有 AFTER INSERT 触发器，SafetyService 通过 sys.triggers 自动升级为 L2 并标明不可单行撤销（改拍整表快照）；
    // 同时本次插入验证了触发器返回噪声结果集时 SCOPE_IDENTITY() 仍能准确读取最后结果集不报错！
    assert_eq!(ins_prop.level, Level::L2);
    let ins_rep = safety
        .confirm(&ins_prop.id, &ack_for(&ins_prop))
        .await
        .expect("含触发器结果集与 VARBINARY NULL 的新增必须成功");
    assert!(!ins_rep.undoable, "有触发器副作用时不可假装单行可撤销");
    assert!(
        !ins_rep.snapshots.is_empty(),
        "有触发器副作用时必须留整表快照"
    );

    let after_ins = verifier
        .read_raw(
            &format!(
                "SELECT [id], [name], CONVERT(NVARCHAR(MAX), [wage], 2) FROM [{schema}].[items]"
            ),
            &[],
            10,
            false,
        )
        .await
        .unwrap();
    assert_eq!(after_ins.rows.len(), 1);
    let inserted_id = after_ins.rows[0][0].value.clone().unwrap();
    assert_eq!(after_ins.rows[0][2].value.as_deref(), Some("12.3456"));

    // 2. 删掉触发器并清空后，验证干净表的 L1 新增 + 撤销、L1 更新（VARBINARY -> NULL）+ 撤销、删除 + 回收站 IDENTITY_INSERT 放回
    verifier
        .raw_sql(&format!(
            "DROP TRIGGER [{schema}].[tr_items_echo]; DELETE FROM [{schema}].[items];"
        ))
        .await
        .unwrap();
    let l1_ins_prop = safety
        .propose_grid(
            &rw_id,
            &TableChangeset {
                table: full_items.clone(),
                updates: Vec::new(),
                inserts: vec![RowInsert {
                    values: vec![
                        CellUpdate {
                            column: "name".to_string(),
                            value: DbValue::Text("可撤销新增".to_string()).to_cell(),
                        },
                        CellUpdate {
                            column: "wage".to_string(),
                            value: DbCell {
                                kind: CellKind::Numeric,
                                value: Some("12.3456".to_string()),
                            },
                        },
                        CellUpdate {
                            column: "payload".to_string(),
                            value: DbCell {
                                kind: CellKind::Null,
                                value: None,
                            },
                        },
                    ],
                }],
                deletes: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(l1_ins_prop.level, Level::L1);
    let l1_ins_rep = safety
        .confirm(&l1_ins_prop.id, &ack_for(&l1_ins_prop))
        .await
        .unwrap();
    assert!(l1_ins_rep.undoable);
    let _ = safety
        .undo(&l1_ins_rep.change_id)
        .await
        .expect("撤销新增必须成功");
    let after_undo_ins = verifier
        .read_raw(
            &format!("SELECT COUNT(*) FROM [{schema}].[items]"),
            &[],
            10,
            false,
        )
        .await
        .unwrap();
    assert_eq!(after_undo_ins.rows[0][0].value.as_deref(), Some("0"));
    verifier
        .raw_sql(&format!(
            "INSERT INTO [{schema}].[items] ([name], [wage], [payload]) VALUES (N'原始名称', 88.1234, 0xABCD)"
        ))
        .await
        .unwrap();
    let row_id = verifier
        .read_raw(
            &format!("SELECT MAX([id]) FROM [{schema}].[items]"),
            &[],
            10,
            false,
        )
        .await
        .unwrap()
        .rows[0][0]
        .value
        .clone()
        .unwrap();
    let key_cell = DbCell {
        kind: CellKind::Int,
        value: Some(row_id.clone()),
    };

    // L1 更新：把 payload 从 0xABCD 改为 NULL（验证不会报 Error 257！）
    let upd_prop = safety
        .propose_grid(
            &rw_id,
            &TableChangeset {
                table: full_items.clone(),
                updates: vec![RowUpdate {
                    key: vec![key_cell.clone()],
                    set: vec![
                        CellUpdate {
                            column: "name".to_string(),
                            value: DbValue::Text("改后名称".to_string()).to_cell(),
                        },
                        CellUpdate {
                            column: "payload".to_string(),
                            value: DbCell {
                                kind: CellKind::Null,
                                value: None,
                            },
                        },
                    ],
                }],
                inserts: Vec::new(),
                deletes: Vec::new(),
            },
        )
        .await
        .unwrap();
    // 删掉触发器后单行有主键更新回归 L1
    assert_eq!(upd_prop.level, Level::L1);
    let upd_rep = safety
        .confirm(&upd_prop.id, &ack_for(&upd_prop))
        .await
        .expect("把 VARBINARY 改 NULL 必须成功");
    assert!(upd_rep.undoable);
    // 撤销更新：冲突检测与写回必须把 name 与 0xABCD 完整还原！
    safety
        .undo(&upd_rep.change_id)
        .await
        .expect("撤销 VARBINARY NULL 更新必须成功");
    let restored_upd = verifier
        .read_raw(
            &format!("SELECT [name], LOWER(CONVERT(VARCHAR(MAX), [payload], 2)) FROM [{schema}].[items] WHERE [id] = {row_id}"),
            &[],
            10,
            false,
        )
        .await
        .unwrap();
    assert_eq!(restored_upd.rows[0][0].value.as_deref(), Some("原始名称"));
    assert_eq!(restored_upd.rows[0][1].value.as_deref(), Some("abcd"));

    // L1 删除 -> 回收站放回（需要自动 SET IDENTITY_INSERT ON/OFF 恢复原 ID！）
    let del_prop = safety
        .propose_grid(
            &rw_id,
            &TableChangeset {
                table: full_items.clone(),
                updates: Vec::new(),
                inserts: Vec::new(),
                deletes: vec![RowDelete {
                    key: vec![key_cell],
                }],
            },
        )
        .await
        .unwrap();
    safety
        .confirm(&del_prop.id, &ack_for(&del_prop))
        .await
        .unwrap();
    let bin = safety.recycle(&rw_id).unwrap();
    let deleted_entry = bin
        .iter()
        .find(|e| e.table_name == full_items && e.restored_at.is_none())
        .expect("回收站应有被删行");
    safety
        .recycle_restore(&deleted_entry.id)
        .await
        .expect("回收站放回 IDENTITY 行必须通过 SET IDENTITY_INSERT 成功");
    let back = verifier
        .read_raw(
            &format!("SELECT [id], [name] FROM [{schema}].[items] WHERE [id] = {row_id}"),
            &[],
            10,
            false,
        )
        .await
        .unwrap();
    assert_eq!(back.rows.len(), 1);
    assert_eq!(back.rows[0][0].value.as_deref(), Some(row_id.as_str()));
    assert_eq!(back.rows[0][1].value.as_deref(), Some("原始名称"));
    let _ = inserted_id;

    // 3. L2 无 WHERE UPDATE + 整表快照恢复
    let SqlOutcome::Proposal { proposal: l2_prop } = safety
        .propose_sql(
            &rw_id,
            Source::Editor,
            &format!("UPDATE [{schema}].[items] SET [name] = N'批量改写', [payload] = NULL"),
            &[],
        )
        .await
        .unwrap()
    else {
        panic!("无 WHERE UPDATE 必须返回待确认提议");
    };
    assert_eq!(l2_prop.level, Level::L2);
    let l2_rep = safety
        .confirm(&l2_prop.id, &ack_for(&l2_prop))
        .await
        .unwrap();
    let snap_id = l2_rep
        .snapshots
        .first()
        .expect("L2 写前必须留下整表快照")
        .clone();
    let rest_prop = safety.propose_restore(&snap_id).await.unwrap();
    safety
        .confirm(&rest_prop.id, &ack_for(&rest_prop))
        .await
        .expect("整表快照恢复必须成功（含 IDENTITY_INSERT）");
    let after_snap = verifier
        .read_raw(
            &format!("SELECT [name], LOWER(CONVERT(VARCHAR(MAX), [payload], 2)) FROM [{schema}].[items] WHERE [id] = {row_id}"),
            &[],
            10,
            false,
        )
        .await
        .unwrap();
    assert_eq!(after_snap.rows[0][0].value.as_deref(), Some("原始名称"));
    assert_eq!(after_snap.rows[0][1].value.as_deref(), Some("abcd"));

    // 4. 可视化改表（DROP INDEX ... ON ... + ADD + ALTER COLUMN）经闸门真实落库
    let alt_prop = safety
        .propose_alter(
            &rw_id,
            &full_items,
            &[
                AlterOp::DropIndex {
                    name: format!("IX_{schema}_name"),
                },
                AlterOp::AddColumn {
                    column: AlterColumn {
                        name: "memo".to_string(),
                        declared_type: "NVARCHAR(200)".to_string(),
                        nullable: true,
                        default_value: None,
                    },
                },
                AlterOp::ModifyColumn {
                    name: "name".to_string(),
                    declared_type: Some("NVARCHAR(160)".to_string()),
                    nullable: Some(false),
                    default: None,
                },
            ],
        )
        .await
        .unwrap();
    safety
        .confirm(&alt_prop.id, &ack_for(&alt_prop))
        .await
        .unwrap();
    let altered = verifier.table_structure(&full_items).await.unwrap();
    assert!(altered.columns.iter().any(|c| c.name == "memo"));
    assert!(altered
        .columns
        .iter()
        .any(|c| c.name == "name" && c.declared_type.eq_ignore_ascii_case("nvarchar(160)")));

    // 5. 对象管理（CREATE VIEW -> CREATE OR ALTER VIEW -> DROP VIEW）
    let view_name = format!("{schema}.v_items");
    let create_view_prop = safety
        .propose_object_create(
            &rw_id,
            ManagedKind::View,
            &format!(
                "CREATE VIEW [{schema}].[v_items] AS SELECT [id], [name] FROM [{schema}].[items]"
            ),
        )
        .await
        .unwrap();
    safety
        .confirm(&create_view_prop.id, &ack_for(&create_view_prop))
        .await
        .unwrap();
    let view_obj = DbObject {
        kind: ObjectKind::View,
        name: view_name.clone(),
        table: None,
        signature: None,
    };
    let draft = safety.object_edit_draft(&rw_id, &view_obj).await.unwrap();
    assert!(draft.can_replace && draft.editable_sql.contains("CREATE OR ALTER"));
    let replace_prop = safety
        .propose_object_replace(
            &rw_id,
            &view_obj,
            &format!("CREATE OR ALTER VIEW [{schema}].[v_items] AS SELECT [id], [name], [memo] FROM [{schema}].[items]"),
            &draft.current_ddl,
        )
        .await
        .unwrap();
    safety
        .confirm(&replace_prop.id, &ack_for(&replace_prop))
        .await
        .unwrap();
    let drop_view_prop = safety
        .propose_object_drop(&rw_id, &view_obj, false)
        .await
        .unwrap();
    safety
        .confirm(&drop_view_prop.id, &ack_for(&drop_view_prop))
        .await
        .unwrap();

    // 6. 跨库复制（SQL Server -> SQLite）并独立验证
    let sqlite_path = tmp.path().join("copy_target.db");
    drop(rusqlite::Connection::open(&sqlite_path).unwrap());
    let sqlite_id = connections
        .save(
            ConnectionInput {
                id: None,
                name: "copy-sqlite".to_string(),
                color: None,
                favorite: false,
                read_only: false,
                target: ConnectionTarget::Sqlite {
                    path: sqlite_path.to_string_lossy().into_owned(),
                },
            },
            None,
        )
        .unwrap()
        .id;
    connections.connect(&sqlite_id).await.unwrap();
    let copy_prop = safety
        .propose_copy_create(CopyCreateRequest {
            source_connection_id: rw_id.clone(),
            source_table: full_items.clone(),
            target_connection_id: sqlite_id.clone(),
            target_schema: None,
            target_table: "copied_items".to_string(),
            columns: None,
        })
        .await
        .expect("MSSQL -> SQLite 跨库建表提议必须成功");
    safety
        .confirm(&copy_prop.id, &ack_for(&copy_prop))
        .await
        .unwrap();
    let copy_data_prop = safety
        .propose_copy_data(CopyDataRequest {
            source_connection_id: rw_id.clone(),
            source_table: full_items.clone(),
            target_connection_id: sqlite_id.clone(),
            target_table: "copied_items".to_string(),
            mapping: ["id", "name", "wage", "payload", "memo"]
                .into_iter()
                .map(|c| DataColumnSpec {
                    source_name: c.to_string(),
                    target_name: c.to_string(),
                })
                .collect(),
            mode: LoadMode::Append,
        })
        .await
        .expect("MSSQL -> SQLite 跨库复制数据提议必须成功");
    safety
        .confirm(&copy_data_prop.id, &ack_for(&copy_data_prop))
        .await
        .unwrap();
    let sqlite_conn = rusqlite::Connection::open(&sqlite_path).unwrap();
    let copied_name: String = sqlite_conn
        .query_row("SELECT name FROM copied_items LIMIT 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(copied_name, "原始名称");

    // 7. 只读连接硬拦截全部写入（放行只读浏览）
    let ro_session = connections.session(&ro_id).unwrap();
    let ro_rows = ro_session
        .read_raw(
            &format!("SELECT COUNT(*) FROM [{schema}].[items]"),
            &[],
            10,
            false,
        )
        .await
        .unwrap();
    assert_eq!(ro_rows.rows[0][0].value.as_deref(), Some("1"));
    let ro_err = safety
        .propose_sql(
            &ro_id,
            Source::Editor,
            &format!("UPDATE [{schema}].[items] SET [name] = N'nope' WHERE [id] = {row_id}"),
            &[],
        )
        .await
        .expect_err("只读 SQL Server 连接必须拒绝写提议");
    assert_eq!(ro_err.code, ErrorCode::Blocked, "{ro_err:?}");
    let ro_direct = ro_session
        .guarded_write(
            Arc::new(crate::drivers::TxPlan::new("ro", Dialect::Mssql)),
            Arc::new(|_| Ok(())),
        )
        .await
        .expect_err("驱动层直调 guarded_write 也必须硬拒");
    assert_eq!(ro_direct.code, ErrorCode::ReadOnly, "{ro_direct:?}");

    // 8. 核对本地审计库 harbor.db 确实留有历史记录，并验证损坏审计库 fail-closed
    let hist = safety.history(Some(&rw_id), 20).unwrap();
    assert!(
        hist.len() >= 5,
        "审计库应记录全部写入与撤销: {}",
        hist.len()
    );

    let broken_dir = tmp.path().join("broken_audit");
    std::fs::create_dir_all(&broken_dir).unwrap();
    std::fs::write(broken_dir.join("harbor.db"), b"not-a-valid-sqlite-database").unwrap();
    let (broken_conns, broken_safety) = make_services(&broken_dir);
    let b_id = save_mssql_conn(
        &broken_conns,
        "broken-mssql",
        f.target(SslMode::CustomCa),
        &f.password,
        false,
    );
    broken_conns.connect(&b_id).await.unwrap();
    let fail_closed = broken_safety
        .propose_sql(
            &b_id,
            Source::Editor,
            &format!("UPDATE [{schema}].[items] SET [name] = N'bad' WHERE [id] = {row_id}"),
            &[],
        )
        .await
        .expect_err("审计库损坏时必须 fail-closed 拦截写入");
    assert_eq!(fail_closed.code, ErrorCode::Config, "{fail_closed:?}");

    drop_schema_cascade(&verifier, &schema).await;
}
