import type { ReactNode } from "react";
import { Info, OctagonAlert, TriangleAlert, X } from "@/components/ui/icons";
import { cn } from "@/lib/cn";
import { useToastStore } from "@/stores/toast";

type AlertTone = "error" | "warning" | "info";

const ALERT_STYLES: Record<AlertTone, { box: string; icon: typeof Info }> = {
  error: {
    box: "border-red-200 bg-red-50 text-red-900 dark:border-red-900/50 dark:bg-red-950/40 dark:text-red-200",
    icon: OctagonAlert,
  },
  warning: {
    box: "border-amber-200 bg-amber-50 text-amber-900 dark:border-amber-900/50 dark:bg-amber-950/40 dark:text-amber-200",
    icon: TriangleAlert,
  },
  info: {
    box: "border-blue-200 bg-blue-50 text-blue-900 dark:border-blue-900/50 dark:bg-blue-950/40 dark:text-blue-200",
    icon: Info,
  },
};

/** 就地显示的提示条，常用于把后端返回的错误信息直接展示在相关位置。 */
export function Alert({
  tone = "error",
  children,
  action,
  className,
}: {
  tone?: AlertTone;
  children: ReactNode;
  /** 右侧的操作，例如"重试"。 */
  action?: ReactNode;
  className?: string;
}) {
  const Icon = ALERT_STYLES[tone].icon;
  return (
    <div
      role={tone === "error" ? "alert" : "status"}
      className={cn(
        "flex items-start gap-2.5 rounded-md border px-3 py-2 text-[13px] leading-5",
        ALERT_STYLES[tone].box,
        className,
      )}
    >
      <Icon className="mt-0.5 h-4 w-4 shrink-0" aria-hidden />
      <div className="min-w-0 flex-1 break-words">{children}</div>
      {action && <div className="shrink-0">{action}</div>}
    </div>
  );
}

/** 右下角的消息提示。成功和失败都用它，不打断当前操作。 */
export function ToastHost() {
  const toasts = useToastStore((state) => state.toasts);
  const dismiss = useToastStore((state) => state.dismiss);
  if (toasts.length === 0) return null;

  return (
    <div className="pointer-events-none fixed right-4 bottom-8 z-50 flex w-80 flex-col gap-2">
      {toasts.map((toast) => (
        <div
          key={toast.id}
          role="status"
          className={cn(
            "pointer-events-auto flex items-start gap-2 rounded-lg border px-3 py-2 text-[13px] leading-5 shadow-lg",
            toast.tone === "error" &&
              "border-red-300 bg-red-50 text-red-900 dark:border-red-900/60 dark:bg-red-950/70 dark:text-red-100",
            toast.tone === "success" &&
              "border-neutral-200 bg-white text-neutral-900 dark:border-neutral-700 dark:bg-neutral-800 dark:text-neutral-100",
            toast.tone === "info" &&
              "border-neutral-200 bg-white text-neutral-900 dark:border-neutral-700 dark:bg-neutral-800 dark:text-neutral-100",
          )}
        >
          <span className="min-w-0 flex-1 break-words">{toast.message}</span>
          {toast.action && (
            <button
              type="button"
              onClick={() => {
                toast.action?.onClick();
                dismiss(toast.id);
              }}
              className="shrink-0 font-medium text-blue-700 hover:underline dark:text-blue-300"
            >
              {toast.action.label}
            </button>
          )}
          <button
            type="button"
            aria-label="关闭提示"
            onClick={() => dismiss(toast.id)}
            className="shrink-0 text-neutral-500 hover:text-neutral-900 dark:text-neutral-400 dark:hover:text-neutral-100"
          >
            <X className="h-4 w-4" aria-hidden />
          </button>
        </div>
      ))}
    </div>
  );
}
