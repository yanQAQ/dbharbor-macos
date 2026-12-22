import { shortcuts } from "@/lib/platform";
import { useScrollMemory } from "@/lib/useSessionQuery";
import type { SessionCache } from "@/lib/sessionCache";
import { memo, useCallback, useEffect, useMemo, useRef, useState, type KeyboardEvent } from "react";
import {
  ArrowDown,
  ArrowUp,
  Filter,
  KeyRound,
  PanelRight,
  Plus,
  Trash2,
  X,
} from "@/components/ui/icons";
import { IconButton } from "@/components/ui/IconButton";
import { Button } from "@/components/ui/Button";
import { Input, Select } from "@/components/ui/controls";
import { cn } from "@/lib/cn";
import type {
  ColumnFilter,
  ColumnMeta,
  DbCell,
  FilterOp,
  GridRow,
  ResultSet,
  SortSpec,
  TableStructure,
} from "@/lib/types";
import {
  NEW_ROW_PREFIX,
  rowKeyOf,
  selectEdits,
  usePendingStore,
  type PendingEdits,
} from "@/stores/pendingEdits";
import { useGridSelectionStore } from "@/stores/gridSelection";
import { toast } from "@/stores/toast";
import {
  cellFromInput,
  copyText,
  decodeUtf8,
  formatCell,
  inputFromCell,
  kindForColumn,
  prettyJson,
  sameCell,
  validateInput,
} from "./valueFormat";

interface DataGridProps {
  cache: SessionCache;
  queryKey: string;
  result: ResultSet;
  structure: TableStructure;
  tableKey: string;
  /** 选中的行要报给 AI 助手（"由选中行生成 INSERT"），所以要知道自己属于哪条连接、哪张表。 */
  connectionId: string;
  table: string;
  /** 后端报告的是否允许编辑（只读连接、视图、无法定位行的表都为否）。 */
  editable: boolean;
  sort: SortSpec | null;
  filters: ColumnFilter[];
  onSort: (column: string) => void;
  onFilter: (column: string, filter: ColumnFilter | null) => void;
}

/** 界面上的一行：数据库里的那一行，叠加暂存的修改之后的样子。 */
interface DisplayRow {
  id: string;
  key: DbCell[];
  cells: DbCell[];
  original: GridRow | null;
  /** 有暂存修改的列。 */
  staged: ReadonlySet<string>;
  /** 已标记为待删除。 */
  deleted: boolean;
  /** 尚未提交的新行。 */
  isNew: boolean;
}

type Move = -1 | 0 | 1;

const NULL_CELL: DbCell = { kind: "null" };
const NO_STAGED: ReadonlySet<string> = new Set();

const FILTER_OP_LABEL: Record<FilterOp, string> = {
  contains: "包含",
  equals: "等于",
  is_null: "为空",
  is_not_null: "不为空",
};

const needsValue = (op: FilterOp): boolean => op === "contains" || op === "equals";

function toDisplayRows(result: ResultSet, edits: PendingEdits): DisplayRow[] {
  const names = result.columns.map((column) => column.name);
  const out: DisplayRow[] = [];
  // 新行排在最上面
  for (const clientId of edits.insertOrder) {
    const values = edits.inserts[clientId] ?? {};
    out.push({
      id: NEW_ROW_PREFIX + clientId,
      key: [],
      cells: names.map((name) => values[name] ?? NULL_CELL),
      original: null,
      staged: new Set(Object.keys(values)),
      deleted: false,
      isNew: true,
    });
  }
  for (const row of result.rows) {
    const id = rowKeyOf(row.key);
    const staged = edits.updates[id];
    out.push({
      id,
      key: row.key,
      cells: staged
        ? row.cells.map((cell, index) => staged[names[index] ?? ""] ?? cell)
        : row.cells,
      original: row,
      staged: staged ? new Set(Object.keys(staged)) : NO_STAGED,
      deleted: edits.deletes.includes(id),
      isNew: false,
    });
  }
  return out;
}

