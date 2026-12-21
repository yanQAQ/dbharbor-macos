/**
 * 浏览器预览模式下数据生成器的替身。
 *
 * 规则、随机数、校验照后端 `generate` 模块的规矩来：随机数是同一个算法（xoshiro256**，种子经 FNV-1a 与
 * SplitMix64 摊开），同样的规则、种子、行数造出来的行与真实应用里一模一样——所以预览里看到的头几行就是
 * 之后评估、写进去的头几行。`scripts/check-mock-parity.mjs`（`pnpm check` 里会跑）拿后端单元测试钉住的
 * 两组样例与这里比对：哪一边改了算法或者规则，两边要一起改。
 * 评估出来的提议走同一个闸门：确认卡片、留底、撤销都和别的写入一样。
 * 与后端剩下的差别：小数的舍入在恰好一半的时候可能差最后一位（Rust 与 JS 的格式化在这一点上规矩不同）；
 * 这里不校验主键、唯一约束，也不留快照文件——写不写得进去由真实应用里的数据库说了算。
 */
import { AppError, type ErrorCode } from "./error";
import type { IpcApi } from "./ipc";
import { cut, reason as cellProblem, MAX_PROBLEMS, type ImportMockTable } from "./mockImport";
import type {
  Alphabet,
  CellKind,
  ColumnRule,
  DbCell,
  GeneratePreview,
  GenerateRequest,
  Proposal,
  RowInsert,
  TableChangeset,
  WriteSource,
} from "./types";

/** 一次最多生成这么多行（与后端 `generate::MAX_ROWS` 一致）。 */
export const MAX_ROWS = 100_000;
const PREVIEW_ROWS = 5;
const MAX_SEED = 64;
const MAX_PICK = 1000;
const MAX_PICK_CHARS = 200;
const MAX_TEXT_LEN = 1000;
const MAX_DIGITS = 10;
const MAX_FIXED_CHARS = 64 * 1024;
const PROBLEM_CHARS = 120;

export interface GenerateMockDeps {
  /** 一张表此刻的样子（结构与每一行的主键）；找不到时抛 not_found。 */
  tableOf: (connectionId: string, table: string) => ImportMockTable;
  /** 一张表每一行的格：给"引用另一张表的值"取候选值。 */
  cellsOf: (connectionId: string, table: string) => DbCell[][];
  /** 走同一个闸门：网格编辑、SQL 写入与导入共用。 */
  propose: (
    connectionId: string,
    changeset: TableChangeset,
    source: WriteSource,
    unconditional: boolean,
  ) => Proposal;
}

function fail(code: ErrorCode, message: string, details?: unknown): never {
  throw new AppError(code, message, details);
}

// ---------------------------------------------------------------------------
// 随机数：xoshiro256**（与后端 generate::Rng 同一个算法）
// ---------------------------------------------------------------------------

const MASK = (1n << 64n) - 1n;
const rotl = (value: bigint, bits: number): bigint =>
  ((value << BigInt(bits)) | (value >> BigInt(64 - bits))) & MASK;

class Rng {
  private state: [bigint, bigint, bigint, bigint];

  constructor(seed: string) {
    // FNV-1a 把种子压成一个 64 位的数，再用 SplitMix64 摊开成四个状态字
    let hash = 0xcbf29ce484222325n;
    for (const byte of new TextEncoder().encode(seed)) {
      hash ^= BigInt(byte);
      hash = (hash * 0x100000001b3n) & MASK;
    }
    let extra = hash;
    const words: bigint[] = [];
    for (let index = 0; index < 4; index += 1) {
      extra = (extra + 0x9e3779b97f4a7c15n) & MASK;
      let z = extra;
      z = ((z ^ (z >> 30n)) * 0xbf58476d1ce4e5b9n) & MASK;
      z = ((z ^ (z >> 27n)) * 0x94d049bb133111ebn) & MASK;
      words.push((z ^ (z >> 31n)) & MASK);
    }
    this.state = [words[0]!, words[1]!, words[2]!, words[3]!];
  }

