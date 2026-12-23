//! PostgreSQL 驱动（tokio-postgres）。
//!
//! 一个会话一条物理连接，由 [`LiveConn`] 持有。连接断了之后，读操作会自动重连再试一次；
//! 写入**从不**自动重试——连接在提交途中断开时结果未知，重试可能把同一次修改做两遍。
//!
//! 取值一律让服务器把每一列转成文本（`"col"::text`），与 `psql` 看到的一致；写回时值也以
//! 文本交给服务器、由服务器按列的类型解析。所有类型（数组、区间、枚举、自定义类型）因此
//! 都能原样往返，不需要在客户端逐个类型做二进制编解码。

mod error;
#[cfg(test)]
mod fixture;
mod guard;
mod query;
mod schema;

use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex,
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use tokio::net::TcpStream;
use tokio_postgres::{
    config::SslMode,
    tls::MakeTlsConnect,
    types::{Format, IsNull, ToSql, Type},
    Client, NoTls,
};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::{
    drivers::{
        endpoint::{
            Secrets, ServerTarget, CLIENT_TIMEOUT_SLACK, CONNECT_TIMEOUT, IDLE_PROBE_AFTER,
        },
        grid,
        guard::{Batch, GuardHook, RawRows},
        net::{tls::TlsClient, Link},
        session, BuiltStatement, Captured, DbDriver, DbObject, DbValue, Dialect, DriverResult,
        ImageTable, ResultSet, RowImage, SchemaEntry, SessionLimits, TableChangeset, TableQuery,
        TableStructure, TxPlan,
    },
    error::{AppError, ErrorCode},
};

use error::OpError;

/// 安全闸门按别名查找重载时只读取一个 pg_proc 记录。通过 JSON 访问可选字段，
/// 让旧目录也能匹配普通函数，同时排除聚合、窗口函数和不匹配的过程。
pub(crate) const RESOLVE_ROUTINE_SQL: &str =
    "SELECT n.nspname || '.' || p.proname, pg_get_function_identity_arguments(p.oid) \
    FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
    WHERE p.oid = to_regprocedure($1)::oid \
    AND COALESCE(to_jsonb(p)->>'prokind', CASE WHEN to_jsonb(p)->>'proisagg' = 'false' \
        AND to_jsonb(p)->>'proiswindow' = 'false' THEN 'f' END) = $2";

/// 闲置后探活最多等多久。
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// 一次读操作允许的总时间：服务器先取消语句，客户端这层晚一点兜底（见 `read_budget`）。
fn budget_for(statement_timeout: Duration) -> Duration {
    CLIENT_TIMEOUT_SLACK.saturating_add(statement_timeout)
}
/// 一次提交最多等多久。服务器端的超时按条计算，这里再给整个事务封顶，免得一次超大的提交把界面卡住太久。
const WRITE_BUDGET_CAP: Duration = Duration::from_secs(300);
/// 整表快照要读完一张表：大表读得慢是正常的，只防它永远不结束。
const SNAPSHOT_BUDGET: Duration = Duration::from_secs(24 * 60 * 60);

/// 建好连接之后执行的会话设置。每次（重）连都设置一遍：日期与二进制的文本写法必须固定，
/// 取到的文本才能原样写回去。
fn session_settings(read_only: bool, limits: &SessionLimits) -> String {
    format!(
        "SET datestyle = 'ISO, MDY'; \
         SET intervalstyle = 'postgres'; \
         SET bytea_output = 'hex'; \
         SET extra_float_digits = 1; \
         SET client_encoding = 'UTF8'; \
         SET statement_timeout = {}; \
         SET lock_timeout = {};{}",
        limits.statement_timeout.as_millis(),
        limits.lock_timeout.as_millis(),
        // 只读由服务器强制执行：即使有语句绕过了驱动层的检查，服务器也会拒绝
        if read_only {
            " SET default_transaction_read_only = on;"
        } else {
            ""
        }
    )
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

/// 在后台驱动一条物理连接的任务（收发协议消息）。
type ConnectionFuture = Pin<Box<dyn Future<Output = Result<(), tokio_postgres::Error>> + Send>>;
/// 一次操作：拿到当前连接，返回它的结果。借用连接，所以能和连接一起被丢弃。
type Operation<'a, T> = Pin<Box<dyn Future<Output = Result<T, OpError>> + Send + 'a>>;

/// 一条活着的物理连接。
struct LiveConn {
    client: Client,
    catalog: schema::Catalog,
    /// 服务器那边结束了这条连接（被终止、超时断开、网络断了）时置位。
    broken: Arc<AtomicBool>,
    /// 链路（含隧道，如果有）。只是为了把它留住：只要这个字段还在，本机的监听端口就一直在。
    _link: Arc<Link>,
    /// 收发协议消息的任务；连接对象被丢弃时任务随之终止。
    task: tokio::task::JoinHandle<()>,
}

impl LiveConn {
    fn is_broken(&self) -> bool {
        self.broken.load(Ordering::Acquire)
    }
}

impl Drop for LiveConn {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Default)]
struct State {
    conn: Option<LiveConn>,
    /// 上一次操作结束的时刻；闲置久了，下次使用前先探活。
    idle_since: Option<Instant>,
}

