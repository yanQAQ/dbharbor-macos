import type { CellKind, ColumnMeta, DbCell } from "@/lib/types";

/**
 * 单元格的显示与编辑换算。纯粹的函数，不依赖 React。
 * 数值在线上本来就是十进制文本，所以这里不做任何数值格式化，和数据库里看到的保持一致。
 */

export function formatCell(cell: DbCell | undefined): string {
  if (!cell || cell.kind === "null") return "NULL";
  if (cell.kind === "bytes") {
    const hex = cell.value ?? "";
    return hex.length > 32 ? `0x${hex.slice(0, 32)}…` : `0x${hex}`;
  }
  return cell.value ?? "";
}

export function sameCell(a: DbCell | undefined, b: DbCell | undefined): boolean {
  if (!a || !b) return a === b;
  return a.kind === b.kind && (a.value ?? "") === (b.value ?? "");
}

/** 新输入的值用这一列在线上的类型；二进制列即便原来是 NULL 也保持二进制。 */
export function kindForColumn(
  column: Pick<ColumnMeta, "cellKind">,
  previous: DbCell | undefined,
): CellKind {
  return previous?.kind === "bytes" ? "bytes" : column.cellKind;
}

/** 文本之外的类型，空输入视为 NULL（清空一个数字格子，用户的本意几乎不会是"空字符串"）。 */
const EMPTY_MEANS_NULL: ReadonlySet<CellKind> = new Set<CellKind>([
  "bool",
  "int",
  "uint",
  "float",
  "numeric",
  "bytes",
  "json",
  "uuid",
  "date",
  "time",
  "datetime",
  "interval",
  "array",
]);

/**
 * 把编辑框里的文本变成单元格值。
 * 文本的空输入就是空字符串，要设成 NULL 得勾选 NULL。
 */
export function cellFromInput(text: string, kind: CellKind, explicitNull: boolean): DbCell {
  if (explicitNull || (EMPTY_MEANS_NULL.has(kind) && text.trim() === "")) return { kind: "null" };
  const value = kind === "text" ? text : kind === "bytes" ? text.trim().toLowerCase() : text.trim();
  return { kind, value };
}

/** 编辑框里的初始文本。 */
export function inputFromCell(cell: DbCell | undefined): string {
  if (!cell || cell.kind === "null") return "";
  return cell.value ?? "";
}

const I64_MAX = 9223372036854775807n;
const I64_MIN = -9223372036854775808n;
const U64_MAX = 18446744073709551615n;
const INTEGER_PATTERN = /^[+-]?\d+$/;
const FLOAT_PATTERN = /^[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?$/;
const HEX_PATTERN = /^[0-9a-f]*$/;
const DECIMAL_PATTERN = /^[+-]?(?:(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?|NaN|[+-]?Infinity)$/;
const DATE_PATTERN = /^\d{4}-\d{2}-\d{2}$/;
const INFINITY_PATTERN = /^[+-]?infinity$/;
const CLOCK_PATTERN = /^\d{2}:\d{2}(?::\d{2}(?:\.\d{1,9})?)?/;
const ZONE_PATTERN = /(?:Z|[+-]\d{2}(?::\d{2})?(?::\d{2})?)?$/;
const UUID_PATTERN =
  /^(?:[0-9a-f]{32}|[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$/;
const BOOL_WORDS = new Set(["true", "false", "t", "f", "yes", "no", "on", "off", "1", "0"]);

const rangeProblem = (digits: string): string | null => {
  const big = BigInt(digits);
  return big > I64_MAX || big < I64_MIN ? "超出了 64 位整数的范围" : null;
};

/**
 * 提交前检查输入能否成为合法的值，有问题时返回给用户看的说明。
 * 规则与后端 `DbCell::to_value` 保持一致，目的是让用户在格子旁边就看到原因，
 * 而不是等点了"查看 SQL 并提交"才被拒绝。后端仍然会再校验一次。
 */
export function validateInput(text: string, kind: CellKind, explicitNull: boolean): string | null {
  if (explicitNull || (EMPTY_MEANS_NULL.has(kind) && text.trim() === "")) return null;
  const value = text.trim();
  switch (kind) {
    case "int":
      if (!INTEGER_PATTERN.test(value)) return "不是合法的整数";
      return rangeProblem(value);
    case "uint":
      if (!/^\d+$/.test(value)) return "不是合法的无符号整数";
      return BigInt(value) > U64_MAX ? "超出了 64 位无符号整数的范围" : null;
    case "float":
      if (/^[+-]?nan$/i.test(value)) return "不能写入 NaN";
      return FLOAT_PATTERN.test(value) || /^[+-]?inf(?:inity)?$/i.test(value)
        ? null
        : "不是合法的数值";
    case "numeric":
      return DECIMAL_PATTERN.test(value) ? null : "不是合法的十进制数";
    case "bool":
      return BOOL_WORDS.has(value.toLowerCase()) ? null : "布尔值请写 true / false";
    case "uuid":
      return UUID_PATTERN.test(value.toLowerCase()) ? null : "不是合法的 UUID";
    case "date":
      return DATE_PATTERN.test(value) || INFINITY_PATTERN.test(value)
        ? null
        : "日期应写成 2026-12-31 这样的形式";
    case "time":
      return new RegExp(`^${CLOCK_PATTERN.source}${ZONE_PATTERN.source}`).test(value)
        ? null
        : "时间应写成 12:34:56 这样的形式";
    case "datetime":
      return INFINITY_PATTERN.test(value) ||
        new RegExp(`^${DATE_PATTERN.source}[T ]${CLOCK_PATTERN.source}${ZONE_PATTERN.source}`).test(
          value,
        )
        ? null
        : "日期时间应写成 2026-12-31 23:59:59 这样的形式";
    case "json":
      return prettyJson(value) === null ? "不是合法的 JSON" : null;
    case "interval":
      return value.length === 0 ? "区间不能为空" : null;
    case "array":
      return value.length === 0 ? "数组不能为空" : null;
    case "bytes":
      return value.length % 2 === 0 && HEX_PATTERN.test(value.toLowerCase())
        ? null
        : "二进制要写成偶数长度的十六进制，例如 1f00";
    default:
      return null;
  }
}

/** 尝试把文本当成 JSON 美化输出；不是合法 JSON 时返回 null。 */
export function prettyJson(text: string): string | null {
  try {
    return JSON.stringify(JSON.parse(text), null, 2);
  } catch {
    return null;
  }
}

/** 十六进制的二进制按 UTF-8 解码；不是合法 UTF-8 时返回 null。 */
export function decodeUtf8(hex: string): string | null {
  try {
    const pairs = hex.match(/.{1,2}/g) ?? [];
    const bytes = Uint8Array.from(pairs, (pair) => Number.parseInt(pair, 16));
    return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    return null;
  }
}

/** 复制文本到剪贴板。 */
export async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    // 剪贴板 API 不可用时退回到传统做法，保证"复制"在任何上下文里都能用
    const area = document.createElement("textarea");
    area.value = text;
    area.setAttribute("readonly", "");
    area.className = "fixed -left-full opacity-0";
    document.body.appendChild(area);
    area.select();
    const copied = document.execCommand("copy");
    area.remove();
    return copied;
  }
}
