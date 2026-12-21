import type { toAppError } from "@/lib/error";
import type {
  CellKind,
  ColumnRule,
  GenerateRequest,
  Generator,
  ImportProblem,
  TableStructure,
} from "@/lib/types";

/** 数据生成器一次最多生成这么多行（与后端 `generate::MAX_ROWS` 一致）。 */
export const MAX_GENERATED_ROWS = 100_000;

export const GENERATOR_LABEL: Readonly<Record<Generator["kind"], string>> = {
  skip: "不写这一列",
  fixed: "固定值",
  sequence: "递增的整数",
  int_range: "范围内的随机整数",
  float_range: "范围内的随机小数",
  text: "随机文本",
  name: "随机中文姓名",
  email: "随机邮箱",
  uuid: "随机 UUID",
  bool: "随机布尔值",
  date: "范围内的随机日期",
  date_time: "范围内的随机日期时间",
  pick: "从一组值里挑",
  reference: "引用另一张表的值",
};

/** 换一种规则时给它的起始值：与后端 `generate::Generator` 的字段一一对应。 */
export function initialGenerator(kind: Generator["kind"]): Generator {
  switch (kind) {
    case "skip":
      return { kind };
    case "fixed":
      return { kind, value: "" };
    case "sequence":
      return { kind, start: "1", step: "1" };
    case "int_range":
      return { kind, min: "0", max: "1000" };
    case "float_range":
      return { kind, min: "0", max: "100", digits: 2 };
    case "text":
      return { kind, minLen: 5, maxLen: 12, alphabet: "letters" };
    case "name":
    case "email":
    case "uuid":
      return { kind };
    case "bool":
      return { kind, truePercent: 50 };
    case "date":
    case "date_time":
      return { kind, from: "2020-01-01", to: "2026-12-31" };
    case "pick":
      return { kind, values: ["甲", "乙", "丙"] };
    case "reference":
      return { kind, table: "", column: "" };
  }
}

/** 按列的类型名猜一个单元格类型——只用来给规则挑个合理的默认值，写不写得进去由后端按内省到的类型说了算。 */
export function guessKind(declaredType: string): CellKind {
  const type = declaredType.trim().toLowerCase();
  if (type === "") return "text";
  if (/^(tinyint\(1\)|bool)/.test(type)) return "bool";
  if (/int/.test(type)) return "int";
  if (/(numeric|decimal|float|double|real|money)/.test(type)) return "float";
  if (/^date\b/.test(type)) return "date";
  if (/(datetime|timestamp)/.test(type)) return "datetime";
  if (/^time\b/.test(type)) return "time";
  if (/uuid/.test(type)) return "uuid";
  if (/json/.test(type)) return "json";
  if (/(blob|bytea|binary)/.test(type)) return "bytes";
  return "text";
}

/**
 * 打开对话框时每一列的默认规则：有外键的引用被引用的表；不能为空、又没有默认值的列按类型给一条；
 * 其余的列（自增主键、有默认值的、可为空的、生成列）先不写。
 */
export function defaultRules(structure: TableStructure): (ColumnRule | null)[] {
  return structure.columns.map((column) => {
    const foreignKey = structure.foreignKeys.find((key) => key.column === column.name);
    if (foreignKey && foreignKey.referencesColumn) {
      return {
        kind: "reference",
        table: foreignKey.referencesTable,
        column: foreignKey.referencesColumn,
        nullPercent: 0,
      };
    }
    if (column.generated || column.defaultValue !== undefined) return null;
    if (column.primaryKey) {
      // 自增主键留给数据库；手填的主键用递增的整数
      return structure.autoincrement
        ? null
        : { kind: "sequence", start: "1", step: "1", nullPercent: 0 };
    }
    if (column.nullable) return null;
    const kind = guessKind(column.declaredType);
    const generator: Generator =
      kind === "int"
        ? { kind: "int_range", min: "0", max: "1000" }
        : kind === "float"
          ? { kind: "float_range", min: "0", max: "100", digits: 2 }
          : kind === "bool"
            ? { kind: "bool", truePercent: 50 }
            : kind === "date"
              ? { kind: "date", from: "2020-01-01", to: "2026-12-31" }
              : kind === "datetime"
                ? { kind: "date_time", from: "2020-01-01", to: "2026-12-31" }
                : kind === "uuid"
                  ? { kind: "uuid" }
                  : { kind: "text", minLen: 5, maxLen: 12, alphabet: "letters" };
    return { ...generator, nullPercent: 0 };
  });
}

/** "从一组值里挑"在界面上是一行文字、用竖线隔开。 */
export const pickToText = (values: readonly string[]): string => values.join(" | ");
export const textToPick = (text: string): string[] =>
  text
    .split("|")
    .map((value) => value.trim())
    .filter((value) => value !== "");

/**
 * 把界面上的内容变成给后端的请求。`rules` 与表的列一一对应；不写的列是 null。
 * 种子是 null 时由后端随机给一个、随预览带回——预览里看到的种子就是评估时用的那个。
 */
export function toRequest(
  tableName: string,
  rows: number,
  mode: "append" | "replace",
  seed: string | null,
  rules: readonly (ColumnRule | null)[],
): GenerateRequest {
  return {
    table: tableName,
    rows,
    mode,
    columns: rules.map((rule) => (rule === null || rule.kind === "skip" ? null : rule)),
    seed,
  };
}

/** 生成器的 `details.problems`：每处问题带着行、列、值与原因。形状不对就当没有。 */
export function problemsOf(error: ReturnType<typeof toAppError>): ImportProblem[] {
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
