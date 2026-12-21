import { useTranslate } from "@/lib/useTranslate";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Copy } from "@/components/ui/icons";
import { IconButton } from "@/components/ui/IconButton";
import { cn } from "@/lib/cn";
import type { RawRows } from "@/lib/types";
import { copyText, formatCell } from "@/features/connections/valueFormat";

const ROW_HEIGHT = 26;
const HEADER_HEIGHT = 30;
const INDEX_WIDTH = 56;
/** 视口上下各多画几行：滚动条拖得快时也不露白。 */
const OVERSCAN_ROWS = 8;
const MIN_WIDTH = 72;
const MAX_WIDTH = 460;
/** 估列宽时看前这么多行。 */
const SAMPLE_ROWS = 300;

/** 列宽：按表头和前面若干行里最长的值估，上下都留余地。十万行也只看前几百行。 */
function columnWidths(rows: RawRows): number[] {
  const longest = rows.columns.map((column) => column.name.length);
  for (const row of rows.rows.slice(0, SAMPLE_ROWS)) {
    row.forEach((cell, col) => {
      const length = formatCell(cell).length;
      if (length > (longest[col] ?? 0)) longest[col] = length;
    });
  }
  return longest.map((length) =>
    Math.min(MAX_WIDTH, Math.max(MIN_WIDTH, Math.min(length, 60) * 7.4 + 28)),
  );
}

interface ResultGridProps {
  rows: RawRows;
  /** 无障碍名称，例如"结果 1（users）"。 */
  label: string;
}

/**
 * 查询结果的网格。只画看得见的那几十行（行高固定），所以十万行滚动起来也是一个速度；
 * 列宽只按开头的一部分估一次。这里是只读的：格子不能编辑，写数据请走“连接”视图的网格。
 */
