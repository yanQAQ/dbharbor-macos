import { BulkDialog } from "@/features/jobs/BulkDialog";
import { JobActivity, Waiting } from "@/features/jobs/Activity";
import { useState, type ReactNode } from "react";
import {
  Ban,
  CircleCheck,
  CircleDashed,
  CircleHelp,
  CircleMinus,
  CircleX,
  Download,
  LoaderCircle,
  ShieldAlert,
  ShieldCheck,
  ShieldX,
  Undo2,
} from "@/components/ui/icons";
import { Button } from "@/components/ui/Button";
import { cn } from "@/lib/cn";
import type { RawRows } from "@/lib/types";
import type { Run, StatementRun } from "@/stores/editor";
import { ResultGrid } from "./ResultGrid";
import { STATUS_LABEL, STATUS_TONE, formatDuration, isPlan } from "./shared";

/** 状态旁边的小图标。 */
const STATUS_ICON: Readonly<Record<string, typeof CircleCheck>> = {
  pending: CircleMinus,
  running: LoaderCircle,
  awaiting: ShieldAlert,
  done: CircleCheck,
  failed: CircleX,
  blocked: ShieldX,
  unknown: CircleHelp,
  cancelled: Ban,
  skipped: CircleDashed,
};

interface ResultPanelProps {
  run: Run;
  /** 撤销这一句的写操作（带上它的变更编号：撤的是这一次，不是这条连接上最近的一次）。 */
  onUndo: (changeId: string) => void;
  /** 导出一份结果；带上它是在哪条连接上跑出来的（导出成 SQL 要按方言写）。 */
  onExport: (rows: RawRows, connectionId: string | null) => void;
}

/**
 * 一次执行的结果面板：上面是每一句的状态条，下面是选中的那一句的结果或说明。
 * 闸门的拦截原因、数据库的报错都原样显示；结果未知时明说不知道有没有生效。
 */
export function ResultPanel({ run, onUndo, onExport }: ResultPanelProps) {
  const [bulk, setBulk] = useState<string | null>(null);
  const [picked, setPicked] = useState<number | null>(null);

  // 默认跟随执行中的语句；等待确认时保留上一份结果。
  let fallback = -1;
  for (let position = run.statements.length - 1; position >= 0; position -= 1) {
    if (run.statements[position]?.result) {
      fallback = position;
      break;
    }
  }
  const running = run.statements.find((s) => s.status === "running");
  const index =
    picked ??
    running?.index ??
    (fallback >= 0 ? fallback : run.finished ? run.statements.length - 1 : 0);
  const statement = run.statements[index] ?? run.statements[0] ?? null;

  return (
    <div className="flex h-full min-h-0 flex-col bg-neutral-50 dark:bg-neutral-950">
      <div
        role="tablist"
        aria-label="这次执行里的语句"
        className="flex h-9 shrink-0 items-center gap-1 overflow-x-auto border-b border-neutral-200 px-2 dark:border-neutral-800"
      >
        {run.statements.length > 1 &&
          run.statements.map((item, position) => {
            const active = position === index;
            const Icon = STATUS_ICON[item.status] ?? CircleMinus;
            return (
              <button
                key={item.index}
                type="button"
                role="tab"
                aria-selected={active}
                title={`${STATUS_LABEL[item.status]}：${item.sql.slice(0, 300)}`}
                onClick={() => setPicked(position)}
                className={cn(
                  "flex h-6 shrink-0 items-center gap-1 rounded px-2 text-xs transition-colors",
                  active
                    ? "bg-white shadow-sm dark:bg-neutral-800"
                    : "hover:bg-neutral-200/70 dark:hover:bg-neutral-800",
                  STATUS_TONE[item.status],
                )}
              >
                <Icon
                  className={cn("h-3.5 w-3.5", item.status === "running" && "animate-spin")}
                  aria-hidden
                />
                <span className="font-mono text-neutral-700 tabular-nums dark:text-neutral-300">
                  {position + 1} · {item.verb}
                </span>
              </button>
            );
          })}
        {statement && (
          <div className="ml-auto flex shrink-0 items-center gap-2 pl-2 text-xs text-neutral-500 dark:text-neutral-400">
            <span className="tabular-nums">{STATUS_LABEL[statement.status]}</span>
            {statement.elapsedMs !== null && (
              <span className="tabular-nums">{formatDuration(statement.elapsedMs)}</span>
            )}
            {statement.result && (
              <>
                <span className="tabular-nums" data-result-rows={statement.result.rows.length}>
                  {statement.result.rows.length} 行
                </span>
                {statement.result.rows.length > 0 && (
                  <Button
                    size="sm"
                    onClick={() => onExport(statement.result as RawRows, run.connectionId)}
                  >
                    <Download className="h-3.5 w-3.5" aria-hidden />
                    {statement.result.truncated ? "导出已取回" : "导出"}
                  </Button>
                )}
                {statement.result.truncated && run.connectionId && !statement.write && (
                  <Button size="sm" onClick={() => setBulk(statement.sql)}>
                    全量 CSV
                  </Button>
                )}
              </>
            )}
          </div>
        )}
      </div>
      <div className="min-h-0 flex-1 overflow-hidden">
        {statement && <StatementDetail statement={statement} run={run} onUndo={onUndo} />}
      </div>
      {bulk && run.connectionId && (
        <BulkDialog
          connectionId={run.connectionId}
          source={{ kind: "query", sql: bulk }}
          onClose={() => setBulk(null)}
        />
      )}
      {run.statements.length > 1 && <Summary run={run} />}
    </div>
  );
}

