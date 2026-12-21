/**
 * 浏览器预览模式下的后端替身。
 *
 * 数据形状与真实后端一致（类型由 IpcApi 约束），行为也尽量贴近后端的规则：
 * 查询的排序 / 筛选 / 分页、网格编辑的提议与确认（等级、留底、撤销、回收站、变更历史）、
 * 只读连接的拒绝、校验失败的错误码。除了 SQLite 示例库，还带 MySQL、PostgreSQL 各一个预览库，
 * 用来看服务型类型（JSON、数组、精确小数、时间……）的显示和编辑。
 * 数据只存在内存里，刷新页面即复位。
 */
import { AppError, type ErrorCode } from "./error";
import type { IpcApi } from "./ipc";
import { parseSql, splitSql, type MockSelect, type MockStatement } from "./mockSql";
import { createChatMock } from "./mockChat";
import { createCopyMock } from "./mockCopy";
import { createErMock } from "./mockEr";
import { createImportMock } from "./mockImport";
import { createAlterMock } from "./mockAlter";
import { createBackupMock } from "./mockBackup";
import { mockEditorExport, mockTableExport } from "./mockExport";
import { createGenerateMock } from "./mockGenerate";
import { createObjectsMock } from "./mockObjects";
import { checkMongoDbName, createMongoMock } from "./mockMongo";
import { createRedisMock } from "./mockRedis";
import { createSchemaMock } from "./mockSchema";
import { createProviderMock } from "./mockProviders";
import { DEFAULT_SAFETY_THRESHOLDS } from "@/features/settings/defaults";
import { thresholdsProblem } from "@/features/settings/thresholds";
import { currentTranslation as t } from "./useTranslate";
import { APP_VERSION } from "./version";
import type {
  CellKind,
  ChangeRecord,
  ColumnMeta,
  ConnectionConfig,
  ConnectionInput,
  ConnectionSafetyThresholds,
  ConnectionStatus,
  MetadataPreview,
  DbCell,
  DbObject,
  EditorDraft,
  ExecutionReport,
  Favorite,
  ForeignKey,
  GridRow,
  HistoryEntry,
  ImageSet,
  PageCursor,
  Proposal,
  RawColumn,
  RawRows,
  RecycleEntry,
  ResultSet,
  RowRecord,
  SafetyThresholds,
  SafetyThresholdsOverride,
  SchemaEntry,
  ServerKind,
  Snippet,
  SshHop,
  StatementKind,
  StorageReport,
  StorageUsage,
  TableColumn,
  TableChangeset,
  TableIndex,
  TableQuery,
  TableStructure,
  TestReport,
  WriteSource,
} from "./types";

/** 与后端 MAX_PAGE_SIZE 保持一致。 */
const MAX_PAGE_SIZE = 2000;

const DEMO_PATH = "/Users/demo/Documents/demo.db";
const MOCK_ENGINES: Readonly<Record<"sqlite" | ServerKind, string>> = {
  sqlite: "SQLite",
  mysql: "MySQL 8.0",
  postgres: "PostgreSQL 16",
  mssql: "SQL Server 2022",
  redis: "Redis 7.2",
  mongo: "MongoDB 7.0",
};

type Dialect = "sqlite" | "mysql" | "postgres" | "mssql";

function fail(code: ErrorCode, message: string): never {
  throw new AppError(code, message);
}

/** 模拟一点网络延迟，让加载状态能被看到。 */
function delay(ms = 60): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/** 标识符的引用形式，与 Rust 端 `Dialect::quote_ident` 一致：MySQL 反引号、SQL Server 方括号、其余双引号。 */
function quoteIdent(dialect: Dialect, name: string): string {
  if (dialect === "mysql") return `\`${name.replaceAll("`", "``")}\``;
  if (dialect === "mssql") return `[${name.replaceAll("]", "]]")}]`;
  return `"${name.replaceAll('"', '""')}"`;
}

/** 表名可能带着库或模式（`shop.users`、`dbo.employees`），每一段分别引用。 */
function quoteTable(dialect: Dialect, name: string): string {
  return name
    .split(".")
    .map((part) => quoteIdent(dialect, part))
    .join(".");
}

/** `a` 等于 `b`，且两个 NULL 也算相等。 */
function nullSafeEq(dialect: Dialect, a: string, b: string): string {
  if (dialect === "sqlite") return `${a} IS ${b}`;
  if (dialect === "mysql") return `${a} <=> ${b}`;
  if (dialect === "mssql") return `EXISTS (SELECT ${a} INTERSECT SELECT ${b})`;
  return `${a} IS NOT DISTINCT FROM ${b}`;
}

/** 占位符：SQLite 与 MySQL 用 `?`，PostgreSQL 用 `$1`，SQL Server 用 `@P1`。 */
const placeholder = (dialect: Dialect, index: number): string =>
  dialect === "postgres" ? `$${index + 1}` : dialect === "mssql" ? `@P${index + 1}` : "?";

/** 构造单元格的简写。 */
const c = {
  null: (): DbCell => ({ kind: "null" }),
  int: (value: number | string): DbCell => ({ kind: "int", value: String(value) }),
  uint: (value: number | string): DbCell => ({ kind: "uint", value: String(value) }),
  float: (value: number): DbCell => ({ kind: "float", value: String(value) }),
  numeric: (value: string): DbCell => ({ kind: "numeric", value }),
  bool: (value: boolean): DbCell => ({ kind: "bool", value: String(value) }),
  text: (value: string): DbCell => ({ kind: "text", value }),
  bytes: (hex: string): DbCell => ({ kind: "bytes", value: hex }),
  json: (value: string): DbCell => ({ kind: "json", value }),
  array: (value: string): DbCell => ({ kind: "array", value }),
  datetime: (value: string): DbCell => ({ kind: "datetime", value }),
};

/** 与 Rust 端 `DbValue::to_sql_literal` 相同的字面量渲染规则（只给预览看）。 */
function literal(dialect: Dialect, cell: DbCell): string {
  const string = (text: string) =>
    dialect === "mysql"
      ? `'${text.replaceAll("\\", "\\\\").replaceAll("'", "''")}'`
      : dialect === "mssql"
        ? `N'${text.replaceAll("'", "''")}'`
        : `'${text.replaceAll("'", "''")}'`;
  switch (cell.kind) {
    case "null":
      return "NULL";
    case "bool":
      if (dialect === "mssql") return cell.value === "false" ? "0" : "1";
      return cell.value === "false" ? "false" : "true";
    case "bytes":
      return dialect === "postgres"
        ? `'\\x${cell.value ?? ""}'::bytea`
        : dialect === "mssql"
          ? `0x${(cell.value ?? "").toLowerCase()}`
          : `X'${(cell.value ?? "").toLowerCase()}'`;
    case "int":
    case "uint":
    case "float":
      return cell.value ?? "";
    default:
      return string(cell.value ?? "");
  }
}

/**
 * 与 Rust 端 `BuiltStatement::to_display_sql` 相同的填充规则：只替换占位符，
 * 引号里的 `?`、`$`、`@P` 不动（表名、列名里可能有），参数不够的位置留 `???`。
 */
function fill(dialect: Dialect, template: string, literals: string[]): string {
  if (dialect === "postgres") {
    return template.replace(/\$(\d+)/g, (_match, digits: string) => {
      const value = literals[Number(digits) - 1];
      return value === undefined ? "???" : value;
    });
  }
  if (dialect === "mssql") {
    let out = "";
    for (let i = 0; i < template.length; i++) {
      const ch = template[i];
      if (ch === "'" || ch === '"') {
        out += ch;
        while (i + 1 < template.length) {
          out += template[++i];
          if (template[i] === ch) {
            if (template[i + 1] === ch) {
              out += template[++i];
            } else {
              break;
            }
          }
        }
      } else if (ch === "[") {
        out += ch;
        while (i + 1 < template.length) {
          out += template[++i];
          if (template[i] === "]") {
            if (template[i + 1] === "]") {
              out += template[++i];
            } else {
              break;
            }
          }
        }
      } else if (
        ch === "@" &&
        (template[i + 1] === "P" || template[i + 1] === "p") &&
        /\d/.test(template[i + 2] ?? "")
      ) {
        let j = i + 2;
        while (j < template.length && /\d/.test(template[j]!)) j++;
        const idx = Number(template.slice(i + 2, j)) - 1;
        out += literals[idx] ?? "???";
        i = j - 1;
      } else {
        out += ch;
      }
    }
    return out;
  }
  let out = "";
  let next = 0;
  for (let i = 0; i < template.length; i++) {
    const ch = template[i];
    if (ch === '"' || ch === "`") {
      out += ch;
      while (i + 1 < template.length) {
        out += template[++i];
        if (template[i] === ch) break;
      }
    } else if (ch === "?") {
      out += literals[next++] ?? "???";
    } else {
      out += ch;
    }
  }
  return out;
}

/** 文本按 UTF-8 编码成十六进制，用来造"内容其实是文本"的 BLOB。 */
const utf8Hex = (text: string): string =>
  Array.from(new TextEncoder().encode(text), (byte) => byte.toString(16).padStart(2, "0")).join("");

function isNumericType(declaredType: string): boolean {
  const upper = declaredType.toUpperCase();
  return ["INT", "REAL", "FLOA", "DOUB", "NUMERIC", "DEC"].some((part) => upper.includes(part));
}

const NUMERIC_KINDS: ReadonlySet<CellKind> = new Set(["int", "uint", "float", "numeric"]);

/** 两个非空值在排序中的先后。数值按大小比，其余按文本比；位数多的整数用 BigInt，避免丢精度。 */
function compareValues(kind: CellKind, a: string, b: string): number {
  if (kind === "bool") return Number(a === "true") - Number(b === "true");
  if (NUMERIC_KINDS.has(kind)) {
    if (/^[+-]?\d+$/.test(a) && /^[+-]?\d+$/.test(b)) {
      const x = BigInt(a);
      const y = BigInt(b);
      return x < y ? -1 : x > y ? 1 : 0;
    }
    return Number(a) - Number(b);
  }
  return a < b ? -1 : a > b ? 1 : 0;
}

/**
 * 与各家的排序规则一致：同一类值按大小或字典序；PostgreSQL 升序时 NULL 排最后，
 * SQLite 与 MySQL 排最前。
 */
function compareCells(dialect: Dialect, a: DbCell, b: DbCell): number {
  const aNull = a.kind === "null";
  const bNull = b.kind === "null";
  if (aNull || bNull) {
    if (aNull && bNull) return 0;
    const nullsFirst = dialect !== "postgres";
    return aNull ? (nullsFirst ? -1 : 1) : nullsFirst ? 1 : -1;
  }
  return compareValues(a.kind, a.value ?? "", b.value ?? "");
}

function compareKeys(dialect: Dialect, a: DbCell[], b: DbCell[]): number {
  for (let i = 0; i < Math.min(a.length, b.length); i++) {
    const order = compareCells(dialect, a[i]!, b[i]!);
    if (order !== 0) return order;
  }
  return 0;
}

/** 预览库里的列。服务型的列在这里直接写明单元格类型，不从类型名猜。 */
type MockColumn = TableColumn & { cellKind?: CellKind };

interface MockObject {
  kind: "table" | "view";
  /** 服务型数据库的对象名带着库或模式，例如 `shop.users`。 */
  name: string;
  columns: MockColumn[];
  indexes: TableIndex[];
  foreignKeys: ForeignKey[];
  ddl: string;
  keyColumns: string[] | null;
  autoincrement: boolean;
  rows: GridRow[];
  /** 视图的行每次查询时从基表现算，这样编辑基表后视图会跟着变。 */
  derive?: () => GridRow[];
}

interface MockDatabase {
  dialect: Dialect;
  objects: MockObject[];
  /** 不属于表本身的索引和触发器，挂在对象树里。 */
  extras: DbObject[];
  ddls: Record<string, string>;
}

interface CompiledStatement {
  kind: StatementKind;
  sql: string;
  /** 所有语句都先编译（校验），全部通过后才依次执行，等价于后端的事务语义。 */
  run: () => void;
  /** 执行时留下的写前 / 写后镜像（与后端的留底对应），供撤销与回收站使用。 */
  before: RowRecord[];
  after: RowRecord[];
  /** 把这一条撤回来。 */
  undo: () => void;
}

const recordOf = (row: GridRow): RowRecord => ({ key: [...row.key], cells: [...row.cells] });

function columnIndexOf(table: MockObject, column: string): number {
  const index = table.columns.findIndex(
    (candidate) => candidate.name.toLowerCase() === column.toLowerCase(),
  );
  if (index < 0) fail("validation", `表「${table.name}」里没有列「${column}」`);
  return index;
}

function objectOf(db: MockDatabase, name: string): MockObject {
  const object = db.objects.find((candidate) => candidate.name === name);
  // 影子表之类在 Mock 里不存在，找不到就是找不到
  return object ?? fail("not_found", `数据库里没有叫「${name}」的表或视图`);
}

/** 新值默认用哪种类型，与后端 `sqlite::query::suggested_kind` 一致：整列写整数，实数列写实数。 */
function kindFor(column: TableColumn): CellKind {
  const upper = column.declaredType.toUpperCase();
  if (upper.includes("INT")) return "int";
  return isNumericType(column.declaredType) ? "float" : "text";
}

function toMeta(column: MockColumn): ColumnMeta {
  return {
    name: column.name,
    declaredType: column.declaredType,
    nullable: column.nullable,
    primaryKey: column.primaryKey,
    cellKind: column.cellKind ?? kindFor(column),
  };
}

function runQuery(db: MockDatabase, query: TableQuery): ResultSet {
  if (query.limit < 1 || query.limit > MAX_PAGE_SIZE) {
    fail("validation", `每页行数必须在 1 到 ${MAX_PAGE_SIZE} 之间`);
  }
  const dialect = db.dialect;
  const table = objectOf(db, query.table);

  // 先把所有列名对照真实结构校验一遍，再动数据
  const filters = query.filters.map((filter) => ({
    ...filter,
    index: columnIndexOf(table, filter.column),
  }));
  const sorters = query.sort.map((spec) => ({
    index: columnIndexOf(table, spec.column),
    desc: spec.desc,
  }));

  const matches = (row: GridRow): boolean =>
    filters.every(({ index, op, value }) => {
      const cell = row.cells[index]!;
      if (op === "is_null") return cell.kind === "null";
      if (op === "is_not_null") return cell.kind !== "null";
      if (cell.kind === "null") return false;
      if (op === "equals") {
        // 服务型数据库的"等于"按这一列的文本比；数值写法不同（1 和 1.0）就不算相等
        const numeric =
          dialect === "sqlite"
            ? isNumericType(table.columns[index]!.declaredType) && cell.kind !== "text"
            : false;
        return numeric ? Number(cell.value) === Number(value) : cell.value === value;
      }
      // SQLite 的二进制列不做"包含"；另外两家按十六进制文本匹配
      if (cell.kind === "bytes" && dialect === "sqlite") return false;
      return (cell.value ?? "").toLowerCase().includes(value.toLowerCase());
    });

  const rows = (table.derive?.() ?? table.rows).filter(matches);
  const sorted = [...rows].sort((a, b) => {
    for (const { index, desc } of sorters) {
      const order = compareCells(dialect, a.cells[index]!, b.cells[index]!);
      if (order !== 0) return desc ? -order : order;
    }
    return compareKeys(dialect, a.key, b.key);
  });

  // 游标由"排序列 + 定位列"上的取值组成，与后端的 ORDER BY 一致；视图没有定位列时是全部列
  const byRowid =
    table.keyColumns?.length === 1 &&
    (table.keyColumns[0] === "rowid" || table.keyColumns[0] === "ctid");
  const keyCells = (row: GridRow): DbCell[] => {
    if (table.keyColumns === null) return row.cells;
    if (byRowid) return [row.key[0] as DbCell];
    return table.keyColumns.map((name) => {
      const index = table.columns.findIndex((column) => column.name === name);
      return index < 0 ? (row.key[0] as DbCell) : (row.cells[index] as DbCell);
    });
  };
  const termCells = (row: GridRow): DbCell[] => [
    ...sorters.map(({ index }) => row.cells[index] as DbCell),
    ...keyCells(row),
  ];
  /** 这一行排在游标之前（负）、相同（0）还是之后（正）。 */
  const orderVsCursor = (row: GridRow, cursor: DbCell[]): number => {
    const cells = termCells(row);
    for (let i = 0; i < cells.length; i++) {
      let order = compareCells(dialect, cells[i] as DbCell, cursor[i] as DbCell);
      if (i < sorters.length && sorters[i]!.desc) order = -order;
      if (order !== 0) return order;
    }
    return 0;
  };

  let slice: GridRow[];
  let next: PageCursor | undefined;
  let prev: PageCursor | undefined;
  const cursor = query.cursor;
  if (cursor && "after" in cursor) {
    // 多取一行判断后面还有没有行
    const after = cursor.after;
    const start = sorted.findIndex((row) => orderVsCursor(row, after) > 0);
    const from = start < 0 ? sorted.length : start;
    const window = sorted.slice(from, from + query.limit + 1);
    slice = window.slice(0, query.limit);
    next = window.length > query.limit ? { after: termCells(slice.at(-1) as GridRow) } : undefined;
    prev = slice.length > 0 ? { before: termCells(slice[0] as GridRow) } : undefined;
  } else if (cursor && "before" in cursor) {
    const before = cursor.before;
    const end = sorted.findIndex((row) => orderVsCursor(row, before) >= 0);
    const to = end < 0 ? sorted.length : end;
    const window = sorted.slice(Math.max(0, to - query.limit - 1), to);
    // 取离游标最近的 limit 行
    slice = window.slice(Math.max(0, window.length - query.limit));
    prev = window.length > query.limit ? { before: termCells(slice[0] as GridRow) } : undefined;
    next = slice.length > 0 ? { after: termCells(slice.at(-1) as GridRow) } : undefined;
  } else {
    slice = sorted.slice(query.offset, query.offset + query.limit);
    prev =
      query.offset > 0 && slice.length > 0 ? { before: termCells(slice[0] as GridRow) } : undefined;
    next =
      query.offset + slice.length < rows.length && slice.length > 0
        ? { after: termCells(slice.at(-1) as GridRow) }
        : undefined;
  }

  return {
    columns: table.columns.map(toMeta),
    keyColumns: table.keyColumns ?? [],
    rows: slice.map((row) => ({ key: row.key, cells: row.cells })),
    total: rows.length,
    offset: query.offset,
    limit: query.limit,
    nextCursor: next,
    prevCursor: prev,
  };
}

