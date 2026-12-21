import { AppError } from "./error";
import {
  isSqlKind,
  type ConnectionConfig,
  type DbCell,
  type ExportFormat,
  type ExportReport,
  type ExportRequest,
  type RawRows,
  type TableExportRequest,
} from "./types";

/**
 * 导出向导补充（XLSX / NDJSON / 整表流式导出）的浏览器预览替身与共享校验规则。
 * 与 Rust `src-tauri/src/editor/export.rs` 和 `xlsx.rs` 同口径，由 `scripts/check-mock-parity.mjs` 逐字对账。
 */

const MAX_XLSX_CELL_UTF16 = 32_767;
const MAX_XLSX_COLS = 16_384;
const MAX_SHEET_NAME_UTF16 = 31;
const MAX_TABLE_CHARS = 255;
/** IEEE 754 `f64::MIN_POSITIVE`：低于此值的非零子正规小数会被 Excel 丢尾数或刷成 0。 */
const F64_MIN_POSITIVE = 2.2250738585072014e-308;
const MIN_I64 = -9223372036854775808n;
const MAX_U64 = 18446744073709551615n;

const isControlCode = (code: number): boolean => code < 0x20 || (code >= 0x7f && code <= 0x9f);

const hasControl = (text: string): boolean => {
  for (let i = 0; i < text.length; i++) {
    if (isControlCode(text.charCodeAt(i))) return true;
  }
  return false;
};

export function parseExportDelimiter(raw?: string | null): string {
  if (!raw || raw === ",") return ",";
  if (raw === "\t" || raw === "tab" || raw === "TAB") return "\t";
  if (raw === ";") return ";";
  if (raw === "|") return "|";
  throw new AppError(
    "validation",
    `不支持的 CSV 分隔符「${raw}」，仅支持逗号（,）、制表符（Tab）、分号（;）或竖线（|）`,
  );
}

export function resolveSelectedColumns(
  available: string[],
  requested: string[],
): { names: string[]; indices: number[] } {
  if (requested.length === 0) {
    return { names: [...available], indices: available.map((_, i) => i) };
  }
  const lookup = new Map<string, number>();
  available.forEach((name, idx) => lookup.set(name, idx));
  const seen = new Set<string>();
  const names: string[] = [];
  const indices: number[] = [];
  for (const col of requested) {
    if (seen.has(col)) {
      throw new AppError("validation", `导出列清单里重复选择了列「${col}」`);
    }
    const idx = lookup.get(col);
    if (idx === undefined) {
      throw new AppError("validation", `表中不存在要导出的列「${col}」`);
    }
    seen.add(col);
    names.push(col);
    indices.push(idx);
  }
  return { names, indices };
}

export function sanitizeSheetName(raw: string): string {
  let filtered = "";
  for (const ch of raw) {
    const code = ch.charCodeAt(0);
    if (isControlCode(code) || code === 0xfffe || code === 0xffff || ":\\/?*[]".includes(ch)) {
      continue;
    }
    filtered += ch;
  }
  const trimmed = filtered.replace(/^[\s']+|[\s']+$/g, "");
  let out = "";
  let utf16 = 0;
  for (const ch of trimmed) {
    const len = ch.length;
    if (utf16 + len > MAX_SHEET_NAME_UTF16) break;
    out += ch;
    utf16 += len;
  }
  const cleaned = out.replace(/^[\s']+|[\s']+$/g, "");
  if (!cleaned || cleaned.toLowerCase() === "history") return "Sheet1";
  return cleaned;
}

export function looksLikeNumber(text: string): boolean {
  return /^-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?$/.test(text);
}

export function fitsExcelNumber(text: string): boolean {
  if (!looksLikeNumber(text)) return false;
  const val = Number(text);
  if (!Number.isFinite(val)) return false;
  const body = text.startsWith("-") ? text.slice(1) : text;
  const parts = body.split(/[eE]/);
  const mantissa = parts[0] ?? body;
  const hasExp = parts.length > 1;
  const hasDot = mantissa.includes(".");
  const digits = mantissa.replace(".", "");
  const strippedLeading = digits.replace(/^0+/, "");
  if (!strippedLeading) return !hasExp;
  if (val === 0 || Math.abs(val) < F64_MIN_POSITIVE) return false;
  const significant = hasDot ? strippedLeading.replace(/0+$/, "") : strippedLeading;
  return significant.length <= 15;
}

export function csvFieldWith(value: string | undefined, delimiter: string): string {
  if (value === undefined) return "";
  if (value === "") return '""';
  if (
    value.includes(delimiter) ||
    value.includes('"') ||
    value.includes("\n") ||
    value.includes("\r")
  ) {
    return `"${value.replaceAll('"', '""')}"`;
  }
  return value;
}

