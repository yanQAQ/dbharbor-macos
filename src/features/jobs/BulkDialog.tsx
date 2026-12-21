import { useState } from "react";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Select } from "@/components/ui/controls";
import { Field } from "@/components/ui/form";
import { Modal } from "@/components/ui/Modal";
import { formatBytes } from "@/features/safety/labels";
import { errorMessage, toAppError } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { BulkSource } from "@/lib/types";
import { useConnectionsStore } from "@/stores/connections";
import { newJobId, trackJob, reportExport } from "@/stores/jobs";

export function BulkDialog({
  connectionId,
  source,
  fileName = "查询结果.csv",
  onBack,
  onClose,
}: {
  connectionId: string;
  source: BulkSource;
  fileName?: string;
  onBack?: () => void;
  onClose: () => void;
}) {
  const name = useConnectionsStore((s) => s.connections.find((c) => c.id === connectionId)?.name);
  const rightName = useConnectionsStore((s) =>
    source.kind === "join"
      ? s.connections.find((c) => c.id === source.plan.rightId)?.name
      : undefined,
  );
  const [partRows, setPartRows] = useState(0);
  const [gzip, setGzip] = useState(false);
  const [resume, setResume] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const split = partRows > 0;
  const start = async () => {
    setBusy(true);
    setError(null);
    try {
      const zip = !split && gzip;
      const target = await ipc.pickExportFile(zip ? fileName + ".gz" : fileName, [
        zip ? "gz" : "csv",
      ]);
      if (!target) return;
      if (zip !== /\.gz$/i.test(target.path)) {
        setError(zip ? "压缩文件名请使用 .gz 结尾。" : "普通 CSV 文件请勿使用 .gz 扩展名。");
        return;
      }
      if (split && (target.overwrite || /\.part-\d+\.csv$/i.test(target.path))) {
        setError("请选择一个尚不存在的基础文件名。续传时仍填写上次的基础文件名，例如 data.csv。");
        return;
      }
      const id = newJobId();
      const title = target.path.split(/[\\/]/).pop() || fileName;
      const task = trackJob({ id, kind: "export", title, compressed: zip }, () =>
        ipc.bulkExport(id, {
          connectionId,
          source,
          path: target.path,
          overwrite: target.overwrite,
          partRows,
          resume: split && resume,
        }),
      );
      onClose();
      try {
        const rep = await task;
        const parts = split
          ? `，共 ${rep.parts} 卷${rep.verified ? `（核对通过 ${rep.verified} 卷）` : ""}，首卷`
          : "，文件";
        reportExport(
          `已导出 ${rep.rows.toLocaleString()} 行（${formatBytes(rep.bytes)}）${parts}保存在 ${rep.path}`,
          "success",
        );
      } catch (err) {
        const cancelled = toAppError(err).code === "cancelled";
        reportExport(
          `${title} · ${errorMessage(err)}${split ? "。已完成的分卷会保留。" : ""}`,
          cancelled ? "info" : "error",
        );
      }
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };
  return (
    <Modal
      title="全量导出 CSV"
      width="max-w-lg"
      onClose={() => {
        if (!busy) (onBack ?? onClose)();
      }}
      footer={
        <>
          <Button onClick={onBack ?? onClose} disabled={busy}>
            {onBack ? "返回联合查询" : "取消"}
          </Button>
          <Button variant="primary" disabled={busy} onClick={() => void start()}>
            选择位置并后台导出…
          </Button>
        </>
      }
    >
      <div className="space-y-4 text-xs leading-5">
        <div className="rounded-lg bg-neutral-500/5 px-3 py-2">
          <div className="truncate font-medium">
            {name} ·{" "}
            {source.kind === "join"
              ? (rightName ?? "右侧连接") +
                " · " +
                (source.plan.kind === "left" ? "左连接" : "内连接")
              : source.kind === "query"
                ? "只读查询"
                : source.table + " · " + source.columns.length + " 列"}
          </div>
          {source.kind === "join" && (
            <p className="text-neutral-500">
              按 {source.plan.leftKeys.join("，")} 与 {source.plan.rightKeys.join("，")}{" "}
              关联。两侧独立读取，无法保证跨库同一时刻的快照。
            </p>
          )}
          {source.kind === "query" && (
            <pre className="mt-1 max-h-24 overflow-auto font-mono whitespace-pre-wrap break-all text-neutral-500">
              {source.sql}
            </pre>
          )}
        </div>
        <p>
          使用独立的只读连接重新读取数据。保留 SQL
          自带的行数限制，忽略预览上限。数据可能与预览时不同，无法使用当前会话的临时表。
        </p>
        <Field label="文件大小">
          <Select
            aria-label="每卷行数"
            value={partRows}
            onChange={(e) => {
              setPartRows(Number(e.target.value));
              setError(null);
            }}
            disabled={busy}
          >
            <option value={0}>单个文件</option>
            <option value={1000000}>每 100 万行一卷</option>
            <option value={5000000}>每 500 万行一卷</option>
            <option value={10000000}>每 1000 万行一卷</option>
          </Select>
        </Field>
        {!split && (
          <label className="flex items-center gap-2">
            <input
              type="checkbox"
              checked={gzip}
              disabled={busy}
              onChange={(e) => setGzip(e.target.checked)}
            />
            流式压缩为 .csv.gz（进度按压缩前字节数统计）
          </label>
        )}
        {split && (
          <div className="space-y-2">
            <p>
              选择 data.csv 会生成 data.part-000001.csv 等文件。每卷均带表头，已完成的卷不会被覆盖。
            </p>
            <label className="flex items-center gap-2">
              <input
                type="checkbox"
                checked={resume}
                onChange={(e) => setResume(e.target.checked)}
                disabled={busy}
              />
              核对已有分卷并续传
            </label>
            {resume && (
              <Alert tone="info">
                使用相同的基础文件名和每卷行数。会从头重读，逐字节核对已有分卷，内容不符即停止。建议在查询中按唯一键排序。
              </Alert>
            )}
          </div>
        )}
        <p className="text-neutral-500">
          UTF-8、逗号分隔、包含表头。请预留足够的磁盘空间。导出期间可以继续使用应用，在底部「后台任务」查看进度或取消。
        </p>
        {error && <Alert tone="error">{error}</Alert>}
      </div>
    </Modal>
  );
}
