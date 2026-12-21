import { JobActivity } from "@/features/jobs/Activity";
import { trackJob, newJobId, cancelJob } from "@/stores/jobs";
import { useEffect, useLayoutEffect, useState } from "react";
import { ChevronLeft, ChevronRight } from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { IconButton } from "@/components/ui/IconButton";
import { Loading } from "@/components/ui/Loading";
import { ConfirmDialog } from "@/components/ui/Modal";
import { Select } from "@/components/ui/controls";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type {
  ColumnFilter,
  DbObject,
  PageCursor,
  Proposal,
  SortSpec,
  TableStructure,
} from "@/lib/types";
import { useSessionQuery } from "@/lib/useSessionQuery";
import {
  buildChangeset,
  pendingCount,
  selectEdits,
  tableKeyOf,
  usePendingStore,
} from "@/stores/pendingEdits";
import type { WorkspaceTab } from "@/stores/workspace";
import { ConfirmCard } from "@/features/safety/ConfirmCard";
import { toastExecuted } from "@/features/safety/undo";
import { DataGrid } from "./DataGrid";
import { LoadError } from "./LoadError";

const PAGE_SIZES: readonly number[] = [100, 500, 1000];
const DEFAULT_PAGE_SIZE = 500;

/** "数据"页：分页、排序、筛选的状态在这里，网格只负责显示和编辑。 */
export function DataTab({
  tab,
  object,
  structure,
  refreshing,
}: {
  refreshing: boolean;
  tab: WorkspaceTab;
  object: DbObject;
  structure: TableStructure;
}) {
  const connectionId = tab.connectionId;
  const table = object.name;
  const tableKey = tableKeyOf(connectionId, table);

  const saved = tab.cache.grids.get(table);
  const [countRows, setCountRows] = useState(saved?.countRows ?? false);
  const [jobId, setJobId] = useState("");
  const [pageSize, setPageSize] = useState(saved?.pageSize ?? DEFAULT_PAGE_SIZE);
  const [page, setPage] = useState(saved?.page ?? 0);
  /**
   * 顺序翻页时带上后端给出的游标（上一页末行 / 下一页首行），后端从边界行接着取，不必扫过前面的全部行；
   * 跳页、改排序、改筛选、改每页行数时清掉，回到按偏移量取。
   */
  const [cursor, setCursor] = useState<PageCursor | null>(saved?.cursor ?? null);
  const [sort, setSort] = useState<SortSpec | null>(saved?.sort ?? null);
  const [filters, setFilters] = useState<ColumnFilter[]>(saved?.filters ?? []);
  useLayoutEffect(() => {
    tab.cache.grids.set(table, { countRows, pageSize, page, cursor, sort, filters });
  }, [tab, table, countRows, pageSize, page, cursor, sort, filters]);
  const [proposal, setProposal] = useState<Proposal | null>(null);
  const [proposing, setProposing] = useState(false);
  const [proposeError, setProposeError] = useState<string | null>(null);
  const [discardOpen, setDiscardOpen] = useState(false);

  const edits = usePendingStore(selectEdits(tableKey));
  const pending = pendingCount(edits);
  const clear = usePendingStore((state) => state.clear);

  const queryKey = JSON.stringify([table, countRows, page, pageSize, sort, filters, cursor]);
  const { data, error, loading, reload } = useSessionQuery(
    tab.cache.rows,
    queryKey,
    async (signal) => {
      const id = newJobId();
      setJobId(id);
      signal.addEventListener("abort", () => void cancelJob(id), { once: true });
      return trackJob({ id, kind: "grid", title: table }, () =>
        ipc.queryRows(
          connectionId,
          {
            skipCount: !countRows,
            table,
            offset: page * pageSize,
            limit: pageSize,
            sort: sort ? [sort] : [],
            filters,
            cursor: cursor ?? undefined,
          },
          id,
        ),
      );
    },
  );
  // 同一页写入后保留网格和视口，直到新值返回。等待期间禁用编辑，换页、出错或卸载即丢弃。
  const [shown, setShown] = useState({ queryKey, data });
  if (shown.queryKey !== queryKey || (!loading && shown.data !== data)) {
    setShown({ queryKey, data });
  }
  const result = data ?? (loading && shown.queryKey === queryKey ? shown.data : null);
  const fresh = data !== null && !loading;

  // 删掉一些行之后当前页可能已经越界，退回到最后一页（按偏移量跳过去）
  useEffect(() => {
    if (fresh && result && result.rows.length === 0 && page > 0) {
      setCursor(null);
      setPage(
        result.totalExact === false ? 0 : Math.max(0, Math.ceil(result.total / pageSize) - 1),
      );
    }
  }, [result, page, pageSize, fresh]);

  // 用游标翻页时页码只是个标签：到达两头时与总数对齐
  useEffect(() => {
    if (!fresh || !result || result.totalExact === false || result.rows.length === 0) return;
    const lastPage = Math.max(0, Math.ceil(result.total / pageSize) - 1);
    if (!result.prevCursor && page !== 0) setPage(0);
    else if (!result.nextCursor && page !== lastPage) setPage(lastPage);
  }, [result, page, pageSize, fresh]);

  const toggleSort = (column: string) => {
    setSort((current) => {
      if (!current || current.column !== column) return { column, desc: false };
      return current.desc ? null : { column, desc: true };
    });
    setCursor(null);
    setPage(0);
  };

  const setColumnFilter = (column: string, filter: ColumnFilter | null) => {
    setFilters((current) => [
      ...current.filter((item) => item.column !== column),
      ...(filter ? [filter] : []),
    ]);
    setCursor(null);
    setPage(0);
  };

  const total = result?.total ?? 0;
  const pages = Math.max(1, Math.ceil(total / pageSize));

  // 把暂存的修改交给安全闸门评估：卡片上看到的就是将要执行的内容
  const propose = async () => {
    setProposing(true);
    setProposeError(null);
    try {
      setProposal(await ipc.safetyProposeGrid(connectionId, buildChangeset(table, edits)));
    } catch (err) {
      setProposeError(errorMessage(err));
    } finally {
      setProposing(false);
    }
  };

  return (
    <div className="flex h-full min-h-0 flex-col">
      {error && !result ? (
        <div className="p-4">
          <LoadError error={error} connectionId={connectionId} onRetry={reload} />
          {(sort || filters.length > 0 || page > 0 || cursor) && (
            <Button
              size="sm"
              className="mt-2"
              onClick={() => {
                setSort(null);
                setFilters([]);
                setCursor(null);
                setPage(0);
              }}
            >
              清除排序和筛选并回到首页
            </Button>
          )}
        </div>
      ) : !result ? (
        <div className="p-4">
          {jobId && loading ? (
            <div className="max-w-md">
              <JobActivity id={jobId} />
            </div>
          ) : (
            <Loading label="正在读取数据…" />
          )}
        </div>
      ) : (
        <>
          <div className="relative flex min-h-0 flex-1 flex-col" aria-busy={loading}>
            {loading && (
              <div
                className="pointer-events-none absolute inset-x-0 top-0 z-30 h-0.5 animate-pulse bg-brand/80 dark:bg-blue-400/80"
                aria-hidden
              />
            )}
            {loading && jobId && (
              <div className="absolute top-1 right-3 z-30 w-80 rounded-lg border border-neutral-200 bg-white px-3 shadow-sm dark:border-neutral-700 dark:bg-neutral-900">
                <JobActivity id={jobId} compact />
              </div>
            )}
            {error && (
              <div className="px-3 pt-2">
                <LoadError error={error} connectionId={connectionId} onRetry={reload} />
              </div>
            )}
            <DataGrid
              cache={tab.cache}
              queryKey={queryKey}
              result={result}
              structure={structure}
              tableKey={tableKey}
              connectionId={connectionId}
              table={table}
              editable={structure.editable && fresh && !refreshing}
              sort={sort}
              filters={filters}
              onSort={toggleSort}
              onFilter={setColumnFilter}
            />
          </div>

          <footer className="flex h-9 shrink-0 items-center gap-2 border-t border-neutral-200 px-3 text-xs text-neutral-600 dark:border-neutral-800 dark:text-neutral-400">
            <span className="tabular-nums">
              {result.rows.length === 0
                ? "0 行"
                : `第 ${result.offset + 1}–${result.offset + result.rows.length} 行`}
              {result.totalExact !== false && result.rows.length > 0 && `，共 ${total} 行`}
            </span>
            {(result.totalExact === false || countRows) && (
              <button
                type="button"
                className="text-brand hover:underline"
                disabled={loading}
                title="精确计数会在每页执行 COUNT(*)，大表可能较慢"
                onClick={() => setCountRows((v) => !v)}
              >
                {countRows ? "关闭计数" : "统计总数"}
              </button>
            )}
            <Select
              value={pageSize}
              onChange={(event) => {
                setPageSize(Number(event.target.value));
                setCursor(null);
                setPage(0);
              }}
              aria-label="每页行数"
              className="h-7 text-xs"
            >
              {PAGE_SIZES.map((size) => (
                <option key={size} value={size}>
                  {size}
                </option>
              ))}
            </Select>
            <span>行 / 页</span>
            <span className="ml-auto flex items-center gap-1">
              <IconButton
                icon={ChevronLeft}
                label="上一页"
                disabled={
                  loading || !fresh || page === 0 || (cursor !== null && !result.prevCursor)
                }
                onClick={() => {
                  setCursor(result.prevCursor ?? null);
                  setPage((current) => Math.max(0, current - 1));
                }}
              />
              <span className="tabular-nums">
                第 {page + 1}
                {result.totalExact !== false && ` / ${pages}`} 页
              </span>
              <IconButton
                icon={ChevronRight}
                label="下一页"
                disabled={loading || !fresh || !result.nextCursor}
                onClick={() => {
                  if (!result.nextCursor) return;
                  setCursor(result.nextCursor);
                  setPage((current) => current + 1);
                }}
              />
            </span>
          </footer>
        </>
      )}

      {pending > 0 && (
        <div className="flex h-9 shrink-0 items-center gap-3 border-t border-amber-500/40 bg-amber-500/10 px-3 text-xs text-amber-900 dark:text-amber-200">
          <span className="tabular-nums" role="status">
            {pending} 处修改尚未提交
          </span>
          <span className="ml-auto flex gap-1.5">
            <button
              type="button"
              onClick={() => setDiscardOpen(true)}
              className="h-7 rounded-md px-2.5 font-medium hover:bg-amber-500/20"
            >
              放弃全部
            </button>
            <Button variant="primary" size="sm" disabled={proposing} onClick={() => void propose()}>
              {proposing ? "正在评估…" : "查看并提交"}
            </Button>
          </span>
        </div>
      )}

      {proposeError && (
        <div className="px-3 pb-2">
          <Alert
            action={
              <Button size="sm" onClick={() => void propose()}>
                重试
              </Button>
            }
          >
            {proposeError}
            <span className="text-neutral-500"> 数据库没有被动过。</span>
          </Alert>
        </div>
      )}

      {proposal && (
        <ConfirmCard
          proposal={proposal}
          onClose={() => setProposal(null)}
          onRepropose={() => {
            setProposal(null);
            void propose();
          }}
          onDone={(report) => {
            setProposal(null);
            toastExecuted(connectionId, report, "已提交修改");
            clear(tableKey);
          }}
        />
      )}
      {discardOpen && (
        <ConfirmDialog
          title="放弃这些修改？"
          description={`${pending} 处尚未提交的修改会被清掉。数据库本身没有被动过。`}
          confirmLabel="放弃修改"
          destructive
          onConfirm={() => {
            clear(tableKey);
            setDiscardOpen(false);
          }}
          onClose={() => setDiscardOpen(false)}
        />
      )}
    </div>
  );
}
