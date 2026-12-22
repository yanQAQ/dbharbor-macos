import { shortcuts } from "@/lib/platform";
import { useTranslate } from "@/lib/useTranslate";
import { useCallback, useRef, useState } from "react";
import { ListFilter, LockKeyhole, Plus, X } from "@/components/ui/icons";
import { useCloseActiveTabEffect } from "@/app/events";
import { ConfirmDialog } from "@/components/ui/Modal";
import { IconButton } from "@/components/ui/IconButton";
import { cn } from "@/lib/cn";
import type { ConnectionConfig } from "@/lib/types";
import { useUiStore } from "@/stores/ui";
import { useConnectionsStore } from "@/stores/connections";
import { usePendingStore } from "@/stores/pendingEdits";
import { useWorkspaceStore, type WorkspaceTab } from "@/stores/workspace";
import { colorDot } from "./colors";
import { ErDiagramView } from "./ErDiagram";
import { ObjectDetail } from "./ObjectDetail";
import { ObjectTree } from "./ObjectTree";
import { MongoWorkspace } from "@/features/mongo/MongoWorkspace";
import { RedisWorkspace } from "@/features/redis/RedisWorkspace";
import { connectionSummary } from "./summary";

/** 已打开连接的工作区：顶部是标签栏，下面左侧对象树、右侧详情。 */
export function Workspace() {
  const t = useTranslate();
  const tabs = useWorkspaceStore((state) => state.tabs);
  const activeId = useWorkspaceStore((state) => state.activeId);
  const setActive = useWorkspaceStore((state) => state.setActive);
  const closeTab = useWorkspaceStore((state) => state.closeTab);
  const setPickerOpen = useWorkspaceStore((state) => state.setPickerOpen);
  const connections = useConnectionsStore((state) => state.connections);
  const pane = useWorkspaceStore((state) =>
    activeId === null ? "object" : (state.pane[activeId] ?? "object"),
  );
  const [closing, setClosing] = useState<{
    connectionId: string;
    name: string;
    pending: number;
  } | null>(null);

  const active = tabs.find((tab) => tab.connectionId === activeId) ?? null;
  const activeConnection = active
    ? connections.find((connection) => connection.id === active.connectionId)
    : undefined;

  const requestClose = (tab: WorkspaceTab) => {
    // 有没提交的修改时先问一句：关闭标签会丢掉它们
    const pending = usePendingStore.getState().countForConnection(tab.connectionId);
    if (pending === 0) {
      void closeTab(tab.connectionId);
      return;
    }
    const name =
      connections.find((connection) => connection.id === tab.connectionId)?.name ?? t("tab.this");
    setClosing({ connectionId: tab.connectionId, name, pending });
  };

  const confirmClose = () => {
    if (!closing) return;
    usePendingStore.getState().clearConnection(closing.connectionId);
    void closeTab(closing.connectionId);
    setClosing(null);
  };

  // ⌘W：走和点标签上的 × 相同的流程（有未提交修改时同样会先确认）
  const requestCloseRef = useRef(requestClose);
  requestCloseRef.current = requestClose;
  useCloseActiveTabEffect(
    useCallback(() => {
      const workspace = useWorkspaceStore.getState();
      const tab = workspace.tabs.find((item) => item.connectionId === workspace.activeId);
      if (tab) requestCloseRef.current(tab);
    }, []),
  );

  return (
    <div className="flex h-full min-h-0 flex-col">
      <TabBar
        tabs={tabs}
        connections={connections}
        activeId={activeId}
        onActivate={setActive}
        onClose={requestClose}
        onAdd={() => setPickerOpen(true)}
      />
      {active && (
        <div className="flex min-h-0 flex-1">
          {activeConnection?.kind === "redis" ? (
            <RedisWorkspace key={`${active.connectionId}:${active.sessionEpoch}`} tab={active} />
          ) : activeConnection?.kind === "mongo" ? (
            <MongoWorkspace key={`${active.connectionId}:${active.sessionEpoch}`} tab={active} />
          ) : (
            <>
              <ObjectTree key={`${active.connectionId}:${active.sessionEpoch}`} tab={active} />
              {pane === "er" ? (
                <ErDiagramView
                  key={`er-${active.connectionId}:${active.sessionEpoch}`}
                  tab={active}
                />
              ) : (
                <ObjectDetail
                  key={`detail-${active.connectionId}:${active.sessionEpoch}`}
                  tab={active}
                />
              )}
            </>
          )}
        </div>
      )}
      {closing && (
        <ConfirmDialog
          title={t("tab.close")}
          description={t("tab.warning", { name: closing.name, count: closing.pending })}
          confirmLabel={t("tab.discard")}
          destructive
          onConfirm={confirmClose}
          onClose={() => setClosing(null)}
        />
      )}
    </div>
  );
}