/** 16 个字节一行的十六进制展示，带偏移量。 */
function hexDump(hex: string): string {
  const lines: string[] = [];
  for (let offset = 0; offset < hex.length; offset += 32) {
    const bytes = (hex.slice(offset, offset + 32).match(/.{2}/g) ?? []).join(" ");
    lines.push(`${offset.toString(16).padStart(8, "0")}  ${bytes}`);
  }
  return lines.join("\n");
}

export function DataGrid({
  cache,
  queryKey,
  result,
  structure,
  tableKey,
  connectionId,
  table,
  editable,
  sort,
  filters,
  onSort,
  onFilter,
}: DataGridProps) {
  const [details, setDetails] = useState(false);
  const edits = usePendingStore(selectEdits(tableKey));
  const addInsert = usePendingStore((state) => state.addInsert);
  const setCell = usePendingStore((state) => state.setCell);
  const resetCell = usePendingStore((state) => state.resetCell);
  const removeInsert = usePendingStore((state) => state.removeInsert);
  const stageDelete = usePendingStore((state) => state.stageDelete);
  const unstageDelete = usePendingStore((state) => state.unstageDelete);

  const columns = result.columns;
  const rows = useMemo(() => toDisplayRows(result, edits), [result, edits]);
  // 回调里要用到最新的行，但不想让回调的身份随每次重绘变化（行组件靠它做 memo）
  const rowsRef = useRef(rows);
  rowsRef.current = rows;

  const [active, setActive] = useState<{ rowId: string; col: number } | null>(null);
  const [editor, setEditor] = useState<{ rowId: string; col: number; seed: string | null } | null>(
    null,
  );
  const [selected, setSelected] = useState<ReadonlySet<string>>(() => new Set());
  const [filterColumn, setFilterColumn] = useState<number | null>(null);
  const containerRef = useRef<HTMLDivElement>(null);
  useScrollMemory(cache, `grid:${queryKey}`, containerRef);

  // 换页或重新加载之后，原来的活动格和选中行已经不一定在屏幕上了。
  // 在渲染时比对上一次的结果，而不是放进 effect：effect 要等这一帧画完才跑，
  // 会把紧跟着新数据到达的编辑操作冲掉（自动化测试里一看见网格就双击，正好撞上）
  const [seenResult, setSeenResult] = useState(result);
  if (seenResult !== result) {
    setSeenResult(result);
    setActive(null);
    setEditor(null);
    setSelected(new Set());
  }

  const activate = useCallback((rowId: string, col: number) => {
    setActive({ rowId, col });
    setEditor(null);
    // 让方向键能继续操作网格，但不因为聚焦而滚动
    containerRef.current?.focus({ preventScroll: true });
  }, []);

  const beginEdit = useCallback(
    (rowId: string, col: number, seed: string | null = null) => {
      const row = rowsRef.current.find((candidate) => candidate.id === rowId);
      if (!editable || !row || row.deleted) return;
      setEditor({ rowId, col, seed });
    },
    [editable],
  );

  const commitEdit = useCallback(
    (rowId: string, col: number, value: DbCell, move: Move) => {
      setEditor(null);
      const row = rowsRef.current.find((candidate) => candidate.id === rowId);
      const column = columns[col];
      if (row && column) {
        // 新行里的 NULL 就是"没填"，不进 INSERT；已有行改回原值则撤回这条暂存
        const unchanged = row.isNew
          ? value.kind === "null"
          : sameCell(row.original?.cells[col], value);
        if (unchanged) resetCell(tableKey, rowId, column.name);
        else setCell(tableKey, rowId, column.name, value);
      }
      if (move !== 0) {
        setActive((current) =>
          current
            ? { ...current, col: Math.max(0, Math.min(columns.length - 1, current.col + move)) }
            : current,
        );
      }
    },
    [columns, resetCell, setCell, tableKey],
  );

  const cancelEdit = useCallback(() => setEditor(null), []);

  const toggleSelect = useCallback(
    (row: DisplayRow) => {
      if (row.deleted) {
        unstageDelete(tableKey, row.id);
        return;
      }
      if (row.isNew) {
        removeInsert(tableKey, row.id.slice(NEW_ROW_PREFIX.length));
        setActive((current) => (current?.rowId === row.id ? null : current));
        return;
      }
      setSelected((previous) => {
        const next = new Set(previous);
        if (next.has(row.id)) next.delete(row.id);
        else next.add(row.id);
        return next;
      });
    },
    [removeInsert, tableKey, unstageDelete],
  );

  const selectedCount = selected.size;

  // 把选中的行告诉 AI 助手（"由选中行生成 INSERT"）。只写别的 store，不碰网格自己的状态
  useEffect(() => {
    const picked = rows.filter((row) => selected.has(row.id) && !row.isNew && row.original);
    useGridSelectionStore.getState().setSelection(
      picked.length === 0
        ? null
        : {
            connectionId,
            table,
            columns: columns.map((column) => column.name),
            rows: picked.map((row) => row.original?.cells ?? []),
          },
    );
  }, [selected, rows, columns, connectionId, table]);
  // 网格卸载（或者换了一张表）：它就不是"此刻选着的"了
  useEffect(
    () => () => {
      const store = useGridSelectionStore.getState();
      if (store.selection?.connectionId === connectionId && store.selection.table === table) {
        store.setSelection(null);
      }
    },
    [connectionId, table],
  );

  const addRow = () => {
    const clientId = addInsert(tableKey);
    setActive({ rowId: NEW_ROW_PREFIX + clientId, col: 0 });
    containerRef.current?.scrollTo({ top: 0 });
    containerRef.current?.focus({ preventScroll: true });
  };

  const deleteSelected = () => {
    for (const row of rows) {
      if (!selected.has(row.id) || row.deleted) continue;
      if (row.isNew) removeInsert(tableKey, row.id.slice(NEW_ROW_PREFIX.length));
      else stageDelete(tableKey, [row.id]);
    }
    setSelected(new Set());
    setActive(null);
  };

  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (editor || event.metaKey || event.ctrlKey || event.altKey) return;
    const rowIndex = active ? rows.findIndex((row) => row.id === active.rowId) : -1;
    const moveTo = (nextRow: number, nextCol: number) => {
      const row = rows[nextRow];
      if (!row) return;
      event.preventDefault();
      activate(row.id, Math.max(0, Math.min(columns.length - 1, nextCol)));
    };
    if (!active || rowIndex < 0) {
      if (["ArrowDown", "ArrowUp", "Enter"].includes(event.key)) moveTo(0, 0);
      return;
    }
    switch (event.key) {
      case "ArrowDown":
        moveTo(rowIndex + 1, active.col);
        break;
      case "ArrowUp":
        moveTo(rowIndex - 1, active.col);
        break;
      case "ArrowRight":
        moveTo(rowIndex, active.col + 1);
        break;
      case "ArrowLeft":
        moveTo(rowIndex, active.col - 1);
        break;
      case "Enter":
        event.preventDefault();
        beginEdit(active.rowId, active.col);
        break;
      case "Escape":
        setActive(null);
        break;
      default:
        // 直接打字就从这个字符开始编辑
        if (event.key.length === 1) {
          event.preventDefault();
          beginEdit(active.rowId, active.col, event.key);
        }
    }
  };

  const activeRow = active ? rows.find((row) => row.id === active.rowId) : undefined;
  const activeColumn = active ? columns[active.col] : undefined;
  const activeCell = activeRow && active ? activeRow.cells[active.col] : undefined;

  return (
    <div className="data-browser flex min-h-0 flex-1">
      <div className="flex min-w-0 flex-1 flex-col">
        <div className="flex h-10 shrink-0 items-center gap-1.5 border-b border-neutral-200 px-3 dark:border-neutral-800">
          <Button
            size="sm"
            onClick={addRow}
            disabled={!editable}
            title={editable ? undefined : "当前连接是只读的"}
          >
            <Plus className="h-3.5 w-3.5" aria-hidden />
            新增行
          </Button>
          <Button
            size="sm"
            onClick={deleteSelected}
            disabled={!editable || selectedCount === 0}
            title={editable ? undefined : "当前连接是只读的"}
          >
            <Trash2 className="h-3.5 w-3.5" aria-hidden />
            删除所选{selectedCount > 1 ? `（${selectedCount}）` : ""}
          </Button>
          <IconButton
            icon={PanelRight}
            className="ml-auto shrink-0 aria-pressed:bg-[var(--tint)] aria-pressed:text-[var(--accent)]"
            label={details ? "收起单元格详情" : "显示单元格详情"}
            aria-pressed={details}
            onClick={() => setDetails(!details)}
          />
          {!editable && (
            <span className="ml-auto text-xs text-neutral-500 dark:text-neutral-400">
              只读，不能编辑
            </span>
          )}
        </div>

        {filters.length > 0 && (
          <div className="flex shrink-0 flex-wrap items-center gap-1.5 border-b border-neutral-200 px-3 py-1.5 dark:border-neutral-800">
            <span className="text-xs text-neutral-500 dark:text-neutral-400">筛选：</span>
            {filters.map((filter) => (
              <span
                key={filter.column}
                className="flex items-center gap-1 rounded-full bg-brand/10 py-0.5 pr-1 pl-2 text-xs text-brand dark:bg-blue-500/15 dark:text-blue-300"
              >
                <span className="font-mono">
                  {filter.column} {FILTER_OP_LABEL[filter.op]}
                  {needsValue(filter.op) && ` "${filter.value}"`}
                </span>
                <button
                  type="button"
                  aria-label={`清除对 ${filter.column} 的筛选`}
                  onClick={() => onFilter(filter.column, null)}
                  className="rounded-full p-0.5 hover:bg-brand/20 dark:hover:bg-blue-500/30"
                >
                  <X className="h-3 w-3" aria-hidden />
                </button>
              </span>
            ))}
            <button
              type="button"
              onClick={() => {
                for (const filter of filters) onFilter(filter.column, null);
              }}
              className="ml-1 text-xs text-neutral-500 hover:text-neutral-900 dark:text-neutral-400 dark:hover:text-neutral-100"
            >
              清除全部
            </button>
          </div>
        )}

        <div
          ref={containerRef}
          tabIndex={0}
          onKeyDown={onKeyDown}
          role="grid"
          aria-label={structure.kind === "view" ? "视图数据" : "表数据"}
          aria-rowcount={result.total + edits.insertOrder.length}
          className="relative min-h-0 flex-1 overflow-auto outline-none"
        >
          <table className="border-separate border-spacing-0 text-[13px]">
            <thead className="sticky top-0 z-20">
              <tr>
                {/* 自动布局下 width 只是期望值，表格溢出时会被压扁；行号列是选行的点击目标，用最小宽度保住 */}
                <th className="min-w-10 border-b border-r border-neutral-200 bg-neutral-50 px-0 py-1.5 text-center text-[11px] font-normal text-neutral-400 dark:border-neutral-800 dark:bg-neutral-900">
                  #
                </th>
                {columns.map((column, col) => {
                  const direction =
                    sort?.column === column.name ? (sort.desc ? "desc" : "asc") : null;
                  const filtered = filters.some((filter) => filter.column === column.name);
                  const current = filters.find((filter) => filter.column === column.name);
                  return (
                    <th
                      key={column.name}
                      aria-sort={
                        direction === "asc"
                          ? "ascending"
                          : direction === "desc"
                            ? "descending"
                            : undefined
                      }
                      className="whitespace-nowrap border-b border-r border-neutral-200 bg-neutral-50 px-0 py-0 text-left font-normal dark:border-neutral-800 dark:bg-neutral-900"
                    >
                      <div className="flex items-center gap-1 pr-1.5 pl-2.5">
                        <button
                          type="button"
                          onClick={() => onSort(column.name)}
                          title={`${column.name}${column.declaredType ? ` ${column.declaredType}` : ""}：点击排序`}
                          className="flex min-w-0 flex-col items-start py-1 text-left focus-visible:outline-2 focus-visible:outline-blue-500"
                        >
                          <span className="flex max-w-full items-center gap-1">
                            {column.primaryKey && (
                              <KeyRound
                                className="h-3 w-3 shrink-0 text-amber-600 dark:text-amber-400"
                                aria-label="主键"
                              />
                            )}
                            <span className="truncate font-mono text-xs font-medium">
                              {column.name}
                            </span>
                            {direction && <ArrowIcon direction={direction} />}
                          </span>
                          <span className="max-w-full truncate font-mono text-[10px] text-neutral-500 dark:text-neutral-400">
                            {column.declaredType || "（未声明）"}
                          </span>
                        </button>
                        <button
                          type="button"
                          aria-label={`筛选 ${column.name}`}
                          aria-pressed={filtered}
                          title="筛选"
                          onClick={() => setFilterColumn(filterColumn === col ? null : col)}
                          className={cn(
                            "shrink-0 rounded p-1 hover:bg-neutral-200 dark:hover:bg-neutral-800",
                            filtered ? "text-brand dark:text-orange-300" : "text-neutral-400",
                          )}
                        >
                          <Filter className="h-3.5 w-3.5" aria-hidden />
                        </button>
                      </div>
                      {filterColumn === col && (
                        <FilterPopover
                          column={column}
                          current={current}
                          onApply={(filter) => onFilter(column.name, filter)}
                          onClose={() => setFilterColumn(null)}
                        />
                      )}
                    </th>
                  );
                })}
              </tr>
            </thead>
            <tbody>
              {rows.map((row, index) => (
                <GridRowView
                  key={row.id}
                  row={row}
                  number={
                    row.isNew ? "＋" : String(result.offset + index - edits.insertOrder.length + 1)
                  }
                  activeCol={active?.rowId === row.id && active ? active.col : null}
                  selected={selected.has(row.id)}
                  editor={editor?.rowId === row.id ? editor : null}
                  columns={columns}
                  onActivate={activate}
                  onEdit={beginEdit}
                  onToggleSelect={toggleSelect}
                  onCommit={commitEdit}
                  onCancelEdit={cancelEdit}
                />
              ))}
            </tbody>
          </table>
          {rows.length === 0 && (
            <p className="px-4 py-10 text-center text-[13px] text-neutral-500 dark:text-neutral-400">
              {filters.length > 0 ? "没有满足筛选条件的行" : "这张表还没有数据"}
            </p>
          )}
        </div>
      </div>

      {details && (
        <CellDetail column={activeColumn} cell={activeCell} onClose={() => setDetails(false)} />
      )}
    </div>
  );
}