function structureOf(db: MockDatabase, table: string, readOnly: boolean): TableStructure {
  const object = objectOf(db, table);
  return {
    kind: object.kind,
    columns: object.columns,
    indexes: object.indexes,
    foreignKeys: object.foreignKeys,
    keyColumns: object.keyColumns ?? undefined,
    editable: object.keyColumns !== null && !readOnly,
    autoincrement: object.autoincrement,
  };
}

function compile(db: MockDatabase, changes: TableChangeset): CompiledStatement[] {
  const dialect = db.dialect;
  const table = objectOf(db, changes.table);
  const tableName = quoteTable(dialect, table.name);
  const keyColumns = table.keyColumns;
  if (!keyColumns) {
    fail(
      "validation",
      `「${changes.table}」不能编辑：它是视图，或者既没有主键也没有行号，无法唯一定位一行`,
    );
  }
  const count = changes.updates.length + changes.inserts.length + changes.deletes.length;
  if (count === 0) fail("validation", "没有需要提交的修改");

  const findRow = (key: DbCell[]): GridRow => {
    const wanted = JSON.stringify(key);
    const row = table.rows.find((candidate) => JSON.stringify(candidate.key) === wanted);
    return (
      row ?? fail("conflict", "本次修改中止：要修改的那一行已不存在或主键被改过，事务已整体回滚")
    );
  };

  /** 定位一行的条件，用到的值追加到 `params` 里（占位符按它在 `params` 里的位置编号）。 */
  const locateClause = (key: DbCell[], params: DbCell[]): string => {
    // rowid 只是一列；ctid 后面还跟着全部列（与后端的 RowLocator::Hidden 一致）
    const hidden =
      keyColumns.length === 1 && !table.columns.some((column) => column.name === keyColumns[0]);
    const names =
      hidden && keyColumns[0] === "ctid"
        ? [...keyColumns, ...table.columns.map((column) => column.name)]
        : keyColumns;
    if (key.length !== names.length) {
      fail(
        "validation",
        hidden
          ? `定位这一行需要 ${names.length} 个值，收到 ${key.length}`
          : `定位一行需要 ${names.length} 个主键值，收到 ${key.length}`,
      );
    }
    return names
      .map((name, position) => {
        // 占位符按它在整条语句参数里的序号编（UPDATE 的 SET 已经占了几位）
        const index = params.length;
        params.push(key[position] as DbCell);
        return nullSafeEq(dialect, quoteIdent(dialect, name), placeholder(dialect, index));
      })
      .join(" AND ");
  };

  /** 把"列 → 新值"解析成列下标，并拒绝生成列、未知列和重复列。 */
  const resolve = (updates: TableChangeset["updates"][number]["set"]) => {
    const resolved: { index: number; value: DbCell }[] = [];
    for (const update of updates) {
      const index = columnIndexOf(table, update.column);
      const column = table.columns[index]!;
      if (column.generated) fail("validation", `「${column.name}」是生成列，不能直接修改`);
      if (resolved.some((entry) => entry.index === index)) {
        fail("validation", `同一列「${column.name}」在一次修改里出现了两次`);
      }
      resolved.push({ index, value: update.value });
    }
    return resolved;
  };

  const render = (template: string, params: DbCell[]): string =>
    fill(
      dialect,
      template,
      params.map((value) => literal(dialect, value)),
    );

  const statements: CompiledStatement[] = [];

  // 先删、再改、后插，与后端的顺序一致
  for (const { key } of changes.deletes) {
    findRow(key);
    const params: DbCell[] = [];
    const sql = render(`DELETE FROM ${tableName} WHERE ${locateClause(key, params)}`, params);
    const row = findRow(key);
    const at = table.rows.indexOf(row);
    statements.push({
      kind: "delete",
      sql,
      before: [recordOf(row)],
      after: [],
      run: () => {
        const current = findRow(key);
        table.rows.splice(table.rows.indexOf(current), 1);
      },
      undo: () => table.rows.splice(Math.min(at, table.rows.length), 0, row),
    });
  }
  for (const { key, set } of changes.updates) {
    findRow(key);
    const resolved = resolve(set);
    if (resolved.length === 0) fail("validation", "有一行修改没有包含任何列");
    const params: DbCell[] = [];
    const assignments = resolved
      .map(({ index, value }) => {
        const mark = placeholder(dialect, params.length);
        params.push(value);
        return `${quoteIdent(dialect, table.columns[index]!.name)} = ${mark}`;
      })
      .join(", ");
    const sql = render(
      `UPDATE ${tableName} SET ${assignments} WHERE ${locateClause(key, params)}`,
      params,
    );
    const target = findRow(key);
    const before = recordOf(target);
    const statement: CompiledStatement = {
      kind: "update",
      sql,
      before: [before],
      after: [],
      run: () => {
        const current = findRow(key);
        for (const { index, value } of resolved) current.cells[index] = value;
        // 按 ctid 定位的表，定位值里带着全部列：改完之后跟着更新，下一次编辑才找得到这一行
        if (keyColumns[0] === "ctid") current.key = [current.key[0] as DbCell, ...current.cells];
        statement.after = [recordOf(current)];
      },
      undo: () => {
        target.cells = [...before.cells];
        target.key = [...before.key];
      },
    };
    statements.push(statement);
  }
  for (const { values } of changes.inserts) {
    const resolved = resolve(values);
    if (resolved.length === 0) fail("validation", "新增的行没有填写任何列");
    const names = resolved
      .map(({ index }) => quoteIdent(dialect, table.columns[index]!.name))
      .join(", ");
    const params = resolved.map(({ value }) => value);
    const sql = fill(
      dialect,
      `INSERT INTO ${tableName} (${names}) VALUES (${resolved.map((_, index) => placeholder(dialect, index)).join(", ")})`,
      params.map((value) => literal(dialect, value)),
    );
    const added: GridRow[] = [];
    const statement: CompiledStatement = {
      kind: "insert",
      sql,
      before: [],
      after: [],
      run: () => {
        const cells = table.columns.map(() => c.null());
        for (const { index, value } of resolved) cells[index] = value;
        // 主键没填（或填了 NULL）的，按自增处理；rowid / ctid 定位的表同理
        const key = keyColumns.map((name) => {
          const index = table.columns.findIndex((column) => column.name === name);
          const provided = index < 0 ? undefined : cells[index];
          if (provided && provided.kind !== "null") return provided;
          return name === "ctid"
            ? c.text(`(0,${nextKeyValue(table, name)})`)
            : c.int(nextKeyValue(table, name));
        });
        const row: GridRow = { key, cells };
        added.length = 0;
        added.push(row);
        table.rows.push(row);
        statement.after = [recordOf(row)];
      },
      undo: () => {
        for (const row of added) table.rows.splice(table.rows.indexOf(row), 1);
      },
    };
    statements.push(statement);
  }
  return statements;
}

function nextKeyValue(table: MockObject, key: string): number {
  const index = table.columns.findIndex((column) => column.name === key);
  const values = table.rows.map((row) => {
    const cell = index < 0 ? row.key[0] : row.cells[index];
    const digits = Number((cell?.value ?? "0").replace(/\D/g, ""));
    return Number.isFinite(digits) ? digits : 0;
  });
  return (values.length === 0 ? 0 : Math.max(...values)) + 1;
}

/** 示例数据库：覆盖特殊值、无主键表、外键、视图、索引、触发器，行数足够翻页。 */
function demoDatabase(): MockDatabase {
  const customersColumns: TableColumn[] = [
    {
      name: "id",
      declaredType: "INTEGER",
      nullable: false,
      primaryKey: true,
      primaryKeyPosition: 1,
      generated: false,
    },
    {
      name: "name",
      declaredType: "TEXT",
      nullable: false,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
    },
    {
      name: "email",
      declaredType: "TEXT",
      nullable: true,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
    },
    {
      name: "score",
      declaredType: "REAL",
      nullable: true,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
    },
    {
      name: "profile",
      declaredType: "JSON",
      nullable: true,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
    },
    {
      name: "avatar",
      declaredType: "BLOB",
      nullable: true,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
    },
    {
      name: "note",
      declaredType: "TEXT",
      nullable: true,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
    },
    {
      name: "created_at",
      declaredType: "TEXT",
      nullable: false,
      primaryKey: false,
      primaryKeyPosition: 0,
      defaultValue: "CURRENT_TIMESTAMP",
      generated: false,
    },
  ];
  const orderColumns: TableColumn[] = [
    {
      name: "id",
      declaredType: "INTEGER",
      nullable: false,
      primaryKey: true,
      primaryKeyPosition: 1,
      generated: false,
    },
    {
      name: "customer_id",
      declaredType: "INTEGER",
      nullable: false,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
    },
    {
      name: "amount",
      declaredType: "REAL",
      nullable: false,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
    },
    {
      name: "status",
      declaredType: "TEXT",
      nullable: false,
      primaryKey: false,
      primaryKeyPosition: 0,
      defaultValue: "'pending'",
      generated: false,
    },
    {
      name: "note",
      declaredType: "TEXT",
      nullable: true,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
    },
  ];
  const tagColumns: TableColumn[] = [
    {
      name: "label",
      declaredType: "TEXT",
      nullable: false,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
    },
  ];

  const customer = (id: number, cells: DbCell[]): GridRow => ({ key: [c.int(id)], cells });
  const customers: GridRow[] = [
    customer(1, [
      c.int(1),
      c.text("张伟"),
      c.text("zhangwei@example.com"),
      c.float(92.5),
      c.text('{"theme":"dark","locale":"zh-CN"}'),
      c.bytes("89504e470d0a1a0a"),
      c.text(
        `这是一段很长的备注，用来检查大文本的显示。\n第二行：多行文本应该在单元格里截断，在详情面板里完整显示。\n${"填充内容。".repeat(80)}`,
      ),
      c.text("2026-12-01 09:30:00"),
    ]),
    customer(2, [
      c.int(2),
      c.text("李娜"),
      c.null(),
      c.float(45),
      c.null(),
      c.null(),
      c.null(),
      c.text("2026-12-02 10:00:00"),
    ]),
    customer(3, [
      c.int(3),
      c.text("王强"),
      c.text("wang.qiang@example.com"),
      c.float(78.25),
      c.text('{"theme":"light"}'),
      c.null(),
      c.text("VIP 客户，优先处理"),
      c.text("2026-12-03 11:15:00"),
    ]),
    customer(4, [
      c.int(4),
      c.text("编号很大的客户"),
      c.text("big@example.com"),
      c.float(3.14159),
      c.text('{"theme":"dark"}'),
      c.bytes("ff0041"),
      c.text(`It's a "quoted" note`),
      c.text("2026-12-04 12:00:00"),
    ]),
    customer(5, [
      c.int(5),
      c.text("赵敏"),
      c.text("zhaomin@example.com"),
      c.null(),
      c.null(),
      c.null(),
      c.text("增长率 100%_done"),
      c.text("2026-12-05 13:45:00"),
    ]),
    customer(6, [
      c.int(6),
      c.text("陈晨"),
      c.null(),
      c.float(60),
      c.text('{"theme":"light","newsletter":true}'),
      c.null(),
      c.null(),
      c.text("2026-12-06 14:20:00"),
    ]),
  ];
  for (let n = 7; n <= 120; n++) {
    customers.push(
      customer(n, [
        c.int(n),
        c.text(`客户 ${String(n).padStart(3, "0")}`),
        n % 7 === 0 ? c.null() : c.text(`customer${n}@example.com`),
        n % 5 === 0 ? c.null() : c.float(((n * 37) % 101) + 0.5),
        n % 3 === 0 ? c.text('{"theme":"light"}') : c.null(),
        // 每 13 行放一个内容是 UTF-8 文本的 BLOB：详情面板要同时给出十六进制和解码后的文字
        n % 13 === 0 ? c.bytes(utf8Hex(`文本块 ${n}`)) : c.null(),
        n % 11 === 0 ? c.text(`第 ${n} 位客户的备注`) : c.null(),
        c.text(`2026-11-${String((n % 28) + 1).padStart(2, "0")} 08:00:00`),
      ]),
    );
  }

  const statuses = ["pending", "paid", "shipped", "cancelled"] as const;
  const orders: GridRow[] = Array.from({ length: 35 }, (_, i) => {
    const id = i + 1;
    return {
      key: [c.int(id)],
      cells: [
        c.int(id),
        c.int((id % 20) + 1),
        c.float(Math.round(id * 19.99 * 100) / 100),
        c.text(statuses[id % statuses.length]!),
        id % 4 === 0 ? c.text(`订单 ${id} 的备注`) : c.null(),
      ],
    };
  });
  const tags: GridRow[] = ["alpha", "beta", "gamma", "delta"].map((label, i) => ({
    key: [c.int(i + 1)],
    cells: [c.text(label)],
  }));

  return {
    dialect: "sqlite",
    objects: [
      {
        kind: "table",
        name: "customers",
        columns: customersColumns,
        indexes: [
          { name: "sqlite_autoindex_customers_1", unique: true, origin: "u", columns: ["email"] },
          { name: "customers_score", unique: false, origin: "c", columns: ["score"] },
        ],
        foreignKeys: [],
        ddl: "CREATE TABLE customers (\n    id INTEGER PRIMARY KEY AUTOINCREMENT,\n    name TEXT NOT NULL,\n    email TEXT UNIQUE,\n    score REAL,\n    profile JSON,\n    avatar BLOB,\n    note TEXT,\n    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP\n);",
        keyColumns: ["id"],
        autoincrement: true,
        rows: customers,
      },
      {
        kind: "table",
        name: "orders",
        columns: orderColumns,
        indexes: [{ name: "orders_status", unique: false, origin: "c", columns: ["status"] }],
        foreignKeys: [
          { column: "customer_id", referencesTable: "customers", referencesColumn: "id" },
        ],
        ddl: "CREATE TABLE orders (\n    id INTEGER PRIMARY KEY AUTOINCREMENT,\n    customer_id INTEGER NOT NULL REFERENCES customers(id),\n    amount REAL NOT NULL,\n    status TEXT NOT NULL DEFAULT 'pending',\n    note TEXT\n);",
        keyColumns: ["id"],
        autoincrement: true,
        rows: orders,
      },
      {
        kind: "table",
        name: "tags",
        columns: tagColumns,
        indexes: [],
        foreignKeys: [],
        ddl: "CREATE TABLE tags (\n    label TEXT NOT NULL\n);",
        keyColumns: ["rowid"],
        autoincrement: false,
        rows: tags,
      },
      {
        kind: "view",
        name: "vip_customers",
        columns: customersColumns
          .filter((column) => ["id", "name", "score"].includes(column.name))
          .map((column) => ({ ...column, primaryKey: false, primaryKeyPosition: 0 })),
        indexes: [],
        foreignKeys: [],
        ddl: "CREATE VIEW vip_customers AS SELECT id, name, score FROM customers WHERE score >= 80;",
        keyColumns: null,
        autoincrement: false,
        rows: [],
        derive: () =>
          customers
            .filter((row) => row.cells[3]?.kind === "float" && Number(row.cells[3].value) >= 80)
            .map((row) => ({ key: [], cells: [row.cells[0]!, row.cells[1]!, row.cells[3]!] })),
      },
    ],
    extras: [
      { kind: "index", name: "customers_score", table: "customers" },
      { kind: "index", name: "orders_status", table: "orders" },
      { kind: "trigger", name: "customers_log", table: "customers" },
    ],
    ddls: {
      "index:customers_score": "CREATE INDEX customers_score ON customers(score);",
      "index:orders_status": "CREATE INDEX orders_status ON orders(status);",
      "trigger:customers_log":
        "CREATE TRIGGER customers_log AFTER INSERT ON customers\nBEGIN SELECT 1; END;",
    },
  };
}

