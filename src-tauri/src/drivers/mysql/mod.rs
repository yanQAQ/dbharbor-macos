//! MySQL / MariaDB 驱动（mysql_async）。
//!
//! 会话策略与 PostgreSQL 驱动相同：一个会话一条物理连接；读操作断了自动重连再试一次，
//! 写入**从不**自动重试——连接在提交途中断开时结果未知，重试可能把同一次修改做两遍。
//!
//! 取值一律让服务器转成文本（普通类型 `CAST(col AS CHAR)`，二进制 `HEX(col)`），与 mysql 客户端
//! 看到的一致；写回时值也以文本交给服务器、由服务器按列的类型解析，所以 DECIMAL 末尾的 0、
//! DATETIME(6) 的微秒、JSON 的写法都原样往返。

mod error;
#[cfg(test)]
mod fixture;
mod guard;
mod query;
mod schema;

use std::{
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use mysql::{prelude::Queryable, Conn, OptsBuilder, Params, SslOpts, Value};

use crate::{
    drivers::{
        endpoint::{
            Secrets, ServerTarget, SslMode, CLIENT_TIMEOUT_SLACK, CONNECT_TIMEOUT, IDLE_PROBE_AFTER,
        },
        grid,
        guard::{Batch, GuardHook, RawRows},
        net::Link,
        session::{self, OpError},
        BuiltStatement, Captured, DbDriver, DbObject, DbValue, Dialect, DriverResult, ImageTable,
        ResultSet, RowImage, SchemaEntry, SessionLimits, TableChangeset, TableColumn, TableQuery,
        TableStructure, TxPlan,
    },
    error::{AppError, ErrorCode},
};

/// 闲置后探活最多等多久。
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// 一次提交最多等多久。服务器端的超时按条计算，这里再给整个事务封顶。
const WRITE_BUDGET_CAP: Duration = Duration::from_secs(300);
/// 整表快照要读完一张表：大表读得慢是正常的，只防它永远不结束。
const SNAPSHOT_BUDGET: Duration = Duration::from_secs(24 * 60 * 60);
/// TCP 保活：对端悄悄消失时及早发现，而不是等到下次用时才报错。
const KEEPALIVE: Duration = Duration::from_secs(30);

/// 一次读操作允许的总时间：客户端这层的兜底，比服务器端的语句超时晚一点。
fn budget_for(statement_timeout: Duration) -> Duration {
    CLIENT_TIMEOUT_SLACK.saturating_add(statement_timeout)
}

/// MySQL 5.6 没有 max_execution_time。只在设置语句超时遇到未知变量时
/// 退回客户端超时；权限、参数和连接错误仍须上报。
async fn try_set_statement_timeout(conn: &mut Conn, sql: String) -> Result<bool, mysql::Error> {
    match conn.query_drop(sql).await {
        Err(mysql::Error::Server(err)) if err.code == 1193 => Ok(false),
        result => result.map(|_| true),
    }
}

/// 部分 MariaDB 兼容服务会保留 5.5.5 前缀。只用版本字符串判断，不依赖额外的服务器变量。
fn server_label(version: &str) -> (String, bool) {
    let version = version.trim();
    let lower = version.to_ascii_lowercase();
    if let Some(pos) = lower.find("-mariadb") {
        let number = version[..pos]
            .strip_prefix("5.5.5-")
            .unwrap_or(&version[..pos]);
        (format!("MariaDB {number}"), true)
    } else if lower.contains("mariadb") {
        (version.to_string(), true)
    } else {
        (format!("MySQL {version}").trim_end().to_owned(), false)
    }
}

/// 一次操作失败后要不要换个连接重来。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retry {
    /// 读操作没有副作用，可以重来一次。
    Reads,
    /// 写入重来可能做两遍，绝不重来。
    Writes,
    /// 绝不重来，也不算"写入结果未知"：整表读取被调用方叫停后就丢掉连接，不换一条再读。
    Once,
}

/// 一次操作：拿到当前连接，返回它的结果。借用连接，所以能和连接一起被丢弃。
type Operation<'a, T> = Pin<Box<dyn Future<Output = Result<T, OpError>> + Send + 'a>>;

#[derive(Default)]
struct State {
    conn: Option<Conn>,
    /// 上一次操作结束的时刻；闲置久了，下次使用前先探活。
    idle_since: Option<Instant>,
}

