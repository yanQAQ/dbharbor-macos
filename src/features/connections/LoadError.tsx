import type { AppError } from "@/lib/error";
import { useWorkspaceStore } from "@/stores/workspace";
import { Alert } from "@/components/ui/Alert";

/**
 * 加载失败时的提示。会话已经不在了（例如编辑过连接配置）就给出"重新连接"，
 * 别的错误给出"重试"。
 */
export function LoadError({
  error,
  connectionId,
  onRetry,
}: {
  error: AppError;
  connectionId: string;
  onRetry: () => void;
}) {
  const reconnecting = error.code === "not_connected";
  const reconnect = () => {
    void useWorkspaceStore.getState().openTab(connectionId);
  };

  return (
    <Alert
      action={
        <button
          type="button"
          onClick={reconnecting ? reconnect : onRetry}
          className="h-7 rounded-md border border-neutral-300 bg-white px-2.5 text-xs font-medium text-neutral-800 hover:bg-neutral-50 dark:border-neutral-700 dark:bg-neutral-900 dark:text-neutral-200 dark:hover:bg-neutral-800"
        >
          {reconnecting ? "重新连接" : "重试"}
        </button>
      }
    >
      {error.message}
    </Alert>
  );
}
