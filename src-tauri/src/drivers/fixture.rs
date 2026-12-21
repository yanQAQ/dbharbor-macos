//! 依赖 Docker 夹具的集成测试共用的小工具：读连接信息，缺了就跳过。
//!
//! 夹具由 `scripts/db-fixtures.sh up` 启动。本机没跑夹具时 `cargo test` 照常能过——这些测试
//! 会打印跳过的原因然后返回；在 CI 上（`DBHARBOR_TEST_REQUIRED=1`）缺了夹具算失败，不能悄悄跳过。
//! MariaDB 是例外：它的镜像偶尔拉不下来，哪里都允许跳过。

#![cfg(test)]

use std::path::PathBuf;

use std::sync::Arc;

use crate::drivers::{
    endpoint::{Secrets, ServerTarget, SshAuth, SshHop, SslMode, SslSettings},
    BuiltStatement, DbDriver, DriverResult, StatementKind, TableChangeset,
};
use crate::error::{AppError, ErrorCode};

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(|value| value.trim().to_string())
}

fn required() -> bool {
    env("DBHARBOR_TEST_REQUIRED").is_some()
}

/// 跳过一个测试并说明原因。CI 上夹具是必须的，所以那里直接失败。
fn skip(what: &str, missing: &str) {
    let reason = format!("跳过{what}：没有设置 {missing}（先运行 scripts/db-fixtures.sh up）");
    if required() {
        panic!("{reason}；CI 上夹具是必须的");
    }
    eprintln!("{reason}");
}

/// 两台 SSH 服务器与凭据。
#[derive(Debug, Clone)]
pub(crate) struct SshFixture {
    /// 跳板机（对宿主机开放端口）。
    pub jump_host: String,
    pub jump_port: u16,
    pub jump_fingerprint: String,
    /// "内层" sshd：不对宿主机开放端口，只能经跳板机到达；数据库只以容器名对它可见。
    pub inner_host: String,
    pub inner_port: u16,
    pub inner_fingerprint: String,
    pub user: String,
    pub password: String,
    /// 有口令保护的测试私钥（OpenSSH 格式）。
    pub key: PathBuf,
    pub key_passphrase: String,
}

pub(crate) struct DbFixture {
    pub label: &'static str,
    pub host: String,
    pub port: u16,
    /// 数据库在 SSH 服务器看来的主机名（容器名），宿主机上解析不到。
    pub inner_host: String,
    pub user: String,
    pub password: String,
    pub database: String,
    /// 给夹具里服务器签证书的 CA。
    pub ca_file: PathBuf,
    /// 另一张 CA，用来验证"填错 CA 必须连不上"。
    pub wrong_ca_file: PathBuf,
    pub ssh: Option<SshFixture>,
}

impl DbFixture {
    pub(crate) fn postgres() -> Option<Self> {
        Self::load("PostgreSQL", "POSTGRES")
    }

    pub(crate) fn mysql() -> Option<Self> {
        Self::load("MySQL", "MYSQL")
    }

    pub(crate) fn redis() -> Option<(Self, u16)> {
        let base = Self::load("Redis", "REDIS")?;
        let tls_port = match env("DBHARBOR_TEST_REDIS_TLS_PORT").and_then(|v| v.parse().ok()) {
            Some(port) => port,
            None => {
                skip("Redis TLS", "DBHARBOR_TEST_REDIS_TLS_PORT");
                return None;
            }
        };
        Some((base, tls_port))
    }

    pub(crate) fn mongo() -> Option<Self> {
        Self::load("MongoDB", "MONGO")
    }

    pub(crate) fn mssql() -> Option<Self> {
        Self::load("SQL Server", "MSSQL")
    }

    /// MariaDB 的镜像是可选夹具：哪里都允许跳过。
    pub(crate) fn mariadb() -> Option<Self> {
        let missing = ["DBHARBOR_TEST_MARIADB_PORT", "DBHARBOR_TEST_DB_USER"]
            .into_iter()
            .map(str::to_string)
            .chain(Self::common_missing())
            .find(|name| env(name).is_none());
        match missing {
            Some(name) => {
                eprintln!(
                    "跳过 MariaDB：没有设置 {name}（scripts/db-fixtures.sh 拉不到镜像时会跳过它）"
                );
                None
            }
            None => Self::load("MariaDB", "MARIADB"),
        }
    }