pub struct MysqlDriver {
    target: Arc<ServerTarget>,
    secrets: Arc<Secrets>,
    read_only: bool,
    /// 服务器端的单条语句超时；客户端的等待上限在它之上再加一点余量。
    statement_timeout: Duration,
    /// 等待行锁与元数据锁的上限。
    lock_timeout: Duration,
    /// 串行化对物理连接的使用：同一时刻只有一个操作在这条连接上跑。
    state: tokio::sync::Mutex<State>,
    /// 服务器报告的版本，例如 `MySQL 8.0.34`、`MariaDB 11.4.2`。
    engine: StdMutex<String>,
}

impl std::fmt::Debug for MysqlDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 只打印连接目标：凭据不进日志
        f.debug_struct("MysqlDriver")
            .field("target", &self.target)
            .field("read_only", &self.read_only)
            .field(
                "engine",
                &self
                    .engine
                    .lock()
                    .map(|label| label.clone())
                    .unwrap_or_default(),
            )
            .finish()
    }
}

/// 把一个值写成 MySQL 认得的文本（用于以文本承载的那几类值）。
fn text_form(value: &DbValue) -> Vec<u8> {
    value.to_cell().value.unwrap_or_default().into_bytes()
}

/// 把统一值类型交给 mysql_async 绑定。值一律走参数，不做任何文本拼接。
fn to_value(value: &DbValue) -> Value {
    match value {
        DbValue::Null => Value::NULL,
        // MySQL 没有独立的布尔类型，按 0 / 1 存
        DbValue::Bool(value) => Value::Int(i64::from(*value)),
        DbValue::Int(value) => Value::Int(*value),
        DbValue::UInt(value) => Value::UInt(*value),
        // 二进制原样送，不经文本
        DbValue::Bytes(bytes) => Value::Bytes(bytes.clone()),
        // 其余的以文本交给服务器，由它按列的类型解析（最短可往返的浮点文本、精确小数、日期时间……）
        DbValue::Float(_) | DbValue::Text(_) | DbValue::Typed(_, _) => {
            Value::Bytes(text_form(value))
        }
    }
}

fn params(values: &[DbValue]) -> Params {
    Params::Positional(values.iter().map(to_value).collect())
}

/// 结果行里某一列的文本。
pub(crate) fn text_column(row: &mysql::Row, index: usize) -> Result<Option<String>, AppError> {
    let Some(value) = row.as_ref(index) else {
        return Err(AppError::internal(format!("结果里没有第 {} 列", index + 1)));
    };
    text_of(value)
}

/// 驱动里每条取值语句都让服务器把值转成文本，所以行里只会出现字符串、NULL 和整数
/// （文本协议下来的行全是字符串；二进制协议下 `CAST(... AS CHAR)` 也是字符串）。
/// 别的类型出现了，说明某条取值语句漏了转换——报错指出来，而不是猜一个写法（比如二进制协议下
/// DATE 和零点的 DATETIME 长得一模一样，猜就会错）。
fn text_of(value: &Value) -> Result<Option<String>, AppError> {
    Ok(match value {
        Value::NULL => None,
        Value::Bytes(bytes) => Some(
            std::str::from_utf8(bytes)
                .map_err(|_| {
                    AppError::new(
                        ErrorCode::Database,
                        "MySQL 元数据或列文本含无效 UTF-8，无法无损读取",
                    )
                })?
                .to_owned(),
        ),
        Value::Int(value) => Some(value.to_string()),
        Value::UInt(value) => Some(value.to_string()),
        other => {
            return Err(AppError::internal(format!(
                "读到了没有转成文本的值（{}）；请把这当成驱动的缺陷报告",
                kind_name(other)
            )));
        }
    })
}

fn kind_name(value: &Value) -> &'static str {
    match value {
        Value::Float(_) => "FLOAT",
        Value::Double(_) => "DOUBLE",
        Value::Date(..) => "DATE / DATETIME",
        Value::Time(..) => "TIME",
        _ => "未知类型",
    }
}

fn read_only_error() -> AppError {
    AppError::new(ErrorCode::ReadOnly, "这是一个只读连接，不能修改数据")
}