interface TabBarProps {
  tabs: WorkspaceTab[];
  connections: ConnectionConfig[];
  activeId: string | null;
  onActivate: (connectionId: string) => void;
  onClose: (tab: WorkspaceTab) => void;
  onAdd: () => void;
}

function TabBar({ tabs, connections, activeId, onActivate, onClose, onAdd }: TabBarProps) {
  const t = useTranslate();
  const active = tabs.find((tab) => tab.connectionId === activeId);

  return (
    <div className="flex h-9 shrink-0 items-end gap-1 overflow-x-auto border-b border-neutral-200 bg-neutral-100/70 px-2 dark:border-neutral-800 dark:bg-neutral-900/60">
      <IconButton
        icon={ListFilter}
        label={t("nav.manage")}
        className="mb-0.5 shrink-0"
        onClick={() => useUiStore.getState().showCatalog()}
      />
      <div role="tablist" aria-label={t("tab.open")} className="flex items-end gap-1">
        {tabs.map((tab) => (
          <TabItem
            key={tab.connectionId}
            tab={tab}
            connection={connections.find((connection) => connection.id === tab.connectionId)}
            active={tab.connectionId === activeId}
            onActivate={onActivate}
            onClose={onClose}
          />
        ))}
      </div>
      <IconButton
        icon={Plus}
        label={t("tab.openMore", { shortcut: shortcuts.label("T") })}
        onClick={onAdd}
        className="mb-0.5"
      />
      {active && (
        <div className="ml-auto flex shrink-0 items-center gap-2 pb-1.5 pr-1 text-[11px] text-neutral-500 dark:text-neutral-400">
          <span className="tabular-nums">{active.engine}</span>
          {active.readOnly && (
            <span className="flex items-center gap-1 rounded bg-amber-500/15 px-1.5 py-0.5 font-medium text-amber-700 dark:text-amber-400">
              <LockKeyhole className="h-3 w-3" aria-hidden />
              {t("connections.readonly")}
            </span>
          )}
        </div>
      )}
    </div>
  );
}

interface TabItemProps {
  tab: WorkspaceTab;
  connection: ConnectionConfig | undefined;
  active: boolean;
  onActivate: (connectionId: string) => void;
  onClose: (tab: WorkspaceTab) => void;
}

function TabItem({ tab, connection, active, onActivate, onClose }: TabItemProps) {
  const t = useTranslate();
  const pending = usePendingStore((state) => state.countForConnection(tab.connectionId));
  const name = connection?.name ?? t("tab.removed");

  return (
    <div
      role="tab"
      aria-selected={active}
      tabIndex={0}
      title={connection ? connectionSummary(connection) : undefined}
      onClick={() => onActivate(tab.connectionId)}
      onKeyDown={(event) => {
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault();
          onActivate(tab.connectionId);
        }
      }}
      className={cn(
        "flex h-8 shrink-0 cursor-pointer items-center gap-1.5 rounded-t-md border border-b-0 px-2.5 text-xs outline-none select-none focus-visible:ring-2 focus-visible:ring-blue-500",
        active
          ? "border-neutral-200 bg-white text-neutral-900 dark:border-neutral-700 dark:bg-neutral-900 dark:text-neutral-100"
          : "border-transparent text-neutral-500 hover:bg-neutral-200/60 hover:text-neutral-800 dark:text-neutral-400 dark:hover:bg-neutral-800/70 dark:hover:text-neutral-200",
      )}
    >
      <span className={cn("h-2 w-2 shrink-0 rounded-full", colorDot(connection?.color))} />
      <span className="max-w-44 truncate">{name}</span>
      {connection?.readOnly && (
        <LockKeyhole
          className="h-3 w-3 shrink-0 text-amber-600 dark:text-amber-400"
          aria-label={t("connections.readonly")}
        />
      )}
      {pending > 0 && (
        <span
          className="rounded-full bg-amber-500/15 px-1.5 text-[10px] leading-4 font-medium text-amber-700 tabular-nums dark:text-amber-400"
          title={`${pending} ${t("status.pendingSuffix")}`}
        >
          {pending}
        </span>
      )}
      <button
        type="button"
        aria-label={t("tab.closeName", { name })}
        onClick={(event) => {
          event.stopPropagation();
          onClose(tab);
        }}
        className="ml-0.5 rounded p-0.5 text-neutral-400 hover:bg-neutral-200/70 hover:text-neutral-700 dark:hover:bg-neutral-700 dark:hover:text-neutral-200"
      >
        <X className="h-3 w-3" aria-hidden />
      </button>
    </div>
  );
}
