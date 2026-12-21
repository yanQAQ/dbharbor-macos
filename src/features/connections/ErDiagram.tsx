import { useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  ArrowLeft,
  KeyRound,
  LoaderCircle,
  Maximize,
  Network,
  ZoomIn,
  ZoomOut,
} from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { IconButton } from "@/components/ui/IconButton";
import { Input, Select } from "@/components/ui/controls";
import { cn } from "@/lib/cn";
import { ipc } from "@/lib/ipc";
import type { ErDiagram as Diagram, ErEdge, ErTable } from "@/lib/types";
import { useSessionQuery } from "@/lib/useSessionQuery";
import { useWorkspaceStore, type WorkspaceTab } from "@/stores/workspace";
import { LoadError } from "./LoadError";

const MIN_ZOOM = 0.2;
const MAX_ZOOM = 2.5;
/** 画布四周留的空白。 */
const PADDING = 24;
/** 盒子边框的宽度（class 里的 `border`）。 */
const BORDER = 1;
const FILTER_DELAY = 300;
/** 筛选文字最多这么长（与后端 `er::MAX_FILTER` 一致）；后端自己也查。 */
const FILTER_MAX = 200;

const clamp = (value: number, low: number, high: number): number =>
  Math.min(high, Math.max(low, value));

/** 一条关系线的路径：从外键那一行出发，绕到被引用的那一行（或表头）。 */
function edgePath(from: ErTable, to: ErTable, edge: ErEdge, headerHeight: number): string {
  const start = from.columns[edge.fromColumn];
  if (!start) return "";
  const endY =
    edge.toColumn === null
      ? to.y + headerHeight / 2
      : (to.columns[edge.toColumn]?.y ?? to.y + headerHeight / 2);
  // 自引用：从盒子右边出去，再绕回右边
  if (from === to) {
    const x = from.x + from.width;
    const bend = 36;
    return `M ${x} ${start.y} C ${x + bend} ${start.y}, ${x + bend} ${endY}, ${x} ${endY}`;
  }
  // 父表在右边（成环时绕回去的那条线：分层时跳过了它，被引用的表排到了引用它的表右边）：
  // 从子表的右边出发，到父表的左边
  if (to.x >= from.x + from.width) {
    const x1 = from.x + from.width;
    const x2 = to.x;
    const mid = (x1 + x2) / 2;
    return `M ${x1} ${start.y} C ${mid} ${start.y}, ${mid} ${endY}, ${x2} ${endY}`;
  }
  // 父表在左边（通常都是这样）：从子表的左边出发，到父表的右边。有关系的两张表一定不在同一列，
  // 所以到这里父表必然整个在左边
  const x1 = from.x;
  const x2 = to.x + to.width;
  const mid = (x1 + x2) / 2;
  return `M ${x1} ${start.y} C ${mid} ${start.y}, ${mid} ${endY}, ${x2} ${endY}`;
}

/** 把整张图放进视口时要用的缩放比例，以及该对着视口正中的那一点（图上的坐标）。 */
function fitOf(diagram: Diagram, viewport: HTMLElement) {
  const room = (size: number) => Math.max(1, size - PADDING * 2);
  return {
    target: clamp(
      Math.min(
        room(viewport.clientWidth) / diagram.width,
        room(viewport.clientHeight) / diagram.height,
      ),
      MIN_ZOOM,
      1,
    ),
    x: diagram.width / 2,
    y: diagram.height / 2,
  };
}

/**
 * ER 图：一个范围里的表和它们之间的外键关系，自动排好位置。只读——结构和关系都取自内省，
 * 这里不发任何语句。点一张表回到它的详情；悬停一张表，与它有关的关系线亮起来。
 */