/// 网格里能直接写回的列。空间数据读出来是 WKT 文本，但 MySQL 不接受把文本直接写进空间列
/// （要经过 `ST_GeomFromText`），所以这类列暂时只读。
fn writable(column: &TableColumn) -> DriverResult<()> {
    if schema::is_spatial(&column.declared_type) {
        return Err(AppError::new(
            ErrorCode::Validation,
            format!(
                "「{}」是空间数据列，暂时不能在网格里编辑；请用 SQL 语句修改（例如 ST_GeomFromText）",
                column.name
            ),
        ));
    }
    Ok(())
}

fn connect_timeout(target: &ServerTarget) -> AppError {
    AppError::new(
        ErrorCode::Timeout,
        format!(
            "连接 {}:{} 超过 {} 秒还没有完成（包括 TLS 握手与登录）",
            target.host,
            target.port,
            CONNECT_TIMEOUT.as_secs()
        ),
    )
}

fn poisoned() -> AppError {
    AppError::internal("数据库连接状态异常，请重新连接")
}

/// 建一条物理连接，连同连接超时。
async fn open(opts: OptsBuilder, target: &ServerTarget, link: &Link) -> Result<Conn, AppError> {
    let connected = tokio::time::timeout(CONNECT_TIMEOUT, Conn::new(opts)).await;
    match connected {
        Ok(Ok(conn)) => Ok(conn),
        Ok(Err(err)) => Err(explain_handshake_failure(
            error::classify_connect(err, target),
            target,
            link,
        )),
        Err(_) => Err(explain_handshake_failure(
            connect_timeout(target),
            target,
            link,
        )),
    }
}

/// 握手失败的说明。经隧道连不上时，多半是数据库地址在 SSH 服务器那边不对：
/// OpenSSH 会先确认通道、再去连目标，连不上时通道立刻关闭，客户端只看到连接被断开。
fn explain_handshake_failure(mut error: AppError, target: &ServerTarget, link: &Link) -> AppError {
    if link.tunneled() && matches!(error.code, ErrorCode::Connection | ErrorCode::Timeout) {
        error = AppError::new(
            ErrorCode::Ssh,
            format!(
                "SSH 隧道已经建立，但经隧道连不到数据库 {}:{}（{}）。请确认数据库地址和端口是从 SSH 服务器那边看到的",
                target.host, target.port, error.message
            ),
        );
    }
    error
}

impl MysqlDriver {
    /// 用默认的时间上限连接（测试用；应用里走 `connect_with_limits`）。
    #[cfg(test)]
    pub async fn connect(
        target: &ServerTarget,
        secrets: &Secrets,
        read_only: bool,
    ) -> DriverResult<Self> {
        Self::connect_with_limits(target, secrets, read_only, SessionLimits::default()).await
    }

    pub async fn connect_with_limits(
        target: &ServerTarget,
        secrets: &Secrets,
        read_only: bool,
        limits: SessionLimits,
    ) -> DriverResult<Self> {
        let driver = Self {
            target: Arc::new(target.clone()),
            secrets: Arc::new(secrets.clone()),
            read_only,
            statement_timeout: limits.statement_timeout,
            lock_timeout: limits.lock_timeout,
            state: tokio::sync::Mutex::new(State::default()),
            engine: StdMutex::new(String::new()),
        };
        // 当场连一次：连不上就在这里给出原因，不留一条"没连上"的会话
        let mut state = driver.state.lock().await;
        driver.establish(&mut state).await?;
        drop(state);
        Ok(driver)
    }

    /// 设置单条语句超时的会话语句。MySQL 与 MariaDB 的变量名和单位都不同：
    /// MySQL 按毫秒、只管 SELECT；MariaDB 按秒、执行中任何语句都会被打断。
    fn statement_timeout_sql(mariadb: bool, statement_timeout: Duration) -> String {
        if mariadb {
            format!(
                "SET SESSION max_statement_time = {}",
                statement_timeout.as_secs_f64()
            )
        } else {
            format!(
                "SET SESSION max_execution_time = {}",
                statement_timeout.as_millis()
            )
        }
    }

    /// 这条会话当前用的语句超时设置（整表读取前临时关掉、读完恢复）。
    fn statement_timeout_setting(&self) -> String {
        let mariadb = self.engine_label().starts_with("MariaDB");
        Self::statement_timeout_sql(mariadb, self.statement_timeout)
    }

