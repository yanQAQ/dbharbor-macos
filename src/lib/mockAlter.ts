/**
 * 可视化改表的浏览器预览：与后端 `alter` 模块同一套规则（名字的硬规定、删列之前先看索引、拼语句、
 * 做不了的原样列出来）。拼语句的函数与 Schema 对比的替身共用（`mockSchema.ts`），所以两个功能对
 * "数据库做不做得到"的说法一致。两组样例由 scripts/check-mock-parity.mjs 与后端逐字对账。
 *
 * 有一处替身做不到：后端拼完每一条语句都会再解析一遍、核对形状（类型名、默认值里夹着别的子句时整体拒绝，
 * 见 `alter::reviewed`）；浏览器里没有 SQL 解析器，预览不拦这一类。示例库是固定的，提议只到确认卡片为止，
 * 不执行（见 `mock.ts` 的 `safetyConfirm`）。
 */
import { AppError } from "@/lib/error";
import type { IpcApi } from "@/lib/ipc";
import type {
  AlterOp,
  AlterPlan,
  Proposal,
  SchemaChange,
  SchemaDialect,
  TableColumn,
  TableIndex,
  TableStructure,
} from "@/lib/types";
import {
  COVERED_NOTE,
  addColumn as addColumnChange,
  addForeignKey as addForeignKeyChange,
  createIndex as createIndexChange,
  defaultChange,
  defaultOf,
  dropColumn as dropColumnChange,
  dropIndex as dropIndexChange,
  modifyColumn as modifyColumnChange,
  quoteQualified,
  shortName,
} from "./mockSchema";

export const MAX_OPS = 100;
export const MAX_INDEX_COLUMNS = 16;
export const MAX_TYPE_CHARS = 120;
export const MAX_DEFAULT_CHARS = 500;

// 写明类型：`fail(...)` 这一句之后 TypeScript 才知道走不到下面（返回 never 的函数要带显式的类型标注才算）
const fail: (message: string) => never = (message) => {
  throw new AppError("validation", message);
};

const sameName = (one: string, other: string): boolean => one.toLowerCase() === other.toLowerCase();
/** Unicode 的 Cc：控制字符（与后端的 `char::is_control` 同一个范围）。 */
const hasControl = (text: string): boolean =>
  [...text].some((character) => {
    const point = character.codePointAt(0) ?? 0;
    return point <= 0x1f || (point >= 0x7f && point <= 0x9f);
  });
const encoder = new TextEncoder();

/** 与后端 `alter::check_name` 同一个判断：不空、首尾不留空白、没有控制字符、不超过这种数据库认的长度。 */
function checkName(dialect: SchemaDialect, what: string, name: string): void {
  if (name === "") fail(`${what}不能是空的`);
  if (name.trim() !== name) fail(`${what}首尾不能带着空白`);
  if (hasControl(name)) fail(`${what}里不能有控制字符`);
  // MySQL / MariaDB 与 SQL Server 的上限按字符算，其余按字节算
  const byChars = dialect === "mysql" || dialect === "mssql";
  const length = byChars ? [...name].length : encoder.encode(name).length;
  const limit =
    dialect === "mysql" ? 64 : dialect === "mssql" ? 128 : dialect === "postgres" ? 63 : 255;
  if (length > limit) {
    fail(`${what}不能超过 ${limit} ${byChars ? "个字符" : "字节"}（现在是 ${length}）`);
  }
}

/** 与后端 `alter::check_text` 同一个判断：不太长、没有控制字符；写法对不对由拼完之后的复核说了算。 */
function checkText(what: string, text: string, limit: number): string {
  if ([...text].length > limit) fail(`${what}不能超过 ${limit} 个字符`);
  if (hasControl(text)) fail(`${what}里不能有换行或控制字符`);
  return text.trim();
}

/** 拼计划要的、连接那边的情况（都来自内省）。 */
export interface AlterContext {
  dialect: SchemaDialect;
  /** 这张表现在（评估那一刻）的结构。 */
  structure: TableStructure;
  /** 带引号的限定名。 */
  table: string;
  /** 不带库、模式的名字。 */
  shortTable: string;
  /** 已经被占用的索引名（范围按方言划好了，见 namesToAvoid）。 */
  taken: string[];
  /** 外键要引用的那些表和它们的列：引用只能指向确实存在的表和列。 */
  catalog: [string, string[]][];
}