function ArrowIcon({ direction }: { direction: "asc" | "desc" }) {
  const Icon = direction === "asc" ? ArrowUp : ArrowDown;
  return <Icon className="h-3 w-3 shrink-0 text-brand dark:text-orange-300" aria-hidden />;
}

interface GridRowViewProps {
  row: DisplayRow;
  number: string;
  activeCol: number | null;
  selected: boolean;
  editor: { col: number; seed: string | null } | null;
  columns: ColumnMeta[];
  onActivate: (rowId: string, col: number) => void;
  onEdit: (rowId: string, col: number, seed?: string | null) => void;
  onToggleSelect: (row: DisplayRow) => void;
  onCommit: (rowId: string, col: number, value: DbCell, move: Move) => void;
  onCancelEdit: () => void;
}

/** 一行。做了 memo：移动活动格时只有相关的一两行重绘，500 行的页面才不卡。 */
const GridRowView = memo(function GridRowView({
  row,
  number,
  activeCol,
  selected,
  editor,
  columns,
  onActivate,
  onEdit,
  onToggleSelect,
  onCommit,
  onCancelEdit,
}: GridRowViewProps) {
  const cellRef = (col: number) =>
    activeCol === col
      ? (node: HTMLTableCellElement | null) =>
          node?.scrollIntoView({ block: "nearest", inline: "nearest" })
      : undefined;

  return (
    <tr
      className={cn(
        "[&:hover]:bg-neutral-50 dark:[&:hover]:bg-neutral-800/40",
        selected && "bg-sky-500/10 [&:hover]:bg-sky-500/15",
        row.isNew && "bg-blue-500/5",
        row.deleted && "bg-red-500/5 text-neutral-400 line-through dark:text-neutral-600",
      )}
    >
      <td
        onClick={() => onToggleSelect(row)}
        title={
          row.deleted
            ? "已标记删除，点击可撤销"
            : row.isNew
              ? "新增的行，点击可移除"
              : selected
                ? "已选中，点击取消"
                : "点击选中"
        }
        className={cn(
          "min-w-10 cursor-pointer border-b border-r border-neutral-200 px-0 text-center font-mono text-[11px] text-neutral-400 tabular-nums select-none dark:border-neutral-800",
          selected && "bg-sky-500/20 text-sky-700 dark:text-sky-300",
          row.deleted && "bg-red-500/15 text-red-600 line-through dark:text-red-400",
          row.isNew && "text-blue-600 dark:text-blue-400",
        )}
      >
        {number}
      </td>
      {row.cells.map((cell, col) => {
        const column = columns[col];
        const isActive = activeCol === col;
        const editingHere = editor?.col === col;
        return (
          <td
            key={column?.name ?? col}
            ref={cellRef(col)}
            onClick={() => onActivate(row.id, col)}
            onDoubleClick={() => onEdit(row.id, col)}
            className={cn(
              "relative cursor-cell border-b border-r border-neutral-100 px-2.5 py-1 whitespace-nowrap dark:border-neutral-800/80",
              isActive && "ring-2 ring-inset ring-brand/80 dark:ring-orange-400/80",
            )}
          >
            {editingHere && column ? (
              <CellEditor
                initial={cell}
                seed={editor?.seed ?? null}
                column={column}
                onCommit={(value, move) => onCommit(row.id, col, value, move)}
                onCancel={onCancelEdit}
              />
            ) : (
              <CellView cell={cell} staged={row.staged.has(column?.name ?? "")} />
            )}
          </td>
        );
      })}
    </tr>
  );
});