    /// 这条链路的连接参数。`tls` 为假时不带 TLS 设置（"优先"模式退回明文时用）。
    fn opts(&self, link: &Link, tls: bool) -> OptsBuilder {
        let mut opts = OptsBuilder::default()
            .ip_or_hostname(link.dial_host().to_string())
            .tcp_port(link.dial_port())
            .user(Some(self.target.user.clone()))
            // 默认下 UPDATE 的"影响行数"只算值真的变了的行；打开后算匹配到的行，"恰好命中一行"的保护才准
            .client_found_rows(true)
            .tcp_keepalive(Some(KEEPALIVE))
            .tcp_nodelay(true);
        if !self.target.database.trim().is_empty() {
            opts = opts.db_name(Some(self.target.database.trim().to_string()));
        }
        if let Some(password) = &self.secrets.password {
            opts = opts.pass(Some(password.clone()));
        }
        if tls {
            let mut ssl = match self.target.ssl.mode {
                // 只加密、不校验证书
                SslMode::Preferred => SslOpts::default().with_danger_accept_invalid_certs(true),
                // 内置的公共根证书 + 主机名校验
                SslMode::Required => SslOpts::default(),
                SslMode::CustomCa => {
                    let ca = PathBuf::from(self.target.ssl.ca_file.as_deref().unwrap_or_default());
                    SslOpts::default()
                        .with_disable_built_in_roots(true)
                        .with_root_certs(vec![ca.into()])
                }
                SslMode::Disabled => unreachable!("调用前已经排除了「禁用」模式"),
            };
            // 走隧道时拨号地址是本机端口，证书校验与 SNI 要用数据库的真实主机名
            if link.tunneled() {
                ssl = ssl.with_danger_tls_hostname_override(Some(link.server_name().to_string()));
            }
            opts = opts.ssl_opts(Some(ssl));
        }
        opts
    }

    /// 拨号并登录。TLS 按四档模式协商。
    async fn dial(&self, link: &Link) -> Result<Conn, AppError> {
        if link.tls().is_plain() {
            return open(self.opts(link, false), &self.target, link).await;
        }
        let preferred = self.target.ssl.mode == SslMode::Preferred;
        match open(self.opts(link, true), &self.target, link).await {
            Ok(conn) => Ok(conn),
            // "优先"：服务器不支持 TLS 就退回明文。这时登录还没开始，退回是安全的
            Err(error) if preferred && error::tls_unsupported(&error) => {
                open(self.opts(link, false), &self.target, link).await
            }
            Err(error) => Err(error),
        }
    }

    /// 建一条新的物理连接（隧道、TLS、登录、会话设置）并放进 `state`。
    async fn establish(&self, state: &mut State) -> Result<(), AppError> {
        let link = Arc::new(Link::open(&self.target, &self.secrets).await?);
        let mut conn = self.dial(&link).await?;
        let init = |err: mysql::Error| error::classify(err, "初始化会话").error;

        // 连接字符集固定成 utf8mb4，表情、生僻字才不会在往返中走样
        conn.query_drop("SET NAMES utf8mb4").await.map_err(init)?;
        let version_row: mysql::Row = conn
            .query_first("SELECT VERSION()")
            .await
            .map_err(init)?
            .ok_or_else(|| AppError::internal("MySQL 服务器没有报告版本"))?;
        let version = text_column(&version_row, 0)?.unwrap_or_default();
        let (label, mariadb) = server_label(&version);
        // 服务器端的单条语句超时（客户端这层另有兜底）。MySQL 按毫秒、只管 SELECT，而且只对走常规
        // 执行路径的语句生效——`SELECT SLEEP()`、`BENCHMARK()` 这类不会被它打断；MariaDB 按秒，
        // 执行中任何语句都会被打断。
        let timeout_sql = Self::statement_timeout_sql(mariadb, self.statement_timeout);
        try_set_statement_timeout(&mut conn, timeout_sql)
            .await
            .map_err(init)?;
        // 锁超时：行锁看 innodb_lock_wait_timeout，元数据锁（改表时）看 lock_wait_timeout。
        // 两者都是整秒；超时后语句报错，闸门随之整体回滚，而不是让事务一直挂着等
        let limits = SessionLimits {
            lock_timeout: self.lock_timeout,
            ..SessionLimits::default()
        };
        let lock_secs = limits.lock_timeout_secs();
        conn.query_drop(format!(
            "SET SESSION innodb_lock_wait_timeout = {lock_secs}"
        ))
        .await
        .map_err(init)?;
        conn.query_drop(format!("SET SESSION lock_wait_timeout = {lock_secs}"))
            .await
            .map_err(init)?;
        if self.read_only {
            // 只读由服务器强制执行：即使有语句绕过了驱动层的检查，服务器也会拒绝
            conn.query_drop("SET SESSION TRANSACTION READ ONLY")
                .await
                .map_err(init)?;
            // 再加一道：不按索引定位、也不带 LIMIT 的 UPDATE / DELETE 一律拒绝
            conn.query_drop("SET SESSION sql_safe_updates = 1")
                .await
                .map_err(init)?;
        }
        *self.engine.lock().map_err(|_| poisoned())? = label;

        state.conn = Some(conn);
        state.idle_since = Some(Instant::now());
        Ok(())
    }

