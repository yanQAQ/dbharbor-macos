import { shortcuts } from "@/lib/platform";
import type { Translator } from "@/lib/i18n";
import { useTranslate } from "@/lib/useTranslate";
import { useCallback, useEffect, useRef, useState } from "react";
import {
  AlignLeft,
  Braces,
  Database,
  Download,
  History,
  LockKeyhole,
  Play,
  Plus,
  Star,
  X,
} from "@/components/ui/icons";
import { useCloseActiveTabEffect, useRefreshEffect } from "@/app/events";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { IconButton } from "@/components/ui/IconButton";
import { ConfirmDialog } from "@/components/ui/Modal";
import { Select } from "@/components/ui/controls";
import { ConfirmCard } from "@/features/safety/ConfirmCard";
import { toastExecuted, undoChange } from "@/features/safety/undo";
import { errorMessage } from "@/lib/error";
import { cn } from "@/lib/cn";
import { toast } from "@/stores/toast";
import { isSqlKind, type ConnectionConfig, type RawRows } from "@/lib/types";
import { useConnectionsStore } from "@/stores/connections";
import {
  flushDrafts,
  useEditorStore,
  type EditorTab,
  type SidePanelName,
  type SplitState,
} from "@/stores/editor";
import { refreshSession, useWorkspaceStore } from "@/stores/workspace";
import { EditorPane } from "./EditorPane";
import { ExportDialog } from "./ExportDialog";
import { JoinDialog } from "@/features/jobs/JoinDialog";
import { BulkDialog } from "@/features/jobs/BulkDialog";
import { execute, ensureConnected, partsFor } from "./run";
import { useSchema } from "./schema";
import { SaveFavoriteDialog, SaveSnippetDialog, SidePanel } from "./SidePanel";
import type { SqlEditorHandle } from "./SqlEditor";
import { isWrite, statementAt, type RunKind, type SqlDialectName } from "./shared";

const DEFAULT_RESULT_HEIGHT = 260;

/** 每个标签只自动连一次：连不上就提示原因，不反复重试。离开编辑器时清掉，下次进来再试。 */
const attempted = new Set<string>();

/** 打开一条连接；连不上时把原因告诉用户（这条标签照样可以编辑，只是执行不了）。 */
function connectNotice(t: Translator, connectionId: string, name: string): void {
  ensureConnected(connectionId).catch((err: unknown) => {
    toast(t("editor.connect", { name, error: errorMessage(err) }), "error");
  });
}

/** 连接的种类就是编辑器要用的 SQL 方言（MariaDB 走 MySQL 的语法）。 */
function dialectOf(kind: string | undefined): SqlDialectName {
  return kind === "mysql" || kind === "postgres" || kind === "mssql" ? kind : "sqlite";
}

/**
 * SQL 编辑器（PLAN 9.1 P4）。标签栏里每个标签选一条连接；文本按语句拆开、逐句交给安全闸门：
 * 只读的直接出结果，写语句弹出确认卡片。这里是界面的入口，执行逻辑在 run.ts。
 */
