/**
 * 浏览器预览模式下导入的替身。
 *
 * 预览里没有"打开"对话框：选到的永远是内置的一个示例文件。其余照后端的规矩来：
 * 解析（引号、字段里的换行、NULL 与空字符串分开）、按目标列的类型逐格校验、对不上的逐处列出；
 * 评估出来的提议走同一个闸门——确认卡片、留底、撤销都和别的写入一样。
 */
import { AppError, type ErrorCode } from "./error";
import type { IpcApi } from "./ipc";
import type {
  CellKind,
  DbCell,
  ImportFile,
  ImportFormat,
  ImportOptions,
  ImportPreview,
  ImportProblem,
  Proposal,
  RowInsert,
  TableChangeset,
  TableColumn,
  WriteSource,
} from "./types";

const SAMPLE_PATH = "/Users/demo/Desktop/customers-2026.csv";
const SAMPLE_NAME = "customers-2026.csv";
/** 引号里的引号、逗号、换行；不带引号的空字段（NULL）与 `""`（空字符串）都有。 */
const SAMPLE_TEXT = [
  "id,name,email,score,note",
  '101,林小满,lin@example.com,88.5,"喜欢 ""简洁"" 的界面"',
  '102,周远,,92,""',
  "103,陈默,chen@example.com,,",
  '104,黄莺,huang@example.com,70,"第二行',
  '备注"',
  "",
].join("\n");

/** 与后端同样的上限：预览 20 行，一次最多列出 20 处问题。 */
const PREVIEW_ROWS = 20;
const PREVIEW_CHARS = 200;
export const MAX_PROBLEMS = 20;

export interface ImportMockTable {
  kind: "table" | "view";
  name: string;
  columns: (TableColumn & { cellKind?: CellKind })[];
  rows: { key: DbCell[] }[];
}

export interface ImportMockDeps {
  /** 目标表此刻的样子；找不到时抛 not_found。 */
  tableOf: (connectionId: string, table: string) => ImportMockTable;
  /** 走同一个闸门：网格编辑、SQL 写入与导入共用。 */
  propose: (
    connectionId: string,
    changeset: TableChangeset,
    source: WriteSource,
    unconditional: boolean,
  ) => Proposal;
}

interface Field {
  text: string;
  quoted: boolean;
}

interface Parsed {
  format: ImportFormat;
  delimiter: string | null;
  columns: string[];
  /** 每一行与 `columns` 对齐；null 是 NULL。 */
  rows: (string | null)[][];
}

const CANDIDATES = [",", "\t", ";", "|"] as const;

/** 按第一行判断分隔符：引号里的不算，出现次数相同时取排在前的。 */
function detectDelimiter(line: string): string {
  const counts = new Map<string, number>(CANDIDATES.map((one) => [one, 0]));
  let quoted = false;
  for (const char of line) {
    if (char === '"') quoted = !quoted;
    else if (!quoted && counts.has(char)) counts.set(char, (counts.get(char) ?? 0) + 1);
  }
  return CANDIDATES.reduce((best, one) =>
    (counts.get(one) ?? 0) > (counts.get(best) ?? 0) ? one : best,
  );
}

/** RFC 4180：字段可以用双引号包起来，里面的引号写成两个、可以带换行。 */
function parseCsv(text: string, delimiter: string): Field[][] {
  const records: Field[][] = [];
  let fields: Field[] = [];
  let field: Field = { text: "", quoted: false };
  let state: "start" | "plain" | "quoted" | "closed" = "start";
  const endField = (): void => {
    fields.push(field);
    field = { text: "", quoted: false };
  };
  const endRecord = (): void => {
    endField();
    records.push(fields);
    fields = [];
    state = "start";
  };
  for (let index = 0; index < text.length; index += 1) {
    const char = text[index] ?? "";
    // `\r\n` 是一个换行；引号里原样留着
    const crlf = char === "\r" && text[index + 1] === "\n";
    const newline = char === "\n" || crlf;
    if (crlf) index += 1;
    switch (state) {
      case "start":
        if (char === '"') {
          state = "quoted";
          field.quoted = true;
        } else if (char === delimiter) endField();
        else if (newline) endRecord();
        else {
          field.text += char;
          state = "plain";
        }
        break;
      case "plain":
      case "closed":
        if (char === '"' && state === "closed") {
          field.text += '"';
          state = "quoted";
        } else if (char === delimiter) {
          endField();
          state = "start";
        } else if (newline) endRecord();
        else {
          field.text += char;
          state = "plain";
        }
        break;
      case "quoted":
        if (char === '"') state = "closed";
        else field.text += crlf ? "\r\n" : char;
        break;
    }
  }
  if (state === "quoted") {
    fail("validation", "读不了这个文件：有字段的引号没有闭合");
  }
  if (state !== "start" || fields.length > 0 || field.text !== "" || field.quoted) endRecord();
  return records;
}

