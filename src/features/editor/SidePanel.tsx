import { useEffect, useState } from "react";
import { Star, Trash2, X } from "@/components/ui/icons";
import { useEditorStore, type SidePanelName } from "@/stores/editor";
import { IconButton } from "@/components/ui/IconButton";
import { Button } from "@/components/ui/Button";
import { Input, Select, TextArea } from "@/components/ui/controls";
import { ConfirmDialog, Modal } from "@/components/ui/Modal";
import { useLoader } from "@/lib/useLoader";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import { isSqlKind, type Favorite, type HistoryEntry, type Snippet } from "@/lib/types";
import { useConnectionsStore } from "@/stores/connections";
import { toast } from "@/stores/toast";
import { formatTime } from "@/features/safety/labels";
import { cn } from "@/lib/cn";

const ALL = "all";

interface SidePanelProps {
  panel: Exclude<SidePanelName, null>;
  /** 当前标签用的连接；没选时为 null。 */
  connectionId: string | null;
  /** 把一段 SQL 放进一个新标签里打开。 */
  onLoad: (sql: string, connectionId: string | null, title?: string) => void;
  /** 把一段 SQL 插到当前编辑器的光标处。 */
  onInsert: (sql: string) => void;
  onClose: () => void;
}

/** 编辑器右侧的栏：查询历史（可搜索）、收藏、片段。 */
export function SidePanel({ panel, connectionId, onLoad, onInsert, onClose }: SidePanelProps) {
  return (
    <aside
      className="flex w-72 shrink-0 flex-col border-l border-neutral-200 bg-neutral-50 dark:border-neutral-800 dark:bg-neutral-950"
      aria-label={panel === "history" ? "查询历史" : panel === "favorites" ? "收藏" : "片段"}
    >
      <header className="flex h-9 shrink-0 items-center gap-1.5 border-b border-neutral-200 px-3 dark:border-neutral-800">
        <span className="text-xs font-medium text-neutral-600 dark:text-neutral-300">
          {panel === "history" ? "查询历史" : panel === "favorites" ? "收藏" : "片段"}
        </span>
        <IconButton icon={X} label="收起侧栏" onClick={onClose} className="ml-auto" />
      </header>
      <div className="min-h-0 flex-1 overflow-y-auto">
        {panel === "history" && <HistoryPanel connectionId={connectionId} onLoad={onLoad} />}
        {panel === "favorites" && <FavoritesPanel connectionId={connectionId} onLoad={onLoad} />}
        {panel === "snippets" && <SnippetsPanel onInsert={onInsert} />}
      </div>
    </aside>
  );
}

const PREVIEW =
  "line-clamp-2 font-mono text-xs leading-5 whitespace-pre-wrap break-words text-neutral-600 dark:text-neutral-400";

function PanelState({ error, empty }: { error: string | null; empty: string }) {
  if (error)
    return <p className="px-3 py-6 text-center text-xs text-red-600 dark:text-red-400">{error}</p>;
  return (
    <p className="px-3 py-6 text-center text-xs text-neutral-400 dark:text-neutral-600">{empty}</p>
  );
}

// ---------------------------------------------------------------------------
// 查询历史
// ---------------------------------------------------------------------------

const OUTCOME_LABEL: Readonly<
  Record<HistoryEntry["outcome"], { text: string; className: string }>
> = {
  ok: { text: "成功", className: "text-green-700 dark:text-green-400" },
  error: { text: "失败", className: "text-red-600 dark:text-red-400" },
  blocked: { text: "被拦下", className: "text-amber-700 dark:text-amber-400" },
  unknown: { text: "结果未知", className: "text-red-600 dark:text-red-400" },
};

