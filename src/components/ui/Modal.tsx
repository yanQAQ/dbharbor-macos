import { useTranslate } from "@/lib/useTranslate";
import { useEffect, useId, useRef, type ReactNode } from "react";
import { X } from "@/components/ui/icons";
import { IconButton } from "./IconButton";
import { isTopModal, popModal, pushModal } from "./modalStack";
import { cn } from "@/lib/cn";

interface ModalProps {
  title: ReactNode;
  subtitle?: ReactNode;
  onClose: () => void;
  /** 仅在允许关闭所属标签的弹窗上启用 ⌘W。 */
  onCloseTab?: () => void;
  children: ReactNode;
  /** 右下角或整行底部栏。 */
  footer?: ReactNode;
  /** Tailwind 的最大宽度类，默认 `max-w-lg`。 */
  width?: string;
  /** 关闭按钮无障碍文案，默认「关闭」。 */
  closeLabel?: string;
  /** 可选无障碍标签（当 title 为复合节点时使用）。 */
  ariaLabel?: string;
  /** 自定义内容区域样式（默认 `px-5 py-4`）。 */
  bodyClassName?: string;
  /** 自定义底部栏样式。 */
  footerClassName?: string;
  /** 标记帮助面板供快捷键检测与自动化定位。 */
  dataHelpModal?: boolean;
}

/** 居中的模态对话框。Esc 或点击遮罩关闭，自动管理焦点与 LIFO 层级。 */
export function Modal({
  title,
  subtitle,
  onClose,
  onCloseTab,
  children,
  footer,
  width = "max-w-lg",
  closeLabel,
  ariaLabel,
  bodyClassName,
  footerClassName,
  dataHelpModal,
}: ModalProps) {
  const t = useTranslate();
  // 用 ref 保存最新 onClose，使入栈 / 出栈仅跟随挂载生命周期，避免父组件重渲染把下层弹窗顶到栈顶
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const closeTabRef = useRef(onCloseTab);
  closeTabRef.current = onCloseTab;
  const titleId = useId();
  const dialogRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const previousFocus =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    // 若对话框内部尚无获焦元素，将焦点移入对话容器便于键盘操作
    if (dialogRef.current && !dialogRef.current.contains(document.activeElement)) {
      dialogRef.current.focus();
    }

    const token = Symbol("modal");
    pushModal(token);
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.isComposing || !isTopModal(token)) return;
      if (
        event.metaKey &&
        !event.altKey &&
        !event.ctrlKey &&
        !event.shiftKey &&
        event.key.toLowerCase() === "w"
      ) {
        event.preventDefault();
        closeTabRef.current?.();
        return;
      }
      if (event.key === "Tab") {
        const dialog = dialogRef.current;
        if (!dialog) return;
        const controls = Array.from(
          dialog.querySelectorAll<HTMLElement>(
            'button:enabled,input:enabled,select:enabled,textarea:enabled,a[href],[tabindex="0"],[contenteditable="true"]',
          ),
        ).filter((el) => el.tabIndex >= 0 && el.getClientRects().length);
        const first = controls[0] ?? dialog;
        const last = controls.at(-1) ?? dialog;
        if (
          !dialog.contains(document.activeElement) ||
          document.activeElement === dialog ||
          document.activeElement === (event.shiftKey ? first : last)
        ) {
          event.preventDefault();
          (event.shiftKey ? last : first).focus();
        }
      }
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        onCloseRef.current();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
      popModal(token);
      if (previousFocus && previousFocus.isConnected) {
        previousFocus.focus();
      }
    };
  }, []);

  return (
    <div
      className="fixed inset-0 z-40 flex items-center justify-center bg-neutral-950/30 backdrop-blur-xs p-5"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <div
        ref={dialogRef}
        tabIndex={-1}
        role="dialog"
        aria-modal="true"
        aria-label={ariaLabel}
        aria-labelledby={ariaLabel ? undefined : titleId}
        data-help-modal={dataHelpModal ? "" : undefined}
        className={cn(
          "flex max-h-full w-full flex-col overflow-hidden rounded-2xl border border-neutral-200 bg-white shadow-2xl outline-none dark:border-neutral-800 dark:bg-neutral-900",
          width,
        )}
      >
        <header className="flex shrink-0 items-start justify-between gap-4 border-b border-neutral-200 px-5 py-4 dark:border-neutral-800">
          <div className="min-w-0">
            <h2 id={titleId} className="text-[15px] font-semibold">
              {title}
            </h2>
            {subtitle && (
              <p className="mt-0.5 text-xs text-neutral-500 dark:text-neutral-400">{subtitle}</p>
            )}
          </div>
          <IconButton icon={X} label={closeLabel ?? t("common.close")} onClick={onClose} />
        </header>
        <div className={cn("min-h-0 flex-1 overflow-y-auto px-5 py-4", bodyClassName)}>
          {children}
        </div>
        {footer && (
          <footer
            className={cn(
              "flex shrink-0 items-center justify-end gap-2 border-t border-neutral-200 px-5 py-3 dark:border-neutral-800",
              footerClassName,
            )}
          >
            {footer}
          </footer>
        )}
      </div>
    </div>
  );
}

interface ConfirmDialogProps {
  title: string;
  description: ReactNode;
  confirmLabel: string;
  /** 破坏性操作的确认按钮显示为红色。 */
  destructive?: boolean;
  onConfirm: () => void;
  onClose: () => void;
}

export function ConfirmDialog({
  title,
  description,
  confirmLabel,
  destructive = false,
  onConfirm,
  onClose,
}: ConfirmDialogProps) {
  const t = useTranslate();
  return (
    <Modal
      title={title}
      onClose={onClose}
      width="max-w-md"
      footer={
        <>
          <button
            type="button"
            onClick={onClose}
            className="h-8 rounded-lg px-3 text-[13px] font-medium text-neutral-700 hover:bg-neutral-100 dark:text-neutral-300 dark:hover:bg-neutral-800"
          >
            {t("common.cancel")}
          </button>
          <button
            type="button"
            onClick={onConfirm}
            className={cn(
              "h-8 rounded-lg px-3 text-[13px] font-medium text-white",
              destructive ? "bg-red-600 hover:bg-red-500" : "bg-brand hover:bg-brand-hover",
            )}
          >
            {confirmLabel}
          </button>
        </>
      }
    >
      <p className="text-[13px] leading-6 text-neutral-600 dark:text-neutral-400">{description}</p>
    </Modal>
  );
}