function fail(code: ErrorCode, message: string, details?: unknown): never {
  throw new AppError(code, message, details);
}

const isBlank = (record: Field[]): boolean =>
  record.length === 1 && !record[0]!.quoted && record[0]!.text === "";

/** 分隔符选项，与后端同一个规矩：只去掉首尾的空格（制表符本身可能就是分隔符）；没给就按第一行判断；
 * 给了就必须是一个字符，不能是引号或换行。 */
function delimiterOf(option: string | null): string {
  if (option === null) return detectDelimiter(SAMPLE_TEXT);
  const trimmed = option.replace(/^ +/, "").replace(/ +$/, "");
  if (!trimmed) return detectDelimiter(SAMPLE_TEXT);
  if ([...trimmed].length !== 1) fail("validation", "分隔符只能是一个字符");
  if (trimmed === '"' || trimmed === "\n" || trimmed === "\r") {
    fail("validation", "分隔符不能是引号或换行");
  }
  return trimmed;
}

/** 读内置的示例文件。 */
function parseSample(options: ImportOptions): Parsed {
  const delimiter = delimiterOf(options.delimiter);
  const records = parseCsv(SAMPLE_TEXT, delimiter).filter((record) => !isBlank(record));
  const header = options.header ? records.shift() : undefined;
  if (!records.length && !header) fail("validation", "文件是空的");
  const width = header?.length ?? records[0]?.length ?? 0;
  const columns = header
    ? header.map((one, index) => one.text.trim() || `column${index + 1}`)
    : Array.from({ length: width }, (_, index) => `column${index + 1}`);
  const rows = records.map((record) =>
    columns.map((_, index) => {
      const one = record[index];
      if (!one) return null;
      return one.text === "" && (options.emptyIsNull || !one.quoted) ? null : one.text;
    }),
  );
  return { format: "csv", delimiter, columns, rows };
}

const INT64_MIN = -9223372036854775808n;
const INT64_MAX = 9223372036854775807n;
const UINT64_MAX = 18446744073709551615n;

/** 一个文本值按目标列的类型校验；对不上时说明原因（与后端 `DbCell::to_value` 同一套规则和说辞）。 */
export function reason(kind: CellKind, text: string): string | null {
  const trimmed = text.trim();
  switch (kind) {
    case "int": {
      if (!/^[+-]?\d+$/.test(text)) return "不是合法的 64 位整数";
      const value = BigInt(text);
      return value >= INT64_MIN && value <= INT64_MAX ? null : "超出了 64 位整数的范围";
    }
    case "uint": {
      if (!/^\+?\d+$/.test(text)) return "不是合法的无符号 64 位整数";
      return BigInt(text) <= UINT64_MAX ? null : "超出了 64 位整数的范围";
    }
    case "float":
      return trimmed !== "" && Number.isFinite(Number(trimmed)) ? null : "不是合法的数值";
    case "numeric":
      // `123`、`-1.5`、`.25`、`1e-8`，以及 PostgreSQL 数值类型支持的 NaN、Infinity
      return /^(NaN|Infinity|-Infinity|[+-]?(\d+(\.\d*)?|\.\d+)([eE][+-]?\d+)?)$/.test(trimmed)
        ? null
        : "不是合法的十进制数";
    case "bool":
      return /^(t|f|true|false|1|0|y|n|yes|no)$/i.test(text)
        ? null
        : "不是合法的布尔值（可写 true / false）";
    case "json":
      try {
        JSON.parse(text);
        return null;
      } catch {
        return "不是合法的 JSON";
      }
    case "date":
      return /^\d{4}-\d{2}-\d{2}$/.test(text) ? null : "日期应写成 2026-12-31 这样的形式";
    case "time":
      return /^\d{1,2}:\d{2}(:\d{2}(\.\d+)?)?$/.test(text)
        ? null
        : "时间应写成 12:34:56 这样的形式";
    case "datetime":
      return /^\d{4}-\d{2}-\d{2}[ T]\d{1,2}:\d{2}(:\d{2}(\.\d+)?)?$/.test(text)
        ? null
        : "日期时间应写成 2026-12-31 23:59:59 这样的形式";
    case "bytes":
      return /^([0-9a-f]{2})*$/i.test(text) ? null : "不是合法的十六进制";
    case "uuid": {
      // 与后端 `normalize_uuid` 同一个写法：32 位十六进制，或者带连字符的 36 位
      const trimmed = text.trim();
      const hex =
        trimmed.length === 36 && [8, 13, 18, 23].every((at) => trimmed[at] === "-")
          ? trimmed.replace(/-/g, "")
          : trimmed.length === 32
            ? trimmed
            : null;
      return hex !== null && /^[0-9a-f]+$/i.test(hex) ? null : "不是合法的 UUID";
    }
    default:
      return null;
  }
}

