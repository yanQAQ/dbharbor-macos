import { currentTranslation } from "@/lib/useTranslate";
import { cancelJob } from "./jobs";
import { create } from "zustand";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { ExecutionReport, Proposal, RawRows, SqlPart } from "@/lib/types";

/** 一个打开着的编辑器标签（也就是一份草稿）。 */
export interface EditorTab {
  id: string;
  /** 在哪条连接上执行；还没选时为 null。 */
  connectionId: string | null;
  title: string;
  sql: string;
  /** 光标位置（UTF-16 码元下标）。 */
  cursor: number;
  updatedAt: number;
}

/** 一次执行里的一句所处的阶段。 */
export type StatementStatus =
  | "pending"
  | "running"
  | "awaiting"
  | "done"
  | "failed"
  | "blocked"
  | "unknown"
  | "cancelled"
  | "skipped";

export interface StatementRun {
  /** 在这次执行里排第几句（从 0 起）。 */
  index: number;
  /** 交给闸门的原文。 */
  sql: string;
  verb: string;
  /** 不是纯读的语句：要先经用户确认才会执行。 */
  write: boolean;
  status: StatementStatus;
  jobId?: string;
  startedAt?: number;
  elapsedMs: number | null;
  /** 只读语句的结果。 */
  result: RawRows | null;
  /** 写语句确认之后的执行报告。 */
  report: ExecutionReport | null;
  /** 闸门或数据库给的说明。 */
  error: string | null;
  /** 提交途中连接断开：没法确认这条语句有没有生效。 */
  unknown: boolean;
}

/** 一次执行（"执行当前语句"是一次只有一句的执行）。 */
export interface Run {
  connectingId?: string;
  startedAt: number;
  id: number;
  connectionId: string | null;
  statements: StatementRun[];
  finished: boolean;
}

/**
 * 确认卡片上用户的决定：执行成功给出报告；`cancelled` 是放弃这次写操作；
 * `repropose` 是提议已经失效（过期、连接重连过），要按现在的数据重新评估这一句。
 */
export type Confirmation = ExecutionReport | "cancelled" | "repropose";

/** 正在等待用户确认的写语句。`settle` 由确认卡片调用，给出 `Confirmation`。 */
export interface Awaiting {
  proposal: Proposal;
  settle: (decision: Confirmation) => void;
}

/** 一个标签的文本按语句拆开的结果。拆分只解析、不执行。 */
export interface SplitState {
  /** 按哪条连接的方言拆的；还没选连接时为 null。 */
  connectionId: string | null;
  /** 拆的是哪份文本：与标签当前的文本一致时才算数。 */
  doc: string;
  parts: SqlPart[];
  /** 整段拆不开时的原因（后端的原话，里面有该怎么办）；能拆开时为 null。 */
  error: string | null;
}

export type SidePanelName = "history" | "favorites" | "snippets" | null;

interface EditorState {
  tabs: EditorTab[];
  activeId: string | null;
  /** 每个标签最近一次执行。 */
  runs: Record<string, Run>;
  /** 每个标签当前的拆分结果（防抖之后更新）。 */
  splits: Record<string, SplitState>;
  /** 每个标签正在等待确认的写语句。 */
  awaiting: Record<string, Awaiting>;
  /** 每个标签是否正在执行（含等待确认）。 */
  running: Record<string, boolean>;
  sidePanel: SidePanelName;
  /** 查询历史有了新记录：侧栏据此刷新。 */
  historyVersion: number;
  /** 草稿已经从本地存储读出来过。 */
  hydrated: boolean;
  /** 本地存储不可用时记下原因（草稿、历史都存不了），界面上说明。 */
  storageError: string | null;