  next(): bigint {
    const [a, b, c, d] = this.state;
    const result = (rotl((b * 5n) & MASK, 7) * 9n) & MASK;
    const t = (b << 17n) & MASK;
    this.state = [(a ^ d ^ b) & MASK, (b ^ c ^ a) & MASK, (c ^ a ^ t) & MASK, rotl(d ^ b, 45)];
    return result;
  }

  /** `0..bound` 之间的随机数，每个取值一样可能（舍掉取模之后多出来的那一截）。`bound` 是 0 或 1 时不取数，直接是 0。 */
  below(bound: number | bigint): bigint {
    const limit = typeof bound === "bigint" ? bound : BigInt(bound);
    if (limit <= 1n) return 0n;
    const zone = MASK - (MASK % limit);
    for (;;) {
      const value = this.next();
      if (value < zone) return value % limit;
    }
  }

  /** `0.0..1.0` 之间的随机小数：与后端一样取随机数的第 62..11 位当 52 位的小数。 */
  unit(): number {
    return Number((this.next() >> 11n) & ((1n << 52n) - 1n)) / 2 ** 52;
  }

  pick<T>(items: readonly T[]): T {
    return items[Number(this.below(items.length))]!;
  }
}

// ---------------------------------------------------------------------------
// 规则
// ---------------------------------------------------------------------------

type Resolved =
  | { kind: "fixed"; value: string }
  | { kind: "sequence"; start: bigint; step: bigint }
  | { kind: "int_range"; min: bigint; max: bigint }
  | { kind: "float_range"; min: number; max: number; digits: number }
  | { kind: "text"; minLen: number; maxLen: number; alphabet: Alphabet }
  | { kind: "name" }
  | { kind: "email" }
  | { kind: "uuid" }
  | { kind: "bool"; percent: number }
  | { kind: "date"; from: number; to: number }
  | { kind: "date_time"; from: number; to: number }
  | { kind: "pick"; values: string[] };

const INT64_MIN = -9223372036854775808n;
const INT64_MAX = 9223372036854775807n;
const I128_MIN = -(2n ** 127n);
const I128_MAX = 2n ** 127n - 1n;
const DAY = 86_400_000;
const pad = (value: number, width: number): string => String(value).padStart(width, "0");
// 姓名表的次序与内容与后端完全一样：挑到哪一个靠它在表里的位置
const SURNAMES: readonly string[] =
  "王 李 张 刘 陈 杨 黄 赵 吴 周 徐 孙 马 朱 胡 郭 何 林 罗 高 郑 梁 谢 宋 唐 许 邓 冯 韩 曹 曾 彭 萧 蔡 潘 田 董 袁 于 余 叶 蒋 杜 苏 魏 程 吕 丁 沈 任".split(
    " ",
  );
const GIVEN: readonly string[] =
  "伟 芳 娜 敏 静 丽 强 磊 军 洋 勇 艳 杰 娟 涛 明 超 霞 平 刚 华 飞 鑫 波 斌 宇 浩 凯 文 欣 婷 玉 兰 梅 晨 阳 思 雨 子 轩 琪 颖 慧 佳 俊 健 宁 泽 瑞 祥 博 乐 嘉".split(
    " ",
  );
/** 示例专用的域名（RFC 2606 / RFC 6761 留给示例和测试的）：不会真的是谁的邮箱。 */
const DOMAINS = ["example.com", "example.org", "example.net", "example.test"];

const letters = "abcdefghijklmnopqrstuvwxyz";
const hexDigits = "0123456789abcdef";
/** `YYYY-MM-DD` → 从 1970-01-01 起的天数；写法不对或者不是真实存在的日期（2026-02-31）时是 null。 */
function dayOf(text: string): number | null {
  // 与 chrono 的 `%Y-%m-%d` 一样：月、日写一位也认；年份限定在 4 位（与后端同一个范围）
  const match = /^(\d{4})-(\d{1,2})-(\d{1,2})$/.exec(text.trim());
  if (!match || Number(match[1]) < 1000) return null;
  const days = Math.round(Date.UTC(Number(match[1]), Number(match[2]) - 1, Number(match[3])) / DAY);
  return dayText(days) === `${match[1]}-${pad(Number(match[2]), 2)}-${pad(Number(match[3]), 2)}`
    ? days
    : null;
}

