import { create } from "zustand";
import { ipc } from "@/lib/ipc";
import { errorMessage } from "@/lib/error";
import type { JobProgress } from "@/lib/types";
import { toast, type ToastTone } from "./toast";

interface TaskInfo {
  id: string;
  kind: "query" | "grid" | "export";
  title: string;
  tabId?: string;
  compressed?: boolean;
  // 建连可能由其他标签共享。取消只撤回本次尚未提交的 SQL。
  cancelPending?: () => void;
}
export interface RunningJob extends TaskInfo {
  startedAt: number;
  lastSeen: number;
  lastChange: number;
  receiving: boolean;
  progress: JobProgress | null;
  cancelling: boolean;
}
interface ExportNotice {
  id: string;
  message: string;
  tone: ToastTone;
  finishedAt: number;
}
export const useJobs = create<{
  active: Record<string, RunningJob>;
  open: boolean;
  recent: ExportNotice[];
}>(() => ({
  recent: [],
  active: {},
  open: false,
}));
export function reportExport(message: string, tone: ToastTone) {
  const entry = { id: newJobId(), message, tone, finishedAt: Date.now() };
  // 只保留这次打开应用后的五条记录，不把文件路径写进持久化存储。
  useJobs.setState((s) => ({ recent: [entry, ...s.recent].slice(0, 5) }));
  toast(message, tone);
}
export function newJobId() {
  return crypto.randomUUID?.() ?? `job-${Date.now()}-${Math.random()}`;
}
function patch(id: string, changes: Partial<RunningJob>) {
  const { active } = useJobs.getState();
  const job = active[id];
  if (job) useJobs.setState({ active: { ...active, [id]: { ...job, ...changes } } });
}

export async function cancelJob(id: string) {
  const task = useJobs.getState().active[id];
  if (!task || task.cancelling || task.receiving || task.progress?.phase === "finalizing") return;
  if (task.cancelPending) {
    task.cancelPending();
    return;
  }
  patch(id, { cancelling: true });
  try {
    // IPC 可能在任务登记前送达，短暂重试。不能把“已请求”当成“已取消”。
    for (let i = 0; i < 4; i++) {
      if (!useJobs.getState().active[id] || (await ipc.jobCancel(id))) return;
      await new Promise((resolve) => window.setTimeout(resolve, 150));
    }
    if (useJobs.getState().active[id]) toast("暂未收到取消确认，请稍后重试。", "info");
  } catch (err) {
    toast(errorMessage(err), "error");
  }
  patch(id, { cancelling: false });
}

export async function trackJob<T>(info: TaskInfo, work: () => Promise<T>): Promise<T> {
  const { id } = info;
  const startedAt = Date.now();
  useJobs.setState((state) => ({
    active: {
      ...state.active,
      [id]: {
        ...info,
        startedAt,
        lastSeen: startedAt,
        lastChange: startedAt,
        receiving: false,
        progress: null,
        cancelling: false,
      },
    },
    open: state.open || info.kind === "export",
  }));
  // 快查询零轮询。慢任务最多有一个未返回的状态请求，界面时钟独立运行。
  const poll = async () => {
    try {
      const progress = await ipc.jobProgress(id);
      const previous = useJobs.getState().active[id]?.progress;
      const now = Date.now();
      if (progress) {
        const changed =
          progress.inputBytes !== previous?.inputBytes ||
          progress.rows !== previous?.rows ||
          progress.bytes !== previous?.bytes ||
          progress.phase !== previous?.phase;
        patch(id, {
          progress,
          receiving: false,
          lastSeen: now,
          ...(changed ? { lastChange: now } : {}),
        });
      } else if (previous) {
        patch(id, { receiving: true, lastSeen: now });
      }
    } catch {
      /* 状态读取失败不影响实际请求，界面会提示心跳延迟 */
    }
    if (useJobs.getState().active[id]) timer = window.setTimeout(() => void poll(), 750);
  };
  let timer = info.cancelPending ? undefined : window.setTimeout(() => void poll(), 450);
  try {
    return await work();
  } finally {
    window.clearTimeout(timer);
    const { active, open } = useJobs.getState();
    const next = { ...active };
    delete next[id];
    useJobs.setState({ active: next, open: open && Object.keys(next).length > 0 });
  }
}