    /// 当前连接还能不能用。连接没了（第一次，或上次操作时断了）就是不能用；闲置太久先探活。
    async fn usable(state: &mut State) -> bool {
        let idle = state.idle_since.map(|since| since.elapsed());
        let Some(conn) = state.conn.as_mut() else {
            return false;
        };
        if conn.is_disconnected() {
            return false;
        }
        match idle {
            // 短暂的闲置不用管；闲置久了，连接可能已经被防火墙或服务器悄悄收走
            Some(elapsed) if elapsed >= IDLE_PROBE_AFTER => {
                tokio::time::timeout(PROBE_TIMEOUT, conn.ping())
                    .await
                    .is_ok_and(|result| result.is_ok())
            }
            _ => true,
        }
    }

    /// 在当前连接上执行一次操作：连接断了按 `retry` 决定要不要换一条重来。
    ///
    /// 从头到尾持着 `state` 的锁：同一时刻只有一个操作在这条连接上跑，后来的操作排在后面。
    async fn run<T: Send>(
        &self,
        retry: Retry,
        context: &'static str,
        budget: Duration,
        mut op: impl for<'a> FnMut(&'a mut Conn) -> Operation<'a, T> + Send,
    ) -> Result<T, AppError> {
        crate::jobs::phase(crate::jobs::Phase::Queued);
        let mut state = crate::jobs::interruptible(self.state.lock()).await?;
        crate::jobs::phase(crate::jobs::Phase::Connecting);
        let mut retried = false;
        loop {
            if !Self::usable(&mut state).await {
                state.conn = None;
                crate::jobs::interruptible(self.establish(&mut state)).await??;
            }
            let conn = state.conn.as_mut().expect("连接刚建好");
            // 先把结果取出来再分支：操作借着的连接要在这里归还，下面的分支才能动 `state`
            crate::jobs::phase(crate::jobs::Phase::Executing);
            let outcome =
                match crate::jobs::interruptible(tokio::time::timeout(budget, op(conn))).await {
                    Ok(v) => v,
                    Err(e) => {
                        state.conn = None;
                        return Err(e);
                    }
                };
            match outcome {
                Ok(Ok(value)) => {
                    state.idle_since = Some(Instant::now());
                    return Ok(value);
                }
                Ok(Err(op)) => {
                    if !op.connection_lost {
                        state.idle_since = Some(Instant::now());
                        return Err(op.error);
                    }
                    state.conn = None;
                    if retry == Retry::Reads && !retried {
                        // 读操作没有副作用：换一条新连接重来一次
                        retried = true;
                        continue;
                    }
                    return Err(match retry {
                        Retry::Writes => session::uncertain_write(op.error),
                        Retry::Reads | Retry::Once => op.error,
                    });
                }
                Err(_) => {
                    // 等不下去了：服务器可能还在执行，这条连接只能丢弃
                    state.conn = None;
                    let op = session::client_timeout(context);
                    return Err(match retry {
                        Retry::Writes => session::uncertain_write(op.error),
                        Retry::Reads | Retry::Once => op.error,
                    });
                }
            }
        }
    }

    fn read_budget(&self) -> Duration {
        budget_for(self.statement_timeout)
    }

    /// 一次只读的操作（内省、查询）。连接断了自动换一条重来一次。
    async fn read<T: Send>(
        &self,
        context: &'static str,
        op: impl for<'a> Fn(&'a mut Conn) -> Operation<'a, T> + Send,
    ) -> Result<T, AppError> {
        let budget = self.read_budget();
        self.run(Retry::Reads, context, budget, op).await
    }
}

