import { shortcuts } from "@/lib/platform";
import { refreshSession } from "@/stores/workspace";
import { useEffect, useState, type ReactNode } from "react";
import {
  Copy,
  History,
  RotateCcw,
  Trash2,
  TriangleAlert,
  Camera,
  Sparkles,
  Search,
  RefreshCw,
} from "@/components/ui/icons";
import { requestRefresh, useRefreshEffect } from "@/app/events";
import { IconButton } from "@/components/ui/IconButton";
import { Input } from "@/components/ui/controls";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Loading } from "@/components/ui/Loading";
import { Modal } from "@/components/ui/Modal";
import { Select } from "@/components/ui/controls";
import { SegmentedControl, type SegmentedOption } from "@/components/ui/SegmentedControl";
import { ConfirmCard } from "@/features/safety/ConfirmCard";
import { undoAndToast } from "@/features/safety/undo";
import { AiEventsPanel } from "./AiEventsPanel";
import {
  LEVEL_BADGE,
  LEVEL_LABEL,
  SOURCE_LABEL,
  STATUS_LABEL,
  formatBytes,
  formatTime,
  kindLabel,
  shortName,
} from "@/features/safety/labels";
import { copyText, formatCell } from "@/features/connections/valueFormat";
import { cn } from "@/lib/cn";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type {
  ChangeDetail,
  ChangeRecord,
  ImageSet,
  Proposal,
  RecycleEntry,
  SnapshotHeader,
  SnapshotMeta,
} from "@/lib/types";
import { useLoader } from "@/lib/useLoader";
import { useConnectionsStore } from "@/stores/connections";
import { toast } from "@/stores/toast";

type Panel = "history" | "recycle" | "snapshots" | "ai";

const PANELS: readonly SegmentedOption<Panel>[] = [
  { value: "history", label: "变更历史", icon: History },
  { value: "recycle", label: "回收站", icon: Trash2 },
  { value: "snapshots", label: "快照", icon: Camera },
  { value: "ai", label: "AI 记录", icon: Sparkles },
];

const REASON_LABEL: Readonly<Record<SnapshotMeta["reason"], string>> = {
  before_change: "高风险操作执行前",
  before_restore: "恢复快照之前",
};

/** 撤销入口只对"已提交、可撤销、还没被撤销"的记录开放。 */
const canUndo = (record: ChangeRecord): boolean =>
  record.undoable &&
  !record.undoneBy &&
  (record.status === "committed" || record.status === "unknown");

/**
 * "回收站与变更历史"：每一次经过安全闸门的写操作都在这里，连同撤销所需的留底；
 * 删掉的行进了回收站，高风险操作之前的整表 / 定义快照也在这里恢复。
 */
export function HistoryView() {
  const [panel, setPanel] = useState<Panel>("history");
  const [connectionId, setConnectionId] = useState("");
  const connections = useConnectionsStore((state) => state.connections);

  useEffect(() => {
    const store = useConnectionsStore.getState();
    if (!store.loaded) void store.load();
  }, []);

  return (
    <div className="flex h-full min-h-0 flex-col">
      <header className="flex shrink-0 flex-wrap items-center gap-3 border-b border-neutral-200 px-6 py-3 dark:border-neutral-800">
        <h1 className="sr-only">回收站与变更历史</h1>
        <SegmentedControl
          ariaLabel="内容"
          value={panel}
          options={PANELS}
          onChange={(next) => {
            setPanel(next);
          }}
        />
        <Select
          value={connectionId}
          onChange={(event) => setConnectionId(event.target.value)}
          aria-label="按连接筛选"
          wrapperClassName="ml-auto"
        >
          <option value="">全部连接</option>
          {connections.map((connection) => (
            <option key={connection.id} value={connection.id}>
              {connection.name}
            </option>
          ))}
        </Select>
        <IconButton
          icon={RefreshCw}
          label={`刷新记录（${shortcuts.label("R")}）`}
          onClick={requestRefresh}
        />
      </header>
      <div className="min-h-0 flex-1">
        {panel === "history" ? (
          <HistoryPanel connectionId={connectionId} />
        ) : panel === "recycle" ? (
          <RecyclePanel connectionId={connectionId} connections={connections} />
        ) : panel === "snapshots" ? (
          <SnapshotPanel connectionId={connectionId} connections={connections} />
        ) : (
          <AiEventsPanel connectionId={connectionId} />
        )}
      </div>
    </div>
  );
}

