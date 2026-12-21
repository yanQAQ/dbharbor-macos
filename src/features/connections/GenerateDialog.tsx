import { useEffect, useMemo, useRef, useState } from "react";
import { Dices, LoaderCircle } from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Modal } from "@/components/ui/Modal";
import { Input, Select } from "@/components/ui/controls";
import { cn } from "@/lib/cn";
import { toAppError } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type {
  Alphabet,
  ColumnRule,
  GeneratePreview,
  GenerateRequest,
  Generator,
  ImportProblem,
  Proposal,
  TableStructure,
} from "@/lib/types";
import { missingRequired } from "./importMapping";
import {
  GENERATOR_LABEL,
  MAX_GENERATED_ROWS,
  defaultRules,
  initialGenerator,
  pickToText,
  problemsOf,
  textToPick,
  toRequest,
} from "./generateMapping";

const GENERATORS = Object.keys(GENERATOR_LABEL) as Generator["kind"][];
const ALPHABETS: readonly (readonly [Alphabet, string])[] = [
  ["letters", "小写字母"],
  ["letters_digits", "小写字母和数字"],
  ["hex", "十六进制"],
];
/** 停下手再算预览：每敲一个字都去读一次"引用"的候选值没有必要。 */
const PREVIEW_DELAY = 300;

const FIELD = "h-7 w-24 text-xs";
const WIDE = "h-7 w-40 text-xs";
const NARROW = "h-7 w-16 text-xs";
const HINT = "flex items-center gap-1 text-[11px] text-neutral-500 dark:text-neutral-400";

/** "从一组值里挑"的输入框：留着正在打的原文，边打边切的话末尾的" | "会被立刻吃掉。 */
function PickField({
  values,
  disabled,
  onChange,
}: {
  values: readonly string[];
  disabled: boolean;
  onChange: (values: string[]) => void;
}) {
  const [text, setText] = useState(() => pickToText(values));
  return (
    <Input
      aria-label="候选值（用竖线隔开）"
      className="h-7 w-56 text-xs"
      value={text}
      placeholder="甲 | 乙 | 丙"
      disabled={disabled}
      onChange={(event) => {
        setText(event.target.value);
        onChange(textToPick(event.target.value));
      }}
    />
  );
}