const dayText = (days: number): string => new Date(days * DAY).toISOString().slice(0, 10);

function valueOf(rule: Resolved, row: number, rng: Rng): string {
  switch (rule.kind) {
    case "fixed":
      return rule.value;
    case "sequence":
      return (rule.start + rule.step * BigInt(row)).toString();
    case "int_range": {
      // 范围最多是整个 64 位（2^64 个值）：一个随机数铺不满这么宽，拆成高低两半各取 32 位（先后次序与后端一样）
      const span = rule.max - rule.min + 1n;
      const offset =
        span > MASK ? (rng.below(1n << 32n) << 32n) | rng.below(1n << 32n) : rng.below(span);
      return (rule.min + offset).toString();
    }
    case "float_range":
      return (rule.min + (rule.max - rule.min) * rng.unit()).toFixed(rule.digits);
    case "text": {
      const length = rule.minLen + Number(rng.below(rule.maxLen - rule.minLen + 1));
      let text = "";
      for (let index = 0; index < length; index += 1) {
        if (rule.alphabet === "letters") text += letters[Number(rng.below(26))];
        else if (rule.alphabet === "letters_digits") {
          const at = Number(rng.below(36));
          text += at < 26 ? letters[at] : String(at - 26);
        } else text += hexDigits[Number(rng.below(16))];
      }
      return text;
    }
    case "name": {
      let name = rng.pick(SURNAMES);
      const count = 1 + Number(rng.below(2));
      for (let index = 0; index < count; index += 1) name += rng.pick(GIVEN);
      return name;
    }
    case "email": {
      let local = "";
      const count = 6 + Number(rng.below(5));
      for (let index = 0; index < count; index += 1) local += letters[Number(rng.below(26))];
      return `${local}${rng.below(100)}@${rng.pick(DOMAINS)}`;
    }
    case "uuid": {
      // 16 个字节来自两个随机数（高字节在前），再按第 4 版的写法改两处
      const bytes: number[] = [];
      for (const word of [rng.next(), rng.next()]) {
        for (let shift = 56n; shift >= 0n; shift -= 8n) bytes.push(Number((word >> shift) & 0xffn));
      }
      bytes[6] = (bytes[6]! & 0x0f) | 0x40;
      bytes[8] = (bytes[8]! & 0x3f) | 0x80;
      const hex = bytes.map((byte) => byte.toString(16).padStart(2, "0")).join("");
      return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20, 32)}`;
    }
    case "bool":
      return Number(rng.below(100)) < rule.percent ? "true" : "false";
    case "date":
      return dayText(rule.from + Number(rng.below(rule.to - rule.from + 1)));
    case "date_time": {
      const hour = Number(rng.below(24));
      const minute = Number(rng.below(60));
      const second = Number(rng.below(60));
      const date = dayText(rule.from + Number(rng.below(rule.to - rule.from + 1)));
      return `${date} ${pad(hour, 2)}:${pad(minute, 2)}:${pad(second, 2)}`;
    }
    case "pick":
      return rng.pick(rule.values);
  }
}

/** 编译好的一次生成：每一列的目标下标、名字、类型和规则。 */
interface Compiled {
  rows: number;
  seed: string;
  columns: number[];
  names: string[];
  kinds: CellKind[];
  nullPercent: number[];
  rules: Resolved[];
}

const chars = (text: string): number => [...text].length;

const integer = (text: string, what: string, column: string): bigint => {
  const trimmed = text.trim();
  // 与 Rust 的 i128 解析同一个范围（再多一位就存不下了）
  if (!/^[+-]?\d{1,39}$/.test(trimmed))
    fail("validation", `「${column}」的${what}不是整数：${text}`);
  const value = BigInt(trimmed);
  if (value < I128_MIN || value > I128_MAX)
    fail("validation", `「${column}」的${what}不是整数：${text}`);
  return value;
};

/** 把一条规则编译成能出值的样子。`rows` 是这一次要生成的行数；`reference` 给出"引用"的候选值。 */
function resolve(
  column: string,
  rule: ColumnRule,
  rows: number,
  reference: (table: string, column: string) => string[],
): Resolved {
  switch (rule.kind) {
    case "skip":
      return fail("validation", `「${column}」没有选生成规则`);
    case "fixed":
      if (chars(rule.value) > MAX_FIXED_CHARS)
        fail("validation", `「${column}」的固定值太长（最多 ${MAX_FIXED_CHARS} 个字符）`);
      return { kind: "fixed", value: rule.value };
    case "sequence": {
      const start = integer(rule.start, "起点", column);
      const step = integer(rule.step, "步长", column);
      const last = start + step * BigInt(rows - 1);
      // 值以文本交给服务器，由服务器按列的类型解析：超出 64 位整数的话任何一种数据库都存不下
      if (start < INT64_MIN || start > INT64_MAX || last < INT64_MIN || last > INT64_MAX)
        fail(
          "validation",
          `「${column}」的序列超出了 64 位整数的范围（第 1 行是 ${start}，步长 ${step}，共 ${rows} 行）`,
        );
      return { kind: "sequence", start, step };
    }
    case "int_range": {
      const min = integer(rule.min, "最小值", column);
      const max = integer(rule.max, "最大值", column);
      if (min > max) fail("validation", `「${column}」的最小值 ${min} 比最大值 ${max} 大`);
      if (min < INT64_MIN || max > INT64_MAX)
        fail("validation", `「${column}」的范围超出了 64 位整数`);
      return { kind: "int_range", min, max };
    }
    case "float_range": {
      const number = (text: string, what: string): number => {
        const trimmed = text.trim();
        // 与 Rust 的 f64 解析同一套写法：普通的十进制与科学记数法（inf、NaN、十六进制都不算）
        if (!/^[+-]?(\d+(\.\d*)?|\.\d+)([eE][+-]?\d+)?$/.test(trimmed))
          fail("validation", `「${column}」的${what}不是数值：${text}`);
        const value = Number(trimmed);
        if (!Number.isFinite(value)) fail("validation", `「${column}」的${what}不是数值：${text}`);
        return value;
      };
      const min = number(rule.min, "最小值");
      const max = number(rule.max, "最大值");
      if (min > max) fail("validation", `「${column}」的最小值比最大值大`);
      if (rule.digits > MAX_DIGITS)
        fail("validation", `「${column}」的小数位数最多 ${MAX_DIGITS} 位`);
      return { kind: "float_range", min, max, digits: rule.digits };
    }
    case "text":
      if (rule.minLen === 0 || rule.maxLen < rule.minLen || rule.maxLen > MAX_TEXT_LEN)
        fail(
          "validation",
          `「${column}」的文本长度要在 1 到 ${MAX_TEXT_LEN} 之间，最短不能比最长长`,
        );
      return {
        kind: "text",
        minLen: rule.minLen,
        maxLen: rule.maxLen,
        alphabet: rule.alphabet,
      };
    case "name":
      return { kind: "name" };
    case "email":
      return { kind: "email" };
    case "uuid":
      return { kind: "uuid" };
    case "bool":
      if (rule.truePercent > 100) fail("validation", `「${column}」为真的比例要在 0 到 100 之间`);
      return { kind: "bool", percent: rule.truePercent };
    case "date":
    case "date_time": {
      const from = dayOf(rule.from);
      const to = dayOf(rule.to);
      if (from === null)
        fail("validation", `「${column}」的起始日期要写成 2026-01-31 这样的日期：${rule.from}`);
      if (to === null)
        fail("validation", `「${column}」的结束日期要写成 2026-01-31 这样的日期：${rule.to}`);
      if (from > to) fail("validation", `「${column}」的起始日期比结束日期晚`);
      return rule.kind === "date" ? { kind: "date", from, to } : { kind: "date_time", from, to };
    }
    case "pick":
      if (rule.values.length === 0 || rule.values.length > MAX_PICK)
        fail(
          "validation",
          `「${column}」要在 1 到 ${MAX_PICK} 个值里挑，现在给了 ${rule.values.length} 个`,
        );
      if (rule.values.some((value) => chars(value) > MAX_PICK_CHARS))
        fail("validation", `「${column}」里有的值超过 ${MAX_PICK_CHARS} 个字符`);
      return { kind: "pick", values: [...rule.values] };
    case "reference":
      return { kind: "pick", values: reference(rule.table, rule.column) };
  }
}

const shortName = (name: string): string => name.split(".").at(-1) ?? name;

/** 按码点比较两个字符串：逐个码点往下比，短的那个排在前面。 */
const byCodePoint = (left: string, right: string): number => {
  const a = left[Symbol.iterator]();
  const b = right[Symbol.iterator]();
  for (;;) {
    const one = a.next();
    const other = b.next();
    if (one.done || other.done) return one.done && other.done ? 0 : one.done ? -1 : 1;
    if (one.value.codePointAt(0)! !== other.value.codePointAt(0)!)
      return one.value.codePointAt(0)! < other.value.codePointAt(0)! ? -1 : 1;
  }
};

/** 先按原名找一列，再不分大小写找；不分大小写对上不止一列的不算找到。 */
function columnIndex(table: ImportMockTable, name: string): number | null {
  const exact = table.columns.findIndex((column) => column.name === name);
  if (exact !== -1) return exact;
  const folded = table.columns
    .map((column, index) => ({ column, index }))
    .filter((one) => one.column.name.toLowerCase() === name.toLowerCase());
  return folded.length === 1 ? folded[0]!.index : null;
}

/** 造出前 `limit` 行：每一格按目标列的类型校验，对不上的逐处记下来（最多 MAX_PROBLEMS 处）。 */
function generate(compiled: Compiled, limit: number, sink: (row: DbCell[]) => void): void {
  const rng = new Rng(compiled.seed);
  const problems: { row: number; column: string; value: string | null; reason: string }[] = [];
  for (let index = 0; index < limit; index += 1) {
    const row: DbCell[] = [];
    let bad = false;
    compiled.rules.forEach((rule, at) => {
      const nullPercent = compiled.nullPercent[at]!;
      const filled = nullPercent === 0 || Number(rng.below(100)) >= nullPercent;
      const text = filled ? valueOf(rule, index, rng) : null;
      const kind = compiled.kinds[at]!;
      if (text === null) {
        row.push({ kind: "null" });
        return;
      }
      const why = kind === "null" ? null : cellProblem(kind, text);
      if (why) {
        bad = true;
        if (problems.length < MAX_PROBLEMS)
          problems.push({
            row: index + 1,
            column: compiled.names[at]!,
            value: cut(text, PROBLEM_CHARS),
            reason: why,
          });
        return;
      }
      row.push({ kind, value: text });
    });
    if (bad) continue;
    sink(row);
    if (problems.length >= MAX_PROBLEMS) break;
  }
  if (problems.length > 0) {
    // 与后端 `generated_error` 同一个形状：一处时说明白是哪里，多了只说几处，逐处在 `details.problems` 里
    const one = problems[0]!;
    const message =
      problems.length === 1
        ? `生成的数据有一处对不上目标列的类型：第 ${one.row} 行的「${one.column}」${one.reason}。没有执行任何操作`
        : `生成的数据有 ${problems.length} 处对不上目标列的类型${
            problems.length >= MAX_PROBLEMS ? "（只列出了前面几处）" : ""
          }。没有执行任何操作`;
    fail("validation", message, { problems });
  }
}

/** 把规则对着目标表编译好。这里的检查都在生成之前。 */
function compile(id: string, request: GenerateRequest, deps: GenerateMockDeps): Compiled {
  if (request.rows === 0 || request.rows > MAX_ROWS)
    fail(
      "validation",
      `一次生成 1 到 ${MAX_ROWS} 行（这次是 ${request.rows} 行）：要更多请分几次生成`,
    );
  const table = deps.tableOf(id, request.table);
  if (table.kind !== "table")
    fail("validation", `只能往表里生成数据，「${shortName(request.table)}」不是表`);
  if (request.columns.length !== table.columns.length)
    fail(
      "validation",
      `规则与目标表的列对不上（规则 ${request.columns.length} 条，表有 ${table.columns.length} 列），目标表可能变了，请重新打开`,
    );
  const seed = request.seed ?? randomSeed();
  if (chars(seed) > MAX_SEED) fail("validation", `种子最多 ${MAX_SEED} 个字符`);
  const compiled: Compiled = {
    rows: request.rows,
    seed,
    columns: [],
    names: [],
    kinds: [],
    nullPercent: [],
    rules: [],
  };
  request.columns.forEach((rule, index) => {
    if (rule === null || rule.kind === "skip") return;
    const column = table.columns[index];
    if (!column) fail("validation", "要写入的列不在目标表里，目标表可能变了，请重新打开");
    if (column.generated) fail("validation", `「${column.name}」是生成列，不能直接写入`);
    if (rule.nullPercent > 100)
      fail("validation", `「${column.name}」留空的比例要在 0 到 100 之间`);
    if (rule.nullPercent > 0 && !column.nullable)
      fail("validation", `「${column.name}」不允许为空，不能留空`);
    compiled.columns.push(index);
    compiled.names.push(column.name);
    compiled.kinds.push(column.cellKind ?? "text");
    compiled.nullPercent.push(rule.nullPercent);
    compiled.rules.push(
      resolve(column.name, rule, request.rows, (target, name) => reference(id, target, name, deps)),
    );
  });
  if (compiled.columns.length === 0) fail("validation", "没有选择要生成的列");
  return compiled;
}

/** "引用另一张表的值"的候选值：那一列里现有的、不为空的值。 */
function reference(id: string, table: string, column: string, deps: GenerateMockDeps): string[] {
  const target = deps.tableOf(id, table);
  const at = columnIndex(target, column);
  if (at === null) fail("validation", `「${shortName(table)}」里没有叫「${column}」的列`);
  const values = new Set<string>();
  for (const row of deps.cellsOf(id, table)) {
    const cell = row[at];
    if (cell && cell.kind !== "null" && cell.value !== undefined) values.add(cell.value);
  }
  if (values.size === 0)
    fail(
      "validation",
      `「${shortName(table)}」的「${target.columns[at]!.name}」里一个值都没有，没法引用`,
    );
  // 排好序：候选值的次序决定同一个种子挑到哪一个，不能跟着表里行的次序变。
  // 按码点排，与后端（按 UTF-8 的字节序）一致——JS 默认的 sort 按 UTF-16 码元，基本平面之外的字符会排错
  return [...values].sort(byCodePoint);
}

/** 随机种子：与后端不带种子时给的一样，32 位十六进制。 */
function randomSeed(): string {
  const bytes = new Uint8Array(16);
  crypto.getRandomValues(bytes);
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

export function createGenerateMock(
  deps: GenerateMockDeps,
): Pick<IpcApi, "generatePreview" | "generatePropose"> {
  return {
    generatePreview: async (id, request): Promise<GeneratePreview> => {
      await new Promise((resolve) => setTimeout(resolve, 150));
      const compiled = compile(id, request, deps);
      const sample: (string | null)[][] = [];
      generate(compiled, Math.min(PREVIEW_ROWS, request.rows), (row) =>
        sample.push(row.map((cell) => (cell.kind === "null" ? null : (cell.value ?? null)))),
      );
      return { seed: compiled.seed, columns: compiled.names, sample };
    },

    generatePropose: async (id, request): Promise<Proposal> => {
      await new Promise((resolve) => setTimeout(resolve, 200));
      const compiled = compile(id, request, deps);
      const table = deps.tableOf(id, request.table);
      const inserts: RowInsert[] = [];
      generate(compiled, request.rows, (row) =>
        inserts.push({
          values: row.map((cell, at) => ({ column: compiled.names[at]!, value: cell })),
        }),
      );
      // 没有规则的列留给数据库（自增、默认值、生成列）
      const deletes =
        request.mode === "replace" ? table.rows.map((row) => ({ key: [...row.key] })) : [];
      // "先清空再写入"动到表里的每一行：与无条件的 DELETE 一样按高风险处理（要输入表名）
      return deps.propose(
        id,
        { table: request.table, updates: [], inserts, deletes },
        "generate",
        deletes.length > 0,
      );
    },
  };
}
