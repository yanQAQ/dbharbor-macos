//! Tauri command：只做参数校验和转发，不写业务逻辑。
//!
//! `generate_handler!` 需要命令函数所在的完整模块路径（宏生成的隐藏项不会随 `pub use` 重导出），
//! 所以这里保持 `pub mod`，在 `lib.rs` 里写 `commands::<模块>::<函数>`。

pub mod ai;
pub mod alter;
pub mod app;
pub mod backup;
pub mod chat;
pub mod connections;
pub mod copy;
pub mod database;
pub mod editor;
pub mod files;
pub mod generate;
pub mod import;
pub mod jobs;
pub mod mongo;
pub mod objects;
pub mod redis;
pub mod safety;