function StatementDetail({
  statement,
  run,
  onUndo,
}: {
  statement: StatementRun;
  run: Run;
  onUndo: (changeId: string) => void;
}) {
  const result = statement.result;

  if (result) {
    if (isPlan(statement.verb, result.columns.length)) {
      return (
        <div className="h-full overflow-auto bg-white p-3 dark:bg-neutral-950" data-explain>
          <pre className="font-mono text-xs leading-5 whitespace-pre-wrap break-words text-neutral-800 dark:text-neutral-100">
            {result.rows
              .map((row) =>
                row.map((cell) => (cell.kind === "null" ? "" : (cell.value ?? ""))).join("\t"),
              )
              .join("\n")}
          </pre>
          {result.truncated && <Truncated rows={result.rows.length} />}
        </div>
      );
    }
    return (
      <div className="flex h-full min-h-0 flex-col">
        <div className="min-h-0 flex-1">
          <ResultGrid rows={result} label={`结果（${statement.verb}）`} />
        </div>
        {result.truncated && <Truncated rows={result.rows.length} />}
      </div>
    );
  }

  const report = statement.report;
  if (report) {
    return (
      <Centered>
        <div className="flex items-center gap-2 text-green-700 dark:text-green-400">
          <ShieldCheck className="h-4 w-4" aria-hidden />
          <span className="text-[13px] font-medium">
            已执行：{report.statements} 条语句，影响 {report.rowsAffected} 行
          </span>
        </div>
        {report.undoable && (
          <Button size="sm" className="mt-3" onClick={() => onUndo(report.changeId)}>
            <Undo2 className="h-3.5 w-3.5" aria-hidden />
            撤销这次修改
          </Button>
        )}
      </Centered>
    );
  }

  return <Notice statement={statement} run={run} />;
}

/** 结果被行数上限截断时的说明。 */
function Truncated({ rows }: { rows: number }) {
  return (
    <p className="shrink-0 border-t border-amber-200 bg-amber-50 px-3 py-1.5 text-xs text-amber-900 dark:border-amber-900/50 dark:bg-amber-950/40 dark:text-amber-200">
      只预览了前 {rows} 行。需要全部数据时，点「全量 CSV」重新执行只读查询并导出。
    </p>
  );
}

function Centered({ children }: { children: ReactNode }) {
  return (
    <div className="flex h-full flex-col items-center justify-center gap-1 overflow-auto p-4 text-center">
      {children}
    </div>
  );
}

