import { useEffect, useState } from "react";
import { LoaderCircle, Square, ChevronDown } from "@/components/ui/icons";
import { Button } from "@/components/ui/Button";
import { useJobs, cancelJob, type RunningJob } from "@/stores/jobs";
import { useUiStore } from "@/stores/ui";
import { useEditorStore } from "@/stores/editor";
import { formatBytes } from "@/features/safety/labels";
import type { JobProgress } from "@/lib/types";

const phaseLabel: Record<JobProgress["phase"], string> = {
  preparing: "正在准备",
  connecting: "正在建立数据库连接",
  queued: "正在等待连接空闲",
  counting: "正在统计总行数",
  executing: "正在等待数据库返回结果",
  indexing: "正在建立右侧索引",
  joining: "正在匹配左右两侧记录",
  writing: "正在写入文件",
  verifying: "正在核对已有分卷",
  finalizing: "正在完成保存",
};

function useNow(enabled = true) {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    if (!enabled) return;
    const tick = () => setNow(Date.now());
    const timer = window.setInterval(tick, 500);
    document.addEventListener("visibilitychange", tick);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", tick);
    };
  }, [enabled]);
  return now;
}
function duration(ms: number) {
  const s = Math.max(0, Math.floor(ms / 1000));
  return [Math.floor(s / 3600), Math.floor(s / 60) % 60, s % 60]
    .map((n) => String(n).padStart(2, "0"))
    .join(":");
}
export function Waiting({ startedAt, label }: { startedAt: number; label: string }) {
  const now = useNow();
  return (
    <div className="flex items-center gap-2 text-xs tabular-nums text-neutral-500" role="status">
      <LoaderCircle className="size-4 animate-spin text-brand" aria-hidden />
      {label} · {duration(now - startedAt)}
    </div>
  );
}

function TaskLine({ job, compact = false }: { job: RunningJob; compact?: boolean }) {
  const now = useNow();
  const elapsed = now - job.startedAt;
  const p = job.progress;
  const title = job.cancelling
    ? "正在请求取消…"
    : job.receiving
      ? "正在接收结果"
      : job.cancelPending
        ? "正在连接，尚未提交 SQL"
        : phaseLabel[p?.phase ?? "preparing"];
  const quietSeconds = Math.floor((now - job.lastChange) / 1000);
  const quiet =
    quietSeconds >= 5 &&
    (p?.phase === "writing" ||
      p?.phase === "verifying" ||
      p?.phase === "indexing" ||
      p?.phase === "joining") &&
    !job.receiving;
  const lag = now - job.lastSeen;
  return (
    <div data-job={job.kind} className="w-full min-w-0 text-left">
      <div className="flex items-center gap-2">
        <LoaderCircle
          className="size-4 shrink-0 animate-spin text-brand motion-reduce:animate-none"
          aria-hidden
        />
        <span
          role="status"
          className="min-w-0 truncate text-xs font-medium text-neutral-800 dark:text-neutral-200"
        >
          {title}
        </span>
        <span className="ml-auto font-mono text-xs tabular-nums text-neutral-500" role="timer">
          {duration(elapsed)}
        </span>
        {!job.receiving && p?.phase !== "finalizing" && (
          <Button
            size="sm"
            variant="ghost"
            disabled={job.cancelling}
            onClick={() => void cancelJob(job.id)}
            title="停止本次读取，服务端可能仍需时间结束"
          >
            <Square className="size-3" aria-hidden />
            取消
          </Button>
        )}
      </div>
      {p && (p.leftRows > 0 || p.rightRows > 0) && (
        <div className="mt-1 flex flex-wrap gap-x-3 text-[11px] tabular-nums text-neutral-500">
          <span>左侧 {p.leftRows.toLocaleString()} 行</span>
          <span>右侧 {p.rightRows.toLocaleString()} 行</span>
          <span>已读 {formatBytes(p.inputBytes)}</span>
          {elapsed > 1000 && (
            <span>平均 {formatBytes(Math.round((p.inputBytes * 1000) / elapsed))}/秒</span>
          )}
          {p.spilled && <span>已使用磁盘索引</span>}
        </div>
      )}
      {p && (p.rows > 0 || p.bytes > 0) && (
        <div className="mt-1 flex flex-wrap gap-x-3 text-[11px] tabular-nums text-neutral-500">
          <span>已处理 {p.rows.toLocaleString()} 行</span>
          {p.bytes > 0 && (
            <span>
              {job.compressed && "压缩前 "}
              {formatBytes(p.bytes)}
            </span>
          )}
          {p.parts > 0 && <span>已完成 {p.parts} 卷</span>}
          {elapsed > 1000 && (
            <span>平均 {Math.round((p.rows * 1000) / elapsed).toLocaleString()} 行/秒</span>
          )}
        </div>
      )}
      {lag > 5000 && !job.cancelPending ? (
        <p className="mt-1 text-xs text-amber-700 dark:text-amber-400">
          {Math.floor(lag / 1000)} 秒未收到后台状态，仍在等待响应。
        </p>
      ) : (
        elapsed >= 3000 && (
          <p className="mt-1 text-xs leading-5 text-neutral-500">
            {quiet
              ? `后台仍在响应，已 ${quietSeconds} 秒没有新批次。`
              : job.cancelPending
                ? "取消后不会提交本次 SQL。"
                : p
                  ? "后台仍在响应。"
                  : "正在等待后台响应。"}
            {!compact && job.kind !== "grid" && "可以切换标签继续工作，完成后会保留结果。"}
          </p>
        )
      )}
    </div>
  );
}

