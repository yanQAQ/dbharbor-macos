import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Loading } from "@/components/ui/Loading";
import { AI_ACTION_LABEL } from "@/features/ai/labels";
import { formatTime } from "@/features/safety/labels";
import { ipc } from "@/lib/ipc";
import type { AiEvent } from "@/lib/types";
import { useLoader } from "@/lib/useLoader";
import { useRefreshEffect } from "@/app/events";

/**
 * AI 助手的审计记录（`harbor.db` 的 `ai_events`）：它在这条连接上做过的每一件事——查询、执行计划、
 * 被拦下的语句、写提议和它们的结局。只有结构上的信息：没有行数据，语句里的口令已脱敏，
 * 数据库的报错原文也不在这里。
 */
export function AiEventsPanel({ connectionId }: { connectionId: string }) {
  const { data, error, loading, reload } = useLoader<AiEvent[]>(
    () => ipc.safetyAiEvents(connectionId || null, 500),
    `ai-events|${connectionId}`,
  );
  useRefreshEffect(reload);

  if (error) {
    return (
      <div className="p-4">
        <Alert
          action={
            <Button size="sm" onClick={reload}>
              重试
            </Button>
          }
        >
          {error.message}
        </Alert>
      </div>
    );
  }
  if (!data) return <Loading label="正在读取 AI 记录…" />;
  if (data.length === 0) {
    return (
      <p className="p-10 text-center text-[13px] text-neutral-500 dark:text-neutral-400">
        AI 助手还没有做过任何事
      </p>
    );
  }
  return (
    <div className="h-full overflow-auto p-4" aria-busy={loading} data-ai-events>
      <table className="w-full text-[13px] leading-5">
        <thead className="sticky top-0 bg-neutral-50 text-left text-neutral-500 dark:bg-neutral-950 dark:text-neutral-400">
          <tr>
            <th className="font-medium">时间</th>
            <th className="font-medium">动作</th>
            <th className="font-medium">语句</th>
            <th className="font-medium">说明</th>
            <th className="text-right font-medium">行数</th>
          </tr>
        </thead>
        <tbody>
          {data.map((event) => (
            <tr
              key={event.id}
              className="border-t border-neutral-200 align-top dark:border-neutral-800"
              data-ai-action={event.action}
              data-ai-connection={event.connectionId}
            >
              <td className="whitespace-nowrap pr-4 font-mono text-xs">
                {formatTime(event.createdAt)}
              </td>
              <td className="whitespace-nowrap pr-4">{AI_ACTION_LABEL[event.action]}</td>
              <td className="max-w-md pr-4 font-mono text-xs wrap-anywhere text-neutral-700 dark:text-neutral-300">
                {event.statement ?? "—"}
              </td>
              <td className="max-w-sm pr-4 text-neutral-500 dark:text-neutral-400">
                {event.reason ?? "—"}
                {event.changeId && (
                  <span className="block font-mono text-[11px]" title={event.changeId}>
                    变更 {event.changeId.slice(0, 8)}…
                  </span>
                )}
              </td>
              <td className="text-right tabular-nums">
                {event.rows ?? "—"}
                {event.truncated && "（已截断）"}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      <p className="mt-3 text-xs leading-5 text-neutral-500 dark:text-neutral-400">
        记的是 AI
        助手做过的每一件事，包括被拦下的语句。这里没有行数据：语句里的口令已脱敏，数据库的报错原文不记进来。
      </p>
    </div>
  );
}
