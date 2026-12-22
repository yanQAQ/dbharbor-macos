import { shortcuts } from "@/lib/platform";
import { useEffect } from "react";
import { requestCloseActiveTab, requestFocusChat, requestRefresh } from "@/app/events";
import { NAV_ITEMS } from "@/app/navigation";
import { hasOpenModal } from "@/components/ui/modalStack";
import { undoActiveConnection } from "@/features/safety/undo";
import { useConnectionFormStore } from "@/stores/connectionForm";
import { useUiStore } from "@/stores/ui";
import { useWorkspaceStore } from "@/stores/workspace";

/**
 * 全局快捷键（Windows 用 Ctrl 代替 ⌘）：
 * ⌘, 设置 · ⌘1…⌘6 切换视图 · ⌘N 新建连接 · ⌘T / ⌘K 快速打开 · ⌘W 关闭当前标签 · ⌘R 刷新 ·
 * ⌘L 聚焦 AI 助手的输入框 · ⇧⌘Z 撤销当前连接上最近一次写操作。
 * 输入框中的重做以及长按按键的重复事件不能触发数据库撤销。
 *
 * 焦点所在的控件已经处理过的按键不再管：例如 SQL 编辑器里的 ⇧⌘Z 是"重做输入"，
 * 不能变成去撤销数据库里的写操作。
 */
function isEditableTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  const tag = target.tagName;
  if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return true;
  if (target.isContentEditable) return true;
  return target.closest("[contenteditable='true'], .cm-editor") !== null;
}

export function useGlobalShortcuts(): void {
  const navigate = useUiStore((state) => state.navigate);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.isComposing) return;
      const { helpOpen, setHelpOpen } = useUiStore.getState();
      // 非输入框且无其他弹窗遮挡时，按 `?` 开关帮助与快捷键面板
      if (
        !event.metaKey &&
        !event.ctrlKey &&
        !event.altKey &&
        event.key === "?" &&
        !isEditableTarget(event.target)
      ) {
        if (
          !helpOpen &&
          (hasOpenModal() || document.querySelector("[role='dialog']:not([data-help-modal])"))
        ) {
          return;
        }
        event.preventDefault();
        setHelpOpen(!helpOpen);
        return;
      }
      // 帮助面板打开时屏蔽所有全局 ⌘ 快捷键，防止浏览快捷键清单时误触后台撤销（⇧⌘Z）、关标签或遮挡弹窗
      if (helpOpen || hasOpenModal() || document.querySelector('[role="dialog"]')) return;
      if (!shortcuts.matches(event)) return;
      // ⇧⌘Z：撤销最近一次写操作（不是"重做"）
      if (event.shiftKey) {
        if (event.key.toLowerCase() === "z" && !isEditableTarget(event.target) && !event.repeat) {
          event.preventDefault();
          void undoActiveConnection();
        }
        return;
      }

      switch (event.key.toLowerCase()) {
        case "b":
          event.preventDefault();
          useUiStore.getState().toggleSidebar();
          return;
        case ",":
          event.preventDefault();
          navigate("settings");
          return;
        case "n":
          event.preventDefault();
          useConnectionFormStore.getState().openNew();
          return;
        case "t":
        case "k":
          event.preventDefault();
          useWorkspaceStore.getState().setPickerOpen(true);
          return;
        case "w":
          event.preventDefault();
          requestCloseActiveTab();
          return;
        case "r":
          event.preventDefault();
          requestRefresh();
          return;
        case "l":
          event.preventDefault();
          navigate("ai");
          // 视图切过去要等一帧才挂载
          window.setTimeout(requestFocusChat, 0);
          return;
        default:
          break;
      }

      const item = NAV_ITEMS.find((candidate) => candidate.shortcut === event.key);
      if (item) {
        event.preventDefault();
        navigate(item.id);
      }
    };

    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [navigate]);
}