function checkExportTarget(path: string, config?: ConnectionConfig): string {
  const trimmed = path.trim();
  if (!trimmed) throw new AppError("validation", "请选择保存位置");
  if (hasControl(trimmed)) throw new AppError("validation", "保存位置不能包含换行或控制字符");
  if (!trimmed.startsWith("/")) throw new AppError("validation", "保存位置需要是绝对路径");
  if (trimmed.endsWith("/") || trimmed.endsWith("\\")) {
    throw new AppError("validation", "保存位置不像一个文件");
  }
  if (config?.kind === "sqlite") {
    const lo = trimmed.toLowerCase();
    const ls = config.path.toLowerCase();
    if (lo === ls || lo === `${ls}-wal` || lo === `${ls}-shm` || lo === `${ls}-journal`) {
      throw new AppError(
        "validation",
        "导出文件不能覆盖源 SQLite 数据库文件自身（或其 WAL / SHM / Journal 文件），请换一个文件名",
      );
    }
  }
  return trimmed;
}

function isInt64OrU64(text: string): boolean {
  if (!looksLikeNumber(text) || text.includes(".") || /[eE]/.test(text)) return false;
  try {
    const v = BigInt(text);
    return v >= MIN_I64 && v <= MAX_U64;
  } catch {
    return false;
  }
}

function jsonCellText(cell: DbCell | undefined): string {
  if (!cell || cell.kind === "null" || cell.value === undefined) return "null";
  const text = cell.value;
  if (cell.kind === "int" || cell.kind === "uint") {
    return isInt64OrU64(text) ? text : JSON.stringify(text);
  }
  if (cell.kind === "float" || cell.kind === "numeric") {
    return looksLikeNumber(text) ? text : JSON.stringify(text);
  }
  if (cell.kind === "bool") {
    const low = text.toLowerCase();
    if (["t", "true", "1", "y", "yes"].includes(low)) return "true";
    if (["f", "false", "0", "n", "no"].includes(low)) return "false";
    return JSON.stringify(text);
  }
  if (cell.kind === "json") {
    try {
      JSON.parse(text);
      return text;
    } catch {
      return JSON.stringify(text);
    }
  }
  return JSON.stringify(text);
}

function jsonObjectLine(columns: string[], row: DbCell[]): string {
  return `{${columns
    .map((name, i) => `${JSON.stringify(name)}:${jsonCellText(row[i])}`)
    .join(",")}}`;
}

function quoteIdent(dialect: "sqlite" | "mysql" | "postgres" | "mssql", name: string): string {
  if (dialect === "mysql") return `\`${name.replaceAll("`", "``")}\``;
  if (dialect === "mssql") return `[${name.replaceAll("]", "]]")}]`;
  return `"${name.replaceAll('"', '""')}"`;
}

function quoteSqlTable(
  dialect: "sqlite" | "mysql" | "postgres" | "mssql",
  rawTable: string | null | undefined,
  singleSqliteIdent: boolean,
): string {
  const tbl = rawTable?.trim() ?? "";
  if (!tbl) throw new AppError("validation", "导出成 SQL 需要写明表名");
  if ([...tbl].length > MAX_TABLE_CHARS) {
    throw new AppError("validation", `表名最多 ${MAX_TABLE_CHARS} 个字符`);
  }
  if (hasControl(tbl)) {
    throw new AppError("validation", "表名不能包含换行或控制字符");
  }
  if (singleSqliteIdent && dialect === "sqlite") {
    return quoteIdent("sqlite", tbl);
  }
  const parts = tbl.split(".").map((p) => p.trim());
  if (parts.length > 2 || parts.some((p) => p.length === 0)) {
    throw new AppError(
      "validation",
      "表名格式不合法（允许「表名」或「库/模式.表名」，且各段不能为空）",
    );
  }
  return parts.map((p) => quoteIdent(dialect, p)).join(".");
}

function sqlStringLiteral(
  text: string,
  dialect: "sqlite" | "mysql" | "postgres" | "mssql",
): string {
  if (dialect === "mysql") return `'${text.replaceAll("\\", "\\\\").replaceAll("'", "''")}'`;
  if (dialect === "mssql") return `N'${text.replaceAll("'", "''")}'`;
  return `'${text.replaceAll("'", "''")}'`;
}

function sqlLiteral(
  cell: DbCell | undefined,
  dialect: "sqlite" | "mysql" | "postgres" | "mssql",
): string {
  if (!cell || cell.kind === "null" || cell.value === undefined) return "NULL";
  const text = cell.value;
  if (cell.kind === "int" || cell.kind === "uint") {
    return isInt64OrU64(text) ? text : sqlStringLiteral(text, dialect);
  }
  if (cell.kind === "float" || cell.kind === "numeric") {
    return looksLikeNumber(text) ? text : sqlStringLiteral(text, dialect);
  }
  if (cell.kind === "bool") {
    const truthy = ["t", "true", "1", "y", "yes"].includes(text.toLowerCase());
    return dialect === "postgres" ? (truthy ? "TRUE" : "FALSE") : truthy ? "1" : "0";
  }
  if (cell.kind === "bytes") {
    if (text.length % 2 === 0 && /^[0-9a-fA-F]*$/.test(text)) {
      return dialect === "postgres"
        ? `'\\x${text.toLowerCase()}'::bytea`
        : dialect === "mssql"
          ? `0x${text.toLowerCase()}`
          : `X'${text.toLowerCase()}'`;
    }
    return sqlStringLiteral(text, dialect);
  }
  return sqlStringLiteral(text, dialect);
}

