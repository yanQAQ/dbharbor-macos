import type { AiAction, ToolStatus } from "@/lib/types";

/** 工具名 → 给人看的说法。模型报了不认识的工具名时原样显示，看得出它想干什么。 */
export const TOOL_LABEL: Readonly<Record<string, string>> = {
  list_tables: "列出表",
  get_table_schema: "查看表结构",
  get_table_row_count: "统计行数",
  run_readonly_sql: "只读查询",
  explain_sql: "查看执行计划",
  get_sample_rows: "读取示例数据",
  propose_sql_change: "提议写操作",
};

/**
 * 会碰到数据库里数据的工具。后端为它们的每一次调用记审计（`harbor.db` 的 `ai_events`）；
 * 只看结构的两个不碰数据，不记。
 */
export const TOUCHES_DATA: ReadonlySet<string> = new Set([
  "run_readonly_sql",
  "explain_sql",
  "get_table_row_count",
  "get_sample_rows",
  "propose_sql_change",
]);

export const TOOL_STATUS_LABEL: Readonly<Record<ToolStatus | "running", string>> = {
  running: "执行中",
  done: "完成",
  refused: "没有执行",
  declined: "用户没有执行",
  failed: "执行出错",
};

/** safety::audit::AiAction：AI 助手做过的一件事。变更历史页用。 */
export const AI_ACTION_LABEL: Readonly<Record<AiAction, string>> = {
  read: "查询",
  explain: "执行计划",
  count: "统计行数",
  sample: "示例数据",
  blocked: "被拦下",
  sample_off: "示例数据未允许",
  proposed: "提议写入",
  confirmed: "已执行",
  declined: "已拒绝",
  failed: "执行失败",
  expired: "提议过期",
};

export const toolLabel = (name: string): string => TOOL_LABEL[name] ?? name;
