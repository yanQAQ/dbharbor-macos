//! MongoDB 异步驱动（`mongodb 3.10.2` + `bson 3.1`，零 `unsafe`，零 OpenSSL / `aws-lc-rs`）。
//!
//! 传输层直接复用 [`crate::drivers::net::Link`] 与 [`crate::drivers::net::tls`]：
//! - 支持直连、单跳 / 双跳 SSH 隧道（严格 SHA256 主机密钥指纹校验）
//! - 支持四档 TLS（禁用 / 优先自动回退 / 必填内置公共根证书 / 自定义 CA）
//! - 启用 TLS 时经由本机回环 [`TlsBridge`] 封装 `tokio_rustls`，即便穿透 SSH 隧道也始终以数据库真实主机名
//!   作为 SNI 与证书 SAN 校验目标，与 PostgreSQL / MySQL / Redis 保持完全一致的安全语义。
//!
//! 只读语义：MongoDB 会话本身没有类似 SQL `TRANSACTION READ ONLY` 的开关，因此只读连接在**安全闸门层**
//! 和**驱动写入入口**双重硬拦截一切写操作与 `$out` / `$merge` 聚合输出。

#[cfg(test)]
mod fixture;
pub mod policy;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use bson::{doc, Bson, Document};
use futures_util::{stream, StreamExt, TryStreamExt};
use mongodb::{
    options::{ClientOptions, Credential, ServerAddress, Tls},
    Client,
};
use serde::{Deserialize, Serialize};
use tokio::{
    net::TcpListener,
    sync::{watch, Semaphore},
};

use crate::{
    drivers::{
        endpoint::{Secrets, ServerTarget, CONNECT_TIMEOUT},
        net::{
            tls::{self, TlsClient},
            Link,
        },
        SessionLimits,
    },
    error::{AppError, ErrorCode},
};

use self::policy::{
    bson_to_lossless_edit_json, classify_pipeline, is_system_database, parse_json_document,
    validate_read_target, CompiledMongoOp, PipelineClass, MAX_FILTER_JSON_BYTES,
};