export function ErDiagramView({ tab }: { tab: WorkspaceTab }) {
  const connectionId = tab.connectionId;
  const setPane = useWorkspaceStore((state) => state.setPane);
  const select = useWorkspaceStore((state) => state.select);
  const [scope, setScope] = useState(tab.cache.er.scope);
  const [filterDraft, setFilterDraft] = useState(tab.cache.er.filterDraft);
  const [filter, setFilter] = useState(tab.cache.er.filter);
  const diagramKey = JSON.stringify([scope, filter]);
  useLayoutEffect(() => {
    tab.cache.er = { scope, filterDraft, filter };
  }, [tab, scope, filterDraft, filter]);
  const [zoom, setZoom] = useState(() => tab.cache.cameras.get(diagramKey)?.zoom ?? 1);
  const [hover, setHover] = useState<number | null>(null);
  const viewportRef = useRef<HTMLDivElement | null>(null);
  const zoomRef = useRef(1);
  zoomRef.current = zoom;
  /** 缩放时保持不动的那一点（图上的坐标）和它在视口里的位置。 */
  const anchorRef = useRef<{ x: number; y: number; px: number; py: number } | null>(null);
  // `useId` 给的名字带标点，放在 url(#…) 里不稳妥：只留字母数字
  const markerId = useId().replace(/[^a-zA-Z0-9_-]/g, "");

  // 筛选停顿一下再发请求，不要每敲一个字读一遍全部表的结构
  useEffect(() => {
    const text = filterDraft.trim();
    if (text === (filter ?? "")) return;
    const timer = setTimeout(() => setFilter(text === "" ? null : text), FILTER_DELAY);
    return () => clearTimeout(timer);
  }, [filterDraft, filter]);

  const { data, error, loading, reload } = useSessionQuery(
    tab.cache.diagrams,
    diagramKey,
    async () => {
      await tab.cache.invalidating;
      return ipc.erDiagram(connectionId, scope, filter, tab.cache.objects.revision);
    },
    tab.cache.previews && scope === null && filter === null
      ? async () => {
          const preview = await ipc.metadataPreview(connectionId, "diagram");
          return preview?.kind === "diagram" ? preview.data : null;
        }
      : undefined,
  );

  const zoomTo = (next: number, px: number, py: number) => {
    const element = viewportRef.current;
    if (!element) return;
    const current = zoomRef.current;
    const target = clamp(next, MIN_ZOOM, MAX_ZOOM);
    if (target === current) return;
    anchorRef.current = {
      x: (element.scrollLeft + px) / current,
      y: (element.scrollTop + py) / current,
      px,
      py,
    };
    setZoom(target);
  };
  const zoomAround = (factor: number) => {
    const element = viewportRef.current;
    if (!element) return;
    zoomTo(zoomRef.current * factor, element.clientWidth / 2, element.clientHeight / 2);
  };
  /** 整张图放进窗口里，居中：放得下就是原样大小，放不下就缩小到刚好放得下。 */
  const fit = () => {
    const element = viewportRef.current;
    if (!data || !element) return;
    const { target, x, y } = fitOf(data, element);
    anchorRef.current = { x, y, px: element.clientWidth / 2, py: element.clientHeight / 2 };
    if (target === zoomRef.current) {
      // 比例不变时没有重新渲染：直接摆正
      element.scrollLeft = x * target - element.clientWidth / 2;
      element.scrollTop = y * target - element.clientHeight / 2;
      anchorRef.current = null;
      return;
    }
    setZoom(target);
  };

  useLayoutEffect(() => {
    const anchor = anchorRef.current;
    const element = viewportRef.current;
    if (!anchor || !element) return;
    element.scrollLeft = anchor.x * zoom - anchor.px;
    element.scrollTop = anchor.y * zoom - anchor.py;
    anchorRef.current = null;
  }, [zoom]);

  // ⌘ / Ctrl + 滚轮缩放（围绕鼠标所在的那一点）；普通滚动留给容器平移。
  // React 的 onWheel 是被动监听，拦不住页面的滚动，所以自己挂一个。
  // 滚动容器要等图读出来才有：它出现（或消失）的时候挂（或摘）。
  const zoomToRef = useRef(zoomTo);
  zoomToRef.current = zoomTo;
  const hasCanvas = data !== null && data.tables.length > 0;
  useEffect(() => {
    const element = viewportRef.current;
    if (!element) return;
    const onWheel = (event: WheelEvent) => {
      if (!event.metaKey && !event.ctrlKey) return;
      event.preventDefault();
      const rect = element.getBoundingClientRect();
      zoomToRef.current(
        zoomRef.current * Math.exp(-event.deltaY * 0.002),
        event.clientX - rect.left,
        event.clientY - rect.top,
      );
    };
    element.addEventListener("wheel", onWheel, { passive: false });
    return () => element.removeEventListener("wheel", onWheel);
  }, [hasCanvas]);

  const selectTable = (table: ErTable) => select(connectionId, { kind: "table", name: table.name });

  const paths = useMemo(() => {
    if (!data) return [];
    return data.edges.map((edge, index) => {
      const from = data.tables[edge.fromTable];
      const to = data.tables[edge.toTable];
      if (!from || !to) return null;
      return { edge, index, from, to, d: edgePath(from, to, edge, data.headerHeight) };
    });
  }, [data]);
  const neighbours = useMemo(() => {
    const connected = new Set<number>();
    if (hover !== null && data) {
      for (const edge of data.edges) {
        if (edge.fromTable === hover) connected.add(edge.toTable);
        if (edge.toTable === hover) connected.add(edge.fromTable);
      }
    }
    return connected;
  }, [data, hover]);

  // 每个范围和筛选各自记住视口；同一张图后台更新时保持用户所在的位置。
  const fitRef = useRef(fit);
  fitRef.current = fit;
  useLayoutEffect(() => {
    const element = viewportRef.current;
    if (!element || !hasCanvas) return;
    const saved = tab.cache.cameras.get(diagramKey);
    if (!saved) {
      fitRef.current();
    } else if (saved.zoom === zoomRef.current) {
      element.scrollLeft = saved.left;
      element.scrollTop = saved.top;
    } else {
      anchorRef.current = { x: saved.left / saved.zoom, y: saved.top / saved.zoom, px: 0, py: 0 };
      setZoom(saved.zoom);
    }
    // 切换筛选时旧画布可能已被移出 DOM，此时读取 scrollTop 会变成 0。
    const save = () => {
      if (element.isConnected) {
        tab.cache.cameras.set(diagramKey, {
          left: element.scrollLeft,
          top: element.scrollTop,
          zoom: zoomRef.current,
        });
      }
    };
    element.addEventListener("scroll", save);
    return () => element.removeEventListener("scroll", save);
  }, [tab, diagramKey, hasCanvas]);

  useLayoutEffect(() => {
    const element = viewportRef.current;
    if (element && hasCanvas && !anchorRef.current) {
      tab.cache.cameras.set(diagramKey, { left: element.scrollLeft, top: element.scrollTop, zoom });
    }
  }, [tab, diagramKey, hasCanvas, zoom]);

  const openObject = () => setPane(connectionId, "object");

  return (
    <section
      className="flex min-w-0 flex-1 flex-col"
      aria-label="ER 图"
      data-er-view={data ? "ready" : loading ? "loading" : "error"}
    >
      <header className="flex h-11 shrink-0 items-center gap-2 border-b border-neutral-200 px-4 dark:border-neutral-800">
        <IconButton icon={ArrowLeft} label="回到对象详情" onClick={openObject} data-er-back />
        <Network className="h-4 w-4 shrink-0 text-neutral-500 dark:text-neutral-400" aria-hidden />
        <h2 className="shrink-0 text-[13px] font-semibold">ER 图</h2>
        {scope !== null && !data && error && (
          <button type="button" className="link-action text-xs" onClick={() => setScope(null)}>
            回到默认范围
          </button>
        )}
        {data && data.scopes.length > 0 && (
          <Select
            aria-label="ER 图的范围"
            className="h-7 min-w-0 max-w-56 font-mono text-xs"
            value={data.scope ?? ""}
            disabled={data.scopes.length === 1}
            onChange={(event) => setScope(event.target.value)}
            data-er-scope
          >
            {data.scopes.map((name) => (
              <option key={name} value={name}>
                {name}
              </option>
            ))}
          </Select>
        )}
        <div className="w-52 shrink">
          <Input
            value={filterDraft}
            onChange={(event) => setFilterDraft(event.target.value)}
            placeholder="只画名字包含…的表"
            aria-label="筛选要画的表"
            className="h-7 px-2 text-xs"
            maxLength={FILTER_MAX}
            data-er-filter
          />
        </div>
        {data && (
          <span className="shrink-0 text-[11px] text-neutral-500 tabular-nums dark:text-neutral-400">
            {data.tables.length} 张表 · {data.edges.length} 条关系线{loading && " · 正在更新…"}
          </span>
        )}
        <div className="ml-auto flex shrink-0 items-center gap-1">
          <IconButton
            icon={ZoomOut}
            label="缩小"
            onClick={() => zoomAround(1 / 1.25)}
            disabled={!data || zoom <= MIN_ZOOM}
            data-er-zoom-out
          />
          <span className="w-11 text-center text-[11px] text-neutral-500 tabular-nums dark:text-neutral-400">
            {Math.round(zoom * 100)}%
          </span>
          <IconButton
            icon={ZoomIn}
            label="放大"
            onClick={() => zoomAround(1.25)}
            disabled={!data || zoom >= MAX_ZOOM}
            data-er-zoom-in
          />
          <IconButton
            icon={Maximize}
            label="整张图放进窗口"
            onClick={fit}
            disabled={!data}
            data-er-fit
          />
        </div>
      </header>

      {data &&
        data.notes.map((note) => (
          <div key={note} className="shrink-0 px-4 pt-2">
            <Alert tone="info">
              <p>{note}</p>
            </Alert>
          </div>
        ))}

      <div className="min-h-0 flex-1 bg-white dark:bg-neutral-950/20">
        {!data ? (
          <div className="p-4">
            {error ? (
              <LoadError error={error} connectionId={connectionId} onRetry={reload} />
            ) : (
              <p className="flex items-center gap-2 text-xs text-neutral-500 dark:text-neutral-400">
                {loading && <LoaderCircle className="h-3.5 w-3.5 animate-spin" aria-hidden />}
                正在读取表的结构，表多的时候要等一会儿…
              </p>
            )}
          </div>
        ) : data.tables.length === 0 ? (
          <div className="p-4">
            <p className="text-[13px] text-neutral-500 dark:text-neutral-400">
              {filter ? `没有名字包含「${filter}」的表。` : "这个范围里没有表。"}
            </p>
          </div>
        ) : (
          <div
            ref={viewportRef}
            className="relative h-full overflow-auto"
            data-er-viewport
            tabIndex={-1}
          >
            {/* 滚动区域的大小按缩放后的尺寸给；里面的内容整体缩放 */}
            <div
              className="relative"
              style={{
                width: data.width * zoom + PADDING * 2,
                height: data.height * zoom + PADDING * 2,
              }}
            >
              <div
                className="absolute left-0 top-0"
                style={{
                  width: data.width + PADDING * 2,
                  height: data.height + PADDING * 2,
                  transform: `scale(${zoom})`,
                  transformOrigin: "0 0",
                }}
              >
                <svg
                  className="absolute"
                  style={{ left: PADDING, top: PADDING }}
                  width={data.width}
                  height={data.height}
                  aria-hidden
                >
                  <defs>
                    <marker
                      id={markerId}
                      viewBox="0 0 10 10"
                      refX="9"
                      refY="5"
                      markerWidth="8"
                      markerHeight="8"
                      orient="auto-start-reverse"
                      markerUnits="userSpaceOnUse"
                    >
                      <path
                        d="M 0 0 L 10 5 L 0 10 z"
                        className="fill-neutral-400 dark:fill-neutral-500"
                      />
                    </marker>
                    <marker
                      id={`${markerId}-on`}
                      viewBox="0 0 10 10"
                      refX="9"
                      refY="5"
                      markerWidth="8"
                      markerHeight="8"
                      orient="auto-start-reverse"
                      markerUnits="userSpaceOnUse"
                    >
                      <path d="M 0 0 L 10 5 L 0 10 z" className="fill-blue-500" />
                    </marker>
                  </defs>
                  {paths.map((item) => {
                    if (!item) return null;
                    const touches =
                      hover === null ||
                      item.edge.fromTable === hover ||
                      item.edge.toTable === hover;
                    return (
                      <path
                        key={item.index}
                        d={item.d}
                        fill="none"
                        strokeWidth={hover !== null && touches ? 2 : 1.25}
                        strokeLinecap="round"
                        markerEnd={`url(#${markerId}${hover !== null && touches ? "-on" : ""})`}
                        className={cn(
                          "transition-opacity",
                          hover !== null && touches
                            ? "stroke-blue-500"
                            : "stroke-neutral-400 dark:stroke-neutral-500",
                          hover !== null && !touches && "opacity-20",
                        )}
                        data-er-edge={`${item.from.name} -> ${item.to.name}`}
                        data-er-touched={hover === null ? undefined : touches ? "yes" : "no"}
                      />
                    );
                  })}
                </svg>
                {data.tables.map((table, index) => {
                  // 悬停一张表时，与它有关系的表和线都留着，其余的淡下去
                  const dimmed = hover !== null && hover !== index && !neighbours.has(index);
                  return (
                    <div
                      key={table.name}
                      role="button"
                      tabIndex={0}
                      title={table.name}
                      aria-label={`表 ${table.name}`}
                      onClick={() => selectTable(table)}
                      onKeyDown={(event) => {
                        if (event.key === "Enter" || event.key === " ") {
                          event.preventDefault();
                          selectTable(table);
                        }
                      }}
                      onMouseEnter={() => setHover(index)}
                      onMouseLeave={() => setHover(null)}
                      className={cn(
                        "absolute flex cursor-pointer flex-col overflow-hidden rounded-md border bg-white text-left shadow-sm transition-opacity select-none focus-visible:outline-2 focus-visible:outline-blue-500 dark:bg-neutral-900",
                        hover === index
                          ? "border-blue-400 dark:border-blue-500"
                          : "border-neutral-300 dark:border-neutral-700",
                        dimmed && "opacity-40",
                      )}
                      style={{
                        // 盒子有 1px 的边框：往外让出边框的宽度，盒子的里面才是后端算好的位置和尺寸
                        // （行的高和中线、关系线的端点都按它算）
                        left: PADDING + table.x - BORDER,
                        top: PADDING + table.y - BORDER,
                        width: table.width + 2 * BORDER,
                        height: table.height + 2 * BORDER,
                      }}
                      data-er-table={table.name}
                      data-er-touched={hover === null ? undefined : dimmed ? "no" : "yes"}
                    >
                      <div
                        className="flex shrink-0 items-center gap-1.5 border-b border-neutral-200 bg-neutral-100 px-2 font-mono text-xs font-semibold text-neutral-800 dark:border-neutral-700 dark:bg-neutral-800/70 dark:text-neutral-100"
                        style={{ height: data.headerHeight }}
                      >
                        <span className="truncate">{table.label}</span>
                      </div>
                      {table.columns.length === 0 && (
                        <div
                          className="flex shrink-0 items-center px-2 text-xs text-neutral-400"
                          style={{ height: data.rowHeight }}
                        >
                          （没有列）
                        </div>
                      )}
                      {table.columns.map((column) => (
                        <div
                          key={column.name}
                          className="flex shrink-0 items-center gap-1.5 border-b border-neutral-100 px-2 last:border-b-0 dark:border-neutral-800/60"
                          style={{ height: data.rowHeight }}
                          title={
                            column.references
                              ? `${column.name} ${column.declaredType} → ${column.references}`
                              : `${column.name} ${column.declaredType}`
                          }
                        >
                          <KeyRound
                            className={cn(
                              "h-3 w-3 shrink-0",
                              column.primaryKey
                                ? "text-amber-600 dark:text-amber-400"
                                : "text-transparent",
                            )}
                            aria-label={column.primaryKey ? "主键" : undefined}
                          />
                          <span
                            className={cn(
                              "truncate font-mono text-xs",
                              !column.nullable &&
                                "font-semibold text-neutral-900 dark:text-neutral-100",
                            )}
                          >
                            {column.name}
                          </span>
                          <span
                            className={cn(
                              "ml-auto shrink-0 truncate text-[10px]",
                              column.references
                                ? "text-blue-600 dark:text-blue-400"
                                : "text-neutral-400 dark:text-neutral-500",
                            )}
                          >
                            {column.references
                              ? `→ ${column.references.split(".").pop()}`
                              : column.declaredType}
                          </span>
                        </div>
                      ))}
                      {table.hiddenColumns > 0 && (
                        <div
                          className="flex shrink-0 items-center bg-neutral-50 px-2 text-[10px] text-neutral-400 dark:bg-neutral-800/40 dark:text-neutral-500"
                          style={{ height: data.rowHeight }}
                        >
                          还有 {table.hiddenColumns} 列没有列出
                        </div>
                      )}
                    </div>
                  );
                })}
              </div>
            </div>
          </div>
        )}
      </div>
    </section>
  );
}
