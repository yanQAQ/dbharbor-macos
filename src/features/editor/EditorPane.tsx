import { shortcuts } from "@/lib/platform";
import { useTranslate } from "@/lib/useTranslate";
import { useCallback, useEffect, useRef, type MouseEvent as ReactMouseEvent } from "react";
import type { RawRows, SchemaEntry } from "@/lib/types";
import { useEditorStore, type EditorTab, type Run, type SplitState } from "@/stores/editor";
import { ResultPanel } from "./ResultPanel";
import { SqlEditor, type SqlEditorHandle } from "./SqlEditor";
import { cancelSplit, scheduleSplit } from "./split";
import type { RunKind, SqlDialectName } from "./shared";
import { cn } from "@/lib/cn";

const MIN_EDITOR_HEIGHT = 120;
const MIN_RESULT_HEIGHT = 80;

interface EditorPaneProps {
  tab: EditorTab;
  active: boolean;
  dialect: SqlDialectName;
  schema: SchemaEntry[] | null;
  defaultSchema: string | null;
  split: SplitState | undefined;
  run: Run | undefined;
  /** 结果面板的高度（像素），各个标签共用。 */
  resultHeight: number;
  onReady: (id: string, handle: SqlEditorHandle | null) => void;
  onRun: (kind: RunKind) => void;
  onResultHeight: (height: number) => void;
  onUndo: (changeId: string) => void;
  onExport: (rows: RawRows, connectionId: string | null) => void;
}

/** 一个编辑器标签：上面是编辑器，下面是这次执行的结果。切换标签时它保持挂载，撤销记录和滚动位置都还在。 */
export function EditorPane({
  tab,
  active,
  dialect,
  schema,
  defaultSchema,
  split,
  run,
  resultHeight,
  onReady,
  onRun,
  onResultHeight,
  onUndo,
  onExport,
}: EditorPaneProps) {
  const t = useTranslate();
  const paneRef = useRef<HTMLDivElement>(null);
  const setTab = useEditorStore((state) => state.setTab);
  // ref 回调保持稳定：每次渲染都换一个的话，React 会先解绑再绑一遍
  const editorRef = useCallback(
    (handle: SqlEditorHandle | null) => onReady(tab.id, handle),
    [tab.id, onReady],
  );

  // 文本或者连接变了：防抖之后重新按语句拆一遍（只解析、不执行）
  useEffect(() => {
    scheduleSplit(tab.id);
    return () => cancelSplit(tab.id);
  }, [tab.id, tab.sql, tab.connectionId]);

  // 结果面板上沿的拖动条：上下分配编辑器和结果的地方
  const startResize = (event: ReactMouseEvent) => {
    event.preventDefault();
    const pane = paneRef.current;
    if (!pane) return;
    const max = Math.max(MIN_RESULT_HEIGHT, pane.clientHeight - MIN_EDITOR_HEIGHT);
    document.body.style.cursor = "row-resize";
    const move = (moved: MouseEvent) => {
      onResultHeight(
        Math.min(
          max,
          Math.max(MIN_RESULT_HEIGHT, pane.getBoundingClientRect().bottom - moved.clientY),
        ),
      );
    };
    const stop = () => {
      window.removeEventListener("mousemove", move);
      window.removeEventListener("mouseup", stop);
      document.body.style.cursor = "";
    };
    window.addEventListener("mousemove", move);
    window.addEventListener("mouseup", stop);
  };

  return (
    <div
      ref={paneRef}
      className={cn("flex min-h-0 flex-1 flex-col", !active && "hidden")}
      role="tabpanel"
      aria-label={tab.title}
    >
      <div className="min-h-0 flex-1">
        <SqlEditor
          ref={editorRef}
          initialDoc={tab.sql}
          initialCursor={tab.cursor}
          dialect={dialect}
          schema={schema}
          defaultSchema={defaultSchema}
          parts={
            split && split.doc === tab.sql && split.connectionId === tab.connectionId
              ? split.parts
              : null
          }
          active={active}
          onChange={(doc) => setTab(tab.id, { sql: doc, updatedAt: Date.now() })}
          onCursor={(cursor) => setTab(tab.id, { cursor })}
          onRun={onRun}
        />
      </div>
      {run ? (
        <>
          <div
            role="separator"
            aria-orientation="horizontal"
            aria-label={t("editor.resize")}
            onMouseDown={startResize}
            className="h-1.5 shrink-0 cursor-row-resize border-t border-neutral-200 bg-neutral-100 transition-colors hover:border-blue-400 hover:bg-blue-100 dark:border-neutral-800 dark:bg-neutral-900 dark:hover:border-blue-500 dark:hover:bg-blue-950/60"
          />
          <div className="shrink-0 overflow-hidden" style={{ height: resultHeight }}>
            <ResultPanel key={run.id} run={run} onUndo={onUndo} onExport={onExport} />
          </div>
        </>
      ) : (
        <Shortcuts />
      )}
    </div>
  );
}

function Shortcuts() {
  const t = useTranslate();
  return (
    <p className="flex h-8 shrink-0 items-center gap-4 overflow-x-auto border-t border-neutral-200 bg-neutral-100/60 px-3 text-[11px] whitespace-nowrap text-neutral-500 dark:border-neutral-800 dark:bg-neutral-900/40 dark:text-neutral-400">
      <span>
        <Kbd>{shortcuts.label("Enter")}</Kbd> {t("help.sc.run")}
      </span>
      <span>
        <Kbd>{shortcuts.label("Enter", true)}</Kbd> {t("editor.all")}
      </span>
      <span>
        <Kbd>{shortcuts.label("E")}</Kbd> EXPLAIN
      </span>
      <span>
        <Kbd>{shortcuts.label("F", true)}</Kbd> {t("editor.format")}
      </span>
      <span>
        <Kbd>{shortcuts.label("/")}</Kbd> {t("editor.comment")}
      </span>
      <span>
        <Kbd>{t("editor.drag", { alt: shortcuts.alt })}</Kbd> {t("editor.multi")}
      </span>
    </p>
  );
}

function Kbd({ children }: { children: string }) {
  return (
    <kbd className="rounded border border-neutral-300 bg-white px-1 font-sans text-[10px] text-neutral-600 dark:border-neutral-700 dark:bg-neutral-800 dark:text-neutral-300">
      {children}
    </kbd>
  );
}