    /// 所有夹具都要有的变量名。
    fn common_missing() -> impl Iterator<Item = String> {
        [
            "DBHARBOR_TEST_DB_USER",
            "DBHARBOR_TEST_DB_PASSWORD",
            "DBHARBOR_TEST_DB_NAME",
            "DBHARBOR_TEST_CA",
            "DBHARBOR_TEST_WRONG_CA",
        ]
        .into_iter()
        .map(str::to_string)
    }

    fn load(label: &'static str, prefix: &str) -> Option<Self> {
        let names = [
            format!("DBHARBOR_TEST_{prefix}_HOST"),
            format!("DBHARBOR_TEST_{prefix}_PORT"),
            format!("DBHARBOR_TEST_{prefix}_INNER_HOST"),
        ];
        let missing = names
            .iter()
            .cloned()
            .chain(Self::common_missing())
            .find(|name| env(name).is_none());
        if let Some(name) = missing {
            skip(label, &name);
            return None;
        }
        let ssh = [
            "DBHARBOR_TEST_SSH_JUMP_PORT",
            "DBHARBOR_TEST_SSH_INNER_HOST",
        ]
        .into_iter()
        .chain([
            "DBHARBOR_TEST_SSH_KEY",
            "DBHARBOR_TEST_SSH_INNER_FINGERPRINT",
        ])
        .find(|name| env(name).is_none());
        let ssh = match ssh {
            Some(name) => {
                skip(&format!("{label} 的 SSH 隧道"), name);
                None
            }
            None => Some(SshFixture {
                jump_host: env("DBHARBOR_TEST_SSH_JUMP_HOST").unwrap_or_default(),
                jump_port: env("DBHARBOR_TEST_SSH_JUMP_PORT").and_then(|v| v.parse().ok())?,
                jump_fingerprint: env("DBHARBOR_TEST_SSH_JUMP_FINGERPRINT")?,
                inner_host: env("DBHARBOR_TEST_SSH_INNER_HOST")?,
                inner_port: env("DBHARBOR_TEST_SSH_INNER_PORT").and_then(|v| v.parse().ok())?,
                inner_fingerprint: env("DBHARBOR_TEST_SSH_INNER_FINGERPRINT")?,
                user: env("DBHARBOR_TEST_SSH_USER")?,
                password: env("DBHARBOR_TEST_SSH_PASSWORD")?,
                key: PathBuf::from(env("DBHARBOR_TEST_SSH_KEY")?),
                key_passphrase: env("DBHARBOR_TEST_SSH_KEY_PASSPHRASE").unwrap_or_default(),
            }),
        };
        Some(Self {
            label,
            host: env(&names[0])?,
            port: env(&names[1]).and_then(|v| v.parse().ok())?,
            inner_host: env(&names[2])?,
            user: env("DBHARBOR_TEST_DB_USER")?,
            password: env("DBHARBOR_TEST_DB_PASSWORD")?,
            database: env("DBHARBOR_TEST_DB_NAME")?,
            ca_file: PathBuf::from(env("DBHARBOR_TEST_CA")?),
            wrong_ca_file: PathBuf::from(env("DBHARBOR_TEST_WRONG_CA")?),
            ssh,
        })
    }

    /// 直连（宿主机端口）。
    pub(crate) fn target(&self, ssl: SslMode) -> ServerTarget {
        let ca_file =
            (ssl == SslMode::CustomCa).then(|| self.ca_file.to_string_lossy().into_owned());
        ServerTarget {
            host: self.host.clone(),
            port: self.port,
            user: self.user.clone(),
            database: self.database.clone(),
            ssl: SslSettings { mode: ssl, ca_file },
            ssh: None,
        }
    }

    pub(crate) fn secrets(&self) -> Secrets {
        Secrets {
            password: Some(self.password.clone()),
            ..Secrets::default()
        }
    }

