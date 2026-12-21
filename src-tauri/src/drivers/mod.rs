//! 数据库驱动层。
//!
//! 驱动只提供"执行原语"，不知道调用者是谁；策略（谁能写、写之前做什么保护）属于 `safety`（P3）。
//!
//! 接口是异步的：服务型数据库（MySQL、PostgreSQL）的驱动在网络上下工夫，SQLite 的同步调用
//! 由它自己挪到阻塞线程池里。所有驱动都跑在应用唯一的 tokio 运行时（Tauri 自带的那个）上。

pub mod csv;
pub mod endpoint;
#[cfg(test)]
pub(crate) mod fixture;
pub mod grid;
pub mod guard;
pub mod mongo;
pub mod mssql;
pub mod mysql;
pub(crate) mod net;
pub mod postgres;
pub mod redis;
pub(crate) mod session;
pub mod sqlite;
pub mod value;

pub use guard::{Captured, GuardHook, ImageTable, RawRows, RowImage, TxPlan};
/// PostgreSQL 上一个值以文本绑定时的写法（撤销脚本展示用）。
pub(crate) use postgres::param_text as pg_param_text;
pub use value::{
    BuiltStatement, CellKind, CellUpdate, ColumnExtras, ColumnMeta, DbCell, DbObject, DbValue,
    Dialect, FilterOp, ForeignKey, GridRow, ObjectKind, PageCursor, ResultSet, RowUpdate,
    SchemaEntry, StatementKind, TableChangeset, TableColumn, TableIndex, TableQuery,
    TableStructure, MAX_PAGE_SIZE, MAX_STATEMENTS_PER_CHANGESET,
};
/// 网格变更集里的行类型：产品代码只经 `TableChangeset` 用到它们，这里给测试直接构造。
#[cfg(test)]
pub use value::{RowDelete, RowInsert};

use std::{sync::Arc, time::Duration};

use crate::error::AppError;

pub type DriverResult<T> = Result<T, AppError>;

/// 一条连接上的时间上限。三种数据库都按它设置，取值来自安全阈值（设置页可调，连接可以单独覆盖）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionLimits {
    /// 单条语句允许执行的时间。超过即中止，不让一条失控的查询把连接一直占着。
    pub statement_timeout: Duration,
    /// 等待锁的时间：别的连接占着行锁或表锁时，最多等这么久就报错。
    pub lock_timeout: Duration,
}

impl Default for SessionLimits {
    fn default() -> Self {
        Self {
            statement_timeout: endpoint::STATEMENT_TIMEOUT,
            lock_timeout: endpoint::LOCK_TIMEOUT,
        }
    }
}

impl SessionLimits {
    /// MySQL / MariaDB 的锁超时按整秒计，向上取整且最短 1 秒：服务器会把小数部分直接舍去，
    /// 向下取整的话实际等待会比设置的短。
    pub fn lock_timeout_secs(&self) -> u64 {
        let millis = u64::try_from(self.lock_timeout.as_millis()).unwrap_or(u64::MAX);
        millis.div_ceil(1_000).max(1)
    }
}

/// 画图只需列与关系，不读取默认值、索引定义和编辑定位信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagramColumn {
    pub name: String,
    pub declared_type: String,
    pub nullable: bool,
    pub primary_key: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiagramTable {
    pub columns: Vec<DiagramColumn>,
    pub foreign_keys: Vec<ForeignKey>,
}

pub type DiagramTables = std::collections::HashMap<String, DiagramTable>;

#[async_trait::async_trait]
pub trait DbDriver: Send + Sync {
    /// 人类可读的引擎标识，例如 `SQLite 3.50.4`、`PostgreSQL 16.4`。
    fn engine_label(&self) -> String;

    async fn list_objects(&self) -> DriverResult<Vec<DbObject>>;

    /// 全部表与视图的列名，一次取回：SQL 编辑器按它做补全。只读，不改任何东西。
    async fn completion_schema(&self) -> DriverResult<Vec<SchemaEntry>>;

    /// 不带库名 / 模式名的表名默认落在哪个库 / 模式里，补全按它判断 `FROM cus` 该补哪张表：
    /// MySQL / MariaDB 是当前库，PostgreSQL 是 `search_path` 上第一个存在的模式，由数据库自己说了算。
    /// SQLite 没有这一层，是 `None`。
    async fn default_schema(&self) -> DriverResult<Option<String>> {
        Ok(None)
    }

    async fn table_structure(&self, table: &str) -> DriverResult<TableStructure>;

    /// 已由对象清单筛选过的同一范围内的表，名称与对象树一致。
    async fn diagram_tables(&self, names: &[String]) -> DriverResult<DiagramTables>;

    async fn object_ddl(&self, object: &DbObject) -> DriverResult<String>;

    async fn query(&self, query: &TableQuery) -> DriverResult<ResultSet>;

    /// 把结构化的网格编辑变成带参数的语句。预览和执行都从这里出，保证用户看到的就是要执行的。
    async fn build_changes(&self, changes: &TableChangeset) -> DriverResult<Vec<BuiltStatement>>;

    // ---- 安全闸门用的原语（P3）。策略在 `safety`，这里只管执行。----

    /// 这条连接说的是哪种 SQL。
    fn dialect(&self) -> Dialect;

    /// 当前数据库的名字（SQLite 是文件名）。最高风险的写操作要求用户输入它来确认。
    async fn database_name(&self) -> DriverResult<String>;

    /// 一张表的镜像描述：怎么读它的行、怎么定位一行。
    async fn image_table(&self, table: &str) -> DriverResult<ImageTable>;

    /// 按计划执行一次受保护的事务（见 [`guard`]）：第一条写语句之前先把读到的镜像交给 `hook` 落盘，
    /// 落盘失败、任何一步与期望不符，都整体回滚。
    async fn guarded_write(&self, plan: Arc<TxPlan>, hook: GuardHook) -> DriverResult<Captured>;

    /// 执行一条已经判定为只读的语句。语句在数据库强制的只读事务里执行；
    /// `wrap` 为真时外面再包一层行数上限，否则只靠读到上限后停止。
    async fn read_raw(
        &self,
        sql: &str,
        params: &[DbValue],
        limit: u64,
        wrap: bool,
    ) -> DriverResult<RawRows>;

    /// 逐批读出一张表的全部可见列（整表快照用），返回行数。`sink` 报错即停止。
    async fn snapshot_rows(
        &self,
        table: &ImageTable,
        sink: &mut (dyn FnMut(Vec<RowImage>) -> DriverResult<()> + Send),
    ) -> DriverResult<u64>;

    /// 逐批读出一张表的全部可见列并通过异步有界通道送出（整表流式导出用，不阻塞 Tokio worker）。
    async fn stream_table(
        &self,
        table: &ImageTable,
        tx: tokio::sync::mpsc::Sender<Vec<RowImage>>,
    ) -> DriverResult<u64>;

    /// 仅供通过只读审查的单条查询使用，操作完成后销毁专用连接。
    async fn stream_csv(&self, sql: String, sink: csv::CsvSink) -> DriverResult<()>;
}

/// 把标识符包成 SQL 标准的双引号形式，内部的双引号写成两个。
pub fn quote_ident(name: &str) -> String {
    Dialect::Sqlite.quote_ident(name)
}