/** 与后端 `schema::names_to_avoid` 同一个划法：SQLite 整个库唯一，全都要避开；PostgreSQL 一个模式里唯一，
 * 只避开目标表所在模式的；MySQL / MariaDB 一张表里唯一，目标表自己的索引在 planAlter 里另算。 */
export function namesToAvoid(
  dialect: SchemaDialect,
  targetTable: string,
  names: string[],
): string[] {
  if (dialect === "mysql" || dialect === "mssql") return [];
  const at = targetTable.lastIndexOf(".");
  const scope = at === -1 ? null : targetTable.slice(0, at + 1);
  return names
    .filter((name) => dialect === "sqlite" || scope === null || name.startsWith(scope))
    .map(shortName);
}

/** 与后端 `alter::plan` 同一个算法：按内省到的现状和要做的改动拼出计划。纯函数。 */
export function planAlter(context: AlterContext, ops: AlterOp[]): AlterPlan {
  const { dialect } = context;
  const current = context.structure;
  if (current.kind !== "table") fail("只能修改表的结构：视图没有可以改的列");
  if (ops.length === 0) fail("没有要做的改动");
  if (ops.length > MAX_OPS) fail(`一次最多做 ${MAX_OPS} 处改动，请分几次`);
  const columnOf = (name: string): TableColumn => {
    const found = current.columns.find((column) => column.name === name);
    if (!found) fail(`「${name}」不是这张表的列（表的结构可能变过，请关掉对话框重新打开）`);
    return found;
  };

  // 先把这一批里要删的索引、要删的列数出来（与书写的先后无关）：删列之前要看还有哪些索引留着
  const droppedIndexes: string[] = [];
  const removed: string[] = [];
  for (const op of ops) {
    if (op.op === "drop_index") {
      const short = shortName(op.name);
      if (!droppedIndexes.includes(short)) droppedIndexes.push(short);
    } else if (op.op === "drop_column" && !removed.includes(op.name)) {
      removed.push(op.name);
    }
  }

  const columnsAdded: SchemaChange[] = [];
  const columnsRemoved: SchemaChange[] = [];
  const columnsModified: SchemaChange[] = [];
  // 新加的、通过了校验的列
  const added: TableColumn[] = [];
  // 同一个列上的几处改动合成一份，按第一次出现的先后
  const modifications: [
    string,
    { declaredType?: string; nullable?: boolean; default?: { set: string } | "drop" },
  ][] = [];
  for (const op of ops) {
    if (op.op === "add_column") {
      checkName(dialect, "列名", op.column.name);
      // 改完之后这张表上的列：现有的减去要删的，加上新加的。名字不分大小写地比——PostgreSQL 的带引号名字
      // 分大小写，但只差大小写的两列太容易点错，一律不许
      const takenName = [
        ...current.columns.filter((existing) => !removed.includes(existing.name)),
        ...added,
      ].some((existing) => sameName(existing.name, op.column.name));
      if (takenName) fail(`「${op.column.name}」已经是这张表的列了`);
      const declaredType = checkText("类型名", op.column.declaredType, MAX_TYPE_CHARS);
      if (declaredType === "") {
        fail(`新列「${op.column.name}」要写类型（SQLite 也写上，省得以后看不懂）`);
      }
      const defaultValue =
        op.column.defaultValue && op.column.defaultValue.trim() !== ""
          ? checkText("默认值", op.column.defaultValue, MAX_DEFAULT_CHARS)
          : undefined;
      const spec: TableColumn = {
        name: op.column.name,
        declaredType,
        nullable: op.column.nullable,
        primaryKey: false,
        primaryKeyPosition: 0,
        ...(defaultValue === undefined ? {} : { defaultValue }),
        generated: false,
      };
      columnsAdded.push(addColumnChange(dialect, context.table, spec));
      added.push(spec);
    } else if (op.op === "drop_column") {
      const name = op.name;
      if (ops.filter((other) => other.op === "drop_column" && other.name === name).length > 1) {
        fail(`「${name}」在这一批里删了两次`);
      }
      const column = columnOf(name);
      if (column.primaryKey) {
        fail(`「${name}」是主键里的列：主键的增删这里不做，请在 SQL 编辑器里自己写`);
      }
      // 还留着的索引用到了它：数据库会拒绝（MySQL / MariaDB 会悄悄把它从索引里摘掉），先删索引
      for (const index of current.indexes) {
        if (index.origin === "pk") continue;
        const short = shortName(index.name);
        if (droppedIndexes.includes(short)) continue;
        if (index.columns.some((indexed) => indexed === name)) {
          fail(`索引「${short}」用到了「${name}」：要先删掉这个索引，再删这一列`);
        }
      }
      if (current.foreignKeys.some((key) => key.column === name)) {
        fail(`「${name}」上有外键：这里删不了外键，也就删不了这一列；请在 SQL 编辑器里自己写`);
      }
      const change = dropColumnChange(dialect, context.table, column);
      if (dialect === "mysql") {
        change.note =
          "MySQL / MariaDB 不检查视图和触发器有没有用到这一列：用到了的话，之后那些视图 / 触发器会报错";
      }
      columnsRemoved.push(change);
    } else if (op.op === "modify_column") {
      const { name } = op;
      if (removed.includes(name)) fail(`「${name}」在这一批里既要删又要改`);
      const column = columnOf(name);
      if (column.generated) {
        fail(`「${name}」是生成列：它的定义这里改不了，请在 SQL 编辑器里自己写`);
      }
      if (op.declaredType === undefined && op.nullable === undefined && op.default === undefined) {
        fail(`没有写「${name}」要改什么`);
      }
      let entry = modifications.find(([one]) => one === name)?.[1];
      if (entry === undefined) {
        entry = {};
        modifications.push([name, entry]);
      }
      // 同一个列写了几处改动，后面的盖前面的
      if (op.declaredType !== undefined) entry.declaredType = op.declaredType;
      if (op.nullable !== undefined) entry.nullable = op.nullable;
      if (op.default !== undefined) entry.default = op.default;
    }
  }
  for (const [name, modification] of modifications) {
    const column = columnOf(name);
    const desired: TableColumn = { ...column };
    if (modification.declaredType !== undefined) {
      const declaredType = checkText("类型名", modification.declaredType, MAX_TYPE_CHARS);
      if (declaredType === "") fail(`「${name}」的类型不能是空的`);
      desired.declaredType = declaredType;
    }
    if (modification.nullable !== undefined) desired.nullable = modification.nullable;
    columnsModified.push(...modifyColumnChange(dialect, context.table, desired, column));
    if (modification.default !== undefined) {
      const typed =
        modification.default === "drop"
          ? null
          : (() => {
              const text = checkText("默认值", modification.default.set, MAX_DEFAULT_CHARS);
              if (text === "") {
                fail(`「${name}」的默认值不能是空的：去掉默认值请选「没有默认值」`);
              }
              return { kind: "typed" as const, text };
            })();
      const now = defaultOf(column);
      const differs = typed === null ? now !== null : now !== typed.text;
      if (differs) columnsModified.push(defaultChange(dialect, context.table, column, typed));
    }
  }

  // 改完之后这张表上的列：现有的减去要删的，加上新加的
  const finalColumns = [
    ...current.columns
      .filter((column) => !removed.includes(column.name))
      .map((column) => column.name),
    ...added.map((column) => column.name),
  ];
  // 索引和外键只能指到改完之后还在的列上。这一批里要删的列单独说：它不是"不在表上"，是马上就没有了
  const columnExists = (name: string): void => {
    if (finalColumns.includes(name)) return;
    if (removed.includes(name)) {
      fail(`「${name}」在这一批里要删：删掉的列上加不了索引和外键`);
    }
    fail(`「${name}」不是这张表的列（新加的列要先在上面加进来）`);
  };

  const indexesAdded: SchemaChange[] = [];
  const indexesRemoved: SchemaChange[] = [];
  const foreignKeysAdded: SchemaChange[] = [];
  const gone: string[] = [];
  const named: string[] = [];
  // 这一批里已经加了外键的列
  const keyed: string[] = [];
  for (const op of ops) {
    if (op.op === "drop_index") {
      const index = current.indexes.find(
        (one) => one.name === op.name || shortName(one.name) === op.name,
      );
      if (index === undefined) {
        fail(`这张表上没有叫「${op.name}」的索引（表的结构可能变过，请关掉对话框重新打开）`);
      }
      const short = shortName(index.name);
      if (index.origin === "pk") {
        fail("主键的索引这里删不了：主键的增删这里不做，请在 SQL 编辑器里自己写");
      }
      if (gone.includes(short)) fail(`索引「${short}」在这一批里删了两次`);
      gone.push(short);
      indexesRemoved.push(dropIndexChange(dialect, context.table, index));
    } else if (op.op === "add_index") {
      const { columns } = op;
      if (columns.length === 0) fail("索引至少要有一列");
      if (columns.length > MAX_INDEX_COLUMNS) fail(`一个索引最多 ${MAX_INDEX_COLUMNS} 列`);
      for (const column of columns) {
        columnExists(column);
        if (columns.filter((one) => one === column).length > 1) {
          fail(`索引里「${column}」出现了两次`);
        }
      }
      // 这条连接上已经被占用的索引名：对象树里的、这张表现在有的（这一批里要删的不算）、这一批里新建的
      const occupied = [
        ...context.taken,
        ...current.indexes
          .map((index) => shortName(index.name))
          .filter((short) => !gone.includes(short)),
        ...named,
      ];
      const trimmed = op.name?.trim();
      const wanted =
        trimmed !== undefined && trimmed !== ""
          ? (checkName(dialect, "索引名", trimmed), trimmed)
          : // 名字留空：按表和列另起一个，撞上了由拼语句的那一步接着往后数
            `${context.shortTable}_${columns.join("_")}_idx`;
      if (occupied.some((one) => sameName(one, wanted))) {
        fail(`索引名「${wanted}」已经被占用了，换一个名字`);
      }
      named.push(wanted);
      const index: TableIndex = {
        name: wanted,
        unique: op.unique,
        origin: "c",
        columns: [...columns],
      };
      indexesAdded.push(
        createIndexChange(dialect, context.table, context.shortTable, index, occupied),
      );
    } else if (op.op === "add_foreign_key") {
      const { column } = op;
      columnExists(column);
      const known = context.catalog.find(([table]) => table === op.referencesTable)?.[1];
      if (known === undefined) fail(`这条连接上没有叫「${op.referencesTable}」的表`);
      if (op.referencesColumn !== undefined && !known.includes(op.referencesColumn)) {
        fail(`「${op.referencesTable}」里没有叫「${op.referencesColumn}」的列`);
      }
      // 一列上只能有一个外键：表上已有的、这一批里前面刚加的都算
      if (keyed.some((one) => sameName(one, column))) {
        fail(`「${column}」在这一批里加了两个外键`);
      }
      if (current.foreignKeys.some((key) => sameName(key.column, column))) {
        fail(`「${column}」上已经有外键了`);
      }
      keyed.push(column);
      const change = addForeignKeyChange(dialect, context.table, context.shortTable, {
        column,
        referencesTable: op.referencesTable,
        ...(op.referencesColumn === undefined ? {} : { referencesColumn: op.referencesColumn }),
      });
      // 拼语句的那一步是给 Schema 对比写的说明（那边有源表）；这里没有源表，规则是没法选
      if (change.statement !== undefined) {
        change.note =
          "外键的 ON DELETE / ON UPDATE 规则这里选不了，建出来的是默认的（不级联）；要级联或别的规则，请在 SQL 编辑器里自己写";
      }
      foreignKeysAdded.push(change);
    }
  }

  // 执行的先后与 Schema 对比相同：先删依赖（索引），再删列，然后加列、改列，列都齐了再建索引，最后才是外键
  const ordered = [
    ...indexesRemoved,
    ...columnsRemoved,
    ...columnsAdded,
    ...columnsModified,
    ...indexesAdded,
    ...foreignKeysAdded,
  ];
  const script = ordered.flatMap((change) => (change.statement ? [change.statement] : []));
  // 给人看的次序：按对象分组，先是列
  const changes = [
    ...columnsAdded,
    ...columnsModified,
    ...columnsRemoved,
    ...indexesAdded,
    ...indexesRemoved,
    ...foreignKeysAdded,
  ];
  // 做不了的改动（没有语句、也不是跟着别的那一句一起改了的）
  const unsupported = changes.filter(
    (change) => change.statement === undefined && change.note !== COVERED_NOTE,
  ).length;
  const batch = script.length === 0 ? [] : dialect === "mysql" ? script.slice(0, 1) : [...script];
  const notes: string[] = [];
  if (unsupported > 0) {
    notes.push(
      `有 ${unsupported} 处在这种数据库上做不了，不会执行（原因写在各处）：要改请在 SQL 编辑器里自己写`,
    );
  }
  if (script.length === 0) {
    // 只有做不了的改动：预览照样把各处的原因列出来，评估那一步才拒绝
    notes.push("没有可以执行的语句");
  }
  if (dialect === "mysql" && script.length > 1) {
    notes.push(
      `MySQL / MariaDB 上每一条结构变更都会自己提交，一次只执行一条：这一次是排在最前面的那一条，执行完请关掉对话框重新打开，按新的结构再做下一条（共 ${script.length} 条）`,
    );
  }
  return {
    dialect,
    changes,
    script,
    batch,
    ...(notes.length === 0 ? {} : { note: notes.join("；") }),
  };
}

