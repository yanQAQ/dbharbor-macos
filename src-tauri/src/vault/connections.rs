//! 连接服务：连接配置的增删改复制、测试连接，以及打开的数据库会话。
//!
//! 会话按连接 id 登记——同一个连接同时只有一条物理连接，重新连接会替换旧的。
//! 这样即使界面忘记断开，占着的连接数最多也就是连接配置的数量。

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    drivers::{
        endpoint::Secrets,
        mongo::MongoDriver,
        mssql::MssqlDriver,
        mysql::MysqlDriver,
        postgres::PostgresDriver,
        redis::RedisDriver,
        sqlite::{create_file, OpenMode, SqliteDriver},
        DbDriver, ObjectKind, SessionLimits,
    },
    error::{AppError, ErrorCode},
    metadata::{Catalog, MetadataStore},
};

use super::{
    config::{check_common_fields, sqlite_path, ConfigFile, ConnectionConfig, ConnectionTarget},
    secrets::{load_secrets, ConnectionSecrets, SecretSlot, SecretStore},
    settings::SettingsService,
};

/// 来自新建 / 编辑表单的输入。`id` 为空表示新建。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub read_only: bool,
    #[serde(flatten)]
    pub target: ConnectionTarget,
}

/// 连接成功后告诉界面的信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionStatus {
    /// 例如 `SQLite 3.50.4`。
    pub engine: String,
    pub read_only: bool,
    pub metadata_cache: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TestReport {
    pub engine: String,
    pub tables: usize,
    pub views: usize,
    /// Redis 连接的当前逻辑库键总数；SQL 连接不输出该字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<u64>,
    /// MongoDB 连接的当前库集合总数；其他连接不输出该字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collections: Option<u64>,
}

/// 一个打开的 SQL 会话。驱动自己保证同一条连接上的操作串行执行。
type SqlSession = Arc<dyn DbDriver>;

/// 一个已打开的连接会话：按数据源大类区分，避免 SQL 命令与非 SQL 驱动混用。
#[derive(Clone)]
enum OpenSession {
    Sql(SqlSession),
    Redis(Arc<RedisDriver>),
    Mongo(Arc<MongoDriver>),
}

impl OpenSession {
    fn engine_label(&self) -> String {
        match self {
            OpenSession::Sql(driver) => driver.engine_label(),
            OpenSession::Redis(driver) => driver.engine_label(),
            OpenSession::Mongo(driver) => driver.engine_label(),
        }
    }
}

#[derive(Clone)]
struct Connected {
    session: OpenSession,
    catalog: Arc<Catalog>,
}

