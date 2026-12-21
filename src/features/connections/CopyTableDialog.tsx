import { useEffect, useRef, useState } from "react";
import { ArrowRight, CheckCircle2, Copy, LoaderCircle, TriangleAlert } from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Input, Select } from "@/components/ui/controls";
import { Modal } from "@/components/ui/Modal";
import { SegmentedControl, type SegmentedOption } from "@/components/ui/SegmentedControl";
import { requestRefresh } from "@/app/events";
import { ConfirmCard } from "@/features/safety/ConfirmCard";
import { toastExecuted } from "@/features/safety/undo";
import { errorMessage, toAppError } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import {
  isSqlKind,
  type ColumnTypeMapping,
  type CopyCreatePreview,
  type CopyCreateRequest,
  type CopyDataRequest,
  type CopyExistingPreview,
  type CreateColumnSpec,
  type DataColumnSpec,
  type DbObject,
  type ImportProblem,
  type Proposal,
  type SchemaDialect,
} from "@/lib/types";
import { useConnectionsStore } from "@/stores/connections";
import { toast } from "@/stores/toast";
import { useWorkspaceStore } from "@/stores/workspace";

type CopyTargetMode = "create" | "existing";

const MODE_OPTIONS: readonly SegmentedOption<CopyTargetMode>[] = [
  { value: "create", label: "新建目标表" },
  { value: "existing", label: "写入已有表" },
];

const LOAD_MODE_OPTIONS: readonly SegmentedOption<"append" | "replace">[] = [
  { value: "append", label: "追加到现有数据" },
  { value: "replace", label: "先清空再写入" },
];

const DIALECT_LABEL: Readonly<Record<SchemaDialect, string>> = {
  sqlite: "SQLite",
  mysql: "MySQL / MariaDB",
  postgres: "PostgreSQL",
  mssql: "SQL Server",
};

const shortName = (name: string): string => name.split(".").at(-1) ?? name;

function extractProblems(err: unknown): ImportProblem[] {
  const details = toAppError(err).details;
  if (!details || typeof details !== "object") return [];
  const raw = (details as { problems?: unknown }).problems;
  return Array.isArray(raw) ? (raw as ImportProblem[]) : [];
}

/**
 * 跨库复制与类型映射对话框。
 *
 * - 写入方向只由用户显式选择：左侧是只读源表（默认当前表），右侧目标连接初始为空，必须由用户主动选定目标连接。
 * - 支持两种模式：
 *   1. 「新建目标表」：自动做跨方言类型映射（可逐列调整列名、目标类型、NOT NULL、主键与是否包含），
 *      先经安全闸门建表（L2），建表成功后可紧接着经批量写入闸门（`propose_load`，来源 `copy`）复制数据；
 *   2. 「写入已有表」：自动按列名匹配目标表列、提示类型兼容性，选择追加或清空覆盖，经同一条批量写入闸门执行。
 * - 确认卡片渲染在对话框内部，确保为目标库临时打开的连接在用户完成确认前不会被过早断开。
 */