export const cut = (text: string, limit: number): string => {
  const chars = [...text];
  return chars.length > limit ? `${chars.slice(0, limit).join("")}…` : text;
};

const shortName = (name: string): string => name.split(".").at(-1) ?? name;

/** 问题列表合成一个错误，与后端 `problems_error` 同一个形状（`details.problems`）。 */
function problemsError(problems: ImportProblem[]): never {
  const described = problems.map((one) =>
    one.column
      ? `第 ${one.row} 行的「${one.column}」${one.reason}`
      : `第 ${one.row} 行：${one.reason}`,
  );
  const message =
    problems.length === 1
      ? `文件里有一处对不上：${described[0]}。没有执行任何操作`
      : `文件里有 ${problems.length} 处对不上${
          problems.length >= MAX_PROBLEMS ? "（只列出了前面几处）" : ""
        }。没有执行任何操作`;
  return fail("validation", message, { problems });
}

export function createImportMock(
  deps: ImportMockDeps,
): Pick<IpcApi, "pickImportFile" | "importPreview" | "importPropose"> {
  return {
    // 预览里没有"打开"对话框：一律给内置的示例文件
    pickImportFile: async (): Promise<ImportFile | null> => ({
      path: SAMPLE_PATH,
      name: SAMPLE_NAME,
      bytes: new TextEncoder().encode(SAMPLE_TEXT).length,
    }),

    importPreview: async ({ options }): Promise<ImportPreview> => {
      const parsed = parseSample(options);
      return {
        name: SAMPLE_NAME,
        bytes: new TextEncoder().encode(SAMPLE_TEXT).length,
        format: parsed.format,
        delimiter: parsed.delimiter,
        columns: parsed.columns,
        sample: parsed.rows
          .slice(0, PREVIEW_ROWS)
          .map((row) => row.map((value) => (value === null ? null : cut(value, PREVIEW_CHARS)))),
      };
    },

    importPropose: async (id, request): Promise<Proposal> => {
      const table = deps.tableOf(id, request.table);
      if (table.kind !== "table") {
        fail("validation", `只能往表里导入数据，「${shortName(request.table)}」不是表`);
      }
      const parsed = parseSample(request.options);
      if (request.mapping.length !== parsed.columns.length) {
        fail(
          "validation",
          `文件里的列与预览时不一样（预览时 ${request.mapping.length} 列，现在 ${parsed.columns.length} 列），请重新预览`,
        );
      }
      // 每一个文件列对应的目标列；不导入的列是 null
      const used: number[] = [];
      const targets: (number | null)[] = request.mapping.map((entry, index) => {
        const name = parsed.columns[index] ?? "";
        if (entry.from !== name) {
          fail(
            "validation",
            `文件在预览之后被改过（第 ${index + 1} 列预览时叫「${entry.from}」，现在是「${name}」），请重新预览`,
          );
        }
        if (entry.to === null) return null;
        const column = table.columns[entry.to];
        if (!column) fail("validation", "要写入的列不在目标表里，目标表可能变了，请重新预览");
        if (column.generated) fail("validation", `「${column.name}」是生成列，不能直接写入`);
        if (used.includes(entry.to)) {
          fail("validation", `「${column.name}」在要写入的列里出现了两次`);
        }
        used.push(entry.to);
        return entry.to;
      });
      if (!targets.some((target) => target !== null)) {
        fail("validation", "没有选择要导入的列");
      }
      const inserts: RowInsert[] = [];
      const problems: ImportProblem[] = [];
      for (const [rowIndex, row] of parsed.rows.entries()) {
        if (problems.length >= MAX_PROBLEMS) break;
        const values: RowInsert["values"] = [];
        let bad = false;
        targets.forEach((target, index) => {
          if (target === null) return;
          const column = table.columns[target]!;
          const kind = column.cellKind ?? "text";
          const text = row[index];
          if (text === null || text === undefined) {
            values.push({ column: column.name, value: { kind: "null" } });
            return;
          }
          const why = kind === "null" ? null : reason(kind, text);
          if (why) {
            bad = true;
            problems.push({
              // 列名那一行算第 1 行
              row: (request.options.header ? 2 : 1) + rowIndex,
              column: column.name,
              value: cut(text, 120),
              reason: why,
            });
            return;
          }
          values.push({ column: column.name, value: { kind, value: text } });
        });
        if (!bad) inserts.push({ values });
      }
      if (problems.length > 0) problemsError(problems);
      if (inserts.length === 0) {
        fail("validation", "没有可以写入的行：数据是空的，或者每一行都对应不上要导入的列");
      }
      const deletes =
        request.mode === "replace" ? table.rows.map((row) => ({ key: [...row.key] })) : [];
      // "先清空再导入"动到表里的每一行：与无条件的 DELETE 一样按高风险处理（要输入表名）
      return deps.propose(
        id,
        { table: request.table, updates: [], inserts, deletes },
        "import",
        deletes.length > 0,
      );
    },
  };
}