function EmptyState({ text }: { text: string }) {
  return (
    <div className="flex h-full flex-col items-center justify-center gap-2 px-10 text-center text-neutral-500 dark:text-neutral-400">
      <div className="brand-symbol">
        <History size={26} aria-hidden />
      </div>
      <p className="max-w-sm text-[13px] leading-6">{text}</p>
    </div>
  );
}

function Failed({ error, onRetry }: { error: { message: string }; onRetry: () => void }) {
  return (
    <div className="p-4">
      <Alert
        action={
          <Button size="sm" onClick={onRetry}>
            重试
          </Button>
        }
      >
        {error.message}
      </Alert>
    </div>
  );
}

// ---------------------------------------------------------------------------
// 变更历史
// ---------------------------------------------------------------------------

function HistoryPanel({ connectionId }: { connectionId: string }) {
  const {
    data: records,
    error,
    loading,
    reload,
  } = useLoader<ChangeRecord[]>(
    () => ipc.safetyHistory(connectionId || null, 500),
    `history|${connectionId}`,
  );
  useRefreshEffect(reload);
  const [selected, setSelected] = useState<string | null>(null);
  const [search, setSearch] = useState("");
  const needle = search.trim().toLowerCase();
  const matching = records?.filter((r) =>
    [
      r.connectionName,
      r.tableName,
      kindLabel(r.kind),
      SOURCE_LABEL[r.source],
      r.level,
      STATUS_LABEL[r.status],
    ]
      .join(" ")
      .toLowerCase()
      .includes(needle),
  );
  // 选中的记录被清理掉之后退回到第一条
  const current =
    selected && matching?.some((record) => record.id === selected)
      ? selected
      : (matching?.[0]?.id ?? null);

  if (error) return <Failed error={error} onRetry={reload} />;
  if (!records || !matching) {
    return <Loading label="正在读取变更历史…" />;
  }

  if (!records.length)
    return (
      <EmptyState text="暂无变更。提交写操作后，可在这里查看风险级别、影响范围和可用的恢复方式。" />
    );
  return (
    <div className="flex h-full" aria-busy={loading}>
      <div className="flex w-[42%] min-w-80 flex-col border-r border-neutral-200 dark:border-neutral-800">
        <div className="shrink-0 border-b border-neutral-200 px-3 py-1.5 text-[11px] text-neutral-500 dark:border-neutral-800 dark:text-neutral-400">
          <div className="relative my-1">
            <Search size={14} className="absolute left-2.5 top-2 text-neutral-400" />
            <Input
              type="search"
              value={search}
              onChange={(e) => setSearch(e.target.value)}
              placeholder="筛选表名、连接、来源或风险级别"
              aria-label="筛选变更记录"
              className="w-full pl-8"
            />
          </div>
          {matching.length} 条记录，新的在前
        </div>
        <ul className="min-h-0 flex-1 overflow-y-auto">
          {matching.map((record) => (
            <li key={record.id}>
              <button
                type="button"
                onClick={() => setSelected(record.id)}
                aria-current={record.id === current}
                className={cn(
                  "flex w-full flex-col gap-0.5 border-b border-neutral-100 px-3 py-2 text-left transition-colors dark:border-neutral-800/60",
                  record.id === current
                    ? "bg-[var(--tint)]"
                    : "hover:bg-neutral-100 dark:hover:bg-neutral-900",
                )}
              >
                <span className="flex items-center gap-2 text-[13px]">
                  <span
                    className={cn(
                      "rounded px-1.5 text-[10px] leading-4 font-semibold",
                      LEVEL_BADGE[record.level],
                    )}
                  >
                    {record.level.toUpperCase()}
                  </span>
                  <span className="font-medium">{kindLabel(record.kind)}</span>
                  {record.tableName && (
                    <span className="truncate font-mono text-xs">
                      {record.source === "redis" || record.source === "mongo"
                        ? record.tableName
                        : shortName(record.tableName)}
                    </span>
                  )}
                  <span className="ml-auto shrink-0 text-[11px] tabular-nums text-neutral-500">
                    {formatTime(record.createdAt)}
                  </span>
                </span>
                <span className="flex items-center gap-2 pl-0.5 text-[11px] text-neutral-500 dark:text-neutral-400">
                  <span>{record.connectionName}</span>
                  <span>·</span>
                  <span>{SOURCE_LABEL[record.source]}</span>
                  <span>·</span>
                  <span className="tabular-nums">
                    {record.source === "redis"
                      ? `${record.rows} 项`
                      : record.source === "mongo"
                        ? `${record.rows} 条文档`
                        : `${record.rows} 行`}
                  </span>
                  {(record.status !== "committed" || record.undoneBy) && (
                    <span
                      className={cn(
                        "rounded border px-1 leading-4",
                        record.status === "unknown"
                          ? "border-amber-500/40 text-amber-700 dark:text-amber-400"
                          : "border-neutral-300 text-neutral-600 dark:border-neutral-700 dark:text-neutral-400",
                      )}
                    >
                      {record.undoneBy ? STATUS_LABEL.undone : STATUS_LABEL[record.status]}
                    </span>
                  )}
                  {record.error && (
                    <span className="flex items-center gap-0.5 text-red-600 dark:text-red-400">
                      <TriangleAlert className="h-3 w-3" aria-hidden />
                      失败
                    </span>
                  )}
                </span>
              </button>
            </li>
          ))}
        </ul>
      </div>
      <div className="min-w-0 flex-1">
        {current ? (
          <ChangeDetailPane key={current} id={current} onChanged={reload} />
        ) : (
          <EmptyState text="没有匹配的变更记录，试试其他表名或风险级别。" />
        )}
      </div>
    </div>
  );
}