export function EditorView() {
  const t = useTranslate();
  const tabs = useEditorStore((state) => state.tabs);
  const activeId = useEditorStore((state) => state.activeId);
  const awaiting = useEditorStore((state) => state.awaiting);
  const running = useEditorStore((state) => state.running);
  const runs = useEditorStore((state) => state.runs);
  const splits = useEditorStore((state) => state.splits);
  const sidePanel = useEditorStore((state) => state.sidePanel);
  const hydrated = useEditorStore((state) => state.hydrated);
  const storageError = useEditorStore((state) => state.storageError);
  const setStorageError = useEditorStore((state) => state.setStorageError);
  const connections = useConnectionsStore((state) => state.connections);
  const workspaceTabs = useWorkspaceStore((state) => state.tabs);

  const [resultHeight, setResultHeight] = useState(DEFAULT_RESULT_HEIGHT);
  const [joining, setJoining] = useState<{ connectionId: string; sql: string } | null>(null);
  const [bulk, setBulk] = useState<{ connectionId: string; sql: string } | null>(null);
  const [exporting, setExporting] = useState<{ rows: RawRows; connectionId: string | null } | null>(
    null,
  );
  const [closing, setClosing] = useState<EditorTab | null>(null);
  const [saveFavorite, setSaveFavorite] = useState<string | null>(null);
  const [saveSnippet, setSaveSnippet] = useState<string | null>(null);
  const handles = useRef(new Map<string, SqlEditorHandle>());

  const active = tabs.find((tab) => tab.id === activeId) ?? null;
  const rawConnection = active?.connectionId
    ? (connections.find((candidate) => candidate.id === active.connectionId) ?? null)
    : null;
  const connection = rawConnection && isSqlKind(rawConnection.kind) ? rawConnection : null;
  const sqlConnectionId = connection?.id ?? null;
  const session = workspaceTabs.find((tab) => tab.connectionId === sqlConnectionId);
  const connected = !!session;
  const { schema, defaultSchema } = useSchema(session);

  // 读草稿、读连接清单；离开编辑器或者窗口失焦时把没存的草稿立刻存掉
  useEffect(() => {
    void useEditorStore.getState().hydrate();
    if (!useConnectionsStore.getState().loaded) void useConnectionsStore.getState().load();
    const onBlur = (): void => flushDrafts();
    window.addEventListener("blur", onBlur);
    return () => {
      window.removeEventListener("blur", onBlur);
      flushDrafts();
      attempted.clear();
    };
  }, []);

  // 进到编辑器（或者切到另一个标签）就把这个标签的 SQL 连接打开：补全要靠它，执行也省一步。
  // 非 SQL 连接（如 Redis）绝不在这里自动连接；若旧草稿指向非 SQL 连接则清空其绑定。
  useEffect(() => {
    if (!hydrated || !activeId) return;
    const tab = useEditorStore.getState().tabs.find((candidate) => candidate.id === activeId);
    if (!tab?.connectionId) return;
    const target = connections.find((candidate) => candidate.id === tab.connectionId);
    if (!target) return;
    if (!isSqlKind(target.kind)) {
      useEditorStore.getState().setTab(tab.id, { connectionId: null });
      return;
    }
    if (workspaceTabs.some((candidate) => candidate.connectionId === tab.connectionId)) return;
    const key = `${tab.id}:${tab.connectionId}`;
    if (attempted.has(key)) return;
    attempted.add(key);
    connectNotice(t, tab.connectionId, target.name);
  }, [hydrated, activeId, workspaceTabs, connections, t]);

  const onReady = useCallback((id: string, handle: SqlEditorHandle | null) => {
    if (handle) handles.current.set(id, handle);
    else handles.current.delete(id);
  }, []);

  const selectedOf = (id: string): string => handles.current.get(id)?.selectedText() ?? "";

  const run = (kind: RunKind): void => {
    if (activeId) void execute(kind, activeId, selectedOf(activeId));
  };

  // 存收藏、存片段时默认拿哪段：选中的 > 光标所在的那一句 > 整段
  const snippetSource = (): string => {
    if (!active || !activeId) return "";
    const selected = selectedOf(activeId);
    if (selected.trim() !== "") return selected.trim();
    const split = splits[activeId];
    const index = split ? statementAt(split.parts, active.cursor) : -1;
    return (index >= 0 ? split?.parts[index]?.sql : undefined)?.trim() || active.sql.trim();
  };

  const exportQuery = async () => {
    if (!activeId || !sqlConnectionId) return;
    const selection = selectedOf(activeId);
    try {
      const parts = await partsFor(selection.trim() ? "selection" : "current", activeId, selection);
      if (!parts) return;
      const part = parts[0];
      if (parts.length !== 1 || !part?.isQuery || isWrite(part) || part.refused) {
        toast(t("editor.select"), "info");
        return;
      }
      if (
        useEditorStore.getState().tabs.find((t) => t.id === activeId)?.connectionId ===
        sqlConnectionId
      ) {
        setBulk({ connectionId: sqlConnectionId, sql: part.sql });
      }
    } catch (err) {
      toast(errorMessage(err), "error");
    }
  };
  const newTab = (): void => {
    const id = useEditorStore.getState().addTab();
    window.setTimeout(() => handles.current.get(id)?.focus(), 0);
  };

  /** 在新标签里打开一段 SQL（历史、收藏）。 */
  const openSql = (sql: string, connectionId: string | null, title?: string): void => {
    const id = useEditorStore.getState().addTab({ sql, connectionId, title });
    window.setTimeout(() => handles.current.get(id)?.focus(), 0);
  };

  const insertSql = (sql: string): void => {
    const handle = activeId ? handles.current.get(activeId) : undefined;
    if (!handle) return;
    handle.insertText(sql);
  };

  const pickConnection = (tab: EditorTab, connectionId: string): void => {
    const store = useEditorStore.getState();
    store.setTab(tab.id, { connectionId: connectionId === "" ? null : connectionId });
    // 之前的结果是在另一条连接上跑的，不能留着让人误会；拆分按新连接的方言重新做
    store.setRun(tab.id, null);
    if (connectionId !== "") {
      attempted.add(`${tab.id}:${connectionId}`);
      connectNotice(
        t,
        connectionId,
        connections.find((candidate) => candidate.id === connectionId)?.name ?? t("tab.this"),
      );
    }
  };

  const requestClose = (tab: EditorTab): void => {
    // 空标签直接关；有内容或者正在执行的先问一句：关掉就是丢掉这份草稿（要留着就先存成收藏）
    if (tab.sql.trim() === "" && !running[tab.id]) {
      useEditorStore.getState().closeTab(tab.id);
      return;
    }
    setClosing(tab);
  };

  // ⌘W：走和点标签上的 × 相同的流程
  useCloseActiveTabEffect(
    useCallback(() => {
      const store = useEditorStore.getState();
      const tab = store.tabs.find((candidate) => candidate.id === store.activeId);
      if (tab) {
        if (tab.sql.trim() === "" && !store.running[tab.id]) store.closeTab(tab.id);
        else setClosing(tab);
      }
    }, []),
  );

  // ⌘R：补全用的结构按现在的表重新取（别人改了表结构时用）
  useRefreshEffect(
    useCallback(() => {
      const store = useEditorStore.getState();
      const tab = store.tabs.find((candidate) => candidate.id === store.activeId);
      if (tab?.connectionId) refreshSession(tab.connectionId);
    }, []),
  );

  // 正在等待确认的那句（确认卡片是模态的，同一时间最多一张）
  const pending = Object.entries(awaiting).find(([, value]) => value !== undefined) ?? null;

  const activeSplit = active ? splits[active.id] : undefined;
  const busy = activeId ? running[activeId] === true : false;
  const canRun = hydrated && active !== null && sqlConnectionId !== null && !busy;

  return (
    <div className="flex h-full min-h-0 flex-col" data-editor-view>
      {storageError && (
        <Alert
          tone="warning"
          className="shrink-0 rounded-none border-x-0 border-t-0"
          action={
            <Button size="sm" variant="ghost" onClick={() => setStorageError(null)}>
              {t("editor.dismiss")}
            </Button>
          }
        >
          {t("editor.storage", { error: storageError })}
        </Alert>
      )}
      <TabBar
        tabs={tabs}
        connections={connections}
        activeId={activeId}
        connected={connected}
        engine={
          connected
            ? (workspaceTabs.find((tab) => tab.connectionId === active?.connectionId)?.engine ??
              null)
            : null
        }
        readOnly={connection?.readOnly ?? false}
        sidePanel={sidePanel}
        disabled={busy || pending !== null}
        onActivate={(id) => useEditorStore.getState().setActive(id)}
        onRename={(id, title) =>
          useEditorStore.getState().setTab(id, { title: title.trim() || t("editor.query") })
        }
        onClose={requestClose}
        onAdd={newTab}
        onPick={(id, connectionId) => {
          const tab = tabs.find((candidate) => candidate.id === id);
          if (tab) pickConnection(tab, connectionId);
        }}
        onTogglePanel={(panel) =>
          useEditorStore.getState().setSidePanel(sidePanel === panel ? null : panel)
        }
      />
      <div className="flex min-h-0 flex-1">
        <div className="flex min-w-0 flex-1 flex-col">
          {active ? (
            <>
              <Toolbar
                canRun={canRun}
                onBulk={() => void exportQuery()}
                onJoin={() => {
                  if (sqlConnectionId)
                    setJoining({
                      connectionId: sqlConnectionId,
                      sql:
                        selectedOf(active.id).trim() ||
                        (activeSplit?.doc === active.sql ? snippetSource() : active.sql),
                    });
                }}
                tab={active}
                split={activeSplit}
                onRun={run}
                onFormat={() => activeId && handles.current.get(activeId)?.format()}
                onFavorite={() => setSaveFavorite(snippetSource())}
                onSnippet={() => setSaveSnippet(snippetSource())}
              />
              <div className="flex min-h-0 flex-1 flex-col" data-editor-panes>
                {tabs.map((tab) => (
                  <EditorPane
                    key={tab.id}
                    tab={tab}
                    active={tab.id === activeId}
                    dialect={dialectOf(
                      connections.find((candidate) => candidate.id === tab.connectionId)?.kind,
                    )}
                    schema={tab.connectionId === active.connectionId ? schema : null}
                    defaultSchema={tab.connectionId === active.connectionId ? defaultSchema : null}
                    split={splits[tab.id]}
                    run={runs[tab.id]}
                    resultHeight={resultHeight}
                    onReady={onReady}
                    onRun={run}
                    onResultHeight={setResultHeight}
                    onUndo={(changeId) => void undoChange(changeId, runs[tab.id]?.connectionId)}
                    onExport={(rows, connectionId) => setExporting({ rows, connectionId })}
                  />
                ))}
              </div>
            </>
          ) : hydrated ? (
            <EmptyState onAdd={newTab} />
          ) : null}
        </div>
        {sidePanel && active && (
          <SidePanel
            panel={sidePanel}
            connectionId={active.connectionId}
            onLoad={openSql}
            onInsert={insertSql}
            onClose={() => useEditorStore.getState().setSidePanel(null)}
          />
        )}
      </div>

      {pending && (
        <ConfirmCard
          key={pending[1]?.proposal.id}
          proposal={pending[1]?.proposal}
          onClose={() => pending[1]?.settle("cancelled")}
          onCloseTab={active && pending[0] === active.id ? () => requestClose(active) : undefined}
          onRepropose={() => pending[1]?.settle("repropose")}
          onDone={(report) => {
            const connectionId = pending[1]?.proposal.connectionId;
            pending[1]?.settle(report);
            if (connectionId) toastExecuted(connectionId, report, t("editor.executed"));
          }}
        />
      )}
      {joining && (
        <JoinDialog
          connectionId={joining.connectionId}
          initialSql={joining.sql}
          onClose={() => setJoining(null)}
        />
      )}
      {bulk && (
        <BulkDialog
          connectionId={bulk.connectionId}
          source={{ kind: "query", sql: bulk.sql }}
          onClose={() => setBulk(null)}
        />
      )}
      {exporting && (
        <ExportDialog
          rows={exporting.rows}
          connectionId={exporting.connectionId}
          onClose={() => setExporting(null)}
        />
      )}
      {saveFavorite !== null && (
        <SaveFavoriteDialog
          sql={saveFavorite}
          connectionId={active?.connectionId ?? null}
          connectionName={connection?.name ?? ""}
          onClose={() => setSaveFavorite(null)}
        />
      )}
      {saveSnippet !== null && (
        <SaveSnippetDialog sql={saveSnippet} onClose={() => setSaveSnippet(null)} />
      )}
      {closing && (
        <ConfirmDialog
          title={t("editor.closeTitle")}
          description={
            running[closing.id]
              ? t("editor.runningClose", { name: closing.title })
              : t("editor.closeDraft", { name: closing.title })
          }
          confirmLabel={t("editor.close")}
          destructive
          onConfirm={() => {
            useEditorStore.getState().closeTab(closing.id);
            setClosing(null);
          }}
          onClose={() => setClosing(null)}
        />
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------
// 标签栏
// ---------------------------------------------------------------------------

interface TabBarProps {
  tabs: EditorTab[];
  connections: ConnectionConfig[];
  activeId: string | null;
  /** 当前标签的连接已经打开了。 */
  connected: boolean;
  /** 后端报告的引擎，例如 `SQLite 3.50.4`。 */
  engine: string | null;
  /** 当前标签的连接是只读的。 */
  readOnly: boolean;
  sidePanel: SidePanelName;
  disabled: boolean;
  onActivate: (id: string) => void;
  onRename: (id: string, title: string) => void;
  onClose: (tab: EditorTab) => void;
  onAdd: () => void;
  onPick: (id: string, connectionId: string) => void;
  onTogglePanel: (panel: Exclude<SidePanelName, null>) => void;
}

function TabBar({
  tabs,
  connections,
  activeId,
  connected,
  engine,
  readOnly,
  sidePanel,
  disabled,
  onActivate,
  onRename,
  onClose,
  onAdd,
  onPick,
  onTogglePanel,
}: TabBarProps) {
  const t = useTranslate();
  const active = tabs.find((tab) => tab.id === activeId) ?? null;
  return (
    <div className="flex h-11 shrink-0 items-center gap-1 border-b border-neutral-200 bg-neutral-100/70 px-2 dark:border-neutral-800 dark:bg-neutral-900/60">
      <div
        role="tablist"
        aria-label={t("editor.tabs")}
        className="flex min-w-0 items-center gap-1 overflow-x-auto"
      >
        {tabs.map((tab) => (
          <TabItem
            key={tab.id}
            tab={tab}
            active={tab.id === activeId}
            onActivate={() => onActivate(tab.id)}
            onRename={(title) => onRename(tab.id, title)}
            onClose={() => onClose(tab)}
          />
        ))}
      </div>
      <IconButton icon={Plus} label={t("editor.new")} onClick={onAdd} className="shrink-0" />
      {active && (
        <div className="ml-auto flex shrink-0 items-center gap-2 pl-2">
          <Database size={15} className={connected ? "text-emerald-600" : "text-neutral-400"} />
          <Select
            aria-label={t("editor.connection")}
            title={t("editor.connectionHint")}
            className="h-7 max-w-48 text-xs"
            value={active.connectionId ?? ""}
            disabled={disabled}
            onChange={(event) => onPick(active.id, event.target.value)}
          >
            <option value="">{t("editor.pick")}</option>
            {active.connectionId !== null &&
              !connections.some((item) => item.id === active.connectionId) && (
                <option value={active.connectionId}>{t("tab.removed")}</option>
              )}
            {connections
              .filter((connection) => isSqlKind(connection.kind))
              .map((connection) => (
                <option key={connection.id} value={connection.id}>
                  {connection.name}
                  {connection.readOnly ? t("editor.readonly") : ""}
                </option>
              ))}
          </Select>
          {connected && engine && (
            <span className="text-[11px] text-neutral-500 tabular-nums">{engine}</span>
          )}
          {readOnly && (
            <span
              className="flex items-center gap-1 rounded bg-amber-500/15 px-1.5 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-400"
              title={t("editor.noWrite")}
            >
              <LockKeyhole className="h-3 w-3" aria-hidden />
              {t("home.readonly")}
            </span>
          )}
          <PanelToggle
            icon={History}
            label={t("editor.history")}
            active={sidePanel === "history"}
            onClick={() => onTogglePanel("history")}
          />
          <PanelToggle
            icon={Star}
            label={t("nav.favorites")}
            active={sidePanel === "favorites"}
            onClick={() => onTogglePanel("favorites")}
          />
          <PanelToggle
            icon={Braces}
            label={t("editor.snippets")}
            active={sidePanel === "snippets"}
            onClick={() => onTogglePanel("snippets")}
          />
        </div>
      )}
    </div>
  );
}

function PanelToggle({
  icon: Icon,
  label,
  active,
  onClick,
}: {
  icon: typeof History;
  label: string;
  active: boolean;
  onClick: () => void;
}) {
  return (
    <IconButton
      icon={Icon}
      label={label}
      aria-pressed={active}
      onClick={onClick}
      className={cn(
        active && "bg-neutral-200/80 text-neutral-900 dark:bg-neutral-700 dark:text-neutral-50",
      )}
    />
  );
}

function TabItem({
  tab,
  active,
  onActivate,
  onRename,
  onClose,
}: {
  tab: EditorTab;
  active: boolean;
  onActivate: () => void;
  onRename: (title: string) => void;
  onClose: () => void;
}) {
  const t = useTranslate();
  const [editing, setEditing] = useState<string | null>(null);
  return (
    <div
      role="tab"
      aria-selected={active}
      tabIndex={0}
      title={`${tab.title} · ${t("editor.rename")}`}
      onClick={onActivate}
      onKeyDown={(event) => {
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault();
          onActivate();
        }
      }}
      onDoubleClick={() => setEditing(tab.title)}
      className={cn(
        "group flex h-8 shrink-0 cursor-pointer items-center gap-1.5 rounded-md border px-2.5 text-xs outline-none select-none focus-visible:ring-2 focus-visible:ring-blue-500",
        active
          ? "border-neutral-200 bg-white text-neutral-900 dark:border-neutral-700 dark:bg-neutral-900 dark:text-neutral-100"
          : "border-transparent text-neutral-500 hover:bg-neutral-200/60 hover:text-neutral-800 dark:text-neutral-400 dark:hover:bg-neutral-800/70 dark:hover:text-neutral-200",
      )}
    >
      {editing !== null ? (
        <input
          aria-label={t("editor.tabName")}
          className="h-5 w-32 rounded border border-blue-500 bg-transparent px-1 text-xs outline-none"
          value={editing}
          autoFocus
          onClick={(event) => event.stopPropagation()}
          onDoubleClick={(event) => event.stopPropagation()}
          onChange={(event) => setEditing(event.target.value)}
          onBlur={() => {
            onRename(editing);
            setEditing(null);
          }}
          onKeyDown={(event) => {
            if (event.key === "Enter") {
              onRename(editing);
              setEditing(null);
            } else if (event.key === "Escape") {
              setEditing(null);
            }
            event.stopPropagation();
          }}
        />
      ) : (
        <span className="max-w-40 truncate">{tab.title}</span>
      )}
      {tab.sql.trim() !== "" && editing === null && (
        <span
          className="h-1.5 w-1.5 shrink-0 rounded-full bg-neutral-400 dark:bg-neutral-500"
          aria-hidden
        />
      )}
      <button
        type="button"
        aria-label={t("tab.closeName", { name: tab.title })}
        onClick={(event) => {
          event.stopPropagation();
          onClose();
        }}
        className="ml-0.5 rounded p-0.5 text-neutral-400 opacity-0 hover:bg-neutral-200/70 hover:text-neutral-700 group-hover:opacity-100 focus-visible:opacity-100 dark:hover:bg-neutral-700 dark:hover:text-neutral-200"
      >
        <X className="h-3 w-3" aria-hidden />
      </button>
    </div>
  );
}

// ---------------------------------------------------------------------------
// 工具栏
// ---------------------------------------------------------------------------

function Toolbar({
  canRun,
  onBulk,
  onJoin,
  tab,
  split,
  onRun,
  onFormat,
  onFavorite,
  onSnippet,
}: {
  canRun: boolean;
  onBulk: () => void;
  onJoin: () => void;
  tab: EditorTab;
  split: SplitState | undefined;
  onRun: (kind: RunKind) => void;
  onFormat: () => void;
  onFavorite: () => void;
  onSnippet: () => void;
}) {
  const t = useTranslate();
  const fresh =
    split !== undefined && split.doc === tab.sql && split.connectionId === tab.connectionId;
  // 拆分时就看得出不让执行的语句单独说，不算进"写操作"里
  const writable = split?.parts.filter((part) => isWrite(part) && part.refused === null) ?? [];
  const refused = split?.parts.filter((part) => part.refused !== null) ?? [];
  return (
    <div className="flex min-h-11 shrink-0 flex-wrap items-center gap-1.5 border-b border-neutral-200 bg-white px-3 py-1.5 dark:border-neutral-800 dark:bg-neutral-950">
      <Button
        variant="primary"
        size="sm"
        onClick={() => onRun("current")}
        disabled={!canRun}
        title={t("help.sc.run") + ` (${shortcuts.label("Enter")})`}
        data-run="current"
      >
        <Play className="h-3.5 w-3.5" aria-hidden />
        {t("editor.run")}{" "}
        <kbd className="font-sans text-[10px] opacity-80">{shortcuts.label("Enter")}</kbd>
      </Button>
      <Button
        size="sm"
        onClick={() => onRun("all")}
        disabled={!canRun || !fresh || split.parts.length === 0}
        data-run="all"
      >
        {t("editor.all")}
      </Button>
      <Button
        size="sm"
        title={t("editor.csvHint")}
        onClick={onBulk}
        disabled={!canRun || !tab.sql.trim()}
        data-bulk-export
      >
        <Download className="size-3.5" aria-hidden />
        {t("editor.csv")}
      </Button>
      <Button
        size="sm"
        onClick={onJoin}
        disabled={!canRun}
        title={t("editor.joinHint")}
        data-join-open
      >
        {t("editor.join")}
      </Button>
      <Button
        title={t("help.sc.explain") + ` (${shortcuts.label("E")})`}
        size="sm"
        onClick={() => onRun("explain")}
        disabled={!canRun}
        data-run="explain"
      >
        EXPLAIN
      </Button>
      <span className="mx-1 h-5 w-px bg-neutral-200 dark:bg-neutral-800" aria-hidden />
      <IconButton
        icon={AlignLeft}
        label={t("editor.format") + ` (${shortcuts.label("F", true)})`}
        onClick={onFormat}
      />
      <IconButton
        icon={Star}
        label={t("editor.favorite")}
        onClick={onFavorite}
        disabled={tab.sql.trim() === ""}
      />
      <IconButton
        icon={Braces}
        label={t("editor.snippet")}
        onClick={onSnippet}
        disabled={tab.sql.trim() === ""}
      />
      <div
        className="ml-auto flex min-w-0 items-center gap-2 px-1 text-xs text-neutral-500 dark:text-neutral-400"
        data-split-summary
      >
        {fresh && split.parts.length > 0 && (
          <span className="tabular-nums">
            {t("editor.count", { count: split.parts.length })}
            {writable.length > 0 && " · " + t("editor.writes", { count: writable.length })}
          </span>
        )}
        {fresh && split.error && (
          <span className="truncate text-amber-700 dark:text-amber-400" title={split.error}>
            {t("editor.split")}
          </span>
        )}
        {fresh && refused.length > 0 && (
          <span className="text-red-600 dark:text-red-400" title={refused[0]?.refused ?? ""}>
            {t("editor.refused", { count: refused.length })}
          </span>
        )}
      </div>
    </div>
  );
}

function EmptyState({ onAdd }: { onAdd: () => void }) {
  const t = useTranslate();
  return (
    <div className="flex flex-col items-center justify-center gap-3 p-10 text-center">
      <p className="text-[13px] text-neutral-500 dark:text-neutral-400">{t("editor.empty")}</p>
      <Button variant="primary" onClick={onAdd}>
        <Plus className="h-4 w-4" aria-hidden />
        {t("editor.new")}
      </Button>
    </div>
  );
}
