import { useEffect, useRef, useState } from "react";
import { Button } from "@/components/ui/Button";
import { Modal } from "@/components/ui/Modal";
import { SegmentedControl, type SegmentedOption } from "@/components/ui/SegmentedControl";
import { Input, Select } from "@/components/ui/controls";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { ExportFormat, RawRows } from "@/lib/types";
import { toast } from "@/stores/toast";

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

/** `查询结果-20261217-150401` 这样的默认文件名。 */
function defaultName(): string {
  const two = (value: number) => String(value).padStart(2, "0");
  const now = new Date();
  return `查询结果-${now.getFullYear()}${two(now.getMonth() + 1)}${two(now.getDate())}-${two(now.getHours())}${two(now.getMinutes())}${two(now.getSeconds())}`;
}

function replaceKnownExtension(fileName: string, nextExt: string): string {
  const stripped = fileName.replace(/\.(csv|tsv|json|ndjson|sql|xlsx)$/i, "");
  return `${stripped || "查询结果"}.${nextExt}`;
}

/**
 * 把一份已经取回的结果导出成 CSV / JSON / NDJSON / SQL / XLSX 文件。
 * 导出的只是内存里的这份结果：不执行任何语句，所以不经过闸门，也不会多取一行。
 */
export function ExportDialog({
  rows,
  connectionId,
  onClose,
}: {
  rows: RawRows;
  connectionId: string | null;
  onClose: () => void;
}) {
  const [format, setFormat] = useState<ExportFormat>("csv");
  const [name, setName] = useState(defaultName);
  const [table, setTable] = useState("");
  const [includeHeader, setIncludeHeader] = useState(true);
  const [delimiter, setDelimiter] = useState(",");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const run = async () => {
    if (busy) return;
    const base = name.trim() === "" ? "查询结果" : name.trim();
    const ext = format === "csv" && delimiter === "\t" ? "tsv" : format;
    const fileName = replaceKnownExtension(base, ext);
    const stem = base.replace(/\.(csv|tsv|json|ndjson|sql|xlsx)$/i, "") || "查询结果";
    if (format === "sql" && table.trim() === "") {
      setError("导出成 SQL 要写明表名：文件里是一条条 INSERT 语句");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      // 选位置：系统的保存对话框。选中已有的文件时对话框自己会问要不要替换
      const target = await ipc.pickExportFile(fileName, [ext]);
      if (!target || !mountedRef.current) {
        if (mountedRef.current) setBusy(false);
        return;
      }
      const report = await ipc.editorExport(
        {
          path: target.path,
          format,
          table: format === "sql" ? table.trim() : null,
          connectionId,
          overwrite: target.overwrite,
          truncated: rows.truncated,
          includeHeader,
          delimiter: format === "csv" ? delimiter : null,
          sheetName: format === "xlsx" ? stem : null,
        },
        rows,
      );
      if (!mountedRef.current) return;
      const warnSuffix =
        report.warnings && report.warnings.length > 0 ? `（${report.warnings[0]}）` : "";
      toast(`已导出 ${report.rows} 行到 ${report.path}${warnSuffix}`, "success");
      onClose();
    } catch (err) {
      if (mountedRef.current) {
        setError(errorMessage(err));
        setBusy(false);
      }
    }
  };

  return (
    <Modal
      title="导出结果"
      onClose={() => {
        if (!busy) onClose();
      }}
      footer={
        <>
          <Button onClick={onClose} disabled={busy}>
            取消
          </Button>
          <Button variant="primary" onClick={() => void run()} disabled={busy}>
            选择位置并导出…
          </Button>
        </>
      }
    >
      <div className="flex flex-col gap-4">
        <div>
          <span className="mb-1.5 block text-xs font-medium">格式</span>
          <SegmentedControl
            ariaLabel="导出格式"
            value={format}
            options={FORMATS}
            disabled={busy}
            onChange={(next) => {
              if (busy) return;
              setFormat(next);
              setError(null);
            }}
          />
        </div>
        <p className="text-xs text-neutral-500 dark:text-neutral-400">
          {rows.rows.length} 行 × {rows.columns.length} 列
          {rows.truncated && "（结果被行数上限截断过，只有这些）"}
          {format === "csv" && '。NULL 是空格子，空字符串写成 ""。'}
          {format === "json" && "。对象数组；数值保持数据库给的精度。"}
          {format === "ndjson" && "。每行一个 JSON 对象，适合流式处理或二次导入。"}
          {format === "sql" && "。每行一条 INSERT，可以导回同一种数据库。"}
          {format === "xlsx" &&
            "。标准 Excel 工作簿（冻结表头行）；超 15 位有效数字自动按文本保存防抹尾。"}
        </p>
        {(format === "csv" || format === "xlsx") && (
          <div className="flex flex-wrap items-center gap-4 text-xs">
            <label className="flex items-center gap-1.5">
              <input
                type="checkbox"
                className="h-3.5 w-3.5 accent-brand"
                checked={includeHeader}
                onChange={(e) => setIncludeHeader(e.target.checked)}
                disabled={busy}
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
        {format === "sql" && (
          <label className="block">
            <span className="mb-1 block text-xs font-medium">写进哪张表</span>
            <Input
              aria-label="导出成 SQL 时的表名"
              className="h-8 font-mono text-[13px]"
              value={table}
              placeholder="例如 shop.orders"
              onChange={(event) => setTable(event.target.value)}
              disabled={busy}
              spellCheck={false}
            />
          </label>
        )}
        <label className="block">
          <span className="mb-1 block text-xs font-medium">文件名</span>
          <Input
            aria-label="导出的文件名"
            className="h-8 text-[13px]"
            value={name}
            onChange={(event) => setName(event.target.value)}
            disabled={busy}
            spellCheck={false}
          />
        </label>
        {error && <p className="text-xs text-red-600 dark:text-red-400">{error}</p>}
      </div>
    </Modal>
  );
}
