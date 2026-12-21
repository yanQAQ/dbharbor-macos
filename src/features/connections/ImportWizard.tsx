import { useEffect, useMemo, useRef, useState } from "react";
import { FileUp, LoaderCircle } from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Modal } from "@/components/ui/Modal";
import { Select } from "@/components/ui/controls";
import { cn } from "@/lib/cn";
import { toAppError, type AppError } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type {
  ImportFile,
  ImportFormat,
  ImportMapping,
  ImportOptions,
  ImportPreview,
  ImportProblem,
  ImportRequest,
  Proposal,
  TableStructure,
} from "@/lib/types";
import { autoMapping, missingRequired, toMapping } from "./importMapping";

const DEFAULT_OPTIONS: ImportOptions = { header: true, emptyIsNull: false, delimiter: null };

const FORMAT_LABEL: Readonly<Record<ImportFormat, string>> = {
  csv: "CSV",
  tsv: "TSV",
  json: "JSON（对象数组）",
  nd_json: "NDJSON（一行一个对象）",
};

/** 下拉框里的值不直接用制表符：用 `TAB` 代替，交给后端前换回去。 */
const DELIMITERS: readonly (readonly [string, string])[] = [
  ["", "自动判断"],
  [",", "逗号"],
  ["TAB", "制表符"],
  [";", "分号"],
  ["|", "竖线"],
];
const toChoice = (delimiter: string | null): string =>
  delimiter === "\t" ? "TAB" : (delimiter ?? "");
const toDelimiter = (choice: string): string | null =>
  choice === "" ? null : choice === "TAB" ? "\t" : choice;

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

/** 导入的 `details.problems`：每处问题带着行、列、值与原因。形状不对就当没有。 */
function problemsOf(error: AppError): ImportProblem[] {
  const details = error.details;
  if (typeof details !== "object" || details === null) return [];
  const problems = (details as { problems?: unknown }).problems;
  if (!Array.isArray(problems)) return [];
  return problems.flatMap((one) => {
    if (typeof one !== "object" || one === null) return [];
    const record = one as Record<string, unknown>;
    return typeof record.row === "number" &&
      typeof record.column === "string" &&
      typeof record.reason === "string"
      ? [
          {
            row: record.row,
            column: record.column,
            value: typeof record.value === "string" ? record.value : null,
            reason: record.reason,
          },
        ]
      : [];
  });
}

/**
 * 导入向导：选文件 → 看前几行、把文件的列对到目标表的列 → 选写入方式。
 * 到这里为止只读了文件，数据库没被碰。"评估"把整个文件按目标列的类型逐格校验后交给安全闸门，
 * 出来的提议由确认卡片展示、由用户确认——执行的内容就是卡片上写的那些。
 */