export function CopyTableDialog({
  sourceConnectionId,
  sourceTable,
  onClose,
}: {
  sourceConnectionId: string;
  sourceTable: string;
  onClose: () => void;
}) {
  const connections = useConnectionsStore((state) => state.connections);
  const [targetConnectionId, setTargetConnectionId] = useState("");
  const [mode, setMode] = useState<CopyTargetMode>("create");
  const [targetTables, setTargetTables] = useState<DbObject[]>([]);
  const [loadingTarget, setLoadingTarget] = useState(false);

  // 新建目标表模式状态
  const [targetSchema, setTargetSchema] = useState<string>("");
  /** 单独保留已加载的可选模式列表与默认列，防止表单校验出错把下拉框和列编辑器清空。 */
  const [availableSchemas, setAvailableSchemas] = useState<string[]>([]);
  const [lastColumns, setLastColumns] = useState<ColumnTypeMapping[]>([]);
  const [newTableName, setNewTableName] = useState(() => shortName(sourceTable));
  const [nameEdited, setNameEdited] = useState(false);
  /** 用户手动编辑过的列规格；未编辑时为 null，避免预览回写触发循环。 */
  const [editedColumns, setEditedColumns] = useState<ColumnTypeMapping[] | null>(null);
  const [createPreview, setCreatePreview] = useState<CopyCreatePreview | null>(null);
  const [createdTarget, setCreatedTarget] = useState<{
    table: string;
    mapping: DataColumnSpec[];
    sourceRows: number;
  } | null>(null);

  // 写入已有表模式状态
  const [existingTable, setExistingTable] = useState("");
  const [loadMode, setLoadMode] = useState<"append" | "replace">("append");
  const [existingPreview, setExistingPreview] = useState<CopyExistingPreview | null>(null);
  const [existingMapping, setExistingMapping] = useState<Record<string, string>>({});

  // 通用状态与确认卡片
  const [previewing, setPreviewing] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [problems, setProblems] = useState<ImportProblem[]>([]);
  const [activeProposal, setActiveProposal] = useState<{
    proposal: Proposal;
    step: "create" | "data";
    /** 建表提议发起那一刻冻结的目标信息与列映射，避免确认期间预览变动导致第二步错位。 */
    createSnapshot?: {
      table: string;
      mapping: DataColumnSpec[];
      sourceRows: number;
    };
    repropose: () => Promise<Proposal>;
  } | null>(null);

  const mountedRef = useRef(true);
  const openedHere = useRef(new Set<string>());
  const connectingRef = useRef(new Map<string, Promise<void>>());
  const activeProposalRef = useRef(activeProposal);
  activeProposalRef.current = activeProposal;
  const targetLoadReq = useRef(0);
  const previewReq = useRef(0);
  const nameEditedRef = useRef(false);
  nameEditedRef.current = nameEdited;

  useEffect(() => {
    mountedRef.current = true;
    void useConnectionsStore.getState().load();
    const opened = openedHere.current;
    return () => {
      mountedRef.current = false;
      // 销毁时作废尚未确认的提议，及时清理暂存文件
      const pending = activeProposalRef.current;
      if (pending) void ipc.safetyDiscard(pending.proposal.id).catch(() => {});
      // 只断开本对话框临时打开、且此刻未在工作区标签页里打开的连接
      const openTabs = new Set(useWorkspaceStore.getState().tabs.map((tab) => tab.connectionId));
      for (const id of opened) {
        if (!openTabs.has(id)) void ipc.disconnectDatabase(id).catch(() => {});
      }
      opened.clear();
    };
  }, []);

  const sourceConn = connections.find((c) => c.id === sourceConnectionId);
  const targetConn = connections.find((c) => c.id === targetConnectionId);
  const targetReadOnly = targetConn?.readOnly ?? false;
  const targetIsSqlite = targetConn?.kind === "sqlite";
  const createColumns = editedColumns ?? createPreview?.columns ?? lastColumns;

  // 同一条连接下不允许把自己当成「写入已有表」的目标，避免列表里出现无法提交的自身选项
  const existingTableOptions = targetTables.filter(
    (t) => !(targetConnectionId === sourceConnectionId && t.name === sourceTable),
  );

  // 检查「写入已有表」是否把两列源列映射到了同一目标列
  const duplicateExistingTargets = (() => {
    const counts = new Map<string, number>();
    for (const tgt of Object.values(existingMapping)) {
      if (!tgt) continue;
      counts.set(tgt, (counts.get(tgt) ?? 0) + 1);
    }
    return [...counts.entries()].filter(([, n]) => n > 1).map(([name]) => name);
  })();

  // 切换目标连接：如未打开则临时连接（去重在途连接并在卸载时收尾），列出已有表并重置与目标绑定的草稿
  useEffect(() => {
    const reqId = ++targetLoadReq.current;
    previewReq.current += 1;
    setTargetTables([]);
    setTargetSchema("");
    setAvailableSchemas([]);
    setLastColumns([]);
    setEditedColumns(null);
    setNameEdited(false);
    setCreatePreview(null);
    setCreatedTarget(null);
    setExistingTable("");
    setExistingPreview(null);
    setExistingMapping({});
    setPreviewing(false);
    setError(null);
    setProblems([]);
    if (!targetConnectionId) return;

    void (async () => {
      setLoadingTarget(true);
      try {
        const alreadyOpen = useWorkspaceStore
          .getState()
          .tabs.some((tab) => tab.connectionId === targetConnectionId);
        if (!alreadyOpen && !openedHere.current.has(targetConnectionId)) {
          let inflight = connectingRef.current.get(targetConnectionId);
          if (!inflight) {
            const idToOpen = targetConnectionId;
            inflight = ipc
              .connectDatabase(idToOpen)
              .then(() => {
                if (!mountedRef.current) {
                  const stillInTab = useWorkspaceStore
                    .getState()
                    .tabs.some((tab) => tab.connectionId === idToOpen);
                  if (!stillInTab) void ipc.disconnectDatabase(idToOpen).catch(() => {});
                } else {
                  openedHere.current.add(idToOpen);
                }
              })
              .finally(() => {
                connectingRef.current.delete(idToOpen);
              });
            connectingRef.current.set(idToOpen, inflight);
          }
          await inflight;
        }
        if (!mountedRef.current || targetLoadReq.current !== reqId) return;
        const objects = await ipc.listObjects(targetConnectionId);
        if (!mountedRef.current || targetLoadReq.current !== reqId) return;
        const tables = objects.filter((obj) => obj.kind === "table");
        setTargetTables(tables);
        const candidates = tables.filter(
          (t) => !(targetConnectionId === sourceConnectionId && t.name === sourceTable),
        );
        const preferred =
          candidates.find((t) => shortName(t.name) === shortName(sourceTable))?.name ??
          candidates[0]?.name ??
          "";
        setExistingTable(preferred);
        if (!nameEditedRef.current) {
          const base = shortName(sourceTable);
          const taken = new Set(objects.map((o) => shortName(o.name).toLowerCase()));
          let suggested =
            targetConnectionId === sourceConnectionId || taken.has(base.toLowerCase())
              ? `${base}_copy`
              : base;
          let seq = 2;
          while (taken.has(suggested.toLowerCase()) && seq < 100) {
            suggested = `${base}_copy_${seq}`;
            seq += 1;
          }
          setNewTableName(suggested);
        }
      } catch (err) {
        if (mountedRef.current && targetLoadReq.current === reqId) setError(errorMessage(err));
      } finally {
        if (mountedRef.current && targetLoadReq.current === reqId) setLoadingTarget(false);
      }
    })();
  }, [targetConnectionId, sourceConnectionId, sourceTable]);

  const buildCreateRequest = (): CopyCreateRequest => ({
    sourceConnectionId,
    sourceTable,
    targetConnectionId,
    targetSchema: targetIsSqlite
      ? null
      : targetSchema.trim() || createPreview?.defaultSchema || availableSchemas[0] || null,
    targetTable: newTableName.trim(),
    columns:
      editedColumns && editedColumns.length > 0
        ? editedColumns.map((col): CreateColumnSpec => ({
            sourceName: col.sourceName,
            targetName: col.targetName,
            targetType: col.targetType,
            nullable: col.nullable,
            primaryKey: col.primaryKey,
            include: col.include,
          }))
        : null,
  });

  // 「新建目标表」防抖自动预览：输入变动即刻标为 previewing（锁住提议按钮）
  useEffect(() => {
    if (!targetConnectionId || mode !== "create" || loadingTarget || createdTarget) return;
    const trimmedName = newTableName.trim();
    const reqId = ++previewReq.current;
    if (!trimmedName) {
      setCreatePreview(null);
      setPreviewing(false);
      return;
    }
    setPreviewing(true);
    const timer = window.setTimeout(() => {
      setError(null);
      setProblems([]);
      void ipc
        .copyPreviewCreate({
          sourceConnectionId,
          sourceTable,
          targetConnectionId,
          targetSchema: targetIsSqlite ? null : targetSchema.trim() || null,
          targetTable: trimmedName,
          columns:
            editedColumns && editedColumns.length > 0
              ? editedColumns.map((col) => ({
                  sourceName: col.sourceName,
                  targetName: col.targetName,
                  targetType: col.targetType,
                  nullable: col.nullable,
                  primaryKey: col.primaryKey,
                  include: col.include,
                }))
              : null,
        })
        .then((res) => {
          if (!mountedRef.current || previewReq.current !== reqId) return;
          setCreatePreview(res);
          setAvailableSchemas(res.availableSchemas);
          setLastColumns(res.columns);
        })
        .catch((err) => {
          if (!mountedRef.current || previewReq.current !== reqId) return;
          setCreatePreview(null);
          setError(errorMessage(err));
        })
        .finally(() => {
          if (mountedRef.current && previewReq.current === reqId) setPreviewing(false);
        });
    }, 220);
    return () => window.clearTimeout(timer);
  }, [
    targetConnectionId,
    sourceConnectionId,
    sourceTable,
    mode,
    loadingTarget,
    createdTarget,
    targetIsSqlite,
    targetSchema,
    newTableName,
    editedColumns,
  ]);

  // 「写入已有表」自动预览
  useEffect(() => {
    if (!targetConnectionId || mode !== "existing" || loadingTarget) return;
    const reqId = ++previewReq.current;
    if (!existingTable) {
      setExistingPreview(null);
      setExistingMapping({});
      setPreviewing(false);
      return;
    }
    setPreviewing(true);
    setError(null);
    setProblems([]);
    void ipc
      .copyPreviewExisting(sourceConnectionId, sourceTable, targetConnectionId, existingTable)
      .then((res) => {
        if (!mountedRef.current || previewReq.current !== reqId) return;
        setExistingPreview(res);
        const initial: Record<string, string> = {};
        for (const item of res.mappings) {
          if (item.targetName) initial[item.sourceName] = item.targetName;
        }
        setExistingMapping(initial);
      })
      .catch((err) => {
        if (!mountedRef.current || previewReq.current !== reqId) return;
        setExistingPreview(null);
        setError(errorMessage(err));
      })
      .finally(() => {
        if (mountedRef.current && previewReq.current === reqId) setPreviewing(false);
      });
  }, [targetConnectionId, sourceConnectionId, sourceTable, mode, loadingTarget, existingTable]);

  const updateCreateColumn = (index: number, patch: Partial<ColumnTypeMapping>) => {
    const base = editedColumns ?? createPreview?.columns ?? lastColumns;
    setEditedColumns(
      base.map((col, idx) => {
        if (idx !== index) return col;
        const next = { ...col, ...patch };
        if (patch.targetType !== undefined && patch.targetType.trim() !== col.targetType) {
          next.lossy = false;
          next.note = undefined;
        }
        if (next.primaryKey && !targetIsSqlite) next.nullable = false;
        return next;
      }),
    );
  };

  const proposeCreate = async () => {
    if (!createPreview?.createSql || targetReadOnly || submitting || previewing) return;
    const req = buildCreateRequest();
    const frozenSnapshot = {
      table: createPreview.targetTable,
      mapping: createColumns
        .filter((c) => c.include)
        .map((c) => ({ sourceName: c.sourceName, targetName: c.targetName })),
      sourceRows: createPreview.sourceRows,
    };
    setSubmitting(true);
    setError(null);
    setProblems([]);
    try {
      const proposal = await ipc.copyProposeCreate(req);
      if (!mountedRef.current) {
        void ipc.safetyDiscard(proposal.id).catch(() => {});
        return;
      }
      setActiveProposal({
        proposal,
        step: "create",
        createSnapshot: frozenSnapshot,
        repropose: () => ipc.copyProposeCreate(req),
      });
    } catch (err) {
      if (mountedRef.current) setError(errorMessage(err));
    } finally {
      if (mountedRef.current) setSubmitting(false);
    }
  };

  const proposeData = async (request: CopyDataRequest) => {
    if (targetReadOnly || submitting) return;
    setSubmitting(true);
    setError(null);
    setProblems([]);
    try {
      const proposal = await ipc.copyProposeData(request);
      if (!mountedRef.current) {
        void ipc.safetyDiscard(proposal.id).catch(() => {});
        return;
      }
      setActiveProposal({
        proposal,
        step: "data",
        repropose: () => ipc.copyProposeData(request),
      });
    } catch (err) {
      if (mountedRef.current) {
        setError(errorMessage(err));
        setProblems(extractProblems(err));
      }
    } finally {
      if (mountedRef.current) setSubmitting(false);
    }
  };

  const startCopyIntoCreated = () => {
    if (!createdTarget) return;
    void proposeData({
      sourceConnectionId,
      sourceTable,
      targetConnectionId,
      targetTable: createdTarget.table,
      mapping: createdTarget.mapping,
      mode: "append",
    });
  };

  const startCopyIntoExisting = () => {
    if (!existingPreview || duplicateExistingTargets.length > 0) return;
    const mapping: DataColumnSpec[] = existingPreview.mappings
      .map((item) => ({
        sourceName: item.sourceName,
        targetName: existingMapping[item.sourceName] ?? "",
      }))
      .filter((pair) => pair.targetName !== "");
    void proposeData({
      sourceConnectionId,
      sourceTable,
      targetConnectionId,
      targetTable: existingPreview.targetTable,
      mapping,
      mode: loadMode,
    });
  };

  const reproposeActive = async () => {
    if (!activeProposal || submitting) return;
    const current = activeProposal;
    setActiveProposal(null);
    setSubmitting(true);
    setError(null);
    setProblems([]);
    try {
      const next = await current.repropose();
      if (!mountedRef.current) {
        void ipc.safetyDiscard(next.id).catch(() => {});
        return;
      }
      setActiveProposal({ ...current, proposal: next });
    } catch (err) {
      if (mountedRef.current) {
        setError(errorMessage(err));
        setProblems(extractProblems(err));
      }
    } finally {
      if (mountedRef.current) setSubmitting(false);
    }
  };

  const existingMappedCount = existingPreview
    ? existingPreview.mappings.filter((m) => Boolean(existingMapping[m.sourceName])).length
    : 0;

  const canProposeCreate =
    Boolean(targetConnectionId) &&
    !targetReadOnly &&
    !loadingTarget &&
    !previewing &&
    !submitting &&
    Boolean(createPreview?.createSql) &&
    !createdTarget;

  const canProposeExisting =
    Boolean(targetConnectionId) &&
    !targetReadOnly &&
    !loadingTarget &&
    !previewing &&
    !submitting &&
    Boolean(existingPreview) &&
    (existingPreview?.sourceRows ?? 0) > 0 &&
    existingMappedCount > 0 &&
    duplicateExistingTargets.length === 0;

  const safeClose = () => {
    if (submitting || activeProposal) return;
    onClose();
  };

  const displayedSchema = targetSchema || createPreview?.defaultSchema || availableSchemas[0] || "";

  const footer = (
    <>
      <Button onClick={safeClose} disabled={submitting || Boolean(activeProposal)}>
        {createdTarget ? "仅建表，关闭" : "取消"}
      </Button>
      {mode === "create" && !createdTarget && (
        <Button
          variant="primary"
          disabled={!canProposeCreate}
          onClick={() => void proposeCreate()}
          data-copy-propose-create
        >
          {submitting && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
          1. 在确认卡片上查看建表语句
        </Button>
      )}
      {mode === "create" && createdTarget && createdTarget.sourceRows > 0 && (
        <Button
          variant="primary"
          disabled={targetReadOnly || submitting}
          onClick={startCopyIntoCreated}
          data-copy-propose-data
        >
          {submitting && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
          2. 评估并复制这 {createdTarget.sourceRows} 行数据
        </Button>
      )}
      {mode === "existing" && (
        <Button
          variant="primary"
          disabled={!canProposeExisting}
          onClick={startCopyIntoExisting}
          data-copy-propose-data
        >
          {submitting && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
          在确认卡片上查看写入（{existingPreview?.sourceRows ?? 0} 行）
        </Button>
      )}
    </>
  );

  return (
    <>
      <Modal
        title={
          <span className="flex items-center gap-2">
            <Copy className="h-4 w-4 text-neutral-500 dark:text-neutral-400" aria-hidden />
            <span>跨库复制「{shortName(sourceTable)}」</span>
          </span>
        }
        onClose={safeClose}
        width="max-w-5xl"
        footer={footer}
      >
        <div className="flex flex-col gap-4">
          {/* 写入方向：左只读源表 → 右由用户显式选定的目标 */}
          <section
            className="grid grid-cols-[1fr_auto_1fr] items-center gap-3 rounded-lg border border-neutral-200 p-4 dark:border-neutral-800"
            data-copy-direction="source-to-target"
          >
            <div className="flex min-w-0 flex-col gap-1.5">
              <div className="text-xs font-medium text-neutral-500 dark:text-neutral-400">
                源表（只读，读取结构与数据）
              </div>
              <div className="text-xs text-neutral-600 dark:text-neutral-400">
                连接：
                <span className="font-medium text-neutral-900 dark:text-neutral-100">
                  {sourceConn?.name ?? sourceConnectionId}
                </span>
              </div>
              <div className="truncate font-mono text-xs" title={sourceTable}>
                {sourceTable}
              </div>
            </div>

            <ArrowRight
              className="h-5 w-5 text-neutral-400 dark:text-neutral-500"
              aria-label="数据从左侧源表复制到右侧目标"
            />

            <div className="flex min-w-0 flex-col gap-2">
              <div className="text-xs font-medium text-amber-700 dark:text-amber-300">
                目标库（将被写入，请显式选择）
              </div>
              <label className="flex flex-col gap-1 text-xs text-neutral-600 dark:text-neutral-400">
                目标连接
                <Select
                  aria-label="目标连接"
                  className="h-7 text-xs"
                  value={targetConnectionId}
                  disabled={submitting || Boolean(createdTarget) || Boolean(activeProposal)}
                  onChange={(event) => setTargetConnectionId(event.target.value)}
                  data-copy-target-connection
                >
                  <option value="">请选择目标连接…</option>
                  {connections
                    .filter((conn) => isSqlKind(conn.kind))
                    .map((conn) => (
                      <option key={conn.id} value={conn.id}>
                        {conn.name}
                        {conn.readOnly ? "（只读）" : ""}
                      </option>
                    ))}
                </Select>
              </label>
              {targetReadOnly && (
                <div className="text-xs text-amber-700 dark:text-amber-300">
                  这是只读连接：可以预览映射与语句，但不能执行写入
                </div>
              )}
            </div>
          </section>

          {!targetConnectionId && (
            <div className="rounded-lg border border-dashed border-neutral-200 p-6 text-center text-xs text-neutral-500 dark:border-neutral-800 dark:text-neutral-400">
              请先在右上角选择要写入的目标连接，再配置类型映射或目标表。
            </div>
          )}

          {targetConnectionId && (
            <>
              <div className="flex flex-wrap items-center justify-between gap-3">
                <SegmentedControl
                  ariaLabel="复制方式"
                  value={mode}
                  options={MODE_OPTIONS}
                  onChange={(next) => {
                    if (createdTarget || submitting || activeProposal) return;
                    setMode(next);
                    setError(null);
                    setProblems([]);
                  }}
                />
                {createPreview && mode === "create" && (
                  <span className="text-xs text-neutral-500 dark:text-neutral-400">
                    {DIALECT_LABEL[createPreview.sourceDialect]} →{" "}
                    {DIALECT_LABEL[createPreview.targetDialect]} · 源表 {createPreview.sourceRows}{" "}
                    行
                  </span>
                )}
                {existingPreview && mode === "existing" && (
                  <span className="text-xs text-neutral-500 dark:text-neutral-400">
                    {DIALECT_LABEL[existingPreview.sourceDialect]} →{" "}
                    {DIALECT_LABEL[existingPreview.targetDialect]} · 源表{" "}
                    {existingPreview.sourceRows} 行，目标表现有 {existingPreview.targetRows} 行
                  </span>
                )}
              </div>

              {loadingTarget && (
                <div className="flex items-center gap-2 text-xs text-neutral-500">
                  <LoaderCircle className="h-3.5 w-3.5 animate-spin" aria-hidden />
                  正在连接目标库并读取对象列表…
                </div>
              )}

              {/* 新建目标表模式 */}
              {mode === "create" && !loadingTarget && (
                <div className="flex flex-col gap-3">
                  {createdTarget && (
                    <Alert tone="info">
                      <div className="flex flex-col gap-1">
                        <div className="flex items-center gap-1.5 font-medium">
                          <CheckCircle2 className="h-4 w-4 text-green-600" aria-hidden />
                          <span>目标表「{createdTarget.table}」已创建</span>
                        </div>
                        <div>
                          {createdTarget.sourceRows > 0
                            ? `接下来可点击右下角按钮，将源表的 ${createdTarget.sourceRows} 行数据经安全闸门写入该表；也可直接关闭以仅保留表结构。`
                            : "源表当前没有数据，表结构已复制完成，可以直接关闭。"}
                        </div>
                      </div>
                    </Alert>
                  )}

                  <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                    {!targetIsSqlite && (
                      <label className="flex flex-col gap-1 text-xs text-neutral-600 dark:text-neutral-400">
                        {targetConn?.kind === "postgres" || targetConn?.kind === "mssql"
                          ? "目标模式（Schema）"
                          : "目标数据库"}
                        <Select
                          aria-label="目标模式"
                          className="h-7 font-mono text-xs"
                          value={displayedSchema}
                          disabled={Boolean(createdTarget) || submitting}
                          onChange={(event) => setTargetSchema(event.target.value)}
                          data-copy-target-schema
                        >
                          {availableSchemas.map((schema) => (
                            <option key={schema} value={schema}>
                              {schema}
                            </option>
                          ))}
                        </Select>
                      </label>
                    )}
                    <label className="flex flex-col gap-1 text-xs text-neutral-600 dark:text-neutral-400">
                      新建表名
                      <Input
                        aria-label="新建表名"
                        className="h-7 font-mono text-xs"
                        value={newTableName}
                        disabled={Boolean(createdTarget) || submitting}
                        onChange={(event) => {
                          setNameEdited(true);
                          setNewTableName(event.target.value);
                        }}
                        placeholder="输入新表名"
                        data-copy-new-table
                      />
                    </label>
                  </div>

                  {createColumns.length > 0 && (
                    <div className="overflow-auto rounded-lg border border-neutral-200 dark:border-neutral-800">
                      <table className="w-full border-collapse text-left text-xs">
                        <thead className="bg-neutral-50 text-neutral-500 dark:bg-neutral-900/60 dark:text-neutral-400">
                          <tr className="border-b border-neutral-200 dark:border-neutral-800">
                            <th className="px-2 py-1.5 font-medium">包含</th>
                            <th className="px-2 py-1.5 font-medium">源列（源类型）</th>
                            <th className="px-2 py-1.5 font-medium">目标列名</th>
                            <th className="px-2 py-1.5 font-medium">目标类型（可编辑）</th>
                            <th className="px-2 py-1.5 font-medium">可空</th>
                            <th className="px-2 py-1.5 font-medium">主键</th>
                            <th className="px-2 py-1.5 font-medium">映射说明</th>
                          </tr>
                        </thead>
                        <tbody>
                          {createColumns.map((col, idx) => (
                            <tr
                              key={col.sourceName}
                              className="border-b border-neutral-100 last:border-b-0 dark:border-neutral-800/70"
                            >
                              <td className="px-2 py-1.5">
                                <input
                                  type="checkbox"
                                  aria-label={`包含列 ${col.sourceName}`}
                                  checked={col.include}
                                  disabled={Boolean(createdTarget) || submitting}
                                  onChange={(e) =>
                                    updateCreateColumn(idx, { include: e.target.checked })
                                  }
                                />
                              </td>
                              <td className="px-2 py-1.5 font-mono">
                                <span>{col.sourceName}</span>
                                <span className="ml-1.5 text-neutral-400">
                                  {col.sourceType || "（无类型）"}
                                </span>
                              </td>
                              <td className="px-2 py-1.5">
                                <Input
                                  aria-label={`目标列名 ${col.sourceName}`}
                                  className="h-6 w-36 font-mono text-xs"
                                  value={col.targetName}
                                  disabled={!col.include || Boolean(createdTarget) || submitting}
                                  onChange={(e) =>
                                    updateCreateColumn(idx, { targetName: e.target.value })
                                  }
                                />
                              </td>
                              <td className="px-2 py-1.5">
                                <Input
                                  aria-label={`目标类型 ${col.sourceName}`}
                                  className="h-6 w-44 font-mono text-xs"
                                  value={col.targetType}
                                  disabled={!col.include || Boolean(createdTarget) || submitting}
                                  onChange={(e) =>
                                    updateCreateColumn(idx, { targetType: e.target.value })
                                  }
                                  data-copy-col-type={col.sourceName}
                                />
                              </td>
                              <td className="px-2 py-1.5">
                                <input
                                  type="checkbox"
                                  aria-label={`允许为空 ${col.sourceName}`}
                                  checked={col.nullable}
                                  disabled={
                                    !col.include ||
                                    Boolean(createdTarget) ||
                                    submitting ||
                                    (col.primaryKey && !targetIsSqlite)
                                  }
                                  onChange={(e) =>
                                    updateCreateColumn(idx, { nullable: e.target.checked })
                                  }
                                />
                              </td>
                              <td className="px-2 py-1.5">
                                <input
                                  type="checkbox"
                                  aria-label={`设为主键 ${col.sourceName}`}
                                  checked={col.primaryKey}
                                  disabled={!col.include || Boolean(createdTarget) || submitting}
                                  onChange={(e) =>
                                    updateCreateColumn(idx, { primaryKey: e.target.checked })
                                  }
                                />
                              </td>
                              <td className="max-w-xs px-2 py-1.5 text-[11px] text-neutral-500 dark:text-neutral-400">
                                {col.lossy && (
                                  <span className="mr-1 inline-flex items-center gap-0.5 rounded bg-amber-500/15 px-1 py-0.5 text-[10px] font-medium text-amber-700 dark:text-amber-300">
                                    <TriangleAlert className="h-3 w-3" aria-hidden />
                                    留意
                                  </span>
                                )}
                                {col.note ?? "—"}
                              </td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  )}

                  {createPreview && createPreview.warnings.length > 0 && (
                    <Alert tone="warning">
                      <div className="mb-1 font-medium">建表与类型映射提示</div>
                      <ul className="list-disc pl-4">
                        {createPreview.warnings.map((w, i) => (
                          <li key={i}>{w}</li>
                        ))}
                      </ul>
                    </Alert>
                  )}

                  {createPreview?.createSql && (
                    <div className="flex flex-col gap-1">
                      <div className="text-xs font-medium text-neutral-600 dark:text-neutral-400">
                        将交给安全闸门的建表语句（预览）
                      </div>
                      <pre
                        className="max-h-44 overflow-auto rounded-lg border border-neutral-200 bg-neutral-50 p-3 font-mono text-xs dark:border-neutral-800 dark:bg-neutral-900/60"
                        data-copy-create-sql
                      >
                        {createPreview.createSql}
                      </pre>
                    </div>
                  )}
                </div>
              )}

              {/* 写入已有表模式 */}
              {mode === "existing" && !loadingTarget && (
                <div className="flex flex-col gap-3">
                  <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                    <label className="flex flex-col gap-1 text-xs text-neutral-600 dark:text-neutral-400">
                      目标表
                      <Select
                        aria-label="目标表"
                        className="h-7 font-mono text-xs"
                        value={existingTable}
                        disabled={submitting || existingTableOptions.length === 0}
                        onChange={(event) => setExistingTable(event.target.value)}
                        data-copy-existing-table
                      >
                        {existingTableOptions.length === 0 && (
                          <option value="">（目标库没有其他可选的表）</option>
                        )}
                        {existingTableOptions.map((t) => (
                          <option key={t.name} value={t.name}>
                            {t.name}
                          </option>
                        ))}
                      </Select>
                    </label>
                    <div className="flex flex-col gap-1 text-xs text-neutral-600 dark:text-neutral-400">
                      <span>写入方式</span>
                      <SegmentedControl
                        ariaLabel="写入方式"
                        value={loadMode}
                        options={LOAD_MODE_OPTIONS}
                        onChange={setLoadMode}
                      />
                    </div>
                  </div>

                  {duplicateExistingTargets.length > 0 && (
                    <Alert tone="error">
                      目标列「{duplicateExistingTargets.join("、")}
                      」被映射了多次，请确保每个目标列最多对应一个源列。
                    </Alert>
                  )}

                  {existingPreview && (
                    <>
                      <div className="overflow-auto rounded-lg border border-neutral-200 dark:border-neutral-800">
                        <table className="w-full border-collapse text-left text-xs">
                          <thead className="bg-neutral-50 text-neutral-500 dark:bg-neutral-900/60 dark:text-neutral-400">
                            <tr className="border-b border-neutral-200 dark:border-neutral-800">
                              <th className="px-2.5 py-1.5 font-medium">源列（源类型）</th>
                              <th className="px-2.5 py-1.5 font-medium">写入到目标列</th>
                              <th className="px-2.5 py-1.5 font-medium">兼容性说明</th>
                            </tr>
                          </thead>
                          <tbody>
                            {existingPreview.mappings.map((item) => {
                              const selected = existingMapping[item.sourceName] ?? "";
                              const matchedDefault = selected === (item.targetName ?? "");
                              return (
                                <tr
                                  key={item.sourceName}
                                  className="border-b border-neutral-100 last:border-b-0 dark:border-neutral-800/70"
                                >
                                  <td className="px-2.5 py-1.5 font-mono">
                                    {item.sourceName}
                                    <span className="ml-1.5 text-neutral-400">
                                      {item.sourceType || "（无类型）"}
                                    </span>
                                  </td>
                                  <td className="px-2.5 py-1.5">
                                    <Select
                                      aria-label={`映射源列 ${item.sourceName}`}
                                      className="h-6 w-56 font-mono text-xs"
                                      value={selected}
                                      disabled={submitting}
                                      onChange={(event) =>
                                        setExistingMapping((prev) => ({
                                          ...prev,
                                          [item.sourceName]: event.target.value,
                                        }))
                                      }
                                    >
                                      <option value="">（不复制）</option>
                                      {existingPreview.targetColumns
                                        .filter((c) => !c.generated)
                                        .map((col) => (
                                          <option key={col.name} value={col.name}>
                                            {col.name} ({col.declaredType || "无类型"})
                                          </option>
                                        ))}
                                    </Select>
                                  </td>
                                  <td className="px-2.5 py-1.5 text-[11px] text-neutral-500 dark:text-neutral-400">
                                    {!selected ? (
                                      "跳过此列"
                                    ) : matchedDefault ? (
                                      !item.compatible ? (
                                        <span className="text-amber-700 dark:text-amber-300">
                                          {item.note ?? "类型大类不同，写入时将严格校验"}
                                        </span>
                                      ) : (
                                        (item.note ?? "兼容")
                                      )
                                    ) : (
                                      "已手动改选目标列，评估时将按目标列类型逐行校验"
                                    )}
                                  </td>
                                </tr>
                              );
                            })}
                          </tbody>
                        </table>
                      </div>

                      {existingPreview.warnings.length > 0 && (
                        <Alert tone="warning">
                          <div className="mb-1 font-medium">复制提示</div>
                          <ul className="list-disc pl-4">
                            {existingPreview.warnings.map((w, i) => (
                              <li key={i}>{w}</li>
                            ))}
                          </ul>
                        </Alert>
                      )}
                    </>
                  )}
                </div>
              )}

              {previewing && (
                <div className="flex items-center gap-1.5 text-xs text-neutral-500">
                  <LoaderCircle className="h-3.5 w-3.5 animate-spin" aria-hidden />
                  正在计算映射与预览…
                </div>
              )}

              {error && (
                <Alert tone="error">
                  <div className="mb-1 font-medium">无法继续</div>
                  <div>{error}</div>
                  {problems.length > 0 && (
                    <ul className="mt-2 list-disc pl-4 font-mono text-[11px]">
                      {problems.map((p, idx) => (
                        <li key={idx}>
                          第 {p.row} 行{p.column ? `「${p.column}」` : ""}
                          {p.value !== null ? ` 值「${p.value}」` : " NULL"}：{p.reason}
                        </li>
                      ))}
                    </ul>
                  )}
                </Alert>
              )}
            </>
          )}
        </div>
      </Modal>

      {activeProposal && (
        <ConfirmCard
          proposal={activeProposal.proposal}
          onClose={() => setActiveProposal(null)}
          onRepropose={() => void reproposeActive()}
          onDone={(report) => {
            const current = activeProposal;
            setActiveProposal(null);
            requestRefresh();
            if (current.step === "create" && current.createSnapshot) {
              toast(`已新建目标表「${current.createSnapshot.table}」`, "success");
              setCreatedTarget(current.createSnapshot);
              return;
            }
            toastExecuted(targetConnectionId, report, "跨库复制完成");
            onClose();
          }}
        />
      )}
    </>
  );
}