    /// 经 SSH 隧道连接。`with_jump` 为真时先过跳板机再到内层 sshd；否则只经过对宿主机开放的那台。
    /// 两种情况下数据库都只以容器名出现，隧道没真的通就连不上。
    pub(crate) fn tunnel_target(&self, auth: SshAuth, with_jump: bool) -> ServerTarget {
        let ssh = self.ssh.as_ref().expect("调用前先确认有 SSH 夹具");
        let mut hop = SshHop {
            host: ssh.inner_host.clone(),
            port: ssh.inner_port,
            user: ssh.user.clone(),
            auth,
            host_key: ssh.inner_fingerprint.clone(),
            jump: None,
        };
        if with_jump {
            hop.jump = Some(Box::new(SshHop {
                host: ssh.jump_host.clone(),
                port: ssh.jump_port,
                user: ssh.user.clone(),
                auth: SshAuth::Password,
                host_key: ssh.jump_fingerprint.clone(),
                jump: None,
            }));
        } else {
            hop.host = ssh.jump_host.clone();
            hop.port = ssh.jump_port;
            hop.host_key = ssh.jump_fingerprint.clone();
        }
        ServerTarget {
            host: self.inner_host.clone(),
            port: self.default_port(),
            user: self.user.clone(),
            database: self.database.clone(),
            // 走隧道时证书校验用的还是数据库的真实主机名（容器名），证书里有它
            ssl: SslSettings {
                mode: SslMode::CustomCa,
                ca_file: Some(self.ca_file.to_string_lossy().into_owned()),
            },
            ssh: Some(hop),
        }
    }

    /// 隧道用到的全部凭据都填上。
    pub(crate) fn tunnel_secrets(&self) -> Secrets {
        let ssh = self.ssh.as_ref().expect("调用前先确认有 SSH 夹具");
        Secrets {
            password: Some(self.password.clone()),
            ssh_password: Some(ssh.password.clone()),
            ssh_key_passphrase: Some(ssh.key_passphrase.clone()),
            jump_password: Some(ssh.password.clone()),
            jump_key_passphrase: Some(ssh.key_passphrase.clone()),
        }
    }

    /// 服务的默认端口（隧道另一端看到的端口）。
    pub(crate) fn default_port(&self) -> u16 {
        match self.label {
            "PostgreSQL" => 5432,
            "Redis" => 6379,
            "MongoDB" => 27017,
            "SQL Server" => 1433,
            _ => 3306,
        }
    }

    pub(crate) fn key_auth(&self) -> SshAuth {
        SshAuth::PrivateKey {
            file: self
                .ssh
                .as_ref()
                .expect("调用前先确认有 SSH 夹具")
                .key
                .to_string_lossy()
                .into_owned(),
        }
    }
}

/// `apply_for_tests` 的结果，与旧版 `apply` 的返回同构。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TestApply {
    pub statements: usize,
    pub rows_affected: u64,
}

/// 测试用：让驱动重新有 `driver.apply(&statements)`，实际走受保护的事务（`guarded_write`）。
///
/// SQL 编辑器一次最多取回这么多行（设置里"查询行数上限"的硬上限）。
pub(crate) const LARGE_ROWS: u64 = 100_000;

/// 造十万行用的十字连接：`0`–`9` 五个digit 相乘。三种数据库都认这个写法，不需要递归或系统函数。
const DIGITS: &str = "(SELECT 0 AS i UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 \
                  UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9)";

/// 往 `table`（两列：n、label）里插入十万行的 `INSERT … SELECT`。`concat` 是这个方言里拼接文本的写法
/// （占位符 `{}` 里是要拼的数字表达式）。
pub(crate) fn large_insert(table: &str, concat: &str) -> String {
    let number = "1 + a.i + b.i * 10 + c.i * 100 + d.i * 1000 + e.i * 10000";
    format!(
        "INSERT INTO {table} (n, label) \
         SELECT {number}, {} \
         FROM {DIGITS} a, {DIGITS} b, {DIGITS} c, {DIGITS} d, {DIGITS} e",
        concat.replace("{}", number)
    )
}