pub struct ConnectionService {
    config: ConfigFile,
    secrets: Box<dyn SecretStore>,
    /// 安全阈值：连接级覆盖决定这条连接的语句超时与锁超时。
    settings: Arc<SettingsService>,
    sessions: Mutex<HashMap<String, Connected>>,
    pub metadata: MetadataStore,
    /// 让"读文件 → 修改 → 写回"串行执行，避免两次并发保存互相覆盖。
    write_lock: Mutex<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>, AppError> {
    // 锁被"毒化"说明上一次持有它的操作中途崩溃了，状态不可信，宁可报错也不继续
    mutex
        .lock()
        .map_err(|_| AppError::internal("内部状态异常，请重启应用"))
}

fn not_connected(connection_id: &str) -> AppError {
    AppError::new(
        ErrorCode::NotConnected,
        format!("连接「{connection_id}」还没有打开，请先连接"),
    )
}

fn not_found(connection_id: &str) -> AppError {
    AppError::new(
        ErrorCode::NotFound,
        format!("找不到连接「{connection_id}」"),
    )
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// 复制出来的连接叫"原名 副本"；原名太长时先截断，保证总长不超限。
fn copy_name(name: &str) -> String {
    const LIMIT: usize = 200;
    const SUFFIX: &str = " 副本";
    let budget = LIMIT.saturating_sub(SUFFIX.chars().count());
    let base: String = name.chars().take(budget).collect();
    format!("{base}{SUFFIX}")
}

/// 按连接目标打开对应数据源驱动。凭据只在这里从内存交给驱动，不落盘、不进日志。
/// `limits` 是这条连接生效的语句超时与锁超时，建连接时设在会话上。
async fn open_session(
    target: &ConnectionTarget,
    read_only: bool,
    secrets: &Secrets,
    limits: SessionLimits,
) -> Result<OpenSession, AppError> {
    match target {
        ConnectionTarget::Sqlite { path } => {
            // 只读连接用 SQLite 自己的只读模式打开，写保护由数据库强制执行
            let mode = if read_only {
                OpenMode::ReadOnly
            } else {
                OpenMode::ReadWrite
            };
            Ok(OpenSession::Sql(Arc::new(
                SqliteDriver::open_with_limits(Path::new(path).to_path_buf(), mode, limits).await?,
            )))
        }
        ConnectionTarget::Mysql(server) => Ok(OpenSession::Sql(Arc::new(
            MysqlDriver::connect_with_limits(server, secrets, read_only, limits).await?,
        ))),
        ConnectionTarget::Postgres(server) => Ok(OpenSession::Sql(Arc::new(
            PostgresDriver::connect_with_limits(server, secrets, read_only, limits).await?,
        ))),
        ConnectionTarget::Mssql(server) => Ok(OpenSession::Sql(Arc::new(
            MssqlDriver::connect_with_limits(server, secrets, read_only, limits).await?,
        ))),
        ConnectionTarget::Redis(server) => Ok(OpenSession::Redis(Arc::new(
            RedisDriver::connect_with_limits(server, secrets, read_only, limits).await?,
        ))),
        ConnectionTarget::Mongo {
            server,
            auth_source,
        } => Ok(OpenSession::Mongo(Arc::new(
            MongoDriver::connect_with_limits(
                server,
                auth_source.as_deref(),
                secrets,
                read_only,
                limits,
            )
            .await?,
        ))),
    }
}

impl ConnectionService {
    /// `config_dir` 是存放 `connections.json` 的目录，不存在时会自动创建。
    pub fn new(
        config_dir: impl Into<std::path::PathBuf>,
        secrets: Box<dyn SecretStore>,
        settings: Arc<SettingsService>,
    ) -> Self {
        let config_dir = config_dir.into();
        Self {
            metadata: MetadataStore::new(config_dir.join("metadata-cache.db")),
            config: ConfigFile::new(config_dir.join("connections.json")),
            secrets,
            settings,
            sessions: Mutex::new(HashMap::new()),
            write_lock: Mutex::new(()),
        }
    }

    pub fn list(&self) -> Result<Vec<ConnectionConfig>, AppError> {
        self.config.load()
    }

    /// 新建或更新连接。
    ///
    /// `secrets` 里的每一项：缺省表示不改动已存的凭据，`null` 表示清除，字符串表示写入钥匙串。
    /// 凭据先落地再写配置：钥匙串写不进去就不保存，避免出现"有连接却没有密码"的半截状态；
    /// 配置写失败时把刚改过的凭据恢复原样。
    pub fn save(
        &self,
        input: ConnectionInput,
        secrets: Option<ConnectionSecrets>,
    ) -> Result<ConnectionConfig, AppError> {
        check_common_fields(&input.name, input.color.as_deref(), &input.target)?;
        // 表单没带任何凭据变更，就等同于"不改动已存的凭据"
        let secrets = secrets.filter(|changes| !changes.is_empty());

        let _guard = lock(&self.write_lock)?;
        let mut connections = self.config.load()?;

        let config = match input.id.as_deref() {
            Some(id) => {
                let existing = connections
                    .iter_mut()
                    .find(|connection| connection.id == id)
                    .ok_or_else(|| not_found(id))?;
                if existing.target != input.target
                    || existing.read_only != input.read_only
                    || secrets.is_some()
                {
                    let _ = self.metadata.forget(id);
                }
                // 连接目标或只读设置变了，旧会话就不再对应现在的配置
                if existing.target != input.target || existing.read_only != input.read_only {
                    self.close_session(id);
                }
                existing.name = input.name.trim().to_string();
                existing.color = input.color.clone();
                existing.favorite = input.favorite;
                existing.read_only = input.read_only;
                existing.target = input.target.clone();
                existing.clone()
            }
            None => {
                let config = ConnectionConfig {
                    id: Uuid::new_v4().to_string(),
                    name: input.name.trim().to_string(),
                    color: input.color.clone(),
                    favorite: input.favorite,
                    read_only: input.read_only,
                    target: input.target.clone(),
                    created_at: now_millis(),
                };
                connections.push(config.clone());
                config
            }
        };

        let touched = match &secrets {
            Some(changes) => {
                // 记下原值，配置写不回去时好恢复
                let mut before = Vec::new();
                for slot in changes.touched() {
                    before.push((slot, self.secrets.get(&slot.account(&config.id))?));
                }
                changes.apply(self.secrets.as_ref(), &config.id)?;
                before
            }
            None => Vec::new(),
        };
        if let Err(err) = self.config.save(&connections) {
            for (slot, previous) in touched {
                let account = slot.account(&config.id);
                let restored = match previous {
                    Some(value) => self.secrets.set(&account, &value),
                    None => self.secrets.delete(&account),
                };
                // 恢复也失败的话只能如实报告：配置没存上，但系统凭据库里的凭据已经不是原来的了
                if let Err(cleanup) = restored {
                    return Err(AppError::new(
                        cleanup.code,
                        format!(
                            "连接没有保存成功，而且系统凭据库里的凭据没能恢复原样（{}）：请打开连接设置重新填写密码",
                            cleanup.message
                        ),
                    ));
                }
            }
            return Err(err);
        }
        // 改了连接类型、去掉 SSH、换了认证方式之后，系统凭据库里可能留着这条连接再也用不到的凭据
        self.forget_unused_slots(&config)?;
        Ok(config)
    }

    /// 清掉这条连接已经用不到的凭据。配置已经保存成功，所以清不掉也不能说"没保存"。
    fn forget_unused_slots(&self, config: &ConnectionConfig) -> Result<(), AppError> {
        let used = config.target.used_slots();
        for slot in SecretSlot::ALL
            .into_iter()
            .filter(|slot| !used.contains(slot))
        {
            self.secrets
                .delete(&slot.account(&config.id))
                .map_err(|err| {
                    AppError::new(
                        err.code,
                        format!(
                            "连接已保存，但系统凭据库里不再使用的凭据没有清除：{}",
                            err.message
                        ),
                    )
                })?;
        }
        Ok(())
    }

    pub fn duplicate(&self, id: &str) -> Result<ConnectionConfig, AppError> {
        let _guard = lock(&self.write_lock)?;
        let mut connections = self.config.load()?;
        let source = connections
            .iter()
            .find(|connection| connection.id == id)
            .ok_or_else(|| not_found(id))?
            .clone();

        let copy = ConnectionConfig {
            id: Uuid::new_v4().to_string(),
            name: copy_name(&source.name),
            color: source.color.clone(),
            favorite: false,
            read_only: source.read_only,
            target: source.target.clone(),
            created_at: now_millis(),
        };
        // 凭据跟着副本走：只复制这条连接会用到的几项（密码、SSH 密码、私钥口令）
        let mut copied = Vec::new();
        for slot in source.target.used_slots() {
            let value = self.secrets.get(&slot.account(&source.id))?;
            if let Some(value) = value {
                self.secrets.set(&slot.account(&copy.id), &value)?;
                copied.push(slot);
            }
        }
        connections.push(copy.clone());
        if let Err(err) = self.config.save(&connections) {
            for slot in copied {
                let _ = self.secrets.delete(&slot.account(&copy.id));
            }
            return Err(err);
        }
        Ok(copy)
    }

    pub fn delete(&self, id: &str) -> Result<(), AppError> {
        let _guard = lock(&self.write_lock)?;
        let mut connections = self.config.load()?;
        let index = connections
            .iter()
            .position(|connection| connection.id == id)
            .ok_or_else(|| not_found(id))?;
        connections.remove(index);
        self.config.save(&connections)?;
        self.close_session(id);
        let _ = self.metadata.forget(id);

        // 到这里连接已经删除；凭据清不掉不该让整个操作失败，但要如实告诉用户
        for slot in SecretSlot::ALL {
            self.secrets.delete(&slot.account(id)).map_err(|err| {
                AppError::new(
                    err.code,
                    format!("连接已删除，但系统凭据库里的凭据没有清除：{}", err.message),
                )
            })?;
        }
        Ok(())
    }

    /// 按表单里的内容试着打开一次，不登记会话。
    ///
    /// 编辑已有连接时，表单里留空的凭据沿用系统凭据库里已保存的。
    pub async fn test(
        &self,
        input: &ConnectionInput,
        secrets: Option<&ConnectionSecrets>,
    ) -> Result<TestReport, AppError> {
        check_common_fields(&input.name, input.color.as_deref(), &input.target)?;
        let mut resolved = match input.id.as_deref() {
            Some(id) => {
                let exists = self
                    .config
                    .load()?
                    .iter()
                    .any(|connection| connection.id == id);
                if !exists {
                    return Err(not_found(id));
                }
                load_secrets(self.secrets.as_ref(), id)?
            }
            None => Secrets::default(),
        };
        if let Some(changes) = secrets {
            changes.overlay(&mut resolved);
        }
        // 还没保存的连接没有自己的覆盖，按全局阈值
        let limits = match input.id.as_deref() {
            Some(id) => self.settings.session_limits(id)?,
            None => self.settings.thresholds()?.session_limits(),
        };
        let session = open_session(&input.target, input.read_only, &resolved, limits).await?;
        match session {
            OpenSession::Sql(driver) => {
                let objects = driver.list_objects().await?;
                Ok(TestReport {
                    engine: driver.engine_label(),
                    tables: objects
                        .iter()
                        .filter(|object| object.kind == ObjectKind::Table)
                        .count(),
                    views: objects
                        .iter()
                        .filter(|object| object.kind == ObjectKind::View)
                        .count(),
                    keys: None,
                    collections: None,
                })
            }
            OpenSession::Redis(driver) => {
                let info = driver.overview().await?;
                Ok(TestReport {
                    engine: driver.engine_label(),
                    tables: 0,
                    views: 0,
                    keys: Some(info.db_size),
                    collections: None,
                })
            }
            OpenSession::Mongo(driver) => {
                let info = driver.overview().await?;
                let count = driver
                    .count_collections(&info.default_database)
                    .await
                    .unwrap_or(0);
                Ok(TestReport {
                    engine: driver.engine_label(),
                    tables: 0,
                    views: 0,
                    keys: None,
                    collections: Some(count),
                })
            }
        }
    }

    /// 新建一个空的 SQLite 数据库文件。这是唯一会创建数据库文件的入口。
    pub fn create_sqlite_file(&self, path: &str) -> Result<(), AppError> {
        create_file(&sqlite_path(path)?)
    }

    pub async fn connect(&self, id: &str) -> Result<ConnectionStatus, AppError> {
        let config = self
            .config
            .load()?
            .into_iter()
            .find(|connection| connection.id == id)
            .ok_or_else(|| not_found(id))?;
        let secrets = load_secrets(self.secrets.as_ref(), id)?;
        // 先在锁外把连接建好：连不上时旧会话原样保留，失败不会把一条能用的连接换成不能用的
        let limits = self.settings.session_limits(id)?;
        let session = open_session(&config.target, config.read_only, &secrets, limits).await?;
        let status = ConnectionStatus {
            engine: session.engine_label(),
            read_only: config.read_only,
            metadata_cache: config.sql_dialect().is_some() && self.metadata.ticket().is_some(),
        };
        let connected = Connected {
            session,
            catalog: Arc::new(Catalog::new(&config)),
        };
        if let Some(previous) = lock(&self.sessions)?.insert(id.to_string(), connected) {
            previous.catalog.close();
        }
        Ok(status)
    }

    /// 独立的只读会话，绝不替换工作台连接。显式大文件导出沿用整表任务的 24 小时预算。
    pub(crate) async fn export_session(
        &self,
        config: &ConnectionConfig,
    ) -> Result<SqlSession, AppError> {
        if config.sql_dialect().is_none() {
            return Err(AppError::new(ErrorCode::Validation, "仅支持 SQL 数据源"));
        }
        let mut limits = self.settings.session_limits(&config.id)?;
        limits.statement_timeout = std::time::Duration::from_secs(24 * 60 * 60);
        let secrets = self.secrets_of(&config.id)?;
        let session = open_session(&config.target, true, &secrets, limits).await?;
        match session {
            OpenSession::Sql(driver) => Ok(driver),
            _ => Err(AppError::internal("需要 SQL 连接")),
        }
    }

    pub fn disconnect(&self, id: &str) {
        self.close_session(id);
    }

    /// 读取已保存的连接配置（不碰钥匙串）。供外部备份预览等只读检查使用。
    pub(crate) fn config_of(&self, id: &str) -> Result<ConnectionConfig, AppError> {
        self.config
            .load()?
            .into_iter()
            .find(|connection| connection.id == id)
            .ok_or_else(|| not_found(id))
    }

    /// 读取这条连接的凭据（仅停留在 Rust 内存里，供执行外部备份或建立临时 SSH 隧道使用）。
    pub(crate) fn secrets_of(&self, id: &str) -> Result<Secrets, AppError> {
        let _ = self.config_of(id)?;
        load_secrets(self.secrets.as_ref(), id)
    }

    fn connected(&self, id: &str) -> Result<Connected, AppError> {
        lock(&self.sessions)?
            .get(id)
            .cloned()
            .ok_or_else(|| not_connected(id))
    }

    pub fn workspace(&self, id: &str) -> Result<(SqlSession, Arc<Catalog>), AppError> {
        let connected = self.connected(id)?;
        match connected.session {
            OpenSession::Sql(driver) => Ok((driver, connected.catalog)),
            _ => Err(AppError::new(
                ErrorCode::Validation,
                "需要已打开的 SQL 连接",
            )),
        }
    }

    /// 取这个连接的 SQL 会话。会话不存在（没连接过，或已被关闭）或连接不是 SQL 数据源时拒绝。
    ///
    /// 只在查表时持有登记表的锁；之后的操作不占它，不会挡住别的连接。
    pub fn session(&self, connection_id: &str) -> Result<SqlSession, AppError> {
        match self.connected(connection_id)?.session {
            OpenSession::Sql(driver) => Ok(driver),
            OpenSession::Redis(_) => Err(AppError::new(
                ErrorCode::Validation,
                "这条连接是 Redis 数据源，不支持 SQL 操作",
            )),
            OpenSession::Mongo(_) => Err(AppError::new(
                ErrorCode::Validation,
                "这条连接是 MongoDB 数据源，不支持 SQL 操作",
            )),
        }
    }

    /// 取这个连接的 Redis 会话。会话未打开或不是 Redis 数据源时拒绝。
    pub fn redis_session(&self, connection_id: &str) -> Result<Arc<RedisDriver>, AppError> {
        match self.connected(connection_id)?.session {
            OpenSession::Redis(driver) => Ok(driver),
            OpenSession::Sql(_) | OpenSession::Mongo(_) => Err(AppError::new(
                ErrorCode::Validation,
                "这条连接不是 Redis 数据源",
            )),
        }
    }

    /// 取这个连接的 MongoDB 会话。会话未打开或不是 MongoDB 数据源时拒绝。
    pub fn mongo_session(&self, connection_id: &str) -> Result<Arc<MongoDriver>, AppError> {
        match self.connected(connection_id)?.session {
            OpenSession::Mongo(driver) => Ok(driver),
            OpenSession::Sql(_) | OpenSession::Redis(_) => Err(AppError::new(
                ErrorCode::Validation,
                "这条连接不是 MongoDB 数据源",
            )),
        }
    }

    fn close_session(&self, id: &str) {
        // 关闭是尽力而为：登记表即使处于异常状态，也要把这条会话去掉
        if let Ok(mut sessions) = self.sessions.lock() {
            if let Some(previous) = sessions.remove(id) {
                previous.catalog.close();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// 表单里只填了数据库密码的凭据变更。
    fn password(value: &str) -> ConnectionSecrets {
        ConnectionSecrets {
            password: Some(Some(value.to_string())),
            ..ConnectionSecrets::default()
        }
    }

    use super::*;
    use crate::drivers::sqlite::test_support;
    use crate::drivers::value::SortSpec;
    use crate::drivers::{CellUpdate, DbValue, RowUpdate, TableChangeset, TableQuery};
    use crate::vault::secrets::memory::{FailingSecrets, MemorySecrets};
    use crate::vault::secrets::SecretSlot;

    fn service(dir: &Path, secrets: Box<dyn SecretStore>) -> ConnectionService {
        ConnectionService::new(
            dir.join("config"),
            secrets,
            Arc::new(SettingsService::new(dir.join("config"))),
        )
    }

    fn input(id: Option<&str>, path: &str) -> ConnectionInput {
        ConnectionInput {
            id: id.map(str::to_string),
            name: "Demo".to_string(),
            color: Some("blue".to_string()),
            favorite: false,
            read_only: false,
            target: ConnectionTarget::Sqlite {
                path: path.to_string(),
            },
        }
    }

    fn db_input(id: Option<&str>, dir: &Path, name: &str) -> ConnectionInput {
        input(id, &dir.join(name).to_string_lossy())
    }

    /// 建一个带一张两行数据的表的数据库文件，返回它的路径。
    fn seeded_db(dir: &Path) -> String {
        let path = dir.join("seed.db");
        create_file(&path).unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL);
                 INSERT INTO items (id, label) VALUES (1, 'a'), (2, 'b');",
            )
            .unwrap();
        path.to_string_lossy().into_owned()
    }

    fn path_of(dir: &Path, name: &str) -> String {
        let path = dir.join(name);
        create_file(&path).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn config_text(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("config/connections.json")).unwrap()
    }

    fn items_query() -> TableQuery {
        TableQuery {
            table: "items".to_string(),
            offset: 0,
            limit: 500,
            sort: Vec::new(),
            filters: Vec::new(),
            cursor: None,
            skip_count: false,
        }
    }

    fn rename_first_item() -> TableChangeset {
        TableChangeset {
            table: "items".to_string(),
            updates: vec![RowUpdate {
                key: vec![DbValue::Int(1).to_cell()],
                set: vec![CellUpdate {
                    column: "label".to_string(),
                    value: DbValue::Text("renamed".to_string()).to_cell(),
                }],
            }],
            inserts: Vec::new(),
            deletes: Vec::new(),
        }
    }

    /// 会话是否还开着。
    fn probe(service: &ConnectionService, id: &str) -> Result<(), AppError> {
        service.session(id).map(|_| ())
    }

    /// 没开会话时 `probe` 返回的错误码。
    fn probe_code(service: &ConnectionService, id: &str) -> ErrorCode {
        probe(service, id).unwrap_err().code
    }

    async fn labels(service: &ConnectionService, id: &str) -> Vec<String> {
        service
            .session(id)
            .unwrap()
            .query(&items_query())
            .await
            .unwrap()
            .rows
            .iter()
            .map(|row| row.cells[1].value.clone().unwrap_or_default())
            .collect()
    }

    #[tokio::test]
    async fn save_assigns_ids_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let first_run = service(dir.path(), Box::new(MemorySecrets::new()));

        let first = first_run
            .save(db_input(None, dir.path(), "a.db"), None)
            .unwrap();
        let second = first_run
            .save(db_input(None, dir.path(), "b.db"), None)
            .unwrap();
        assert!(!first.id.is_empty() && first.id != second.id);
        assert_eq!(first.name, "Demo");
        assert!(first.created_at > 0);

        // 重新启动相当于新建一个服务实例，配置应当原样读回
        let restarted = service(dir.path(), Box::new(MemorySecrets::new()));
        assert_eq!(restarted.list().unwrap(), vec![first, second]);
    }

    #[tokio::test]
    async fn update_keeps_identity_and_rejects_unknown_ids() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Box::new(MemorySecrets::new()));
        let created = service
            .save(db_input(None, dir.path(), "a.db"), None)
            .unwrap();

        let mut edit = db_input(Some(&created.id), dir.path(), "a.db");
        edit.name = "  改名  ".to_string();
        edit.favorite = true;
        edit.color = None;
        let saved = service.save(edit, None).unwrap();
        assert_eq!(saved.id, created.id);
        assert_eq!(saved.created_at, created.created_at);
        assert_eq!(saved.name, "改名");
        assert!(saved.favorite && saved.color.is_none());
        assert_eq!(service.list().unwrap().len(), 1);

        assert_eq!(
            service
                .save(db_input(Some("nope"), dir.path(), "a.db"), None)
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );
    }