const emptyDatabase = (): MockDatabase => ({
  dialect: "sqlite",
  objects: [],
  extras: [],
  ddls: {},
});

/** 预览库里的一列：单元格类型直接写明，不从类型名猜。 */
const column = (
  name: string,
  declaredType: string,
  cellKind: CellKind,
  extra: Partial<TableColumn> = {},
): MockColumn => ({
  name,
  declaredType,
  cellKind,
  nullable: true,
  primaryKey: false,
  primaryKeyPosition: 0,
  generated: false,
  ...extra,
});

const keyColumn = (name: string, declaredType: string, cellKind: CellKind = "int"): MockColumn =>
  column(name, declaredType, cellKind, {
    nullable: false,
    primaryKey: true,
    primaryKeyPosition: 1,
  });

/** PostgreSQL 预览库：模式 public。覆盖 JSON、数组、精确小数、带时区的时间、按 ctid 定位的无主键表。 */
function postgresPreview(): MockDatabase {
  const customers: MockColumn[] = [
    keyColumn("id", "integer"),
    column("name", "text", "text", { nullable: false }),
    column("email", "text", "text"),
    column("score", "numeric(6,2)", "numeric"),
    column("active", "boolean", "bool"),
    column("profile", "jsonb", "json"),
    column("tags", "text[]", "array"),
    column("avatar", "bytea", "bytes"),
    column("created_at", "timestamp with time zone", "datetime"),
  ];
  const orders: MockColumn[] = [
    keyColumn("id", "bigint"),
    column("customer_id", "bigint", "int"),
    column("amount", "numeric(12,2)", "numeric"),
    column("status", "text", "text"),
  ];
  // 没有主键的表：PostgreSQL 用 ctid（行的物理位置）定位，定位值是 ctid 加上全部列
  const audit: MockColumn[] = [
    column("message", "text", "text"),
    column("at", "timestamp with time zone", "datetime"),
  ];

  const customer = (id: number, cells: DbCell[]): GridRow => ({ key: [c.int(id)], cells });
  const customerRows: GridRow[] = [
    customer(1, [
      c.int(1),
      c.text("张伟"),
      c.text("zhangwei@example.com"),
      c.numeric("92.50"),
      c.bool(true),
      c.json('{"theme": "dark", "locale": "zh-CN"}'),
      c.array("{vip,early-adopter}"),
      c.bytes("89504e470d0a1a0a"),
      c.datetime("2026-12-01 09:30:00+08"),
    ]),
    customer(2, [
      c.int(2),
      c.text("李娜"),
      c.null(),
      c.numeric("45.00"),
      c.bool(false),
      c.null(),
      c.array("{}"),
      c.null(),
      c.datetime("2026-12-02 10:00:00+08"),
    ]),
    customer(3, [
      c.int(3),
      c.text("王强"),
      c.text("wang.qiang@example.com"),
      c.numeric("78.25"),
      c.bool(true),
      c.json('{"theme": "light"}'),
      c.array("{new-customer}"),
      c.null(),
      c.datetime("2026-12-03 11:15:00+08"),
    ]),
    customer(4, [
      c.int(4),
      c.text("大额订单的负责人"),
      c.text("big@example.com"),
      c.numeric("999999999999.99"),
      c.bool(false),
      c.json('{"theme": "dark"}'),
      c.array("{vip}"),
      c.bytes("deadbeef"),
      c.datetime("2026-06-30 23:59:59.123456+08"),
    ]),
  ];
  for (let n = 5; n <= 60; n++) {
    customerRows.push(
      customer(n, [
        c.int(n),
        c.text(`客户 ${String(n).padStart(3, "0")}`),
        n % 7 === 0 ? c.null() : c.text(`customer${n}@example.com`),
        n % 5 === 0 ? c.null() : c.numeric((((n * 37) % 101) + 0.5).toFixed(2)),
        c.bool(n % 2 === 0),
        n % 3 === 0 ? c.json('{"theme": "light"}') : c.null(),
        n % 11 === 0 ? c.array(`{tag-${n}}`) : c.array("{}"),
        n % 13 === 0 ? c.bytes(utf8Hex(`文本块 ${n}`)) : c.null(),
        c.datetime(`2026-11-${String((n % 28) + 1).padStart(2, "0")} 08:00:00+08`),
      ]),
    );
  }

  const statuses = ["pending", "paid", "shipped", "cancelled"];
  const orderRows: GridRow[] = Array.from({ length: 35 }, (_, i) => {
    const id = i + 1;
    return {
      key: [c.int(id)],
      cells: [
        c.int(id),
        c.int((id % 20) + 1),
        c.numeric((Math.round(id * 19.99 * 100) / 100).toFixed(2)),
        c.text(statuses[id % statuses.length] as string),
      ],
    };
  });
  const auditRow = (n: number, message: string, at: string): GridRow => {
    const cells = [c.text(message), c.datetime(at)];
    return { key: [c.text(`(0,${n})`), ...cells], cells };
  };
  const auditRows: GridRow[] = [
    auditRow(1, "创建了订单 #1", "2026-12-01 09:31:02+08"),
    auditRow(2, "导出了 11 月的报表", "2026-12-02 18:00:00+08"),
    auditRow(3, "升级了应用版本", "2026-12-03 02:14:33+08"),
    auditRow(4, "创建了订单 #2", "2026-12-03 09:00:12+08"),
  ];

  return {
    dialect: "postgres",
    objects: [
      {
        kind: "table",
        name: "public.customers",
        columns: customers,
        indexes: [
          { name: "customers_pkey", unique: true, origin: "pk", columns: ["id"] },
          { name: "customers_email_idx", unique: true, origin: "c", columns: ["email"] },
        ],
        foreignKeys: [],
        ddl: `CREATE TABLE public.customers (
    id integer NOT NULL,
    name text NOT NULL,
    email text,
    score numeric(6,2),
    active boolean,
    profile jsonb,
    tags text[],
    avatar bytea,
    created_at timestamp with time zone,
    CONSTRAINT customers_pkey PRIMARY KEY (id)
);`,
        keyColumns: ["id"],
        autoincrement: true,
        rows: customerRows,
      },
      {
        kind: "table",
        name: "public.orders",
        columns: orders,
        indexes: [{ name: "orders_pkey", unique: true, origin: "pk", columns: ["id"] }],
        foreignKeys: [
          { column: "customer_id", referencesTable: "public.customers", referencesColumn: "id" },
        ],
        ddl: `CREATE TABLE public.orders (
    id bigint NOT NULL,
    customer_id bigint,
    amount numeric(12,2),
    status text,
    CONSTRAINT orders_pkey PRIMARY KEY (id),
    CONSTRAINT orders_customer_id_fkey FOREIGN KEY (customer_id) REFERENCES public.customers(id)
);`,
        keyColumns: ["id"],
        autoincrement: true,
        rows: orderRows,
      },
      {
        kind: "table",
        name: "public.audit_log",
        columns: audit,
        indexes: [],
        foreignKeys: [],
        ddl: `CREATE TABLE public.audit_log (
    message text,
    at timestamp with time zone
);`,
        keyColumns: ["ctid"],
        autoincrement: false,
        rows: auditRows,
      },
      {
        kind: "view",
        name: "public.vip_customers",
        columns: customers
          .filter((item) => ["id", "name", "score"].includes(item.name))
          .map((item) => ({ ...item, primaryKey: false, primaryKeyPosition: 0 })),
        indexes: [],
        foreignKeys: [],
        ddl: "CREATE VIEW public.vip_customers AS SELECT id, name, score FROM public.customers WHERE score >= 80;",
        keyColumns: null,
        autoincrement: false,
        rows: [],
        derive: () =>
          customerRows
            .filter((row) => row.cells[3]?.kind === "numeric" && Number(row.cells[3].value) >= 80)
            .map((row) => ({ key: [], cells: [row.cells[0]!, row.cells[1]!, row.cells[3]!] })),
      },
    ],
    extras: [
      { kind: "index", name: "public.customers.customers_email_idx", table: "public.customers" },
      { kind: "trigger", name: "public.orders_notify", table: "public.orders" },
      { kind: "function", name: "public.calc_discount", signature: "amount numeric" },
      {
        kind: "function",
        name: "public.calc_discount",
        signature: "amount numeric, rate numeric",
      },
      { kind: "procedure", name: "public.archive_orders", signature: "IN before_days integer" },
    ],
    ddls: {
      "index:public.customers.customers_email_idx":
        "CREATE INDEX customers_email_idx ON public.customers (email);",
      "trigger:public.orders:public.orders_notify":
        "CREATE TRIGGER orders_notify AFTER INSERT ON public.orders\nFOR EACH ROW EXECUTE FUNCTION public.notify_orders();",
      "function::public.calc_discount(amount numeric)":
        "CREATE OR REPLACE FUNCTION public.calc_discount(amount numeric)\n RETURNS numeric\n LANGUAGE sql\nAS $function$\n  SELECT round(amount * 0.9, 2);\n$function$;",
      "function::public.calc_discount(amount numeric, rate numeric)":
        "CREATE OR REPLACE FUNCTION public.calc_discount(amount numeric, rate numeric)\n RETURNS numeric\n LANGUAGE sql\nAS $function$\n  SELECT round(amount * rate, 2);\n$function$;",
      "procedure::public.archive_orders(IN before_days integer)":
        "CREATE OR REPLACE PROCEDURE public.archive_orders(IN before_days integer)\n LANGUAGE plpgsql\nAS $procedure$\nBEGIN\n  INSERT INTO public.audit_log (message, at) VALUES ('archived ' || before_days || 'd', now());\nEND;\n$procedure$;",
    },
  };
}

/** MySQL 预览库：库 shop。覆盖 JSON、精确小数、无符号整数、ENUM、BLOB、DATETIME、不能编辑的无主键表。 */
function mysqlPreview(): MockDatabase {
  const customers: MockColumn[] = [
    keyColumn("id", "int"),
    column("name", "varchar(100)", "text", { nullable: false }),
    column("email", "varchar(191)", "text"),
    column("score", "decimal(6,2)", "numeric"),
    column("active", "tinyint(1)", "int"),
    column("profile", "json", "json"),
    column("avatar", "blob", "bytes"),
    column("created_at", "datetime", "datetime"),
  ];
  const orders: MockColumn[] = [
    keyColumn("id", "bigint unsigned", "uint"),
    column("customer_id", "int", "int"),
    column("amount", "decimal(12,2)", "numeric"),
    column("status", "enum('pending','paid','shipped','cancelled')", "text"),
  ];
  // 没有主键的表：MySQL 没有能当行号用的列，只读
  const tags: MockColumn[] = [column("label", "varchar(20)", "text")];

  const customer = (id: number, cells: DbCell[]): GridRow => ({ key: [c.int(id)], cells });
  const customerRows: GridRow[] = [
    customer(1, [
      c.int(1),
      c.text("张伟"),
      c.text("zhangwei@example.com"),
      c.numeric("92.50"),
      c.int(1),
      c.json('{"theme": "dark", "locale": "zh-CN"}'),
      // MySQL 的 HEX() 给的是大写
      c.bytes("89504E470D0A1A0A"),
      c.datetime("2026-12-01 09:30:00"),
    ]),
    customer(2, [
      c.int(2),
      c.text("李娜"),
      c.null(),
      c.numeric("45.00"),
      c.int(0),
      c.null(),
      c.null(),
      c.datetime("2026-12-02 10:00:00"),
    ]),
    customer(3, [
      c.int(3),
      c.text("王强"),
      c.text("wang.qiang@example.com"),
      c.numeric("78.25"),
      c.int(1),
      c.json('{"theme": "light"}'),
      c.null(),
      c.datetime("2026-12-03 11:15:00"),
    ]),
    customer(4, [
      c.int(4),
      c.text("大额订单的负责人"),
      c.text("big@example.com"),
      c.numeric("999999999999.99"),
      c.int(0),
      c.json('{"theme": "dark"}'),
      c.bytes("DEADBEEF"),
      c.datetime("2026-06-30 23:59:59"),
    ]),
  ];
  for (let n = 5; n <= 60; n++) {
    customerRows.push(
      customer(n, [
        c.int(n),
        c.text(`客户 ${String(n).padStart(3, "0")}`),
        n % 7 === 0 ? c.null() : c.text(`customer${n}@example.com`),
        n % 5 === 0 ? c.null() : c.numeric((((n * 37) % 101) + 0.5).toFixed(2)),
        c.int(n % 2),
        n % 3 === 0 ? c.json('{"theme": "light"}') : c.null(),
        n % 13 === 0 ? c.bytes(utf8Hex(`文本块 ${n}`).toUpperCase()) : c.null(),
        c.datetime(`2026-11-${String((n % 28) + 1).padStart(2, "0")} 08:00:00`),
      ]),
    );
  }

  const statuses = ["pending", "paid", "shipped", "cancelled"];
  const orderRows: GridRow[] = Array.from({ length: 35 }, (_, i) => {
    const id = i + 1;
    return {
      key: [c.uint(id)],
      cells: [
        c.uint(id),
        c.int((id % 20) + 1),
        c.numeric((Math.round(id * 19.99 * 100) / 100).toFixed(2)),
        c.text(statuses[id % statuses.length] as string),
      ],
    };
  });
  const tagRows: GridRow[] = ["alpha", "beta", "gamma", "delta"].map((label) => ({
    key: [],
    cells: [c.text(label)],
  }));

  return {
    dialect: "mysql",
    objects: [
      {
        kind: "table",
        name: "shop.customers",
        columns: customers,
        indexes: [
          { name: "PRIMARY", unique: true, origin: "pk", columns: ["id"] },
          { name: "customers_email_idx", unique: true, origin: "c", columns: ["email"] },
        ],
        foreignKeys: [],
        ddl: "CREATE TABLE `customers` (\n  `id` int NOT NULL AUTO_INCREMENT,\n  `name` varchar(100) NOT NULL,\n  `email` varchar(191) DEFAULT NULL,\n  `score` decimal(6,2) DEFAULT NULL,\n  `active` tinyint(1) DEFAULT NULL,\n  `profile` json DEFAULT NULL,\n  `avatar` blob,\n  `created_at` datetime DEFAULT NULL,\n  PRIMARY KEY (`id`),\n  UNIQUE KEY `customers_email_idx` (`email`)\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4",
        keyColumns: ["id"],
        autoincrement: true,
        rows: customerRows,
      },
      {
        kind: "table",
        name: "shop.orders",
        columns: orders,
        indexes: [
          { name: "PRIMARY", unique: true, origin: "pk", columns: ["id"] },
          { name: "orders_customer_id", unique: false, origin: "c", columns: ["customer_id"] },
        ],
        foreignKeys: [
          { column: "customer_id", referencesTable: "shop.customers", referencesColumn: "id" },
        ],
        ddl: "CREATE TABLE `orders` (\n  `id` bigint unsigned NOT NULL AUTO_INCREMENT,\n  `customer_id` int DEFAULT NULL,\n  `amount` decimal(12,2) DEFAULT NULL,\n  `status` enum('pending','paid','shipped','cancelled') DEFAULT NULL,\n  PRIMARY KEY (`id`),\n  KEY `orders_customer_id` (`customer_id`),\n  CONSTRAINT `orders_ibfk_1` FOREIGN KEY (`customer_id`) REFERENCES `shop`.`customers` (`id`)\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4",
        keyColumns: ["id"],
        autoincrement: true,
        rows: orderRows,
      },
      {
        kind: "table",
        name: "shop.tags",
        columns: tags,
        indexes: [],
        foreignKeys: [],
        ddl: "CREATE TABLE `tags` (\n  `label` varchar(20) DEFAULT NULL\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4",
        keyColumns: null,
        autoincrement: false,
        rows: tagRows,
      },
      {
        kind: "view",
        name: "shop.vip_customers",
        columns: customers
          .filter((item) => ["id", "name", "score"].includes(item.name))
          .map((item) => ({ ...item, primaryKey: false, primaryKeyPosition: 0 })),
        indexes: [],
        foreignKeys: [],
        ddl: "CREATE ALGORITHM=UNDEFINED VIEW `vip_customers` AS select `shop`.`customers`.`id` AS `id`,`shop`.`customers`.`name` AS `name`,`shop`.`customers`.`score` AS `score` from `shop`.`customers` where (`shop`.`customers`.`score` >= 80)",
        keyColumns: null,
        autoincrement: false,
        rows: [],
        derive: () =>
          customerRows
            .filter((row) => row.cells[3]?.kind === "numeric" && Number(row.cells[3].value) >= 80)
            .map((row) => ({ key: [], cells: [row.cells[0]!, row.cells[1]!, row.cells[3]!] })),
      },
    ],
    extras: [
      { kind: "index", name: "shop.customers.customers_email_idx", table: "shop.customers" },
      { kind: "trigger", name: "shop.orders_notify", table: "shop.orders" },
      { kind: "function", name: "shop.calc_discount" },
      { kind: "procedure", name: "shop.refresh_vip" },
    ],
    ddls: {
      "index:shop.customers.customers_email_idx":
        "-- 索引 customers_email_idx 的定义在它所属表的建表语句里。\nCREATE TABLE `customers` (…UNIQUE KEY `customers_email_idx` (`email`)…)",
      "trigger:shop.orders_notify":
        "CREATE DEFINER=`shop`@`%` TRIGGER `orders_notify` AFTER INSERT ON `orders` FOR EACH ROW INSERT INTO `audit_log` (`message`) VALUES ('order created')",
      "function:shop.calc_discount":
        "CREATE DEFINER=`shop`@`%` FUNCTION `calc_discount`(amount DECIMAL(12,2)) RETURNS decimal(12,2)\n    DETERMINISTIC\nRETURN ROUND(amount * 0.9, 2)",
      "procedure:shop.refresh_vip":
        "CREATE DEFINER=`shop`@`%` PROCEDURE `refresh_vip`()\nBEGIN\n  SELECT COUNT(*) AS vip_count FROM `shop`.`vip_customers`;\nEND",
    },
  };
}