/** 一条规则的参数：每种规则自己的那几个输入框。 */
function RuleFields({
  rule,
  disabled,
  onChange,
}: {
  rule: ColumnRule;
  disabled: boolean;
  onChange: (next: Generator) => void;
}) {
  switch (rule.kind) {
    case "fixed":
      return (
        <Input
          aria-label="固定值"
          className={WIDE}
          value={rule.value}
          disabled={disabled}
          onChange={(event) => onChange({ kind: "fixed", value: event.target.value })}
        />
      );
    case "sequence":
      return (
        <>
          <Input
            aria-label="起点"
            className={FIELD}
            inputMode="numeric"
            value={rule.start}
            disabled={disabled}
            onChange={(event) =>
              onChange({ kind: "sequence", start: event.target.value, step: rule.step })
            }
          />
          <Input
            aria-label="步长"
            className={FIELD}
            inputMode="numeric"
            value={rule.step}
            disabled={disabled}
            onChange={(event) =>
              onChange({ kind: "sequence", start: rule.start, step: event.target.value })
            }
          />
        </>
      );
    case "int_range":
      return (
        <>
          <Input
            aria-label="最小值"
            className={FIELD}
            inputMode="numeric"
            value={rule.min}
            disabled={disabled}
            onChange={(event) =>
              onChange({ kind: "int_range", min: event.target.value, max: rule.max })
            }
          />
          <Input
            aria-label="最大值"
            className={FIELD}
            inputMode="numeric"
            value={rule.max}
            disabled={disabled}
            onChange={(event) =>
              onChange({ kind: "int_range", min: rule.min, max: event.target.value })
            }
          />
        </>
      );
    case "float_range":
      return (
        <>
          <Input
            aria-label="最小值"
            className={FIELD}
            inputMode="decimal"
            value={rule.min}
            disabled={disabled}
            onChange={(event) =>
              onChange({
                kind: "float_range",
                min: event.target.value,
                max: rule.max,
                digits: rule.digits,
              })
            }
          />
          <Input
            aria-label="最大值"
            className={FIELD}
            inputMode="decimal"
            value={rule.max}
            disabled={disabled}
            onChange={(event) =>
              onChange({
                kind: "float_range",
                min: rule.min,
                max: event.target.value,
                digits: rule.digits,
              })
            }
          />
          <label className={HINT}>
            小数位
            <Input
              aria-label="小数位数"
              type="number"
              min={0}
              max={10}
              className={NARROW}
              value={rule.digits}
              disabled={disabled}
              onChange={(event) =>
                onChange({
                  kind: "float_range",
                  min: rule.min,
                  max: rule.max,
                  digits: Number(event.target.value),
                })
              }
            />
          </label>
        </>
      );
    case "text":
      return (
        <>
          <label className={HINT}>
            最短
            <Input
              aria-label="最短长度"
              type="number"
              min={1}
              max={1000}
              className={NARROW}
              value={rule.minLen}
              disabled={disabled}
              onChange={(event) => onChange({ ...rule, minLen: Number(event.target.value) })}
            />
          </label>
          <label className={HINT}>
            最长
            <Input
              aria-label="最长长度"
              type="number"
              min={1}
              max={1000}
              className={NARROW}
              value={rule.maxLen}
              disabled={disabled}
              onChange={(event) => onChange({ ...rule, maxLen: Number(event.target.value) })}
            />
          </label>
          <Select
            aria-label="字符"
            className={FIELD}
            value={rule.alphabet}
            disabled={disabled}
            onChange={(event) => onChange({ ...rule, alphabet: event.target.value as Alphabet })}
          >
            {ALPHABETS.map(([value, label]) => (
              <option key={value} value={value}>
                {label}
              </option>
            ))}
          </Select>
        </>
      );
    case "bool":
      return (
        <label className={HINT}>
          为真的比例 %
          <Input
            aria-label="为真的比例"
            type="number"
            min={0}
            max={100}
            className={NARROW}
            value={rule.truePercent}
            disabled={disabled}
            onChange={(event) =>
              onChange({ kind: "bool", truePercent: Number(event.target.value) })
            }
          />
        </label>
      );
    case "date":
    case "date_time":
      return (
        <>
          <Input
            aria-label="起始日期"
            type="date"
            className={FIELD}
            value={rule.from}
            disabled={disabled}
            onChange={(event) => onChange({ ...rule, from: event.target.value })}
          />
          <span className="text-xs text-neutral-400">至</span>
          <Input
            aria-label="结束日期"
            type="date"
            className={FIELD}
            value={rule.to}
            disabled={disabled}
            onChange={(event) => onChange({ ...rule, to: event.target.value })}
          />
        </>
      );
    case "pick":
      return (
        <PickField
          values={rule.values}
          disabled={disabled}
          onChange={(values) => onChange({ kind: "pick", values })}
        />
      );
    case "reference":
      return (
        <>
          <Input
            aria-label="引用的表"
            className={FIELD}
            value={rule.table}
            placeholder="表"
            disabled={disabled}
            onChange={(event) =>
              onChange({ kind: "reference", table: event.target.value, column: rule.column })
            }
          />
          <span className="text-neutral-400">.</span>
          <Input
            aria-label="引用的列"
            className={FIELD}
            value={rule.column}
            placeholder="列"
            disabled={disabled}
            onChange={(event) =>
              onChange({ kind: "reference", table: rule.table, column: event.target.value })
            }
          />
        </>
      );
    case "skip":
    case "name":
    case "email":
    case "uuid":
      return null;
  }
}

/**
 * 数据生成器：给每一列挑一条规则、定好行数 → 看前几行的样子 → 评估。
 * 到这里为止只是算了一遍，目标表没被碰（"引用另一张表的值"只读那一张表现有的值）。
 * "评估"把全部的行按目标列的类型逐格校验后交给安全闸门，出来的提议由确认卡片展示、由用户确认——
 * 执行的内容就是卡片上写的那些。同样的规则、种子、行数，预览里的行和评估出来的行一模一样。
 */