function CellView({ cell, staged }: { cell: DbCell; staged: boolean }) {
  const text = formatCell(cell);
  return (
    <>
      <span
        title={
          cell.value && cell.value.length > 40 && cell.value.length <= 2000 ? cell.value : undefined
        }
        className={cn(
          "block max-w-[260px] truncate",
          cell.kind === "null" && "italic text-neutral-400 dark:text-neutral-600",
          cell.kind === "bytes" && "font-mono text-xs text-purple-700 dark:text-purple-300",
          staged && "font-medium text-brand dark:text-blue-300",
        )}
      >
        {text}
      </span>
      {staged && (
        <span
          className="absolute top-0.5 right-0.5 h-1.5 w-1.5 rounded-full bg-amber-500"
          aria-hidden
        />
      )}
    </>
  );
}

function CellEditor({
  initial,
  seed,
  column,
  onCommit,
  onCancel,
}: {
  initial: DbCell;
  seed: string | null;
  column: ColumnMeta;
  onCommit: (value: DbCell, move: Move) => void;
  onCancel: () => void;
}) {
  const kind = kindForColumn(column, initial);
  const [text, setText] = useState(seed ?? inputFromCell(initial));
  const [isNull, setIsNull] = useState(seed === null && initial.kind === "null");
  const [problem, setProblem] = useState<string | null>(null);
  const finished = useRef(false);
  const fieldRef = useRef<HTMLTextAreaElement>(null);

  // 挂载时聚焦并把光标放到末尾。长度从 DOM 读，不依赖每次渲染都变化的 state
  useEffect(() => {
    const field = fieldRef.current;
    if (!field) return;
    field.focus();
    field.setSelectionRange(field.value.length, field.value.length);
  }, []);

  const multiline = kind === "text" && (text.includes("\n") || text.length > 100);
  const commit = (move: Move) => {
    // 值不合法就留在编辑框里说明原因，不暂存。后端还会再校验一次，这里只是让用户早点看到
    const invalid = validateInput(text, kind, isNull);
    if (invalid) {
      setProblem(invalid);
      return;
    }
    if (finished.current) return;
    finished.current = true;
    onCommit(cellFromInput(text, kind, isNull), move);
  };
  const cancel = () => {
    finished.current = true;
    onCancel();
  };

  return (
    <div
      className="absolute top-0 left-0 z-30 w-72 rounded-md border border-brand bg-white p-1.5 shadow-lg dark:border-blue-500 dark:bg-neutral-900"
      onKeyDown={(event) => {
        if (event.key === "Escape") {
          event.preventDefault();
          event.stopPropagation();
          cancel();
        } else if (event.key === "Tab") {
          event.preventDefault();
          event.stopPropagation();
          commit(event.shiftKey ? -1 : 1);
        } else if (event.key === "Enter" && (!multiline || event.metaKey || event.ctrlKey)) {
          event.preventDefault();
          event.stopPropagation();
          commit(0);
        }
      }}
    >
      <textarea
        ref={fieldRef}
        value={text}
        rows={multiline ? Math.min(8, text.split("\n").length + 1) : 1}
        onChange={(event) => {
          setText(event.target.value);
          setProblem(null);
          // NULL 格子不用先取消勾选：一输入就不再是 NULL
          if (isNull && event.target.value !== "") setIsNull(false);
        }}
        onBlur={() => commit(0)}
        spellCheck={false}
        placeholder={isNull ? "NULL" : undefined}
        aria-invalid={problem !== null}
        className={cn(
          "w-full resize-none rounded-sm border bg-white px-2 py-1 font-mono text-xs leading-5 text-neutral-900 focus:border-brand focus:outline-none placeholder:italic dark:bg-neutral-950 dark:text-neutral-100",
          problem
            ? "border-red-500 dark:border-red-500"
            : "border-neutral-300 dark:border-neutral-700",
        )}
      />
      {problem && (
        <p role="alert" className="mt-1 text-xs text-red-600 dark:text-red-400">
          {problem}
        </p>
      )}
      <div className="mt-1 flex items-center gap-2">
        <label
          className="flex cursor-pointer items-center gap-1 text-xs text-neutral-600 dark:text-neutral-400"
          // 不让点击复选框时输入框失焦，否则会先触发提交
          onMouseDown={(event) => event.preventDefault()}
        >
          <input
            type="checkbox"
            checked={isNull}
            onChange={(event) => setIsNull(event.target.checked)}
            className="accent-brand"
          />
          NULL
        </label>
        <span className="ml-auto text-[10px] text-neutral-400 dark:text-neutral-500">
          {multiline ? shortcuts.label("Enter") : "↵"} 提交 · Tab 移动 · Esc 取消
        </span>
      </div>
    </div>
  );
}