export function JobActivity({ id, compact }: { id: string; compact?: boolean }) {
  const job = useJobs((s) => s.active[id]);
  return job ? <TaskLine job={job} compact={compact} /> : null;
}

function ActivityButton({ tasks }: { tasks: RunningJob[] }) {
  const now = useNow(tasks.length > 0);
  const recent = useJobs((s) => s.recent);
  const open = useJobs((s) => s.open);
  const first = tasks[0];
  if (!open && !recent.length && (!first || now - first.startedAt < 400)) return null;
  return (
    <div className="min-w-0">
      <button
        type="button"
        className="flex max-w-full items-center gap-1.5 rounded px-2 text-brand hover:bg-brand/10"
        aria-expanded={open}
        onClick={() => useJobs.setState({ open: !open })}
      >
        {first ? (
          <>
            <LoaderCircle className="size-3 shrink-0 animate-spin" aria-hidden />
            <span className="truncate">
              后台任务 {tasks.length} · {duration(now - first.startedAt)}
            </span>
          </>
        ) : (
          <span>最近导出 · {recent.length}</span>
        )}
      </button>
      {open && (
        <section
          aria-label="后台任务"
          className="fixed right-5 bottom-9 z-40 max-h-[60vh] w-[360px] max-w-[90vw] overflow-auto rounded-xl border border-neutral-200 bg-white shadow-xl dark:border-neutral-700 dark:bg-neutral-900"
        >
          <div className="flex items-center justify-between px-4 py-2 text-xs font-medium">
            <span>后台任务 · {tasks.length}</span>
            <Button variant="ghost" size="sm" onClick={() => useJobs.setState({ open: false })}>
              <ChevronDown className="size-3.5" aria-hidden />
              收起
            </Button>
          </div>
          {tasks.map((job) => (
            <div
              key={job.id}
              className="border-t border-neutral-200 px-4 py-3 dark:border-neutral-800"
            >
              <div className="mb-1 flex gap-3 text-xs">
                <span className="min-w-0 flex-1 truncate" title={job.title}>
                  {job.title}
                </span>
                {job.tabId && (
                  <button
                    type="button"
                    className="shrink-0 text-brand"
                    onClick={() => {
                      if (job.tabId) useEditorStore.getState().setActive(job.tabId);
                      useUiStore.getState().navigate("editor");
                      useJobs.setState({ open: false });
                    }}
                  >
                    查看查询
                  </button>
                )}
              </div>
              <TaskLine job={job} compact />
            </div>
          ))}
          {recent.length > 0 && (
            <div className="border-t border-neutral-200 px-4 py-2 text-xs dark:border-neutral-800">
              <div className="flex items-center justify-between py-1">
                <span>最近导出</span>
                <button
                  type="button"
                  className="text-brand"
                  onClick={() => useJobs.setState({ recent: [], open: !!first })}
                >
                  清除记录
                </button>
              </div>
              {recent.map((e) => (
                <div className="select-text py-1 break-all" key={e.id}>
                  <span className="mr-2 font-mono text-neutral-500">
                    {new Date(e.finishedAt).toLocaleTimeString()}
                  </span>
                  <span className={e.tone === "error" ? "text-red-500" : ""}>{e.message}</span>
                </div>
              ))}
            </div>
          )}
        </section>
      )}
    </div>
  );
}
export function ActivityCenter() {
  const active = useJobs((s) => s.active);
  const tasks = Object.values(active);
  const history = useJobs((s) => s.recent.length > 0);
  return tasks.length || history ? <ActivityButton tasks={tasks} /> : null;
}