/// 经 `read_raw` 把十万行一次取回：核实行数、截断标志、首尾的值，并打印耗时与序列化后的体积
/// （结果是这样发给前端的）。三种数据库共用同一组断言。`table` 的两列是 n 与 label。
pub(crate) async fn assert_large_read(driver: &dyn DbDriver, label: &str, table: &str) {
    let sql = format!("SELECT n, label FROM {table} ORDER BY n");
    let started = std::time::Instant::now();
    let rows = driver.read_raw(&sql, &[], LARGE_ROWS, true).await.unwrap();
    let read_ms = started.elapsed().as_millis();
    assert_eq!(rows.columns.len(), 2, "{label}");
    assert_eq!(rows.rows.len() as u64, LARGE_ROWS, "{label}：取回的行数");
    assert!(!rows.truncated, "{label}：恰好到上限时不算截断");
    let cell = |row: usize, col: usize| rows.rows[row][col].value.as_deref();
    assert_eq!(cell(0, 0), Some("1"), "{label}");
    assert_eq!(cell(0, 1), Some("row 1"), "{label}");
    let last = rows.rows.len() - 1;
    assert_eq!(cell(last, 0), Some("100000"), "{label}");
    assert_eq!(cell(last, 1), Some("row 100000"), "{label}");
    assert_eq!(cell(45_678, 1), Some("row 45679"), "{label}");
    let started = std::time::Instant::now();
    let json = serde_json::to_string(&rows).unwrap();
    let serialize_ms = started.elapsed().as_millis();
    eprintln!(
        "{label}：read_raw 一次取回 {LARGE_ROWS} 行用时 {read_ms} ms；结果序列化成 JSON 是 {} 字节，用时 {serialize_ms} ms",
        json.len()
    );

    // 上限更低时只取回前一部分，并且标明截断
    let half = driver
        .read_raw(&sql, &[], LARGE_ROWS / 2, true)
        .await
        .unwrap();
    assert_eq!(half.rows.len() as u64, LARGE_ROWS / 2, "{label}");
    assert!(half.truncated, "{label}");

    // 读端仍有多批待发送，模拟磁盘写满/达到常规导出上限。此处曾经会无限等待。
    let image = driver.image_table(table).await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let (read, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(driver.stream_table(&image, tx), async move {
            assert!(!rx.recv().await.unwrap().is_empty());
            drop(rx);
        })
    })
    .await
    .expect("写端退出后仍有整表读取在等待");
    assert!(read.is_err(), "{label}");
    assert_eq!(
        driver
            .read_raw("SELECT 1 AS n", &[], 1, true)
            .await
            .unwrap()
            .rows
            .len(),
        1
    );
}

/// 语义与闸门之前的写入一致——一个事务里执行全部语句，UPDATE / DELETE 必须恰好命中一行，
/// 任何一步失败整体回滚；只是不读镜像。读镜像、留底的那一段由 `safety` 的集成测试覆盖。
pub(crate) trait ApplyForTests {
    async fn apply(&self, statements: &[BuiltStatement]) -> DriverResult<TestApply>;
}

impl<T: DbDriver + ?Sized> ApplyForTests for T {
    async fn apply(&self, statements: &[BuiltStatement]) -> DriverResult<TestApply> {
        use crate::drivers::guard::{Affect, InsertCapture, TxPlan, TxStep, WriteStep};
        if let Some(foreign) = statements
            .iter()
            .find(|statement| statement.dialect != self.dialect())
        {
            return Err(AppError::new(
                ErrorCode::Validation,
                format!(
                    "这条语句不是为这个方言生成的，拒绝执行：{}",
                    foreign.to_display_sql()
                ),
            ));
        }
        let mut plan = TxPlan::new("本次修改", self.dialect());
        plan.push(TxStep::Barrier);
        for statement in statements {
            let step = match statement.kind {
                StatementKind::Insert => WriteStep {
                    sql: statement.sql.clone(),
                    params: statement.params.clone(),
                    expect_affected: Affect::Any,
                    insert: InsertCapture::Given,
                },
                _ => WriteStep::exact(statement.sql.clone(), statement.params.clone()),
            };
            plan.push(TxStep::Write(step));
        }
        plan.push(TxStep::Barrier);
        let captured = self
            .guarded_write(Arc::new(plan), Arc::new(|_| Ok(())))
            .await?;
        Ok(TestApply {
            statements: statements.len(),
            rows_affected: captured.total_affected(),
        })
    }
}

/// 测试用：按网格编辑的受保护路径执行一批修改。
///
/// 与闸门为网格编辑生成的计划相同（先读每一行的镜像，再逐行写入，每条语句必须恰好命中一行），
/// 只是不落盘镜像。
pub(crate) async fn apply_grid(
    db: &dyn DbDriver,
    changes: &TableChangeset,
) -> DriverResult<TestApply> {
    let statements = db.build_changes(changes).await?;
    let table = db.image_table(&changes.table).await?;
    let arrangement = crate::safety::plan::grid(db.dialect(), &table, changes, &statements)?;
    let captured = db
        .guarded_write(Arc::new(arrangement.plan), Arc::new(|_| Ok(())))
        .await?;
    Ok(TestApply {
        statements: statements.len(),
        rows_affected: captured.total_affected(),
    })
}
