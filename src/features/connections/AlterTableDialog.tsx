import { useEffect, useMemo, useRef, useState } from "react";
import { Columns3Cog, LoaderCircle, Plus, Trash2 } from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Input, Select } from "@/components/ui/controls";
import { Modal } from "@/components/ui/Modal";
import { cn } from "@/lib/cn";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { AlterOp, AlterPlan, Proposal, SchemaDialect, TableStructure } from "@/lib/types";
import { SchemaChangeList } from "./SchemaChangeList";
import {
  blankColumn,
  blankIndex,
  blankKey,
  columnRows,
  finalColumns,
  incomplete,
  indexRows,
  toOps,
  withoutColumn,
  type ColumnRow,
  type IndexRow,
  type KeyRow,
} from "./alterMapping";

/** 停下手再拼语句：预览要读一次内省（外键、索引的改动还要读对象树），每敲一个字都去读一遍没有必要。 */
const PREVIEW_DELAY = 300;

const FIELD = "h-7 text-xs";
const CHECK = "h-3.5 w-3.5 accent-brand disabled:opacity-40";
const HINT = "text-xs text-neutral-500 dark:text-neutral-400";
const GRID =
  "grid grid-cols-[minmax(9rem,1.1fr)_minmax(8rem,1fr)_4.5rem_minmax(7rem,1fr)_5rem] items-center gap-2";
const HEADER = `${GRID} text-xs font-medium text-neutral-500 dark:text-neutral-400`;

const DIALECT_LABEL: Readonly<Record<SchemaDialect, string>> = {
  sqlite: "SQLite",
  mysql: "MySQL / MariaDB",
  postgres: "PostgreSQL",
  mssql: "SQL Server",
};
const ORIGIN_LABEL: Readonly<Record<string, string>> = {
  pk: "主键",
  u: "UNIQUE 约束",
};

const short = (name: string): string => name.split(".").at(-1) ?? name;

function Tag({ children }: { children: string }) {
  return (
    <span className="shrink-0 rounded border border-neutral-200 px-1 text-[10px] leading-4 text-neutral-500 dark:border-neutral-700 dark:text-neutral-400">
      {children}
    </span>
  );
}

/**
 * 修改表的结构：在这里改的是"想要的结构"，不是 SQL。每停下手，后端按这张表**当下内省到的样子**把改动拼成语句，
 * 回到这里给人逐句看；做不了的改动原样列出来、写明原因。点右下角的按钮才交给安全闸门，执行只有确认卡片那一个出口。
 *
 * 初始的样子取自 `structure`：调用方保证它是这一张表新读回来的（`useLoader` 的 `fresh`）。
 */