export function ResultGrid({ rows, label }: ResultGridProps) {
  const t = useTranslate();
  const scrollRef = useRef<HTMLDivElement>(null);
  const frame = useRef<number | null>(null);
  const [range, setRange] = useState({ start: 0, end: 0 });
  const [selected, setSelected] = useState<{ row: number; col: number } | null>(null);
  const widths = useMemo(() => columnWidths(rows), [rows]);
  const totalWidth = INDEX_WIDTH + widths.reduce((sum, width) => sum + width, 0);
  const count = rows.rows.length;

  const measure = useCallback(() => {
    frame.current = null;
    const node = scrollRef.current;
    if (!node) return;
    const start = Math.max(0, Math.floor(node.scrollTop / ROW_HEIGHT) - OVERSCAN_ROWS);
    const end = Math.min(
      count,
      Math.ceil((node.scrollTop + node.clientHeight) / ROW_HEIGHT) + OVERSCAN_ROWS,
    );
    setRange((previous) =>
      previous.start === start && previous.end === end ? previous : { start, end },
    );
  }, [count]);

  // 换了一份结果：回到左上角，清掉选中的格子
  useEffect(() => {
    setSelected(null);
    const node = scrollRef.current;
    if (node) {
      node.scrollTop = 0;
      node.scrollLeft = 0;
    }
    measure();
  }, [rows, measure]);

  // 结果面板拉高拉矮时可见的行数变了
  useEffect(() => {
    const node = scrollRef.current;
    if (!node) return;
    const observer = new ResizeObserver(() => measure());
    observer.observe(node);
    return () => observer.disconnect();
  }, [measure]);

  useEffect(
    () => () => {
      if (frame.current !== null) window.cancelAnimationFrame(frame.current);
    },
    [],
  );

  const onScroll = (): void => {
    if (frame.current === null) frame.current = window.requestAnimationFrame(measure);
  };

  const selectedCell = selected ? (rows.rows[selected.row]?.[selected.col] ?? null) : null;
  const selectedColumn = selected ? (rows.columns[selected.col] ?? null) : null;

  return (
    <div className="flex h-full min-h-0 flex-col">
      <div
        ref={scrollRef}
        role="grid"
        aria-label={label}
        aria-rowcount={count + 1}
        aria-colcount={rows.columns.length + 1}
        data-rows={count}
        tabIndex={0}
        onScroll={onScroll}
        className="min-h-0 flex-1 overflow-auto bg-white outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-blue-500 dark:bg-neutral-950"
      >
        <div
          style={{
            position: "relative",
            width: totalWidth,
            height: HEADER_HEIGHT + count * ROW_HEIGHT,
          }}
        >
          <div
            role="row"
            aria-rowindex={1}
            className="sticky top-0 z-10 flex border-b border-neutral-200 bg-neutral-100 text-neutral-500 dark:border-neutral-800 dark:bg-neutral-900 dark:text-neutral-400"
            style={{ height: HEADER_HEIGHT, width: totalWidth }}
          >
            <div
              role="columnheader"
              aria-colindex={1}
              className="sticky left-0 z-20 shrink-0 border-r border-neutral-200 bg-neutral-100 px-2 text-right text-[11px] leading-[30px] tabular-nums dark:border-neutral-800 dark:bg-neutral-900"
              style={{ width: INDEX_WIDTH }}
            >
              #
            </div>
            {rows.columns.map((column, col) => (
              <div
                key={`${col}:${column.name}`}
                role="columnheader"
                aria-colindex={col + 2}
                title={
                  column.declaredType ? `${column.name} · ${column.declaredType}` : column.name
                }
                className="shrink-0 truncate px-2 text-[11px] font-medium leading-[30px]"
                style={{ width: widths[col] }}
              >
                {column.name}
              </div>
            ))}
          </div>
          <div
            role="rowgroup"
            className="absolute left-0 right-0"
            style={{ top: HEADER_HEIGHT + range.start * ROW_HEIGHT }}
          >
            {rows.rows.slice(range.start, range.end).map((row, offset) => {
              const index = range.start + offset;
              return (
                <div
                  key={index}
                  role="row"
                  aria-rowindex={index + 2}
                  className={cn(
                    "absolute left-0 flex text-xs",
                    index % 2 === 1 && "bg-neutral-50/80 dark:bg-neutral-900/40",
                  )}
                  style={{ top: offset * ROW_HEIGHT, height: ROW_HEIGHT, width: totalWidth }}
                >
                  <div
                    role="rowheader"
                    className="sticky left-0 z-[5] shrink-0 border-r border-neutral-200 bg-white px-2 text-right leading-[26px] text-neutral-400 tabular-nums dark:border-neutral-800 dark:bg-neutral-950 dark:text-neutral-600"
                    style={{ width: INDEX_WIDTH }}
                  >
                    {index + 1}
                  </div>
                  {row.map((cell, col) => {
                    const isPicked = selected?.row === index && selected?.col === col;
                    return (
                      <div
                        key={col}
                        role="gridcell"
                        aria-colindex={col + 2}
                        aria-selected={isPicked}
                        onClick={() => setSelected({ row: index, col })}
                        className={cn(
                          "shrink-0 cursor-default truncate px-2 font-mono leading-[26px] text-neutral-800 dark:text-neutral-200",
                          cell.kind === "null" && "italic text-neutral-400 dark:text-neutral-600",
                          isPicked &&
                            "bg-blue-50 ring-1 ring-inset ring-blue-500 dark:bg-blue-950/60 dark:text-blue-100",
                        )}
                        style={{ width: widths[col] }}
                      >
                        {formatCell(cell)}
                      </div>
                    );
                  })}
                </div>
              );
            })}
          </div>
        </div>
      </div>
      {selected && selectedColumn && selectedCell && (
        <div className="flex max-h-32 shrink-0 items-start gap-2 border-t border-neutral-200 bg-neutral-50 px-3 py-2 dark:border-neutral-800 dark:bg-neutral-900">
          <span className="mt-0.5 shrink-0 font-mono text-xs font-medium text-neutral-600 dark:text-neutral-300">
            {selectedColumn.name}
            {selectedColumn.declaredType && (
              <span className="ml-1.5 font-sans text-neutral-400">
                {selectedColumn.declaredType}
              </span>
            )}
          </span>
          <pre className="min-w-0 flex-1 overflow-auto font-mono text-xs leading-5 whitespace-pre-wrap break-all text-neutral-800 dark:text-neutral-100">
            {formatCell(selectedCell)}
          </pre>
          <IconButton
            icon={Copy}
            label={t("result.copy")}
            onClick={() => void copyText(selectedCell.value ?? "")}
          />
        </div>
      )}
    </div>
  );
}
