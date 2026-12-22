import { shortcuts } from "@/lib/platform";
import { requestRefresh } from "@/app/events";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { ExecutionReport } from "@/lib/types";
import { toast } from "@/stores/toast";
import { useEditorStore } from "@/stores/editor";
import { useUiStore } from "@/stores/ui";
import { refreshSession, useWorkspaceStore } from "@/stores/workspace";

/**
 * 撤销这条连接上最近一次可以撤销的写操作（⇧⌘Z）。没有可撤销的时返回 null。
 * 撤销本身也是一次留底的写操作：它也会出现在历史里，也能再被撤销。
 */
export async function undoLatest(connectionId: string): Promise<ExecutionReport | null> {
  const last = await ipc.safetyLastUndoable(connectionId);
  if (!last) return null;
  const report = await ipc.safetyUndo(last.id);
  refreshSession(connectionId, true);
  if (useUiStore.getState().activeView === "history") requestRefresh();
  return report;
}

/** 撤销并提示结果。冲突（那一行已经被别处改过）时什么都不改，把原因告诉用户。 */
export async function undoAndToast(connectionId: string): Promise<void> {
  try {
    const report = await undoLatest(connectionId);
    if (report) undoneToast(report, () => void undoAndToast(connectionId));
    else toast("这条连接上没有可以撤销的写操作", "info");
  } catch (err) {
    toast(errorMessage(err), "error");
  }
}

/**
 * 撤销某一次具体的写操作（SQL 编辑器、AI 助手的结果面板上指着的那一次）。按这一次的变更编号去撤，
 * 不是"这条连接上最近的一次"：同一个连接上后来可能又有别的写操作，撤最近的就不是用户指着的那次了。
 * 撤销能不能做由闸门判断（那一行后来被别处改过就报冲突，什么都不动）。撤成了返回 true。
 */
export async function undoChange(changeId: string, connectionId?: string | null): Promise<boolean> {
  try {
    const report = await ipc.safetyUndo(changeId);
    // 结果面板可能已切换连接，不能用当前连接猜测原始目标。
    if (connectionId) refreshSession(connectionId, true);
    else for (const tab of useWorkspaceStore.getState().tabs) tab.cache.rows.clear();
    if (useUiStore.getState().activeView === "history") requestRefresh();
    undoneToast(report, () => void undoActiveConnection());
    return true;
  } catch (err) {
    toast(errorMessage(err), "error");
    return false;
  }
}

function undoneToast(report: ExecutionReport, again: () => void): void {
  toast(
    `已撤销：改回 ${report.rowsAffected} 行`,
    "success",
    // 撤销本身也留着底，刚撤销完它就是最近一次可以撤销的写操作
    report.undoable
      ? { label: `再撤销一次 ${shortcuts.label("Z", true)}`, onClick: again }
      : undefined,
  );
}

/**
 * 当前连接上撤销：焦点不在 SQL 编辑器里时，⇧⌘Z 撤销的是"当前连接"上最近一次写操作。
 * 停在 SQL 编辑器视图时当前连接是编辑器标签选的那一条（结果面板里的"撤销"按钮也走这里），
 * 其余时候是"连接"视图里的当前标签。没有打开的连接时什么也不做。
 */
export function undoActiveConnection(): Promise<void> | undefined {
  const connectionId = activeConnectionId();
  return connectionId ? undoAndToast(connectionId) : undefined;
}

/** 此刻算"当前"的那条连接：SQL 编辑器视图里是编辑器标签的，其余是"连接"视图当前标签的。 */
export function activeConnectionId(): string | null {
  if (useUiStore.getState().activeView === "editor") {
    const editor = useEditorStore.getState();
    const tab = editor.tabs.find((candidate) => candidate.id === editor.activeId);
    if (tab?.connectionId) return tab.connectionId;
  }
  return useWorkspaceStore.getState().activeId;
}

/** 一次写操作执行成功后的提示；可以撤销的带一个"撤销"按钮。 */
export function toastExecuted(connectionId: string, report: ExecutionReport, action: string): void {
  toast(
    `${action}：执行 ${report.statements} 条语句，影响 ${report.rowsAffected} 行`,
    "success",
    report.undoable
      ? {
          label: `撤销 ${shortcuts.label("Z", true)}`,
          onClick: () => void undoAndToast(connectionId),
        }
      : undefined,
  );
}