export function ImportWizard({
  connectionId,
  tableName,
  structure,
  onClose,
  onProposal,
}: {
  connectionId: string;
  /** 目标表在对象树里的名字。 */
  tableName: string;
  structure: TableStructure;
  onClose: () => void;
  /** 评估出了提议：交给确认卡片。连同这次的请求一起，提议过期时按它重新评估。 */
  onProposal: (proposal: Proposal, request: ImportRequest) => void;
}) {
  const [picked, setPicked] = useState<ImportFile | null>(null);
  const [options, setOptions] = useState<ImportOptions>(DEFAULT_OPTIONS);
  const [format, setFormat] = useState<ImportFormat | null>(null);
  const [preview, setPreview] = useState<ImportPreview | null>(null);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [looking, setLooking] = useState(false);
  const [picking, setPicking] = useState(false);
  /** 目标表列的下标，与预览的列一一对应；不导入的列是 null。 */
  const [targets, setTargets] = useState<(number | null)[]>([]);
  const [mode, setMode] = useState<"append" | "replace">("append");
  const [proposing, setProposing] = useState(false);
  const [failure, setFailure] = useState<{ message: string; problems: ImportProblem[] } | null>(
    null,
  );
  // 评估出错的提示在内容区最底下：出来时滚到它，免得按钮停了却没看见原因
  const failureRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (failure) failureRef.current?.scrollIntoView({ block: "nearest", behavior: "smooth" });
  }, [failure]);

  // 选了文件、或者改了读法，就重新读前几行。只读文件，不碰数据库
  const pickedPath = picked?.path;
  useEffect(() => {
    if (!pickedPath) return;
    let cancelled = false;
    setLooking(true);
    setPreviewError(null);
    setFailure(null);
    ipc
      .importPreview({ path: pickedPath, format, options })
      .then(
        (shown) => {
          if (cancelled) return;
          setPreview(shown);
          setTargets(autoMapping(shown.columns, structure.columns));
        },
        (err: unknown) => {
          if (cancelled) return;
          setPreview(null);
          setTargets([]);
          setPreviewError(toAppError(err).message);
        },
      )
      .finally(() => {
        if (!cancelled) setLooking(false);
      });
    return () => {
      cancelled = true;
    };
  }, [pickedPath, format, options, structure.columns]);

  const pick = async () => {
    setPicking(true);
    try {
      const file = await ipc.pickImportFile();
      if (file) {
        setPicked(file);
        setPreview(null);
      }
    } catch (err) {
      setPreviewError(toAppError(err).message);
    } finally {
      setPicking(false);
    }
  };

  // 这些读法只对 CSV 有意义；格式是自动时先都摆着，读出来是 JSON 再收起
  const isText = preview === null || (preview.format !== "json" && preview.format !== "nd_json");
  const mapping: ImportMapping[] = useMemo(
    () => (preview ? toMapping(preview.columns, targets) : []),
    [preview, targets],
  );
  const mapped = mapping.filter((entry) => entry.to !== null).length;
  const missing = missingRequired(structure.columns, mapping, structure.autoincrement);
  const columns = structure.columns;

  const propose = async () => {
    if (!picked || !preview) return;
    const request: ImportRequest = {
      path: picked.path,
      format,
      options,
      table: tableName,
      mapping,
      mode,
    };
    setProposing(true);
    setFailure(null);
    try {
      onProposal(await ipc.importPropose(connectionId, request), request);
    } catch (err) {
      const error = toAppError(err);
      setFailure({ message: error.message, problems: problemsOf(error) });
    } finally {
      setProposing(false);
    }
  };

  const footer = (
    <>
      <Button onClick={onClose} disabled={proposing}>
        取消
      </Button>
      <Button
        variant="primary"
        disabled={proposing || looking || !preview || mapped === 0}
        onClick={() => void propose()}
        data-import-propose
      >
        {proposing && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
        {proposing ? "正在校验整个文件…" : "评估：查看将要执行的内容"}
      </Button>
    </>
  );

  return (
    <Modal
      title={
        <span className="flex items-center gap-2">
          <FileUp className="h-4 w-4 text-neutral-500 dark:text-neutral-400" aria-hidden />
          <span>导入到「{tableName.split(".").at(-1) ?? tableName}」</span>
        </span>
      }
      onClose={onClose}
      width="max-w-4xl"
      footer={footer}
    >
      <div className="flex flex-col gap-4">
        {/* 第一步：文件与读法 */}
        <section className="flex flex-col gap-3 rounded-lg border border-neutral-200 p-4 dark:border-neutral-800">
          <h3 className="text-[13px] font-semibold">1. 选择文件</h3>
          {picked ? (
            <div className="flex flex-wrap items-center gap-x-4 gap-y-2 text-[13px]">
              <span className="font-mono text-xs" title={picked.path}>
                {picked.name}
              </span>
              <span className="text-neutral-500 dark:text-neutral-400">
                {formatBytes(picked.bytes)}
              </span>
              <Button size="sm" onClick={() => void pick()} disabled={picking || proposing}>
                换一个文件
              </Button>
            </div>
          ) : (
            <div className="flex flex-col items-center gap-2 rounded-md border border-dashed border-neutral-300 py-6 dark:border-neutral-700">
              <p className="text-[13px] text-neutral-600 dark:text-neutral-400">
                CSV、TSV、JSON（对象数组）、NDJSON（一行一个对象），UTF-8 编码，最大 1 GB
              </p>
              <Button
                variant="primary"
                onClick={() => void pick()}
                disabled={picking}
                data-import-pick
              >
                {picking && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
                选择文件…
              </Button>
            </div>
          )}
          {picked && (
            <div className="flex flex-wrap items-center gap-x-5 gap-y-2">
              <label className="flex items-center gap-2 text-xs text-neutral-600 dark:text-neutral-400">
                格式
                <Select
                  aria-label="文件格式"
                  className="h-7 text-xs"
                  value={format ?? ""}
                  disabled={proposing}
                  onChange={(event) =>
                    setFormat(event.target.value ? (event.target.value as ImportFormat) : null)
                  }
                >
                  <option value="">自动判断</option>
                  {(Object.keys(FORMAT_LABEL) as ImportFormat[]).map((one) => (
                    <option key={one} value={one}>
                      {FORMAT_LABEL[one]}
                    </option>
                  ))}
                </Select>
              </label>
              {isText && (
                <>
                  <label className="flex items-center gap-2 text-xs text-neutral-600 dark:text-neutral-400">
                    分隔符
                    <Select
                      aria-label="分隔符"
                      className="h-7 text-xs"
                      value={toChoice(options.delimiter)}
                      disabled={proposing}
                      onChange={(event) =>
                        setOptions((current) => ({
                          ...current,
                          delimiter: toDelimiter(event.target.value),
                        }))
                      }
                    >
                      {DELIMITERS.map(([value, label]) => (
                        <option key={label} value={value}>
                          {label}
                        </option>
                      ))}
                    </Select>
                  </label>
                  <label className="flex items-center gap-1.5 text-xs text-neutral-600 dark:text-neutral-400">
                    <input
                      type="checkbox"
                      className="accent-brand"
                      checked={options.header}
                      disabled={proposing}
                      onChange={(event) =>
                        setOptions((current) => ({ ...current, header: event.target.checked }))
                      }
                      data-import-header
                    />
                    第一行是列名
                  </label>
                  <label className="flex items-center gap-1.5 text-xs text-neutral-600 dark:text-neutral-400">
                    <input
                      type="checkbox"
                      className="accent-brand"
                      checked={options.emptyIsNull}
                      disabled={proposing}
                      onChange={(event) =>
                        setOptions((current) => ({
                          ...current,
                          emptyIsNull: event.target.checked,
                        }))
                      }
                      data-import-empty-null
                    />
                    空字符串也当作 NULL
                  </label>
                </>
              )}
            </div>
          )}
          {picked && isText && (
            <p className="text-xs leading-5 text-neutral-500 dark:text-neutral-400">
              不带引号的空字段读作 NULL，带引号的空字符串是空字符串；字段里的引号写成两个。
            </p>
          )}
        </section>

        {previewError && <Alert>{previewError}</Alert>}
        {looking && (
          <p className="text-xs text-neutral-500 dark:text-neutral-400" role="status">
            正在读取前几行…
          </p>
        )}

        {/* 第二步：前几行与列对应 */}
        {preview && (
          <section className="flex flex-col gap-3 rounded-lg border border-neutral-200 p-4 dark:border-neutral-800">
            <div className="flex items-baseline justify-between gap-3">
              <h3 className="text-[13px] font-semibold">2. 文件的列写到目标表的哪一列</h3>
              <p className="text-xs text-neutral-500 dark:text-neutral-400">
                {FORMAT_LABEL[preview.format]}
                {preview.delimiter && (
                  <>，分隔符「{JSON.stringify(preview.delimiter).slice(1, -1)}」</>
                )}
                {" · "}共 {preview.columns.length} 列，下面是前 {preview.sample.length} 行
                {preview.sample.length === 20 && "（更后面的没有列出）"}
              </p>
            </div>
            {preview.columns.length === 0 ? (
              <p className="text-[13px] text-neutral-500">文件里没有读到列。</p>
            ) : (
              <div className="max-h-72 overflow-auto rounded-md border border-neutral-200 dark:border-neutral-800">
                <table className="w-full border-separate border-spacing-0 text-xs">
                  <thead>
                    <tr>
                      {preview.columns.map((name, index) => {
                        const target = targets[index] ?? null;
                        const chosen = target === null ? undefined : columns[target];
                        return (
                          <th
                            key={index}
                            scope="col"
                            className="border-b border-neutral-200 bg-neutral-50 p-2 text-left align-top font-normal dark:border-neutral-800 dark:bg-neutral-950/60"
                          >
                            <div
                              className="mb-1 max-w-48 truncate font-mono font-medium"
                              title={name}
                            >
                              {name}
                            </div>
                            <Select
                              aria-label={`文件的列「${name}」写到`}
                              className="h-7 max-w-48 text-xs"
                              value={target ?? ""}
                              disabled={proposing}
                              onChange={(event) =>
                                setTargets((current) =>
                                  current.map((one, at) =>
                                    // 空串是"不导入"：不能直接 Number()，那会变成 0
                                    at === index
                                      ? event.target.value === ""
                                        ? null
                                        : Number(event.target.value)
                                      : one,
                                  ),
                                )
                              }
                            >
                              <option value="">不导入</option>
                              {columns.map((column, at) => (
                                <option
                                  key={column.name}
                                  value={at}
                                  // 生成列不能写；别的文件列已经对上的列也不必再选（后端同样会拒绝）
                                  disabled={
                                    column.generated || (target !== at && targets.includes(at))
                                  }
                                >
                                  {column.name}
                                  {column.generated ? "（生成列）" : ""}
                                </option>
                              ))}
                            </Select>
                            {chosen && (
                              <div className="mt-1 text-[11px] text-neutral-500 dark:text-neutral-400">
                                {chosen.declaredType || "无类型"}
                                {chosen.nullable ? "" : " · 非空"}
                              </div>
                            )}
                          </th>
                        );
                      })}
                    </tr>
                  </thead>
                  <tbody>
                    {preview.sample.length === 0 && (
                      <tr>
                        <td
                          colSpan={preview.columns.length}
                          className="p-3 text-center text-neutral-500"
                        >
                          没有数据行
                        </td>
                      </tr>
                    )}
                    {preview.sample.map((row, rowIndex) => (
                      <tr key={rowIndex}>
                        {row.map((value, columnIndex) => (
                          <td
                            key={columnIndex}
                            className={cn(
                              "max-w-64 truncate border-b border-neutral-100 px-2 py-1 font-mono dark:border-neutral-800/60",
                              targets[columnIndex] === null &&
                                "text-neutral-400 dark:text-neutral-600",
                            )}
                            title={value ?? undefined}
                          >
                            {value === null ? (
                              <span className="text-neutral-400 dark:text-neutral-600">NULL</span>
                            ) : (
                              value
                            )}
                          </td>
                        ))}
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
            <p className="text-xs leading-5 text-neutral-500 dark:text-neutral-400">
              值按目标列的类型校验：对不上的会在评估时报出是哪一行哪一列，整批都不写入。
              没有对应的文件列的列不写，由数据库取默认值或报错。
            </p>
            {missing.length > 0 && (
              <Alert tone="warning">
                这些列不能为空、也没有默认值，文件里没有对应的列：
                {missing.map((column) => (
                  <code
                    key={column.name}
                    className="mx-0.5 rounded bg-neutral-100 px-1 dark:bg-neutral-800"
                  >
                    {column.name}
                  </code>
                ))}
                。继续的话数据库多半会拒绝整批导入（不会留下半截数据）。
              </Alert>
            )}
          </section>
        )}

        {/* 第三步：怎么写进去 */}
        {preview && (
          <section className="flex flex-col gap-3 rounded-lg border border-neutral-200 p-4 dark:border-neutral-800">
            <h3 className="text-[13px] font-semibold">3. 怎么写进去</h3>
            <div className="grid grid-cols-2 gap-3">
              <button
                type="button"
                aria-pressed={mode === "append"}
                onClick={() => setMode("append")}
                disabled={proposing}
                className={cn(
                  "rounded-md border p-3 text-left transition-colors disabled:cursor-default",
                  mode === "append"
                    ? "border-brand bg-brand/5 dark:border-blue-500 dark:bg-blue-500/10"
                    : "border-neutral-300 hover:bg-neutral-50 dark:border-neutral-700 dark:hover:bg-neutral-800/60",
                )}
              >
                <div className="text-[13px] font-medium">追加到现有数据之后</div>
                <div className="mt-0.5 text-xs leading-5 text-neutral-500 dark:text-neutral-400">
                  现有的行不动，文件里的行写在后面。整个导入是一个事务，任何一行出错全部回滚。
                </div>
              </button>
              <button
                type="button"
                aria-pressed={mode === "replace"}
                onClick={() => setMode("replace")}
                disabled={proposing}
                data-import-replace
                className={cn(
                  "rounded-md border p-3 text-left transition-colors disabled:cursor-default",
                  mode === "replace"
                    ? "border-amber-500 bg-amber-500/10"
                    : "border-neutral-300 hover:bg-neutral-50 dark:border-neutral-700 dark:hover:bg-neutral-800/60",
                )}
              >
                <div className="text-[13px] font-medium">先清空这张表，再导入</div>
                <div className="mt-0.5 text-xs leading-5 text-neutral-500 dark:text-neutral-400">
                  表里现有的行会被删掉，执行前留整表快照。按高风险处理：要输入表名确认。
                </div>
              </button>
            </div>
          </section>
        )}

        {failure && (
          <div ref={failureRef}>
            <Alert>
              <p>{failure.message}</p>
              {failure.problems.length > 0 && (
                <ul className="mt-1 max-h-48 list-disc space-y-0.5 overflow-y-auto pl-5">
                  {failure.problems.map((one, index) => (
                    <li key={index} data-import-problem>
                      {one.column
                        ? `第 ${one.row} 行的「${one.column}」${one.reason}`
                        : `第 ${one.row} 行：${one.reason}`}
                      {one.value !== null && (
                        <span className="text-neutral-500 dark:text-neutral-400">
                          {" "}
                          （值：{one.value === "" ? "空字符串" : `「${one.value}」`}）
                        </span>
                      )}
                    </li>
                  ))}
                </ul>
              )}
              <p className="mt-1">改好文件或上面的对应关系后再评估一次。</p>
            </Alert>
          </div>
        )}
      </div>
    </Modal>
  );
}