pub struct PostgresDriver {
    target: Arc<ServerTarget>,
    secrets: Arc<Secrets>,
    read_only: bool,
    /// 服务器端的单条语句超时；客户端的等待上限在它之上再加一点余量。
    statement_timeout: Duration,
    /// 等待行锁与表锁的上限。
    lock_timeout: Duration,
    /// 串行化对物理连接的使用：同一时刻只有一个操作在这条连接上跑。
    state: tokio::sync::Mutex<State>,
    /// 服务器报告的版本，例如 `PostgreSQL 16.4`。
    engine: StdMutex<String>,
}

impl std::fmt::Debug for PostgresDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 只打印连接目标：凭据不进日志
        f.debug_struct("PostgresDriver")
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

/// 以文本形式交给服务器的参数：服务器按它所在位置的类型（列类型）来解析。
///
/// 有了它，客户端不必知道每一列的二进制格式——`numeric(10,4)` 的 `1.2300`、`timestamp` 的微秒、
/// 数组、区间都按服务器自己的文本语法原样送回去。
#[derive(Debug)]
struct TextParam(String);

impl ToSql for TextParam {
    fn to_sql(
        &self,
        _ty: &Type,
        out: &mut tokio_postgres::types::private::BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        out.extend_from_slice(self.0.as_bytes());
        Ok(IsNull::No)
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }

    fn encode_format(&self, _ty: &Type) -> Format {
        Format::Text
    }

    tokio_postgres::types::to_sql_checked!();
}

/// 一组以文本承载的参数，可以直接交给 tokio-postgres。
#[derive(Default)]
struct TextParams(Vec<Option<TextParam>>);

impl TextParams {
    fn build(values: &[DbValue]) -> Result<Self, AppError> {
        values
            .iter()
            .map(|value| param_text(value).map(|text| text.map(TextParam)))
            .collect::<Result<Vec<_>, _>>()
            .map(Self)
    }

    /// 交给 tokio-postgres 的参数切片。
    fn as_args(&self) -> Vec<&(dyn ToSql + Sync)> {
        self.0
            .iter()
            .map(|param| param as &(dyn ToSql + Sync))
            .collect()
    }
}

/// 把一个值写成 PostgreSQL 认得的文本。
pub(crate) fn param_text(value: &DbValue) -> Result<Option<String>, AppError> {
    Ok(Some(match value {
        DbValue::Null => return Ok(None),
        DbValue::Bool(value) => if *value { "true" } else { "false" }.to_string(),
        DbValue::Int(value) => value.to_string(),
        DbValue::UInt(value) => value.to_string(),
        DbValue::Float(value) => DbValue::Float(*value).to_cell().value.unwrap_or_default(),
        DbValue::Text(text) => {
            if text.contains('\0') {
                return Err(AppError::new(
                    ErrorCode::Validation,
                    "值里不能包含空字符（PostgreSQL 的文本不接受它）",
                ));
            }
            text.clone()
        }
        // bytea 的十六进制输入写法
        DbValue::Bytes(_) => format!("\\x{}", value.to_cell().value.unwrap_or_default()),
        DbValue::Typed(_, text) => text.clone(),
    }))
}