function Notice({ statement, run }: { statement: StatementRun; run: Run }) {
  const error = statement.error ? (
    <pre className="mt-1 max-w-2xl text-left font-mono text-xs leading-5 whitespace-pre-wrap break-words text-neutral-800 dark:text-neutral-100">
      {statement.error}
    </pre>
  ) : null;

  switch (statement.status) {
    case "pending":
      if (!run.statements.some((s) => s.status !== "pending"))
        return (
          <Centered>
            {run.connectingId ? (
              <div className="w-full max-w-md">
                <JobActivity id={run.connectingId} />
              </div>
            ) : (
              <Waiting label="正在连接数据库" startedAt={run.startedAt} />
            )}
          </Centered>
        );
      return <Centered>正在等待前面的语句完成</Centered>;
    case "running":
      return (
        <Centered>
          <div className="w-full max-w-md">
            {statement.jobId ? (
              <JobActivity id={statement.jobId} />
            ) : (
              <Waiting label="正在评估语句" startedAt={statement.startedAt ?? run.startedAt} />
            )}
          </div>
        </Centered>
      );
    case "awaiting":
      return (
        <Centered>
          <CircleHelp className="size-4 text-amber-600" aria-hidden />
          <span className="text-[13px] text-neutral-600 dark:text-neutral-400">
            等待你在确认卡片上决定
          </span>
        </Centered>
      );
    case "done":
      return (
        <Centered>
          <CircleCheck className="h-4 w-4 text-green-700 dark:text-green-400" aria-hidden />
          <span className="text-[13px] text-neutral-600 dark:text-neutral-400">
            语句已执行，没有返回结果。
          </span>
        </Centered>
      );
    case "failed":
      return (
        <NoticeBox tone="error" title="执行失败，后面的语句没有执行">
          {error}
        </NoticeBox>
      );
    case "blocked":
      return (
        <NoticeBox tone="warning" title="安全闸门没有放行：这条语句没有执行">
          {error}
          <p className="mt-2 text-xs">以上是闸门给出的原因。请按它说的修改语句，或者换一种做法。</p>
        </NoticeBox>
      );
    case "unknown":
      return (
        <NoticeBox tone="error" title="结果未知：没法确认这条语句有没有生效">
          <p className="text-xs leading-5">
            提交途中连接断开了。这条语句没有被自动重试。请先重新连接、核对数据，再决定要不要重跑。
          </p>
          {error}
        </NoticeBox>
      );
    case "cancelled":
      return (
        <NoticeBox
          tone="info"
          title={statement.write ? "已放弃：这条写语句没有执行" : "查询已取消"}
        >
          <p className="text-xs">后面的语句也不再执行。</p>
        </NoticeBox>
      );
    default:
      return (
        <NoticeBox
          tone="info"
          title={
            run.statements.some((item) => item.status === "blocked")
              ? "脚本里有不让执行的语句：整段一句都没有执行"
              : "前面的语句停了下来：这一句没有执行"
          }
        >
          {null}
        </NoticeBox>
      );
  }
}

function NoticeBox({
  tone,
  title,
  children,
}: {
  tone: "error" | "warning" | "info";
  title: string;
  children: ReactNode;
}) {
  return (
    <div className="flex h-full items-start justify-center overflow-auto p-4">
      <div
        role={tone === "info" ? "status" : "alert"}
        className={cn(
          "w-full max-w-3xl rounded-md border px-3 py-2 text-[13px] leading-5",
          tone === "error" &&
            "border-red-200 bg-red-50 text-red-900 dark:border-red-900/50 dark:bg-red-950/40 dark:text-red-200",
          tone === "warning" &&
            "border-amber-200 bg-amber-50 text-amber-900 dark:border-amber-900/50 dark:bg-amber-950/40 dark:text-amber-200",
          tone === "info" &&
            "border-blue-200 bg-blue-50 text-blue-900 dark:border-blue-900/50 dark:bg-blue-950/40 dark:text-blue-200",
        )}
      >
        <p className="font-medium">{title}</p>
        {children}
      </div>
    </div>
  );
}

function Summary({ run }: { run: Run }) {
  const count = (status: StatementRun["status"]): number =>
    run.statements.filter((statement) => statement.status === status).length;
  const elapsed = run.statements.reduce((sum, statement) => sum + (statement.elapsedMs ?? 0), 0);
  const parts = [
    `成功 ${count("done")}`,
    count("blocked") > 0 && `被拦下 ${count("blocked")}`,
    count("failed") > 0 && `失败 ${count("failed")}`,
    count("unknown") > 0 && `结果未知 ${count("unknown")}`,
    count("cancelled") > 0 && `放弃 ${count("cancelled")}`,
    count("skipped") > 0 && `未执行 ${count("skipped")}`,
  ].filter(Boolean);
  return (
    <p className="shrink-0 border-t border-neutral-200 px-3 py-1 text-xs text-neutral-500 tabular-nums dark:border-neutral-800 dark:text-neutral-400">
      共 {run.statements.length} 句 · {parts.join(" · ")} · 合计 {formatDuration(elapsed)}
    </p>
  );
}
