import { useState, type ReactNode } from "react";
import {
  Copy,
  Database,
  LoaderCircle,
  LockKeyhole,
  Pencil,
  Plus,
  Search,
  Star,
  Trash2,
} from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { IconButton } from "@/components/ui/IconButton";
import { ConfirmDialog } from "@/components/ui/Modal";
import { Input, Select } from "@/components/ui/controls";
import { cn } from "@/lib/cn";
import { errorMessage } from "@/lib/error";
import type { ConnectionConfig } from "@/lib/types";
import { useConnectionFormStore } from "@/stores/connectionForm";
import { useConnectionsStore } from "@/stores/connections";
import { toast } from "@/stores/toast";
import { useRefreshEffect } from "@/app/events";
import { useUiStore } from "@/stores/ui";
import { EngineMark } from "./EngineMark";
import { useOpenConnection } from "./access";
import { useWorkspaceStore } from "@/stores/workspace";
import { CONNECTION_KIND_LABEL, colorDot } from "./colors";
import { connectionSearchText, connectionSummary } from "./summary";

/** 没有打开任何标签时的首页：管理连接，点击即连接。 */
export function ConnectionList() {
  const connections = useConnectionsStore((state) => state.connections);
  const loaded = useConnectionsStore((state) => state.loaded);
  const loadError = useConnectionsStore((state) => state.error);
  const load = useConnectionsStore((state) => state.load);
  const duplicate = useConnectionsStore((state) => state.duplicate);
  const remove = useConnectionsStore((state) => state.remove);
  const tabs = useWorkspaceStore((s) => s.tabs);
  const navigate = useUiStore((s) => s.navigate);
  useRefreshEffect(load);
  const openNew = useConnectionFormStore((state) => state.openNew);
  const openEdit = useConnectionFormStore((state) => state.openEdit);

  const [engine, setEngine] = useState("");
  const [query, setQuery] = useState("");
  const { opening: busyId, open: connect } = useOpenConnection();
  const [pendingDelete, setPendingDelete] = useState<ConnectionConfig | null>(null);

  const needle = query.trim().toLowerCase();
  const matches = (connection: ConnectionConfig) =>
    (!engine || engine === connection.kind) &&
    (needle === "" || connectionSearchText(connection).includes(needle));
  const favorites = connections.filter((connection) => connection.favorite && matches(connection));
  const others = connections.filter((connection) => !connection.favorite && matches(connection));

  const copyConnection = async (connection: ConnectionConfig) => {
    try {
      await duplicate(connection.id);
      toast(`已复制「${connection.name}」`, "success");
    } catch (err) {
      toast(errorMessage(err), "error");
    }
  };

  const confirmDelete = async () => {
    if (!pendingDelete) return;
    try {
      await remove(pendingDelete.id);
      toast(`已删除连接「${pendingDelete.name}」`);
    } catch (err) {
      toast(errorMessage(err), "error");
    } finally {
      setPendingDelete(null);
    }
  };

  const row = (connection: ConnectionConfig) => (
    <ConnectionRow
      key={connection.id}
      connection={connection}
      busy={busyId === connection.id}
      active={tabs.some((tab) => tab.connectionId === connection.id)}
      onConnect={() => void connect(connection.id)}
      onEdit={() => openEdit(connection)}
      onDuplicate={() => void copyConnection(connection)}
      onDelete={() => setPendingDelete(connection)}
    />
  );

  return (
    <div className="h-full overflow-y-auto">
      <div className="mx-auto flex max-w-5xl flex-col gap-5 px-8 py-7">
        <header className="flex items-end justify-between gap-4">
          <div className="min-w-0">
            <h1 className="text-2xl font-semibold">连接管理</h1>
            <p className="mt-1 text-[13px] text-neutral-500 dark:text-neutral-400">
              {connections.length > 0
                ? `${connections.length} 个连接 · 点击即可打开`
                : "选择数据源，浏览和管理数据库"}
            </p>
          </div>
          {tabs.length > 0 && (
            <Button className="ml-auto" onClick={() => navigate("connections")}>
              返回已打开的标签 ({tabs.length})
            </Button>
          )}
          <Button variant="primary" onClick={() => openNew()}>
            <Plus className="h-4 w-4" aria-hidden />
            新建连接
            <span className="ml-0.5 text-[11px] opacity-70">⌘N</span>
          </Button>
        </header>

        {loadError && (
          <Alert action={<RetryButton onClick={() => void load()} />}>{loadError}</Alert>
        )}

        {connections.length > 0 && (
          <div className="flex items-center gap-2">
            <div className="relative min-w-0 flex-1">
              <Search
                className="pointer-events-none absolute top-1/2 left-2.5 h-4 w-4 -translate-y-1/2 text-neutral-400"
                aria-hidden
              />
              <Input
                value={query}
                onChange={(event) => setQuery(event.target.value)}
                placeholder="搜索名称、主机或路径"
                aria-label="搜索连接"
                className="w-full pl-8"
              />
            </div>
            <Select
              aria-label="筛选数据源"
              value={engine}
              onChange={(e) => setEngine(e.target.value)}
            >
              <option value="">全部数据源</option>
              {Object.entries(CONNECTION_KIND_LABEL).map(([kind, label]) => (
                <option key={kind} value={kind}>
                  {label}
                </option>
              ))}
            </Select>
          </div>
        )}

        {!loaded ? (
          <p className="flex items-center gap-2 text-[13px] text-neutral-500 dark:text-neutral-400">
            <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />
            正在读取连接…
          </p>
        ) : connections.length === 0 ? (
          <div className="flex flex-col items-center gap-3 rounded-2xl bg-[var(--soft)] px-6 py-14 text-center">
            <div className="flex h-12 w-12 items-center justify-center rounded-xl bg-brand/10 text-brand dark:bg-blue-500/15 dark:text-blue-400">
              <Database className="h-6 w-6" aria-hidden />
            </div>
            <p className="text-[13px] font-medium">还没有连接</p>
            <p className="max-w-sm text-[13px] leading-6 text-neutral-500 dark:text-neutral-400">
              支持 SQLite、MySQL、PostgreSQL、Redis、MongoDB 和 SQL Server。
              连接配置保存在本机，密码只进系统钥匙串。
            </p>
            <Button variant="primary" onClick={() => openNew()}>
              <Plus className="h-4 w-4" aria-hidden />
              新建连接
            </Button>
          </div>
        ) : favorites.length + others.length === 0 ? (
          <p className="px-1 text-[13px] text-neutral-500 dark:text-neutral-400">
            没有符合条件的连接。
            <button
              className="text-[var(--accent)]"
              onClick={() => {
                setEngine("");
                setQuery("");
              }}
            >
              清除筛选
            </button>
          </p>
        ) : (
          <nav aria-label="连接列表" className="flex flex-col gap-6">
            {favorites.length > 0 && <Group title="收藏">{favorites.map(row)}</Group>}
            {others.length > 0 && (
              <Group title={favorites.length > 0 ? "其他连接" : "全部连接"}>
                {others.map(row)}
              </Group>
            )}
          </nav>
        )}
      </div>

      {pendingDelete && (
        <ConfirmDialog
          title={`删除连接「${pendingDelete.name}」？`}
          description="只移除保存的连接配置和钥匙串里的凭据；数据库本身不会被改动。"
          confirmLabel="删除"
          destructive
          onConfirm={() => void confirmDelete()}
          onClose={() => setPendingDelete(null)}
        />
      )}
    </div>
  );
}