export interface AlterMockDeps {
  /** 一条连接上某张表的结构和这条连接的方言（连不上、找不到表时抛错，与别的预览一致）。 */
  structureOf: (id: string, table: string) => { structure: TableStructure; dialect: SchemaDialect };
  /** 一条连接上的表和它们的列：外键只能引用确实存在的表和列。 */
  tablesOf: (id: string) => { name: string; columns: string[] }[];
  /** 一条连接上对象树里列出的索引名。 */
  indexNamesOf: (id: string) => string[];
  /** 交给闸门评估（与迁移脚本同一条路）。 */
  propose: (id: string, statements: string[]) => Proposal;
}

export function createAlterMock(
  deps: AlterMockDeps,
): Pick<IpcApi, "alterPreview" | "alterPropose"> {
  // 预览和评估都走这一段：读到的是当下的结构，拼出来的语句针对的就是它
  const plan = (id: string, table: string, ops: AlterOp[]): AlterPlan => {
    const { structure, dialect } = deps.structureOf(id, table);
    if (structure.kind !== "table") fail(`只能修改表的结构，「${shortName(table)}」不是表`);
    // 对象树只在用得上时读
    const names = ops.some((op) => op.op === "add_index" || op.op === "add_foreign_key")
      ? deps.indexNamesOf(id)
      : [];
    const catalog: [string, string[]][] = [];
    for (const op of ops) {
      if (op.op !== "add_foreign_key") continue;
      if (catalog.some(([name]) => name === op.referencesTable)) continue;
      // 不是表的（视图、不存在的名字）不记：拼计划那一步按"没有叫这个名字的表"拒绝
      const known = deps.tablesOf(id).find((one) => one.name === op.referencesTable)?.columns;
      if (known !== undefined) catalog.push([op.referencesTable, known]);
    }
    return planAlter(
      {
        dialect,
        structure,
        table: quoteQualified(dialect, table),
        shortTable: shortName(table),
        taken: namesToAvoid(dialect, table, names),
        catalog,
      },
      ops,
    );
  };
  return {
    alterPreview: async (id, table, ops) => {
      await new Promise((resolve) => setTimeout(resolve, 150));
      return plan(id, table, ops);
    },
    alterPropose: async (id, table, ops) => {
      await new Promise((resolve) => setTimeout(resolve, 150));
      // 评估出来的提议走同一个闸门；示例库是固定的，确认那一步不执行（见 safetyConfirm）
      const made = plan(id, table, ops);
      if (made.batch.length === 0) {
        fail("这些改动在这种数据库上做不了（原因见各处），没有可以执行的语句");
      }
      return deps.propose(id, made.batch);
    },
  };
}
