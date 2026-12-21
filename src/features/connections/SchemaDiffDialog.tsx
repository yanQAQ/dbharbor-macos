import { useEffect, useRef, useState } from "react";
import { ArrowRight, GitCompare, LoaderCircle } from "@/components/ui/icons";
import { Modal } from "@/components/ui/Modal";
import { Button } from "@/components/ui/Button";
import { Select } from "@/components/ui/controls";
import { Alert } from "@/components/ui/Alert";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import {
  isSqlKind,
  type DbObject,
  type DiffSide,
  type Proposal,
  type SchemaDiff,
} from "@/lib/types";
import { useConnectionsStore } from "@/stores/connections";
import { useWorkspaceStore } from "@/stores/workspace";
import { SchemaChangeList } from "./SchemaChangeList";

const DIALECT_LABEL: Readonly<Record<SchemaDiff["dialect"], string>> = {
  sqlite: "SQLite",
  mysql: "MySQL / MariaDB",
  postgres: "PostgreSQL",
  mssql: "SQL Server",
};

const short = (name: string): string => name.split(".").at(-1) ?? name;

/**
 * Schema 对比：选一张源表，看它和当前表差在哪里，再把"让当前表变得和源表一样"的语句交给安全闸门。
 *
 * 到这里为止只读了内省结果。当前表永远是会被修改的那一边（目标），源表只读——方向写在最上面一行，
 * 换源表、换源连接都只动左边。语句在确认卡片上逐句给人看过，由用户确认；执行只有卡片上那一个出口。
 */
