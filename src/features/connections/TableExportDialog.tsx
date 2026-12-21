import { BulkDialog } from "@/features/jobs/BulkDialog";
import { JobActivity } from "@/features/jobs/Activity";
import { newJobId, trackJob, reportExport } from "@/stores/jobs";
import { useEffect, useMemo, useRef, useState } from "react";
import { FileDown, LoaderCircle, ShieldCheck } from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Modal } from "@/components/ui/Modal";
import { SegmentedControl, type SegmentedOption } from "@/components/ui/SegmentedControl";
import { Input, Select } from "@/components/ui/controls";
import { Field } from "@/components/ui/form";
import { formatBytes } from "@/features/safety/labels";
import { errorMessage, toAppError } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { ExportFormat, ExportReport, TableStructure } from "@/lib/types";

const FORMATS: readonly SegmentedOption<ExportFormat>[] = [
  { value: "csv", label: "CSV" },
  { value: "json", label: "JSON" },
  { value: "ndjson", label: "NDJSON" },
  { value: "sql", label: "SQL" },
  { value: "xlsx", label: "XLSX" },
];

const DELIMITERS = [
  { value: ",", label: "逗号（,）" },
  { value: "\t", label: "制表符（Tab）" },
  { value: ";", label: "分号（;）" },
  { value: "|", label: "竖线（|）" },
] as const;

function defaultFileNameFor(tableName: string): string {
  const short = tableName.includes(".")
    ? tableName.slice(tableName.lastIndexOf(".") + 1)
    : tableName;
  const cleaned = short.replace(/[^\w.\-\u4e00-\u9fa5]/g, "_").slice(0, 64) || "export";
  const now = new Date();
  const two = (v: number) => String(v).padStart(2, "0");
  return `${cleaned}-${now.getFullYear()}${two(now.getMonth() + 1)}${two(now.getDate())}`;
}

function replaceKnownExtension(fileName: string, nextExt: string): string {
  const stripped = fileName.replace(/\.(csv|tsv|json|ndjson|sql|xlsx)$/i, "");
  return `${stripped || "export"}.${nextExt}`;
}

/**
 * 整表 / 视图流式导出向导（严格只读，不经过安全闸门，不修改数据库）。
 *
 * 支持 CSV（可选分隔符与表头）、JSON、NDJSON、SQL（INSERT 语句）与 XLSX（Excel 工作簿），
 * 支持按列勾选导出子集，由 Rust 后端通过一致性只读快照分批流式写盘。
 */
