import { shortcuts } from "@/lib/platform";
import { useTranslate } from "@/lib/useTranslate";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  ChevronRight,
  HardDriveDownload,
  LayoutDashboard,
  LoaderCircle,
  LockKeyhole,
  Network,
  Plus,
  RefreshCw,
  Search,
} from "@/components/ui/icons";
import { IconButton } from "@/components/ui/IconButton";
import { Input } from "@/components/ui/controls";
import { requestRefresh, useRefreshEffect } from "@/app/events";
import { ConfirmCard } from "@/features/safety/ConfirmCard";
import { toastExecuted } from "@/features/safety/undo";
import { cn } from "@/lib/cn";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { DbObject, ManagedKind, Proposal } from "@/lib/types";
import { useScrollMemory, useSessionQuery } from "@/lib/useSessionQuery";
import { toast } from "@/stores/toast";
import { useConnectionsStore } from "@/stores/connections";
import { refreshSession, useWorkspaceStore, type WorkspaceTab } from "@/stores/workspace";
import { BackupDialog } from "./BackupDialog";
import { LoadError } from "./LoadError";
import { CreateObjectDialog } from "./ObjectDialog";
import { isContainer, isRoutine, objectDisplayName, objectIcon, objectKey } from "./objects";

const NO_OBJECTS: DbObject[] = [];

const SELECTED = "bg-[var(--tint)] text-[var(--accent)]";

