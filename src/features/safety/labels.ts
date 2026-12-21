import type { ChangeStatus, Proposal, SafetyLevel, WriteSource } from "@/lib/types";

/** 安全闸门里各种枚举的中文名与配色。界面各处共用，免得同一个等级两种叫法。 */

export const LEVEL_LABEL: Readonly<Record<SafetyLevel, string>> = {
  l0: "只读",
  l1: "低风险",
  l2: "高风险",
  l3: "灾难性",
};

export const LEVEL_BADGE: Readonly<Record<SafetyLevel, string>> = {
  l0: "bg-neutral-500/10 text-neutral-700 dark:text-neutral-300",
  l1: "bg-green-500/15 text-green-800 dark:text-green-300",
  l2: "bg-amber-500/15 text-amber-800 dark:text-amber-300",
  l3: "bg-red-500/15 text-red-800 dark:text-red-300",
};

export const SOURCE_LABEL: Readonly<Record<WriteSource, string>> = {
  grid_edit: "网格编辑",
  editor: "SQL 编辑器",
  ai: "AI 助手",
  import: "导入",
  generate: "数据生成器",
  undo: "撤销",
  restore: "恢复",
  schema: "结构对比",
  object: "对象管理",
  copy: "跨库复制",
  redis: "Redis",
  mongo: "MongoDB",
};

export const STATUS_LABEL: Readonly<Record<ChangeStatus, string>> = {
  prepared: "进行中",
  committed: "已提交",
  failed: "已回滚",
  unknown: "结果未知",
  undone: "已撤销",
};

/** 一次写操作的类别（后端的 `kind`）。 */
export const KIND_LABEL: Readonly<Record<string, string>> = {
  update: "修改",
  insert: "新增",
  delete: "删除",
  ddl: "结构变更",
  admin: "管理操作",
  restore: "快照恢复",
  mixed: "混合写入",
};

export const kindLabel = (kind: string): string => KIND_LABEL[kind] ?? "写入";

/** 后端要用户输入的确认短语：优先用后端给出的 confirmationPhrase，缺省时按确认类型回退。 */
export function expectedPhrase(proposal: Proposal): string | null {
  if (proposal.confirmation === "none") return null;
  if (proposal.confirmationPhrase) return proposal.confirmationPhrase;
  switch (proposal.confirmation) {
    case "table_name":
      return shortName(proposal.target ?? proposal.tables[0] ?? "");
    case "database_name":
      return proposal.databaseName;
    default:
      return null;
  }
}

/** 对象名可能带着库或模式（`shop.users`、`public.calc(a integer)`），界面上的短名字。 */
export const shortName = (name: string): string => {
  const paren = name.indexOf("(");
  const head = paren >= 0 ? name.slice(0, paren) : name;
  const tail = paren >= 0 ? name.slice(paren) : "";
  return `${head.split(".").at(-1) ?? head}${tail}`;
};

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

/** `2026-12-17 14:03:09` 这样的本地时间。 */
export function formatTime(millis: number): string {
  const two = (value: number) => String(value).padStart(2, "0");
  const time = new Date(millis);
  return `${time.getFullYear()}-${two(time.getMonth() + 1)}-${two(time.getDate())} ${two(time.getHours())}:${two(time.getMinutes())}:${two(time.getSeconds())}`;
}
