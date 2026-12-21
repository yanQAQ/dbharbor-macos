import { create } from "zustand";
import { ipc } from "@/lib/ipc";
import type { DbObject } from "@/lib/types";

/** 详情区可以显示的三种内容。 */
export type DetailTab = "structure" | "data" | "ddl";

/** 详情区当前显示什么：所选对象，或者这条连接的 ER 图。 */
export type WorkspacePane = "object" | "er";

/** 一个打开的连接标签。一个连接同时最多一个标签。 */
export interface WorkspaceTab {
  readonly connectionId: string;
  /** 后端报告的引擎标识，例如 `SQLite 3.50.4`。 */
  readonly engine: string;
  readonly readOnly: boolean;
  /** 每次重新建立连接递增，供工作区组件重新挂载以丢弃旧会话状态（如 Redis DB 号与未确认提议）。 */
  readonly sessionEpoch: number;
}

let nextSessionEpoch = 1;

interface WorkspaceState {
  tabs: WorkspaceTab[];
  /** 当前标签对应的连接 id。 */
  activeId: string | null;
  /** ⌘T / "+" 打开的快速打开面板。 */
  pickerOpen: boolean;
  /** 每个标签里当前选中的对象。 */
  selection: Record<string, DbObject>;
  /** 每个标签当前的详情页。 */
  detailTab: Record<string, DetailTab>;
  /** 每个连接的对象清单，由对象树加载后缓存，供快速打开面板搜索。 */
  objects: Record<string, DbObject[]>;
  /** 每个标签的详情区当前显示什么；没记的显示所选对象。 */
  pane: Record<string, WorkspacePane>;

  /** 连接并在标签栏里打开（已打开则重新连接并激活）。失败时抛出错误。 */
  openTab: (connectionId: string) => Promise<void>;
  closeTab: (connectionId: string) => Promise<void>;
  setActive: (connectionId: string) => void;
  setPickerOpen: (open: boolean) => void;
  /** 在对象树（或 ER 图）里选中一个对象：详情区随之回到这个对象。 */
  select: (connectionId: string, object: DbObject) => void;
  /** 删除当前选中的对象后清空选中态，避免停留在已不存在的对象上。 */
  clearSelection: (connectionId: string) => void;
  setPane: (connectionId: string, pane: WorkspacePane) => void;
  setDetailTab: (connectionId: string, tab: DetailTab) => void;
  setObjects: (connectionId: string, objects: DbObject[]) => void;
}

function without<T>(record: Record<string, T>, key: string): Record<string, T> {
  return Object.fromEntries(Object.entries(record).filter(([name]) => name !== key));
}

export const useWorkspaceStore = create<WorkspaceState>()((set) => ({
  tabs: [],
  activeId: null,
  pickerOpen: false,
  selection: {},
  detailTab: {},
  objects: {},
  pane: {},

  openTab: async (connectionId) => {
    const status = await ipc.connectDatabase(connectionId);
    const sessionEpoch = nextSessionEpoch++;
    set((state) => ({
      tabs: [
        ...state.tabs.filter((tab) => tab.connectionId !== connectionId),
        { connectionId, engine: status.engine, readOnly: status.readOnly, sessionEpoch },
      ],
      // 连接可能换成了另一个文件，旧的对象清单不再可信
      objects: without(state.objects, connectionId),
      activeId: connectionId,
    }));
  },

  closeTab: async (connectionId) => {
    // 先从界面上移除，再去断开：断开失败也不该把标签留在原地
    set((state) => {
      const tabs = state.tabs.filter((tab) => tab.connectionId !== connectionId);
      return {
        tabs,
        activeId:
          state.activeId === connectionId ? (tabs.at(-1)?.connectionId ?? null) : state.activeId,
        selection: without(state.selection, connectionId),
        detailTab: without(state.detailTab, connectionId),
        objects: without(state.objects, connectionId),
        pane: without(state.pane, connectionId),
      };
    });
    try {
      await ipc.disconnectDatabase(connectionId);
    } catch {
      // 从未连接成功或已经断开，都不需要再处理
    }
  },

  setActive: (connectionId) => set({ activeId: connectionId }),
  setPickerOpen: (pickerOpen) => set({ pickerOpen }),

  select: (connectionId, object) =>
    set((state) => ({
      selection: { ...state.selection, [connectionId]: object },
      // 选中一个对象就是要看它：详情区从 ER 图回到对象
      pane: { ...state.pane, [connectionId]: "object" },
    })),
  clearSelection: (connectionId) =>
    set((state) => ({ selection: without(state.selection, connectionId) })),
  setPane: (connectionId, pane) =>
    set((state) => ({ pane: { ...state.pane, [connectionId]: pane } })),
  setDetailTab: (connectionId, tab) =>
    set((state) => ({ detailTab: { ...state.detailTab, [connectionId]: tab } })),
  setObjects: (connectionId, objects) =>
    set((state) => ({ objects: { ...state.objects, [connectionId]: objects } })),
}));

/** 表或视图默认显示哪一页：用户切过就沿用，没切过先看结构。索引、触发器、函数与存储过程只看定义。 */
export function detailTabFor(
  state: WorkspaceState,
  connectionId: string,
  object: DbObject,
): DetailTab {
  if (object.kind !== "table" && object.kind !== "view") return "ddl";
  return state.detailTab[connectionId] ?? "structure";
}