export function TableExportDialog({
  connectionId,
  tableName,
  structure,
  onClose,
}: {
  connectionId: string;
  tableName: string;
  structure: TableStructure;
  onClose: () => void;
}) {
  const allColumns = useMemo(() => structure.columns.map((c) => c.name), [structure.columns]);
  const [format, setFormat] = useState<ExportFormat>("xlsx");
  const [delimiter, setDelimiter] = useState<string>(",");
  const [includeHeader, setIncludeHeader] = useState(true);
  const [selectedCols, setSelectedCols] = useState<string[]>(allColumns);
  const [fileName, setFileName] = useState(() => defaultFileNameFor(tableName));
  const [bulk, setBulk] = useState(false);
  const [taskId, setTaskId] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [report, setReport] = useState<ExportReport | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const orderedSelected = useMemo(
    () => allColumns.filter((name) => selectedCols.includes(name)),
    [allColumns, selectedCols],
  );

  const toggleColumn = (name: string) => {
    setSelectedCols((prev) =>
      prev.includes(name) ? prev.filter((item) => item !== name) : [...prev, name],
    );
    setError(null);
  };

  const canExport = !busy && orderedSelected.length > 0;

  const run = async () => {
    if (!canExport) return;
    const base = fileName.trim() || defaultFileNameFor(tableName);
    const ext = format === "csv" && delimiter === "\t" ? "tsv" : format;
    const suggested = replaceKnownExtension(base, ext);

    setBusy(true);
    setError(null);
    setReport(null);
    try {
      const target = await ipc.pickExportFile(suggested, [ext]);
      if (!target || !mountedRef.current) {
        if (mountedRef.current) setBusy(false);
        return;
      }
      const id = newJobId();
      setTaskId(id);
      const res = await trackJob({ id, kind: "export", title: tableName }, () =>
        ipc.tableExport(
          {
            connectionId,
            table: tableName,
            path: target.path,
            format,
            columns: orderedSelected.length === allColumns.length ? [] : orderedSelected,
            includeHeader,
            delimiter: format === "csv" ? delimiter : null,
            overwrite: target.overwrite,
          },
          id,
        ),
      );
      if (mountedRef.current) setReport(res);
      reportExport(`已导出 ${res.rows} 行（${formatBytes(res.bytes)}）到 ${res.path}`, "success");
    } catch (err) {
      if (toAppError(err).code === "cancelled") reportExport("已取消导出", "info");
      else if (mountedRef.current) setError(errorMessage(err));
      else reportExport(errorMessage(err), "error");
    } finally {
      if (mountedRef.current) {
        setBusy(false);
        setTaskId(null);
      }
    }
  };

  if (bulk)
    return (
      <BulkDialog
        connectionId={connectionId}
        source={{ kind: "table", table: tableName, columns: orderedSelected }}
        fileName={replaceKnownExtension(fileName.trim() || defaultFileNameFor(tableName), "csv")}
        onClose={onClose}
      />
    );
  return (
    <Modal
      title={
        <span className="flex items-center gap-2">
          <FileDown className="h-4 w-4 text-brand dark:text-blue-400" aria-hidden />
          <span>导出{structure.kind === "view" ? "视图" : "整表"}</span>
          <span className="rounded bg-neutral-500/10 px-1.5 py-0.5 font-mono text-[11px] leading-4 font-normal text-neutral-700 dark:text-neutral-300">
            {tableName}
          </span>
        </span>
      }
      onClose={() => {
        if (!busy || taskId) onClose();
      }}
      width="max-w-xl"
      footer={
        <>
          <Button onClick={onClose} disabled={busy && !taskId}>
            {taskId ? "转到后台" : report ? "完成" : "取消"}
          </Button>
          <Button onClick={() => setBulk(true)} disabled={!canExport}>
            全量 CSV…
          </Button>
          <Button
            variant="primary"
            onClick={() => void run()}
            disabled={!canExport}
            data-table-export-run
          >
            {busy ? (
              <>
                <LoaderCircle className="h-3.5 w-3.5 animate-spin" aria-hidden />
                <span>导出中…</span>
              </>
            ) : (
              <span>选择位置并导出…</span>
            )}
          </Button>
        </>
      }
    >
      <div className="flex flex-col gap-4">
        <div className="flex items-start gap-2 rounded-lg border border-emerald-500/20 bg-emerald-500/5 px-3 py-2 text-xs text-emerald-900 dark:text-emerald-200">
          <ShieldCheck className="mt-0.5 h-4 w-4 shrink-0 text-emerald-600 dark:text-emerald-400" />
          <p>普通导出上限 100 万行或 1 GiB。更大的表请选择「全量 CSV」，支持按所选列分卷导出。</p>
        </div>

        <div>
          <span className="mb-1.5 block text-xs font-medium">导出格式</span>
          <SegmentedControl
            ariaLabel="整表导出格式"
            value={format}
            options={FORMATS}
            disabled={busy}
            onChange={(next) => {
              if (busy) return;
              setFormat(next);
              setError(null);
              setReport(null);
            }}
          />
          <p className="mt-1.5 text-[11px] text-neutral-500 dark:text-neutral-400">
            {format === "csv" && 'RFC 4180：NULL 写成空格子，空字符串写成 ""，可自定义分隔符。'}
            {format === "json" && "标准 JSON 对象数组，数值保持数据库原始十进制精度。"}
            {format === "ndjson" && "每行一个 JSON 对象（换行分隔），适合大表流式处理与二次导入。"}
            {format === "sql" && "按当前连接方言生成 INSERT 语句，可直接导回同类型数据库。"}
            {format === "xlsx" &&
              "标准 Excel 工作簿（冻结表头行）；超过 15 位有效数字的整数 / 小数自动按文本保存，避免 Excel 抹尾。"}
          </p>
        </div>

        {(format === "csv" || format === "xlsx") && (
          <div className="flex flex-wrap items-center gap-4 rounded-lg border border-neutral-200 px-3 py-2 text-xs dark:border-neutral-800">
            <label className="flex items-center gap-1.5">
              <input
                type="checkbox"
                className="h-3.5 w-3.5 accent-brand"
                checked={includeHeader}
                onChange={(e) => setIncludeHeader(e.target.checked)}
                disabled={busy}
                data-table-export-header
              />
              <span>包含首行表头</span>
            </label>
            {format === "csv" && (
              <label className="flex items-center gap-2">
                <span className="text-neutral-500">分隔符：</span>
                <Select
                  value={delimiter}
                  onChange={(e) => setDelimiter(e.target.value)}
                  disabled={busy}
                  data-table-export-delimiter
                >
                  {DELIMITERS.map((d) => (
                    <option key={d.value} value={d.value}>
                      {d.label}
                    </option>
                  ))}
                </Select>
              </label>
            )}
          </div>
        )}

        {/* 列选择 */}
        <div className="rounded-lg border border-neutral-200 p-3 dark:border-neutral-800">
          <div className="mb-2 flex items-center justify-between text-xs">
            <span className="font-medium">
              导出列（已选 {orderedSelected.length} / {allColumns.length} 列）
            </span>
            <div className="flex items-center gap-2">
              <button
                type="button"
                className="text-[11px] text-brand hover:underline disabled:opacity-40 dark:text-blue-400"
                onClick={() => setSelectedCols(allColumns)}
                disabled={busy || orderedSelected.length === allColumns.length}
                data-table-export-select-all
              >
                全选
              </button>
              <button
                type="button"
                className="text-[11px] text-neutral-500 hover:underline disabled:opacity-40"
                onClick={() => setSelectedCols([])}
                disabled={busy || orderedSelected.length === 0}
                data-table-export-clear-all
              >
                清空
              </button>
            </div>
          </div>
          <div className="grid max-h-36 grid-cols-2 gap-1.5 overflow-y-auto sm:grid-cols-3">
            {structure.columns.map((col) => (
              <label key={col.name} className="flex items-center gap-1.5 truncate text-xs">
                <input
                  type="checkbox"
                  className="h-3.5 w-3.5 shrink-0 accent-brand"
                  checked={selectedCols.includes(col.name)}
                  onChange={() => toggleColumn(col.name)}
                  disabled={busy}
                  data-table-export-col={col.name}
                />
                <span className="truncate font-mono" title={`${col.name} (${col.declaredType})`}>
                  {col.name}
                </span>
              </label>
            ))}
          </div>
          {orderedSelected.length === 0 && (
            <p
              className="mt-2 text-[11px] text-amber-700 dark:text-amber-300"
              data-table-export-col-hint
            >
              请至少勾选一列再导出
            </p>
          )}
        </div>

        <Field label="建议文件名">
          <Input
            aria-label="整表导出的文件名"
            value={fileName}
            onChange={(e) => setFileName(e.target.value)}
            disabled={busy}
            className="h-8 text-[13px]"
            spellCheck={false}
            data-table-export-filename
          />
        </Field>

        {taskId && <JobActivity id={taskId} />}
        {error && <Alert tone="error">{error}</Alert>}

        {report && (
          <Alert tone="info">
            <div className="space-y-1 text-xs" data-table-export-report>
              <p className="font-medium">
                导出完成：{report.rows} 行 × {report.columns} 列（{formatBytes(report.bytes)}）
              </p>
              <p className="font-mono text-[11px] break-all">{report.path}</p>
              {report.warnings?.map((w) => (
                <p key={w} className="text-[11px] text-amber-700 dark:text-amber-300">
                  {w}
                </p>
              ))}
            </div>
          </Alert>
        )}
      </div>
    </Modal>
  );
}