export function SchemaDiffDialog({
  connectionId,
  tableName,
  readOnly,
  onClose,
  onProposal,
}: {
  connectionId: string;
  /** 当前表在对象树里的名字：它是目标，会被修改。 */
  tableName: string;
  readOnly: boolean;
  onClose: () => void;
  onProposal: (proposal: Proposal) => void;
}) {
  const connections = useConnectionsStore((state) => state.connections);
  const [sourceConnectionId, setSourceConnectionId] = useState(connectionId);
  const [sourceTable, setSourceTable] = useState("");
  const [tables, setTables] = useState<DbObject[]>([]);
  const [diff, setDiff] = useState<SchemaDiff | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  /** 这个对话框自己临时连上的连接：关掉时断开，不给用户留下没关的会话。 */
  const openedHere = useRef(new Set<string>());

  useEffect(() => {
    void useConnectionsStore.getState().load();
    const opened = openedHere.current;
    return () => {
      for (const id of opened) void ipc.disconnectDatabase(id).catch(() => {});
    };
  }, []);

  // 换了源连接：重新列出它的表，之前的对比结果作废（它说的是另一张源表）
  useEffect(() => {
    let cancelled = false;
    setTables([]);
    setDiff(null);
    setError(null);
    if (!sourceConnectionId) return;
    void (async () => {
      setBusy(true);
      try {
        // 没打开的连接由这里临时连上
        const open = useWorkspaceStore
          .getState()
          .tabs.some((tab) => tab.connectionId === sourceConnectionId);
        if (!open) await ipc.connectDatabase(sourceConnectionId);
        // 连上了就记下来，关掉时断开：中途卸载了也算，不然会给用户留下一个没关的会话
        if (!open) openedHere.current.add(sourceConnectionId);
        const objects = await ipc.listObjects(sourceConnectionId);
        if (cancelled) return;
        const found = objects.filter((object) => object.kind === "table");
        setTables(found);
        // 默认选同名的那张表：最常见的是同一个库的两个环境
        setSourceTable((current) =>
          found.some((object) => object.name === current)
            ? current
            : (found.find((object) => short(object.name) === short(tableName))?.name ??
              found[0]?.name ??
              ""),
        );
      } catch (err) {
        if (!cancelled) setError(errorMessage(err));
      } finally {
        if (!cancelled) setBusy(false);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [sourceConnectionId, tableName]);

  const source: DiffSide = { connectionId: sourceConnectionId, table: sourceTable };
  const target: DiffSide = { connectionId, table: tableName };
  const nameOf = (id: string): string =>
    connections.find((connection) => connection.id === id)?.name ?? id;
  const unsupported = diff?.changes.filter((change) => !change.statement).length ?? 0;

  const compare = async () => {
    setBusy(true);
    setError(null);
    setDiff(null);
    try {
      setDiff(await ipc.schemaDiff(source, target));
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const propose = async () => {
    if (!diff || diff.script.length === 0) return;
    setBusy(true);
    setError(null);
    try {
      // 交给闸门评估，出来的提议由确认卡片展示：执行的只有卡片上那一个出口。
      // MySQL / MariaDB 上每条结构变更自己提交，闸门一次只收一条：先给第一条，其余的对比一次执行一条
      const batch = diff.dialect === "mysql" ? diff.script.slice(0, 1) : diff.script;
      onProposal(await ipc.safetyProposeSchema(connectionId, batch));
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const footer = (
    <>
      <Button onClick={onClose} disabled={busy}>
        取消
      </Button>
      <Button
        variant="primary"
        disabled={busy || !diff || diff.script.length === 0 || readOnly}
        onClick={() => void propose()}
        data-schema-propose
      >
        {busy && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
        {diff && diff.dialect === "mysql" && diff.script.length > 1
          ? `在确认卡片上查看第 1 条（共 ${diff.script.length} 条）`
          : diff
            ? `在确认卡片上查看这 ${diff.script.length} 条语句`
            : "在确认卡片上查看"}
      </Button>
    </>
  );

  return (
    <Modal
      title={
        <span className="flex items-center gap-2">
          <GitCompare className="h-4 w-4 text-neutral-500 dark:text-neutral-400" aria-hidden />
          <span>对比「{short(tableName)}」的结构</span>
        </span>
      }
      onClose={onClose}
      width="max-w-4xl"
      footer={footer}
    >
      <div className="flex flex-col gap-4">
        {/* 方向：左边只读，右边会被改 */}
        <section
          className="grid grid-cols-[1fr_auto_1fr] items-center gap-3 rounded-lg border border-neutral-200 p-4 dark:border-neutral-800"
          data-schema-direction="source-to-target"
        >
          <div className="flex min-w-0 flex-col gap-2">
            <div className="text-xs font-medium text-neutral-500 dark:text-neutral-400">
              源表（只读，要照着它的样子改）
            </div>
            <label className="flex flex-col gap-1 text-xs text-neutral-600 dark:text-neutral-400">
              连接
              <Select
                aria-label="源表所在的连接"
                className="h-7 text-xs"
                value={sourceConnectionId}
                disabled={busy}
                onChange={(event) => setSourceConnectionId(event.target.value)}
                data-schema-source-connection
              >
                {connections
                  .filter((connection) => isSqlKind(connection.kind))
                  .map((connection) => (
                    <option key={connection.id} value={connection.id}>
                      {connection.name}
                    </option>
                  ))}
              </Select>
            </label>
            <label className="flex flex-col gap-1 text-xs text-neutral-600 dark:text-neutral-400">
              表
              <Select
                aria-label="源表"
                className="h-7 font-mono text-xs"
                value={sourceTable}
                disabled={busy || tables.length === 0}
                onChange={(event) => {
                  // 上一次的对比说的是另一张源表：结果作废，免得把旧的脚本当成现在的交上去
                  setSourceTable(event.target.value);
                  setDiff(null);
                  setError(null);
                }}
                data-schema-source-table
              >
                {tables.length === 0 && <option value="">（没有表）</option>}
                {tables.map((table) => (
                  <option key={table.name} value={table.name}>
                    {table.name}
                  </option>
                ))}
              </Select>
            </label>
          </div>
          <ArrowRight
            className="h-5 w-5 text-neutral-400 dark:text-neutral-500"
            aria-label="把源表的结构带到目标表"
          />
          <div className="flex min-w-0 flex-col gap-2">
            <div className="text-xs font-medium text-amber-700 dark:text-amber-300">
              目标表（会被修改）
            </div>
            <div className="text-xs text-neutral-600 dark:text-neutral-400">
              连接：
              <span className="text-neutral-900 dark:text-neutral-100">{nameOf(connectionId)}</span>
            </div>
            <div className="truncate font-mono text-xs" title={tableName}>
              {tableName}
            </div>
            {readOnly && (
              <div className="text-xs text-amber-700 dark:text-amber-300">
                这是只读连接：可以对比，但不能修改
              </div>
            )}
          </div>
        </section>

        <div className="flex items-center gap-3">
          <Button
            variant="primary"
            disabled={busy || !sourceTable || sourceConnectionId === ""}
            onClick={() => void compare()}
            data-schema-compare
          >
            {busy && !diff && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
            对比
          </Button>
          {diff && (
            <span className="text-xs text-neutral-500 dark:text-neutral-400">
              {diff.changes.length === 0
                ? "两张表的结构一样"
                : `${diff.changes.length} 处不同：${diff.script.length} 条语句可以执行` +
                  (unsupported > 0 ? `，${unsupported} 处拼不出语句` : "")}
            </span>
          )}
        </div>

        {error && (
          <Alert>
            <p>{error}</p>
          </Alert>
        )}

        {diff && diff.note && (
          <Alert tone="info">
            <p>{diff.note}</p>
          </Alert>
        )}

        {diff && diff.changes.length > 0 && (
          <section className="flex flex-col gap-3 rounded-lg border border-neutral-200 p-4 dark:border-neutral-800">
            <h3 className="text-[13px] font-semibold">
              差异（语句按 {DIALECT_LABEL[diff.dialect]} 的写法生成）
            </h3>
            <SchemaChangeList changes={diff.changes} />
          </section>
        )}

        {diff && diff.script.length > 0 && (
          <section className="flex flex-col gap-2 rounded-lg border border-neutral-200 p-4 dark:border-neutral-800">
            <h3 className="text-[13px] font-semibold">
              将要评估的脚本（{diff.script.length} 条
              {diff.dialect === "mysql" && diff.script.length > 1
                ? "，这一次先执行第 1 条"
                : "，一个事务，任何一句出错全部回滚"}
              ）
            </h3>
            <pre
              className="max-h-56 overflow-auto whitespace-pre-wrap rounded bg-neutral-100 p-3 font-mono text-xs leading-5 dark:bg-neutral-800/60"
              data-schema-script
            >
              {diff.script.join(";\n")};
            </pre>
            <p className="text-xs text-neutral-500 dark:text-neutral-400">
              点右下角的按钮之后才会交给安全闸门；在那之前数据库没有被碰。目标表里已有的数据挡不挡路（比如加一个
              NOT NULL 的列）由数据库说了算。
              {diff.dialect === "mysql" && diff.script.length > 1
                ? "MySQL / MariaDB 上每一条结构变更都会自己提交，几条放在一起出错时没法整体回滚，所以这里一次只执行一条：执行完重新对比，再执行下一条。"
                : "被拒绝的语句会让整批回滚。"}
            </p>
          </section>
        )}
      </div>
    </Modal>
  );
}