export function GenerateDialog({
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
  /** 评估出了提议：交给确认卡片。连同这次的请求一起，提议过期时按它重新评估（同一个种子，同一批行）。 */
  onProposal: (proposal: Proposal, request: GenerateRequest) => void;
}) {
  const [rules, setRules] = useState<(ColumnRule | null)[]>(() => defaultRules(structure));
  const [rowsText, setRowsText] = useState("1000");
  const [mode, setMode] = useState<"append" | "replace">("append");
  /** 种子留空是"随机"：第一次预览带回来的种子记在 `adopted` 里，之后的预览和评估都用它，样例不会每改一下规则就换一批。 */
  const [seed, setSeed] = useState("");
  const [adopted, setAdopted] = useState<string | null>(null);
  const [preview, setPreview] = useState<GeneratePreview | null>(null);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [looking, setLooking] = useState(false);
  const [proposing, setProposing] = useState(false);
  const [failure, setFailure] = useState<{ message: string; problems: ImportProblem[] } | null>(
    null,
  );
  // 评估出错的提示在内容区最底下：出来时滚到它，免得按钮停了却没看见原因
  const failureRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (failure) failureRef.current?.scrollIntoView({ block: "nearest", behavior: "smooth" });
  }, [failure]);

  const rows = Number(rowsText.trim());
  const rowsValid =
    rowsText.trim() !== "" && Number.isInteger(rows) && rows >= 1 && rows <= MAX_GENERATED_ROWS;
  const typedSeed = seed.trim();
  const seedUsed = typedSeed === "" ? adopted : typedSeed;
  // 交给后端的请求：规则是状态，输入变了它才是新的
  const request = useMemo<GenerateRequest | null>(
    () =>
      rowsValid && rules.length === structure.columns.length
        ? toRequest(tableName, rows, mode, seedUsed, rules)
        : null,
    [tableName, rows, rowsValid, mode, seedUsed, rules, structure.columns.length],
  );

  // 屏幕上的预览是照哪一份请求算出来的。种子留空时后端给的那个记下来之后请求会跟着变一次，
  // 但预览不用为它重算（那正是刚算过的种子）
  const shownFor = useRef<string | null>(null);
  // 规则、行数、种子改了就重新算前几行。只是算一遍，不碰目标表
  useEffect(() => {
    if (!request) {
      // 行数不合法之类：没有可以算的请求，屏幕上不留上一次的预览
      shownFor.current = null;
      setPreview(null);
      setLooking(false);
      return;
    }
    if (proposing) return;
    // 预览与"怎么写进去"无关：只换了写法不为它重算
    if (shownFor.current === JSON.stringify({ ...request, mode: "append" })) return;
    setLooking(true);
    setPreviewError(null);
    setFailure(null);
    // 上一次的预览不留在屏幕上：规则改了，它已经不是这一份请求的样子
    setPreview(null);
    // 请求又变了的时候，已经在路上的那一次预览回来也不能往屏幕上写
    let running = true;
    const timer = window.setTimeout(() => {
      ipc
        .generatePreview(connectionId, request)
        .then(
          (shown) => {
            if (!running) return;
            setPreview(shown);
            // 种子留空时把后端给的记下来：之后预览和评估用的是同一个
            if (request.seed === null) setAdopted(shown.seed);
            shownFor.current = JSON.stringify({
              ...request,
              mode: "append",
              seed: shown.seed,
            });
          },
          (err: unknown) => {
            if (!running) return;
            shownFor.current = null;
            setPreview(null);
            setPreviewError(toAppError(err).message);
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
  }, [request, proposing, connectionId]);

  const written = rules.filter((rule) => rule !== null).length;
  // 没有写它的、又不能为空也没有默认值的列：与导入一样提醒一句
  const missing = missingRequired(
    structure.columns,
    rules.flatMap((rule, index) => (rule === null ? [] : [{ from: String(index), to: index }])),
    structure.autoincrement,
  );
  const canPropose = request !== null && preview !== null && written > 0 && !proposing && !looking;

  const update = (index: number, next: ColumnRule | null) =>
    setRules((current) => current.map((one, at) => (at === index ? next : one)));
  const changeKind = (index: number, kind: Generator["kind"]) =>
    update(
      index,
      kind === "skip"
        ? null
        : { ...initialGenerator(kind), nullPercent: rules[index]?.nullPercent ?? 0 },
    );

  const propose = async () => {
    if (!request) return;
    setProposing(true);
    setFailure(null);
    try {
      onProposal(await ipc.generatePropose(connectionId, request), request);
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
        disabled={!canPropose}
        onClick={() => void propose()}
        data-generate-propose
      >
        {proposing && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
        {proposing ? "正在生成并校验…" : "评估：查看将要执行的内容"}
      </Button>
    </>
  );

  return (
    <Modal
      title={
        <span className="flex items-center gap-2">
          <Dices className="h-4 w-4 text-neutral-500 dark:text-neutral-400" aria-hidden />
          <span>往「{tableName.split(".").at(-1) ?? tableName}」里生成数据</span>
        </span>
      }
      onClose={onClose}
      width="max-w-4xl"
      footer={footer}
    >
      <div className="flex flex-col gap-4">
        {/* 第一步：行数、种子、怎么写进去 */}
        <section className="flex flex-col gap-3 rounded-lg border border-neutral-200 p-4 dark:border-neutral-800">
          <h3 className="text-[13px] font-semibold">1. 生成多少、怎么写进去</h3>
          <div className="flex flex-wrap items-center gap-x-5 gap-y-2">
            <label className={HINT}>
              行数
              <Input
                aria-label="行数"
                type="number"
                min={1}
                max={MAX_GENERATED_ROWS}
                className="h-7 w-28 text-xs"
                value={rowsText}
                disabled={proposing}
                onChange={(event) => setRowsText(event.target.value)}
                data-generate-rows
              />
            </label>
            <label className={HINT}>
              种子
              <Input
                aria-label="随机种子"
                className="h-7 w-56 font-mono text-xs"
                placeholder="留空则随机；填同一个种子能复现同一批数据"
                maxLength={64}
                value={seed}
                disabled={proposing}
                onChange={(event) => setSeed(event.target.value)}
                data-generate-seed
              />
            </label>
          </div>
          {!rowsValid && (
            <p className="text-xs text-amber-700 dark:text-amber-400" role="alert">
              行数要写在 1 到 {MAX_GENERATED_ROWS} 之间；要更多请分几次生成。
            </p>
          )}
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
                现有的行不动，生成的行写在后面。整批是一个事务，任何一行出错全部回滚。
              </div>
            </button>
            <button
              type="button"
              aria-pressed={mode === "replace"}
              onClick={() => setMode("replace")}
              disabled={proposing}
              data-generate-replace
              className={cn(
                "rounded-md border p-3 text-left transition-colors disabled:cursor-default",
                mode === "replace"
                  ? "border-amber-500 bg-amber-500/10"
                  : "border-neutral-300 hover:bg-neutral-50 dark:border-neutral-700 dark:hover:bg-neutral-800/60",
              )}
            >
              <div className="text-[13px] font-medium">先清空这张表，再生成</div>
              <div className="mt-0.5 text-xs leading-5 text-neutral-500 dark:text-neutral-400">
                表里现有的行会被删掉，执行前留整表快照。按高风险处理：要输入表名确认。
              </div>
            </button>
          </div>
        </section>

        {/* 第二步：每一列怎么生成 */}
        <section className="flex flex-col gap-3 rounded-lg border border-neutral-200 p-4 dark:border-neutral-800">
          <div className="flex items-baseline justify-between gap-3">
            <h3 className="text-[13px] font-semibold">2. 每一列怎么生成</h3>
            <p className="text-xs text-neutral-500 dark:text-neutral-400">
              共 {structure.columns.length} 列，写了 {written}{" "}
              列；不写的列留给数据库（自增、默认值）
            </p>
          </div>
          <div className="max-h-72 overflow-auto rounded-md border border-neutral-200 dark:border-neutral-800">
            <table className="w-full border-separate border-spacing-0 text-xs">
              <thead>
                <tr>
                  {["列", "规则", "参数", "留空 %"].map((label) => (
                    <th
                      key={label}
                      scope="col"
                      className={cn(
                        "sticky top-0 border-b border-neutral-200 bg-neutral-50 px-2 py-1.5 text-left font-normal dark:border-neutral-800 dark:bg-neutral-950/60",
                        // 留空的比例只有一个窄输入框，不跟着撑满
                        label === "留空 %" && "w-20",
                      )}
                    >
                      {label}
                    </th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {structure.columns.map((column, index) => {
                  const rule = rules[index] ?? null;
                  return (
                    <tr key={column.name} data-generate-column={column.name}>
                      <td className="border-b border-neutral-100 px-2 py-1.5 align-middle dark:border-neutral-800/60">
                        <div className="font-mono font-medium" title={column.name}>
                          {column.name}
                        </div>
                        <div className="text-[11px] text-neutral-500 dark:text-neutral-400">
                          {column.declaredType || "无类型"}
                          {column.nullable ? "" : " · 非空"}
                          {column.generated ? " · 生成列" : ""}
                        </div>
                      </td>
                      <td className="border-b border-neutral-100 px-2 py-1.5 align-middle dark:border-neutral-800/60">
                        <Select
                          aria-label={`「${column.name}」怎么生成`}
                          className="h-7 w-36 text-xs"
                          value={rule?.kind ?? "skip"}
                          disabled={proposing || column.generated}
                          onChange={(event) =>
                            changeKind(index, event.target.value as Generator["kind"])
                          }
                        >
                          <option value="skip">不写这一列</option>
                          {GENERATORS.filter((one) => one !== "skip").map((one) => (
                            <option key={one} value={one}>
                              {GENERATOR_LABEL[one]}
                            </option>
                          ))}
                        </Select>
                      </td>
                      <td className="border-b border-neutral-100 px-2 py-1.5 align-middle dark:border-neutral-800/60">
                        <div className="flex flex-wrap items-center gap-1.5">
                          {rule && (
                            <RuleFields
                              // 换了一种规则就从那种规则的起始值开始
                              key={rule.kind}
                              rule={rule}
                              disabled={proposing}
                              onChange={(next) =>
                                update(index, { ...next, nullPercent: rule.nullPercent })
                              }
                            />
                          )}
                        </div>
                      </td>
                      <td className="border-b border-neutral-100 px-2 py-1.5 align-middle dark:border-neutral-800/60">
                        {rule && column.nullable ? (
                          <Input
                            aria-label={`「${column.name}」留空的比例`}
                            type="number"
                            min={0}
                            max={100}
                            className={NARROW}
                            value={rule.nullPercent}
                            disabled={proposing}
                            onChange={(event) =>
                              update(index, { ...rule, nullPercent: Number(event.target.value) })
                            }
                            data-generate-null={column.name}
                          />
                        ) : (
                          <span className="text-neutral-400 dark:text-neutral-600">—</span>
                        )}
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
          <p className="text-xs leading-5 text-neutral-500 dark:text-neutral-400">
            值按目标列在数据库里的类型校验：对不上的在评估时报出是哪一行哪一列，整批都不写入。
            "引用另一张表的值"只读那一张表里现有的值。
          </p>
          {missing.length > 0 && (
            <Alert tone="warning">
              这些列不能为空、也没有默认值，这次没有为它们生成值：
              {missing.map((column) => (
                <code
                  key={column.name}
                  className="mx-0.5 rounded bg-neutral-100 px-1 dark:bg-neutral-800"
                >
                  {column.name}
                </code>
              ))}
              。继续的话数据库多半会拒绝整批（不会留下半截数据）。
            </Alert>
          )}
        </section>

        {previewError && <Alert>{previewError}</Alert>}
        {looking && (
          <p className="text-xs text-neutral-500 dark:text-neutral-400" role="status">
            正在生成预览…
          </p>
        )}

        {/* 第三步：前几行的样子 */}
        {preview && (
          <section
            className="flex flex-col gap-3 rounded-lg border border-neutral-200 p-4 dark:border-neutral-800"
            data-generate-sample
          >
            <div className="flex items-baseline justify-between gap-3">
              <h3 className="text-[13px] font-semibold">3. 前几行的样子</h3>
              <p className="text-xs text-neutral-500 dark:text-neutral-400">
                种子 <code className="font-mono">{preview.seed}</code> · 共 {rows} 行，下面是前{" "}
                {preview.sample.length} 行
                {preview.sample.length === 5 && rows > 5 && "（后面的没有列出）"}
              </p>
            </div>
            <div className="max-h-56 overflow-auto rounded-md border border-neutral-200 dark:border-neutral-800">
              <table className="w-full border-separate border-spacing-0 text-xs">
                <thead>
                  <tr>
                    {preview.columns.map((name) => (
                      <th
                        key={name}
                        scope="col"
                        className="border-b border-neutral-200 bg-neutral-50 px-2 py-1.5 text-left font-mono font-normal dark:border-neutral-800 dark:bg-neutral-950/60"
                      >
                        {name}
                      </th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {preview.sample.map((row, rowIndex) => (
                    <tr key={rowIndex}>
                      {row.map((value, columnIndex) => (
                        <td
                          key={columnIndex}
                          className="max-w-64 truncate border-b border-neutral-100 px-2 py-1 font-mono dark:border-neutral-800/60"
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
            <p className="text-xs leading-5 text-neutral-500 dark:text-neutral-400">
              评估出来的提议里列的是同一批行的样例；执行的内容就是确认卡片上写的那些。
            </p>
          </section>
        )}

        {failure && (
          <div ref={failureRef}>
            <Alert>
              <p>{failure.message}</p>
              {failure.problems.length > 0 && (
                <ul className="mt-1 max-h-48 list-disc space-y-0.5 overflow-y-auto pl-5">
                  {failure.problems.map((one, index) => (
                    <li key={index} data-generate-problem>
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
              <p className="mt-1">改好上面的规则后再评估一次。</p>
            </Alert>
          </div>
        )}
      </div>
    </Modal>
  );
}