/** 左侧的对象树：表和视图（各自下面挂着索引和触发器），以及函数与存储过程。 */
export function ObjectTree({ tab }: { tab: WorkspaceTab }) {
  const t = useTranslate();
  const connectionId = tab.connectionId;
  const connectionKind = useConnectionsStore(
    (state) => state.connections.find((c) => c.id === connectionId)?.kind,
  );
  const setObjects = useWorkspaceStore((state) => state.setObjects);
  const selected = useWorkspaceStore((state) => state.selection[connectionId]);
  const select = useWorkspaceStore((state) => state.select);
  const pane = useWorkspaceStore((state) => state.pane[connectionId] ?? "object");
  const setPane = useWorkspaceStore((state) => state.setPane);
  const [query, setQuery] = useState(tab.cache.tree.query);
  const [expanded, setExpanded] = useState(tab.cache.tree.expanded);
  useLayoutEffect(() => {
    tab.cache.tree = { query, expanded };
  }, [tab, query, expanded]);
  const [createOpen, setCreateOpen] = useState(false);
  const [backupOpen, setBackupOpen] = useState(false);
  const [createProposal, setCreateProposal] = useState<Proposal | null>(null);
  const [createRequest, setCreateRequest] = useState<{ kind: ManagedKind; sql: string } | null>(
    null,
  );

  const { data, error, loading, reload } = useSessionQuery(
    tab.cache.objects,
    "objects",
    async () => {
      await tab.cache.invalidating;
      return ipc.listObjects(connectionId, tab.cache.objects.revision);
    },
    tab.cache.previews
      ? async () => {
          const preview = await ipc.metadataPreview(connectionId, "objects");
          return preview?.kind === "objects" ? preview.data : null;
        }
      : undefined,
  );
  const objects = data ?? NO_OBJECTS;
  const treeRef = useRef<HTMLDivElement>(null);
  useScrollMemory(tab.cache, "tree", treeRef, !!data);
  useRefreshEffect(() => refreshSession(connectionId));
  useEffect(() => {
    if (data || error) setObjects(tab, objects);
  }, [data, error, tab, objects, setObjects]);

  const { containers, routines } = useMemo(() => {
    const needle = query.trim().toLowerCase();
    const matches = (object: DbObject) =>
      needle === "" || objectDisplayName(object).toLowerCase().includes(needle);
    const childrenByTable = new Map<string, DbObject[]>();
    for (const child of objects) {
      if (!child.table || isContainer(child) || isRoutine(child)) continue;
      const group = childrenByTable.get(child.table) ?? [];
      group.push(child);
      childrenByTable.set(child.table, group);
    }
    const list = objects.filter(isContainer).flatMap((object) => {
      const allChildren = childrenByTable.get(object.name) ?? NO_OBJECTS;
      const selfMatch = matches(object);
      const children = selfMatch ? allChildren : allChildren.filter(matches);
      if (!selfMatch && children.length === 0) return [];
      return [{ object, children }];
    });
    const routineList = objects.filter((object) => isRoutine(object) && matches(object));
    return { containers: list, routines: routineList };
  }, [objects, query]);

  // 搜索时一律展开：这时能看到的子项都是匹配上的
  const searching = query.trim() !== "";
  const isOpen = (name: string) => searching || expanded.has(name);
  const toggle = (name: string) =>
    setExpanded((previous) => {
      const next = new Set(previous);
      if (next.has(name)) next.delete(name);
      else next.add(name);
      return next;
    });
  const isSelected = (object: DbObject) =>
    selected !== undefined && objectKey(selected) === objectKey(object);
  const topLevelCount = objects.filter((o) => isContainer(o) || isRoutine(o)).length;
  const sampleTable =
    selected?.kind === "table"
      ? selected.name
      : (objects.find((o) => o.kind === "table")?.name ?? null);

  const reproposeCreate = async () => {
    if (!createRequest) return;
    setCreateProposal(null);
    try {
      setCreateProposal(
        await ipc.objectProposeCreate(connectionId, createRequest.kind, createRequest.sql),
      );
    } catch (err) {
      toast(errorMessage(err), "error");
    }
  };

  return (
    <aside
      aria-label={t("tree.title")}
      className="flex w-60 shrink-0 flex-col border-r border-neutral-200 bg-neutral-50/60 dark:border-neutral-800 dark:bg-neutral-950/40"
    >
      <div className="flex h-11 shrink-0 items-center gap-2 border-b border-neutral-200 px-3 dark:border-neutral-800">
        <span className="text-xs font-semibold text-neutral-500 dark:text-neutral-400">
          {t("tree.objects")}
        </span>
        <span className="text-[11px] text-neutral-400 tabular-nums">{topLevelCount}</span>
        {data && loading && (
          <LoaderCircle
            className="h-3 w-3 animate-spin text-neutral-400"
            aria-label={t("tree.refreshing")}
          />
        )}
        <div className="ml-auto flex items-center gap-0.5">
          <IconButton
            icon={LayoutDashboard}
            label={t("tree.overview")}
            onClick={() => {
              setPane(connectionId, "object");
              useWorkspaceStore.getState().clearSelection(connectionId);
            }}
          />
          {!tab.readOnly && (
            <IconButton
              icon={Plus}
              label={t("tree.new")}
              onClick={() => setCreateOpen(true)}
              data-object-create
            />
          )}
          <IconButton
            icon={Network}
            // 只读连接也能看：ER 图只读结构，不写任何东西
            label={pane === "er" ? t("tree.back") : t("tree.er")}
            aria-pressed={pane === "er"}
            onClick={() => setPane(connectionId, pane === "er" ? "object" : "er")}
            data-er-toggle={pane === "er" ? "on" : "off"}
          />
          {connectionKind !== "mssql" && (
            <IconButton
              icon={HardDriveDownload}
              // 外部备份严格只读，只读与可写连接均可打开（SQL Server 请用 T-SQL BACKUP DATABASE）
              label={t("tree.backup")}
              onClick={() => setBackupOpen(true)}
              data-backup-open
            />
          )}
          <IconButton
            icon={RefreshCw}
            label={t("tree.refresh", { shortcut: shortcuts.label("R") })}
            onClick={requestRefresh}
          />
        </div>
      </div>

      <div className="px-3 pt-2">
        <div className="relative">
          <Search
            className="pointer-events-none absolute top-1/2 left-2.5 h-3.5 w-3.5 -translate-y-1/2 text-neutral-400"
            aria-hidden
          />
          <Input
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder={t("tree.filter")}
            aria-label={t("tree.filter")}
            className="w-full h-7 pl-7 text-xs"
          />
        </div>
      </div>

      {tab.readOnly && (
        <p className="mx-3 mt-2 flex items-start gap-1.5 rounded-md bg-amber-500/10 px-2 py-1.5 text-[11px] leading-4 text-amber-800 dark:text-amber-300">
          <LockKeyhole className="mt-px h-3 w-3 shrink-0" aria-hidden />
          {t("tree.readOnly")}
        </p>
      )}

      <div ref={treeRef} className="min-h-0 flex-1 overflow-y-auto px-2 py-2">
        {!data && loading && (
          <p className="flex items-center gap-2 px-2 text-xs text-neutral-500 dark:text-neutral-400">
            <LoaderCircle className="h-3.5 w-3.5 animate-spin" aria-hidden />
            {t("tree.loading")}
          </p>
        )}
        {!data && error && <LoadError error={error} connectionId={connectionId} onRetry={reload} />}
        {data && containers.length === 0 && routines.length === 0 && (
          <p className="px-2 text-xs leading-5 text-neutral-500 dark:text-neutral-400">
            {objects.length === 0 ? t("tree.empty") : t("quick.empty", { query: query.trim() })}
          </p>
        )}
        {data && containers.length > 0 && (
          <ul className="flex flex-col gap-px">
            {containers.map(({ object, children }) => {
              const Icon = objectIcon(object.kind);
              const open = isOpen(object.name);
              return (
                <li key={objectKey(object)}>
                  <div
                    className={cn(
                      "flex items-center rounded-md hover:bg-neutral-200/60 dark:hover:bg-neutral-800",
                      isSelected(object) && SELECTED,
                    )}
                  >
                    <button
                      type="button"
                      aria-label={t(open ? "tree.collapse" : "tree.expand", { name: object.name })}
                      aria-expanded={open}
                      disabled={children.length === 0}
                      onClick={() => toggle(object.name)}
                      className="flex h-6 w-5 shrink-0 items-center justify-center rounded text-neutral-400 hover:text-neutral-700 disabled:invisible dark:hover:text-neutral-200"
                    >
                      <ChevronRight
                        className={cn("h-3.5 w-3.5 transition-transform", open && "rotate-90")}
                        aria-hidden
                      />
                    </button>
                    <button
                      type="button"
                      onClick={() => select(connectionId, object)}
                      className="flex min-w-0 flex-1 items-center gap-1.5 rounded-sm px-1 py-1 text-left text-[13px] focus-visible:outline-2 focus-visible:outline-blue-500"
                    >
                      <Icon className="h-3.5 w-3.5 shrink-0 opacity-70" aria-hidden />
                      <span className="truncate font-mono text-xs">{object.name}</span>
                    </button>
                  </div>
                  {open && children.length > 0 && (
                    <ul className="mb-1 ml-[15px] border-l border-neutral-200 pl-2 dark:border-neutral-800">
                      {children.map((child) => {
                        const ChildIcon = objectIcon(child.kind);
                        return (
                          <li key={objectKey(child)}>
                            <button
                              type="button"
                              title={`${t(`tree.${child.kind}`)} · ${child.name}`}
                              onClick={() => select(connectionId, child)}
                              className={cn(
                                "flex w-full min-w-0 items-center gap-1.5 rounded-sm px-1.5 py-0.5 text-left text-xs hover:bg-neutral-200/60 dark:hover:bg-neutral-800",
                                isSelected(child) && SELECTED,
                              )}
                            >
                              <ChildIcon className="h-3 w-3 shrink-0 opacity-60" aria-hidden />
                              <span className="truncate font-mono">{child.name}</span>
                            </button>
                          </li>
                        );
                      })}
                    </ul>
                  )}
                </li>
              );
            })}
          </ul>
        )}
        {data && routines.length > 0 && (
          <div
            className={cn(
              containers.length > 0 &&
                "mt-3 border-t border-neutral-200 pt-2 dark:border-neutral-800",
            )}
          >
            <p className="mb-1 flex items-center justify-between px-2 text-[11px] font-medium text-neutral-400 dark:text-neutral-500">
              <span>{t("quick.routines")}</span>
              <span className="tabular-nums">{routines.length}</span>
            </p>
            <ul className="flex flex-col gap-px">
              {routines.map((routine) => {
                const Icon = objectIcon(routine.kind);
                const label = objectDisplayName(routine);
                return (
                  <li key={objectKey(routine)}>
                    <button
                      type="button"
                      title={`${t(`tree.${routine.kind}`)} · ${label}`}
                      onClick={() => select(connectionId, routine)}
                      className={cn(
                        "flex w-full min-w-0 items-center gap-1.5 rounded-md px-2 py-1 text-left text-xs hover:bg-neutral-200/60 dark:hover:bg-neutral-800",
                        isSelected(routine) && SELECTED,
                      )}
                    >
                      <Icon className="h-3.5 w-3.5 shrink-0 opacity-70" aria-hidden />
                      <span className="truncate font-mono">{label}</span>
                    </button>
                  </li>
                );
              })}
            </ul>
          </div>
        )}
      </div>

      {backupOpen && (
        <BackupDialog connectionId={connectionId} onClose={() => setBackupOpen(false)} />
      )}
      {createOpen && (
        <CreateObjectDialog
          connectionId={connectionId}
          engine={tab.engine}
          readOnly={tab.readOnly}
          sampleTable={sampleTable}
          onClose={() => setCreateOpen(false)}
          onProposal={(proposal, request) => {
            setCreateOpen(false);
            setCreateRequest(request);
            setCreateProposal(proposal);
          }}
        />
      )}
      {createProposal && (
        <ConfirmCard
          proposal={createProposal}
          onClose={() => setCreateProposal(null)}
          onRepropose={() => void reproposeCreate()}
          onDone={(report) => {
            setCreateProposal(null);
            toastExecuted(connectionId, report, t("tree.created"));
          }}
        />
      )}
    </aside>
  );
}