function ChangeDetailPane({ id, onChanged }: { id: string; onChanged: () => void }) {
  const { data, error, reload } = useLoader<ChangeDetail>(() => ipc.safetyChangeDetail(id), id);
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<string | null>(null);

  const run = async (work: () => Promise<void>, done: string) => {
    setBusy(true);
    setFailure(null);
    try {
      await work();
      toast(done, "success");
    } catch (err) {
      setFailure(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  if (error) return <Failed error={error} onRetry={reload} />;
  if (!data) return <Loading label="正在读取详情…" />;

  // 记录的字段与镜像平铺在一起（对应 Rust 端的 serde flatten）
  const record: ChangeRecord = data;
  return (
    <div className="h-full overflow-y-auto px-5 py-4">
      <div className="flex items-start justify-between gap-4">
        <div>
          <div className="flex items-center gap-2">
            <span
              className={cn(
                "rounded px-1.5 py-0.5 text-[11px] leading-4 font-semibold",
                LEVEL_BADGE[record.level],
              )}
            >
              {record.level.toUpperCase()} · {LEVEL_LABEL[record.level]}
            </span>
            <h2 className="text-[15px] font-semibold">
              {kindLabel(record.kind)}
              {record.tableName && (
                <span className="ml-2 font-mono text-[13px] font-normal">{record.tableName}</span>
              )}
            </h2>
          </div>
          <dl className="mt-2 grid grid-cols-[auto_1fr] gap-x-4 gap-y-0.5 text-xs text-neutral-500 dark:text-neutral-400">
            <dt>时间</dt>
            <dd className="tabular-nums">
              {formatTime(record.createdAt)}
              {record.finishedAt && record.finishedAt !== record.createdAt
                ? ` → ${formatTime(record.finishedAt)}`
                : ""}
            </dd>
            <dt>连接</dt>
            <dd>{record.connectionName}</dd>
            <dt>来源</dt>
            <dd>{SOURCE_LABEL[record.source]}</dd>
            <dt>状态</dt>
            <dd>{record.undoneBy ? "已撤销" : STATUS_LABEL[record.status]}</dd>
            {record.undoOf && (
              <>
                <dt>撤销的是</dt>
                <dd className="font-mono">{shortName(record.undoOf)}</dd>
              </>
            )}
          </dl>
        </div>
        <div className="flex shrink-0 items-center gap-2">
          {canUndo(record) && (
            <Button
              variant="primary"
              size="sm"
              disabled={busy}
              onClick={() =>
                void run(async () => {
                  await ipc.safetyUndo(record.id);
                  refreshSession(record.connectionId, true);
                  requestRefresh();
                  onChanged();
                }, "已撤销这次写操作")
              }
            >
              <RotateCcw className="h-3.5 w-3.5" aria-hidden />
              撤销
            </Button>
          )}
          {record.undoable && record.status !== "undone" && (
            <Button
              size="sm"
              disabled={busy}
              onClick={() =>
                void run(async () => {
                  const script = await ipc.safetyReverseScript(record.id);
                  if (await copyText(script)) return;
                  throw new Error("复制失败：剪贴板不可用");
                }, "反向脚本已复制")
              }
            >
              <Copy className="h-3.5 w-3.5" aria-hidden />
              复制反向脚本
            </Button>
          )}
        </div>
      </div>

      {record.status === "unknown" && !record.undoneBy && (
        <Alert tone="warning" className="mt-3">
          {record.source === "redis"
            ? "命令发送途中连接断开，Redis 无自动事务回滚，该写操作是否已在服务端生效无法确认，请刷新核对键值状态。"
            : record.source === "mongo"
              ? "操作发送途中连接断开，该变更是否已在 MongoDB 服务端生效无法确认，请刷新核对集合与文档状态。"
              : "提交途中连接断开，这次写入是否生效无法确认。撤销时会先核对每一行：已经生效就改回去，没有生效就什么也不做。"}
        </Alert>
      )}
      {record.error && (
        <Alert className="mt-3">
          没有执行成功：{record.error}
          {record.status === "failed" &&
            (record.source === "redis" || record.source === "mongo"
              ? " 该操作未在服务端执行成功。"
              : " 事务已整体回滚，数据库没有改动。")}
        </Alert>
      )}
      {failure && <Alert className="mt-3">{failure}</Alert>}

      <Section title="执行的语句">
        <ol className="flex flex-col gap-1.5">
          {record.statements.map((statement, index) => (
            <li
              key={index}
              className="rounded-md border border-neutral-200 bg-neutral-50 p-2 dark:border-neutral-800 dark:bg-neutral-950/60"
            >
              <code className="block font-mono text-xs leading-5 wrap-anywhere text-neutral-800 dark:text-neutral-200">
                {statement.sql}
              </code>
              {record.status !== "failed" && (
                <span className="mt-0.5 block text-[11px] text-neutral-500 tabular-nums">
                  {record.source === "redis"
                    ? `返回计数 ${statement.affected}`
                    : record.source === "mongo"
                      ? `影响 ${statement.affected} 条文档`
                      : `影响 ${statement.affected} 行`}
                </span>
              )}
            </li>
          ))}
        </ol>
      </Section>

      {record.reasons.length > 0 && (
        <Section title="当时为什么要确认">
          <ul className="list-disc space-y-0.5 pl-5 text-[13px] leading-5">
            {record.reasons.map((reason) => (
              <li key={reason}>{reason}</li>
            ))}
          </ul>
        </Section>
      )}

      {record.snapshotIds.length > 0 && (
        <Section title="执行前的快照">
          <p className="text-[13px] text-neutral-500">
            {record.snapshotIds.length} 份，在「快照」里可以查看定义或恢复。
          </p>
        </Section>
      )}

      {data.images.map((set, index) => (
        <ImagesView key={`${set.table}-${index}`} set={set} />
      ))}
    </div>
  );
}

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="mt-4">
      <h3 className="mb-1.5 text-xs font-medium text-neutral-500 dark:text-neutral-400">{title}</h3>
      {children}
    </section>
  );
}

/** 一张表的写前 / 写后镜像。修改逐行并排显示，变了的列高亮。 */
function ImagesView({ set }: { set: ImageSet }) {
  const title =
    set.kind === "update"
      ? "修改的行（左：原值，右：新值）"
      : set.kind === "insert"
        ? "新增的行"
        : "删除的行（进了回收站）";
  const pairs =
    set.kind === "update"
      ? set.before.map((before, index) => ({ before, after: set.after[index] }))
      : set.kind === "insert"
        ? set.after.map((after) => ({ before: undefined, after }))
        : set.before.map((before) => ({ before, after: undefined }));

  return (
    <section className="mt-4">
      <h3 className="mb-1.5 flex items-center gap-2 text-xs font-medium text-neutral-500 dark:text-neutral-400">
        <span className="font-mono text-neutral-700 dark:text-neutral-300">{set.table}</span>
        <span>{title}</span>
        <span className="tabular-nums">{pairs.length} 行</span>
      </h3>
      <div className="overflow-x-auto rounded-md border border-neutral-200 dark:border-neutral-800">
        <table className="w-full border-collapse text-xs">
          <thead>
            <tr className="bg-neutral-50 text-left dark:bg-neutral-900">
              <th className="border-b border-neutral-200 px-2 py-1 font-medium text-neutral-500 dark:border-neutral-800 dark:text-neutral-400">
                列
              </th>
              {pairs.map((_pair, index) => (
                <th
                  key={index}
                  className="border-b border-neutral-200 px-2 py-1 font-mono font-normal text-neutral-500 tabular-nums dark:border-neutral-800 dark:text-neutral-400"
                >
                  #{index + 1}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {set.columns.map((column, columnIndex) => (
              <tr key={columnIndex}>
                <th className="border-b border-neutral-100 px-2 py-1 text-left font-mono font-medium dark:border-neutral-800/60">
                  {column}
                </th>
                {pairs.map((pair, rowIndex) => {
                  const before = pair.before?.cells[columnIndex];
                  const after = pair.after?.cells[columnIndex];
                  const changed =
                    pair.before !== undefined &&
                    pair.after !== undefined &&
                    (before?.kind !== after?.kind || before?.value !== after?.value);
                  return (
                    <td
                      key={rowIndex}
                      className={cn(
                        "max-w-64 truncate border-b border-neutral-100 px-2 py-1 font-mono tabular-nums dark:border-neutral-800/60",
                        changed && "bg-amber-500/15 text-amber-900 dark:text-amber-200",
                        (before?.kind ?? after?.kind) === "null" && "text-neutral-400",
                      )}
                      title={
                        changed
                          ? `${formatCell(before)} → ${formatCell(after)}`
                          : formatCell(before ?? after)
                      }
                    >
                      {changed ? (
                        <>
                          <span className="text-neutral-400 line-through">
                            {formatCell(before)}
                          </span>
                          {" → "}
                          {formatCell(after)}
                        </>
                      ) : (
                        formatCell(before ?? after)
                      )}
                    </td>
                  );
                })}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </section>
  );
}

// ---------------------------------------------------------------------------
// 回收站
// ---------------------------------------------------------------------------

function RecyclePanel({
  connectionId,
  connections,
}: {
  connectionId: string;
  connections: { id: string; name: string }[];
}) {
  const scope = connectionId ? [connectionId] : connections.map((connection) => connection.id);
  const { data, error, loading, reload } = useLoader<RecycleEntry[]>(
    () =>
      Promise.all(scope.map((id) => ipc.safetyRecycle(id).catch(() => []))).then((lists) =>
        lists.flat().sort((a, b) => b.deletedAt - a.deletedAt),
      ),
    `recycle|${scope.join(",")}`,
  );
  useRefreshEffect(reload);
  const [restoring, setRestoring] = useState<string | null>(null);
  const [failure, setFailure] = useState<string | null>(null);

  if (error) return <Failed error={error} onRetry={reload} />;

  const restore = async (entry: RecycleEntry) => {
    setRestoring(entry.id);
    setFailure(null);
    try {
      const report = await ipc.safetyRecycleRestore(entry.id);
      refreshSession(entry.connectionId, true);
      toast(
        `已把这一行放回「${shortName(entry.tableName)}」`,
        "success",
        report.undoable
          ? {
              label: `撤销 ${shortcuts.label("Z", true)}`,
              onClick: () => void undoAndToast(entry.connectionId),
            }
          : undefined,
      );
      requestRefresh();
      reload();
    } catch (err) {
      setFailure(`${errorMessage(err)}（${shortName(entry.tableName)} 的一行）`);
    } finally {
      setRestoring(null);
    }
  };

  if (!data) return <Loading label="正在读取回收站…" />;

  return (
    <div className="flex h-full flex-col" aria-busy={loading}>
      <div className="shrink-0 border-b border-neutral-200 px-4 py-1.5 text-[11px] text-neutral-500 dark:border-neutral-800 dark:text-neutral-400">
        删除的行会留在这里。放回原表也是一次经过闸门的写操作，照样可以撤销。
      </div>
      {failure && (
        <div className="px-4 pt-2">
          <Alert>{failure}</Alert>
        </div>
      )}
      {data.length === 0 ? (
        <EmptyState text="回收站是空的。在数据网格或 SQL 里删掉的行会留在这里。" />
      ) : (
        <ul className="min-h-0 flex-1 overflow-y-auto">
          {data.map((entry) => (
            <li
              key={entry.id}
              className="flex items-start gap-3 border-b border-neutral-100 px-4 py-2 dark:border-neutral-800/60"
            >
              <div className="min-w-0 flex-1">
                <div className="flex items-center gap-2 text-[13px]">
                  <span className="font-medium">删除</span>
                  <span className="truncate font-mono text-xs">{entry.tableName}</span>
                  <span className="ml-auto shrink-0 text-[11px] tabular-nums text-neutral-500">
                    {formatTime(entry.deletedAt)}
                  </span>
                </div>
                <div className="mt-0.5 flex flex-wrap gap-x-3 gap-y-0.5 font-mono text-[11px] text-neutral-600 dark:text-neutral-400">
                  {entry.columns.map((column, index) => (
                    <span
                      key={column}
                      className="inline-block max-w-64 truncate align-bottom"
                      title={formatCell(entry.row.cells[index])}
                    >
                      <span className="text-neutral-400">{column}=</span>
                      {formatCell(entry.row.cells[index])}
                    </span>
                  ))}
                </div>
              </div>
              {entry.restoredAt === null ? (
                <Button
                  variant="primary"
                  size="sm"
                  disabled={restoring !== null}
                  onClick={() => void restore(entry)}
                >
                  放回原表
                </Button>
              ) : (
                <span className="shrink-0 text-[11px] text-neutral-500">
                  已于 {formatTime(entry.restoredAt)} 放回
                </span>
              )}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------
// 快照
// ---------------------------------------------------------------------------

function SnapshotPanel({
  connectionId,
  connections,
}: {
  connectionId: string;
  connections: { id: string; name: string }[];
}) {
  const scope = connectionId ? [connectionId] : connections.map((connection) => connection.id);
  const {
    data: snapshots,
    error,
    loading,
    reload,
  } = useLoader<SnapshotMeta[]>(
    () =>
      Promise.all(scope.map((id) => ipc.safetySnapshots(id).catch(() => []))).then((lists) =>
        lists.flat().sort((a, b) => b.createdAt - a.createdAt),
      ),
    `snapshots|${scope.join(",")}`,
  );
  useRefreshEffect(reload);
  // 恢复先评估成提议；提议过期时按这个 id 重新评估
  const [restoreId, setRestoreId] = useState<string | null>(null);
  const [proposal, setProposal] = useState<Proposal | null>(null);
  const [header, setHeader] = useState<{ meta: SnapshotMeta; header: SnapshotHeader } | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [failure, setFailure] = useState<string | null>(null);

  if (error) return <Failed error={error} onRetry={reload} />;
  if (!snapshots) return <Loading label="正在读取快照…" />;

  const act = async (id: string, work: () => Promise<void>, done?: string) => {
    setBusy(id);
    setFailure(null);
    try {
      await work();
      if (done) toast(done, "success");
      reload();
    } catch (err) {
      setFailure(errorMessage(err));
    } finally {
      setBusy(null);
    }
  };

  return (
    <div className="flex h-full flex-col" aria-busy={loading}>
      <div className="shrink-0 border-b border-neutral-200 px-4 py-1.5 text-[11px] text-neutral-500 dark:border-neutral-800 dark:text-neutral-400">
        高风险操作执行前留下的整表快照和对象定义。恢复会用快照里的行换掉表现在的内容，恢复之前会再留一份。
      </div>
      {failure && (
        <div className="px-4 pt-2">
          <Alert>{failure}</Alert>
        </div>
      )}
      {snapshots.length === 0 ? (
        <EmptyState text="还没有快照。L2 / L3 的写操作执行前会自动留下。" />
      ) : (
        <ul className="min-h-0 flex-1 overflow-y-auto">
          {snapshots.map((meta) => {
            const definition = meta.rows === 0;
            return (
              <li
                key={meta.id}
                className="flex items-start gap-3 border-b border-neutral-100 px-4 py-2 dark:border-neutral-800/60"
              >
                <div className="min-w-0 flex-1">
                  <div className="flex items-center gap-2 text-[13px]">
                    <span className="font-medium">{definition ? "定义" : "整表"}</span>
                    <span className="truncate font-mono text-xs">{meta.tableName}</span>
                    {!meta.fileExists && (
                      <span className="rounded border border-red-500/40 px-1 text-[11px] text-red-700 dark:text-red-400">
                        文件已不在
                      </span>
                    )}
                    <span className="ml-auto shrink-0 text-[11px] tabular-nums text-neutral-500">
                      {formatTime(meta.createdAt)}
                    </span>
                  </div>
                  <div className="mt-0.5 text-[11px] text-neutral-500 dark:text-neutral-400">
                    {REASON_LABEL[meta.reason]} ·{" "}
                    {definition
                      ? "只有定义，没有数据"
                      : `${meta.rows} 行 · ${formatBytes(meta.bytes)}`}
                  </div>
                </div>
                <div className="flex shrink-0 gap-1.5">
                  <Button
                    size="sm"
                    disabled={!meta.fileExists || busy !== null}
                    onClick={() =>
                      void act(meta.id, async () => {
                        setHeader({ meta, header: await ipc.safetySnapshotHeader(meta.id) });
                      })
                    }
                  >
                    查看定义
                  </Button>
                  {!definition && (
                    <Button
                      variant="primary"
                      size="sm"
                      disabled={!meta.fileExists || busy !== null}
                      onClick={() =>
                        void act(meta.id, async () => {
                          setRestoreId(meta.id);
                          setProposal(await ipc.safetyProposeRestore(meta.id));
                        })
                      }
                    >
                      恢复
                    </Button>
                  )}
                  <Button
                    size="sm"
                    aria-label={`删除 ${shortName(meta.tableName)} 的快照`}
                    disabled={busy !== null}
                    onClick={() =>
                      void act(
                        meta.id,
                        async () => {
                          await ipc.safetyDeleteSnapshot(meta.id);
                        },
                        "快照已删除",
                      )
                    }
                  >
                    <Trash2 className="h-3.5 w-3.5" aria-hidden />
                  </Button>
                </div>
              </li>
            );
          })}
        </ul>
      )}

      {proposal && (
        <ConfirmCard
          proposal={proposal}
          onClose={() => setProposal(null)}
          onRepropose={
            restoreId
              ? () =>
                  void act(restoreId, async () => {
                    setProposal(null);
                    setProposal(await ipc.safetyProposeRestore(restoreId));
                  })
              : undefined
          }
          onDone={(report) => {
            setProposal(null);
            toast(
              `已从快照恢复${report.snapshots.length === 0 ? "" : "（恢复前的内容另留了快照）"}`,
              "success",
            );
            requestRefresh();
            reload();
          }}
        />
      )}
      {header && (
        <Modal
          title={
            <span className="font-mono text-sm">{shortName(header.meta.tableName)} 的定义</span>
          }
          onClose={() => setHeader(null)}
          width="max-w-3xl"
          footer={
            <>
              <Button
                onClick={() =>
                  void copyText(header.header.ddl).then((ok) =>
                    toast(ok ? "已复制" : "复制失败：剪贴板不可用", ok ? "success" : "error"),
                  )
                }
              >
                复制
              </Button>
              <Button variant="primary" onClick={() => setHeader(null)}>
                关闭
              </Button>
            </>
          }
        >
          <div className="flex flex-col gap-2">
            <p className="text-xs text-neutral-500 dark:text-neutral-400">
              {header.header.columns.length === 0
                ? "这是对象的定义快照：对象没了的话，照着这段定义重建。"
                : `${header.header.columns.length} 列：${header.header.columns.join("、")}`}
            </p>
            <pre className="max-h-[60vh] overflow-auto rounded-md border border-neutral-200 bg-neutral-50 p-3 font-mono text-xs leading-5 dark:border-neutral-800 dark:bg-neutral-950/60">
              {header.header.ddl}
            </pre>
          </div>
        </Modal>
      )}
    </div>
  );
}
