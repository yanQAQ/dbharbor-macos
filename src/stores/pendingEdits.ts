import { create } from "zustand";
import type { DbCell, TableChangeset } from "@/lib/types";

/**
 * 网格里暂存、尚未提交的修改。按"连接 + 表"分开存放，所以切换标签或翻页不会丢。
 * 修改只在用户点了"执行"之后才真正写进数据库。
 */
export interface PendingEdits {
  /** 已有行的单元格修改：行键 → 列名 → 新值。 */
  updates: Record<string, RowValues>;
  /** 尚未提交的新行：客户端 id → 列名 → 值。 */
  inserts: Record<string, RowValues>;
  /** 新行的先后顺序（客户端 id）。 */
  insertOrder: string[];
  /** 待删除的已有行的行键。 */
  deletes: string[];
}

type RowValues = Record<string, DbCell>;

const EMPTY: PendingEdits = { updates: {}, inserts: {}, insertOrder: [], deletes: [] };

/** 新行在界面里的行键前缀；去掉前缀就是它在 `inserts` 里的客户端 id。 */
export const NEW_ROW_PREFIX = "new:";

export const tableKeyOf = (connectionId: string, table: string): string =>
  `${connectionId}\u0000${table}`;

/** 一行的主键值转成可作为对象键的字符串。 */
export const rowKeyOf = (key: DbCell[]): string => JSON.stringify(key);

/** 供 zustand 选择用：没有修改时返回同一个常量对象，不会引起多余的重绘。 */
export const selectEdits =
  (key: string) =>
  (state: PendingState): PendingEdits =>
    state.edits[key] ?? EMPTY;

export function pendingCount(edits: PendingEdits): number {
  return Object.keys(edits.updates).length + edits.insertOrder.length + edits.deletes.length;
}

/** 暂存的修改 → 提交给后端的结构化变更。不含任何 SQL 文本。 */
export function buildChangeset(table: string, edits: PendingEdits): TableChangeset {
  const toUpdates = (values: RowValues) =>
    Object.entries(values).map(([column, value]) => ({ column, value }));
  return {
    table,
    updates: Object.entries(edits.updates).map(([rowKey, set]) => ({
      key: JSON.parse(rowKey) as DbCell[],
      set: toUpdates(set),
    })),
    inserts: edits.insertOrder.map((id) => ({ values: toUpdates(edits.inserts[id] ?? {}) })),
    deletes: edits.deletes.map((rowKey) => ({ key: JSON.parse(rowKey) as DbCell[] })),
  };
}

/** 对某一行的"列 → 值"做修改；改完为空就把这一行整个去掉，不留空记录。 */
function withRow(
  rows: Record<string, RowValues>,
  rowKey: string,
  change: (values: RowValues | undefined) => RowValues,
): Record<string, RowValues> {
  const next = { ...rows };
  const values = change(rows[rowKey]);
  if (Object.keys(values).length === 0) delete next[rowKey];
  else next[rowKey] = values;
  return next;
}

const setColumn =
  (column: string, value: DbCell | undefined) =>
  (values: RowValues | undefined): RowValues => {
    const next = { ...values };
    if (value === undefined) delete next[column];
    else next[column] = value;
    return next;
  };

interface PendingState {
  edits: Record<string, PendingEdits>;
  count: (key: string) => number;
  countForConnection: (connectionId: string) => number;
  setCell: (key: string, rowKey: string, column: string, value: DbCell) => void;
  /** 撤回某一格的修改（用户改回了原值时用）。 */
  resetCell: (key: string, rowKey: string, column: string) => void;
  /** 加一个空的新行，返回它的客户端 id。 */
  addInsert: (key: string) => string;
  removeInsert: (key: string, clientId: string) => void;
  stageDelete: (key: string, rowKeys: string[]) => void;
  unstageDelete: (key: string, rowKey: string) => void;
  clear: (key: string) => void;
  /** 关闭连接标签时清掉它名下所有表的修改。 */
  clearConnection: (connectionId: string) => void;
}

let nextInsertId = 1;

export const usePendingStore = create<PendingState>()((set, get) => {
  const update = (key: string, change: (edits: PendingEdits) => PendingEdits) =>
    set((state) => ({ edits: { ...state.edits, [key]: change(state.edits[key] ?? EMPTY) } }));

  const cellOf = (
    edits: PendingEdits,
    rowKey: string,
    apply: (values: RowValues | undefined) => RowValues,
  ): PendingEdits => {
    if (rowKey.startsWith(NEW_ROW_PREFIX)) {
      const clientId = rowKey.slice(NEW_ROW_PREFIX.length);
      return { ...edits, inserts: withRow(edits.inserts, clientId, apply) };
    }
    return { ...edits, updates: withRow(edits.updates, rowKey, apply) };
  };

  return {
    edits: {},

    count: (key) => pendingCount(get().edits[key] ?? EMPTY),

    countForConnection: (connectionId) => {
      const prefix = `${connectionId}\u0000`;
      return Object.entries(get().edits).reduce(
        (total, [key, edits]) => total + (key.startsWith(prefix) ? pendingCount(edits) : 0),
        0,
      );
    },

    setCell: (key, rowKey, column, value) =>
      update(key, (edits) => cellOf(edits, rowKey, setColumn(column, value))),

    resetCell: (key, rowKey, column) =>
      update(key, (edits) => cellOf(edits, rowKey, setColumn(column, undefined))),

    addInsert: (key) => {
      const clientId = String(nextInsertId++);
      update(key, (edits) => ({
        ...edits,
        insertOrder: [...edits.insertOrder, clientId],
        inserts: { ...edits.inserts, [clientId]: {} },
      }));
      return clientId;
    },

    removeInsert: (key, clientId) =>
      update(key, (edits) => {
        const inserts = { ...edits.inserts };
        delete inserts[clientId];
        return {
          ...edits,
          inserts,
          insertOrder: edits.insertOrder.filter((id) => id !== clientId),
        };
      }),

    // 标记删除的行不再保留它的单元格修改：后端先删后改，
    // 对同一行既删又改会让 UPDATE 找不到行，从而把整次提交撤销
    stageDelete: (key, rowKeys) =>
      update(key, (edits) => {
        const deleted = new Set([...edits.deletes, ...rowKeys]);
        const updates = Object.fromEntries(
          Object.entries(edits.updates).filter(([rowKey]) => !deleted.has(rowKey)),
        );
        return { ...edits, updates, deletes: [...deleted] };
      }),

    unstageDelete: (key, rowKey) =>
      update(key, (edits) => ({
        ...edits,
        deletes: edits.deletes.filter((item) => item !== rowKey),
      })),

    // 注意 set() 收到的是"整个 state 的补丁"，edits 必须包在里面；
    // 直接把筛选后的表键对象交给 set() 不会清掉任何东西，只会往 state 里塞进一堆奇怪的键
    clear: (key) => set((state) => ({ edits: without(state.edits, (name) => name === key) })),

    clearConnection: (connectionId) => {
      const prefix = `${connectionId}\u0000`;
      set((state) => ({ edits: without(state.edits, (name) => name.startsWith(prefix)) }));
    },
  };
});

function without<T>(
  record: Record<string, T>,
  shouldDrop: (key: string) => boolean,
): Record<string, T> {
  return Object.fromEntries(Object.entries(record).filter(([key]) => !shouldDrop(key)));
}
