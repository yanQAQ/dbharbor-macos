import { useState } from "react";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { MetadataUsage, SafetyThresholds, StorageUsage } from "@/lib/types";
import { useLoader } from "@/lib/useLoader";
import { formatBytes } from "@/features/safety/labels";
import { toast } from "@/stores/toast";

/**
 * 设置页的"本地存储"：审计库与快照占了多少空间、上限是多少，以及手动清理。
 * 审计库打不开时这里会把原因显示出来——那时所有写入都是暂停的。
 */
export function StorageSection() {
  const usage = useLoader<StorageUsage>(() => ipc.safetyUsage(), "storage-usage");
  const limits = useLoader<SafetyThresholds>(() => ipc.getSafetyThresholds(), "safety-thresholds");
  const [pruning, setPruning] = useState(false);
  const reload = () => {
    usage.reload();
    limits.reload();
  };

  const prune = async () => {
    setPruning(true);
    try {
      const report = await ipc.safetyPrune();
      toast(
        report.stillOverLimit
          ? `清理了 ${report.removedChanges} 条记录和 ${report.removedSnapshots} 份快照；保留期内的记录不能删，占用仍超过上限`
          : `清理了 ${report.removedChanges} 条记录和 ${report.removedSnapshots} 份快照`,
        report.stillOverLimit ? "info" : "success",
      );
      reload();
    } catch (err) {
      toast(errorMessage(err), "error");
    } finally {
      setPruning(false);
    }
  };

  const total = usage.data ? usage.data.auditBytes + usage.data.snapshotBytes : 0;
  const limitBytes = limits.data ? limits.data.storageLimitMb * 1024 * 1024 : null;
  const ratio = limitBytes && limitBytes > 0 ? Math.min(1, total / limitBytes) : 0;

  return (
    <section>
      <div className="mb-2 px-1">
        <h2 className="text-[13px] font-semibold text-neutral-500 dark:text-neutral-400">
          本地存储
        </h2>
        <p className="mt-0.5 text-xs leading-5 text-neutral-500 dark:text-neutral-400">
          变更历史（含撤销所需的留底）记在审计库 harbor.db 里，整表快照存在数据目录的 snapshots/
          下。超过保留期的会在启动时自动清理。
        </p>
      </div>
      {usage.error && (
        <Alert className="mb-2" tone="warning">
          审计库不可用，所有写入都已暂停：{usage.error.message}
        </Alert>
      )}
      {usage.data && (
        <div className="rounded-lg border border-neutral-200 bg-white dark:border-neutral-800 dark:bg-neutral-900">
          <Row
            label="审计库"
            value={`${formatBytes(usage.data.auditBytes)} · ${usage.data.changes} 条记录`}
          />
          <Row
            label="快照"
            value={`${formatBytes(usage.data.snapshotBytes)} · ${usage.data.snapshots} 份`}
          />
          <Row
            label="保留期与上限"
            value={
              limits.data
                ? `${limits.data.retentionDays} 天 · ${limits.data.storageLimitMb} MB`
                : "读取中…"
            }
          />
          {limitBytes !== null && limitBytes > 0 && (
            <div className="px-4 pb-3">
              <div
                role="progressbar"
                aria-label="本地存储占用"
                aria-valuenow={Math.round(ratio * 100)}
                aria-valuemin={0}
                aria-valuemax={100}
                className="h-1.5 overflow-hidden rounded-full bg-neutral-200 dark:bg-neutral-800"
              >
                <div
                  className={
                    ratio > 0.9
                      ? "h-full bg-red-500 transition-all"
                      : ratio > 0.7
                        ? "h-full bg-amber-500 transition-all"
                        : "h-full bg-brand transition-all dark:bg-blue-500"
                  }
                  style={{ width: `${ratio * 100}%` }}
                />
              </div>
              <div className="mt-1 flex items-center justify-between gap-3 text-xs text-neutral-500 dark:text-neutral-400">
                <span className="tabular-nums">
                  {formatBytes(total)} / {formatBytes(limitBytes)}
                </span>
                <Button size="sm" disabled={pruning} onClick={() => void prune()}>
                  {pruning ? "正在清理…" : "按保留期清理"}
                </Button>
              </div>
            </div>
          )}
        </div>
      )}
      {!usage.data && !usage.error && (
        <p className="px-1 text-[13px] text-neutral-500">正在读取…</p>
      )}
      <MetadataCacheSettings />
    </section>
  );
}

function MetadataCacheSettings() {
  const usage = useLoader<MetadataUsage>(() => ipc.metadataCache("status"), "metadata-cache");
  const [busy, setBusy] = useState(false);
  const enabled = usage.data?.enabled;
  const apply = async (action: "enable" | "disable" | "clear") => {
    setBusy(true);
    try {
      await ipc.metadataCache(action);
      toast(
        action === "enable"
          ? "已开启结构缓存，下次读取时开始保存"
          : action === "clear"
            ? "已清空本机结构缓存"
            : "已关闭并清空本机结构缓存",
        "success",
      );
    } catch (err) {
      toast(errorMessage(err), "error");
    } finally {
      usage.reload();
      setBusy(false);
    }
  };
  return (
    <div className="mt-6" data-metadata-cache>
      <h3 className="mb-2 px-1 text-[13px] font-semibold">SQL 结构缓存</h3>
      <div className="rounded-lg border border-neutral-200 bg-white px-4 py-3 dark:border-neutral-800 dark:bg-neutral-900">
        {usage.error && (
          <Alert className="mb-2" tone="warning">
            {usage.error.message}
          </Alert>
        )}
        <label className="flex items-center gap-2 text-[13px] font-medium">
          <input
            type="checkbox"
            checked={!!enabled}
            disabled={busy || usage.loading || !!usage.error}
            onChange={(e) => void apply(e.target.checked ? "enable" : "disable")}
          />
          在本机保留对象清单和默认 ER 图
        </label>
        <p className="mt-1.5 text-xs leading-5 text-neutral-500 dark:text-neutral-400">
          重连成功后先显示预览，同时从数据库更新。表名、列名、类型和关系等结构信息会以明文保存在本机，最长复用
          24 小时，总量上限 32 MiB。不会保存表格数据、查询文本、DDL 或密码。
        </p>
        {(enabled || usage.error) && (
          <div className="mt-2 flex items-center justify-between gap-3 text-xs text-neutral-500">
            <span>
              {usage.data && `${usage.data.entries} 项 · ${formatBytes(usage.data.bytes)}`}
            </span>
            <Button
              size="sm"
              disabled={busy || usage.loading}
              onClick={() => void apply(usage.error ? "disable" : "clear")}
            >
              {usage.error ? "关闭并清空" : "清空本机结构缓存"}
            </Button>
          </div>
        )}
      </div>
    </div>
  );
}

function Row({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex items-baseline justify-between gap-6 px-4 py-3">
      <div className="text-[13px] font-medium">{label}</div>
      <div className="truncate text-[13px] text-neutral-500 tabular-nums dark:text-neutral-400">
        {value}
      </div>
    </div>
  );
}