#[async_trait]
impl DbDriver for MysqlDriver {
    fn engine_label(&self) -> String {
        self.engine
            .lock()
            .map(|label| label.clone())
            .unwrap_or_else(|_| "MySQL".to_string())
    }

    async fn list_objects(&self) -> DriverResult<Vec<DbObject>> {
        self.read("读取对象列表", |conn| {
            Box::pin(async move { schema::list_objects(conn).await })
        })
        .await
    }

    async fn completion_schema(&self) -> DriverResult<Vec<SchemaEntry>> {
        self.read("读取列信息", |conn| {
            Box::pin(async move { schema::completion_schema(conn).await })
        })
        .await
    }

    async fn default_schema(&self) -> DriverResult<Option<String>> {
        self.read("读取当前库", |conn| {
            Box::pin(async move { schema::default_schema(conn).await })
        })
        .await
    }

    async fn table_structure(&self, table: &str) -> DriverResult<TableStructure> {
        let table = table.to_string();
        let read_only = self.read_only;
        let mut info = self
            .read("读取表结构", move |conn| {
                // 操作可能重来一次，所以每次调用克隆一份输入；future 只借用连接，不借用闭包自己
                let table = table.clone();
                Box::pin(async move { schema::load_structure(conn, &table).await })
            })
            .await?;
        info.editable &= !read_only;
        Ok(info)
    }

    async fn diagram_tables(&self, names: &[String]) -> DriverResult<super::DiagramTables> {
        let names = names.to_vec();
        self.read("读取 ER 图结构", move |client| {
            let names = names.clone();
            Box::pin(async move { schema::diagram_tables(client, &names).await })
        })
        .await
    }

    async fn object_ddl(&self, object: &DbObject) -> DriverResult<String> {
        let object = object.clone();
        self.read("读取对象定义", move |conn| {
            let object = object.clone();
            Box::pin(async move { schema::object_ddl(conn, &object).await })
        })
        .await
    }

    async fn query(&self, request: &TableQuery) -> DriverResult<ResultSet> {
        let request = request.clone();
        self.read("读取数据", move |conn| {
            let request = request.clone();
            Box::pin(async move { query::execute(conn, &request).await })
        })
        .await
    }

    async fn build_changes(&self, changes: &TableChangeset) -> DriverResult<Vec<BuiltStatement>> {
        if self.read_only {
            return Err(read_only_error());
        }
        let changes = changes.clone();
        // 只读内省，不写库：可以按读操作的重试策略
        self.read("准备修改", move |conn| {
            let changes = changes.clone();
            Box::pin(async move {
                let (info, columns) = schema::table_columns(conn, &changes.table).await?;
                // 值合不合法完全交给服务器按列的类型判断；驱动只拦下没法按文本写回的列
                grid::build_statements(
                    Dialect::Mysql,
                    &info,
                    &columns.qualified,
                    &columns.locator,
                    &changes,
                    |_, column| writable(column),
                )
                .map_err(OpError::from)
            })
        })
        .await
    }

    fn dialect(&self) -> Dialect {
        Dialect::Mysql
    }

    async fn database_name(&self) -> DriverResult<String> {
        self.read("读取数据库名", |conn| {
            Box::pin(async move {
                let row: Option<mysql::Row> = conn
                    .query_first("SELECT DATABASE()")
                    .await
                    .map_err(|err| error::classify(err, "读取数据库名"))?;
                match row {
                    Some(row) => text_column(&row, 0).map(|name| name.unwrap_or_default()),
                    None => Ok(String::new()),
                }
                .map_err(OpError::from)
            })
        })
        .await
    }

    async fn image_table(&self, table: &str) -> DriverResult<ImageTable> {
        let table = table.to_string();
        self.read("读取表结构", move |conn| {
            let table = table.clone();
            Box::pin(async move { guard::image_table(conn, &table).await })
        })
        .await
    }