  /** 把存着的草稿读出来；只会真正做一次。 */
  hydrate: () => Promise<void>;
  addTab: (init?: { connectionId?: string | null; sql?: string; title?: string }) => string;
  closeTab: (id: string) => void;
  setActive: (id: string) => void;
  setTab: (id: string, patch: Partial<Omit<EditorTab, "id">>) => void;
  setRun: (id: string, run: Run | null) => void;
  setSplit: (id: string, split: SplitState) => void;
  setAwaiting: (id: string, awaiting: Awaiting | null) => void;
  setRunning: (id: string, running: boolean) => void;
  setSidePanel: (panel: SidePanelName) => void;
  bumpHistory: () => void;
  setStorageError: (message: string | null) => void;
}

const newTabId = (): string => {
  const random = crypto.randomUUID ? crypto.randomUUID() : `${Date.now()}-${Math.random()}`;
  return `tab-${random}`;
};

let tabSeq = 1;
const defaultTitle = (): string => `${currentTranslation("editor.query")} ${tabSeq++}`;

const without = <T>(record: Record<string, T>, key: string): Record<string, T> =>
  Object.fromEntries(Object.entries(record).filter(([name]) => name !== key));

/** 草稿改动后多久之内合并成一次保存：连着输入时每 400 ms 落一次盘。 */
const AUTOSAVE_INTERVAL_MS = 400;
let autosave: number | null = null;
let lastSavedAt = 0;
let storageBroken = false;
let hydrating: Promise<void> | null = null;
/** 正在做的那次保存，以及它后面还排着没有：两次保存并发时先发出的可能后到，旧的清单会把新的盖掉。 */
let saving: Promise<void> = Promise.resolve();
let saveQueued = false;

/** 把现在的标签清单存成本地草稿。失败时提示一次，不打断输入。 */
export async function saveDrafts(tabs: EditorTab[]): Promise<void> {
  try {
    await ipc.editorSaveDrafts(
      // 空的标签没什么可恢复的，不存：下次打开时本来就会开一个空标签
      tabs
        .filter((tab) => tab.sql.trim() !== "")
        .map((tab) => ({
          id: tab.id,
          connectionId: tab.connectionId,
          title: tab.title,
          sql: tab.sql,
          cursor: tab.cursor,
          updatedAt: tab.updatedAt,
        })),
    );
    storageBroken = false;
  } catch (err) {
    if (!storageBroken) {
      storageBroken = true;
      useEditorStore.getState().setStorageError(errorMessage(err));
    }
  }
}

/** 存一次草稿。上一次还没存完就排在它后面（只排一次，那一次会带上最新的标签），不并发。 */
function persistDrafts(): void {
  if (saveQueued) return;
  saveQueued = true;
  saving = saving.then(async () => {
    saveQueued = false;
    await saveDrafts(useEditorStore.getState().tabs);
  });
}

function scheduleAutosave(): void {
  // 已经排了一次就不再排：那一次会带上最新的文本
  if (autosave !== null) return;
  const wait = Math.max(0, AUTOSAVE_INTERVAL_MS - (Date.now() - lastSavedAt));
  autosave = window.setTimeout(() => {
    autosave = null;
    lastSavedAt = Date.now();
    persistDrafts();
  }, wait);
}

/** 离开编辑器、窗口失去焦点时立刻把排着的保存做掉：拖着不存，强退时最后几个字就没了。 */
export function flushDrafts(): void {
  if (autosave === null) return;
  window.clearTimeout(autosave);
  autosave = null;
  lastSavedAt = Date.now();
  persistDrafts();
}

