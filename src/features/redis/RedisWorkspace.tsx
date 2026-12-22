import { shortcuts } from "@/lib/platform";
import { useCallback, useEffect, useRef, useState } from "react";
import {
  Database,
  KeyRound,
  LoaderCircle,
  Plus,
  RefreshCw,
  Search,
  Terminal,
} from "@/components/ui/icons";
import { useRefreshEffect } from "@/app/events";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { IconButton } from "@/components/ui/IconButton";
import { Input, Select } from "@/components/ui/controls";
import { ConfirmCard } from "@/features/safety/ConfirmCard";
import { cn } from "@/lib/cn";
import { AppError, errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type {
  ExecutionReport,
  Proposal,
  RedisKeyDetail as KeyDetailData,
  RedisKeySummary,
  RedisMutation,
  RedisOverview,
} from "@/lib/types";
import { toast } from "@/stores/toast";
import type { WorkspaceTab } from "@/stores/workspace";
import { RedisConsole, type ConsoleEntry } from "./RedisConsole";
import { REDIS_TYPE_BADGE, formatTtl } from "./format";
import { RedisKeyDetail } from "./RedisKeyDetail";
import { RedisNewKeyDialog } from "./RedisNewKeyDialog";

type RightMode = "detail" | "console";

interface PendingAction {
  proposal: Proposal;
  /** 确认成功后要选中的键（新建或重命名场景），或删除时清掉选中态。 */
  selectKey?: string | null;
  /** 若来自安全控制台，执行成功后把结果追加进控制台记录。 */
  consoleCommand?: string;
}

/**
 * Redis 工作区：左侧基于 `SCAN` 的键浏览器，右侧「键详情 / 安全控制台」双视图。
 * 全部写操作均经 `ConfirmCard` 走安全闸门确认，并记入本地审计历史。
 */
export function RedisWorkspace({ tab }: { tab: WorkspaceTab }) {
  const [overview, setOverview] = useState<RedisOverview | null>(null);
  const [overviewError, setOverviewError] = useState<string | null>(null);

  const [pattern, setPattern] = useState("");
  const [typeFilter, setTypeFilter] = useState("");
  const [keys, setKeys] = useState<RedisKeySummary[]>([]);
  const [cursor, setCursor] = useState("0");
  const [finished, setFinished] = useState(true);
  const [scanning, setScanning] = useState(false);
  const [scanError, setScanError] = useState<string | null>(null);

  const [selectedKey, setSelectedKey] = useState<string | null>(null);
  const [detail, setDetail] = useState<KeyDetailData | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);

  const [rightMode, setRightMode] = useState<RightMode>("detail");
  const [newKeyOpen, setNewKeyOpen] = useState(false);
  const [switchingDb, setSwitchingDb] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [pending, setPending] = useState<PendingAction | null>(null);
  const [consoleEntries, setConsoleEntries] = useState<ConsoleEntry[]>([]);

  const overviewSeq = useRef(0);
  const scanSeq = useRef(0);
  const detailSeq = useRef(0);
  const pendingRef = useRef<PendingAction | null>(null);
  pendingRef.current = pending;

  // 标签关闭或重连卸载时丢弃残留的未确认提议，避免后端 pending 表泄漏
  useEffect(() => {
    return () => {
      const stale = pendingRef.current;
      if (stale) {
        void ipc.safetyDiscard(stale.proposal.id).catch(() => {});
      }
    };
  }, []);

  const loadOverview = useCallback(async () => {
    const seq = ++overviewSeq.current;
    setOverviewError(null);
    try {
      const info = await ipc.redisOverview(tab.connectionId);
      if (seq !== overviewSeq.current) return;
      setOverview(info);
    } catch (err) {
      if (seq !== overviewSeq.current) return;
      setOverviewError(errorMessage(err));
    }
  }, [tab.connectionId]);

  const runScan = useCallback(
    async (opts: { append: boolean; nextCursor?: string; pat?: string; kt?: string }) => {
      const seq = ++scanSeq.current;
      setScanning(true);
      setScanError(null);
      try {
        const page = await ipc.redisScan(tab.connectionId, {
          cursor: opts.append ? (opts.nextCursor ?? "0") : "0",
          pattern: (opts.pat ?? pattern).trim() || "*",
          count: 100,
          keyType: (opts.kt ?? typeFilter) || null,
        });
        if (seq !== scanSeq.current) return;
        setCursor(page.cursor);
        setFinished(page.finished);
        setKeys((prev) => {
          if (!opts.append) return page.keys;
          const seen = new Set(prev.map((k) => k.key));
          return [...prev, ...page.keys.filter((k) => !seen.has(k.key))];
        });
        setOverview((prev) => (prev ? { ...prev, dbSize: page.dbSize } : prev));
      } catch (err) {
        if (seq !== scanSeq.current) return;
        setScanError(errorMessage(err));
      } finally {
        if (seq === scanSeq.current) setScanning(false);
      }
    },
    [tab.connectionId, pattern, typeFilter],
  );

  const loadKeyDetail = useCallback(
    async (key: string, opts?: { silentNotFound?: boolean }) => {
      const seq = ++detailSeq.current;
      setDetailLoading(true);
      setDetailError(null);
      try {
        const data = await ipc.redisGetKey(tab.connectionId, key);
        if (seq !== detailSeq.current) return;
        setDetail(data);
      } catch (err) {
        if (seq !== detailSeq.current) return;
        if (opts?.silentNotFound && err instanceof AppError && err.code === "not_found") {
          setSelectedKey(null);
          setDetail(null);
          setDetailError(null);
          return;
        }
        setDetail(null);
        setDetailError(errorMessage(err));
      } finally {
        if (seq === detailSeq.current) setDetailLoading(false);
      }
    },
    [tab.connectionId],
  );

  // 初始加载与 ⌘R 刷新
  useEffect(() => {
    void loadOverview();
    void runScan({ append: false, pat: "", kt: "" });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [tab.connectionId]);

  useRefreshEffect(
    useCallback(() => {
      void loadOverview();
      void runScan({ append: false });
      if (selectedKey) void loadKeyDetail(selectedKey);
    }, [loadOverview, runScan, loadKeyDetail, selectedKey]),
  );

  const handleSelectDb = async (db: number) => {
    const seq = ++overviewSeq.current;
    ++scanSeq.current;
    ++detailSeq.current;
    // 切库瞬间立即作废旧库上的列表、详情、新建弹窗与未确认提议，防在途响应回写错库内容
    setKeys([]);
    setCursor("0");
    setFinished(true);
    setScanError(null);
    setSelectedKey(null);
    setDetail(null);
    setDetailError(null);
    setNewKeyOpen(false);
    if (pendingRef.current) {
      const oldId = pendingRef.current.proposal.id;
      setPending(null);
      void ipc.safetyDiscard(oldId).catch(() => {});
    }
    setSwitchingDb(true);
    try {
      const info = await ipc.redisSelectDb(tab.connectionId, db);
      if (seq !== overviewSeq.current) return;
      setOverview(info);
      await runScan({ append: false });
    } catch (err) {
      if (seq !== overviewSeq.current) return;
      toast(errorMessage(err), "error");
    } finally {
      if (seq === overviewSeq.current) setSwitchingDb(false);
    }
  };

  const handleSelectKey = (item: RedisKeySummary) => {
    setSelectedKey(item.key);
    setRightMode("detail");
    if (item.binaryKey) {
      ++detailSeq.current;
      setDetailLoading(false);
      setDetail(null);
      setDetailError(
        "该键名包含非 UTF-8 原始字节，暂不支持通过图形化界面直接读取或编辑；请切换到「安全控制台」按需查看",
      );
      return;
    }
    void loadKeyDetail(item.key);
  };

  const handleMutate = async (mutation: RedisMutation, nextKey?: string) => {
    setSubmitting(true);
    try {
      const proposal = await ipc.redisProposeMutation(tab.connectionId, mutation);
      const selectKey =
        mutation.op === "delete_key"
          ? null
          : nextKey !== undefined
            ? nextKey
            : (selectedKey ?? undefined);
      setPending({ proposal, selectKey });
    } catch (err) {
      toast(errorMessage(err), "error");
    } finally {
      setSubmitting(false);
    }
  };

  const handleConfirmed = (report: ExecutionReport) => {
    const done = pending;
    setPending(null);
    if (done?.consoleCommand) {
      setConsoleEntries((prev) => [
        ...prev,
        {
          id: `${Date.now()}-${Math.random()}`,
          command: done.consoleCommand!,
          dbIndex: overview?.dbIndex ?? 0,
          status: "written",
          output: report.output ?? "OK",
          meta: "已确认执行并记入变更历史",
        },
      ]);
    } else {
      toast("Redis 修改已执行并记录到变更历史", "success");
    }
    void loadOverview();
    void runScan({ append: false });
    if (done?.selectKey === null) {
      setSelectedKey(null);
      setDetail(null);
      setDetailError(null);
    } else if (done?.selectKey) {
      const switchedTarget = done.selectKey !== selectedKey;
      setSelectedKey(done.selectKey);
      if (switchedTarget && !done.consoleCommand) {
        setRightMode("detail");
      }
      void loadKeyDetail(done.selectKey, { silentNotFound: true });
    } else if (selectedKey) {
      void loadKeyDetail(selectedKey, { silentNotFound: true });
    }
  };

  const dbIndex = overview?.dbIndex ?? 0;

  return (
    <div className="flex min-h-0 flex-1 overflow-hidden">
      {/* 左侧：逻辑库选择 + SCAN 键浏览器 */}
      <aside className="flex w-72 shrink-0 flex-col border-r border-neutral-200 bg-neutral-50/50 dark:border-neutral-800 dark:bg-neutral-950/40">
        <div className="flex items-center gap-1.5 border-b border-neutral-200 px-2.5 py-2 dark:border-neutral-800">
          <Database className="h-3.5 w-3.5 shrink-0 text-neutral-500" aria-hidden />
          <Select
            aria-label="选择 Redis 逻辑库"
            value={String(dbIndex)}
            disabled={switchingDb}
            onChange={(event) => void handleSelectDb(Number(event.target.value))}
            className="h-7 flex-1 text-xs"
            data-redis-db-select
          >
            {(overview?.databases ?? [{ index: dbIndex, keys: 0 }]).map((db) => (
              <option key={db.index} value={String(db.index)}>
                db{db.index}（{db.keys}）
              </option>
            ))}
          </Select>
          {!tab.readOnly && (
            <IconButton
              icon={Plus}
              label="新建键"
              onClick={() => setNewKeyOpen(true)}
              data-redis-new-open
            />
          )}
          <IconButton
            icon={RefreshCw}
            label={`刷新键列表（${shortcuts.label("R")}）`}
            onClick={() => {
              void loadOverview();
              void runScan({ append: false });
            }}
            data-redis-refresh
          />
        </div>

        {/* 匹配与类型过滤 */}
        <form
          onSubmit={(event) => {
            event.preventDefault();
            void runScan({ append: false });
          }}
          className="flex flex-col gap-1.5 border-b border-neutral-200 p-2 dark:border-neutral-800"
        >
          <div className="flex items-center gap-1.5">
            <Input
              value={pattern}
              onChange={(event) => setPattern(event.target.value)}
              placeholder="按模式筛选（如 user:*）"
              className="h-7 flex-1 font-mono text-xs"
              spellCheck={false}
              data-redis-pattern
            />
            <Button size="sm" type="submit" disabled={scanning} data-redis-scan-btn>
              <Search className="h-3.5 w-3.5" aria-hidden />
            </Button>
          </div>
          <Select
            aria-label="按类型筛选"
            value={typeFilter}
            onChange={(event) => {
              const next = event.target.value;
              setTypeFilter(next);
              void runScan({ append: false, kt: next });
            }}
            className="h-7 text-xs"
            data-redis-type-filter
          >
            <option value="">全部类型</option>
            <option value="string">String</option>
            <option value="hash">Hash</option>
            <option value="list">List</option>
            <option value="set">Set</option>
            <option value="zset">ZSet</option>
            <option value="stream">Stream</option>
          </Select>
        </form>

        {/* 键列表 */}
        <div className="min-h-0 flex-1 overflow-y-auto p-1.5" data-redis-key-list>
          {overviewError && (
            <div className="mb-2">
              <Alert>{overviewError}</Alert>
            </div>
          )}
          {scanError && (
            <div className="mb-2">
              <Alert>{scanError}</Alert>
            </div>
          )}
          {keys.length === 0 && !scanning ? (
            <p className="px-2 py-6 text-center text-xs text-neutral-500">
              当前筛选下没有匹配的键。
            </p>
          ) : (
            <ul className="flex flex-col gap-0.5">
              {keys.map((item) => {
                const active = selectedKey === item.key && rightMode === "detail";
                return (
                  <li key={item.key}>
                    <button
                      type="button"
                      onClick={() => handleSelectKey(item)}
                      data-redis-key-item={item.key}
                      className={cn(
                        "flex w-full items-center gap-1.5 rounded-md px-2 py-1.5 text-left text-xs transition-colors",
                        active
                          ? "bg-blue-500/15 text-blue-900 dark:bg-blue-500/20 dark:text-blue-100"
                          : "text-neutral-700 hover:bg-neutral-200/60 dark:text-neutral-300 dark:hover:bg-neutral-800/70",
                      )}
                    >
                      <span
                        className={cn(
                          "w-11 shrink-0 rounded px-1 py-0.5 text-center font-mono text-[10px] font-semibold uppercase",
                          REDIS_TYPE_BADGE[item.keyType] ?? "bg-neutral-200 text-neutral-600",
                        )}
                      >
                        {item.keyType.slice(0, 6)}
                      </span>
                      <span className="min-w-0 flex-1 truncate font-mono" title={item.key}>
                        {item.key}
                      </span>
                      {item.binaryKey && (
                        <span className="shrink-0 rounded bg-neutral-200 px-1 text-[10px] font-medium text-neutral-600 dark:bg-neutral-800 dark:text-neutral-400">
                          BIN
                        </span>
                      )}
                      {item.ttlSecs >= 0 && (
                        <span className="shrink-0 text-[10px] text-neutral-400 tabular-nums">
                          {formatTtl(item.ttlSecs)}
                        </span>
                      )}
                    </button>
                  </li>
                );
              })}
            </ul>
          )}

          {scanning && (
            <div className="flex items-center justify-center gap-1.5 py-3 text-xs text-neutral-500">
              <LoaderCircle className="h-3.5 w-3.5 animate-spin" aria-hidden />
              SCAN 扫描中…
            </div>
          )}
          {!finished && !scanning && (
            <div className="pt-2 text-center">
              <Button
                size="sm"
                onClick={() => void runScan({ append: true, nextCursor: cursor })}
                data-redis-scan-more
              >
                继续 SCAN 加载更多
              </Button>
            </div>
          )}
        </div>

        {/* 底部摘要 */}
        <div className="flex shrink-0 items-center justify-between border-t border-neutral-200 px-3 py-1.5 text-[11px] text-neutral-500 tabular-nums dark:border-neutral-800">
          <span>
            已列 {keys.length} / 总计 {overview?.dbSize ?? 0}
          </span>
          {overview?.usedMemory && <span>内存 {overview.usedMemory}</span>}
        </div>
      </aside>

      {/* 右侧：顶部视图切换 + 键值详情 / 安全控制台 */}
      <section className="flex min-w-0 flex-1 flex-col overflow-hidden bg-white dark:bg-neutral-950">
        <div className="flex shrink-0 items-center gap-1 border-b border-neutral-200 px-3 py-1.5 dark:border-neutral-800">
          <button
            type="button"
            onClick={() => setRightMode("detail")}
            data-redis-tab-detail
            className={cn(
              "inline-flex items-center gap-1.5 rounded-md px-2.5 py-1 text-xs font-medium",
              rightMode === "detail"
                ? "bg-neutral-200/80 text-neutral-900 dark:bg-neutral-800 dark:text-neutral-100"
                : "text-neutral-500 hover:bg-neutral-100 dark:text-neutral-400 dark:hover:bg-neutral-900",
            )}
          >
            <KeyRound className="h-3.5 w-3.5" aria-hidden />
            键值详情
          </button>
          <button
            type="button"
            onClick={() => setRightMode("console")}
            data-redis-tab-console
            className={cn(
              "inline-flex items-center gap-1.5 rounded-md px-2.5 py-1 text-xs font-medium",
              rightMode === "console"
                ? "bg-neutral-200/80 text-neutral-900 dark:bg-neutral-800 dark:text-neutral-100"
                : "text-neutral-500 hover:bg-neutral-100 dark:text-neutral-400 dark:hover:bg-neutral-900",
            )}
          >
            <Terminal className="h-3.5 w-3.5" aria-hidden />
            安全控制台
          </button>
          <span className="ml-auto text-[11px] text-neutral-400">
            {tab.readOnly
              ? "只读保护由客户端驱动与安全闸门强制执行"
              : "所有键修改与删除均经安全闸门确认并记入审计"}
          </span>
        </div>

        {rightMode === "detail" ? (
          <RedisKeyDetail
            detail={detail}
            loading={detailLoading}
            error={detailError}
            readOnly={tab.readOnly}
            submitting={submitting}
            onRefresh={() => {
              if (selectedKey) void loadKeyDetail(selectedKey);
            }}
            onMutate={(mutation, nextKey) => void handleMutate(mutation, nextKey)}
          />
        ) : (
          <RedisConsole
            connectionId={tab.connectionId}
            dbIndex={dbIndex}
            readOnly={tab.readOnly}
            entries={consoleEntries}
            onAppend={(entry) => setConsoleEntries((prev) => [...prev, entry])}
            onClear={() => setConsoleEntries([])}
            onProposed={(proposal, rawCommand) =>
              setPending({ proposal, consoleCommand: rawCommand })
            }
          />
        )}
      </section>

      {newKeyOpen && !tab.readOnly && (
        <RedisNewKeyDialog
          connectionId={tab.connectionId}
          dbIndex={dbIndex}
          onProposed={(proposal, createdKey) => {
            setNewKeyOpen(false);
            setPending({ proposal, selectKey: createdKey });
          }}
          onClose={() => setNewKeyOpen(false)}
        />
      )}

      {pending && (
        <ConfirmCard
          proposal={pending.proposal}
          onDone={handleConfirmed}
          onClose={() => setPending(null)}
        />
      )}
    </div>
  );
}
