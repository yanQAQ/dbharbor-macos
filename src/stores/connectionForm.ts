import { create } from "zustand";
import type { ConnectionConfig, ConnectionKind } from "@/lib/types";

interface ConnectionFormState {
  isOpen: boolean;
  /** 正在编辑的连接；为空表示新建。 */
  editing: ConnectionConfig | null;
  initialKind: ConnectionKind;
  openNew: (kind?: ConnectionKind) => void;
  openEdit: (connection: ConnectionConfig) => void;
  close: () => void;
}

/** 连接的新建 / 编辑表单。全局快捷键 ⌘N 也要能打开它，所以放在 store 里。 */
export const useConnectionFormStore = create<ConnectionFormState>()((set) => ({
  isOpen: false,
  editing: null,
  initialKind: "sqlite",
  openNew: (initialKind = "sqlite") => set({ isOpen: true, editing: null, initialKind }),
  openEdit: (connection) => set({ isOpen: true, editing: connection }),
  close: () => set({ isOpen: false, editing: null }),
}));
