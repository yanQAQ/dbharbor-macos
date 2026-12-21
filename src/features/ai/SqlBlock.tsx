import { useState } from "react";
import { Copy, Download, ExternalLink, Play } from "@/components/ui/icons";
import { Button } from "@/components/ui/Button";
import { Alert } from "@/components/ui/Alert";
import { ExportDialog } from "@/features/editor/ExportDialog";
import { ensureConnected } from "@/features/editor/run";
import { ResultGrid } from "@/features/editor/ResultGrid";
import { isWrite } from "@/features/editor/shared";
import { copyText } from "@/features/connections/valueFormat";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { RawRows } from "@/lib/types";
import { useEditorStore } from "@/stores/editor";
import { useUiStore } from "@/stores/ui";

const NOT_READ_ONLY =
  "这里只执行只读查询。要执行写操作，请到 SQL 编辑器里，或者让 AI 提议、由你在确认卡片上决定。";

/**
 * 模型回答里的一个 SQL 代码块：可以复制、放到 SQL 编辑器里、当作只读查询执行。
 *
 * "执行"只跑纯读的语句：先让后端判这一句是不是只读的（与 SQL 编辑器同一个分级器），不是就不执行。
 * 就算分级器放行了、闸门却要确认，也说明它不是纯读的——那份提议立刻作废，这里不出确认卡片。
 * 执行的结果只给人看，不会发给模型。
 */
export function SqlBlock({
  sql,
  connectionId,
  onFollowUp,
}: {
  sql: string;
  connectionId: string | null;
  /** 把一句话填进输入框（"基于这个结果继续分析"）。 */
  onFollowUp?: (prompt: string) => void;
}) {
  const [result, setResult] = useState<RawRows | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const [exporting, setExporting] = useState(false);

  const copy = async (): Promise<void> => {
    if (!(await copyText(sql))) return;
    setCopied(true);
    window.setTimeout(() => setCopied(false), 1500);
  };

  const openInEditor = (): void => {
    useEditorStore.getState().addTab({ sql, connectionId, title: "来自 AI 助手" });
    useUiStore.getState().navigate("editor");
  };

  const run = async (): Promise<void> => {
    if (!connectionId) return;
    setBusy(true);
    setError(null);
    try {
      await ensureConnected(connectionId);
      const parts = await ipc.editorSplit(connectionId, sql);
      const part = parts.length === 1 ? parts[0] : null;
      if (!part || part.refused !== null || isWrite(part)) {
        setError(NOT_READ_ONLY);
        return;
      }
      const outcome = await ipc.safetyRunSql(connectionId, "editor", sql, []);
      if (outcome.kind === "proposal") {
        void ipc.safetyDiscard(outcome.proposal.id).catch(() => {});
        setError(NOT_READ_ONLY);
        return;
      }
      setResult(outcome.results[0] ?? null);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="my-2 overflow-hidden rounded-md border border-neutral-200 dark:border-neutral-800">
      <div className="flex items-center justify-between gap-2 border-b border-neutral-200 bg-neutral-50 px-2 py-1 dark:border-neutral-800 dark:bg-neutral-900">
        <span className="text-[11px] font-medium uppercase tracking-wide text-neutral-500 dark:text-neutral-400">
          SQL
        </span>
        <span className="flex items-center gap-1">
          <Button size="sm" variant="ghost" onClick={() => void copy()} data-sql-copy>
            <Copy className="h-3.5 w-3.5" aria-hidden />
            {copied ? "已复制" : "复制"}
          </Button>
          <Button
            size="sm"
            variant="ghost"
            onClick={openInEditor}
            disabled={!connectionId}
            data-sql-open
          >
            <ExternalLink className="h-3.5 w-3.5" aria-hidden />
            在编辑器中打开
          </Button>
          <Button
            size="sm"
            variant="ghost"
            onClick={() => void run()}
            disabled={!connectionId || busy}
            data-sql-run
          >
            <Play className="h-3.5 w-3.5" aria-hidden />
            {busy ? "执行中…" : "执行（只读）"}
          </Button>
        </span>
      </div>
      <pre className="overflow-x-auto bg-white p-3 font-mono text-xs leading-5 text-neutral-800 dark:bg-neutral-950 dark:text-neutral-200">
        <code className="whitespace-pre">{sql}</code>
      </pre>
      {error && (
        <div className="border-t border-neutral-200 p-2 dark:border-neutral-800">
          <Alert>{error}</Alert>
        </div>
      )}
      {result && (
        <div className="border-t border-neutral-200 p-2 dark:border-neutral-800" data-sql-result>
          <div className="mb-2 flex items-center justify-between gap-2 text-xs text-neutral-500 dark:text-neutral-400">
            <span>
              返回 {result.rows.length} 行、{result.columns.length} 列
              {result.truncated && "（已按行数上限截断）"}
            </span>
            <span className="flex items-center gap-1">
              <Button
                size="sm"
                variant="ghost"
                onClick={() => setExporting(true)}
                disabled={!connectionId}
              >
                <Download className="h-3.5 w-3.5" aria-hidden />
                导出
              </Button>
              {onFollowUp && (
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={() => onFollowUp("请基于上面这条查询的结果继续分析：")}
                  data-sql-follow-up
                >
                  让 AI 接着分析
                </Button>
              )}
            </span>
          </div>
          <div className="h-64">
            <ResultGrid rows={result} label="代码块的查询结果" />
          </div>
        </div>
      )}
      {exporting && result && (
        <ExportDialog
          rows={result}
          connectionId={connectionId}
          onClose={() => setExporting(false)}
        />
      )}
    </div>
  );
}
