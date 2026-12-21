//! SQL 编辑器与数据导出在后端这一侧的东西：本地存储（查询历史、草稿、片段、收藏）与只读导出（结果集与整表流式导出）。
//!
//! 这里不执行任何写库 SQL：编辑器执行语句只走 `safety_run_sql`。

pub mod export;
pub mod store;
pub mod xlsx;

pub use export::{
    export_raw_rows_to_file, export_table_streaming, ExportReport, ExportRequest,
    TableExportRequest,
};
pub use store::{
    Draft, EditorStore, Favorite, FavoriteInput, HistoryDraft, HistoryEntry, Snippet, SnippetInput,
};
