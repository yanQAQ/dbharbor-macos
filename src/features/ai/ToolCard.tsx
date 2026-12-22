import { memo, useState, type ReactNode } from "react";
import {
  ChevronDown,
  ChevronRight,
  Download,
  ExternalLink,
  LoaderCircle,
  ShieldCheck,
} from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { ExportDialog } from "@/features/editor/ExportDialog";
import { ResultGrid } from "@/features/editor/ResultGrid";
import { undoChange } from "@/features/safety/undo";
import { useEditorStore } from "@/stores/editor";
import { useUiStore } from "@/stores/ui";
import { cn } from "@/lib/cn";
import type { ToolArguments, ToolOutcome, ToolStatus } from "@/lib/types";
import { TOUCHES_DATA, TOOL_STATUS_LABEL, toolLabel } from "./labels";

/** 一次工具调用的卡片：调了什么、结局如何、带回的结果。落盘的消息只有一句摘要；
 * 正在跑的那一轮里有完整的结局（可能带着行数据，给人看）。 */
export const ToolCard = memo(function ToolCard({
  name,
  args,
  status,
  summary,
  outcome = null,
  reason = null,
  connectionId,
  onFollowUp,
}: {
  name: string;
  args: ToolArguments | null;
  status: ToolStatus | "running";
  summary?: string;
  outcome?: ToolOutcome | null;
  /** 工具名或参数不合法：为什么不执行。 */
  reason?: string | null;
  connectionId: string | null;
  onFollowUp?: (prompt: string) => void;
}) {
  const [expanded, setExpanded] = useState(false);
  const [exporting, setExporting] = useState(false);
  /** 这一次执行已经在卡片上撤销了：按钮收起来，不留一个点了会报错的按钮。 */
  const [undone, setUndone] = useState(false);
  const sql = args && "sql" in args ? args.sql : null;
  const target =
    args && "table" in args ? args.table : args && "schema" in args ? args.schema : null;
  const touches = TOUCHES_DATA.has(name);
  const refused = status === "refused" || status === "declined" || status === "failed";

  let body: ReactNode = null;
  if (status === "running") {
    body = (
      <p className="flex items-center gap-1.5 text-xs text-neutral-500 dark:text-neutral-400">
        <LoaderCircle className="h-3.5 w-3.5 animate-spin" aria-hidden />
        执行中
      </p>
    );
  } else if (outcome?.status === "rows") {
    body = (
      <>
        <p className="text-xs text-neutral-500 dark:text-neutral-400">
          返回 {outcome.rows.rows.length} 行、{outcome.rows.columns.length} 列 · {outcome.elapsedMs}{" "}
          ms
          {outcome.rows.truncated && " · 已按行数或大小上限截断"}
          {outcome.clipped && " · 过长的单元格已截断"}
        </p>
        <div className="h-56 rounded-md border border-neutral-200 dark:border-neutral-800">
          <ResultGrid rows={outcome.rows} label={`${toolLabel(name)}的结果`} />
        </div>
        <div className="flex items-center gap-1">
          <Button
            size="sm"
            variant="ghost"
            onClick={() => setExporting(true)}
            disabled={!connectionId}
          >
            <Download className="h-3.5 w-3.5" aria-hidden />
            导出
          </Button>
          {onFollowUp && (
            <Button
              size="sm"
              variant="ghost"
              onClick={() => onFollowUp("请基于上面这次查询的结果继续分析：")}
              data-tool-follow-up
            >
              让 AI 接着分析
            </Button>
          )}
        </div>
      </>
    );
  } else if (outcome?.status === "tables") {
    body = (
      <p className="font-mono text-xs leading-5 wrap-anywhere">
        {outcome.tables
          .slice(0, 30)
          .map((table) => table.name)
          .join(", ")}
        {outcome.tables.length > 30 && ` …（共 ${outcome.tables.length} 张）`}
      </p>
    );
  } else if (outcome?.status === "schema") {
    body = (
      <ul className="font-mono text-xs leading-5">
        {outcome.structure.columns.slice(0, 30).map((column) => (
          <li key={column.name}>
            <span className="font-medium">{column.name}</span>{" "}
            <span className="text-neutral-500 dark:text-neutral-400">{column.declaredType}</span>
          </li>
        ))}
        {outcome.structure.columns.length > 30 && (
          <li className="text-neutral-500">…（共 {outcome.structure.columns.length} 列）</li>
        )}
      </ul>
    );
  } else if (outcome?.status === "count") {
    body = (
      <p>
        <span className="font-medium tabular-nums">{outcome.rows}</span> 行
      </p>
    );
  } else if (outcome?.status === "written") {
    body = (
      <div className="flex flex-wrap items-center gap-2">
        <span>
          用户确认后已执行，影响{" "}
          <span className="font-medium tabular-nums">{outcome.rowsAffected}</span> 行
          {undone && "，已撤销"}
        </span>
        {outcome.undoable && !undone && (
          <Button
            size="sm"
            variant="ghost"
            onClick={() =>
              void undoChange(outcome.changeId, connectionId).then((ok) => ok && setUndone(true))
            }
            data-tool-undo
          >
            撤销
          </Button>
        )}
      </div>
    );
  } else if (reason) {
    body = <Alert>{reason}</Alert>;
  } else if (outcome && "reason" in outcome) {
    body = <Alert>{outcome.reason}</Alert>;
  } else if (summary) {
    body = <p className="text-neutral-700 dark:text-neutral-300">{summary}</p>;
  }

  return (
    <div
      className={cn(
        "rounded-md border bg-neutral-50 dark:bg-neutral-900/60",
        refused
          ? "border-amber-200 dark:border-amber-900/60"
          : "border-neutral-200 dark:border-neutral-800",
      )}
      data-tool-card={name}
      data-tool-status={status}
    >
      <div className="flex items-center gap-2 px-2.5 py-1.5">
        <button
          type="button"
          onClick={() => setExpanded((current) => !current)}
          className="flex min-w-0 items-center gap-1 text-left text-xs font-medium text-neutral-700 hover:text-neutral-900 dark:text-neutral-300 dark:hover:text-neutral-100"
          aria-expanded={expanded}
        >
          {sql ? (
            expanded ? (
              <ChevronDown className="h-3.5 w-3.5 shrink-0" aria-hidden />
            ) : (
              <ChevronRight className="h-3.5 w-3.5 shrink-0" aria-hidden />
            )
          ) : null}
          <span className="shrink-0">{toolLabel(name)}</span>
          {target && (
            <span className="truncate font-mono font-normal text-neutral-500 dark:text-neutral-400">
              {target}
            </span>
          )}
        </button>
        <span className="ml-auto flex shrink-0 items-center gap-2 text-[11px] text-neutral-500 dark:text-neutral-400">
          {touches && (
            <span
              className="inline-flex items-center gap-1 rounded bg-neutral-200/70 px-1.5 py-0.5 dark:bg-neutral-800"
              title="这次调用记在本地审计库（harbor.db）里，变更历史页可以查看"
              data-audit-mark
            >
              <ShieldCheck className="h-3 w-3" aria-hidden />
              已记审计
            </span>
          )}
          <span>{TOOL_STATUS_LABEL[status]}</span>
        </span>
      </div>
      <div className="space-y-2 px-2.5 pb-2 text-[13px] leading-5">
        {sql && expanded && (
          <div>
            <pre className="overflow-x-auto rounded bg-white p-2 font-mono text-xs leading-5 dark:bg-neutral-950">
              <code>{sql}</code>
            </pre>
            <Button
              size="sm"
              variant="ghost"
              disabled={!connectionId}
              data-tool-open-sql
              onClick={() => {
                useEditorStore.getState().addTab({ sql, connectionId, title: "来自 AI 助手" });
                useUiStore.getState().navigate("editor");
              }}
            >
              <ExternalLink className="h-3.5 w-3.5" aria-hidden />
              在编辑器中打开
            </Button>
          </div>
        )}
        {body}
      </div>
      {exporting && outcome?.status === "rows" && (
        <ExportDialog
          rows={outcome.rows}
          connectionId={connectionId}
          onClose={() => setExporting(false)}
        />
      )}
    </div>
  );
});
