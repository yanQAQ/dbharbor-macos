import { create } from "zustand";
import type { DbCell } from "@/lib/types";

/** 数据网格里此刻选中的行（数据库里的原值）。给别处用：AI 助手的"由选中行生成 INSERT"。 */
export interface GridSelection {
  connectionId: string;
  table: string;
  columns: string[];
  rows: DbCell[][];
}

interface GridSelectionState {
  selection: GridSelection | null;
  setSelection: (selection: GridSelection | null) => void;
}

/**
 * 网格里选中的行。网格卸载或者换了表就清空——它只是"此刻选着的那几行"，不是一份可以留着的数据。
 */
export const useGridSelectionStore = create<GridSelectionState>()((set) => ({
  selection: null,
  setSelection: (selection) => set({ selection }),
}));