function HistoryPanel({
  connectionId,
  onLoad,
}: {
  connectionId: string | null;
  onLoad: SidePanelProps["onLoad"];
}) {
  const connections = useConnectionsStore((state) => state.connections);
  const historyVersion = useEditorStore((state) => state.historyVersion);
  const [search, setSearch] = useState("");
  const [scope, setScope] = useState(connectionId ?? ALL);
  const [needle, setNeedle] = useState("");
  const [confirmClear, setConfirmClear] = useState(false);

  // 搜索词停下来再查，别每敲一个字就过一趟后端
  useEffect(() => {
    const timer = window.setTimeout(() => setNeedle(search), 250);
    return () => window.clearTimeout(timer);
  }, [search]);

  const { data, error, loading, reload } = useLoader(
    () => ipc.editorHistory(scope === ALL ? null : scope, needle, 300),
    JSON.stringify([scope, needle, historyVersion]),
  );

  const clear = async () => {
    setConfirmClear(false);
    try {
      const removed = await ipc.editorHistoryClear(scope === ALL ? null : scope);
      toast(`已清空 ${removed} 条查询历史`, "success");
      reload();
    } catch (err) {
      toast(errorMessage(err), "error");
    }
  };

  const entries = data ?? [];
  return (
    <div className="flex flex-col gap-2 p-2">
      <div className="flex items-center gap-1.5">
        <Input
          aria-label="搜索查询历史"
          placeholder="搜索历史"
          value={search}
          onChange={(event) => setSearch(event.target.value)}
          className="h-7 flex-1 text-xs"
        />
        <IconButton
          icon={Trash2}
          label="清空这段范围里的历史"
          onClick={() => setConfirmClear(true)}
        />
      </div>
      <Select
        aria-label="查询历史的范围"
        wrapperClassName="w-full"
        className="h-7 w-full text-xs"
        value={scope}
        onChange={(event) => setScope(event.target.value)}
      >
        <option value={ALL}>所有连接</option>
        {connections
          .filter((connection) => isSqlKind(connection.kind))
          .map((connection) => (
            <option key={connection.id} value={connection.id}>
              {connection.name}
              {connection.readOnly ? "（只读）" : ""}
            </option>
          ))}
      </Select>
      {error ? (
        <PanelState error={errorMessage(error)} empty="" />
      ) : entries.length === 0 ? (
        <PanelState
          error={null}
          empty={
            loading
              ? "正在读取…"
              : needle.trim() !== ""
                ? "没有找到匹配的记录"
                : "还没有记录。执行过的语句会出现在这里"
          }
        />
      ) : (
        <ul className="flex flex-col gap-1" aria-label="查询历史记录">
          {entries.map((entry) => {
            const outcome = OUTCOME_LABEL[entry.outcome];
            return (
              <li key={entry.id}>
                <button
                  type="button"
                  onClick={() => onLoad(entry.sql, entry.connectionId)}
                  title={`在新标签里打开：\n${entry.sql}`}
                  className="w-full rounded-md border border-transparent px-2 py-1.5 text-left transition-colors hover:border-neutral-200 hover:bg-white dark:hover:border-neutral-700 dark:hover:bg-neutral-900"
                >
                  <span className="flex items-center gap-2 text-[11px] text-neutral-500 dark:text-neutral-400">
                    <span className="tabular-nums">{formatTime(entry.createdAt)}</span>
                    <span className={cn("font-medium", outcome.className)}>{outcome.text}</span>
                    <span className="ml-auto tabular-nums">
                      {entry.rows !== null ? `${entry.rows} 行 · ` : ""}
                      {entry.durationMs} ms
                    </span>
                  </span>
                  <span className={cn("mt-0.5 block", PREVIEW)}>{entry.sql}</span>
                </button>
              </li>
            );
          })}
        </ul>
      )}
      {confirmClear && (
        <ConfirmDialog
          title="清空查询历史？"
          description={
            scope === ALL
              ? "所有连接的查询历史都会删掉，不能恢复。数据库里的数据不受影响。"
              : "这条连接的查询历史会删掉，不能恢复。数据库里的数据不受影响。"
          }
          confirmLabel="清空"
          destructive
          onConfirm={() => void clear()}
          onClose={() => setConfirmClear(false)}
        />
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------
// 收藏
// ---------------------------------------------------------------------------

function FavoritesPanel({
  connectionId,
  onLoad,
}: {
  connectionId: string | null;
  onLoad: SidePanelProps["onLoad"];
}) {
  const { data, error, reload } = useLoader(() => ipc.editorFavorites(), "favorites");
  const favorites = (data ?? []).filter(
    (favorite) => favorite.connectionId === null || favorite.connectionId === connectionId,
  );
  const remove = async (favorite: Favorite) => {
    try {
      await ipc.editorDeleteFavorite(favorite.id);
      reload();
    } catch (err) {
      toast(errorMessage(err), "error");
    }
  };
  return (
    <div className="flex flex-col gap-1 p-2">
      {error ? (
        <PanelState error={errorMessage(error)} empty="" />
      ) : favorites.length === 0 ? (
        <PanelState error={null} empty="还没有收藏。在工具栏点「收藏」把常用的语句存起来" />
      ) : (
        <ul className="flex flex-col gap-1">
          {favorites.map((favorite) => (
            <li key={favorite.id} className="group relative">
              <button
                type="button"
                onClick={() =>
                  onLoad(favorite.sql, favorite.connectionId ?? connectionId, favorite.title)
                }
                title={`在新标签里打开：${favorite.title}`}
                className="w-full rounded-md border border-transparent px-2 py-1.5 pr-8 text-left transition-colors hover:border-neutral-200 hover:bg-white dark:hover:border-neutral-700 dark:hover:bg-neutral-900"
              >
                <span className="flex items-center gap-1.5 text-xs font-medium text-neutral-800 dark:text-neutral-200">
                  <Star className="h-3 w-3 text-amber-500" aria-hidden />
                  <span className="truncate">{favorite.title}</span>
                  {favorite.connectionId === null && (
                    <span className="ml-auto shrink-0 text-[10px] text-neutral-400">所有连接</span>
                  )}
                </span>
                <span className={cn("mt-0.5 block", PREVIEW)}>{favorite.sql}</span>
              </button>
              <IconButton
                icon={X}
                label="删除这条收藏"
                onClick={() => void remove(favorite)}
                className="absolute top-1.5 right-1 opacity-0 group-hover:opacity-100 focus-visible:opacity-100"
              />
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------
// 片段
// ---------------------------------------------------------------------------

function SnippetsPanel({ onInsert }: { onInsert: SidePanelProps["onInsert"] }) {
  const { data, error, reload } = useLoader(() => ipc.editorSnippets(), "snippets");
  const remove = async (snippet: Snippet) => {
    try {
      await ipc.editorDeleteSnippet(snippet.id);
      reload();
    } catch (err) {
      toast(errorMessage(err), "error");
    }
  };
  const snippets = data ?? [];
  return (
    <div className="flex flex-col gap-1 p-2">
      {error ? (
        <PanelState error={errorMessage(error)} empty="" />
      ) : snippets.length === 0 ? (
        <PanelState
          error={null}
          empty="还没有片段。在编辑器里选中一段常用的写法，点工具栏的「片段」存起来"
        />
      ) : (
        <ul className="flex flex-col gap-1">
          {snippets.map((snippet) => (
            <li key={snippet.id} className="group relative">
              <button
                type="button"
                onClick={() => onInsert(snippet.sql)}
                title="插入到光标处"
                className="w-full rounded-md border border-transparent px-2 py-1.5 pr-8 text-left transition-colors hover:border-neutral-200 hover:bg-white dark:hover:border-neutral-700 dark:hover:bg-neutral-900"
              >
                <span className="block truncate text-xs font-medium text-neutral-800 dark:text-neutral-200">
                  {snippet.title}
                </span>
                <span className={cn("mt-0.5 block", PREVIEW)}>{snippet.sql}</span>
              </button>
              <IconButton
                icon={X}
                label="删除这个片段"
                onClick={() => void remove(snippet)}
                className="absolute top-1.5 right-1 opacity-0 group-hover:opacity-100 focus-visible:opacity-100"
              />
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------
// 保存对话框
// ---------------------------------------------------------------------------

const FIELD = "h-7 text-xs";

/** 把一段 SQL 存成收藏。可以只给当前这条连接用，也可以哪条连接都能用。 */
export function SaveFavoriteDialog({
  sql,
  connectionId,
  connectionName,
  onClose,
}: {
  sql: string;
  connectionId: string | null;
  connectionName: string;
  onClose: () => void;
}) {
  const [title, setTitle] = useState("");
  const [scope, setScope] = useState(connectionId ?? ALL);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const save = async () => {
    if (title.trim() === "") {
      setError("给它起个名字");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await ipc.editorSaveFavorite({
        connectionId: scope === ALL ? null : scope,
        title: title.trim(),
        sql,
      });
      toast(`已存为收藏「${title.trim()}」`, "success");
      onClose();
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal
      title="存为收藏"
      onClose={onClose}
      footer={
        <>
          <Button onClick={onClose} disabled={busy}>
            取消
          </Button>
          <Button variant="primary" onClick={() => void save()} disabled={busy}>
            保存
          </Button>
        </>
      }
    >
      <div className="flex flex-col gap-3">
        <label className="block">
          <span className="mb-1 block text-xs font-medium">名称</span>
          <Input
            aria-label="收藏的名称"
            className={FIELD}
            value={title}
            placeholder="例如：最近的订单"
            onChange={(event) => setTitle(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter") void save();
            }}
            autoFocus
          />
        </label>
        <label className="block">
          <span className="mb-1 block text-xs font-medium">在哪条连接下显示</span>
          <Select
            aria-label="收藏的范围"
            wrapperClassName="w-full"
            className={cn(FIELD, "w-full")}
            value={scope}
            onChange={(event) => setScope(event.target.value)}
          >
            <option value={ALL}>所有连接</option>
            {connectionId && <option value={connectionId}>只在「{connectionName}」</option>}
          </Select>
        </label>
        <pre className="max-h-40 overflow-auto rounded-md border border-neutral-200 bg-neutral-50 p-2 font-mono text-xs leading-5 dark:border-neutral-800 dark:bg-neutral-950">
          {sql}
        </pre>
        {error && <p className="text-xs text-red-600 dark:text-red-400">{error}</p>}
      </div>
    </Modal>
  );
}

/** 把一段 SQL 存成片段：以后在任何标签里都能插到光标处。 */
export function SaveSnippetDialog({ sql, onClose }: { sql: string; onClose: () => void }) {
  const [title, setTitle] = useState("");
  const [text, setText] = useState(sql);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const save = async () => {
    if (title.trim() === "") {
      setError("给它起个名字");
      return;
    }
    if (text.trim() === "") {
      setError("片段不能是空的");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await ipc.editorSaveSnippet({ title: title.trim(), sql: text });
      toast(`已存为片段「${title.trim()}」`, "success");
      onClose();
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal
      title="存为片段"
      onClose={onClose}
      footer={
        <>
          <Button onClick={onClose} disabled={busy}>
            取消
          </Button>
          <Button variant="primary" onClick={() => void save()} disabled={busy}>
            保存
          </Button>
        </>
      }
    >
      <div className="flex flex-col gap-3">
        <label className="block">
          <span className="mb-1 block text-xs font-medium">名称</span>
          <Input
            aria-label="片段的名称"
            className={FIELD}
            value={title}
            placeholder="例如：分页查询"
            onChange={(event) => setTitle(event.target.value)}
            autoFocus
          />
        </label>
        <label className="block">
          <span className="mb-1 block text-xs font-medium">内容</span>
          <TextArea
            aria-label="片段的内容"
            className="min-h-32 font-mono text-xs"
            value={text}
            onChange={(event) => setText(event.target.value)}
            spellCheck={false}
          />
        </label>
        {error && <p className="text-xs text-red-600 dark:text-red-400">{error}</p>}
      </div>
    </Modal>
  );
}