function FilterPopover({
  column,
  current,
  onApply,
  onClose,
}: {
  column: ColumnMeta;
  current: ColumnFilter | undefined;
  onApply: (filter: ColumnFilter | null) => void;
  onClose: () => void;
}) {
  const [op, setOp] = useState<FilterOp>(current?.op ?? "contains");
  const [value, setValue] = useState(current?.value ?? "");
  const ready = !needsValue(op) || value !== "";

  const apply = () => {
    if (ready) {
      onApply({ column: column.name, op, value });
      onClose();
    }
  };

  return (
    <>
      <div className="fixed inset-0 z-20" onClick={onClose} aria-hidden />
      <div
        role="dialog"
        aria-label={`筛选 ${column.name}`}
        className="absolute top-full left-0 z-30 mt-px w-72 rounded-md border border-neutral-200 bg-white p-3 shadow-lg dark:border-neutral-700 dark:bg-neutral-900"
        onKeyDown={(event) => {
          if (event.key === "Enter") apply();
        }}
      >
        <div className="mb-2 font-mono text-xs font-medium text-neutral-700 dark:text-neutral-300">
          {column.name}
        </div>
        <div className="flex gap-2">
          <Select
            value={op}
            onChange={(event) => setOp(event.target.value as FilterOp)}
            aria-label="筛选方式"
          >
            <option value="contains">包含</option>
            <option value="equals">等于</option>
            <option value="is_null">为空（NULL）</option>
            <option value="is_not_null">不为空</option>
          </Select>
          {needsValue(op) && (
            <Input
              autoFocus
              value={value}
              onChange={(event) => setValue(event.target.value)}
              placeholder={op === "contains" ? "包含的文字" : "等于的值"}
              aria-label="筛选值"
            />
          )}
        </div>
        <div className="mt-3 flex justify-end gap-2">
          <Button size="sm" onClick={() => onApply(null)} disabled={!current}>
            清除
          </Button>
          <Button variant="primary" size="sm" onClick={apply} disabled={!ready}>
            应用
          </Button>
        </div>
      </div>
    </>
  );
}