    async fn guarded_write(&self, plan: Arc<TxPlan>, hook: GuardHook) -> DriverResult<Captured> {
        if self.read_only {
            return Err(read_only_error());
        }
        if plan.dialect != Dialect::Mysql {
            // 计划由闸门按这条连接的方言生成；拿到别的方言的计划说明调用方绕过了流程
            return Err(AppError::new(
                ErrorCode::Validation,
                "这个事务计划不是为 MySQL 生成的，拒绝执行",
            ));
        }
        let budget = self
            .read_budget()
            .saturating_mul(plan.statements() as u32)
            .min(WRITE_BUDGET_CAP);
        self.run(Retry::Writes, "写入修改", budget, |conn| {
            let plan = Arc::clone(&plan);
            let hook = Arc::clone(&hook);
            Box::pin(async move { guard::run(conn, &plan, &hook).await })
        })
        .await
    }

    async fn read_raw(
        &self,
        sql: &str,
        params: &[DbValue],
        limit: u64,
        wrap: bool,
    ) -> DriverResult<RawRows> {
        let sql = sql.to_string();
        let params = params.to_vec();
        self.read("执行查询", move |conn| {
            let sql = sql.clone();
            let params = params.clone();
            Box::pin(async move { guard::read_raw(conn, &sql, &params, limit, wrap).await })
        })
        .await
    }

    async fn snapshot_rows(
        &self,
        table: &ImageTable,
        sink: &mut (dyn FnMut(Vec<RowImage>) -> DriverResult<()> + Send),
    ) -> DriverResult<u64> {
        let table = table.clone();
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<Batch>(1);
        let timeout_setting = self.statement_timeout_setting();
        let reading = self.run(
            Retry::Once,
            "读取整表数据",
            SNAPSHOT_BUDGET,
            move |conn| {
                let table = table.clone();
                let mut sender = sender.clone();
                let timeout_setting = timeout_setting.clone();
                Box::pin(
                    async move { guard::stream(conn, &table, &timeout_setting, &mut sender).await },
                )
            },
        );
        let sinking = async move {
            while let Some(batch) = receiver.recv().await {
                sink(batch?)?;
            }
            Ok::<(), AppError>(())
        };
        let (read, sunk) = tokio::join!(reading, sinking);
        // 调用方不收了（`sink` 报错后通道被丢弃）时，读的那一侧发现通道关闭就丢掉连接并停下
        sunk?;
        read
    }

    async fn stream_csv(
        &self,
        sql: String,
        sink: crate::drivers::csv::CsvSink,
    ) -> DriverResult<()> {
        if !self.read_only {
            return Err(read_only_error());
        }
        let mut once = Some((sql, sink));
        self.run(Retry::Once, "流式导出", SNAPSHOT_BUDGET, move |client| {
            let (sql, sink) = once.take().expect("专用导出不会重试");
            Box::pin(async move { guard::stream_csv(client, &sql, sink).await })
        })
        .await
    }

    async fn stream_table(
        &self,
        table: &ImageTable,
        tx: tokio::sync::mpsc::Sender<Vec<RowImage>>,
    ) -> DriverResult<u64> {
        let table = table.clone();
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<Batch>(1);
        let timeout_setting = self.statement_timeout_setting();
        let reading = self.run(
            Retry::Once,
            "读取整表数据",
            SNAPSHOT_BUDGET,
            move |conn| {
                let table = table.clone();
                let mut sender = sender.clone();
                let timeout_setting = timeout_setting.clone();
                Box::pin(
                    async move { guard::stream(conn, &table, &timeout_setting, &mut sender).await },
                )
            },
        );
        let forwarding = async move {
            while let Some(batch) = receiver.recv().await {
                if tx.send(batch?).await.is_err() {
                    return Err(AppError::internal("导出写入线程已中止"));
                }
            }
            Ok::<(), AppError>(())
        };
        let (read, fwd) = tokio::join!(reading, forwarding);
        fwd?;
        read
    }
}

/// 测试造数据、查服务器状态用的直达入口。产品代码只走网格那一条路。
#[cfg(test)]
impl MysqlDriver {
    pub(crate) async fn raw_sql(&self, sql: &str) -> DriverResult<()> {
        let sql = sql.to_string();
        self.read("执行测试语句", move |conn| {
            let sql = sql.clone();
            Box::pin(async move {
                conn.query_drop(sql)
                    .await
                    .map_err(|err| error::classify(err, "执行测试语句"))
            })
        })
        .await
    }

