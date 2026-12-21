import { useEffect, useRef, useState } from "react";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Modal } from "@/components/ui/Modal";
import { Input, Select, TextArea } from "@/components/ui/controls";
import { CONNECTION_KIND_LABEL } from "@/features/connections/colors";
import { ResultGrid } from "@/features/editor/ResultGrid";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import { isSqlKind, type JoinPlan, type RawRows } from "@/lib/types";
import { useConnectionsStore } from "@/stores/connections";
import { cancelJob, newJobId, trackJob } from "@/stores/jobs";
import { JobActivity } from "./Activity";
import { BulkDialog } from "./BulkDialog";

function keyNames(value: string) {
  return value.split(/[,，]/).map((s) => s.trim());
}

export function JoinDialog({
  connectionId,
  initialSql,
  onClose,
}: {
  connectionId: string;
  initialSql: string;
  onClose: () => void;
}) {
  const connections = useConnectionsStore((s) => s.connections).filter((c) => isSqlKind(c.kind));
  const [left, setLeft] = useState({ id: connectionId, sql: initialSql, keys: "id" });
  const [right, setRight] = useState({ id: "", sql: "", keys: "id" });
  const [kind, setKind] = useState<JoinPlan["kind"]>("inner");
  const [memoryMib, setMemory] = useState(128);
  const [result, setResult] = useState<RawRows | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [exporting, setExporting] = useState(false);
  const [jobId, setJobId] = useState<string | null>(null);
  const pending = useRef<string | null>(null);
  const feedback = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!exporting && (jobId || result || error)) {
      feedback.current?.scrollIntoView({ block: "nearest" });
    }
  }, [exporting, jobId, result, error]);
  useEffect(
    () => () => {
      if (pending.current) void cancelJob(pending.current);
    },
    [],
  );
  const plan: JoinPlan = {
    rightId: right.id,
    leftSql: left.sql,
    rightSql: right.sql,
    leftKeys: keyNames(left.keys),
    rightKeys: keyNames(right.keys),
    kind,
    memoryMib,
  };
  const validKeys =
    plan.leftKeys.length === plan.rightKeys.length &&
    plan.leftKeys.length <= 16 &&
    [...plan.leftKeys, ...plan.rightKeys].every(Boolean);
  const ready =
    !jobId &&
    validKeys &&
    [left, right].every((side) => side.sql.trim() && connections.some((c) => c.id === side.id));
  function reset() {
    setResult(null);
    setError(null);
  }
  async function preview() {
    if (!ready || pending.current) return;
    reset();
    const id = newJobId();
    pending.current = id;
    setJobId(id);
    try {
      setResult(
        await trackJob({ id, kind: "query", title: "联合查询预览" }, () =>
          ipc.joinPreview(id, left.id, plan),
        ),
      );
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      pending.current = null;
      setJobId(null);
    }
  }
  if (exporting)
    return (
      <BulkDialog
        connectionId={left.id}
        source={{ kind: "join", plan }}
        fileName="联合查询.csv"
        onBack={() => setExporting(false)}
        onClose={onClose}
      />
    );
  return (
    <Modal
      title="跨库联合查询"
      width="max-w-4xl"
      onClose={onClose}
      footer={
        <>
          <Button onClick={onClose}>{jobId ? "取消并关闭" : "关闭"}</Button>
          <Button data-join-preview disabled={!ready} onClick={() => void preview()}>
            预览前 100 行
          </Button>
          <Button
            data-join-export
            variant="primary"
            disabled={!ready}
            onClick={() => setExporting(true)}
          >
            全量导出 CSV…
          </Button>
        </>
      }
    >
      <div className="space-y-3 text-xs leading-5">
        {connections.length < 2 && <Alert tone="info">请先保存至少两个 SQL 连接。</Alert>}
        <p>
          两侧各写一条只读
          SELECT。先在源库筛选需要的行和列，把较小的结果集放在右侧。两侧独立读取，快照时间可能不同。
        </p>
        <fieldset disabled={!!jobId} onChange={reset} className="min-w-0 space-y-3">
          <div className="grid gap-4 sm:grid-cols-2">
            {(["left", "right"] as const).map((side) => {
              const isLeft = side === "left";
              const label = isLeft ? "左侧" : "右侧";
              const value = isLeft ? left : right;
              const update = isLeft ? setLeft : setRight;
              return (
                <div key={side} className="min-w-0 space-y-2">
                  <label className="block font-medium">
                    {label} · {isLeft ? "按批读取" : "先建立索引"}
                    <Select
                      data-join-source={side}
                      aria-label={label + "连接"}
                      className="w-full"
                      wrapperClassName="mt-1 w-full"
                      value={value.id}
                      onChange={(event) => update({ ...value, id: event.target.value })}
                    >
                      <option value="">选择连接…</option>
                      {connections
                        .filter((c) => c.id !== (isLeft ? right : left).id)
                        .map((c) => (
                          <option key={c.id} value={c.id}>
                            {c.name} · {CONNECTION_KIND_LABEL[c.kind]}
                          </option>
                        ))}
                    </Select>
                  </label>
                  <TextArea
                    rows={4}
                    data-join-sql={side}
                    aria-label={label + " SQL"}
                    className="w-full font-mono"
                    spellCheck={false}
                    placeholder={
                      isLeft
                        ? "SELECT id, amount FROM orders"
                        : "SELECT order_id AS id, status FROM shipments"
                    }
                    value={value.sql}
                    onChange={(event) => update({ ...value, sql: event.target.value })}
                  />
                  <label className="flex items-center gap-2 whitespace-nowrap">
                    关联列
                    <Input
                      data-join-keys={side}
                      aria-label={label + "关联列"}
                      className="w-full font-mono"
                      value={value.keys}
                      onChange={(event) => update({ ...value, keys: event.target.value })}
                    />
                  </label>
                </div>
              );
            })}
          </div>
          <div className="flex flex-wrap items-center gap-3">
            <Select
              aria-label="连接方式"
              value={kind}
              onChange={(e) => setKind(e.target.value === "left" ? "left" : "inner")}
            >
              <option value="inner">内连接 · 只保留匹配行</option>
              <option value="left">左连接 · 保留全部左侧行</option>
            </Select>
            <label className="flex items-center gap-2">
              索引内存预算
              <Select value={memoryMib} onChange={(e) => setMemory(Number(e.target.value))}>
                {[32, 128, 256, 512].map((m) => (
                  <option key={m} value={m}>
                    {m} MiB
                  </option>
                ))}
              </Select>
            </label>
            <Button
              size="sm"
              disabled={!right.id}
              onClick={() => {
                setLeft(right);
                setRight(left);
                reset();
              }}
            >
              交换左右
            </Button>
          </div>
        </fieldset>
        <p className="text-neutral-500">
          按返回列名填写关联列，多列用逗号分隔。键值按文本精确匹配，NULL
          不匹配，重复键会展开。索引超过预算会使用本机临时磁盘。
        </p>
        {!validKeys && (
          <Alert tone="error">请填写 1 至 16 对非空关联列，左右数量和顺序要对应。</Alert>
        )}
        <div ref={feedback} className="space-y-2">
          {jobId && <JobActivity id={jobId} compact />}
          {error && <Alert tone="error">{error}</Alert>}
          {result && (
            <div data-join-result={result.rows.length}>
              <p className="mb-1">
                预览 {result.rows.length} 行
                {result.truncated ? " · 已达到 100 行或约 2 MiB 的预览上限" : ""}
              </p>
              <div className="h-48 overflow-hidden rounded-lg border border-neutral-200 dark:border-neutral-700">
                <ResultGrid rows={result} label="联合查询预览" />
              </div>
            </div>
          )}
        </div>
      </div>
    </Modal>
  );
}