/// `SslMode::Preferred` TLS 探测短超时：明文 MongoDB 端口不回 ServerHello，2 秒后回退明文。
const PREFERRED_TLS_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// 文档分页单页上限。
const MAX_FIND_PAGE_SIZE: u64 = 200;
/// 聚合管道只读结果上限。
const MAX_AGGREGATE_DOCS: u64 = 1000;
/// 单条文档预览摘要最大字符数。
const MAX_DOC_PREVIEW_CHARS: usize = 240;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MongoDbInfo {
    pub name: String,
    pub size_bytes: u64,
    pub empty: bool,
    pub system: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MongoOverview {
    pub engine: String,
    pub version: String,
    pub default_database: String,
    pub databases: Vec<MongoDbInfo>,
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MongoCollectionInfo {
    pub name: String,
    /// `collection` / `view` / `timeseries`。
    pub kind: String,
    pub estimated_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MongoDocItem {
    /// Canonical Extended JSON 编码的 `_id`（保留 Int32/Int64/ObjectId 精确类型用于替换/删除）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_json: Option<String>,
    /// 列表展示用的简短 `_id` 文本。
    pub id_display: String,
    /// 美化后的 Relaxed Extended JSON 正文（用于阅读展示）。
    pub json: String,
    /// 无损可编辑 Extended JSON（保留 `Int64` 与特殊浮点类型，供编辑器打开与回写）。
    pub edit_json: String,
    /// 单行紧凑预览。
    pub preview: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MongoFindRequest {
    pub database: String,
    pub collection: String,
    #[serde(default)]
    pub filter_json: String,
    #[serde(default)]
    pub sort_json: String,
    #[serde(default)]
    pub page: u64,
    #[serde(default)]
    pub page_size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MongoFindPage {
    pub documents: Vec<MongoDocItem>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
    pub has_more: bool,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MongoIndexInfo {
    pub name: String,
    pub keys_json: String,
    pub unique: bool,
    pub sparse: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MongoAggregateRequest {
    pub database: String,
    pub collection: String,
    pub pipeline_json: String,
    #[serde(default)]
    pub limit: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MongoAggregateResult {
    pub documents: Vec<MongoDocItem>,
    pub truncated: bool,
    pub elapsed_ms: u64,
}

/// 本机回环 TLS 桥接器：每收到一条来自 `mongodb::Client` 的回环连接，就经 [`Link`] 拨号并做
/// `tokio_rustls` 握手（SNI 始终使用数据库真实主机名，即使经过 SSH 隧道也不退化为 `127.0.0.1`）。
///
/// 并发连接数由 [`Semaphore`] 限流，析构时通过 `watch` 频道广播关停，确保全部子代理任务和底层
/// SSH 隧道句柄立即释放，不发生套接字或连接泄漏。
struct TlsBridge {
    port: u16,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TlsBridge {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        self.task.abort();
    }
}

impl TlsBridge {
    async fn start(
        link: Arc<Link>,
        tls_config: Arc<rustls::ClientConfig>,
    ) -> Result<Self, AppError> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|err| AppError::internal(format!("无法为 MongoDB TLS 桥接分配端口：{err}")))?;
        let port = listener
            .local_addr()
            .map_err(|err| AppError::internal(format!("无法确定 MongoDB TLS 桥接端口：{err}")))?
            .port();
        let server_name_str = link.server_name().to_string();
        let (shutdown, mut accept_rx) = watch::channel(false);
        // `max_pool_size(4)` + 拓扑监控连接，限制最大并发代理数防本机 FD / SSH 通道耗尽
        let permits = Arc::new(Semaphore::new(12));
        let task = tokio::spawn(async move {
            let connector = tokio_rustls::TlsConnector::from(tls_config);
            loop {
                let accepted = tokio::select! {
                    _ = accept_rx.changed() => break,
                    res = listener.accept() => res,
                };
                let Ok((mut inbound, _)) = accepted else {
                    break;
                };
                let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                    drop(inbound);
                    continue;
                };
                let link = Arc::clone(&link);
                let connector = connector.clone();
                let sni = server_name_str.clone();
                let mut conn_rx = accept_rx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let proxy = async {
                        let Ok(tcp) = link.connect().await else {
                            return;
                        };
                        let Ok(name) = tls::server_name(&sni) else {
                            return;
                        };
                        let Ok(Ok(mut tls_stream)) =
                            tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(name, tcp))
                                .await
                        else {
                            return;
                        };
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut tls_stream).await;
                    };
                    tokio::select! {
                        _ = conn_rx.changed() => {}
                        _ = proxy => {}
                    }
                });
            }
        });
        Ok(Self {
            port,
            shutdown,
            task,
        })
    }
}

pub struct MongoDriver {
    client: Client,
    default_database: String,
    read_only: bool,
    limits: SessionLimits,
    engine: String,
    version: String,
    _link: Arc<Link>,
    _tls_bridge: Option<TlsBridge>,
}

impl MongoDriver {
    pub async fn connect_with_limits(
        target: &ServerTarget,
        auth_source: Option<&str>,
        secrets: &Secrets,
        read_only: bool,
        limits: SessionLimits,
    ) -> Result<Self, AppError> {
        let link = Arc::new(Link::open_mongo(target, auth_source, secrets).await?);

        // 先按 4 档 TLS 策略做一次真实握手探测：证书错、CA 错或必填遇明文当场报 ErrorCode::Tls；
        // "优先"模式遇明文 2s 快速回退明文，不等驱动 10s 服务器选择超时。
        let (dial_host, dial_port, tls_bridge) = match link.tls() {
            TlsClient::Plain => (link.dial_host().to_string(), link.dial_port(), None),
            TlsClient::Secure { config, required } => {
                let tcp = link.connect().await?;
                let server_name = tls::server_name(link.server_name())?;
                let connector = tokio_rustls::TlsConnector::from(Arc::clone(config));
                let probe_timeout = if *required {
                    CONNECT_TIMEOUT
                } else {
                    PREFERRED_TLS_PROBE_TIMEOUT
                };
                match tokio::time::timeout(probe_timeout, connector.connect(server_name, tcp)).await
                {
                    Ok(Ok(_probe_tls)) => {
                        let bridge =
                            TlsBridge::start(Arc::clone(&link), Arc::clone(config)).await?;
                        ("127.0.0.1".to_string(), bridge.port, Some(bridge))
                    }
                    Ok(Err(err)) => {
                        if *required {
                            return Err(tls::explain(&err).unwrap_or_else(|| {
                                AppError::new(
                                    ErrorCode::Tls,
                                    format!("MongoDB TLS 握手失败：{err}"),
                                )
                            }));
                        }
                        (link.dial_host().to_string(), link.dial_port(), None)
                    }
                    Err(_) => {
                        if *required {
                            return Err(AppError::new(
                                ErrorCode::Tls,
                                format!(
                                    "MongoDB TLS 握手超过 {} 秒未完成",
                                    CONNECT_TIMEOUT.as_secs()
                                ),
                            ));
                        }
                        (link.dial_host().to_string(), link.dial_port(), None)
                    }
                }
            }
        };

        let mut opts = ClientOptions::builder()
            .hosts(vec![ServerAddress::Tcp {
                host: dial_host,
                port: Some(dial_port),
            }])
            .direct_connection(true)
            .tls(Tls::Disabled)
            // 严禁驱动在网络不确定错误时静默自动重写，违背"写操作出错绝不静默重发"的安全契约
            .retry_writes(false)
            .connect_timeout(CONNECT_TIMEOUT)
            .server_selection_timeout(CONNECT_TIMEOUT)
            .max_pool_size(4)
            .app_name("DBHarbor".to_string())
            .build();

        let user = target.user.trim();
        let password = secrets.password.as_deref().unwrap_or("");
        if !user.is_empty() || !password.is_empty() {
            let source = auth_source
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("admin")
                .to_string();
            opts.credential = Some(
                Credential::builder()
                    .username(if user.is_empty() {
                        None
                    } else {
                        Some(user.to_string())
                    })
                    .password(Some(password.to_string()))
                    .source(Some(source))
                    .build(),
            );
        }

        let default_database = target.database.trim().to_string();
        if !default_database.is_empty() {
            opts.default_database = Some(default_database.clone());
        }

        let client = Client::with_options(opts)
            .map_err(|err| map_mongo_error("初始化 MongoDB 客户端失败", err))?;

        // 用 `ping` 强制触发真实连接与 SCRAM 认证，再用 `buildInfo` 取服务端版本号
        let ping_db = if default_database.is_empty() {
            "admin"
        } else {
            default_database.as_str()
        };
        tokio::time::timeout(
            CONNECT_TIMEOUT,
            client.database(ping_db).run_command(doc! { "ping": 1 }),
        )
        .await
        .map_err(|_| {
            AppError::new(
                ErrorCode::Timeout,
                format!("连接 MongoDB 超过 {} 秒未响应", CONNECT_TIMEOUT.as_secs()),
            )
        })?
        .map_err(|err| map_mongo_error("连接或认证 MongoDB 失败", err))?;

        // 尝试读取版本号；单库最小权限账号可能没有 `buildInfo` 权限（code 13），此时忽略版本继续连接，
        // 只有真正的认证或网络错误才阻断连接。
        let version = match tokio::time::timeout(
            CONNECT_TIMEOUT,
            client
                .database(ping_db)
                .run_command(doc! { "buildInfo": 1 }),
        )
        .await
        {
            Ok(Ok(info)) => info
                .get_str("version")
                .ok()
                .map(str::to_string)
                .unwrap_or_default(),
            Ok(Err(err)) => {
                if !is_unauthorized_error(&err) {
                    let mapped = map_mongo_error("读取 MongoDB 服务器信息失败", err);
                    if mapped.code == ErrorCode::Connection {
                        return Err(mapped);
                    }
                }
                String::new()
            }
            Err(_) => {
                return Err(AppError::new(
                    ErrorCode::Timeout,
                    "读取 MongoDB 服务器信息超时",
                ));
            }
        };

        // 确认无凭据连带 `--auth` 的实例在连接阶段就报错（`ping` 在 MongoDB 7 无认证时也可能返回 ok，
        // 但 `listCollections` 会返回 code 13 Unauthorized）。
        if user.is_empty() && password.is_empty() {
            let probe_db = if default_database.is_empty() {
                "test"
            } else {
                default_database.as_str()
            };
            if let Err(err) = tokio::time::timeout(
                CONNECT_TIMEOUT,
                client.database(probe_db).list_collection_names(),
            )
            .await
            .map_err(|_| AppError::new(ErrorCode::Timeout, "探测 MongoDB 权限超时"))?
            {
                if is_unauthorized_error(&err) {
                    return Err(AppError::new(
                        ErrorCode::Connection,
                        "MongoDB 需要认证：请填写用户名、密码与认证数据库（authSource）",
                    ));
                }
                let mapped = map_mongo_error("MongoDB 认证失败", err);
                if mapped.code == ErrorCode::Connection {
                    return Err(mapped);
                }
            }
        }

        let engine = if version.is_empty() {
            "MongoDB".to_string()
        } else {
            format!("MongoDB {version}")
        };

        Ok(Self {
            client,
            default_database,
            read_only,
            limits,
            engine,
            version,
            _link: link,
            _tls_bridge: tls_bridge,
        })
    }

    pub fn engine_label(&self) -> String {
        self.engine.clone()
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn op_timeout(&self) -> Duration {
        self.limits.statement_timeout
    }

    /// 列出可见数据库与基本总览；若账号无 `listDatabases` 集群权限则退回仅显示配置的默认库。
    pub async fn overview(&self) -> Result<MongoOverview, AppError> {
        let mut databases = Vec::new();
        match tokio::time::timeout(self.op_timeout(), self.client.list_databases()).await {
            Ok(Ok(specs)) => {
                for spec in specs {
                    let system = is_system_database(&spec.name);
                    databases.push(MongoDbInfo {
                        name: spec.name,
                        size_bytes: spec.size_on_disk,
                        empty: spec.empty,
                        system,
                    });
                }
            }
            Ok(Err(err)) => {
                // 单库最小权限账号没有集群级 `listDatabases` 权限（code 13）：回退到配置的默认库；
                // 真正的认证/网络错误或未配置默认库时直接上报。
                let unauthorized = is_unauthorized_error(&err);
                let mapped = map_mongo_error("列出 MongoDB 数据库失败", err);
                if !unauthorized || self.default_database.is_empty() {
                    return Err(mapped);
                }
                databases.push(MongoDbInfo {
                    name: self.default_database.clone(),
                    size_bytes: 0,
                    empty: false,
                    system: is_system_database(&self.default_database),
                });
            }
            Err(_) => {
                return Err(AppError::new(
                    ErrorCode::Timeout,
                    "列出 MongoDB 数据库超过等待上限",
                ));
            }
        }

        // 若配置了默认库且尚无数据尚未出现在 listDatabases 中，仍把它放到列表顶部方便新建集合
        if !self.default_database.is_empty()
            && !databases.iter().any(|d| d.name == self.default_database)
        {
            databases.insert(
                0,
                MongoDbInfo {
                    name: self.default_database.clone(),
                    size_bytes: 0,
                    empty: true,
                    system: is_system_database(&self.default_database),
                },
            );
        }

        // 用户库在前，系统库（admin/local/config）在后，同类按名称排序
        databases.sort_by(|a, b| a.system.cmp(&b.system).then_with(|| a.name.cmp(&b.name)));

        let chosen_default = if !self.default_database.is_empty() {
            self.default_database.clone()
        } else {
            databases
                .iter()
                .find(|d| !d.system)
                .or_else(|| databases.first())
                .map(|d| d.name.clone())
                .unwrap_or_else(|| "test".to_string())
        };

        Ok(MongoOverview {
            engine: self.engine.clone(),
            version: self.version.clone(),
            default_database: chosen_default,
            databases,
            read_only: self.read_only,
        })
    }

    /// 快速统计指定数据库下的用户集合数量（仅一次 `listCollectionNames` RPC，供测试连接使用）。
    pub async fn count_collections(&self, database: &str) -> Result<u64, AppError> {
        crate::drivers::endpoint::check_mongo_db_name("数据库名", database)?;
        let names = tokio::time::timeout(
            self.op_timeout(),
            self.client.database(database).list_collection_names(),
        )
        .await
        .map_err(|_| AppError::new(ErrorCode::Timeout, "读取 MongoDB 集合列表超时"))?
        .map_err(|err| map_mongo_error("读取 MongoDB 集合列表失败", err))?;
        Ok(names
            .into_iter()
            .filter(|n| !n.starts_with("system."))
            .count() as u64)
    }

    /// 列出指定数据库下的全部用户集合与视图（自动过滤 `system.*`），并在总预算内有限并发估算文档数。
    pub async fn list_collections(
        &self,
        database: &str,
    ) -> Result<Vec<MongoCollectionInfo>, AppError> {
        crate::drivers::endpoint::check_mongo_db_name("数据库名", database)?;
        let db = self.client.database(database);
        let cursor = tokio::time::timeout(self.op_timeout(), db.list_collections())
            .await
            .map_err(|_| AppError::new(ErrorCode::Timeout, "读取 MongoDB 集合列表超时"))?
            .map_err(|err| map_mongo_error("读取 MongoDB 集合列表失败", err))?;
        let specs: Vec<_> = tokio::time::timeout(self.op_timeout(), cursor.try_collect())
            .await
            .map_err(|_| AppError::new(ErrorCode::Timeout, "读取 MongoDB 集合列表超时"))?
            .map_err(|err| map_mongo_error("读取 MongoDB 集合列表失败", err))?;

        let items: Vec<(String, String)> = specs
            .into_iter()
            .filter(|spec| !spec.name.starts_with("system."))
            .map(|spec| {
                let kind = match spec.collection_type {
                    mongodb::results::CollectionType::View => "view",
                    mongodb::results::CollectionType::Timeseries => "timeseries",
                    _ => "collection",
                }
                .to_string();
                (spec.name, kind)
            })
            .collect();

        // 在单个 `op_timeout()` 总预算内最多 8 并发估算文档数，防止大量集合通过 SSH 串行超时
        let counted = tokio::time::timeout(
            self.op_timeout(),
            stream::iter(items.iter().cloned())
                .map(|(name, kind)| {
                    let db_ref = db.clone();
                    async move {
                        let estimated_count = if kind == "view" {
                            0
                        } else {
                            tokio::time::timeout(
                                Duration::from_secs(2),
                                db_ref
                                    .collection::<Document>(&name)
                                    .estimated_document_count(),
                            )
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .unwrap_or(0)
                        };
                        MongoCollectionInfo {
                            name,
                            kind,
                            estimated_count,
                        }
                    }
                })
                .buffer_unordered(8)
                .collect::<Vec<_>>(),
        )
        .await;

        let mut out = match counted {
            Ok(list) => list,
            Err(_) => items
                .into_iter()
                .map(|(name, kind)| MongoCollectionInfo {
                    name,
                    kind,
                    estimated_count: 0,
                })
                .collect(),
        };
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// 统计单个集合中匹配筛选条件的精确文档数（供安全闸门评估影响文档数）。
    pub async fn count_documents(
        &self,
        database: &str,
        collection: &str,
        filter: Document,
    ) -> Result<u64, AppError> {
        validate_read_target(database, collection)?;
        let coll = self
            .client
            .database(database)
            .collection::<Document>(collection);
        let timeout = self.op_timeout();
        let req = coll.count_documents(filter).max_time(timeout);
        tokio::time::timeout(timeout.saturating_add(Duration::from_secs(2)), req)
            .await
            .map_err(|_| AppError::new(ErrorCode::Timeout, "统计 MongoDB 文档数超时"))?
            .map_err(|err| map_mongo_error("统计 MongoDB 文档数失败", err))
    }

    /// 分页查询集合文档：支持 Relaxed/Canonical Extended JSON 筛选与排序，严格拦截 `$where`/`$function`。
    pub async fn find_documents(&self, req: &MongoFindRequest) -> Result<MongoFindPage, AppError> {
        validate_read_target(&req.database, &req.collection)?;
        let filter =
            parse_json_document(&req.filter_json, "筛选条件", MAX_FILTER_JSON_BYTES, true)?;
        let sort = parse_json_document(&req.sort_json, "排序条件", MAX_FILTER_JSON_BYTES, true)?;
        let page_size = if req.page_size == 0 {
            50
        } else {
            req.page_size.clamp(1, MAX_FIND_PAGE_SIZE)
        };
        let skip = req.page.saturating_mul(page_size);
        let timeout = self.op_timeout();
        let started = Instant::now();

        let coll = self
            .client
            .database(&req.database)
            .collection::<Document>(&req.collection);

        let total = if filter.is_empty() {
            tokio::time::timeout(timeout, coll.estimated_document_count().max_time(timeout))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(0)
        } else {
            tokio::time::timeout(
                timeout.saturating_add(Duration::from_secs(2)),
                coll.count_documents(filter.clone()).max_time(timeout),
            )
            .await
            .map_err(|_| AppError::new(ErrorCode::Timeout, "统计匹配文档数超时"))?
            .map_err(|err| map_mongo_error("统计匹配文档数失败", err))?
        };

        let mut find_action = coll
            .find(filter)
            .skip(skip)
            .limit(i64::try_from(page_size.saturating_add(1)).unwrap_or(201))
            .max_time(timeout);
        if !sort.is_empty() {
            find_action = find_action.sort(sort);
        }

        let cursor =
            tokio::time::timeout(timeout.saturating_add(Duration::from_secs(2)), find_action)
                .await
                .map_err(|_| AppError::new(ErrorCode::Timeout, "查询 MongoDB 文档超时"))?
                .map_err(|err| map_mongo_error("查询 MongoDB 文档失败", err))?;

        let mut raw_docs: Vec<Document> = tokio::time::timeout(
            timeout.saturating_add(Duration::from_secs(2)),
            cursor.try_collect(),
        )
        .await
        .map_err(|_| AppError::new(ErrorCode::Timeout, "读取 MongoDB 查询结果超时"))?
        .map_err(|err| map_mongo_error("读取 MongoDB 查询结果失败", err))?;

        let has_more = (raw_docs.len() as u64) > page_size;
        if has_more {
            raw_docs.truncate(page_size as usize);
        }
        let effective_total = total.max(skip.saturating_add(raw_docs.len() as u64));
        let documents = raw_docs.into_iter().map(doc_to_item).collect();
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        Ok(MongoFindPage {
            documents,
            total: effective_total,
            page: req.page,
            page_size,
            has_more,
            elapsed_ms,
        })
    }

    /// 列出集合上的全部索引定义（只读）。
    pub async fn collection_indexes(
        &self,
        database: &str,
        collection: &str,
    ) -> Result<Vec<MongoIndexInfo>, AppError> {
        validate_read_target(database, collection)?;
        let timeout = self.op_timeout();
        let coll = self
            .client
            .database(database)
            .collection::<Document>(collection);
        let cursor = tokio::time::timeout(timeout, coll.list_indexes().max_time(timeout))
            .await
            .map_err(|_| AppError::new(ErrorCode::Timeout, "读取 MongoDB 索引超时"))?
            .map_err(|err| map_mongo_error("读取 MongoDB 索引失败", err))?;
        let models: Vec<_> = tokio::time::timeout(timeout, cursor.try_collect())
            .await
            .map_err(|_| AppError::new(ErrorCode::Timeout, "读取 MongoDB 索引超时"))?
            .map_err(|err| map_mongo_error("读取 MongoDB 索引失败", err))?;

        let mut out = Vec::with_capacity(models.len());
        for model in models {
            let name = model
                .options
                .as_ref()
                .and_then(|o| o.name.clone())
                .unwrap_or_else(|| "(未命名)".to_string());
            let unique = model
                .options
                .as_ref()
                .and_then(|o| o.unique)
                .unwrap_or(false);
            let sparse = model
                .options
                .as_ref()
                .and_then(|o| o.sparse)
                .unwrap_or(false);
            let keys_val = Bson::Document(model.keys).into_relaxed_extjson();
            let keys_json = serde_json::to_string(&keys_val).unwrap_or_else(|_| "{}".to_string());
            out.push(MongoIndexInfo {
                name,
                keys_json,
                unique,
                sparse,
            });
        }
        Ok(out)
    }

    /// 执行已判定为 L0 只读的聚合管道（驱动层再次用 `classify_pipeline` 双重校验，绝不放行 `$out`/`$merge`）。
    pub async fn aggregate_readonly(
        &self,
        req: &MongoAggregateRequest,
    ) -> Result<MongoAggregateResult, AppError> {
        let mut pipeline =
            match classify_pipeline(&req.database, &req.collection, &req.pipeline_json) {
                PipelineClass::ReadOnly(docs) => docs,
                PipelineClass::Blocked(reason) => {
                    return Err(AppError::new(ErrorCode::Blocked, reason));
                }
                PipelineClass::Write(_) => {
                    return Err(AppError::new(
                        ErrorCode::Blocked,
                        "只读聚合通道不接受含 `$out` / `$merge` 的写入管道，必须经过安全闸门确认",
                    ));
                }
            };
        let cap = req.limit.unwrap_or(200).clamp(1, MAX_AGGREGATE_DOCS);
        // 末尾追加上限 + 1 截断，防止百万结果把桌面端内存打爆，同时准确判断 truncated
        pipeline.push(doc! { "$limit": i64::try_from(cap + 1).unwrap_or(1001) });

        let timeout = self.op_timeout();
        let started = Instant::now();
        let coll = self
            .client
            .database(&req.database)
            .collection::<Document>(&req.collection);
        let cursor = tokio::time::timeout(
            timeout.saturating_add(Duration::from_secs(2)),
            coll.aggregate(pipeline).max_time(timeout),
        )
        .await
        .map_err(|_| AppError::new(ErrorCode::Timeout, "MongoDB 聚合管道执行超时"))?
        .map_err(|err| map_mongo_error("MongoDB 聚合管道执行失败", err))?;

        let mut docs: Vec<Document> = tokio::time::timeout(
            timeout.saturating_add(Duration::from_secs(2)),
            cursor.try_collect(),
        )
        .await
        .map_err(|_| AppError::new(ErrorCode::Timeout, "读取 MongoDB 聚合结果超时"))?
        .map_err(|err| map_mongo_error("读取 MongoDB 聚合结果失败", err))?;

        let truncated = (docs.len() as u64) > cap;
        if truncated {
            docs.truncate(cap as usize);
        }
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(MongoAggregateResult {
            documents: docs.into_iter().map(doc_to_item).collect(),
            truncated,
            elapsed_ms,
        })
    }

    /// 供安全闸门确认后执行的受保护写入原语。只读连接在驱动层再次硬拒绝（双保险）。
    pub async fn exec_guarded_write(
        &self,
        op: &CompiledMongoOp,
    ) -> Result<(String, u64), AppError> {
        if self.read_only {
            return Err(AppError::new(
                ErrorCode::Blocked,
                "这是一个只读连接：MongoDB 驱动层已拒绝写入操作",
            ));
        }
        let timeout = self.op_timeout();
        match op {
            CompiledMongoOp::InsertOne {
                database,
                collection,
                document,
            } => {
                let coll = self
                    .client
                    .database(database)
                    .collection::<Document>(collection);
                let res = run_write_timed(timeout, coll.insert_one(document.clone())).await?;
                let id_str = format_bson_brief(&res.inserted_id);
                Ok((format!("已插入 1 条文档（_id = {id_str}）"), 1))
            }
            CompiledMongoOp::ReplaceOne {
                database,
                collection,
                id,
                replacement,
            } => {
                let coll = self
                    .client
                    .database(database)
                    .collection::<Document>(collection);
                // 显式使用 `$eq` 字面等值匹配，杜绝恶意构造的文档 `_id` 触发查询操作符注入
                let res = run_write_timed(
                    timeout,
                    coll.replace_one(doc! { "_id": { "$eq": id.clone() } }, replacement.clone()),
                )
                .await?;
                if res.matched_count == 0 {
                    return Err(AppError::new(
                        ErrorCode::NotFound,
                        "未找到目标文档（可能已被其他连接删除），没有改动任何数据",
                    ));
                }
                Ok((
                    format!(
                        "已匹配 {} 条、更新 {} 条文档",
                        res.matched_count, res.modified_count
                    ),
                    res.matched_count,
                ))
            }
            CompiledMongoOp::DeleteOne {
                database,
                collection,
                id,
            } => {
                let coll = self
                    .client
                    .database(database)
                    .collection::<Document>(collection);
                // 显式使用 `$eq` 字面等值匹配，杜绝恶意构造的文档 `_id` 触发查询操作符注入
                let res = run_write_timed(
                    timeout,
                    coll.delete_one(doc! { "_id": { "$eq": id.clone() } }),
                )
                .await?;
                if res.deleted_count == 0 {
                    return Err(AppError::new(
                        ErrorCode::NotFound,
                        "未找到目标文档（可能已被其他连接删除），没有删除任何数据",
                    ));
                }
                Ok((
                    format!("已删除 {} 条文档", res.deleted_count),
                    res.deleted_count,
                ))
            }
            CompiledMongoOp::DeleteMany {
                database,
                collection,
                filter,
            } => {
                let coll = self
                    .client
                    .database(database)
                    .collection::<Document>(collection);
                let res = run_write_timed(timeout, coll.delete_many(filter.clone())).await?;
                Ok((
                    format!("已批量删除 {} 条文档", res.deleted_count),
                    res.deleted_count,
                ))
            }
            CompiledMongoOp::CreateCollection {
                database,
                collection,
            } => {
                let db = self.client.database(database);
                run_write_timed(timeout, db.create_collection(collection)).await?;
                Ok((format!("已新建集合 {database}.{collection}"), 1))
            }
            CompiledMongoOp::DropCollection {
                database,
                collection,
            } => {
                let coll = self
                    .client
                    .database(database)
                    .collection::<Document>(collection);
                run_write_timed(timeout, coll.drop()).await?;
                Ok((format!("已删除集合 {database}.{collection}"), 1))
            }
            CompiledMongoOp::AggregateWrite {
                database,
                collection,
                pipeline,
                output_target,
            } => {
                let coll = self
                    .client
                    .database(database)
                    .collection::<Document>(collection);
                let cursor =
                    run_write_timed(timeout, coll.aggregate(pipeline.clone()).max_time(timeout))
                        .await?;
                let _: Vec<Document> = run_write_timed(timeout, cursor.try_collect()).await?;
                Ok((format!("聚合写入已完成，输出目标：{output_target}"), 1))
            }
        }
    }
}

async fn run_write_timed<T, F>(timeout: Duration, fut: F) -> Result<T, AppError>
where
    F: std::future::IntoFuture<Output = mongodb::error::Result<T>>,
{
    match tokio::time::timeout(timeout.saturating_add(Duration::from_secs(2)), fut).await {
        Ok(Ok(val)) => Ok(val),
        Ok(Err(err)) => {
            use mongodb::error::{ErrorKind, WriteFailure};
            // 连接断开、连接池清理、写关注超时（WriteConcernError，主节点可能已提交）或服务端 MaxTimeMS 超时
            // 均可能发生在服务端已接收/应用写请求之后，需报告 outcome = "unknown" 而非确定失败。
            let network_uncertain = matches!(
                err.kind.as_ref(),
                ErrorKind::Io(_)
                    | ErrorKind::ConnectionPoolCleared { .. }
                    | ErrorKind::Command(mongodb::error::CommandError { code: 50, .. })
                    | ErrorKind::Write(WriteFailure::WriteConcernError(_))
                    | ErrorKind::Write(WriteFailure::WriteError(mongodb::error::WriteError {
                        code: 50,
                        ..
                    }))
            );
            let mapped = map_mongo_error("执行 MongoDB 写入失败", err);
            if network_uncertain {
                Err(uncertain_mongo_write(mapped))
            } else {
                Err(mapped)
            }
        }
        Err(_) => Err(uncertain_mongo_write(AppError::new(
            ErrorCode::Timeout,
            format!("MongoDB 写操作超过 {} 秒未返回", timeout.as_secs()),
        ))),
    }
}

fn uncertain_mongo_write(error: AppError) -> AppError {
    AppError::with_details(
        error.code,
        format!(
            "{}。这是在发送写操作的过程中发生的，该变更是否已在 MongoDB 服务端生效无法确认，请刷新核对文档状态后再决定是否重做",
            error.message
        ),
        serde_json::json!({ "outcome": "unknown" }),
    )
}

fn is_unauthorized_error(err: &mongodb::error::Error) -> bool {
    matches!(
        err.kind.as_ref(),
        mongodb::error::ErrorKind::Command(cmd) if cmd.code == 13
    )
}

fn map_mongo_error(context: &str, err: mongodb::error::Error) -> AppError {
    use mongodb::error::ErrorKind;
    let raw = err.to_string();
    match err.kind.as_ref() {
        ErrorKind::Authentication { .. } => AppError::new(
            ErrorCode::Connection,
            "MongoDB 认证失败：用户名、密码或认证数据库（authSource）不正确",
        ),
        ErrorKind::Command(cmd_err) => match cmd_err.code {
            13 => AppError::new(
                ErrorCode::Database,
                format!("MongoDB 权限不足（code 13）：{}", cmd_err.message),
            ),
            18 => AppError::new(
                ErrorCode::Connection,
                "MongoDB 认证失败：用户名、密码或认证数据库（authSource）不正确",
            ),
            48 => AppError::new(
                ErrorCode::Conflict,
                format!("集合已存在：{}", cmd_err.message),
            ),
            50 => AppError::new(
                ErrorCode::Timeout,
                format!("MongoDB 操作超过服务端时间上限：{}", cmd_err.message),
            ),
            11000 => AppError::new(
                ErrorCode::Conflict,
                format!("唯一键或 `_id` 冲突：{}", cmd_err.message),
            ),
            _ => AppError::new(
                ErrorCode::Database,
                format!("{context}：{}（code {}）", cmd_err.message, cmd_err.code),
            ),
        },
        ErrorKind::Write(mongodb::error::WriteFailure::WriteError(we)) if we.code == 11000 => {
            AppError::new(
                ErrorCode::Conflict,
                format!("唯一键或 `_id` 冲突：{}", we.message),
            )
        }
        ErrorKind::Io(_)
        | ErrorKind::ServerSelection { .. }
        | ErrorKind::ConnectionPoolCleared { .. } => AppError::with_details(
            ErrorCode::Connection,
            format!("{context}：无法与 MongoDB 服务器通信"),
            serde_json::json!({ "reason": raw }),
        ),
        _ => AppError::new(ErrorCode::Database, format!("{context}：{raw}")),
    }
}

fn doc_to_item(doc: Document) -> MongoDocItem {
    let (id_json, id_display) = match doc.get("_id") {
        Some(id_bson) => {
            let canonical = id_bson.clone().into_canonical_extjson();
            let id_json = serde_json::to_string(&canonical).ok();
            let id_display = format_bson_brief(id_bson);
            (id_json, id_display)
        }
        None => (None, "(无 _id)".to_string()),
    };
    let edit_val = bson_to_lossless_edit_json(&Bson::Document(doc.clone()));
    let edit_json = serde_json::to_string_pretty(&edit_val).unwrap_or_else(|_| "{}".to_string());
    let relaxed = Bson::Document(doc).into_relaxed_extjson();
    let json = serde_json::to_string_pretty(&relaxed).unwrap_or_else(|_| "{}".to_string());
    let compact = serde_json::to_string(&relaxed).unwrap_or_else(|_| "{}".to_string());
    let mut preview = String::new();
    for (i, ch) in compact.chars().enumerate() {
        if i >= MAX_DOC_PREVIEW_CHARS {
            preview.push('…');
            break;
        }
        preview.push(ch);
    }
    MongoDocItem {
        id_json,
        id_display,
        json,
        edit_json,
        preview,
    }
}

fn format_bson_brief(val: &Bson) -> String {
    match val {
        Bson::ObjectId(oid) => oid.to_hex(),
        Bson::String(s) => s.clone(),
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        Bson::Double(n) => n.to_string(),
        other => {
            let j = other.clone().into_relaxed_extjson();
            serde_json::to_string(&j).unwrap_or_else(|_| other.to_string())
        }
    }
}