/** 可收起的详情面板：显示活动单元格的完整内容。 */
function CellDetail({
  onClose,
  column,
  cell,
}: {
  onClose: () => void;
  column: ColumnMeta | undefined;
  cell: DbCell | undefined;
}) {
  const raw = cell && cell.kind !== "null" ? (cell.value ?? "") : "";
  const json = cell?.kind === "text" || cell?.kind === "json" ? prettyJson(raw) : null;
  const utf8 = cell?.kind === "bytes" ? decodeUtf8(raw) : null;
  const body =
    !cell || cell.kind === "null" ? "NULL" : cell.kind === "bytes" ? hexDump(raw) : (json ?? raw);

  const copy = async () => {
    if (!cell || cell.kind === "null") return;
    const ok = await copyText(raw);
    toast(ok ? "已复制到剪贴板" : "复制失败", ok ? "success" : "error");
  };

  return (
    <aside
      aria-label="单元格详情"
      className="flex w-72 shrink-0 flex-col border-l border-neutral-200 bg-neutral-50/60 dark:border-neutral-800 dark:bg-neutral-950/40"
    >
      <div className="flex h-10 shrink-0 items-center gap-2 border-b border-neutral-200 px-3 dark:border-neutral-800">
        {column ? (
          <>
            <span className="truncate font-mono text-xs font-medium" title={column.name}>
              {column.name}
            </span>
            <span className="shrink-0 text-[11px] text-neutral-500 dark:text-neutral-400">
              {cell?.kind ?? ""}
            </span>
          </>
        ) : (
          <span className="text-xs text-neutral-500 dark:text-neutral-400">单元格详情</span>
        )}
        {cell && cell.kind !== "null" && (
          <button
            type="button"
            onClick={() => void copy()}
            className="ml-auto shrink-0 rounded px-1.5 py-0.5 text-xs text-neutral-600 hover:bg-neutral-200 dark:text-neutral-400 dark:hover:bg-neutral-800"
          >
            复制
          </button>
        )}
        <IconButton icon={X} label="关闭详情" className="ml-auto shrink-0" onClick={onClose} />
      </div>
      <div className="min-h-0 flex-1 overflow-auto px-3 py-2">
        {cell ? (
          <pre
            className={cn(
              "font-mono text-xs leading-5 wrap-anywhere",
              cell.kind === "null" && "italic text-neutral-400 dark:text-neutral-600",
            )}
          >
            {body}
          </pre>
        ) : (
          <p className="text-xs leading-5 text-neutral-500 dark:text-neutral-400">
            点击一个单元格，在这里查看它的完整内容。JSON 会自动美化，二进制同时给出十六进制和文本。
          </p>
        )}
        {utf8 !== null && cell?.kind === "bytes" && (
          <>
            <div className="mt-3 mb-1 text-[11px] font-medium text-neutral-500 dark:text-neutral-400">
              按 UTF-8 解码
            </div>
            <pre className="font-mono text-xs leading-5 wrap-anywhere">{utf8}</pre>
          </>
        )}
      </div>
      {cell && (
        <div className="shrink-0 border-t border-neutral-200 px-3 py-1.5 text-[11px] text-neutral-500 tabular-nums dark:border-neutral-800 dark:text-neutral-400">
          {cell.kind === "null"
            ? "空值"
            : cell.kind === "bytes"
              ? `${raw.length / 2} 字节`
              : `${raw.length} 个字符`}
        </div>
      )}
    </aside>
  );
}