export function AlterTableDialog({
  connectionId,
  tableName,
  structure,
  readOnly,
  onClose,
  onProposal,
}: {
  connectionId: string;
  /** 目标表在对象树里的名字：会被修改的就是它。 */
  tableName: string;
  structure: TableStructure;
  readOnly: boolean;
  onClose: () => void;
  /** 评估出了提议：交给确认卡片。连同这次的改动一起，提议过期时按它重新评估。 */
  onProposal: (proposal: Proposal, ops: AlterOp[]) => void;
}) {
  const [rows, setRows] = useState<ColumnRow[]>(() => columnRows(structure));
  const [indexes, setIndexes] = useState<IndexRow[]>(() => indexRows(structure));
  const [keys, setKeys] = useState<KeyRow[]>([]);
  // 外键只能引用这条连接上确实存在的表；选了表才去读它的列
  const [tables, setTables] = useState<string[]>([]);
  const [referenced, setReferenced] = useState<Record<string, string[]>>({});
  const [plan, setPlan] = useState<AlterPlan | null>(null);
  const [planError, setPlanError] = useState<string | null>(null);
  const [looking, setLooking] = useState(false);
  const [proposing, setProposing] = useState(false);
  const [proposeError, setProposeError] = useState<string | null>(null);
  // 预览、评估出错的提示在内容区最底下：出来时滚到它，免得按钮停了却没看见原因
  const errorRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (planError || proposeError)
      errorRef.current?.scrollIntoView({ block: "nearest", behavior: "smooth" });
  }, [planError, proposeError]);

  useEffect(() => {
    let cancelled = false;
    void ipc
      .listObjects(connectionId)
      .then((objects) => {
        if (!cancelled)
          setTables(
            objects.filter((object) => object.kind === "table").map((object) => object.name),
          );
      })
      .catch(() => {
        // 读不到对象树：外键那一栏选不了表，其余的改动照常
      });
    return () => {
      cancelled = true;
    };
  }, [connectionId]);

  // 交给后端的改动：行是状态，输入变了它才是新的
  const ops = useMemo(() => toOps(rows, indexes, keys), [rows, indexes, keys]);
  const problems = useMemo(() => incomplete(rows, indexes, keys), [rows, indexes, keys]);
  const columns = useMemo(() => finalColumns(rows), [rows]);
  const missingTables = keys.some(
    (key) => key.referencesTable !== "" && referenced[key.referencesTable] === undefined,
  );

  // 选了要引用的表才去读它的列
  useEffect(() => {
    let cancelled = false;
    for (const name of keys.flatMap((key) =>
      key.referencesTable === "" ? [] : [key.referencesTable],
    )) {
      if (referenced[name] !== undefined) continue;
      void ipc
        .tableStructure(connectionId, name)
        .then((found) => {
          if (!cancelled) {
            setReferenced((current) => ({
              ...current,
              [name]: found.kind === "table" ? found.columns.map((column) => column.name) : [],
            }));
          }
        })
        .catch(() => {
          if (!cancelled) setReferenced((current) => ({ ...current, [name]: [] }));
        });
    }
    return () => {
      cancelled = true;
    };
  }, [connectionId, keys, referenced]);

  // 改动变了就重新拼一遍。只是算一遍，不碰目标表
  useEffect(() => {
    if (ops.length === 0) {
      setPlan(null);
      setPlanError(null);
      setLooking(false);
      return;
    }
    // 没填完的不交上去：后端会拒绝，原因已经写在上面了
    if (problems.length > 0 || missingTables) {
      setPlan(null);
      setPlanError(null);
      setLooking(false);
      return;
    }
    setLooking(true);
    // 上一次的计划不留在屏幕上：改动变了，它说的已经不是这一份改动
    setPlan(null);
    setPlanError(null);
    // 改动又变了、或者对话框关了，已经在路上的那一次回来也不能往屏幕上写
    let running = true;
    const timer = window.setTimeout(() => {
      ipc
        .alterPreview(connectionId, tableName, ops)
        .then(
          (shown) => {
            if (!running) return;
            setPlan(shown);
          },
          (err: unknown) => {
            if (!running) return;
            setPlanError(errorMessage(err));
          },
        )
        .finally(() => {
          if (running) setLooking(false);
        });
    }, PREVIEW_DELAY);
    return () => {
      running = false;
      window.clearTimeout(timer);
      setLooking(false);
    };
  }, [ops, problems, missingTables, connectionId, tableName]);

  const propose = async () => {
    if (!plan || plan.batch.length === 0) return;
    setProposing(true);
    setProposeError(null);
    try {
      // 交给闸门评估，出来的提议由确认卡片展示：执行的只有卡片上那一个出口
      onProposal(await ipc.alterPropose(connectionId, tableName, ops), ops);
    } catch (err) {
      setProposeError(errorMessage(err));
    } finally {
      setProposing(false);
    }
  };

  const updateRow = (at: number, next: Partial<ColumnRow>) =>
    setRows((current) => current.map((row, index) => (index === at ? { ...row, ...next } : row)));
  const updateIndex = (at: number, next: Partial<IndexRow>) =>
    setIndexes((current) =>
      current.map((index, indexAt) => (indexAt === at ? { ...index, ...next } : index)),
    );
  const updateKey = (at: number, next: Partial<KeyRow>) =>
    setKeys((current) => current.map((key, index) => (index === at ? { ...key, ...next } : key)));
  const toggleIndexColumn = (at: number, column: string) =>
    setIndexes((current) =>
      current.map((index, indexAt) =>
        indexAt === at
          ? {
              ...index,
              columns: index.columns.includes(column)
                ? index.columns.filter((one) => one !== column)
                : [...index.columns, column],
            }
          : index,
      ),
    );

  const canPropose = plan !== null && plan.batch.length > 0 && !looking && !proposing && !readOnly;

  const footer = (
    <>
      <Button onClick={onClose} disabled={proposing}>
        取消
      </Button>
      <Button
        variant="primary"
        disabled={!canPropose}
        onClick={() => void propose()}
        data-alter-propose
        title={
          readOnly
            ? "这是只读连接：可以看将要执行的语句，但不能修改"
            : plan && plan.batch.length === 0
              ? "这些改动在这种数据库上做不了（原因见各处）"
              : undefined
        }
      >
        {proposing && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
        {plan && plan.dialect === "mysql" && plan.script.length > 1
          ? `在确认卡片上查看第 1 条（共 ${plan.script.length} 条）`
          : plan && plan.batch.length > 0
            ? `在确认卡片上查看这 ${plan.batch.length} 条语句`
            : "在确认卡片上查看"}
      </Button>
    </>
  );

  return (
    <Modal
      title={
        <span className="flex items-center gap-2">
          <Columns3Cog className="h-4 w-4 text-neutral-500 dark:text-neutral-400" aria-hidden />
          <span>修改「{short(tableName)}」的结构</span>
        </span>
      }
      onClose={onClose}
      width="max-w-5xl"
      footer={footer}
    >
      <div className="flex flex-col gap-4">
        {/* 会被修改的就是这一张表 */}
        <section
          className="flex flex-wrap items-center gap-x-4 gap-y-1 rounded-lg border border-neutral-200 p-4 dark:border-neutral-800"
          data-alter-target={tableName}
        >
          <div className="text-xs font-medium text-amber-700 dark:text-amber-300">会被修改的表</div>
          <div className="truncate font-mono text-xs" title={tableName}>
            {tableName}
          </div>
          {readOnly && (
            <div className="text-xs text-amber-700 dark:text-amber-300">
              这是只读连接：可以看将要执行的语句，但不能修改
            </div>
          )}
        </section>

        {/* 列 */}
        <section className="flex flex-col gap-2" data-alter-columns>
          <h3 className="text-[13px] font-semibold">列</h3>
          <div className={HEADER}>
            <span>列名</span>
            <span>类型</span>
            <span>允许为空</span>
            <span>默认值</span>
            <span />
          </div>
          {rows.map((row, at) => {
            const existing = row.original;
            const locked = row.removed || existing?.generated === true;
            // 带外键的列删不了（后端也会拒绝）：表上已有的外键，或者这一批里刚加的
            const keyedNow = existing !== null && keys.some((key) => key.column === existing.name);
            const keyed =
              keyedNow ||
              (existing !== null &&
                structure.foreignKeys.some((key) => key.column === existing.name));
            const neverNullable =
              existing?.extras?.autoIncrement === true || existing?.primaryKey === true;
            return (
              <div
                // 现有的列按名字认，新加的按它在这一批里的位置认
                key={existing?.name ?? `new-${at}`}
                className={cn(GRID, row.removed && "opacity-60")}
                data-alter-column={existing === null ? "new" : "existing"}
                data-alter-name={existing?.name ?? ""}
              >
                {existing === null ? (
                  <Input
                    aria-label="新列的名字"
                    className={`${FIELD} font-mono`}
                    value={row.name}
                    placeholder="列名"
                    onChange={(event) => updateRow(at, { name: event.target.value })}
                    data-alter-name-input
                  />
                ) : (
                  <div className="flex min-w-0 flex-wrap items-center gap-1">
                    <span className="truncate font-mono text-[13px]" title={existing.name}>
                      {existing.name}
                    </span>
                    {existing.primaryKey && <Tag>主键</Tag>}
                    {existing.extras?.autoIncrement && <Tag>自增</Tag>}
                    {existing.generated && <Tag>生成列</Tag>}
                  </div>
                )}
                <Input
                  aria-label={`「${row.name || "新列"}」的类型`}
                  className={`${FIELD} font-mono`}
                  value={row.declaredType}
                  placeholder="类型"
                  disabled={locked}
                  title={
                    existing?.generated
                      ? "生成列的定义这里改不了；要改请在 SQL 编辑器里自己写"
                      : undefined
                  }
                  onChange={(event) => updateRow(at, { declaredType: event.target.value })}
                  data-alter-type
                />
                <input
                  type="checkbox"
                  className={CHECK}
                  aria-label={`「${row.name || "新列"}」允许为空`}
                  checked={row.nullable}
                  disabled={locked || neverNullable}
                  title={
                    existing?.primaryKey
                      ? "主键里的列只能 NOT NULL，这一处不改"
                      : existing?.extras?.autoIncrement
                        ? "自增列只能 NOT NULL，这一处不改"
                        : undefined
                  }
                  onChange={(event) => updateRow(at, { nullable: event.target.checked })}
                  data-alter-nullable
                />
                <Input
                  aria-label={`「${row.name || "新列"}」的默认值`}
                  className={FIELD}
                  value={row.defaultValue}
                  placeholder="没有默认值"
                  disabled={locked}
                  spellCheck={false}
                  onChange={(event) => updateRow(at, { defaultValue: event.target.value })}
                  data-alter-default
                />
                {existing === null ? (
                  <Button
                    size="sm"
                    aria-label="去掉这一列"
                    onClick={() => setRows((current) => current.filter((_, index) => index !== at))}
                  >
                    <Trash2 className="h-3.5 w-3.5" aria-hidden />
                  </Button>
                ) : (
                  <Button
                    size="sm"
                    aria-label={
                      row.removed ? `不删「${existing.name}」了` : `删掉列「${existing.name}」`
                    }
                    disabled={existing.primaryKey || keyed}
                    title={
                      existing.primaryKey
                        ? "主键里的列这里删不了：主键的增删这里不做，请在 SQL 编辑器里自己写"
                        : keyedNow
                          ? "这一列上刚加了外键：带外键的列删不了；要删这一列，先去掉那个外键"
                          : keyed
                            ? "这一列上有外键：这里删不了外键，也就删不了这一列；请在 SQL 编辑器里自己写"
                            : undefined
                    }
                    onClick={() => {
                      const next = withoutColumn(rows, indexes, existing.name, !row.removed);
                      setRows(next.rows);
                      setIndexes(next.indexes);
                    }}
                    data-alter-drop={row.removed ? "undo" : "drop"}
                  >
                    {row.removed ? "不删了" : <Trash2 className="h-3.5 w-3.5" aria-hidden />}
                  </Button>
                )}
              </div>
            );
          })}
          <div className="flex items-center gap-3">
            <Button
              size="sm"
              onClick={() => setRows((current) => [...current, blankColumn()])}
              data-alter-add-column
            >
              <Plus className="h-3.5 w-3.5" aria-hidden />
              加一列
            </Button>
            <span className={HINT}>
              类型名和默认值照 SQL 的写法填（<code>varchar(20)</code>、<code>0</code>、
              <code>'新'</code>、<code>now()</code>
              ）；默认值清空就是去掉默认值。做得了做不了由数据库说了算：做不了的会列在下面，不会执行。
            </span>
          </div>
        </section>

        {/* 索引 */}
        <section className="flex flex-col gap-2" data-alter-indexes>
          <h3 className="text-[13px] font-semibold">索引</h3>
          {indexes.map((index, at) => {
            const existing = index.original;
            const name = existing === null ? index.name : short(existing.name);
            const origin = existing === null ? undefined : ORIGIN_LABEL[existing.origin];
            return (
              <div
                key={existing?.name ?? `new-${at}`}
                className={cn(
                  "grid grid-cols-[minmax(9rem,1.1fr)_5rem_1fr_5rem] items-center gap-2",
                  index.removed && "opacity-60",
                )}
                data-alter-index={existing === null ? "new" : name}
                data-alter-index-origin={existing?.origin ?? "c"}
              >
                {existing === null ? (
                  <Input
                    aria-label="新索引的名字"
                    className={`${FIELD} font-mono`}
                    value={index.name}
                    placeholder="留空自动起名"
                    onChange={(event) => updateIndex(at, { name: event.target.value })}
                    data-alter-index-name
                  />
                ) : (
                  <div className="flex min-w-0 items-center gap-1">
                    <span className="truncate font-mono text-[13px]" title={existing.name}>
                      {name}
                    </span>
                    {origin !== undefined && <Tag>{origin}</Tag>}
                  </div>
                )}
                <label className="flex items-center gap-1.5 text-xs text-neutral-600 dark:text-neutral-400">
                  <input
                    type="checkbox"
                    className={CHECK}
                    aria-label={`索引「${name || "新索引"}」唯一`}
                    checked={index.unique}
                    // 现有索引的唯一与否这里改不了（只能删了重建）：不留一个点了没反应的勾选框
                    disabled={existing !== null || index.removed}
                    title={
                      existing === null
                        ? undefined
                        : "现有索引的唯一与否这里改不了：要改就删掉它、再建一个新的"
                    }
                    onChange={(event) => updateIndex(at, { unique: event.target.checked })}
                    data-alter-index-unique
                  />
                  唯一
                </label>
                {existing === null ? (
                  <div className="flex flex-wrap gap-x-3 gap-y-1">
                    {columns.map((column) => (
                      <label
                        key={column}
                        className="flex items-center gap-1.5 font-mono text-xs text-neutral-600 dark:text-neutral-400"
                      >
                        <input
                          type="checkbox"
                          className={CHECK}
                          aria-label={`索引里有「${column}」`}
                          checked={index.columns.includes(column)}
                          onChange={() => toggleIndexColumn(at, column)}
                          data-alter-index-column={column}
                        />
                        {column}
                      </label>
                    ))}
                  </div>
                ) : (
                  <span className="truncate font-mono text-xs" title={existing.columns.join(", ")}>
                    {index.columns.join(", ") || "（表达式）"}
                  </span>
                )}
                {existing === null ? (
                  <Button
                    size="sm"
                    aria-label="去掉这个索引"
                    onClick={() =>
                      setIndexes((current) => current.filter((_, index) => index !== at))
                    }
                  >
                    <Trash2 className="h-3.5 w-3.5" aria-hidden />
                  </Button>
                ) : existing.origin === "pk" ? (
                  <span className={HINT}>主键：这里删不了</span>
                ) : (
                  <Button
                    size="sm"
                    aria-label={index.removed ? `不删索引「${name}」了` : `删掉索引「${name}」`}
                    onClick={() => updateIndex(at, { removed: !index.removed })}
                    data-alter-index-drop={index.removed ? "undo" : "drop"}
                  >
                    {index.removed ? "不删了" : <Trash2 className="h-3.5 w-3.5" aria-hidden />}
                  </Button>
                )}
              </div>
            );
          })}
          <Button
            size="sm"
            onClick={() => setIndexes((current) => [...current, blankIndex()])}
            data-alter-add-index
          >
            <Plus className="h-3.5 w-3.5" aria-hidden />
            加一个索引
          </Button>
        </section>

        {/* 外键 */}
        <section className="flex flex-col gap-2" data-alter-keys>
          <h3 className="text-[13px] font-semibold">外键</h3>
          {structure.foreignKeys.map((key) => (
            <div
              key={`${key.column}-${key.referencesTable}`}
              className="flex flex-wrap gap-2 text-[13px]"
              data-alter-key="existing"
            >
              <span className="font-mono">{key.column}</span>
              <span className={HINT}>→</span>
              <span className="font-mono">
                {key.referencesTable}
                {key.referencesColumn ? ` (${key.referencesColumn})` : ""}
              </span>
            </div>
          ))}
          {structure.foreignKeys.length > 0 && (
            <p className={HINT}>
              已有的外键这里删不了（内省里没有外键约束的名字）；要删请在 SQL 编辑器里自己写。
            </p>
          )}
          {keys.map((key, at) => {
            const others = referenced[key.referencesTable] ?? [];
            return (
              <div
                key={at}
                className="flex flex-wrap items-center gap-2"
                data-alter-key="new"
                data-alter-key-column={key.column}
              >
                <Select
                  aria-label="外键所在的列"
                  className={`${FIELD} font-mono`}
                  value={key.column}
                  onChange={(event) => updateKey(at, { column: event.target.value })}
                  data-alter-key-column-select
                >
                  <option value="">（选一列）</option>
                  {columns.map((column) => (
                    <option key={column} value={column}>
                      {column}
                    </option>
                  ))}
                </Select>
                <span className={HINT}>引用</span>
                <Select
                  aria-label="引用的表"
                  className={`${FIELD} font-mono`}
                  value={key.referencesTable}
                  onChange={(event) =>
                    // 换了表，原先选的列是另一张表上的：清掉
                    updateKey(at, { referencesTable: event.target.value, referencesColumn: "" })
                  }
                  data-alter-key-table
                >
                  <option value="">（选一张表）</option>
                  {tables.map((table) => (
                    <option key={table} value={table}>
                      {table}
                    </option>
                  ))}
                </Select>
                <Select
                  aria-label="引用的列"
                  className={`${FIELD} font-mono`}
                  value={key.referencesColumn}
                  disabled={key.referencesTable === ""}
                  onChange={(event) => updateKey(at, { referencesColumn: event.target.value })}
                  data-alter-key-reference
                >
                  <option value="">对方的主键</option>
                  {others.map((column) => (
                    <option key={column} value={column}>
                      {column}
                    </option>
                  ))}
                </Select>
                <Button
                  size="sm"
                  aria-label="去掉这个外键"
                  onClick={() => setKeys((current) => current.filter((_, index) => index !== at))}
                >
                  <Trash2 className="h-3.5 w-3.5" aria-hidden />
                </Button>
              </div>
            );
          })}
          <div className="flex items-center gap-3">
            <Button
              size="sm"
              onClick={() => setKeys((current) => [...current, blankKey()])}
              data-alter-add-key
            >
              <Plus className="h-3.5 w-3.5" aria-hidden />
              加一个外键
            </Button>
            <span className={HINT}>
              建出来的外键是默认的规则（不级联）；要级联或别的规则，请在 SQL 编辑器里自己写。
            </span>
          </div>
        </section>

        {/* 按当下的结构拼出来的语句 */}
        {problems.length > 0 && (
          <div data-alter-error="incomplete">
            <Alert tone="warning">
              <p>还没填完，先不拼语句：</p>
              <ul className="list-disc pl-4">
                {problems.map((problem) => (
                  <li key={problem}>{problem}</li>
                ))}
              </ul>
            </Alert>
          </div>
        )}
        {looking && (
          <div
            className="flex items-center gap-2 text-xs text-neutral-500 dark:text-neutral-400"
            data-alter-looking
          >
            <LoaderCircle className="h-3.5 w-3.5 animate-spin" aria-hidden />
            正按这张表现在内省到的结构拼语句…
          </div>
        )}
        <div ref={errorRef}>
          {planError && (
            <div data-alter-error="preview">
              <Alert>
                <p>{planError}</p>
              </Alert>
            </div>
          )}
          {proposeError && (
            <div data-alter-error="propose">
              <Alert>
                <p>{proposeError}</p>
              </Alert>
            </div>
          )}
        </div>
        {plan && (
          <section
            className="flex flex-col gap-3 rounded-lg border border-neutral-200 p-4 dark:border-neutral-800"
            data-alter-plan
          >
            <h3 className="text-[13px] font-semibold">
              将要执行（语句按 {DIALECT_LABEL[plan.dialect]} 的写法，照这张表现在的结构生成）
            </h3>
            <SchemaChangeList changes={plan.changes} />
            {plan.script.length > 0 && (
              <>
                <h3 className="text-[13px] font-semibold">
                  这一次交给闸门的 {plan.batch.length} 条
                  {plan.dialect === "mysql" && plan.script.length > 1
                    ? "，先执行排在最前面的那一条"
                    : "，一个事务，任何一句出错全部回滚"}
                </h3>
                <pre
                  className="max-h-56 overflow-auto whitespace-pre-wrap rounded bg-neutral-100 p-3 font-mono text-xs leading-5 dark:bg-neutral-800/60"
                  data-alter-script
                >
                  {plan.batch.join(";\n")};
                </pre>
              </>
            )}
            {plan.note && (
              <Alert tone="info">
                <p>{plan.note}</p>
              </Alert>
            )}
            <p className={HINT}>
              点右下角的按钮之后才会交给安全闸门；在那之前数据库没有被碰。目标表里已有的数据挡不挡路（比如加一个
              NOT NULL 的列）由数据库说了算。
              {plan.dialect === "mysql"
                ? "MySQL / MariaDB 上每一条结构变更都会自己提交，几条放在一起出错时没法整体回滚，所以一次只执行一条。"
                : "被拒绝的语句会让整批回滚。"}
            </p>
          </section>
        )}
      </div>
    </Modal>
  );
}