function RetryButton({ onClick }: { onClick: () => void }) {
  return (
    <button
      type="button"
      onClick={onClick}
      className="h-7 rounded-md border border-neutral-300 bg-white px-2.5 text-xs font-medium text-neutral-800 hover:bg-neutral-50 dark:border-neutral-700 dark:bg-neutral-900 dark:text-neutral-200 dark:hover:bg-neutral-800"
    >
      重试
    </button>
  );
}

function Group({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section>
      <h2 className="mb-2 px-1 text-xs font-semibold text-neutral-500 dark:text-neutral-400">
        {title}
      </h2>
      <ul className="flex flex-col gap-2">{children}</ul>
    </section>
  );
}

interface ConnectionRowProps {
  connection: ConnectionConfig;
  active: boolean;
  busy: boolean;
  onConnect: () => void;
  onEdit: () => void;
  onDuplicate: () => void;
  onDelete: () => void;
}

function ConnectionRow({
  connection,
  busy,
  active,
  onConnect,
  onEdit,
  onDuplicate,
  onDelete,
}: ConnectionRowProps) {
  return (
    <li className="group relative flex items-center gap-2 rounded-2xl bg-[var(--soft)] px-4 py-3 transition-colors hover:bg-[var(--hover)]">
      <button
        type="button"
        onClick={onConnect}
        disabled={busy}
        className="flex min-w-0 flex-1 items-center gap-3 rounded text-left focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-blue-500 disabled:cursor-wait"
      >
        <span className="relative">
          <EngineMark kind={connection.kind} />
          <span
            className={cn(
              "absolute bottom-0 right-0 size-2.5 rounded-full border border-white dark:border-neutral-800",
              colorDot(connection.color),
            )}
          />
        </span>
        <span className="min-w-0 flex-1">
          <span className="flex items-center gap-1.5">
            <span className="truncate text-[13px] font-medium">{connection.name}</span>
            <span className="rounded-md bg-[var(--glass)] px-1.5 text-[11px] leading-5 text-neutral-500 dark:text-neutral-400">
              {CONNECTION_KIND_LABEL[connection.kind] ?? connection.kind}
            </span>
            {active && (
              <span className="text-[11px] text-emerald-600 dark:text-emerald-400">已打开</span>
            )}
            {connection.readOnly && (
              <LockKeyhole
                className="h-3 w-3 shrink-0 text-amber-600 dark:text-amber-400"
                aria-label="只读连接"
              />
            )}
            {connection.favorite && (
              <Star solid className="h-3 w-3 shrink-0 text-amber-400" aria-label="已收藏" />
            )}
            {busy && (
              <LoaderCircle
                className="h-3 w-3 shrink-0 animate-spin text-neutral-400"
                aria-hidden
              />
            )}
          </span>
          <span
            className="mt-0.5 block truncate font-mono text-[11px] text-neutral-500 dark:text-neutral-400"
            title={connectionSummary(connection)}
          >
            {connectionSummary(connection)}
          </span>
        </span>
      </button>
      <span className="flex shrink-0 items-center opacity-60 transition-opacity group-focus-within:opacity-100 group-hover:opacity-100">
        <IconButton
          icon={Pencil}
          disabled={active}
          label={active ? "先关闭标签再编辑连接" : "编辑连接"}
          onClick={onEdit}
        />
        <IconButton icon={Copy} label="复制连接" onClick={onDuplicate} />
        <IconButton
          disabled={active}
          icon={Trash2}
          label={active ? "先关闭标签再删除连接" : "删除连接"}
          onClick={onDelete}
        />
      </span>
    </li>
  );
}
