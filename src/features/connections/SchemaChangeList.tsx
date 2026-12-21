import { ArrowRight } from "@/components/ui/icons";
import type { SchemaChange } from "@/lib/types";
import { cn } from "@/lib/cn";

const KIND_LABEL: Readonly<Record<SchemaChange["kind"], string>> = {
  add: "加上",
  remove: "去掉",
  modify: "修改",
};
const OBJECT_LABEL: Readonly<Record<SchemaChange["object"], string>> = {
  column: "列",
  index: "索引",
  foreignKey: "外键",
};

/**
 * 一批结构改动，逐处列出来：做什么、从什么样改成什么样、将要执行的语句（拼不出来的写原因）。
 * Schema 对比和改表对话框共用：两边对"数据库做不做得到"是同一套说法（后端的 schema 模块）。
 */
export function SchemaChangeList({ changes }: { changes: readonly SchemaChange[] }) {
  return (
    <ul className="flex flex-col divide-y divide-neutral-200 dark:divide-neutral-800">
      {changes.map((change, index) => (
        <li
          key={`${change.object}-${change.kind}-${change.name}-${index}`}
          className="flex flex-col gap-1 py-2 first:pt-0 last:pb-0"
          data-schema-change={change.statement ? "statement" : "unsupported"}
        >
          <div className="flex flex-wrap items-center gap-2 text-[13px]">
            <span
              className={cn(
                "rounded border px-1.5 text-[11px] leading-4",
                change.kind === "remove"
                  ? "border-red-200 text-red-700 dark:border-red-900/60 dark:text-red-300"
                  : change.kind === "add"
                    ? "border-emerald-200 text-emerald-700 dark:border-emerald-900/60 dark:text-emerald-300"
                    : "border-amber-200 text-amber-700 dark:border-amber-900/60 dark:text-amber-300",
              )}
            >
              {KIND_LABEL[change.kind]}
            </span>
            <span className="text-neutral-500 dark:text-neutral-400">
              {OBJECT_LABEL[change.object]}
            </span>
            <span className="font-mono">{change.name}</span>
          </div>
          <div className="grid grid-cols-[1fr_auto_1fr] items-start gap-2 text-xs text-neutral-600 dark:text-neutral-400">
            <span className="break-all">{change.source || "—"}</span>
            <ArrowRight className="mt-0.5 h-3 w-3 shrink-0" aria-hidden />
            <span className="break-all">{change.target || "—"}</span>
          </div>
          {change.statement ? (
            <code className="block overflow-x-auto whitespace-pre rounded bg-neutral-100 px-2 py-1 font-mono text-xs dark:bg-neutral-800/60">
              {change.statement}
            </code>
          ) : (
            <span className="text-xs text-neutral-500 dark:text-neutral-400">
              不生成语句：{change.note}
            </span>
          )}
          {change.statement && change.note && (
            <span className="text-xs text-amber-700 dark:text-amber-300">{change.note}</span>
          )}
        </li>
      ))}
    </ul>
  );
}
