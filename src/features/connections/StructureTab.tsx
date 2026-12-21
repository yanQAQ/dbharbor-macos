import { Button } from "@/components/ui/Button";
import { cn } from "@/lib/cn";
import type { TableStructure } from "@/lib/types";

const ORIGIN_LABEL: Readonly<Record<string, string>> = {
  c: "手动创建",
  u: "UNIQUE 约束",
  pk: "主键约束",
};

const CELL = "px-3 py-1.5";
const MONO = "font-mono text-xs text-neutral-600 dark:text-neutral-300";
const TH = "px-3 py-2 text-left text-xs font-medium text-neutral-500 dark:text-neutral-400";

/** "结构"页：列、索引、外键，以及这张表能不能在网格里编辑、为什么。 */
export function StructureTab({
  structure,
  onData,
}: {
  structure: TableStructure;
  onData: () => void;
}) {
  const editability = !structure.keyColumns
    ? structure.kind === "view"
      ? "视图是只读的，不能在网格里编辑。"
      : "这张表没有主键，也没有能当行号用的列（rowid / ctid），无法唯一定位一行，所以不能在网格里编辑。"
    : structure.editable
      ? "可以在「数据」页里直接编辑。"
      : "当前是只读连接，不能在网格里编辑。";

  return (
    <div className="mx-auto flex max-w-4xl flex-col gap-7 px-6 py-5">
      <div className="flex items-center justify-between gap-4">
        <p className="text-[13px] leading-6 text-neutral-500 dark:text-neutral-400">
          {editability}
        </p>
        {structure.kind === "table" && (
          <Button onClick={onData} className="shrink-0">
            查看数据
          </Button>
        )}
      </div>

      <section>
        <h3 className="mb-2 px-1 text-xs font-semibold text-neutral-500 dark:text-neutral-400">
          列 <span className="ml-1 tabular-nums">{structure.columns.length}</span>
        </h3>
        <div className="overflow-hidden rounded-lg border border-neutral-200 bg-white dark:border-neutral-800 dark:bg-neutral-900">
          <table className="w-full text-left text-[13px]">
            <thead className="bg-neutral-50 dark:bg-neutral-950/40">
              <tr>
                <th className={TH}>列名</th>
                <th className={TH}>类型</th>
                <th className={TH}>允许为空</th>
                <th className={TH}>默认值</th>
                <th className={TH}>说明</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-neutral-200 dark:divide-neutral-800">
              {structure.columns.map((column) => (
                <tr
                  key={column.name}
                  className={cn(column.generated && "text-neutral-500 dark:text-neutral-400")}
                >
                  <td className={cn(CELL, "font-mono text-xs")}>{column.name}</td>
                  <td className={cn(CELL, MONO)}>{column.declaredType || "（未声明）"}</td>
                  <td className={CELL}>{column.nullable ? "是" : "否"}</td>
                  <td className={cn(CELL, MONO)} title={column.defaultValue}>
                    {column.defaultValue ?? "—"}
                  </td>
                  <td className={CELL}>
                    <span className="flex flex-wrap gap-1">
                      {column.primaryKey && (
                        <Tag tone="key">
                          {structure.keyColumns && structure.keyColumns.length > 1
                            ? `主键 ${column.primaryKeyPosition}`
                            : "主键"}
                        </Tag>
                      )}
                      {column.primaryKey && structure.autoincrement && <Tag tone="key">自增</Tag>}
                      {column.generated && <Tag>生成列</Tag>}
                    </span>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </section>

      {structure.indexes.length > 0 && (
        <section>
          <h3 className="mb-2 px-1 text-xs font-semibold text-neutral-500 dark:text-neutral-400">
            索引 <span className="ml-1 tabular-nums">{structure.indexes.length}</span>
          </h3>
          <div className="overflow-hidden rounded-lg border border-neutral-200 bg-white dark:border-neutral-800 dark:bg-neutral-900">
            <table className="w-full text-left text-[13px]">
              <thead className="bg-neutral-50 dark:bg-neutral-950/40">
                <tr>
                  <th className={TH}>名称</th>
                  <th className={TH}>唯一</th>
                  <th className={TH}>来源</th>
                  <th className={TH}>列</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-neutral-200 dark:divide-neutral-800">
                {structure.indexes.map((index) => (
                  <tr key={index.name}>
                    <td className={cn(CELL, "font-mono text-xs")}>{index.name}</td>
                    <td className={CELL}>{index.unique ? "是" : "否"}</td>
                    <td className={CELL}>{ORIGIN_LABEL[index.origin] ?? index.origin}</td>
                    <td className={cn(CELL, MONO)}>
                      {index.columns.map((column) => column ?? "(表达式)").join(", ")}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </section>
      )}

      {structure.foreignKeys.length > 0 && (
        <section>
          <h3 className="mb-2 px-1 text-xs font-semibold text-neutral-500 dark:text-neutral-400">
            外键 <span className="ml-1 tabular-nums">{structure.foreignKeys.length}</span>
          </h3>
          <div className="overflow-hidden rounded-lg border border-neutral-200 bg-white dark:border-neutral-800 dark:bg-neutral-900">
            <table className="w-full text-left text-[13px]">
              <thead className="bg-neutral-50 dark:bg-neutral-950/40">
                <tr>
                  <th className={TH}>列</th>
                  <th className={TH}>引用</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-neutral-200 dark:divide-neutral-800">
                {structure.foreignKeys.map((foreignKey) => (
                  <tr key={foreignKey.column}>
                    <td className={cn(CELL, "font-mono text-xs")}>{foreignKey.column}</td>
                    <td className={cn(CELL, MONO)}>
                      {foreignKey.referencesTable}
                      {foreignKey.referencesColumn
                        ? `(${foreignKey.referencesColumn})`
                        : "（主键）"}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </section>
      )}
    </div>
  );
}

function Tag({ tone = "neutral", children }: { tone?: "neutral" | "key"; children: string }) {
  return (
    <span
      className={cn(
        "rounded px-1.5 text-[10px] leading-4 font-medium",
        tone === "key"
          ? "bg-amber-500/15 text-amber-800 dark:text-amber-300"
          : "bg-neutral-100 text-neutral-600 dark:bg-neutral-800 dark:text-neutral-400",
      )}
    >
      {children}
    </span>
  );
}