export function renderMockExport(
  format: ExportFormat,
  columns: string[],
  rows: DbCell[][],
  opts: {
    dialect: "sqlite" | "mysql" | "postgres" | "mssql";
    table?: string | null;
    includeHeader: boolean;
    delimiter: string;
    singleSqliteIdent?: boolean;
  },
): { bytes: number; text?: string; warnings: string[] } {
  const warnings: string[] = [];
  if (format === "xlsx") {
    if (columns.length > MAX_XLSX_COLS) {
      throw new AppError(
        "validation",
        `XLSX 最多支持 ${MAX_XLSX_COLS} 列，当前共 ${columns.length} 列；请改用 CSV / JSON / NDJSON`,
      );
    }
    let truncated = 0;
    let est = 2048;
    if (opts.includeHeader) {
      for (const col of columns) {
        if (col.length > MAX_XLSX_CELL_UTF16) truncated += 1;
      }
    }
    for (const row of rows) {
      for (const cell of row) {
        if (cell.kind !== "null" && cell.value !== undefined) {
          est += cell.value.length + 12;
          if (cell.value.length > MAX_XLSX_CELL_UTF16) truncated += 1;
        }
      }
    }
    if (truncated > 0) {
      warnings.push(
        `有 ${truncated} 个单元格超过 Excel 单个单元格 ${MAX_XLSX_CELL_UTF16} 字符上限，已截断以免工作簿损坏；如需完整原文请改用 CSV / JSON / NDJSON`,
      );
    }
    return { bytes: est, warnings };
  }
  if (format === "csv") {
    const lines: string[] = [];
    if (opts.includeHeader) {
      lines.push(columns.map((c) => csvFieldWith(c, opts.delimiter)).join(opts.delimiter));
    }
    for (const row of rows) {
      lines.push(row.map((cell) => csvFieldWith(cell.value, opts.delimiter)).join(opts.delimiter));
    }
    const text = lines.length > 0 ? `${lines.join("\n")}\n` : "";
    return { bytes: new TextEncoder().encode(text).length, text, warnings };
  }
  if (format === "json") {
    const body = rows.map((row) => jsonObjectLine(columns, row)).join(",\n");
    const text = rows.length > 0 ? `[\n${body}\n]\n` : "[\n]\n";
    return { bytes: new TextEncoder().encode(text).length, text, warnings };
  }
  if (format === "ndjson") {
    const text =
      rows.length > 0 ? `${rows.map((row) => jsonObjectLine(columns, row)).join("\n")}\n` : "";
    return { bytes: new TextEncoder().encode(text).length, text, warnings };
  }
  // sql
  const quotedTable = quoteSqlTable(opts.dialect, opts.table, Boolean(opts.singleSqliteIdent));
  const prefix = `INSERT INTO ${quotedTable} (${columns.map((c) => quoteIdent(opts.dialect, c)).join(", ")}) VALUES `;
  const lines = [`-- 由 DBHarbor 导出：${rows.length} 行，${columns.length} 列`];
  for (const row of rows) {
    lines.push(`${prefix}(${row.map((c) => sqlLiteral(c, opts.dialect)).join(", ")});`);
  }
  const text = `${lines.join("\n")}\n`;
  return { bytes: new TextEncoder().encode(text).length, text, warnings };
}

export function mockEditorExport(
  request: ExportRequest,
  rows: RawRows,
  config?: ConnectionConfig,
): ExportReport {
  const path = checkExportTarget(request.path, config);
  const delimiter = parseExportDelimiter(request.delimiter);
  const dialect = config && isSqlKind(config.kind) ? config.kind : "sqlite";
  const columns = rows.columns.map((c) => c.name);
  const res = renderMockExport(request.format, columns, rows.rows, {
    dialect,
    table: request.table,
    includeHeader: request.includeHeader ?? true,
    delimiter,
    singleSqliteIdent: false,
  });
  return {
    path,
    rows: rows.rows.length,
    columns: columns.length,
    bytes: res.bytes,
    ...(res.warnings.length > 0 ? { warnings: res.warnings } : {}),
  };
}

export function mockTableExport(
  request: TableExportRequest,
  config: ConnectionConfig,
  allColumns: string[],
  allRows: DbCell[][],
): ExportReport {
  const path = checkExportTarget(request.path, config);
  const delimiter = parseExportDelimiter(request.delimiter);
  const { names, indices } = resolveSelectedColumns(allColumns, request.columns);
  const projected = allRows.map((row) => indices.map((i) => row[i] ?? { kind: "null" as const }));
  if (!isSqlKind(config.kind)) {
    throw new AppError("validation", "整表导出仅支持 SQL 数据源");
  }
  const res = renderMockExport(request.format, names, projected, {
    dialect: config.kind,
    table: request.table,
    includeHeader: request.includeHeader ?? true,
    delimiter,
    singleSqliteIdent: true,
  });
  return {
    path,
    rows: projected.length,
    columns: names.length,
    bytes: res.bytes,
    ...(res.warnings.length > 0 ? { warnings: res.warnings } : {}),
  };
}