/** SQL Server 预览库：体现 dbo 模式、NVARCHAR / DECIMAL / BIT / UNIQUEIDENTIFIER / DATETIME2 与 T-SQL 对象。 */
function mssqlPreview(): MockDatabase {
  const departments: MockColumn[] = [
    {
      name: "id",
      declaredType: "INT",
      cellKind: "int",
      nullable: false,
      primaryKey: true,
      primaryKeyPosition: 1,
      generated: false,
      extras: { autoIncrement: true, onUpdate: false, defaultGenerated: false, comment: false },
    },
    {
      name: "code",
      declaredType: "NVARCHAR(32)",
      cellKind: "text",
      nullable: false,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
    },
    {
      name: "title",
      declaredType: "NVARCHAR(80)",
      cellKind: "text",
      nullable: false,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
    },
  ];
  const employees: MockColumn[] = [
    {
      name: "id",
      declaredType: "INT",
      cellKind: "int",
      nullable: false,
      primaryKey: true,
      primaryKeyPosition: 1,
      generated: false,
      extras: { autoIncrement: true, onUpdate: false, defaultGenerated: false, comment: false },
    },
    {
      name: "dept_id",
      declaredType: "INT",
      cellKind: "int",
      nullable: false,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
    },
    {
      name: "full_name",
      declaredType: "NVARCHAR(100)",
      cellKind: "text",
      nullable: false,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
    },
    {
      name: "salary",
      declaredType: "DECIMAL(12, 2)",
      cellKind: "numeric",
      nullable: true,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
    },
    {
      name: "active",
      declaredType: "BIT",
      cellKind: "bool",
      nullable: false,
      primaryKey: false,
      primaryKeyPosition: 0,
      defaultValue: "((1))",
      generated: false,
    },
    {
      name: "badge_uid",
      declaredType: "UNIQUEIDENTIFIER",
      cellKind: "uuid",
      nullable: true,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
    },
    {
      name: "hired_at",
      declaredType: "DATETIME2(3)",
      cellKind: "datetime",
      nullable: true,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
    },
  ];
  const deptRows: GridRow[] = [
    { key: [c.int(1)], cells: [c.int(1), c.text("ENG"), c.text("研发部")] },
    { key: [c.int(2)], cells: [c.int(2), c.text("OPS"), c.text("运维部")] },
    { key: [c.int(3)], cells: [c.int(3), c.text("FIN"), c.text("财务部")] },
  ];
  const empNames = ["林知行", "陈墨", "赵清", "周砚", "吴越", "郑远", "王宁", "李澈"];
  const empRows: GridRow[] = empNames.map((name, i) => {
    const id = i + 1;
    const active = id % 4 !== 0;
    return {
      key: [c.int(id)],
      cells: [
        c.int(id),
        c.int((i % 3) + 1),
        c.text(name),
        c.numeric((18000 + id * 1250.5).toFixed(2)),
        c.bool(active),
        { kind: "uuid", value: `550e8400-e29b-41d4-a716-44665544000${id}` },
        c.datetime(`2026-0${(i % 9) + 1}-15 09:30:00.000`),
      ],
    };
  });
  return {
    dialect: "mssql",
    objects: [
      {
        kind: "table",
        name: "dbo.departments",
        columns: departments,
        indexes: [
          { name: "PK_departments", unique: true, origin: "pk", columns: ["id"] },
          { name: "UX_departments_code", unique: true, origin: "u", columns: ["code"] },
        ],
        foreignKeys: [],
        ddl: "CREATE TABLE [dbo].[departments] (\n  [id] INT IDENTITY(1,1) NOT NULL,\n  [code] NVARCHAR(32) NOT NULL,\n  [title] NVARCHAR(80) NOT NULL,\n  PRIMARY KEY ([id])\n);\nCREATE UNIQUE INDEX [UX_departments_code] ON [dbo].[departments] ([code]);",
        keyColumns: ["id"],
        autoincrement: true,
        rows: deptRows,
      },
      {
        kind: "table",
        name: "dbo.employees",
        columns: employees,
        indexes: [
          { name: "PK_employees", unique: true, origin: "pk", columns: ["id"] },
          { name: "IX_employees_dept", unique: false, origin: "c", columns: ["dept_id"] },
        ],
        foreignKeys: [
          { column: "dept_id", referencesTable: "dbo.departments", referencesColumn: "id" },
        ],
        ddl: "CREATE TABLE [dbo].[employees] (\n  [id] INT IDENTITY(1,1) NOT NULL,\n  [dept_id] INT NOT NULL,\n  [full_name] NVARCHAR(100) NOT NULL,\n  [salary] DECIMAL(12, 2) NULL,\n  [active] BIT NOT NULL DEFAULT ((1)),\n  [badge_uid] UNIQUEIDENTIFIER NULL,\n  [hired_at] DATETIME2(3) NULL,\n  PRIMARY KEY ([id]),\n  FOREIGN KEY ([dept_id]) REFERENCES [dbo].[departments] ([id])\n);\nCREATE INDEX [IX_employees_dept] ON [dbo].[employees] ([dept_id]);",
        keyColumns: ["id"],
        autoincrement: true,
        rows: empRows,
      },
      {
        kind: "view",
        name: "dbo.v_active_employees",
        columns: employees
          .filter((item) => ["id", "full_name", "salary"].includes(item.name))
          .map((item) => ({ ...item, primaryKey: false, primaryKeyPosition: 0 })),
        indexes: [],
        foreignKeys: [],
        ddl: "CREATE VIEW [dbo].[v_active_employees] AS\nSELECT [id], [full_name], [salary]\nFROM [dbo].[employees]\nWHERE [active] = 1;",
        keyColumns: null,
        autoincrement: false,
        rows: [],
        derive: () =>
          empRows
            .filter((row) => row.cells[4]?.value === "true")
            .map((row) => ({ key: [], cells: [row.cells[0]!, row.cells[2]!, row.cells[3]!] })),
      },
    ],
    extras: [
      { kind: "index", name: "dbo.employees.IX_employees_dept", table: "dbo.employees" },
      { kind: "trigger", name: "dbo.tr_employees_audit", table: "dbo.employees" },
      { kind: "function", name: "dbo.fn_annual_salary" },
      { kind: "procedure", name: "dbo.sp_headcount" },
    ],
    ddls: {
      "index:dbo.employees.IX_employees_dept":
        "CREATE INDEX [IX_employees_dept] ON [dbo].[employees] ([dept_id]);",
      "trigger:dbo.tr_employees_audit":
        "CREATE TRIGGER [dbo].[tr_employees_audit]\nON [dbo].[employees]\nAFTER INSERT\nAS\nBEGIN\n  SET NOCOUNT ON;\n  SELECT 1;\nEND;",
      "function:dbo.fn_annual_salary":
        "CREATE FUNCTION [dbo].[fn_annual_salary](@monthly DECIMAL(12, 2))\nRETURNS DECIMAL(14, 2)\nAS\nBEGIN\n  RETURN @monthly * 12;\nEND;",
      "procedure:dbo.sp_headcount":
        "CREATE PROCEDURE [dbo].[sp_headcount]\n  @dept_id INT\nAS\nBEGIN\n  SET NOCOUNT ON;\n  SELECT COUNT(*) AS cnt FROM [dbo].[employees] WHERE [dept_id] = @dept_id;\nEND;",
    },
  };
}

// ---------------------------------------------------------------------------
// 浏览器预览里执行 SQL：只认几种最简单的语句（见 mockSql.ts）
// ---------------------------------------------------------------------------

/** 一条简单的 SELECT 在预览库上的结果。 */
function runMockSelect(
  db: MockDatabase,
  select: MockSelect,
  limit: number,
): { rows: RawRows; total: number } {
  // 没有 FROM 的查询（SELECT 1）：结果就是写出来的那几个值
  if (select.table === null) {
    return {
      total: 1,
      rows: {
        columns: select.constants.map((item) => ({ name: item.name, declaredType: "" })),
        rows: [select.constants.map((item) => item.value)],
        truncated: false,
      },
    };
  }
  const table = objectOf(db, select.table);
  const conditions = select.where.map((condition) => ({
    ...condition,
    index: columnIndexOf(table, condition.column),
  }));
  const matches = (row: GridRow): boolean =>
    conditions.every(({ index, op, value }) => {
      const cell = row.cells[index] as DbCell;
      if (op === "is_null") return cell.kind === "null";
      if (op === "is_not_null") return cell.kind !== "null";
      if (cell.kind === "null" || !value || value.kind === "null") return false;
      const left = cell.value ?? "";
      const right = value.value ?? "";
      if (op === "like") {
        const pattern = right
          .replace(/[.*+?^${}()|[\]\\]/g, "\\$&")
          .replace(/%/g, ".*")
          .replace(/_/g, ".");
        return new RegExp(`^${pattern}$`, "i").test(left);
      }
      // 两边都是数值才按数值比
      const numeric = cell.kind !== "text" && cell.kind !== "bytes" && value.kind !== "text";
      const order = numeric ? Number(left) - Number(right) : left.localeCompare(right);
      switch (op) {
        case "=":
          return order === 0;
        case "!=":
          return order !== 0;
        case "<":
          return order < 0;
        case ">":
          return order > 0;
        case "<=":
          return order <= 0;
        case ">=":
          return order >= 0;
        default:
          return false;
      }
    });
  const matched = (table.derive?.() ?? table.rows).filter(matches);
  if (select.columns === "count") {
    return {
      total: 1,
      rows: {
        columns: [{ name: select.alias, declaredType: "bigint" }],
        rows: [[{ kind: "int", value: String(matched.length) }]],
        truncated: false,
      },
    };
  }
  const sorted = select.orderBy
    ? [...matched].sort((a, b) => {
        const index = columnIndexOf(table, select.orderBy?.column ?? "");
        const order = compareCells(db.dialect, a.cells[index] as DbCell, b.cells[index] as DbCell);
        return select.orderBy?.desc ? -order : order;
      })
    : matched;
  const picked =
    select.columns === "star"
      ? table.columns.map((column, index) => ({ column, index }))
      : select.columns.map((name) => {
          const index = columnIndexOf(table, name);
          return { column: table.columns[index] as MockColumn, index };
        });
  const limited = select.limit === null ? sorted : sorted.slice(0, select.limit);
  const window = limited.slice(0, limit);
  return {
    total: limited.length,
    rows: {
      columns: picked.map(({ column }) => ({
        name: column.name,
        declaredType: column.declaredType,
      })),
      rows: window.map((row) => picked.map(({ index }) => row.cells[index] as DbCell)),
      truncated: limited.length > window.length,
    },
  };
}

/** EXPLAIN 在预览里给一份像模像样的执行计划（不是真的）。 */
function mockExplain(dialect: Dialect, select: MockSelect, analyze: boolean): RawRows {
  const column = (name: string, declaredType = ""): RawColumn => ({ name, declaredType });
  const text = (value: string): DbCell => ({ kind: "text", value });
  if (dialect === "postgres") {
    const lines = [
      analyze
        ? "Limit  (cost=0.00..8.25 rows=40 width=72) (actual time=0.030..0.120 rows=40 loops=1)"
        : "Limit  (cost=0.00..8.25 rows=40 width=72)",
      `  ->  ${select.table === null ? "Result  (cost=0.00..0.01 rows=1 width=4)" : `Seq Scan on ${select.table}  (cost=0.00..8.20 rows=40 width=72)`}${analyze ? " (actual time=0.020..0.080 rows=40 loops=1)" : ""}`,
    ];
    return {
      columns: [column("QUERY PLAN")],
      rows: lines.map((line) => [text(line)]),
      truncated: false,
    };
  }
  if (dialect === "mysql") {
    return {
      columns: [
        column("id"),
        column("select_type"),
        column("table"),
        column("type"),
        column("key"),
        column("rows"),
        column("Extra"),
      ],
      rows: [
        [
          { kind: "int", value: "1" },
          text("SIMPLE"),
          select.table === null ? { kind: "null" } : text(select.table),
          text(select.table === null ? "system" : "ALL"),
          { kind: "null" },
          { kind: "int", value: "40" },
          { kind: "null" },
        ],
      ],
      truncated: false,
    };
  }
  return {
    columns: [column("id"), column("parent"), column("notused"), column("detail")],
    rows: [
      [
        { kind: "int", value: "2" },
        { kind: "int", value: "0" },
        { kind: "int", value: "0" },
        text(select.table === null ? "SCALAR SUBQUERY" : `SCAN TABLE ${select.table}`),
      ],
    ],
    truncated: false,
  };
}

/** 一条写语句对应的网格修改：按条件找出要改、要删的行。 */
function changesetFor(db: MockDatabase, statement: MockStatement): TableChangeset {
  const empty = { updates: [], inserts: [], deletes: [] };
  if (statement.insert) {
    const { table, columns, values } = statement.insert;
    const object = objectOf(db, table);
    const names = columns.length > 0 ? columns : object.columns.map((column) => column.name);
    if (names.length !== values.length) {
      fail("validation", `列数与值的个数对不上（${names.length} 列，${values.length} 个值）`);
    }
    return {
      table,
      ...empty,
      inserts: [
        {
          values: names.map((column, index) => {
            columnIndexOf(object, column);
            return { column, value: values[index] as DbCell };
          }),
        },
      ],
    };
  }
  if (statement.update ?? statement.delete) {
    const { table, where } = statement.update ?? statement.delete ?? {};
    if (!table || !where) fail("internal", "预览里的语句缺了表或条件");
    const object = objectOf(db, table);
    const conditions = where.map((condition) => ({
      ...condition,
      index: columnIndexOf(object, condition.column),
    }));
    const rows = object.rows.filter((row) =>
      conditions.every(({ index, op, value: expected }) => {
        const cell = row.cells[index] as DbCell;
        if (cell.kind === "null" || !expected || expected.kind === "null") return false;
        const numeric = cell.kind !== "text" && expected.kind !== "text";
        const order = numeric
          ? Number(cell.value) - Number(expected.value)
          : (cell.value ?? "").localeCompare(expected.value ?? "");
        if (op === "=") return order === 0;
        if (op === "!=") return order !== 0;
        if (op === "<") return order < 0;
        if (op === ">") return order > 0;
        if (op === "<=") return order <= 0;
        if (op === ">=") return order >= 0;
        return false;
      }),
    );
    if (statement.update) {
      return {
        table,
        ...empty,
        updates: rows.map((row) => ({
          key: row.key,
          set: (statement.update?.sets ?? []).map(({ column, value }) => ({ column, value })),
        })),
      };
    }
    return { table, ...empty, deletes: rows.map((row) => ({ key: row.key })) };
  }
  return fail("validation", "这不是一条写语句");
}