fn read_only_error() -> AppError {
    AppError::new(ErrorCode::ReadOnly, "这是一个只读连接，不能修改数据")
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

impl PostgresDriver {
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

    /// 握手失败的说明。经隧道连不上时，多半是数据库地址在 SSH 服务器那边不对：
    /// OpenSSH 会先确认通道、再去连目标，连不上时通道立刻关闭，客户端只看到连接被断开。
    fn explain_handshake_failure(&self, mut error: AppError, link: &Link) -> AppError {
        if link.tunneled() && matches!(error.code, ErrorCode::Connection | ErrorCode::Timeout) {
            error = AppError::new(
                ErrorCode::Ssh,
                format!(
                    "SSH 隧道已经建立，但经隧道连不到数据库 {}:{}（{}）。请确认数据库地址和端口是从 SSH 服务器那边看到的",
                    self.target.host, self.target.port, error.message
                ),
            );
        }
        error
    }

    /// 建一条新的物理连接（隧道、TLS、登录、会话设置）并放进 `state`。
    async fn establish(&self, state: &mut State) -> Result<(), AppError> {
        let link = Arc::new(Link::open(&self.target, &self.secrets).await?);
        let stream = link.connect().await?;

        let mut config = tokio_postgres::Config::new();
        config.user(&self.target.user).application_name("DBHarbor");
        if !self.target.database.trim().is_empty() {
            config.dbname(self.target.database.trim());
        }
        if let Some(password) = &self.secrets.password {
            config.password(password);
        }

        let handshake = tokio::time::timeout(CONNECT_TIMEOUT, handshake(config, &link, stream));
        let connected = match handshake.await {
            Ok(connected) => connected,
            Err(_) => {
                return Err(self.explain_handshake_failure(connect_timeout(&self.target), &link))
            }
        };
        let (client, mut connection) = match connected {
            Ok(connected) => connected,
            Err(op) => return Err(self.explain_handshake_failure(op.error, &link)),
        };

        // 驱动连接的任务必须先跑起来：协议消息全靠它收发，客户端句柄只是往里投递请求。
        // 在它跑起来之前发任何请求，都会等到天荒地老。
        let broken = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&broken);
        let task = tokio::spawn(async move {
            if connection.as_mut().await.is_err() {
                // 服务器关闭了连接，或者网络断了。下一次操作会在探活时发现并重连，这里没有别的可做
            }
            flag.store(true, Ordering::Release);
        });
        let mut conn = LiveConn {
            client,
            catalog: schema::Catalog::default(),
            broken,
            _link: link,
            task,
        };

        // 会话设置与版本读取：失败时 `conn` 被丢弃，任务随之终止
        let init = async {
            let limits = SessionLimits {
                statement_timeout: self.statement_timeout,
                lock_timeout: self.lock_timeout,
            };
            conn.client
                .batch_execute(&session_settings(self.read_only, &limits))
                .await?;
            schema::server_info(&conn.client).await
        };
        let (version, catalog) = tokio::time::timeout(CONNECT_TIMEOUT, init)
            .await
            .map_err(|_| connect_timeout(&self.target))?
            .map_err(|err| error::classify(err, "初始化会话").error)?;
        conn.catalog = catalog;

        // `PostgreSQL 16.4 (Debian 16.4-1.pgdg120+1) on x86_64-…` → `PostgreSQL 16.4`
        let label = version
            .split_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" ");
        *self.engine.lock().map_err(|_| poisoned())? = label;

        state.conn = Some(conn);
        state.idle_since = Some(Instant::now());
        Ok(())
    }

    /// 当前连接还能不能用。连接没了（第一次，或上次操作时断了）就是不能用；闲置太久先探活。
    async fn usable(state: &State) -> bool {
        let Some(conn) = &state.conn else {
            return false;
        };
        if conn.is_broken() {
            return false;
        }
        match state.idle_since.map(|since| since.elapsed()) {
            // 短暂的闲置不用管；闲置久了，连接可能已经被防火墙或服务器悄悄收走
            Some(elapsed) if elapsed >= IDLE_PROBE_AFTER => probe(&conn.client).await,
            _ => true,
        }
    }

    /// 在当前连接上执行一次操作：连接断了按 `retry` 决定要不要换一条重来。
    ///
    /// 从头到尾持着 `state` 的锁：同一时刻只有一个操作在这条连接上跑，后来的操作排在后面。
    async fn run<T: Send>(
        &self,
        retry: Retry,
        context: &str,
        budget: Duration,
        mut op: impl for<'a> FnMut(&'a mut Client, schema::Catalog) -> Operation<'a, T> + Send,
    ) -> Result<T, AppError> {
        crate::jobs::phase(crate::jobs::Phase::Queued);
        let mut state = crate::jobs::interruptible(self.state.lock()).await?;
        crate::jobs::phase(crate::jobs::Phase::Connecting);
        let mut retried = false;
        loop {
            if !Self::usable(&state).await {
                // 丢掉旧连接：它的任务被终止，隧道（如果有）随之关闭
                state.conn = None;
                crate::jobs::interruptible(self.establish(&mut state)).await??;
            }
            let conn = state.conn.as_mut().expect("连接刚建好");
            // 先把结果取出来再分支：操作借着的连接要在这里归还，下面的分支才能动 `state`
            crate::jobs::phase(crate::jobs::Phase::Executing);
            let outcome = match crate::jobs::interruptible(tokio::time::timeout(
                budget,
                op(&mut conn.client, conn.catalog),
            ))
            .await
            {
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
                        // 服务器拒绝了这条语句（语法、权限、约束……），连接本身还好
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

    /// 一次只读的操作（内省、查询）。连接断了自动换一条重来一次。
    fn read_budget(&self) -> Duration {
        budget_for(self.statement_timeout)
    }

    async fn read<T: Send>(
        &self,
        context: &str,
        op: impl for<'a> Fn(&'a mut Client, schema::Catalog) -> Operation<'a, T> + Send,
    ) -> Result<T, AppError> {
        let budget = self.read_budget();
        self.run(Retry::Reads, context, budget, op).await
    }
}

/// 握手（含 TLS）：返回客户端句柄，和必须在后台持续轮询的连接。
async fn handshake(
    mut config: tokio_postgres::Config,
    link: &Link,
    stream: TcpStream,
) -> Result<(Client, ConnectionFuture), OpError> {
    match link.tls() {
        TlsClient::Plain => {
            config.ssl_mode(SslMode::Disable);
            let (client, connection) = config
                .connect_raw(stream, NoTls)
                .await
                .map_err(error::classify_connect)?;
            Ok((client, Box::pin(connection)))
        }
        TlsClient::Secure {
            config: tls,
            required,
        } => {
            // "优先"：服务器不支持 TLS 就退回明文；"必填"与"自定义 CA"：服务器不支持就直接失败
            config.ssl_mode(if *required {
                SslMode::Require
            } else {
                SslMode::Prefer
            });
            let mut maker = MakeRustlsConnect::new(tls.as_ref().clone());
            // 证书校验与 SNI 用数据库的真实主机名，走隧道时也不用 127.0.0.1
            // 这个实现的错误类型是不可构造的，构造连接器这一步不可能失败。
            // 写全类型参数，因为这里就连接器的类型下结论，不等后面的使用点去推断
            let connector =
                MakeTlsConnect::<TcpStream>::make_tls_connect(&mut maker, link.server_name());
            let tls = match connector {
                Ok(tls) => tls,
                Err(err) => match err {},
            };
            let (client, connection) = config
                .connect_raw(stream, tls)
                .await
                .map_err(error::classify_connect)?;
            Ok((client, Box::pin(connection)))
        }
    }
}

/// 探活：发一个最小消息，等服务器确认连接还在。
async fn probe(client: &Client) -> bool {
    tokio::time::timeout(PROBE_TIMEOUT, client.check_connection())
        .await
        .is_ok_and(|result| result.is_ok())
}

#[async_trait]
impl DbDriver for PostgresDriver {
    fn engine_label(&self) -> String {
        self.engine
            .lock()
            .map(|label| label.clone())
            .unwrap_or_else(|_| "PostgreSQL".to_string())
    }

    async fn list_objects(&self) -> DriverResult<Vec<DbObject>> {
        self.read("读取对象列表", |client, catalog| {
            Box::pin(async move { schema::list_objects(client, catalog).await })
        })
        .await
    }

    async fn completion_schema(&self) -> DriverResult<Vec<SchemaEntry>> {
        self.read("读取列信息", |client, _| {
            Box::pin(async move { schema::completion_schema(client).await })
        })
        .await
    }

    async fn default_schema(&self) -> DriverResult<Option<String>> {
        self.read("读取当前模式", |client, _| {
            Box::pin(async move { schema::default_schema(client).await })
        })
        .await
    }

    async fn table_structure(&self, table: &str) -> DriverResult<TableStructure> {
        let table = table.to_string();
        let read_only = self.read_only;
        let mut info = self
            .read("读取表结构", move |client, catalog| {
                // 操作可能重来一次，所以每次调用克隆一份输入；future 只借用连接，不借用闭包自己
                let table = table.clone();
                Box::pin(async move { schema::load_structure(client, catalog, &table).await })
            })
            .await?;
        info.editable &= !read_only;
        Ok(info)
    }

    async fn diagram_tables(&self, names: &[String]) -> DriverResult<super::DiagramTables> {
        let names = names.to_vec();
        self.read("读取 ER 图结构", move |client, _| {
            let names = names.clone();
            Box::pin(async move { schema::diagram_tables(client, &names).await })
        })
        .await
    }

    async fn object_ddl(&self, object: &DbObject) -> DriverResult<String> {
        let object = object.clone();
        self.read("读取对象定义", move |client, catalog| {
            let object = object.clone();
            Box::pin(async move { schema::object_ddl(client, catalog, &object).await })
        })
        .await
    }

    async fn query(&self, request: &TableQuery) -> DriverResult<ResultSet> {
        let request = request.clone();
        self.read("读取数据", move |client, catalog| {
            let request = request.clone();
            Box::pin(async move { query::execute(client, catalog, &request).await })
        })
        .await
    }

    async fn build_changes(&self, changes: &TableChangeset) -> DriverResult<Vec<BuiltStatement>> {
        if self.read_only {
            return Err(read_only_error());
        }
        let changes = changes.clone();
        // 只读内省，不写库：可以按读操作的重试策略
        self.read("准备修改", move |client, catalog| {
            let changes = changes.clone();
            Box::pin(async move {
                let (info, columns) =
                    schema::table_columns(client, catalog, &changes.table).await?;
                // 值合不合法完全交给服务器按列的类型判断
                grid::build_statements(
                    Dialect::Postgres,
                    &info,
                    &columns.qualified,
                    &columns.locator,
                    &changes,
                    |_, _| Ok(()),
                )
                .map_err(OpError::from)
            })
        })
        .await
    }

    fn dialect(&self) -> Dialect {
        Dialect::Postgres
    }

    async fn database_name(&self) -> DriverResult<String> {
        self.read("读取数据库名", |client, _| {
            Box::pin(async move {
                let row = client
                    .query_one("SELECT current_database()", &[])
                    .await
                    .map_err(|err| error::classify(err, "读取数据库名"))?;
                Ok(row.get(0))
            })
        })
        .await
    }

    async fn image_table(&self, table: &str) -> DriverResult<ImageTable> {
        let table = table.to_string();
        self.read("读取表结构", move |client, catalog| {
            let table = table.clone();
            Box::pin(async move { guard::image_table(client, catalog, &table).await })
        })
        .await
    }

    async fn guarded_write(
        &self,
        plan: std::sync::Arc<TxPlan>,
        hook: GuardHook,
    ) -> DriverResult<Captured> {
        if self.read_only {
            return Err(read_only_error());
        }
        if plan.dialect != Dialect::Postgres {
            // 计划由闸门按这条连接的方言生成；拿到别的方言的计划说明调用方绕过了流程
            return Err(AppError::new(
                ErrorCode::Validation,
                "这个事务计划不是为 PostgreSQL 生成的，拒绝执行",
            ));
        }
        let budget = self
            .read_budget()
            .saturating_mul(plan.statements() as u32)
            .min(WRITE_BUDGET_CAP);
        self.run(Retry::Writes, "写入修改", budget, |client, _| {
            let plan = std::sync::Arc::clone(&plan);
            let hook = std::sync::Arc::clone(&hook);
            Box::pin(async move { guard::run(client, &plan, &hook).await })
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
        self.read("执行查询", move |client, _| {
            let sql = sql.clone();
            let params = params.clone();
            Box::pin(async move { guard::read_raw(client, &sql, &params, limit, wrap).await })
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
        let reading = self.run(
            Retry::Once,
            "读取整表数据",
            SNAPSHOT_BUDGET,
            move |client, _| {
                let table = table.clone();
                let mut sender = sender.clone();
                Box::pin(async move { guard::stream(client, &table, &mut sender).await })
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
        self.run(
            Retry::Once,
            "流式导出",
            SNAPSHOT_BUDGET,
            move |client, _| {
                let (sql, sink) = once.take().expect("专用导出不会重试");
                Box::pin(async move { guard::stream_csv(client, &sql, sink).await })
            },
        )
        .await
    }

    async fn stream_table(
        &self,
        table: &ImageTable,
        tx: tokio::sync::mpsc::Sender<Vec<RowImage>>,
    ) -> DriverResult<u64> {
        let table = table.clone();
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<Batch>(1);
        let reading = self.run(
            Retry::Once,
            "读取整表数据",
            SNAPSHOT_BUDGET,
            move |client, _| {
                let table = table.clone();
                let mut sender = sender.clone();
                Box::pin(async move { guard::stream(client, &table, &mut sender).await })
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
impl PostgresDriver {
    pub(crate) async fn raw_sql(&self, sql: &str) -> DriverResult<()> {
        let sql = sql.to_string();
        self.read("执行测试语句", move |client, _| {
            let sql = sql.clone();
            Box::pin(async move { client.batch_execute(&sql).await.map_err(OpError::from) })
        })
        .await
    }

    /// 执行一条只返回一行一列的查询，结果按服务器的文本输出返回。
    pub(crate) async fn scalar(&self, sql: &str) -> DriverResult<String> {
        let sql = sql.to_string();
        self.read("查询测试状态", move |client, _| {
            let sql = sql.clone();
            Box::pin(async move {
                let row = client.query_one(&sql, &[]).await?;
                Ok(row
                    .try_get::<_, Option<String>>(0)
                    .map_err(OpError::from)?
                    .unwrap_or_default())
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
    fn session_settings_pin_text_formats_and_enforce_read_only_only_when_asked() {
        let defaults = SessionLimits::default();
        let normal = session_settings(false, &defaults);
        assert!(normal.contains("SET datestyle = 'ISO, MDY'"));
        assert!(normal.contains(&format!(
            "SET statement_timeout = {}",
            defaults.statement_timeout.as_millis()
        )));
        assert!(normal.contains(&format!(
            "SET lock_timeout = {}",
            defaults.lock_timeout.as_millis()
        )));
        assert!(!normal.contains("default_transaction_read_only"));
        assert!(
            session_settings(true, &defaults).contains("SET default_transaction_read_only = on")
        );
        // 测试里会把超时调短，设置也要跟着变
        let short = SessionLimits {
            statement_timeout: Duration::from_secs(1),
            lock_timeout: Duration::from_millis(2500),
        };
        let text = session_settings(false, &short);
        assert!(text.contains("SET statement_timeout = 1000"));
        assert!(text.contains("SET lock_timeout = 2500"));
    }

    #[test]
    fn unexpected_values_are_never_coerced_to_false_or_corrupt_bytes() {
        use crate::drivers::CellKind;
        for value in ["", "unknown", "2"] {
            assert!(schema::cell_from(CellKind::Bool, Some(value.into())).is_err());
        }
        for value in [r"\x0", r"\xzz", "ab"] {
            assert!(schema::cell_from(CellKind::Bytes, Some(value.into())).is_err());
        }
        assert_eq!(
            schema::cell_from(CellKind::Bytes, Some(r"\x".into())).unwrap(),
            DbValue::Bytes(vec![]).to_cell()
        );
    }

    #[test]
    fn values_become_the_text_postgres_expects() {
        assert_eq!(param_text(&DbValue::Null).unwrap(), None);
        assert_eq!(
            param_text(&DbValue::Bool(true)).unwrap().as_deref(),
            Some("true")
        );
        assert_eq!(
            param_text(&DbValue::Int(-5)).unwrap().as_deref(),
            Some("-5")
        );
        assert_eq!(
            param_text(&DbValue::UInt(u64::MAX)).unwrap().as_deref(),
            Some("18446744073709551615")
        );
        assert_eq!(
            param_text(&DbValue::Float(0.1)).unwrap().as_deref(),
            Some("0.1")
        );
        assert_eq!(
            param_text(&DbValue::Float(f64::NAN)).unwrap().as_deref(),
            Some("NaN")
        );
        assert_eq!(
            param_text(&DbValue::Bytes(vec![0x00, 0xff]))
                .unwrap()
                .as_deref(),
            Some("\\x00ff")
        );
        assert_eq!(
            param_text(&DbValue::Typed(
                crate::drivers::CellKind::Numeric,
                "1.2300".to_string()
            ))
            .unwrap()
            .as_deref(),
            Some("1.2300")
        );
        // PostgreSQL 的文本不接受空字符
        assert_eq!(
            param_text(&DbValue::Text("a\0b".to_string()))
                .unwrap_err()
                .code,
            ErrorCode::Validation
        );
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
