import { shortcuts } from "@/lib/platform";
import { useCallback, useEffect, useRef, useState } from "react";
import {
  ChevronLeft,
  ChevronRight,
  Database,
  Edit3,
  Eye,
  FileJson2,
  FolderOpen,
  ListTree,
  LoaderCircle,
  Play,
  Plus,
  RefreshCw,
  Search,
  Trash2,
  Workflow,
} from "@/components/ui/icons";
import { useRefreshEffect } from "@/app/events";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { IconButton } from "@/components/ui/IconButton";
import { Input, Select, TextArea } from "@/components/ui/controls";
import { ConfirmCard } from "@/features/safety/ConfirmCard";
import { cn } from "@/lib/cn";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type {
  ExecutionReport,
  MongoAggregateResult,
  MongoCollectionInfo,
  MongoDocItem,
  MongoFindPage,
  MongoIndexInfo,
  MongoOverview,
  Proposal,
} from "@/lib/types";
import { toast } from "@/stores/toast";
import type { WorkspaceTab } from "@/stores/workspace";
import { MongoDocDialog } from "./MongoDocDialog";
import { MongoNewCollectionDialog } from "./MongoNewCollectionDialog";

type RightTab = "documents" | "aggregate" | "indexes";

interface PendingAction {
  proposal: Proposal;
  /** 建集合后自动选中该集合；删集合时传 null 清空选中态。 */
  selectCollection?: string | null;
  fromAggregate?: boolean;
}

const SAMPLE_PIPELINES: readonly { label: string; json: string }[] = [
  { label: "前 20 条", json: '[\n  { "$limit": 20 }\n]' },
  {
    label: "分组统计",
    json: '[\n  { "$group": { "_id": "$status", "count": { "$sum": 1 } } },\n  { "$sort": { "count": -1 } }\n]',
  },
  {
    label: "筛选投影",
    json: '[\n  { "$match": {} },\n  { "$project": { "_id": 1 } },\n  { "$limit": 50 }\n]',
  },
];

/**
 * MongoDB 工作区：左侧数据库与集合树，右侧「文档浏览器 / 聚合管道 / 索引」三标签页。
 * 所有写操作（插/改/删文档、建/删集合、`$out`/`$merge` 聚合输出）全部经 `ConfirmCard` 走安全闸门确认。
 */