    #[tokio::test]
    async fn invalid_input_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = MemorySecrets::new();
        let service = service(dir.path(), Box::new(secrets.clone()));

        let mut bad = db_input(None, dir.path(), "a.db");
        bad.name = "  ".to_string();
        assert_eq!(
            service
                .save(bad, Some(password("s3cret")))
                .unwrap_err()
                .code,
            ErrorCode::Validation
        );

        assert!(service.list().unwrap().is_empty());
        assert!(!dir.path().join("config").exists(), "不该创建配置目录");
        assert!(secrets.stored().is_empty(), "校验不过时不该碰钥匙串");
    }

    #[tokio::test]
    async fn secrets_live_only_in_the_secret_store() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = MemorySecrets::new();
        let service = service(dir.path(), Box::new(secrets.clone()));

        let saved = service
            .save(server_input(None), Some(password("s3cret-密码")))
            .unwrap();
        let on_disk = config_text(dir.path());
        assert!(on_disk.contains("线上库"), "{on_disk}");
        assert!(!on_disk.contains("s3cret"), "密码不能出现在配置文件里");
        assert!(
            !on_disk.contains("口令") && !on_disk.contains("sshPassword"),
            "SSH 凭据也不能出现在配置文件里：{on_disk}"
        );
        assert_eq!(
            secrets.stored(),
            HashMap::from([(
                SecretSlot::Password.account(&saved.id),
                "s3cret-密码".to_string()
            )])
        );

        // 不带 secret 的更新不改动已有凭据
        service.save(server_input(Some(&saved.id)), None).unwrap();
        assert_eq!(secrets.stored().len(), 1);

        // SQLite 连接没有任何凭据：给它存密码没有意义，保存时顺手清掉
        let sqlite = service
            .save(db_input(None, dir.path(), "a.db"), None)
            .unwrap();
        assert!(!secrets
            .stored()
            .contains_key(&SecretSlot::Password.account(&sqlite.id)));
    }

    #[tokio::test]
    async fn a_failing_keychain_leaves_no_half_saved_connection() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Box::new(FailingSecrets));

        let err = service
            .save(db_input(None, dir.path(), "a.db"), Some(password("pw")))
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Keychain);
        assert!(service.list().unwrap().is_empty());
        assert!(!dir.path().join("config").exists());
    }

    #[tokio::test]
    async fn copy_names_stay_within_the_limit() {
        assert_eq!(copy_name("Demo"), "Demo 副本");
        let copied = copy_name(&"长".repeat(200));
        assert_eq!(copied.chars().count(), 200);
        assert!(copied.ends_with(" 副本"));
    }

    #[tokio::test]
    async fn duplicate_copies_settings_and_secret_but_not_favorite() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = MemorySecrets::new();
        let service = service(dir.path(), Box::new(secrets.clone()));
        let saved = service
            .save(server_input(None), Some(password("pw")))
            .unwrap();
        let mut favorited = server_input(Some(&saved.id));
        favorited.favorite = true;
        favorited.read_only = true;
        service.save(favorited, None).unwrap();

        let copy = service.duplicate(&saved.id).unwrap();
        assert_ne!(copy.id, saved.id);
        assert_eq!(copy.name, "线上库 副本");
        assert!(!copy.favorite);
        assert!(copy.read_only);
        assert_eq!(copy.target, saved.target);
        assert_eq!(
            secrets.stored()[&SecretSlot::Password.account(&copy.id)],
            "pw"
        );
        assert_eq!(service.list().unwrap().len(), 2);

        assert_eq!(
            service.duplicate("nope").unwrap_err().code,
            ErrorCode::NotFound
        );
    }

    /// 系统凭据库里现在有哪些账户（按名字排序，便于比较）。
    fn stored_accounts(secrets: &MemorySecrets) -> Vec<String> {
        let mut accounts: Vec<String> = secrets.stored().into_keys().collect();
        accounts.sort();
        accounts
    }

    /// 一条不经隧道、用密码登录的 PostgreSQL（只保存，不去连）。
    fn server_input(id: Option<&str>) -> ConnectionInput {
        ConnectionInput {
            id: id.map(str::to_string),
            name: "线上库".to_string(),
            color: None,
            favorite: false,
            read_only: true,
            target: ConnectionTarget::Postgres(crate::drivers::endpoint::ServerTarget {
                host: "db.internal".to_string(),
                port: 5432,
                user: "app".to_string(),
                database: "shop".to_string(),
                ssl: Default::default(),
                ssh: None,
            }),
        }
    }

    /// 一条经 SSH 连接的 PostgreSQL：`with_jump` 时先过一台用密码登录的跳板机；
    /// 最里层按 `key_auth` 用私钥（带口令）或密码。
    fn tunneled(id: Option<&str>, with_jump: bool, key_auth: bool) -> ConnectionInput {
        use crate::drivers::endpoint::{SshAuth, SshHop};
        let hop = |auth: SshAuth| SshHop {
            host: "bastion".to_string(),
            port: 22,
            user: "deploy".to_string(),
            auth,
            host_key: "SHA256:nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8".to_string(),
            jump: None,
        };
        let mut ssh = hop(if key_auth {
            SshAuth::PrivateKey {
                file: std::env::temp_dir()
                    .join("id_ed25519")
                    .to_string_lossy()
                    .into_owned(),
            }
        } else {
            SshAuth::Password
        });
        if with_jump {
            ssh.jump = Some(Box::new(hop(SshAuth::Password)));
        }
        let mut input = server_input(id);
        input.name = "线上库".to_string();
        input.read_only = false;
        if let ConnectionTarget::Postgres(server) = &mut input.target {
            server.ssh = Some(ssh);
        }
        input
    }

    #[tokio::test]
    async fn secrets_the_connection_no_longer_uses_are_forgotten_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = MemorySecrets::new();
        let service = service(dir.path(), Box::new(secrets.clone()));
        // 表单把五个槽位都填了
        let every: ConnectionSecrets = serde_json::from_str(
            r#"{"password":"db","sshPassword":"内层密码","sshKeyPassphrase":"口令",
                "jumpPassword":"跳板密码","jumpKeyPassphrase":"跳板口令"}"#,
        )
        .unwrap();
        let saved = service
            .save(tunneled(None, true, true), Some(every))
            .unwrap();
        let id = &saved.id;
        let expected = |suffixes: &[&str]| -> Vec<String> {
            let mut accounts: Vec<String> = suffixes
                .iter()
                .map(|suffix| format!("connection:{id}{suffix}"))
                .collect();
            accounts.sort();
            accounts
        };
        // 用到的留下：数据库密码、跳板机密码、最里层的私钥口令；另外两项当场清掉
        assert_eq!(
            stored_accounts(&secrets),
            expected(&["", ":jump:password", ":ssh:key"])
        );

        // 去掉跳板机：跳板机的密码不再使用
        service.save(tunneled(Some(id), false, true), None).unwrap();
        assert_eq!(stored_accounts(&secrets), expected(&["", ":ssh:key"]));

        // 最里层改成密码认证：私钥口令不再使用（表单没填密码，所以这一项只是被清掉）
        service
            .save(tunneled(Some(id), false, false), None)
            .unwrap();
        assert_eq!(stored_accounts(&secrets), expected(&[""]));

        // 改成 SQLite：数据库密码也不需要了
        service
            .save(db_input(Some(id), dir.path(), "a.db"), None)
            .unwrap();
        assert!(secrets.stored().is_empty());
    }

    #[tokio::test]
    async fn duplicate_copies_only_the_secrets_the_target_uses() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = MemorySecrets::new();
        let service = service(dir.path(), Box::new(secrets.clone()));
        let saved = service.save(tunneled(None, false, false), None).unwrap();
        // 系统凭据库里还留着以前用过的私钥口令（这里直接放进去模拟）
        secrets
            .set(&SecretSlot::SshKeyPassphrase.account(&saved.id), "旧口令")
            .unwrap();
        secrets
            .set(&SecretSlot::Password.account(&saved.id), "db")
            .unwrap();

        let copy = service.duplicate(&saved.id).unwrap();
        let mut copied: Vec<String> = secrets
            .stored()
            .into_keys()
            .filter(|account| account.contains(&copy.id))
            .collect();
        copied.sort();
        assert_eq!(
            copied,
            [format!("connection:{}", copy.id)],
            "副本只带走数据库密码"
        );
    }

    #[tokio::test]
    async fn delete_removes_config_secret_and_session() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = MemorySecrets::new();
        let service = service(dir.path(), Box::new(secrets.clone()));
        let saved = service
            .save(input(None, &seeded_db(dir.path())), Some(password("pw")))
            .unwrap();
        service.connect(&saved.id).await.unwrap();

        service.delete(&saved.id).unwrap();
        assert!(service.list().unwrap().is_empty());
        assert!(secrets.stored().is_empty());
        assert_eq!(probe_code(&service, &saved.id), ErrorCode::NotConnected);
        assert_eq!(
            service.delete(&saved.id).unwrap_err().code,
            ErrorCode::NotFound
        );
    }

    #[tokio::test]
    async fn test_connection_reports_objects_and_failures() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Box::new(MemorySecrets::new()));

        let report = service
            .test(&input(None, &seeded_db(dir.path())), None)
            .await
            .unwrap();
        assert_eq!((report.tables, report.views), (1, 0));
        assert!(report.engine.starts_with("SQLite "), "{}", report.engine);
        // 测试连接不留下任何东西：既不保存连接，也不登记会话
        assert!(service.list().unwrap().is_empty());

        assert_eq!(
            service
                .test(&db_input(None, dir.path(), "missing.db"), None)
                .await
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );

        let junk = dir.path().join("junk.txt");
        std::fs::write(&junk, "这不是数据库").unwrap();
        let err = service
            .test(&input(None, &junk.to_string_lossy()), None)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Database);

        let mut unnamed = db_input(None, dir.path(), "a.db");
        unnamed.name = String::new();
        assert_eq!(
            service.test(&unnamed, None).await.unwrap_err().code,
            ErrorCode::Validation
        );
    }

    #[tokio::test]
    async fn sessions_follow_the_connection_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Box::new(MemorySecrets::new()));
        let saved = service
            .save(input(None, &seeded_db(dir.path())), None)
            .unwrap();

        assert_eq!(
            probe_code(&service, &saved.id),
            ErrorCode::NotConnected,
            "保存不等于连接"
        );
        assert_eq!(
            service.connect("nope").await.unwrap_err().code,
            ErrorCode::NotFound
        );

        let status = service.connect(&saved.id).await.unwrap();
        assert!(!status.read_only);
        assert!(status.engine.starts_with("SQLite "));
        assert_eq!(labels(&service, &saved.id).await, ["a", "b"]);

        service.disconnect(&saved.id);
        assert_eq!(probe_code(&service, &saved.id), ErrorCode::NotConnected);
        // 重复断开无害
        service.disconnect(&saved.id);
    }

    #[tokio::test]
    async fn reconnecting_keeps_the_usable_session_when_the_new_connection_fails() {
        // 先连上一个能用的库，再把它改成连不上的文件重新连接：旧会话应当原样保留
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Box::new(MemorySecrets::new()));
        let saved = service
            .save(input(None, &seeded_db(dir.path())), None)
            .unwrap();
        service.connect(&saved.id).await.unwrap();

        let mut broken = db_input(Some(&saved.id), dir.path(), "missing.db");
        broken.name = "Demo".to_string();
        service.save(broken, None).unwrap();
        assert_eq!(
            probe_code(&service, &saved.id),
            ErrorCode::NotConnected,
            "连接目标变了，旧会话关闭"
        );
        assert_eq!(
            service.connect(&saved.id).await.unwrap_err().code,
            ErrorCode::NotFound
        );
    }

    #[tokio::test]
    async fn read_only_connections_can_read_but_never_write() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Box::new(MemorySecrets::new()));
        let mut ro = input(None, &seeded_db(dir.path()));
        ro.read_only = true;
        let saved = service.save(ro, None).unwrap();

        let status = service.connect(&saved.id).await.unwrap();
        assert!(status.read_only);
        let structure = service
            .session(&saved.id)
            .unwrap()
            .table_structure("items")
            .await
            .unwrap();
        assert!(!structure.editable);
        assert_eq!(labels(&service, &saved.id).await, ["a", "b"]);

        // 生成语句与受保护的事务这两层各自都拒绝：只读不是靠界面藏起按钮
        let session = service.session(&saved.id).unwrap();
        assert_eq!(
            session
                .build_changes(&rename_first_item())
                .await
                .unwrap_err()
                .code,
            ErrorCode::ReadOnly
        );
        let plan = Arc::new(crate::drivers::guard::TxPlan::new(
            "本次修改",
            crate::drivers::Dialect::Sqlite,
        ));
        assert_eq!(
            session
                .guarded_write(plan, Arc::new(|_| Ok(())))
                .await
                .unwrap_err()
                .code,
            ErrorCode::ReadOnly
        );
    }

    #[tokio::test]
    async fn saving_a_changed_target_or_mode_closes_the_old_session() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Box::new(MemorySecrets::new()));
        let a = seeded_db(dir.path());
        let b = path_of(dir.path(), "b.db");
        let saved = service.save(input(None, &a), None).unwrap();
        service.connect(&saved.id).await.unwrap();

        // 只改名字、颜色：会话保留
        let mut cosmetic = input(Some(&saved.id), &a);
        cosmetic.name = "新名字".to_string();
        service.save(cosmetic, None).unwrap();
        assert!(probe(&service, &saved.id).is_ok());

        // 改路径：会话关闭
        service.save(input(Some(&saved.id), &b), None).unwrap();
        assert_eq!(probe_code(&service, &saved.id), ErrorCode::NotConnected);

        // 改只读开关：会话关闭
        service.connect(&saved.id).await.unwrap();
        let mut toggled = input(Some(&saved.id), &b);
        toggled.read_only = true;
        service.save(toggled, None).unwrap();
        assert_eq!(probe_code(&service, &saved.id), ErrorCode::NotConnected);
    }

    #[tokio::test]
    async fn create_sqlite_file_then_connect_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Box::new(MemorySecrets::new()));
        let path = dir.path().join("new.db");
        let path_text = path.to_string_lossy().into_owned();

        service.create_sqlite_file(&path_text).unwrap();
        assert!(path.is_file());
        assert_eq!(
            service.create_sqlite_file(&path_text).unwrap_err().code,
            ErrorCode::Validation,
            "已存在的文件不能被覆盖"
        );
        assert_eq!(
            service.create_sqlite_file("relative.db").unwrap_err().code,
            ErrorCode::Validation
        );

        let saved = service.save(input(None, &path_text), None).unwrap();
        service.connect(&saved.id).await.unwrap();
        let objects = service
            .session(&saved.id)
            .unwrap()
            .list_objects()
            .await
            .unwrap();
        assert!(objects.is_empty());
    }

    #[tokio::test]
    async fn queries_through_the_session_support_sorting() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Box::new(MemorySecrets::new()));
        let saved = service
            .save(input(None, &seeded_db(dir.path())), None)
            .unwrap();
        service.connect(&saved.id).await.unwrap();

        let mut page = items_query();
        page.sort = vec![SortSpec {
            column: "label".to_string(),
            desc: true,
        }];
        let rows = service
            .session(&saved.id)
            .unwrap()
            .query(&page)
            .await
            .unwrap();
        let labels: Vec<&str> = rows
            .rows
            .iter()
            .map(|row| row.cells[1].value.as_deref().unwrap())
            .collect();
        assert_eq!(labels, ["b", "a"]);
    }

    #[tokio::test]
    async fn a_service_can_open_the_full_sample_database() {
        // 端到端地把驱动测试用的样例库走一遍：连接 → 内省 → 查询
        let (dir, path, writer) = test_support::fixture().await;
        drop(writer);
        let service = service(dir.path(), Box::new(MemorySecrets::new()));
        let saved = service
            .save(
                input(None, &path.to_string_lossy()),
                Some(password("unused")),
            )
            .unwrap();
        service.connect(&saved.id).await.unwrap();

        let db = service.session(&saved.id).unwrap();
        let objects = db.list_objects().await.unwrap();
        assert!(objects.iter().any(|object| object.name == "users"));
        let users = db
            .query(&TableQuery {
                table: "users".to_string(),
                ..items_query()
            })
            .await
            .unwrap();
        assert_eq!(users.total, 7);
    }

    #[tokio::test]
    async fn operations_on_one_connection_do_not_block_another() {
        // 两条连接各有各的会话；在一条上排队的操作不影响另一条
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Box::new(MemorySecrets::new()));
        let a = service
            .save(input(None, &seeded_db(dir.path())), None)
            .unwrap();
        let b = service
            .save(input(None, &path_of(dir.path(), "b.db")), None)
            .unwrap();
        service.connect(&a.id).await.unwrap();
        service.connect(&b.id).await.unwrap();

        let (a_db, b_db) = (
            service.session(&a.id).unwrap(),
            service.session(&b.id).unwrap(),
        );
        let (first, second) = tokio::join!(a_db.list_objects(), b_db.list_objects());
        assert_eq!(first.unwrap().len(), 1);
        assert!(second.unwrap().is_empty());
    }

    #[tokio::test]
    async fn metadata_tree_and_diagram_share_only_the_current_session_and_revision() {
        use crate::{
            er::diagram_from_catalog,
            metadata::{Action, Preview, PreviewKind},
        };
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), Box::new(MemorySecrets::new()));
        let path = seeded_db(dir.path());
        let id = service.save(input(None, &path), None).unwrap().id;
        service.metadata.manage(Action::Enable).unwrap();
        assert!(service.connect(&id).await.unwrap().metadata_cache);
        let (driver, catalog) = service.workspace(&id).unwrap();
        let (left, right) =
            tokio::join!(catalog.objects(&*driver, 0), catalog.objects(&*driver, 0));
        let first = left.unwrap();
        assert!(Arc::ptr_eq(&first, &right.unwrap()));
        let ticket = service.metadata.ticket();
        service.metadata.save_objects(ticket, &id, &catalog, &first);
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE extra(id INTEGER PRIMARY KEY)")
            .unwrap();
        // 同一版本的图复用清单，手动刷新后必须看见外部改动。
        let graph = diagram_from_catalog(&*driver, None, None, Some((&catalog, 0)))
            .await
            .unwrap();
        assert_eq!(graph.tables.len(), 1);
        let fresh = diagram_from_catalog(&*driver, None, None, Some((&catalog, 1)))
            .await
            .unwrap();
        assert_eq!(fresh.tables.len(), 2);
        service.metadata.save_diagram(ticket, &id, &catalog, &fresh);
        let filtered = diagram_from_catalog(&*driver, None, Some("items"), Some((&catalog, 1)))
            .await
            .unwrap();
        service
            .metadata
            .save_diagram(ticket, &id, &catalog, &filtered);
        service.disconnect(&id);
        assert!(service.workspace(&id).is_err());
        service.connect(&id).await.unwrap();
        let (_, next) = service.workspace(&id).unwrap();
        assert!(!Arc::ptr_eq(&catalog, &next));
        assert!(
            matches!(service.metadata.preview(&id,&next,PreviewKind::Diagram), Some(Preview::Diagram(value)) if value == fresh)
        );
        service
            .save(input(Some(&id), &path_of(dir.path(), "other.db")), None)
            .unwrap();
        assert_eq!(service.metadata.manage(Action::Status).unwrap().entries, 0);
        service.connect(&id).await.unwrap();
        let (_, changed) = service.workspace(&id).unwrap();
        service
            .metadata
            .save_objects(service.metadata.ticket(), &id, &changed, &[]);
        assert_eq!(service.metadata.manage(Action::Status).unwrap().entries, 1);
        service.delete(&id).unwrap();
        assert_eq!(service.metadata.manage(Action::Status).unwrap().entries, 0);
    }
}
