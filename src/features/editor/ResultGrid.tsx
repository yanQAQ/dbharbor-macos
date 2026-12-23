import { useTranslate } from "@/lib/useTranslate";
import { memo, useLayoutEffect, useMemo, useRef, useState } from "react";
import { flushSync } from "react-dom";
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

/** 数据行从固定表头下方开始。滚动到边界时 WebKit 的弹性滚动可能暂时越界。 */
function visibleRows(node: HTMLElement, count: number) {
  const height = Math.max(0, node.clientHeight - HEADER_HEIGHT);
  const top = Math.max(0, Math.min(node.scrollTop, count * ROW_HEIGHT - height));
  return {
    start: Math.floor(top / ROW_HEIGHT),
    end: Math.min(count, Math.ceil((top + height) / ROW_HEIGHT)),
  };
}

function bufferedRows(visible: { start: number; end: number }, count: number) {
  return {
    start: Math.max(0, visible.start - OVERSCAN_ROWS),
    end: Math.min(count, visible.end + OVERSCAN_ROWS),
  };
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
export const ResultGrid = memo(function ResultGrid({ rows, label }: ResultGridProps) {
  const t = useTranslate();
  const scrollRef = useRef<HTMLDivElement>(null);
  const [range, setRange] = useState({ start: 0, end: 0 });
  const [selected, setSelected] = useState<{ row: number; col: number } | null>(null);
  const widths = useMemo(() => columnWidths(rows), [rows]);
  const totalWidth = INDEX_WIDTH + widths.reduce((sum, width) => sum + width, 0);
  const count = rows.rows.length;

  // 首屏绘制前完成重置和测量，避免换结果后的首次滚动被迟到的重置覆盖。
  useLayoutEffect(() => {
    const node = scrollRef.current;
    if (!node) return;
    setSelected(null);
    node.scrollTop = 0;
    node.scrollLeft = 0;
    const measure = () => {
      const next = bufferedRows(visibleRows(node, count), count);
      setRange((prev) => (prev.start === next.start && prev.end === next.end ? prev : next));
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(node);
    return () => observer.disconnect();
  }, [rows, count]);

  const onScroll = (): void => {
    const node = scrollRef.current;
    if (!node) return;
    const visible = visibleRows(node, count);
    // 拖动滚动条跳出缓冲区时，在这次绘制前补齐数据。再等一帧会先露出空白。
    if (visible.start < range.start || visible.end > range.end) {
      flushSync(() => setRange(bufferedRows(visible, count)));
      return;
    }
    // 连续滚动消耗一半缓冲区才补一次，横向滚动和微小位移都不重绘。
    const margin = OVERSCAN_ROWS / 2;
    if (
      (range.start > 0 && visible.start - range.start < margin) ||
      (range.end < count && range.end - visible.end < margin)
    ) {
      setRange(bufferedRows(visible, count));
    }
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
        className="min-h-0 flex-1 overflow-auto bg-white [overflow-anchor:none] outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-blue-500 dark:bg-neutral-950"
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
              // 无状态的行按视口位置复用 DOM，选中、点击和无障碍行号始终使用实际索引。
              const index = range.start + offset;
              return (
                <div
                  key={offset}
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
});