    /// 执行一条只返回一行一列的查询，结果按服务器的文本输出返回；值为 NULL 时是 `None`。
    pub(crate) async fn scalar(&self, sql: &str) -> DriverResult<Option<String>> {
        self.value_at(sql, 0).await
    }

    /// 同上，取第 `index` 列（`SHOW` 这类语句的第一列是名字）。
    pub(crate) async fn value_at(&self, sql: &str, index: usize) -> DriverResult<Option<String>> {
        let sql = sql.to_string();
        self.read("查询测试状态", move |conn| {
            let sql = sql.clone();
            Box::pin(async move {
                let row: Option<mysql::Row> = conn
                    .query_first(sql)
                    .await
                    .map_err(|err| error::classify(err, "查询测试状态"))?;
                match row {
                    Some(row) => text_column(&row, index).map_err(OpError::from),
                    None => Ok(None),
                }
            })
        })
        .await
    }

    /// 用指定的语句超时建连接（测试超时行为时调短它）。
    pub(crate) async fn connect_for_test(
        target: &ServerTarget,
        secrets: &Secrets,
        read_only: bool,
        statement_timeout: Duration,
    ) -> DriverResult<Self> {
        Self::connect_with_limits(
            target,
            secrets,
            read_only,
            SessionLimits {
                statement_timeout,
                ..SessionLimits::default()
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_bind_as_mysql_expects() {
        assert!(matches!(to_value(&DbValue::Null), Value::NULL));
        assert_eq!(to_value(&DbValue::Bool(true)), Value::Int(1));
        assert_eq!(to_value(&DbValue::Int(-5)), Value::Int(-5));
        assert_eq!(to_value(&DbValue::UInt(u64::MAX)), Value::UInt(u64::MAX));
        assert_eq!(
            to_value(&DbValue::Float(0.1)),
            Value::Bytes(b"0.1".to_vec())
        );
        // 二进制原样送，不转成十六进制文本
        assert_eq!(
            to_value(&DbValue::Bytes(vec![0x00, 0xff])),
            Value::Bytes(vec![0x00, 0xff])
        );
        assert_eq!(
            to_value(&DbValue::Typed(
                crate::drivers::CellKind::Numeric,
                "1.2300".to_string()
            )),
            Value::Bytes(b"1.2300".to_vec())
        );
    }

    #[test]
    fn server_labels_respect_mariadb_prefix_and_case() {
        assert_eq!(
            server_label("5.5.5-10.6.1-mariadb-log"),
            ("MariaDB 10.6.1".into(), true)
        );
        assert_eq!(
            server_label("11.4.2-MariaDB-ubu2404"),
            ("MariaDB 11.4.2".into(), true)
        );
        assert_eq!(server_label("5.5.5-log"), ("MySQL 5.5.5-log".into(), false));
        assert!(text_of(&Value::Bytes(vec![0xff])).is_err());
    }

    #[test]
    fn text_columns_handle_what_cast_queries_return() {
        assert_eq!(text_of(&Value::NULL).unwrap(), None);
        assert_eq!(
            text_of(&Value::Bytes("文本".as_bytes().to_vec()))
                .unwrap()
                .as_deref(),
            Some("文本")
        );
        assert_eq!(text_of(&Value::Int(-7)).unwrap().as_deref(), Some("-7"));
        assert_eq!(
            text_of(&Value::UInt(u64::MAX)).unwrap().as_deref(),
            Some("18446744073709551615")
        );
        // 没转成文本的类型不猜写法：报内部错误，测试里能当场发现
        let leaked = text_of(&Value::Date(2024, 1, 2, 0, 0, 0, 0)).unwrap_err();
        assert_eq!(leaked.code, ErrorCode::Internal);
        assert!(leaked.message.contains("DATE"), "{}", leaked.message);
    }

    #[test]
    fn write_budget_grows_with_the_changeset_but_never_past_the_cap() {
        let read = budget_for(SessionLimits::default().statement_timeout);
        let budget = |count: usize| {
            read.saturating_mul(count.max(1) as u32)
                .min(WRITE_BUDGET_CAP)
        };
        assert_eq!(budget(1), read);
        assert_eq!(budget(4), read * 4);
        assert_eq!(budget(1000), WRITE_BUDGET_CAP);
    }
}
