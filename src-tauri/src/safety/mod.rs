//! 安全闸门：所有写操作的唯一入口。
//!
//! - [`audit`]：本地审计库 `harbor.db`（历史、撤销所需的镜像、回收站、快照登记）；
//! - [`snapshot`]：整表快照文件；
//! - [`plan`]：把一次写操作翻译成受保护的事务计划（纯计算，逐步可测）；
//! - [`service`]：策略与流程——提议、确认、留底、执行、撤销、恢复、清理。
//!
//! 语句的解析、分类与分级在 [`crate::sql`]；计划怎么在一个事务里逐步执行由 [`crate::drivers::guard`] 保证。

pub mod audit;
pub mod load;
pub mod plan;
pub mod service;
pub mod snapshot;

pub use service::SafetyService;