export function MongoWorkspace({ tab }: { tab: WorkspaceTab }) {
  const [overview, setOverview] = useState<MongoOverview | null>(null);
  const [overviewError, setOverviewError] = useState<string | null>(null);

  const [selectedDb, setSelectedDb] = useState<string>("");
  const [collections, setCollections] = useState<MongoCollectionInfo[]>([]);
  const [collsLoading, setCollsLoading] = useState(false);
  const [collsError, setCollsError] = useState<string | null>(null);
  const [selectedColl, setSelectedColl] = useState<string | null>(null);

  const [rightTab, setRightTab] = useState<RightTab>("documents");

  // 文档查询状态
  const [filterInput, setFilterInput] = useState("{}");
  const [sortInput, setSortInput] = useState('{"_id": -1}');
  const [page, setPage] = useState(0);
  const [pageSize, setPageSize] = useState(20);
  const [findPage, setFindPage] = useState<MongoFindPage | null>(null);
  const [finding, setFinding] = useState(false);
  const [findError, setFindError] = useState<string | null>(null);
  const [expandedDocs, setExpandedDocs] = useState<Record<number, boolean>>({});

  // 聚合管道状态
  const [pipelineText, setPipelineText] = useState(SAMPLE_PIPELINES[0]!.json);
  const [aggRunning, setAggRunning] = useState(false);
  const [aggResult, setAggResult] = useState<MongoAggregateResult | null>(null);
  const [aggError, setAggError] = useState<string | null>(null);

  // 索引状态
  const [indexes, setIndexes] = useState<MongoIndexInfo[]>([]);
  const [indexesLoading, setIndexesLoading] = useState(false);
  const [indexesError, setIndexesError] = useState<string | null>(null);

  // 弹窗与提议状态
  const [newCollOpen, setNewCollOpen] = useState(false);
  const [docDialog, setDocDialog] = useState<
    | { mode: "insert" }
    | { mode: "edit"; idJson: string; idDisplay: string; initialJson: string }
    | null
  >(null);
  const [submitting, setSubmitting] = useState(false);
  const [pending, setPending] = useState<PendingAction | null>(null);

  const overviewSeq = useRef(0);
  const collsSeq = useRef(0);
  const findSeq = useRef(0);
  const idxSeq = useRef(0);
  const aggSeq = useRef(0);
  const actionSeq = useRef(0);
  const mountedRef = useRef(true);
  const selectedDbRef = useRef(selectedDb);
  selectedDbRef.current = selectedDb;
  const pendingRef = useRef<PendingAction | null>(null);
  pendingRef.current = pending;

  // 卸载时标记已卸载并清理尚未确认的提议
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      const stale = pendingRef.current;
      if (stale) {
        void ipc.safetyDiscard(stale.proposal.id).catch(() => {});
      }
    };
  }, []);

  const loadCollections = useCallback(
    async (db: string, keepSelection = true) => {
      if (!db) return;
      const seq = ++collsSeq.current;
      setCollsLoading(true);
      setCollsError(null);
      try {
        const list = await ipc.mongoListCollections(tab.connectionId, db);
        if (!mountedRef.current || seq !== collsSeq.current) return;
        setCollections(list);
        setSelectedColl((prev) => {
          if (keepSelection && prev && list.some((c) => c.name === prev)) return prev;
          return list[0]?.name ?? null;
        });
      } catch (err) {
        if (!mountedRef.current || seq !== collsSeq.current) return;
        setCollsError(errorMessage(err));
      } finally {
        if (mountedRef.current && seq === collsSeq.current) setCollsLoading(false);
      }
    },
    [tab.connectionId],
  );

  const loadOverview = useCallback(async () => {
    const seq = ++overviewSeq.current;
    setOverviewError(null);
    try {
      const info = await ipc.mongoOverview(tab.connectionId);
      if (!mountedRef.current || seq !== overviewSeq.current) return;
      setOverview(info);
      const prev = selectedDbRef.current;
      const next =
        prev && info.databases.some((d) => d.name === prev) ? prev : info.defaultDatabase;
      setSelectedDb(next);
      void loadCollections(next, true);
    } catch (err) {
      if (!mountedRef.current || seq !== overviewSeq.current) return;
      setOverviewError(errorMessage(err));
    }
  }, [tab.connectionId, loadCollections]);

  const runFind = useCallback(
    async (opts?: {
      db?: string;
      coll?: string;
      nextPage?: number;
      nextPageSize?: number;
      nextFilter?: string;
      nextSort?: string;
    }) => {
      const db = opts?.db ?? selectedDb;
      const coll = opts?.coll ?? selectedColl;
      if (!db || !coll) {
        setFindPage(null);
        return;
      }
      const targetPage = opts?.nextPage ?? page;
      const targetSize = opts?.nextPageSize ?? pageSize;
      const seq = ++findSeq.current;
      setFinding(true);
      setFindError(null);
      try {
        const res = await ipc.mongoFind(tab.connectionId, {
          database: db,
          collection: coll,
          filterJson: opts?.nextFilter ?? filterInput,
          sortJson: opts?.nextSort ?? sortInput,
          page: targetPage,
          pageSize: targetSize,
        });
        if (!mountedRef.current || seq !== findSeq.current) return;
        setFindPage(res);
        setExpandedDocs({});
      } catch (err) {
        if (!mountedRef.current || seq !== findSeq.current) return;
        setFindError(errorMessage(err));
      } finally {
        if (mountedRef.current && seq === findSeq.current) setFinding(false);
      }
    },
    [tab.connectionId, selectedDb, selectedColl, filterInput, sortInput, page, pageSize],
  );

  const loadIndexes = useCallback(
    async (db: string, coll: string) => {
      const seq = ++idxSeq.current;
      setIndexesLoading(true);
      setIndexesError(null);
      try {
        const list = await ipc.mongoCollectionIndexes(tab.connectionId, db, coll);
        if (!mountedRef.current || seq !== idxSeq.current) return;
        setIndexes(list);
      } catch (err) {
        if (!mountedRef.current || seq !== idxSeq.current) return;
        setIndexesError(errorMessage(err));
      } finally {
        if (mountedRef.current && seq === idxSeq.current) setIndexesLoading(false);
      }
    },
    [tab.connectionId],
  );

  useEffect(() => {
    void loadOverview();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [tab.connectionId]);

  useEffect(() => {
    ++aggSeq.current;
    ++actionSeq.current;
    setAggRunning(false);
    setFilterInput("{}");
    setSortInput('{"_id": -1}');
    if (!selectedDb || !selectedColl) {
      setFindPage(null);
      setIndexes([]);
      return;
    }
    setPage(0);
    setAggResult(null);
    setAggError(null);
    void runFind({
      db: selectedDb,
      coll: selectedColl,
      nextPage: 0,
      nextFilter: "{}",
      nextSort: '{"_id": -1}',
    });
    void loadIndexes(selectedDb, selectedColl);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [selectedDb, selectedColl]);

  useRefreshEffect(
    useCallback(() => {
      void loadOverview();
      if (selectedDb && selectedColl) {
        void runFind();
        void loadIndexes(selectedDb, selectedColl);
      }
    }, [loadOverview, runFind, loadIndexes, selectedDb, selectedColl]),
  );

  const activeDbInfo = overview?.databases.find((d) => d.name === selectedDb);
  const activeCollInfo = collections.find((c) => c.name === selectedColl);
  const writable = !tab.readOnly && !(activeDbInfo?.system ?? false);
  const collectionWritable = writable && activeCollInfo?.kind !== "view";

  const handleSelectDb = (nextDb: string) => {
    ++overviewSeq.current;
    ++collsSeq.current;
    ++findSeq.current;
    ++idxSeq.current;
    ++aggSeq.current;
    ++actionSeq.current;
    setSelectedDb(nextDb);
    setCollections([]);
    setSelectedColl(null);
    setFilterInput("{}");
    setSortInput('{"_id": -1}');
    setFindPage(null);
    setFindError(null);
    setAggResult(null);
    setAggError(null);
    setAggRunning(false);
    setSubmitting(false);
    setIndexes([]);
    setNewCollOpen(false);
    setDocDialog(null);
    if (pendingRef.current) {
      const oldId = pendingRef.current.proposal.id;
      setPending(null);
      void ipc.safetyDiscard(oldId).catch(() => {});
    }
    void loadCollections(nextDb, false);
  };

  const handleDeleteDoc = async (doc: MongoDocItem) => {
    if (!selectedDb || !selectedColl || !doc.idJson || submitting) return;
    const seq = ++actionSeq.current;
    setSubmitting(true);
    try {
      const proposal = await ipc.mongoProposeMutation(tab.connectionId, {
        op: "delete_document",
        database: selectedDb,
        collection: selectedColl,
        idJson: doc.idJson,
      });
      if (!mountedRef.current || seq !== actionSeq.current) {
        void ipc.safetyDiscard(proposal.id).catch(() => {});
        return;
      }
      setPending({ proposal });
    } catch (err) {
      if (mountedRef.current && seq === actionSeq.current) toast(errorMessage(err), "error");
    } finally {
      if (mountedRef.current && seq === actionSeq.current) setSubmitting(false);
    }
  };

  const handleDeleteByFilter = async () => {
    if (!selectedDb || !selectedColl || submitting) return;
    const seq = ++actionSeq.current;
    setSubmitting(true);
    try {
      const proposal = await ipc.mongoProposeMutation(tab.connectionId, {
        op: "delete_many",
        database: selectedDb,
        collection: selectedColl,
        filterJson: filterInput,
      });
      if (!mountedRef.current || seq !== actionSeq.current) {
        void ipc.safetyDiscard(proposal.id).catch(() => {});
        return;
      }
      setPending({ proposal });
    } catch (err) {
      if (mountedRef.current && seq === actionSeq.current) toast(errorMessage(err), "error");
    } finally {
      if (mountedRef.current && seq === actionSeq.current) setSubmitting(false);
    }
  };

  const handleDropCollection = async (collName: string) => {
    if (!selectedDb || submitting) return;
    const seq = ++actionSeq.current;
    setSubmitting(true);
    try {
      const proposal = await ipc.mongoProposeMutation(tab.connectionId, {
        op: "drop_collection",
        database: selectedDb,
        collection: collName,
      });
      if (!mountedRef.current || seq !== actionSeq.current) {
        void ipc.safetyDiscard(proposal.id).catch(() => {});
        return;
      }
      setPending({ proposal, selectCollection: collName === selectedColl ? null : undefined });
    } catch (err) {
      if (mountedRef.current && seq === actionSeq.current) toast(errorMessage(err), "error");
    } finally {
      if (mountedRef.current && seq === actionSeq.current) setSubmitting(false);
    }
  };

  const handleRunAggregate = async () => {
    if (!selectedDb || !selectedColl || aggRunning) return;
    const seq = ++aggSeq.current;
    setAggRunning(true);
    setAggError(null);
    try {
      const outcome = await ipc.mongoRunAggregate(tab.connectionId, {
        database: selectedDb,
        collection: selectedColl,
        pipelineJson: pipelineText,
        limit: 200,
      });
      if (!mountedRef.current || seq !== aggSeq.current) {
        if (outcome.kind === "proposed") {
          void ipc.safetyDiscard(outcome.proposal.id).catch(() => {});
        }
        return;
      }
      if (outcome.kind === "read") {
        setAggResult(outcome.result);
      } else {
        setPending({ proposal: outcome.proposal, fromAggregate: true });
      }
    } catch (err) {
      if (mountedRef.current && seq === aggSeq.current) setAggError(errorMessage(err));
    } finally {
      if (mountedRef.current && seq === aggSeq.current) setAggRunning(false);
    }
  };

  const handleConfirmed = (report: ExecutionReport) => {
    const done = pending;
    setPending(null);
    toast(report.output ?? "MongoDB 写操作已执行并记入变更历史", "success");
    if (selectedDb) {
      void loadOverview();
      if (done?.selectCollection === null) {
        setSelectedColl(null);
        void loadCollections(selectedDb, false);
      } else if (done?.selectCollection) {
        setSelectedColl(done.selectCollection);
        void loadCollections(selectedDb, true);
      } else {
        void loadCollections(selectedDb, true);
        if (selectedColl) {
          void runFind();
          void loadIndexes(selectedDb, selectedColl);
        }
      }
    }
  };

  return (
    <div className="flex min-h-0 flex-1 overflow-hidden">
      {/* 左侧：数据库选择 + 集合树 */}
      <aside className="flex w-72 shrink-0 flex-col border-r border-neutral-200 bg-neutral-50/50 dark:border-neutral-800 dark:bg-neutral-950/40">
        <div className="flex items-center gap-1.5 border-b border-neutral-200 px-2.5 py-2 dark:border-neutral-800">
          <Database className="h-3.5 w-3.5 shrink-0 text-neutral-500" aria-hidden />
          <Select
            aria-label="选择 MongoDB 数据库"
            value={selectedDb}
            onChange={(event) => handleSelectDb(event.target.value)}
            className="h-7 flex-1 text-xs"
            data-mongo-db-select
          >
            {(
              overview?.databases ??
              (selectedDb ? [{ name: selectedDb, sizeBytes: 0, empty: true, system: false }] : [])
            ).map((db) => (
              <option key={db.name} value={db.name}>
                {db.name}
                {db.system ? "（系统只读）" : ""}
              </option>
            ))}
          </Select>
          {writable && selectedDb && (
            <IconButton
              icon={Plus}
              label="新建集合"
              onClick={() => setNewCollOpen(true)}
              data-mongo-new-coll-open
            />
          )}
          <IconButton
            icon={RefreshCw}
            label={`刷新集合列表（${shortcuts.label("R")}）`}
            onClick={() => {
              void loadOverview();
              if (selectedDb) void loadCollections(selectedDb, true);
            }}
            data-mongo-refresh
          />
        </div>

        <div className="min-h-0 flex-1 overflow-y-auto p-1.5" data-mongo-coll-list>
          {overviewError && (
            <div className="mb-2">
              <Alert>{overviewError}</Alert>
            </div>
          )}
          {collsError && (
            <div className="mb-2">
              <Alert>{collsError}</Alert>
            </div>
          )}
          {collsLoading && collections.length === 0 ? (
            <div className="flex items-center justify-center gap-1.5 py-6 text-xs text-neutral-500">
              <LoaderCircle className="h-3.5 w-3.5 animate-spin" aria-hidden />
              正在读取集合…
            </div>
          ) : collections.length === 0 ? (
            <p className="px-2 py-6 text-center text-xs text-neutral-500">当前数据库还没有集合。</p>
          ) : (
            <ul className="flex flex-col gap-0.5">
              {collections.map((coll) => {
                const active = selectedColl === coll.name;
                return (
                  <li key={coll.name} className="group flex items-center gap-1">
                    <button
                      type="button"
                      onClick={() => setSelectedColl(coll.name)}
                      data-mongo-coll-item={coll.name}
                      className={cn(
                        "flex min-w-0 flex-1 items-center gap-1.5 rounded-md px-2 py-1.5 text-left text-xs transition-colors",
                        active
                          ? "bg-blue-500/15 text-blue-900 dark:bg-blue-500/20 dark:text-blue-100"
                          : "text-neutral-700 hover:bg-neutral-200/60 dark:text-neutral-300 dark:hover:bg-neutral-800/70",
                      )}
                    >
                      {coll.kind === "view" ? (
                        <Eye className="h-3.5 w-3.5 shrink-0 text-teal-600 dark:text-teal-400" />
                      ) : (
                        <FolderOpen className="h-3.5 w-3.5 shrink-0 text-green-600 dark:text-green-400" />
                      )}
                      <span className="min-w-0 flex-1 truncate font-mono" title={coll.name}>
                        {coll.name}
                      </span>
                      {coll.kind !== "view" && (
                        <span className="shrink-0 text-[10px] text-neutral-400 tabular-nums">
                          {coll.estimatedCount}
                        </span>
                      )}
                    </button>
                    {writable && (
                      <button
                        type="button"
                        disabled={submitting}
                        aria-label={`删除集合 ${coll.name}`}
                        title={`删除集合 ${coll.name}`}
                        onClick={() => void handleDropCollection(coll.name)}
                        className="rounded p-1 text-neutral-400 opacity-0 transition-opacity group-hover:opacity-100 hover:bg-red-50 hover:text-red-600 disabled:opacity-30 dark:hover:bg-red-950/40 dark:hover:text-red-400"
                      >
                        <Trash2 className="h-3 w-3" aria-hidden />
                      </button>
                    )}
                  </li>
                );
              })}
            </ul>
          )}
        </div>

        <div className="flex shrink-0 items-center justify-between border-t border-neutral-200 px-3 py-1.5 text-[11px] text-neutral-500 tabular-nums dark:border-neutral-800">
          <span>{collections.length} 个集合</span>
          <span>{overview?.engine ?? "MongoDB"}</span>
        </div>
      </aside>

      {/* 右侧：文档浏览 / 聚合管道 / 索引 */}
      <section className="flex min-w-0 flex-1 flex-col overflow-hidden bg-white dark:bg-neutral-950">
        <div className="flex shrink-0 items-center gap-1 border-b border-neutral-200 px-3 py-1.5 dark:border-neutral-800">
          <button
            type="button"
            onClick={() => setRightTab("documents")}
            data-mongo-tab-documents
            className={cn(
              "inline-flex items-center gap-1.5 rounded-md px-2.5 py-1 text-xs font-medium",
              rightTab === "documents"
                ? "bg-neutral-200/80 text-neutral-900 dark:bg-neutral-800 dark:text-neutral-100"
                : "text-neutral-500 hover:bg-neutral-100 dark:text-neutral-400 dark:hover:bg-neutral-900",
            )}
          >
            <FileJson2 className="h-3.5 w-3.5" aria-hidden />
            文档
          </button>
          <button
            type="button"
            onClick={() => setRightTab("aggregate")}
            data-mongo-tab-aggregate
            className={cn(
              "inline-flex items-center gap-1.5 rounded-md px-2.5 py-1 text-xs font-medium",
              rightTab === "aggregate"
                ? "bg-neutral-200/80 text-neutral-900 dark:bg-neutral-800 dark:text-neutral-100"
                : "text-neutral-500 hover:bg-neutral-100 dark:text-neutral-400 dark:hover:bg-neutral-900",
            )}
          >
            <Workflow className="h-3.5 w-3.5" aria-hidden />
            聚合管道
          </button>
          <button
            type="button"
            onClick={() => setRightTab("indexes")}
            data-mongo-tab-indexes
            className={cn(
              "inline-flex items-center gap-1.5 rounded-md px-2.5 py-1 text-xs font-medium",
              rightTab === "indexes"
                ? "bg-neutral-200/80 text-neutral-900 dark:bg-neutral-800 dark:text-neutral-100"
                : "text-neutral-500 hover:bg-neutral-100 dark:text-neutral-400 dark:hover:bg-neutral-900",
            )}
          >
            <ListTree className="h-3.5 w-3.5" aria-hidden />
            索引（{indexes.length}）
          </button>
          <span className="ml-auto truncate font-mono text-[11px] text-neutral-400">
            {selectedDb && selectedColl ? `${selectedDb}.${selectedColl}` : "请选择集合"}
          </span>
        </div>

        {!selectedColl ? (
          <div className="flex flex-1 items-center justify-center p-6 text-xs text-neutral-500">
            从左侧选择一个集合浏览文档、执行聚合管道或查看索引。
          </div>
        ) : rightTab === "documents" ? (
          <div className="flex min-h-0 flex-1 flex-col">
            {/* 筛选与排序工具栏 */}
            <form
              onSubmit={(event) => {
                event.preventDefault();
                setPage(0);
                void runFind({ nextPage: 0 });
              }}
              className="flex flex-wrap items-center gap-2 border-b border-neutral-200 px-3 py-2 dark:border-neutral-800"
            >
              <Input
                value={filterInput}
                onChange={(event) => setFilterInput(event.target.value)}
                placeholder='筛选 JSON（如 {"status": "paid"}）'
                aria-label="筛选条件 JSON"
                className="h-7 min-w-52 flex-1 font-mono text-xs"
                spellCheck={false}
                data-mongo-filter
              />
              <Input
                value={sortInput}
                onChange={(event) => setSortInput(event.target.value)}
                placeholder='排序（如 {"_id": -1}）'
                aria-label="排序 JSON"
                className="h-7 w-40 font-mono text-xs"
                spellCheck={false}
                data-mongo-sort
              />
              <Button size="sm" type="submit" disabled={finding} data-mongo-find-btn>
                <Search className="h-3.5 w-3.5" aria-hidden />
                查询
              </Button>
              {collectionWritable && (
                <>
                  <Button
                    size="sm"
                    variant="primary"
                    disabled={submitting}
                    onClick={() => setDocDialog({ mode: "insert" })}
                    data-mongo-insert-open
                  >
                    <Plus className="h-3.5 w-3.5" aria-hidden />
                    新增文档
                  </Button>
                  <Button
                    size="sm"
                    disabled={submitting}
                    className="border-red-300 text-red-700 hover:bg-red-50 dark:border-red-900/60 dark:text-red-400 dark:hover:bg-red-950/40"
                    onClick={() => void handleDeleteByFilter()}
                    data-mongo-delete-many
                  >
                    <Trash2 className="h-3.5 w-3.5" aria-hidden />
                    按筛选删除
                  </Button>
                </>
              )}
            </form>

            {/* 文档列表 */}
            <div className="min-h-0 flex-1 overflow-y-auto p-3" data-mongo-doc-list>
              {findError && (
                <div className="mb-3">
                  <Alert>{findError}</Alert>
                </div>
              )}
              {finding && !findPage ? (
                <div className="flex items-center justify-center gap-2 py-10 text-xs text-neutral-500">
                  <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />
                  正在查询文档…
                </div>
              ) : !findPage || findPage.documents.length === 0 ? (
                <p className="py-10 text-center text-xs text-neutral-500">
                  当前筛选条件下没有匹配的文档。
                </p>
              ) : (
                <div className="flex flex-col gap-2">
                  {findPage.documents.map((doc, idx) => {
                    const isOpen = expandedDocs[idx] ?? idx < 5;
                    return (
                      <div
                        key={`${doc.idDisplay}-${idx}`}
                        className="rounded-md border border-neutral-200 bg-neutral-50/70 dark:border-neutral-800 dark:bg-neutral-900/50"
                        data-mongo-doc-card
                      >
                        <div className="flex items-center gap-2 border-b border-neutral-200/70 px-3 py-1.5 text-xs dark:border-neutral-800/70">
                          <button
                            type="button"
                            onClick={() => setExpandedDocs((prev) => ({ ...prev, [idx]: !isOpen }))}
                            className="min-w-0 flex-1 truncate text-left font-mono text-[11px] font-medium text-neutral-700 dark:text-neutral-200"
                          >
                            _id: {doc.idDisplay}
                          </button>
                          {collectionWritable && doc.idJson && (
                            <div className="flex shrink-0 items-center gap-1">
                              <button
                                type="button"
                                disabled={submitting}
                                onClick={() =>
                                  setDocDialog({
                                    mode: "edit",
                                    idJson: doc.idJson!,
                                    idDisplay: doc.idDisplay,
                                    initialJson: doc.editJson,
                                  })
                                }
                                data-mongo-doc-edit
                                className="inline-flex items-center gap-1 rounded px-1.5 py-0.5 text-[11px] text-blue-600 hover:bg-blue-50 disabled:opacity-40 dark:text-blue-400 dark:hover:bg-blue-950/40"
                              >
                                <Edit3 className="h-3 w-3" aria-hidden />
                                编辑
                              </button>
                              <button
                                type="button"
                                disabled={submitting}
                                onClick={() => void handleDeleteDoc(doc)}
                                data-mongo-doc-delete
                                className="inline-flex items-center gap-1 rounded px-1.5 py-0.5 text-[11px] text-red-600 hover:bg-red-50 disabled:opacity-40 dark:text-red-400 dark:hover:bg-red-950/40"
                              >
                                <Trash2 className="h-3 w-3" aria-hidden />
                                删除
                              </button>
                            </div>
                          )}
                        </div>
                        {isOpen ? (
                          <pre className="max-h-72 overflow-auto p-3 font-mono text-xs leading-5 text-neutral-800 dark:text-neutral-200">
                            {doc.json}
                          </pre>
                        ) : (
                          <div className="truncate px-3 py-1.5 font-mono text-[11px] text-neutral-500">
                            {doc.preview}
                          </div>
                        )}
                      </div>
                    );
                  })}
                </div>
              )}
            </div>

            {/* 底部分页条 */}
            <div className="flex shrink-0 items-center justify-between border-t border-neutral-200 px-3 py-1.5 text-xs text-neutral-500 dark:border-neutral-800">
              <span className="tabular-nums">
                共约 {findPage?.total ?? 0} 条 · 第 {page + 1} 页
                {findPage ? ` · ${findPage.elapsedMs} ms` : ""}
              </span>
              <div className="flex items-center gap-2">
                <Select
                  aria-label="每页条数"
                  value={String(pageSize)}
                  onChange={(event) => {
                    const nextSize = Number(event.target.value);
                    setPageSize(nextSize);
                    setPage(0);
                    void runFind({ nextPage: 0, nextPageSize: nextSize });
                  }}
                  className="h-6 text-[11px]"
                >
                  <option value="20">20 / 页</option>
                  <option value="50">50 / 页</option>
                  <option value="100">100 / 页</option>
                </Select>
                <Button
                  size="sm"
                  disabled={finding || page === 0}
                  onClick={() => {
                    const next = Math.max(0, page - 1);
                    setPage(next);
                    void runFind({ nextPage: next });
                  }}
                >
                  <ChevronLeft className="h-3.5 w-3.5" aria-hidden />
                  上一页
                </Button>
                <Button
                  size="sm"
                  disabled={finding || !findPage?.hasMore}
                  onClick={() => {
                    const next = page + 1;
                    setPage(next);
                    void runFind({ nextPage: next });
                  }}
                >
                  下一页
                  <ChevronRight className="h-3.5 w-3.5" aria-hidden />
                </Button>
              </div>
            </div>
          </div>
        ) : rightTab === "aggregate" ? (
          <div className="flex min-h-0 flex-1 flex-col gap-3 p-4">
            <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-neutral-500">
              <span>
                只读聚合管道即时返回（默认上限 200 条）；末尾含{" "}
                <code className="font-mono">$out</code> / <code className="font-mono">$merge</code>{" "}
                自动进入高风险安全闸门确认；禁止 <code className="font-mono">$where</code> /{" "}
                <code className="font-mono">$function</code>。
              </span>
              <div className="flex items-center gap-1.5">
                {SAMPLE_PIPELINES.map((sample) => (
                  <button
                    key={sample.label}
                    type="button"
                    onClick={() => setPipelineText(sample.json)}
                    className="rounded border border-neutral-200 px-1.5 py-0.5 text-[11px] text-neutral-600 hover:bg-neutral-100 dark:border-neutral-800 dark:text-neutral-300 dark:hover:bg-neutral-800"
                  >
                    {sample.label}
                  </button>
                ))}
                <Button
                  size="sm"
                  variant="primary"
                  disabled={aggRunning}
                  onClick={() => void handleRunAggregate()}
                  data-mongo-agg-run
                >
                  {aggRunning ? (
                    <LoaderCircle className="h-3.5 w-3.5 animate-spin" aria-hidden />
                  ) : (
                    <Play className="h-3.5 w-3.5" aria-hidden />
                  )}
                  执行聚合
                </Button>
              </div>
            </div>

            <TextArea
              rows={7}
              value={pipelineText}
              onChange={(event) => setPipelineText(event.target.value)}
              className="shrink-0 font-mono text-xs leading-5"
              spellCheck={false}
              data-mongo-agg-input
            />

            {aggError && <Alert>{aggError}</Alert>}

            <div
              className="flex min-h-0 flex-1 flex-col gap-2 overflow-y-auto"
              data-mongo-agg-results
            >
              {aggResult && (
                <>
                  <div className="text-xs text-neutral-500 tabular-nums">
                    返回 {aggResult.documents.length} 条结果 · {aggResult.elapsedMs} ms
                    {aggResult.truncated ? "（已按上限截断）" : ""}
                  </div>
                  {aggResult.documents.length === 0 ? (
                    <p className="py-6 text-center text-xs text-neutral-500">聚合结果为空。</p>
                  ) : (
                    aggResult.documents.map((doc, idx) => (
                      <pre
                        key={idx}
                        className="rounded-md border border-neutral-200 bg-neutral-50 p-2.5 font-mono text-xs leading-5 dark:border-neutral-800 dark:bg-neutral-900/60"
                      >
                        {doc.json}
                      </pre>
                    ))
                  )}
                </>
              )}
            </div>
          </div>
        ) : (
          <div className="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto p-4">
            {indexesError && <Alert>{indexesError}</Alert>}
            {indexesLoading ? (
              <div className="flex items-center justify-center gap-2 py-8 text-xs text-neutral-500">
                <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />
                正在读取索引…
              </div>
            ) : (
              <div className="overflow-hidden rounded-md border border-neutral-200 dark:border-neutral-800">
                <table className="w-full border-collapse text-left font-mono text-xs">
                  <thead className="bg-neutral-50 text-neutral-500 dark:bg-neutral-900">
                    <tr>
                      <th className="border-b border-neutral-200 px-3 py-1.5 font-medium dark:border-neutral-800">
                        索引名
                      </th>
                      <th className="border-b border-neutral-200 px-3 py-1.5 font-medium dark:border-neutral-800">
                        键定义
                      </th>
                      <th className="w-24 border-b border-neutral-200 px-3 py-1.5 font-medium dark:border-neutral-800">
                        属性
                      </th>
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-neutral-100 dark:divide-neutral-800/80">
                    {indexes.map((idx) => (
                      <tr key={idx.name}>
                        <td className="px-3 py-1.5 font-medium">{idx.name}</td>
                        <td className="px-3 py-1.5 break-all">{idx.keysJson}</td>
                        <td className="px-3 py-1.5 font-sans text-[11px] text-neutral-500">
                          {[idx.unique && "唯一", idx.sparse && "稀疏"]
                            .filter(Boolean)
                            .join(" · ") || "普通"}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </div>
        )}
      </section>

      {newCollOpen && writable && selectedDb && (
        <MongoNewCollectionDialog
          connectionId={tab.connectionId}
          database={selectedDb}
          onProposed={(proposal, collName) => {
            setNewCollOpen(false);
            setPending({ proposal, selectCollection: collName });
          }}
          onClose={() => setNewCollOpen(false)}
        />
      )}

      {docDialog && collectionWritable && selectedDb && selectedColl && (
        <MongoDocDialog
          connectionId={tab.connectionId}
          database={selectedDb}
          collection={selectedColl}
          editTarget={
            docDialog.mode === "edit"
              ? {
                  idJson: docDialog.idJson,
                  idDisplay: docDialog.idDisplay,
                  initialJson: docDialog.initialJson,
                }
              : undefined
          }
          onProposed={(proposal) => {
            setDocDialog(null);
            setPending({ proposal });
          }}
          onClose={() => setDocDialog(null)}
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