export function createMockApi(): IpcApi {
  /** 路径 → SQLite 数据库。预装一个示例库，"新建数据库"会往里登记空库。 */
  const databases = new Map<string, MockDatabase>();
  const connections: ConnectionConfig[] = [];
  const sessions = new Map<string, ConnectionStatus>();
  // 浏览器只在当前预览实例中模拟磁盘，示例数据不会真正持久化。
  let cacheEnabled = false;
  const metadataPreviews = new Map<string, MetadataPreview>();
  const forgetPreview = (id: string) => {
    metadataPreviews.delete("objects:" + id);
    metadataPreviews.delete("diagram:" + id);
  };
  let nextId = 1;
  /** 全局安全阈值，以及每个连接的覆盖（连接 id → 覆盖）。 */
  let thresholds: SafetyThresholds = { ...DEFAULT_SAFETY_THRESHOLDS };
  const thresholdOverrides = new Map<string, SafetyThresholdsOverride>();

  const newId = (): string => `mock-${nextId++}`;
  const ensureDemo = (): MockDatabase => {
    let demo = databases.get(DEMO_PATH);
    if (!demo) {
      demo = demoDatabase();
      databases.set(DEMO_PATH, demo);
    }
    return demo;
  };
  ensureDemo();
  /** 服务型预览库每种一个，第一次用到时才建。 */
  const previews = new Map<"mysql" | "postgres" | "mssql", MockDatabase>();
  const previewOf = (kind: "mysql" | "postgres" | "mssql"): MockDatabase => {
    let preview = previews.get(kind);
    if (!preview) {
      preview =
        kind === "mysql" ? mysqlPreview() : kind === "mssql" ? mssqlPreview() : postgresPreview();
      previews.set(kind, preview);
    }
    return preview;
  };
  connections.push({
    id: newId(),
    name: "SQLite · demo",
    kind: "sqlite",
    path: DEMO_PATH,
    color: "blue",
    favorite: true,
    readOnly: false,
    createdAt: Date.now() - 86_400_000,
  });
  connections.push({
    id: newId(),
    name: "PostgreSQL · orders",
    kind: "postgres",
    host: "db.example.com",
    port: 5432,
    user: "app",
    database: "shop",
    ssl: { mode: "preferred" },
    color: "green",
    favorite: true,
    readOnly: false,
    createdAt: Date.now() - 86_400_000,
  });
  connections.push({
    id: newId(),
    name: "MySQL · shop",
    kind: "mysql",
    host: "mysql.internal",
    port: 3306,
    user: "shop",
    database: "shop",
    ssl: { mode: "custom_ca", caFile: "/Users/demo/certs/internal-ca.pem" },
    ssh: {
      host: "mysql-bastion.internal",
      port: 22,
      user: "deploy",
      auth: { private_key: { file: "/Users/demo/.ssh/id_ed25519" } },
      hostKey: "SHA256:nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8",
      jump: {
        host: "jump.example.com",
        port: 2222,
        user: "deploy",
        auth: "password",
        hostKey: "SHA256:5FNXAeZrk+gGNO2kJQFPvMRBikDcLxVdDYtUOl5hc3c",
      },
    },
    color: "amber",
    favorite: false,
    readOnly: false,
    createdAt: Date.now() - 3_600_000,
  });
  connections.push({
    id: newId(),
    name: "Redis · cache",
    kind: "redis",
    host: "127.0.0.1",
    port: 6379,
    user: "",
    database: "0",
    ssl: { mode: "preferred" },
    color: "red",
    favorite: false,
    readOnly: false,
    createdAt: Date.now() - 1_800_000,
  });
  connections.push({
    id: newId(),
    name: "MongoDB · documents",
    kind: "mongo",
    host: "127.0.0.1",
    port: 27017,
    user: "",
    database: "shop",
    authSource: "admin",
    ssl: { mode: "disabled" },
    color: "green",
    favorite: false,
    readOnly: false,
    createdAt: Date.now() - 900_000,
  });
  connections.push({
    id: newId(),
    name: "SQL Server · dbharbor",
    kind: "mssql",
    host: "127.0.0.1",
    port: 1433,
    user: "sa",
    database: "dbharbor",
    ssl: { mode: "preferred" },
    color: "purple",
    favorite: false,
    readOnly: false,
    createdAt: Date.now() - 600_000,
  });

  const databaseOf = (connection: ConnectionInput): MockDatabase => {
    if (connection.kind === "redis") {
      fail("validation", "这条连接是 Redis 数据源，不支持 SQL 操作");
    }
    if (connection.kind === "mongo") {
      fail("validation", "这条连接是 MongoDB 数据源，不支持 SQL 操作");
    }
    return connection.kind === "sqlite"
      ? (databases.get(connection.path) ??
          fail("not_found", `数据库文件不存在：${connection.path}`))
      : previewOf(connection.kind);
  };

  const checkPort = (label: string, port: number): void => {
    if (!Number.isInteger(port) || port < 1 || port > 65535) {
      fail("validation", `${label}必须在 1 到 65535 之间`);
    }
  };

  const validateHop = (hop: SshHop, label: string): void => {
    if (hop.host.trim() === "") fail("validation", `请填写${label}的主机`);
    checkPort(`${label}的端口`, hop.port);
    if (hop.user.trim() === "") fail("validation", `请填写${label}的用户名`);
    if (hop.auth !== "password" && !hop.auth.private_key.file.startsWith("/")) {
      fail("validation", "SSH 私钥文件需要绝对路径");
    }
    if (!/^SHA256:[A-Za-z0-9+/]{43}$/.test(hop.hostKey)) {
      fail("validation", `${label}的主机密钥指纹不是合法的 SHA256 指纹`);
    }
  };

  const validate = (input: ConnectionInput): void => {
    if (input.name.trim().length === 0) fail("validation", "请填写连接名称");
    if (input.name.trim().length > 200) fail("validation", "连接名称最多 200 个字符");
    if (input.kind === "sqlite") {
      if (input.path.trim().length === 0) fail("validation", "请选择 SQLite 数据库文件");
      if (!input.path.startsWith("/")) fail("validation", "数据库文件需要绝对路径");
      return;
    }
    if (input.host.trim().length === 0) fail("validation", "请填写主机地址");
    checkPort("端口", input.port);
    if (input.kind === "redis") {
      const dbText = input.database.trim();
      if (dbText !== "") {
        if (!/^\d+$/.test(dbText) || Number(dbText) > 255) {
          fail("validation", "Redis 逻辑库号必须是 0 到 255 之间的整数");
        }
      }
    } else if (input.kind === "mongo") {
      const dbText = input.database.trim();
      if (dbText !== "") checkMongoDbName("默认数据库名", dbText);
      const authSrc = input.authSource?.trim() ?? "";
      if (authSrc !== "") checkMongoDbName("认证数据库（authSource）", authSrc);
    } else if (input.user.trim().length === 0) {
      fail("validation", "请填写用户名");
    }
    if (input.ssl.mode === "custom_ca" && !input.ssl.caFile) {
      fail("validation", "自定义 CA 模式需要选择一个 CA 证书文件");
    }
    if (input.ssh) {
      validateHop(input.ssh, "SSH");
      if (input.ssh.jump) {
        validateHop(input.ssh.jump, "跳板机");
        if (input.ssh.jump.jump) fail("validation", "跳板机只能有一层");
      }
    }
  };

  /** "连到哪里"的指纹：名称、颜色这些变了不算，目标和只读开关变了才算。 */
  const targetKey = (item: ConnectionInput): string =>
    item.kind === "sqlite"
      ? `sqlite:${item.readOnly}:${item.path}`
      : JSON.stringify([
          item.kind,
          item.host,
          item.port,
          item.user,
          item.database,
          item.authSource ?? "",
          item.ssl,
          item.ssh ?? null,
          item.readOnly,
        ]);

  // ---- 安全闸门（内存版）：等待确认的提议、变更历史、回收站 ----
  /** 导入、数据生成器记在卡片、历史和执行结果里的那几句摘要：一句代表 `affected` 行。 */
  interface ShownStatement {
    sql: string;
    affected: number;
  }
  interface PendingProposal {
    proposal: Proposal;
    statements: CompiledStatement[];
    /** 只有结构对比和对象管理的提议可以没有单独一张表；别的来源都有。 */
    table: MockObject | null;
    source: WriteSource;
    /** 导入、数据生成器的摘要（见 `loadDisplay`）；别的来源一句就是一条语句，不需要。 */
    shown?: ShownStatement[];
    /** 对象管理 / 跨库复制 / Redis 提议在确认时执行的内存变更（可返回输出文本）。 */
    runObject?: () => string | void;
    /** `runObject` 对应的审计类别与影响行数（默认 `ddl` / 0）。 */
    runMeta?: { kind: string; rows: number };
    /** 提议创建时的会话对象引用，重连后引用变化则作废旧提议。 */
    sessionRef?: ConnectionStatus;
  }
  const proposals = new Map<string, PendingProposal>();
  // ---- SQL 编辑器的本地存储（内存版）：查询历史、草稿、收藏、片段 ----
  /** 新的在前。 */
  const history: HistoryEntry[] = [];
  let drafts: EditorDraft[] = [];
  const favorites: Favorite[] = [];
  const snippets: Snippet[] = [];
  /** 新的在前。 */
  const changes: ChangeRecord[] = [];
  const images = new Map<string, ImageSet[]>();
  const recycle: RecycleEntry[] = [];

  const shortName = (name: string): string => name.split(".").at(-1) ?? name;
  /** 与后端的 `database_name()` 一致：SQLite 是文件名，服务型是选定的库。 */
  const databaseNameOf = (connectionId: string): string => {
    const connection = connections.find((candidate) => candidate.id === connectionId);
    if (!connection) return "";
    return connection.kind === "sqlite"
      ? (connection.path.split("/").at(-1) ?? "")
      : connection.database;
  };
  const formatTime = (millis: number): string => {
    const two = (value: number) => String(value).padStart(2, "0");
    const time = new Date(millis);
    return `${time.getFullYear()}-${two(time.getMonth() + 1)}-${two(time.getDate())} ${two(time.getHours())}:${two(time.getMinutes())}:${two(time.getSeconds())}`;
  };
  const undoableStatus = (status: ChangeRecord["status"]): boolean =>
    status === "committed" || status === "unknown";
  const changeOf = (changeId: string): ChangeRecord =>
    changes.find((record) => record.id === changeId) ?? fail("not_found", "找不到这条变更记录");
  const imagesOf = (changeId: string): ImageSet[] =>
    images.get(changeId) ?? fail("validation", "这条记录没有逐行的留底");
  const assertUndoable = (record: ChangeRecord): void => {
    if (record.status === "undone") fail("validation", "这次操作已经撤销过了");
    if (!record.undoable)
      fail("validation", "这次操作没有逐行的留底，没法一键撤销；可以看看有没有快照");
    if (!undoableStatus(record.status)) fail("validation", "这次操作没有执行成功，不需要撤销");
  };

  /**
   * 按留底生成反向的修改，顺序与后端一致：先把删掉的行放回去、再撤回新增、最后改回原值。
   * 冲突检测也一致：这一行现在必须还是写后镜像的样子，否则什么都不会改动（编译阶段就会失败）。
   */
  const reverseOf = (db: MockDatabase, sets: ImageSet[]): CompiledStatement[] => {
    const table = objectOf(db, sets[0]!.table);
    const empty = { table: table.name, updates: [], inserts: [], deletes: [] };
    const out: CompiledStatement[] = [];
    for (const set of sets) {
      if (set.kind === "delete") {
        for (const row of set.before) out.push(putBack(db, table, row));
      } else if (set.kind === "insert") {
        out.push(...compile(db, { ...empty, deletes: set.after.map((row) => ({ key: row.key })) }));
      } else {
        const updates = set.before.flatMap((before, index) => {
          const after = set.after[index];
          if (!after) return [];
          const setCells = before.cells.flatMap((cell, column) =>
            cell.kind === after.cells[column]?.kind &&
            (cell.value ?? null) === (after.cells[column]?.value ?? null)
              ? []
              : [{ column: table.columns[column]!.name, value: cell }],
          );
          return setCells.length === 0 ? [] : [{ key: after.key, set: setCells }];
        });
        if (updates.length > 0) out.push(...compile(db, { ...empty, updates }));
      }
    }
    return out;
  };

  /** 把一行原样写回表里（撤销删除、从回收站放回）：行键不变。 */
  const putBack = (db: MockDatabase, table: MockObject, row: RowRecord): CompiledStatement => {
    const dialect = db.dialect;
    const names = table.columns.filter((column) => !column.generated);
    const params = names.map((column) => row.cells[table.columns.indexOf(column)] ?? c.null());
    const sql = `INSERT INTO ${quoteTable(dialect, table.name)} (${names
      .map((column) => quoteIdent(dialect, column.name))
      .join(", ")}) VALUES (${params.map((value) => literal(dialect, value)).join(", ")})`;
    const inserted: GridRow = { key: [...row.key], cells: [...row.cells] };
    const added: GridRow[] = [];
    return {
      kind: "insert",
      sql,
      before: [],
      after: [recordOf(inserted)],
      run: () => {
        if (
          table.rows.some(
            (candidate) => JSON.stringify(candidate.key) === JSON.stringify(inserted.key),
          )
        ) {
          fail("conflict", "撤销中止：这个主键的位置上已经有别的行，什么都没有改动");
        }
        added.length = 0;
        added.push(inserted);
        table.rows.push(inserted);
      },
      undo: () => {
        for (const item of added) table.rows.splice(table.rows.indexOf(item), 1);
      },
    };
  };

  /** 执行一批语句并记进历史：任何一条失败就撤回已经执行的（事务语义）。 */
  const commit = (
    connectionId: string,
    table: MockObject,
    source: ChangeRecord["source"],
    level: Proposal["level"],
    reasons: string[],
    statements: CompiledStatement[],
    undoOf: string | null = null,
    /** 高风险的写操作靠快照保护，不提供逐行撤销（与后端的 expected_undoable 一致）。 */
    rowLevel = true,
    /** 导入、数据生成器的摘要：卡片、历史和执行结果里都是这几句，影响行数仍是全部的行。 */
    shown?: ShownStatement[],
  ): ExecutionReport => {
    const done: CompiledStatement[] = [];
    try {
      for (const statement of statements) {
        statement.run();
        done.push(statement);
      }
    } catch (err) {
      for (const statement of done.reverse()) statement.undo();
      throw err;
    }
    const kinds = (["update", "insert", "delete"] as const).filter((kind) =>
      statements.some((statement) => statement.kind === kind),
    );
    const ofKind = (kind: StatementKind) =>
      statements.filter((statement) => statement.kind === kind);
    const sets: ImageSet[] = kinds.map((kind) => ({
      table: table.name,
      columns: table.columns.map((column) => column.name),
      kind,
      before: ofKind(kind).flatMap((statement) => statement.before),
      after: ofKind(kind).flatMap((statement) => statement.after),
    }));
    // 每一行都得两头都有留底才能逐行撤销
    const undoable =
      rowLevel &&
      sets.length > 0 &&
      sets.every((set) =>
        set.kind === "update"
          ? set.before.length === set.after.length
          : set.kind === "insert"
            ? set.after.length > 0
            : set.before.length > 0,
      );
    const id = newId();
    images.set(id, sets);
    const now = Date.now();
    changes.unshift({
      id,
      connectionId,
      connectionName: connections.find((connection) => connection.id === connectionId)?.name ?? "",
      source,
      status: "committed",
      level,
      kind: kinds.length === 1 ? kinds[0]! : "mixed",
      tableName: table.name,
      statements: shown ?? statements.map((statement) => ({ sql: statement.sql, affected: 1 })),
      reasons,
      rows: statements.length,
      snapshotIds: [],
      undoable,
      undoOf,
      createdAt: now,
      finishedAt: now,
      error: null,
      undoneBy: null,
    });
    if (undoOf) {
      const original = changeOf(undoOf);
      original.undoneBy = id;
      original.status = "undone";
      // 被撤销的那次删除所删掉的行都回到了表里：回收站里对应的条目标记为已恢复
      for (const entry of recycle) {
        if (entry.changeId === undoOf && entry.restoredAt === null) {
          entry.restoredAt = now;
          entry.restoredBy = id;
        }
      }
    }
    for (const set of sets) {
      if (set.kind !== "delete") continue;
      for (const row of set.before) {
        recycle.unshift({
          id: newId(),
          changeId: id,
          connectionId,
          tableName: table.name,
          columns: set.columns,
          row,
          deletedAt: now,
          restoredAt: null,
          restoredBy: null,
        });
      }
    }
    return {
      changeId: id,
      statements: (shown ?? statements).length,
      rowsAffected: statements.length,
      undoable,
      snapshots: [],
    };
  };

  /**
   * 导入、数据生成器的卡片与变更历史里给人看的语句：与应用里同一条规矩——清空一句、写入一句（INSERT 的开头加
   * 前 5 行的样例，后面写明共多少行、在一个事务里），行再多卡片上也只有这几行。一行一条 INSERT 的话，
   * 一千行就是一千条。真正执行的还是 `compile` 出来的那一份（提议里另存着）；这里每一句带着它代表多少行。
   */
  const loadDisplay = (statements: CompiledStatement[]): ShownStatement[] => {
    const clearing = statements.filter((statement) => statement.kind === "delete");
    const inserts = statements.filter((statement) => statement.kind === "insert");
    const first = inserts[0]?.sql ?? "";
    const values = first.indexOf(" VALUES ");
    const head = values < 0 ? "" : first.slice(0, values + " VALUES ".length);
    const samples = inserts.slice(0, 5).map((statement) => {
      const tuple = Array.from(statement.sql.slice(head.length));
      return tuple.length > 120 ? `${tuple.slice(0, 120).join("")}…` : tuple.join("");
    });
    const more = inserts.length - samples.length;
    const where = clearing[0]?.sql.indexOf(" WHERE ") ?? -1;
    return [
      ...(clearing.length > 0
        ? [
            {
              sql: `${where < 0 ? clearing[0]!.sql : clearing[0]!.sql.slice(0, where)}  -- 清空现有的数据（执行时重新清点行数）`,
              affected: clearing.length,
            },
          ]
        : []),
      {
        sql: `${head}${samples.join(", ")}${more > 0 ? `，… 其余 ${more} 行写法相同` : ""}  -- 共 ${inserts.length} 行（一个事务）`,
        affected: inserts.length,
      },
    ];
  };

  /**
   * 把一份网格修改评估成提议（网格编辑与 SQL 编辑器的写语句共用这一条路）。
   * `unconditional` 为真时是无条件的 UPDATE / DELETE：后端按高风险处理，这里一样。
   */
  const proposeGrid = (
    id: string,
    changeset: TableChangeset,
    source: WriteSource,
    unconditional = false,
  ): Proposal => {
    const { db, readOnly } = sessionOf(id);
    if (readOnly) {
      fail(
        "blocked",
        "这是一个只读连接：任何来源都不能通过它修改数据。要写入请编辑连接，去掉「只读」",
      );
    }
    const statements = compile(db, changeset);
    const count = statements.length;
    const table = objectOf(db, changeset.table);
    const touchesKey =
      changeset.deletes.length > 0 ||
      changeset.updates.some((update) =>
        update.set.some((cell) => table.keyColumns?.includes(cell.column)),
      );
    // 指向这张表的子表：删除或改主键会连带改动它们，与后端一样列进涉及的表
    const children = touchesKey
      ? db.objects
          .filter((other) =>
            other.foreignKeys.some((foreignKey) => foreignKey.referencesTable === table.name),
          )
          .map((other) => other.name)
      : [];
    const cascades = children.length > 0;
    const triggers = db.extras.some(
      (extra) => extra.kind === "trigger" && extra.table === table.name,
    );
    const reason = unconditional
      ? `${changeset.updates.length > 0 ? "UPDATE" : "DELETE"} 没有 WHERE：会改到表里的每一行`
      : cascades
        ? "有级联外键指向这张表：删除或改主键会连带改动子表，只能靠整表快照保护"
        : triggers
          ? "这张表上有触发器：一次写入可能连带改动别的表，逐行撤销不完整"
          : count > thresholds.affectedRowThreshold
            ? `一次改动 ${count} 行，超过阈值 ${thresholds.affectedRowThreshold} 行`
            : null;
    const fromEditor = source === "editor";
    const firstReason =
      source === "generate" || source === "import" || source === "copy"
        ? changeset.deletes.length > 0
          ? `先清空这张表（${changeset.deletes.length} 行），再写入${
              source === "generate" ? "生成的" : source === "copy" ? "跨库复制的" : "文件里的"
            } ${changeset.inserts.length} 行；执行前留整表快照`
          : `${
              source === "generate"
                ? "用数据生成器写入"
                : source === "copy"
                  ? "跨库复制写入"
                  : "从文件导入"
            } ${changeset.inserts.length} 行，追加在现有数据之后；一个事务，任何一行出错全部回滚`
        : fromEditor
          ? changeset.inserts.length > 0
            ? "新增行：执行后读回实际生成的主键，撤销时按主键删除"
            : changeset.deletes.length > 0
              ? "按条件删除行：被删的行完整留底，可以从回收站恢复"
              : "按条件修改行：执行前把要改的行完整留底"
          : "按行键逐行修改，每条语句都必须恰好命中一行";
    // 导入、数据生成器、跨库复制：卡片上、历史里是摘要（见 loadDisplay），"预计影响"与应用里一样只数写入的行
    const shown =
      source === "generate" || source === "import" || source === "copy"
        ? loadDisplay(statements)
        : undefined;
    const proposal: Proposal = {
      id: newId(),
      connectionId: id,
      source,
      level: reason ? "l2" : "l1",
      databaseName: databaseNameOf(id),
      statements: shown ? shown.map(({ sql }) => sql) : statements.map(({ sql }) => sql),
      reasons: [firstReason, ...(reason ? [reason] : [])],
      tables: [...children, table.name],
      target: table.name,
      estimatedRows: shown?.at(-1)?.affected ?? count,
      protections: reason
        ? ["浏览器预览不留快照文件：在应用里，执行前会先留下整表快照"]
        : [
            "逐行留底：记下每一行的原值，执行后可以用 ⇧⌘Z 撤销",
            ...(statements.some((statement) => statement.kind === "delete")
              ? ["被删除的行进回收站"]
              : []),
          ],
      confirmation: reason ? "table_name" : "none",
      undoable: !reason,
      blacklisted: [],
      expiresAt: Date.now() + 10 * 60_000,
    };
    proposals.set(proposal.id, { proposal, statements, table, source, shown });
    return proposal;
  };

  /** Schema 对比的迁移脚本：按高风险出提议（卡片上的语句就是脚本里那几句）。确认时输入哪张表的名字与后端同一条
   * 规则：写了表名的语句（ALTER TABLE、CREATE INDEX … ON）全部指向同一张表就是它，不然退回输入库名。 */
  const schemaProposal = (
    id: string,
    statements: string[],
    origin: "compare" | "alter" = "compare",
  ): Proposal => {
    if (statements.some((one) => !one.trim())) fail("validation", "迁移脚本里有空的一项");
    // 表名从写了表名的语句里取（DROP INDEX 里没有表名）；带点的限定名逐段去掉引号，才是对象树里的名字
    const unquote = (name: string): string =>
      name
        .split(".")
        .map((part) => part.replace(/^["`]|["`]$/g, ""))
        .join(".");
    const written = statements.flatMap((one) => {
      const matched = /^(?:ALTER\s+TABLE|CREATE\s+(?:UNIQUE\s+)?INDEX\s+\S+\s+ON)\s+(\S+)/i.exec(
        one,
      )?.[1];
      return matched ? [unquote(matched)] : [];
    });
    // 认不出单独一张表（只有 DROP INDEX、或者各句指向不同的表）：确认时输入的是库名
    const only =
      written.length > 0 && written.every((name) => name === written[0])
        ? (written[0] ?? null)
        : null;
    const table = only === null ? null : objectOf(sessionOf(id).db, only);
    const proposal: Proposal = {
      id: newId(),
      connectionId: id,
      source: "schema",
      level: "l2",
      databaseName: databaseNameOf(id),
      statements,
      reasons: [
        origin === "compare"
          ? "按 Schema 对比的结果修改表结构：语句由应用照两张表的内省结果生成，已有的数据可能被改写或丢失"
          : "按改表对话框里的改动修改表结构：语句由应用照这张表现在的结构生成，已有的数据可能被改写或丢失",
      ],
      tables: table ? [table.name] : [],
      target: table?.name ?? null,
      estimatedRows: 0,
      protections: ["浏览器预览不留快照文件：在应用里，执行前会先留下整表快照"],
      confirmation: table ? "table_name" : "database_name",
      undoable: false,
      blacklisted: [],
      expiresAt: Date.now() + 10 * 60_000,
    };
    proposals.set(proposal.id, { proposal, statements: [], table, source: "schema" });
    return proposal;
  };

  const sessionOf = (id: string): { db: MockDatabase; readOnly: boolean } => {
    const status = sessions.get(id) ?? fail("not_connected", `连接「${id}」还没有打开，请先连接`);
    const connection =
      connections.find((candidate) => candidate.id === id) ??
      fail("not_found", `找不到连接「${id}」`);
    return { db: databaseOf(connection), readOnly: status.readOnly };
  };

  const closeSession = (id: string): void => {
    sessions.delete(id);
  };

  // ---- AI 对话的预览：按关键词决定"模型"做什么，写操作同样只有提议 ----
  const chat = createChatMock({
    newId,
    relationsOf: (id) =>
      sessionOf(id)
        .db.objects.filter((object) => object.kind === "table" || object.kind === "view")
        .map((object) => object.name),
    structureOf: (id, table) => structureOf(sessionOf(id).db, table, false),
    rowLimit: () => Math.min(thresholds.queryRowLimit, 200),
    runSelect: (id, sql) => {
      const { db } = sessionOf(id);
      const statement = parseSql(sql);
      if (statement.type !== "select") {
        fail("validation", "浏览器预览的 AI 助手只支持简单的 SELECT");
      }
      return runMockSelect(
        db,
        statement.select as MockSelect,
        Math.min(thresholds.queryRowLimit, 200),
      ).rows;
    },
    proposeSql: (id, sql) => {
      const { readOnly } = sessionOf(id);
      if (readOnly) {
        fail(
          "blocked",
          "这是一个只读连接：任何来源都不能通过它修改数据。要写入请编辑连接，去掉「只读」",
        );
      }
      const statement = parseSql(sql);
      if (
        statement.type !== "insert" &&
        statement.type !== "update" &&
        statement.type !== "delete"
      ) {
        fail("blocked", "浏览器预览的 AI 助手只提议简单的 INSERT / UPDATE / DELETE");
      }
      const changeset = changesetFor(sessionOf(id).db, statement);
      const bare =
        statement.type !== "insert" &&
        (statement.update?.where ?? statement.delete?.where ?? []).length === 0;
      return proposeGrid(id, changeset, "ai", bare);
    },
    changeOf: (id, changeId) => {
      const record = changes.find(
        (candidate) =>
          candidate.id === changeId &&
          candidate.connectionId === id &&
          candidate.source === "ai" &&
          candidate.status === "committed",
      );
      return record ? { rowsAffected: record.rows, undoable: record.undoable } : null;
    },
    listProviders: () => api.listProviders(),
    dayUsage: (providerId) =>
      api
        .providerUsage(providerId)
        .then((report) => report.today)
        .catch(() => null),
  });

  // 导入：选到的永远是内置的示例文件，提议走同一个闸门
  const importMock = createImportMock({
    tableOf: (id, table) => objectOf(sessionOf(id).db, table),
    propose: (id, changeset, source, unconditional) =>
      proposeGrid(id, changeset, source, unconditional),
  });
  // 数据生成器：规则与随机数照后端的来，提议走同一个闸门
  const generateMock = createGenerateMock({
    tableOf: (id, table) => objectOf(sessionOf(id).db, table),
    cellsOf: (id, table) => objectOf(sessionOf(id).db, table).rows.map((row) => row.cells),
    propose: (id, changeset, source, unconditional) =>
      proposeGrid(id, changeset, source, unconditional),
  });
  // Schema 对比：只读，两边的结构都取示例库的
  const schemaMock = createSchemaMock({
    structureOf: (id, table) => {
      const { db } = sessionOf(id);
      return { structure: structureOf(db, table, false), dialect: db.dialect };
    },
    // 这条连接上的索引名；哪一些算被占用，按方言在 mockSchema 里划范围
    indexNamesOf: (id) =>
      sessionOf(id)
        .db.objects.flatMap((object) => object.indexes)
        .map((index) => index.name),
  });

  // 可视化改表：拼计划的规则与后端的来，提议走迁移脚本那条路（来源同样记为"结构对比"）
  const alterMock = createAlterMock({
    structureOf: (id, table) => {
      const { db } = sessionOf(id);
      return { structure: structureOf(db, table, false), dialect: db.dialect };
    },
    // 外键只能引用这条连接上确实是表的对象
    tablesOf: (id) => {
      const { db } = sessionOf(id);
      return db.objects
        .filter((object) => object.kind === "table")
        .map((object) => ({
          name: object.name,
          columns: structureOf(db, object.name, false).columns.map((column) => column.name),
        }));
    },
    indexNamesOf: (id) =>
      sessionOf(id)
        .db.objects.flatMap((object) => object.indexes)
        .map((index) => index.name),
    propose: (id, statements) => {
      if (sessionOf(id).readOnly) {
        fail(
          "blocked",
          "这是一个只读连接：任何来源都不能通过它修改数据。要写入请编辑连接，去掉「只读」",
        );
      }
      return schemaProposal(id, statements, "alter");
    },
  });

  const defaultScopeOf = (id: string): string | null => {
    const { db } = sessionOf(id);
    if (db.dialect === "postgres") return "public";
    if (db.dialect === "mssql") return "dbo";
    if (db.dialect !== "mysql") return null;
    const connection = connections.find((one) => one.id === id);
    return connection?.kind === "mysql" ? connection.database : null;
  };

  // ER 图：只读，表和外键都取示例库的，布局与后端同一个算法
  const erMock = createErMock({
    tablesOf: (id) => {
      const { db } = sessionOf(id);
      return {
        layered: db.dialect !== "sqlite",
        tables: db.objects
          .filter((object) => object.kind === "table")
          .map((object) => ({ name: object.name, structure: structureOf(db, object.name, false) })),
      };
    },
    // 默认库 / 模式：PostgreSQL 是 public，MySQL 是连接时选的库，SQLite 没有这一层
    defaultScopeOf,
  });

  const ddlKeyOf = (object: DbObject): string =>
    object.signature !== undefined
      ? `${object.kind}:${object.table ?? ""}:${object.name}(${object.signature})`
      : `${object.kind}:${object.table ?? ""}:${object.name}`;

  const sameExtra = (a: DbObject, b: DbObject): boolean =>
    a.kind === b.kind &&
    a.name === b.name &&
    (a.table ?? null) === (b.table ?? null) &&
    (a.signature ?? null) === (b.signature ?? null);

  // 对象管理（视图 / 触发器 / 函数 / 存储过程）：与后端共享对账样例，确认后在示例库里真正增删改
  const objectsMock = createObjectsMock({
    dialectOf: (id) => sessionOf(id).db.dialect,
    readOnlyOf: (id) => sessionOf(id).readOnly,
    defaultSchemaOf: defaultScopeOf,
    listObjectsOf: (id) => {
      const { db } = sessionOf(id);
      return [
        ...db.objects.map((object): DbObject => ({ kind: object.kind, name: object.name })),
        ...db.extras.map((extra) => ({ ...extra })),
      ];
    },
    ddlOf: (id, object) => {
      const { db } = sessionOf(id);
      if (object.kind === "table" || object.kind === "view") {
        return objectOf(db, object.name).ddl;
      }
      return (
        db.ddls[ddlKeyOf(object)] ??
        db.ddls[`${object.kind}:${object.name}`] ??
        fail("not_found", `找不到对象「${object.name}」的定义`)
      );
    },
    createObject: (id, object, ddl) => {
      const { db } = sessionOf(id);
      if (object.kind === "view") {
        const existing = db.objects.find((o) => o.kind === "view" && o.name === object.name);
        if (existing) {
          existing.ddl = ddl;
        } else {
          db.objects.push({
            kind: "view",
            name: object.name,
            columns: [],
            indexes: [],
            foreignKeys: [],
            ddl,
            keyColumns: null,
            autoincrement: false,
            rows: [],
          });
        }
        return;
      }
      if (!db.extras.some((item) => sameExtra(item, object))) {
        db.extras.push({ ...object });
      }
      db.ddls[ddlKeyOf(object)] = ddl;
    },
    replaceObject: (id, object, ddl) => {
      const { db } = sessionOf(id);
      if (object.kind === "view") {
        objectOf(db, object.name).ddl = ddl;
        return;
      }
      db.ddls[ddlKeyOf(object)] = ddl;
    },
    dropObject: (id, object) => {
      const { db } = sessionOf(id);
      if (object.kind === "view") {
        const idx = db.objects.findIndex((o) => o.kind === "view" && o.name === object.name);
        if (idx >= 0) db.objects.splice(idx, 1);
        return;
      }
      const idx = db.extras.findIndex((item) => sameExtra(item, object));
      if (idx >= 0) db.extras.splice(idx, 1);
      delete db.ddls[ddlKeyOf(object)];
    },
    registerObjectProposal: ({
      connectionId,
      statements,
      reasons,
      target,
      tables,
      protections,
      run,
    }) => {
      const databaseName = databaseNameOf(connectionId);
      const short = shortName(target);
      const confirmation = short && short !== databaseName ? "table_name" : "database_name";
      const proposal: Proposal = {
        id: newId(),
        connectionId,
        source: "object",
        level: "l2",
        databaseName,
        statements,
        reasons,
        tables,
        target,
        estimatedRows: 0,
        protections,
        confirmation,
        undoable: false,
        blacklisted: [],
        expiresAt: Date.now() + 10 * 60_000,
      };
      proposals.set(proposal.id, {
        proposal,
        statements: [],
        table: null,
        source: "object",
        runObject: run,
      });
      return proposal;
    },
  });

  // 跨库复制与类型映射：与后端共享对账样例，确认后在示例库里真正建表与写入行
  const copyMock = createCopyMock({
    dialectOf: (id) => sessionOf(id).db.dialect,
    readOnlyOf: (id) => sessionOf(id).readOnly,
    defaultSchemaOf: defaultScopeOf,
    listObjectsOf: (id) => {
      const { db } = sessionOf(id);
      return [
        ...db.objects.map((object): DbObject => ({ kind: object.kind, name: object.name })),
        ...db.extras.map((extra) => ({ ...extra })),
      ];
    },
    structureOf: (id, table) => structureOf(sessionOf(id).db, table, false),
    rowsOf: (id, table) => {
      const found = objectOf(sessionOf(id).db, table);
      const sourceRows = found.derive ? found.derive() : found.rows;
      return sourceRows.map((row) => row.cells.map((cell) => ({ ...cell })));
    },
    createTable: (id, spec) => {
      const { db } = sessionOf(id);
      const keyColumns =
        spec.keyColumns ??
        (db.dialect === "sqlite" ? ["rowid"] : db.dialect === "postgres" ? ["ctid"] : null);
      db.objects.push({
        kind: "table",
        name: spec.name,
        columns: spec.columns.map((c) => ({
          name: c.name,
          declaredType: c.declaredType,
          nullable: c.nullable,
          primaryKey: c.primaryKey,
          primaryKeyPosition: c.primaryKeyPosition,
          generated: false,
          cellKind: c.cellKind,
        })),
        indexes: spec.keyColumns
          ? [{ name: "PRIMARY", unique: true, origin: "pk", columns: [...spec.keyColumns] }]
          : [],
        foreignKeys: [],
        ddl: spec.ddl,
        keyColumns,
        autoincrement: false,
        rows: [],
      });
    },
    registerCreateProposal: ({ connectionId, statements, reasons, target, run }) => {
      const { db } = sessionOf(connectionId);
      const databaseName = databaseNameOf(connectionId);
      const display =
        db.dialect === "sqlite"
          ? target
          : target.includes(".")
            ? target.slice(target.indexOf(".") + 1)
            : target;
      const useTable = Boolean(display && display !== databaseName);
      const confirmation = useTable ? "table_name" : "database_name";
      const proposal: Proposal = {
        id: newId(),
        connectionId,
        source: "copy",
        level: "l2",
        databaseName,
        statements,
        reasons,
        tables: [target],
        target,
        estimatedRows: 0,
        protections: ["在事务中执行建表语句，失败时自动回滚"],
        confirmation,
        confirmationPhrase: useTable ? display : databaseName,
        undoable: false,
        blacklisted: [],
        expiresAt: Date.now() + 10 * 60_000,
      };
      proposals.set(proposal.id, {
        proposal,
        statements: [],
        table: null,
        source: "copy",
        runObject: run,
      });
      return proposal;
    },
    proposeData: (id, changeset, source, replaceAll) => {
      const { db, readOnly } = sessionOf(id);
      if (readOnly) {
        fail(
          "blocked",
          "这是一个只读连接：任何来源都不能通过它修改数据。要写入请编辑连接，去掉「只读」",
        );
      }
      const table = objectOf(db, changeset.table);
      // 无主键且无隐式行号的表（例如 MySQL 无主键表）：与后端一致走 L2 快照保护，不经按行键 compile
      if (table.keyColumns === null) {
        const databaseName = databaseNameOf(id);
        const display =
          db.dialect === "sqlite"
            ? table.name
            : table.name.includes(".")
              ? table.name.slice(table.name.indexOf(".") + 1)
              : table.name;
        const useTable = Boolean(display && display !== databaseName);
        const tableName = quoteTable(db.dialect, table.name);
        const colNames = (changeset.inserts[0]?.values ?? [])
          .map((v) => quoteIdent(db.dialect, v.column))
          .join(", ");
        const statements: string[] = [];
        if (replaceAll) {
          statements.push(
            `DELETE FROM ${tableName}  -- 清空现有的数据（当前 ${table.rows.length} 行）`,
          );
        }
        statements.push(
          `INSERT INTO ${tableName} (${colNames}) VALUES (…)  -- 共 ${changeset.inserts.length} 行（一个事务）`,
        );
        const reasons = [
          replaceAll
            ? `先清空这张表（${table.rows.length} 行），再写入跨库复制的 ${changeset.inserts.length} 行；执行前留整表快照`
            : `跨库复制写入 ${changeset.inserts.length} 行，追加在现有数据之后；一个事务，任何一行出错全部回滚`,
          "这张表没有主键，也没有可用的行号：只能靠整表快照保护",
        ];
        const proposal: Proposal = {
          id: newId(),
          connectionId: id,
          source,
          level: "l2",
          databaseName,
          statements,
          reasons,
          tables: [table.name],
          target: table.name,
          estimatedRows: changeset.inserts.length,
          protections: ["浏览器预览不留快照文件：在应用里，执行前会先留下整表快照"],
          confirmation: useTable ? "table_name" : "database_name",
          confirmationPhrase: useTable ? display : databaseName,
          undoable: false,
          blacklisted: [],
          expiresAt: Date.now() + 10 * 60_000,
        };
        proposals.set(proposal.id, {
          proposal,
          statements: [],
          table,
          source,
          runMeta: { kind: "insert", rows: changeset.inserts.length },
          runObject: () => {
            if (replaceAll) table.rows.length = 0;
            for (const ins of changeset.inserts) {
              const cells = table.columns.map(() => c.null());
              for (const entry of ins.values) {
                const idx = table.columns.findIndex((col) => col.name === entry.column);
                if (idx >= 0) cells[idx] = entry.value;
              }
              table.rows.push({ key: [], cells });
            }
          },
        });
        return proposal;
      }
      if (!replaceAll) return proposeGrid(id, changeset, source, false);
      const existingDeletes = table.rows
        .filter((r) => r.key.length > 0)
        .map((r) => ({ key: r.key }));
      return proposeGrid(
        id,
        {
          ...changeset,
          deletes: existingDeletes,
        },
        source,
        true,
      );
    },
  });

  // 外部备份入口：与后端共享命令预览对账样例，只读导出，不修改示例库
  const backupMock = createBackupMock({
    configOf: (id) => {
      sessionOf(id);
      return connections.find((c) => c.id === id) ?? fail("not_found", `找不到连接「${id}」`);
    },
    databaseNameOf,
    objectsOf: (id) => {
      const { db } = sessionOf(id);
      return [
        ...db.objects.map((object): DbObject => ({ kind: object.kind, name: object.name })),
        ...db.extras.map((extra) => ({ ...extra })),
      ];
    },
  });

  const redisMock = createRedisMock({
    assertConnected: (connectionId) => {
      const status =
        sessions.get(connectionId) ??
        fail("not_connected", `连接「${connectionId}」还没有打开，请先连接`);
      const conn =
        connections.find((candidate) => candidate.id === connectionId) ??
        fail("not_found", `找不到连接「${connectionId}」`);
      if (conn.kind !== "redis") fail("validation", "这条连接不是 Redis 数据源");
      const initialDb = Number(conn.database.trim() || "0");
      return {
        readOnly: status.readOnly,
        initialDb:
          Number.isInteger(initialDb) && initialDb >= 0 && initialDb <= 255 ? initialDb : 0,
      };
    },
    registerProposal: ({ connectionId, dbIndex, spec, statements, run }) => {
      const databaseName = `db${dbIndex}`;
      let confirmation: Proposal["confirmation"] = "none";
      let confirmationPhrase: string | undefined;
      if (spec.level === "l2") {
        if (spec.explicitPhrase) {
          confirmation = "database_name";
          confirmationPhrase = spec.explicitPhrase;
        } else if (
          spec.targetKey &&
          spec.targetKey.trim() === spec.targetKey &&
          !Array.from(spec.targetKey).some((ch) => {
            const code = ch.charCodeAt(0);
            return code <= 0x1f || code === 0x7f;
          })
        ) {
          confirmation = "table_name";
          confirmationPhrase = spec.targetKey;
        } else {
          confirmation = "database_name";
          confirmationPhrase = databaseName;
        }
      } else if (spec.level === "l3") {
        confirmation = "database_name";
        confirmationPhrase = spec.explicitPhrase ?? databaseName;
      }
      const tables =
        spec.affectedKeys.length > 0 ? spec.affectedKeys : spec.targetKey ? [spec.targetKey] : [];
      const proposal: Proposal = {
        id: newId(),
        connectionId,
        source: "redis",
        level: spec.level,
        databaseName,
        statements,
        reasons: spec.reasons,
        tables,
        target: spec.targetKey,
        estimatedRows: 1,
        protections: [
          `执行前先写入本地审计历史，并核对当前会话仍位于 ${databaseName}`,
          "Redis 写操作无自动事务回滚与一键撤销，请确认命令与目标键后再执行",
        ],
        confirmation,
        confirmationPhrase,
        undoable: false,
        blacklisted: [],
        expiresAt: Date.now() + 10 * 60_000,
      };
      proposals.set(proposal.id, {
        proposal,
        statements: [],
        table: null,
        source: "redis",
        runObject: run,
        runMeta: { kind: spec.kind, rows: 1 },
        sessionRef: sessions.get(connectionId),
      });
      return proposal;
    },
  });

  const mongoMock = createMongoMock({
    assertConnected: (connectionId) => {
      const status =
        sessions.get(connectionId) ??
        fail("not_connected", `连接「${connectionId}」还没有打开，请先连接`);
      const conn =
        connections.find((candidate) => candidate.id === connectionId) ??
        fail("not_found", `找不到连接「${connectionId}」`);
      if (conn.kind !== "mongo") fail("validation", "这条连接不是 MongoDB 数据源");
      return {
        readOnly: status.readOnly,
        defaultDb: conn.database.trim() || "shop",
      };
    },
    registerProposal: ({ connectionId, spec, run }) => {
      let confirmation: Proposal["confirmation"] = "none";
      let confirmationPhrase: string | undefined;
      if (spec.level === "l2") {
        if (spec.explicitPhrase) {
          confirmation = "database_name";
          confirmationPhrase = spec.explicitPhrase;
        } else if (
          spec.collection.length > 0 &&
          spec.collection.trim() === spec.collection &&
          !Array.from(spec.collection).some((ch) => {
            const code = ch.charCodeAt(0);
            return code <= 0x1f || code === 0x7f;
          })
        ) {
          confirmation = "table_name";
          confirmationPhrase = spec.collection;
        } else {
          confirmation = "database_name";
          confirmationPhrase = spec.database;
        }
      } else if (spec.level === "l3") {
        confirmation = "database_name";
        confirmationPhrase = spec.explicitPhrase ?? spec.database;
      }
      const proposal: Proposal = {
        id: newId(),
        connectionId,
        source: "mongo",
        level: spec.level,
        databaseName: spec.database,
        statements: spec.statements,
        reasons: spec.reasons,
        tables: spec.tables,
        target: spec.target,
        estimatedRows: spec.estimatedRows,
        protections: [
          `执行前先写入本地审计历史，目标集合为 ${spec.target}`,
          "MongoDB 写操作无自动一键撤销，请确认目标库、集合与文档内容后再执行",
        ],
        confirmation,
        confirmationPhrase,
        undoable: false,
        blacklisted: [],
        expiresAt: Date.now() + 10 * 60_000,
      };
      proposals.set(proposal.id, {
        proposal,
        statements: [],
        table: null,
        source: "mongo",
        runObject: run,
        runMeta: { kind: spec.kind, rows: spec.estimatedRows },
        sessionRef: sessions.get(connectionId),
      });
      return proposal;
    },
  });

  const api: IpcApi = {
    ...createProviderMock(newId),
    ...backupMock,
    ...chat,
    ...copyMock,
    metadataCache: async (action) => {
      if (action === "enable") cacheEnabled = true;
      if (action === "disable") cacheEnabled = false;
      if (action === "clear" || action === "disable") metadataPreviews.clear();
      return {
        enabled: cacheEnabled,
        entries: metadataPreviews.size,
        bytes: [...metadataPreviews.values()].reduce(
          (n, p) => n + new TextEncoder().encode(JSON.stringify(p.data)).length,
          0,
        ),
      };
    },
    metadataPreview: async (id, kind) => {
      sessionOf(id);
      return metadataPreviews.get(kind + ":" + id) ?? null;
    },
    metadataForget: async (id) => forgetPreview(id),
    erDiagram: async (id, scope, filter, revision) => {
      const data = await erMock.erDiagram(id, scope, filter);
      if (cacheEnabled && revision !== undefined && scope === null && filter === null) {
        metadataPreviews.set("diagram:" + id, { kind: "diagram", data });
      }
      return data;
    },
    ...generateMock,
    ...importMock,
    ...mongoMock,
    ...objectsMock,
    ...redisMock,
    ...schemaMock,
    ...alterMock,
    getAppInfo: async () => ({
      name: "DBHarbor",
      version: APP_VERSION,
      os: "browser",
      arch: "web",
      appDataDir: "",
      uptimeSecs: Math.floor(performance.now() / 1000),
    }),

    pickExistingSqlite: async () => {
      await delay();
      // 预览模式里没有真实的文件可以选：一律指向示例数据库
      ensureDemo();
      return DEMO_PATH;
    },
    pickNewSqlite: async () => {
      await delay();
      return "/Users/demo/Documents/未命名.db";
    },
    createSqliteFile: async (path) => {
      await delay();
      if (databases.has(path)) fail("validation", `文件已存在：${path}`);
      databases.set(path, emptyDatabase());
    },
    pickCertificateFile: async () => {
      await delay();
      return "/Users/demo/certs/internal-ca.pem";
    },
    pickPrivateKeyFile: async () => {
      await delay();
      return "/Users/demo/.ssh/id_ed25519";
    },

    listConnections: async () => {
      await delay();
      return connections.map((connection) => ({ ...connection }));
    },
    // 预览模式没有钥匙串：凭据收下就丢，不保存也不校验
    saveConnection: async (input, secrets) => {
      await delay();
      void secrets;
      validate(input);
      const name = input.name.trim();
      let config: ConnectionConfig;
      if (input.id) {
        const index = connections.findIndex((candidate) => candidate.id === input.id);
        if (index < 0) fail("not_found", `找不到连接「${input.id}」`);
        const existing = connections[index] as ConnectionConfig;
        // 目标或只读设置变了，旧会话就不再对应现在的配置
        if (targetKey(existing) !== targetKey(input) || secrets) forgetPreview(existing.id);
        if (targetKey(existing) !== targetKey(input)) closeSession(existing.id);
        config = {
          ...input,
          id: existing.id,
          name,
          color: input.color,
          createdAt: existing.createdAt,
        };
        connections[index] = config;
      } else {
        config = { ...input, name, id: newId(), createdAt: Date.now() };
        connections.push(config);
      }
      return { ...config, color: config.color ?? undefined };
    },
    duplicateConnection: async (id) => {
      await delay();
      const source =
        connections.find((candidate) => candidate.id === id) ??
        fail("not_found", `找不到连接「${id}」`);
      const copy: ConnectionConfig = {
        ...source,
        id: newId(),
        name: `${source.name} 副本`,
        favorite: false,
        createdAt: Date.now(),
      };
      connections.push(copy);
      return { ...copy };
    },
    deleteConnection: async (id) => {
      await delay();
      const index = connections.findIndex((candidate) => candidate.id === id);
      if (index < 0) fail("not_found", `找不到连接「${id}」`);
      connections.splice(index, 1);
      forgetPreview(id);
      closeSession(id);
    },
    testConnection: async (input): Promise<TestReport> => {
      await delay();
      validate(input);
      if (input.kind === "redis") {
        return {
          engine: MOCK_ENGINES.redis,
          tables: 0,
          views: 0,
          keys: input.id ? redisMock.keyCountOf(input.id) : 6,
        };
      }
      if (input.kind === "mongo") {
        return {
          engine: MOCK_ENGINES.mongo,
          tables: 0,
          views: 0,
          collections: input.id ? mongoMock.collectionCountOf(input.id, input.database) : 3,
        };
      }
      const db = databaseOf(input);
      return {
        engine: MOCK_ENGINES[input.kind],
        tables: db.objects.filter((object) => object.kind === "table").length,
        views: db.objects.filter((object) => object.kind === "view").length,
      };
    },
    connectDatabase: async (id) => {
      await delay();
      const connection =
        connections.find((candidate) => candidate.id === id) ??
        fail("not_found", `找不到连接「${id}」`);
      if (connection.kind !== "redis" && connection.kind !== "mongo") databaseOf(connection);
      const status: ConnectionStatus = {
        metadataCache: cacheEnabled && connection.kind !== "redis" && connection.kind !== "mongo",
        engine: MOCK_ENGINES[connection.kind],
        readOnly: connection.readOnly,
      };
      sessions.set(id, status);
      return status;
    },
    disconnectDatabase: async (id) => {
      closeSession(id);
    },

    listObjects: async (id, revision) => {
      await delay();
      const { db } = sessionOf(id);
      const data = [
        ...db.objects.map((object): DbObject => ({ kind: object.kind, name: object.name })),
        ...db.extras.map((extra) => ({ ...extra })),
      ];
      if (cacheEnabled && revision !== undefined)
        metadataPreviews.set("objects:" + id, { kind: "objects", data });
      return data;
    },
    tableStructure: async (id, table) => {
      await delay();
      const { db, readOnly } = sessionOf(id);
      const structure = structureOf(db, table, readOnly);
      return {
        ...structure,
        columns: structure.columns.map((item) => ({ ...item })),
        keyColumns: structure.keyColumns ? [...structure.keyColumns] : undefined,
      };
    },
    objectDdl: async (id, object) => {
      await delay();
      const { db } = sessionOf(id);
      if (object.kind === "table" || object.kind === "view") {
        const found = objectOf(db, object.name);
        return found.ddl;
      }
      return (
        db.ddls[ddlKeyOf(object)] ??
        db.ddls[`${object.kind}:${object.name}`] ??
        fail("not_found", `找不到对象「${object.name}」的定义`)
      );
    },
    jobProgress: async () => null,
    jobCancel: async () => false,
    joinPreview: async () => fail("validation", "联合查询需要桌面版连接真实数据库。"),
    bulkExport: async () =>
      fail("validation", "全量导出需要桌面版连接真实数据库。浏览器预览不会创建文件。"),
    queryRows: async (id, query) => {
      await delay(120);
      const { db } = sessionOf(id);
      return runQuery(db, query);
    },
    // 安全闸门：与后端一样，写入都要先提议、再确认；确认时按当前的数据执行，留底可供撤销
    safetyProposeGrid: async (id, changeset) => proposeGrid(id, changeset, "grid_edit"),
    safetyRunSql: async (id, source, sql, params) => {
      await delay();
      const { db, readOnly } = sessionOf(id);
      if (params.length > 0) {
        fail("validation", "浏览器预览不支持带参数的语句：请把值直接写进语句里");
      }
      const statement = parseSql(sql);
      const blockedByGate = (): never =>
        fail("blocked", statement.reason ?? "这条语句不允许在这里执行");
      if (statement.type === "unsupported") {
        // 事务控制、会话参数这类语句在后端也是一律拒绝的；其余的只是预览不支持
        if (
          /^(BEGIN|COMMIT|ROLLBACK|SAVEPOINT|START|SET|RESET|USE|COPY|ATTACH)\b/i.test(sql.trim())
        ) {
          return blockedByGate();
        }
        fail(
          "validation",
          `浏览器预览不支持这条语句：${statement.reason ?? "只支持简单的 SELECT / INSERT / UPDATE / DELETE / EXPLAIN"}`,
        );
      }
      if (statement.type === "select" || statement.type === "explain") {
        const select = statement.select as MockSelect;
        return {
          kind: "results",
          results: [
            statement.type === "explain"
              ? mockExplain(db.dialect, select, statement.analyze === true)
              : runMockSelect(db, select, thresholds.queryRowLimit).rows,
          ],
        };
      }
      // 写语句：与后端一样只出提议（AI 来源的提议同样要用户在卡片上确认）；只读连接上写不了
      if (readOnly) {
        fail(
          "blocked",
          "这是一个只读连接：任何来源都不能通过它修改数据。要写入请编辑连接，去掉「只读」",
        );
      }
      const changeset = changesetFor(db, statement);
      const bare =
        statement.type !== "insert" &&
        (statement.update?.where ?? statement.delete?.where ?? []).length === 0;
      return {
        kind: "proposal",
        proposal: proposeGrid(id, changeset, source, bare),
      };
    },
    // Schema 对比的迁移脚本：提议照出（卡片上逐句可读），但示例库是固定的，确认时不执行
    safetyProposeSchema: async (id, statements) => {
      await delay();
      if (sessionOf(id).readOnly) {
        fail(
          "blocked",
          "这是一个只读连接：任何来源都不能通过它修改数据。要写入请编辑连接，去掉「只读」",
        );
      }
      return schemaProposal(id, statements);
    },
    safetyProposeRestore: async () => {
      await delay();
      fail("not_found", "浏览器预览不留快照文件");
    },
    safetyConfirm: async (proposalId, ack) => {
      await delay(150);
      const pending =
        proposals.get(proposalId) ??
        fail("proposal_expired", "这次操作已经不在等待确认了（已确认过、已超时）。请重新发起");
      if (pending.source === "schema") {
        fail(
          "validation",
          "浏览器预览里不执行结构变更（示例库是固定的）；在应用里，这一步经同一个安全闸门执行",
        );
      }
      // 提议是一次性的：不管成败都不再有效
      proposals.delete(proposalId);
      if (pending.proposal.expiresAt < Date.now()) {
        fail("proposal_expired", "这次操作已经不在等待确认了（已确认过、已超时）。请重新发起");
      }
      const conn = connections.find((candidate) => candidate.id === pending.proposal.connectionId);
      if (conn?.readOnly) {
        fail(
          "blocked",
          "这是一个只读连接：任何来源都不能通过它修改数据。要写入请编辑连接，去掉「只读」",
        );
      }
      if (
        pending.sessionRef &&
        sessions.get(pending.proposal.connectionId) !== pending.sessionRef
      ) {
        fail("proposal_expired", "连接已重新建立，旧提议已作废，请重新发起操作");
      }
      if (pending.runObject) {
        const expected =
          pending.proposal.confirmation === "none"
            ? null
            : (pending.proposal.confirmationPhrase ??
              (pending.proposal.confirmation === "table_name"
                ? shortName(pending.proposal.target ?? "")
                : pending.proposal.databaseName));
        if (expected !== null && ack?.phrase?.trim() !== expected) {
          fail("confirmation", "输入的名字与要确认的名字不一致，什么都没有执行");
        }
        const id = newId();
        const now = Date.now();
        const kind = pending.runMeta?.kind ?? "ddl";
        const rows = pending.runMeta?.rows ?? 0;
        const baseRecord: Omit<ChangeRecord, "status" | "error"> = {
          id,
          connectionId: pending.proposal.connectionId,
          connectionName: conn?.name ?? "",
          source: pending.source,
          level: pending.proposal.level,
          kind,
          tableName: pending.proposal.target,
          statements: pending.proposal.statements.map((sql, idx, all) => ({
            sql,
            affected: idx === all.length - 1 ? rows : 0,
          })),
          reasons: pending.proposal.reasons,
          rows,
          snapshotIds: [],
          undoable: false,
          undoOf: null,
          createdAt: now,
          finishedAt: now,
          undoneBy: null,
        };
        try {
          const output = pending.runObject();
          changes.unshift({ ...baseRecord, status: "committed", error: null });
          return {
            changeId: id,
            statements: pending.proposal.statements.length,
            rowsAffected: rows,
            undoable: false,
            snapshots: [],
            ...(typeof output === "string" ? { output } : {}),
          };
        } catch (err) {
          changes.unshift({
            ...baseRecord,
            status: "failed",
            rows: 0,
            error: err instanceof Error ? err.message : String(err),
          });
          throw err;
        }
      }
      const table = pending.table ?? fail("validation", "这次操作认不出单独一张目标表");
      const expected =
        pending.proposal.confirmation === "table_name" ? shortName(table.name) : null;
      if (expected !== null && ack?.phrase?.trim() !== expected) {
        fail("confirmation", "输入的名字与要确认的名字不一致，什么都没有执行");
      }
      return commit(
        pending.proposal.connectionId,
        table,
        pending.source,
        pending.proposal.level,
        pending.proposal.reasons,
        pending.statements,
        null,
        pending.proposal.undoable,
        pending.shown,
      );
    },
    safetyDiscard: async (proposalId) => {
      await delay();
      proposals.delete(proposalId);
    },
    safetyUndo: async (changeId) => {
      await delay(150);
      const record = changeOf(changeId);
      assertUndoable(record);
      const { db, readOnly } = sessionOf(record.connectionId);
      if (readOnly) fail("blocked", "这是一个只读连接：任何来源都不能通过它修改数据");
      const sets = imagesOf(changeId);
      return commit(
        record.connectionId,
        objectOf(db, sets[0]!.table),
        "undo",
        "l1",
        [`撤销 ${formatTime(record.createdAt)} 的那次写入`],
        reverseOf(db, sets),
        record.id,
      );
    },
    safetyLastUndoable: async (id) => {
      await delay();
      return (
        changes.find(
          (record) =>
            record.connectionId === id &&
            record.undoable &&
            !record.undoneBy &&
            undoableStatus(record.status),
        ) ?? null
      );
    },
    safetyReverseScript: async (changeId) => {
      await delay();
      const record = changeOf(changeId);
      assertUndoable(record);
      const { db } = sessionOf(record.connectionId);
      return reverseOf(db, imagesOf(changeId))
        .map((statement) => `${statement.sql};`)
        .join("\n");
    },
    safetyRecycle: async (id) => {
      await delay();
      // 已经放回去的不列出来（与后端一致）
      return recycle.filter((entry) => entry.connectionId === id && entry.restoredAt === null);
    },
    safetyRecycleRestore: async (entryId) => {
      await delay(150);
      const entry = recycle.find((candidate) => candidate.id === entryId);
      if (!entry) fail("not_found", "回收站里没有这一行");
      if (entry.restoredAt !== null) fail("validation", "这一行已经放回原表了");
      const { db, readOnly } = sessionOf(entry.connectionId);
      if (readOnly) fail("blocked", "这是一个只读连接：任何来源都不能通过它修改数据");
      const table = objectOf(db, entry.tableName);
      if (entry.columns.length !== table.columns.length) {
        fail("validation", `「${entry.tableName}」的列和回收时不一样了，这一行放不回去`);
      }
      const report = commit(
        entry.connectionId,
        table,
        "restore",
        "l1",
        ["把回收站里的一行放回原表"],
        [putBack(db, table, entry.row)],
      );
      entry.restoredAt = Date.now();
      entry.restoredBy = report.changeId;
      return report;
    },
    safetySnapshots: async () => {
      await delay();
      return [];
    },
    safetySnapshotHeader: async () => {
      await delay();
      fail("not_found", "浏览器预览不留快照文件");
    },
    safetyDeleteSnapshot: async () => {
      await delay();
      fail("not_found", "浏览器预览不留快照文件");
    },
    safetyHistory: async (connectionId, limit) => {
      await delay();
      return changes
        .filter((record) => !connectionId || record.connectionId === connectionId)
        .slice(0, Math.max(0, limit ?? 200));
    },
    safetyChangeDetail: async (changeId) => {
      await delay();
      return { ...changeOf(changeId), images: imagesOf(changeId) };
    },
    safetyUsage: async (): Promise<StorageUsage> => {
      await delay();
      return { auditBytes: 0, snapshotBytes: 0, changes: changes.length, snapshots: 0 };
    },
    safetyPrune: async (): Promise<StorageReport> => {
      await delay();
      return { removedSnapshots: 0, removedChanges: 0, stillOverLimit: false };
    },

    // 安全阈值：范围校验与后端一致
    getSafetyThresholds: async () => {
      await delay();
      return { ...thresholds };
    },
    saveSafetyThresholds: async (next) => {
      await delay();
      const problem = thresholdsProblem(next, t);
      if (problem) fail("validation", problem);
      thresholds = { ...next };
    },
    getConnectionSafetyThresholds: async (id): Promise<ConnectionSafetyThresholds> => {
      await delay();
      if (!connections.some((candidate) => candidate.id === id)) {
        fail("not_found", `找不到连接「${id}」`);
      }
      return { thresholds: { ...thresholds }, over: { ...thresholdOverrides.get(id) } };
    },
    saveConnectionSafetyThresholds: async (id, over) => {
      await delay();
      if (!connections.some((candidate) => candidate.id === id)) {
        fail("not_found", `找不到连接「${id}」`);
      }
      if (over) {
        const problem = thresholdsProblem(over, t);
        if (problem) fail("validation", problem);
        if (Object.keys(over).length > 0) {
          thresholdOverrides.set(id, { ...over });
          return;
        }
      }
      thresholdOverrides.delete(id);
    },

    // SQL 编辑器：拆分与补全用的结构只读；执行语句走上面的 safetyRunSql
    editorSplit: async (id, sql) => {
      await delay(30);
      if (!connections.some((candidate) => candidate.id === id)) {
        fail("not_found", `找不到连接「${id}」`);
      }
      return splitSql(sql);
    },
    editorSchema: async (id) => {
      await delay();
      const { db } = sessionOf(id);
      return db.objects.map((object): SchemaEntry => ({
        kind: object.kind,
        name: object.name,
        columns: object.columns.map((column) => column.name),
      }));
    },
    editorDefaultSchema: async (id) => {
      await delay();
      sessionOf(id);
      const connection = connections.find((candidate) => candidate.id === id);
      // 与真实数据库一致：MySQL 报当前库，PostgreSQL 报 public，SQL Server 报 dbo
      if (connection?.kind === "postgres") return "public";
      if (connection?.kind === "mssql") return "dbo";
      return connection?.kind === "mysql" ? connection.database : null;
    },
    // 预览里没有保存对话框：给一个假的路径，导出时按与后端同口径的校验与格式算出报告
    pickExportFile: async (fileName) => ({
      path: `/Users/demo/Downloads/${fileName}`,
      overwrite: false,
    }),
    editorExport: async (request, rows) => {
      await delay();
      const cfg = request.connectionId
        ? connections.find((c) => c.id === request.connectionId)
        : undefined;
      return mockEditorExport(request, rows, cfg);
    },
    tableExport: async (request) => {
      await delay(90);
      const { db } = sessionOf(request.connectionId);
      const config = connections.find((c) => c.id === request.connectionId);
      if (!config) fail("not_found", `找不到连接「${request.connectionId}」`);
      const table = objectOf(db, request.table);
      return mockTableExport(
        request,
        config,
        table.columns.map((c) => c.name),
        table.rows.map((r) => r.cells),
      );
    },
    editorHistory: async (connectionId, search) => {
      await delay();
      const needle = search.trim().toLowerCase();
      return history
        .filter(
          (entry) =>
            (!connectionId || entry.connectionId === connectionId) &&
            (!needle || entry.sql.toLowerCase().includes(needle)),
        )
        .slice(0, 500)
        .map((entry) => ({ ...entry }));
    },
    editorHistoryAdd: async (entry) => {
      await delay();
      const stored: HistoryEntry = { ...entry, id: newId(), createdAt: Date.now() };
      history.unshift(stored);
      return { ...stored };
    },
    editorHistoryClear: async (connectionId) => {
      await delay();
      const before = history.length;
      for (let index = history.length - 1; index >= 0; index -= 1) {
        if (!connectionId || history[index]?.connectionId === connectionId)
          history.splice(index, 1);
      }
      return before - history.length;
    },
    editorDrafts: async () => {
      await delay();
      return drafts.map((draft) => ({ ...draft }));
    },
    editorSaveDrafts: async (next) => {
      await delay();
      drafts = next.map((draft) => ({ ...draft }));
    },
    editorFavorites: async () => favorites.map((favorite) => ({ ...favorite })),
    editorSaveFavorite: async (input) => {
      await delay();
      const existing = input.id
        ? favorites.find((favorite) => favorite.id === input.id)
        : undefined;
      if (input.id && !existing) fail("validation", "这个收藏已经不在了");
      const now = Date.now();
      const saved: Favorite = {
        id: existing?.id ?? newId(),
        connectionId: input.connectionId,
        title: input.title.trim(),
        sql: input.sql,
        createdAt: existing?.createdAt ?? now,
        updatedAt: now,
      };
      if (existing) favorites[favorites.indexOf(existing)] = saved;
      else favorites.push(saved);
      return { ...saved };
    },
    editorDeleteFavorite: async (id) => {
      await delay();
      const index = favorites.findIndex((favorite) => favorite.id === id);
      if (index >= 0) favorites.splice(index, 1);
    },
    editorSnippets: async () => snippets.map((snippet) => ({ ...snippet })),
    editorSaveSnippet: async (input) => {
      await delay();
      const existing = input.id ? snippets.find((snippet) => snippet.id === input.id) : undefined;
      if (input.id && !existing) fail("validation", "这个片段已经不在了");
      const now = Date.now();
      const saved: Snippet = {
        id: existing?.id ?? newId(),
        title: input.title.trim(),
        sql: input.sql,
        createdAt: existing?.createdAt ?? now,
        updatedAt: now,
      };
      if (existing) snippets[snippets.indexOf(existing)] = saved;
      else snippets.push(saved);
      return { ...saved };
    },
    editorDeleteSnippet: async (id) => {
      await delay();
      const index = snippets.findIndex((snippet) => snippet.id === id);
      if (index >= 0) snippets.splice(index, 1);
    },
  };
  return api;
}