export const useEditorStore = create<EditorState>()((set, get) => ({
  tabs: [],
  activeId: null,
  runs: {},
  splits: {},
  awaiting: {},
  running: {},
  sidePanel: null,
  historyVersion: 0,
  hydrated: false,
  storageError: null,

  hydrate: () => {
    if (get().hydrated) return Promise.resolve();
    // 界面可能连着叫两次（开发模式下 React 会把挂载跑两遍）：读草稿只做一次，不然会开出两个标签
    if (hydrating) return hydrating;
    hydrating = (async () => {
      let tabs: EditorTab[];
      try {
        tabs = (await ipc.editorDrafts()).map((draft) => ({
          id: draft.id,
          connectionId: draft.connectionId,
          title: draft.title,
          sql: draft.sql,
          // 落盘的文本可能脱敏过而变短：光标不落到文本外面
          cursor: Math.min(draft.cursor, draft.sql.length),
          updatedAt: draft.updatedAt,
        }));
      } catch (err) {
        storageBroken = true;
        set({ hydrated: true, storageError: errorMessage(err) });
        tabs = [];
      }
      // 等后端的工夫界面可能已经开了新标签：接在草稿后面，别把它们挤掉；用户已经切到哪个标签就还停在哪个上
      const before = get();
      const added = before.tabs.filter((tab) => !tabs.some((draft) => draft.id === tab.id));
      const all = [...tabs, ...added];
      const showing = all.some((tab) => tab.id === before.activeId);
      set({
        tabs: all,
        activeId: showing ? before.activeId : (all[0]?.id ?? null),
        hydrated: true,
      });
      if (all.length === 0) get().addTab();
    })();
    return hydrating;
  },

  addTab: (init) => {
    const tab: EditorTab = {
      id: newTabId(),
      connectionId: init?.connectionId ?? null,
      title: init?.title ?? defaultTitle(),
      sql: init?.sql ?? "",
      cursor: init?.sql?.length ?? 0,
      updatedAt: Date.now(),
    };
    // 新标签默认沿用当前标签的连接：换标签不该还得重选连接
    if (tab.connectionId === null) {
      const current = get();
      const active = current.tabs.find((candidate) => candidate.id === current.activeId);
      tab.connectionId = active?.connectionId ?? null;
    }
    set((state) => ({ tabs: [...state.tabs, tab], activeId: tab.id }));
    scheduleAutosave();
    return tab.id;
  },

  closeTab: (id) => {
    const state = get();
    const index = state.tabs.findIndex((tab) => tab.id === id);
    if (index < 0) return;
    // 还在等确认卡片的话，先让执行引擎停下来（它把它记成"放弃"），再把这个标签的东西清掉
    state.awaiting[id]?.settle("cancelled");
    const jobId =
      state.runs[id]?.connectingId ??
      state.runs[id]?.statements.find((s) => s.status === "running")?.jobId;
    if (jobId) void cancelJob(jobId);
    const tabs = state.tabs.filter((tab) => tab.id !== id);
    const next =
      state.activeId === id ? (tabs[Math.min(index, tabs.length - 1)]?.id ?? null) : state.activeId;
    set({
      tabs,
      activeId: next,
      runs: without(state.runs, id),
      splits: without(state.splits, id),
      awaiting: without(state.awaiting, id),
      running: without(state.running, id),
    });
    scheduleAutosave();
  },

  setActive: (id) => {
    if (get().activeId !== id) set({ activeId: id });
  },

  setTab: (id, patch) => {
    // 只挪了光标不用存盘：草稿里光标的位置下次写入时顺带更新
    const draftChanged = "sql" in patch || "connectionId" in patch || "title" in patch;
    set((state) => ({
      tabs: state.tabs.map((tab) => (tab.id === id ? { ...tab, ...patch } : tab)),
    }));
    if (draftChanged) scheduleAutosave();
  },

  setRun: (id, run) =>
    set((state) => {
      if (run) return { runs: { ...state.runs, [id]: run } };
      return { runs: without(state.runs, id) };
    }),
  setSplit: (id, split) => set((state) => ({ splits: { ...state.splits, [id]: split } })),
  setAwaiting: (id, awaiting) =>
    set((state) => {
      const next = { ...state.awaiting };
      if (awaiting) next[id] = awaiting;
      else delete next[id];
      return { awaiting: next };
    }),
  setRunning: (id, running) =>
    set((state) => {
      const next = { ...state.running };
      if (running) next[id] = true;
      else delete next[id];
      return { running: next };
    }),
  setSidePanel: (sidePanel) => set({ sidePanel }),
  bumpHistory: () => set((state) => ({ historyVersion: state.historyVersion + 1 })),
  setStorageError: (message) => set({ storageError: message }),
}));
