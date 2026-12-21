/**
 * Schema 对比的浏览器预览：与后端 `schema` 模块同一套规则（列按名字、索引按定义、外键按列和指向比；
 * 拼不全的定义不拼，写明原因）。示例库是固定的，所以评估出来的提议只到确认卡片为止——
 * 浏览器预览里不执行结构变更（见 `mock.ts` 的 `safetyConfirm`）。
 */
import type {
  ColumnExtras,
  DiffSide,
  ForeignKey,
  SchemaChange,
  SchemaDialect,
  SchemaDiff,
  TableColumn,
  TableIndex,
  TableStructure,
} from "@/lib/types";
import { AppError } from "@/lib/error";
import type { IpcApi } from "@/lib/ipc";

const fail = (message: string): never => {
  throw new AppError("validation", message);
};

export interface SchemaMockDeps {
  /** 一条连接上某张表的结构和这条连接的方言（连不上、找不到表时抛错，与别的预览一致）。 */
  structureOf: (id: string, table: string) => { structure: TableStructure; dialect: SchemaDialect };
  /** 一条连接上已经被占用的索引名。 */
  indexNamesOf: (id: string) => string[];
}

export const quote = (dialect: SchemaDialect, name: string): string =>
  dialect === "mysql"
    ? `\`${name.replaceAll("`", "``")}\``
    : dialect === "mssql"
      ? `[${name.replaceAll("]", "]]")}]`
      : `"${name.replaceAll('"', '""')}"`;

export const quoteQualified = (dialect: SchemaDialect, name: string): string =>
  name
    .split(".")
    .map((part) => quote(dialect, part))
    .join(".");

/** `schema.index`、`db.index` 这样带着前缀的名字，只取最后一段。 */
export const shortName = (name: string): string => name.split(".").pop() ?? name;

export const squash = (text: string): string => text.trim().toLowerCase().split(/\s+/).join(" ");

export const defaultOf = (column: TableColumn): string | null => {
  const text = column.defaultValue?.trim();
  return text ? text : null;
};

export function columnText(column: TableColumn): string {
  const parts = [column.declaredType || "（没有写类型）"];
  if (column.primaryKey) parts.push("主键");
  if (!column.nullable) parts.push("NOT NULL");
  const fallback = defaultOf(column);
  if (fallback !== null) parts.push(`DEFAULT ${fallback}`);
  if (column.generated) parts.push("生成列");
  return parts.join("，");
}

function indexText(index: TableIndex): string {
  const columns = index.columns.map((column) => column ?? "〈表达式〉").join(", ");
  return index.unique ? `UNIQUE (${columns})` : `INDEX (${columns})`;
}

export function foreignKeyText(key: ForeignKey): string {
  return key.referencesColumn
    ? `${key.column} → ${key.referencesTable}(${key.referencesColumn})`
    : `${key.column} → ${key.referencesTable}（对方的主键）`;
}

const comparable = (index: TableIndex): boolean => index.origin === "c" || index.origin === "u";
const signature = (index: TableIndex): string =>
  `${index.unique ? "u" : "i"}:${index.columns.map((column) => column ?? "?").join(",")}`;
const keySignature = (key: ForeignKey): string =>
  `${key.column}→${key.referencesTable}(${key.referencesColumn ?? ""})`;

/** 与后端 `ColumnExtras::is_plain` 同一个判断：这一列除了类型、可空（和自增）没有带别的东西。 */
export const isPlain = (extras: ColumnExtras | undefined): boolean =>
  extras === undefined ||
  (!extras.onUpdate &&
    !extras.defaultGenerated &&
    !extras.comment &&
    extras.collation === undefined);

function change(
  kind: SchemaChange["kind"],
  object: SchemaChange["object"],
  name: string,
  source: string,
  target: string,
  statement: string | null,
  note: string | null,
): SchemaChange {
  return {
    kind,
    object,
    name,
    source,
    target,
    ...(statement === null ? {} : { statement }),
    ...(note === null ? {} : { note }),
  };
}

const isIdentifier = (text: string): boolean => /^[A-Za-z_][A-Za-z0-9_]*$/.test(text);

/** 与后端 `schema::sqlite_type_is_plain` 同一个判断：SQLite 的类型名是一串名字，可以带一对括号里的数字。 */
function sqliteTypeIsPlain(text: string): boolean {
  const open = text.indexOf("(");
  if (open === -1) return text.trim() === "" || text.trim().split(/\s+/).every(isIdentifier);
  const numbers = text.slice(open + 1);
  if (!numbers.endsWith(")")) return false;
  const arguments_ = numbers.slice(0, -1);
  return (
    text.slice(0, open).trim().split(/\s+/).every(isIdentifier) && /^[0-9, -]+$/.test(arguments_)
  );
}

export function addColumn(
  dialect: SchemaDialect,
  table: string,
  column: TableColumn,
): SchemaChange {
  const out = change("add", "column", column.name, columnText(column), "", null, null);
  const type = column.declaredType.trim();
  const fallback = defaultOf(column);
  if (column.generated) out.note = "生成列的表达式内省里没有，拼不出来";
  else if (!type && dialect !== "sqlite")
    out.note = "这一列没有写类型，别的数据库加不了没有类型的列";
  // SQLite 给已有的表加列有几条硬规定，违了不管表里有没有数据都会被拒绝
  else if (
    dialect === "sqlite" &&
    !column.nullable &&
    (fallback === null || fallback.toUpperCase() === "NULL")
  )
    out.note = "SQLite 加 NOT NULL 的列必须同时给一个非 NULL 的默认值；请在 SQL 编辑器里自己写";
  else if (
    dialect === "sqlite" &&
    fallback !== null &&
    (fallback.startsWith("(") ||
      ["CURRENT_TIME", "CURRENT_DATE", "CURRENT_TIMESTAMP"].includes(fallback.toUpperCase()))
  )
    out.note =
      "SQLite 加列时默认值不能是 CURRENT_TIME 这类，也不能是括号里的表达式；请在 SQL 编辑器里自己写";
  // SQLite 的列类型是自由文本：不是"一串名字加一对括号里的数字"的类型名不往语句里拼（拼进去可能多出一个子句）
  else if (dialect === "sqlite" && !sqliteTypeIsPlain(type))
    out.note =
      "这一列的类型名不是常见的写法（不是一串名字加一对括号里的数字），照着拼会拼出别的东西；请在 SQL 编辑器里自己写";
  else {
    const addVerb = dialect === "mssql" ? "ADD" : "ADD COLUMN";
    out.statement =
      `ALTER TABLE ${table} ${addVerb} ${quote(dialect, column.name)}` +
      (type ? ` ${type}` : "") +
      (column.nullable ? "" : " NOT NULL") +
      (fallback !== null ? ` DEFAULT ${fallback}` : "");
    if (column.primaryKey) {
      out.note = "这里只加列，主键约束加不上去；要让它当主键，请在 SQL 编辑器里自己写";
    }
  }
  return out;
}

export function dropColumn(
  dialect: SchemaDialect,
  table: string,
  column: TableColumn,
): SchemaChange {
  const out = change(
    "remove",
    "column",
    column.name,
    "",
    columnText(column),
    `ALTER TABLE ${table} DROP COLUMN ${quote(dialect, column.name)}`,
    null,
  );
  if (column.primaryKey) out.note = "删的是主键里的列，数据库多半会拒绝";
  return out;
}

/** 可空那一处没有单独的语句：跟着同一批里改类型的那一句 `MODIFY COLUMN` 一起改了（见 modifyColumn）。 */
export const COVERED_NOTE = "可空跟着上面那一句改类型的语句一起改了";
const PRIMARY_NOTE = "主键里的列只能 NOT NULL，这一处不改";

const WHOLE =
  "要把整列的定义重写一遍，而内省里只有类型、可空、默认值（默认值的原文、ON UPDATE、注释、自己的排序规则这些写不全），照着拼会弄丢东西；请在 SQL 编辑器里自己写";

/** 与后端 `schema::mysql_can_rewrite` 同一个判断：MySQL / MariaDB 上 `MODIFY COLUMN` 会把整列的定义换掉，
 * 只带着类型、可空（和自增）的列才敢重写。带默认值的、带 `ON UPDATE`、注释、自己的排序规则的一样写不全。 */
const mysqlCanRewrite = (column: TableColumn): boolean =>
  defaultOf(column) === null && isPlain(column.extras);

/** 与后端 `schema::mysql_modify` 同一句：新的类型、要不要可空，自增照旧带着。 */
const mysqlModify = (
  dialect: SchemaDialect,
  table: string,
  column: TableColumn,
  declaredType: string,
  nullable: boolean,
): string =>
  `ALTER TABLE ${table} MODIFY COLUMN ${quote(dialect, column.name)} ${declaredType} ${nullable ? "NULL" : "NOT NULL"}` +
  (column.extras?.autoIncrement ? " AUTO_INCREMENT" : "");

/** 与后端 `schema::mysql_default_literal` 同一个做法：字符串类的类型内省出来不带引号，补回去；
 * 带反斜杠的不拼（它在字面量里是不是转义符取决于服务器的设置）。 */
function mysqlDefaultLiteral(declaredType: string, text: string): string | null {
  const dataType = declaredType.split(/[^A-Za-z0-9_]/)[0]?.toLowerCase() ?? "";
  const textual = [
    "char",
    "varchar",
    "tinytext",
    "text",
    "mediumtext",
    "longtext",
    "enum",
    "set",
  ].includes(dataType);
  if (!textual) return text;
  if (text.includes("\\")) return null;
  return `'${text.replaceAll("'", "''")}'`;
}

/** 默认值的新写法从哪来（后端 `schema::NewDefault`）：用户照 SQL 填的（原样拼进语句），
 * 还是从另一张表的内省结果里拿的（MySQL 内省出来的字符串默认值不带引号，要按列的类型补回去）。 */
export type NewDefault = { kind: "typed"; text: string } | { kind: "introspected"; text: string };

const mssqlAlterColumn = (
  table: string,
  name: string,
  declaredType: string,
  nullable: boolean,
): string =>
  `ALTER TABLE ${table} ALTER COLUMN ${quote("mssql", name)} ${declaredType} ${nullable ? "NULL" : "NOT NULL"}`;

/** 与后端 `schema::default_change` 同一句：`current` 是这一列现在的样子，`desired` 是新的默认值（null 是去掉）。 */
export function defaultChange(
  dialect: SchemaDialect,
  table: string,
  current: TableColumn,
  desired: NewDefault | null,
): SchemaChange {
  const column = quote(dialect, current.name);
  let statement: string | null = null;
  let trouble: string | null = null;
  if (desired === null) {
    if (dialect !== "sqlite" && dialect !== "mssql")
      statement = `ALTER TABLE ${table} ALTER COLUMN ${column} DROP DEFAULT`;
  } else if (dialect !== "sqlite" && dialect !== "mssql") {
    if (dialect === "mysql" && desired.kind === "introspected") {
      const literal = mysqlDefaultLiteral(current.declaredType, desired.text);
      if (literal === null) {
        trouble =
          "默认值里带着反斜杠：它在字面量里是不是转义符取决于服务器的设置，照内省结果拼可能变成别的值";
      } else {
        statement = `ALTER TABLE ${table} ALTER COLUMN ${column} SET DEFAULT ${literal}`;
      }
    } else {
      statement = `ALTER TABLE ${table} ALTER COLUMN ${column} SET DEFAULT ${desired.text}`;
    }
  }
  return change(
    "modify",
    "column",
    current.name,
    columnText({ ...current, defaultValue: desired === null ? undefined : desired.text }),
    columnText(current),
    statement,
    dialect === "sqlite"
      ? "SQLite 不能直接改列的默认值（要重建表）；请在 SQL 编辑器里自己写"
      : dialect === "mssql"
        ? "SQL Server 的默认值是独立命名的 DEFAULT 约束，内省里没有约束名，无法直接生成修改或删除语句；请在 SQL 编辑器里用 ALTER TABLE … ADD DEFAULT / DROP CONSTRAINT 编写"
        : trouble,
  );
}

/** 与后端 `schema::modify_column` 同一个算法：两边都有、定义不一样的一列，类型、可空、默认值各看各的。
 * `source` 是想要的样子，`target` 是这一列现在的样子（MySQL / MariaDB 重写定义时要看它带着什么）。 */
export function modifyColumn(
  dialect: SchemaDialect,
  table: string,
  source: TableColumn,
  target: TableColumn,
): SchemaChange[] {
  const out: SchemaChange[] = [];
  const column = quote(dialect, target.name);
  const sameType = squash(source.declaredType) === squash(target.declaredType);
  const sourceDefault = defaultOf(source);
  const sameDefault = sourceDefault === defaultOf(target);
  const autoIncrement = target.extras?.autoIncrement === true;
  // 主键里的列只能 NOT NULL（三种数据库都这样）：要它可空的那一处只列出来，不拼一句注定被拒绝的语句
  const primary = target.primaryKey;
  // 这一句改类型之后这一列可不可空：MySQL / MariaDB 重写定义时把可空一起写了（自增列、主键只能 NOT NULL）
  const nullableAfterType = source.nullable && !autoIncrement && !primary;
  const push = (statement: string | null, note: string | null) =>
    out.push(
      change(
        "modify",
        "column",
        target.name,
        columnText(source),
        columnText(target),
        statement,
        note,
      ),
    );
  if (!sameType) {
    const statement =
      dialect === "postgres" && source.declaredType.trim()
        ? `ALTER TABLE ${table} ALTER COLUMN ${column} TYPE ${source.declaredType.trim()}`
        : dialect === "mysql" && mysqlCanRewrite(target)
          ? mysqlModify(dialect, table, target, source.declaredType.trim(), nullableAfterType)
          : dialect === "mssql" && source.declaredType.trim()
            ? mssqlAlterColumn(table, target.name, source.declaredType.trim(), nullableAfterType)
            : null;
    push(
      statement,
      dialect === "postgres"
        ? "这里只改类型：列里现有的数据转不成新类型时数据库会拒绝（整批回滚），需要显式转换（USING）的请在 SQL 编辑器里自己写；字符集和排序规则内省里没有，不会带过去"
        : dialect === "sqlite"
          ? "SQLite 不能直接改列的类型（要重建表）；请在 SQL 编辑器里自己写"
          : dialect === "mssql"
            ? "SQL Server 的 ALTER COLUMN 会同时写入列类型与可空性；若该列上存在索引、外键或冲突的默认约束，数据库会拒绝并整体回滚"
            : dialect === "mysql" && statement !== null
              ? `这里把整列的定义重写了一遍（类型${
                  nullableAfterType === target.nullable
                    ? ""
                    : nullableAfterType
                      ? "，改成允许为空"
                      : "，改成不许为空"
                }）：这一列除了类型、可空${autoIncrement ? "和自增" : ""}什么都没带，别的东西不会丢`
              : WHOLE,
    );
  }
  if (source.nullable !== target.nullable) {
    // MySQL / SQL Server 上类型一起变时，上面那一句已经带着新的可空：这里只列出来，不再拼一句
    const covered =
      !sameType &&
      !autoIncrement &&
      !primary &&
      ((dialect === "mysql" && mysqlCanRewrite(target)) ||
        (dialect === "mssql" && Boolean(source.declaredType.trim())));
    const statement =
      covered || primary
        ? null
        : dialect === "postgres"
          ? `ALTER TABLE ${table} ALTER COLUMN ${column} ${source.nullable ? "DROP" : "SET"} NOT NULL`
          : dialect === "mysql" && !autoIncrement && mysqlCanRewrite(target)
            ? mysqlModify(dialect, table, target, target.declaredType.trim(), source.nullable)
            : dialect === "mssql" && !autoIncrement && target.declaredType.trim()
              ? mssqlAlterColumn(table, target.name, target.declaredType.trim(), source.nullable)
              : null;
    push(
      statement,
      dialect === "postgres"
        ? primary
          ? PRIMARY_NOTE
          : null
        : dialect === "sqlite"
          ? "SQLite 不能直接改列的可空（要重建表）；请在 SQL 编辑器里自己写"
          : covered
            ? COVERED_NOTE
            : autoIncrement
              ? "自增列只能 NOT NULL，这一处不改"
              : primary
                ? PRIMARY_NOTE
                : dialect === "mssql"
                  ? "SQL Server 修改可空性需使用 ALTER COLUMN 重复原列类型；若该列上有索引或外键依赖，数据库会拒绝并整体回滚"
                  : statement !== null
                    ? "这里把整列的定义重写了一遍（类型照旧，只改可空）：这一列除了类型、可空什么都没带，别的东西不会丢"
                    : WHOLE,
    );
  }
  if (!sameDefault) {
    out.push(
      defaultChange(
        dialect,
        table,
        target,
        sourceDefault === null ? null : { kind: "introspected", text: sourceDefault },
      ),
    );
  }
  return out;
}

export function createIndex(
  dialect: SchemaDialect,
  table: string,
  shortTable: string,
  index: TableIndex,
  taken: string[],
): SchemaChange {
  // 源表的索引名可能带着源模式的前缀：只要最后一段
  const wanted = shortName(index.name);
  const out = change("add", "index", index.name, indexText(index), "", null, null);
  if (index.columns.some((column) => column === null)) {
    out.note = "表达式索引的表达式内省里没有，拼不出来";
    return out;
  }
  const columns = index.columns.map((column) => quote(dialect, column ?? "")).join(", ");
  // 新索引的名字不能与已有的重复（范围按方言来，见 createSchemaMock）。源表的索引名可能带着源模式的前缀：只要最后一段
  const notes: string[] = [];
  const base = taken.includes(wanted)
    ? (notes.push(`源表上的索引名「${wanted}」在目标这边已经被占用，这里换了一个名字`),
      `${shortTable}_${index.columns.join("_")}_idx`)
    : wanted;
  let name = base;
  for (let serial = 2; taken.includes(name); serial += 1) {
    if (serial >= 10_000) {
      // 另起的名字带着序号一路撞下去：不再编了，写明原因，让人自己起一个
      notes.push(
        `索引名「${wanted}」已经被占用，按表和列另起的名字（${base}…）也都被占着；请自己在 SQL 编辑器里起一个名字`,
      );
      out.name = wanted;
      out.note = notes.join("；");
      return out;
    }
    name = `${base}${serial}`;
  }
  out.name = name;
  out.statement = `CREATE ${index.unique ? "UNIQUE " : ""}INDEX ${quote(dialect, name)} ON ${table} (${columns})`;
  // PostgreSQL 里源表的 UNIQUE 约束过来之后是一个唯一索引：一样保证不重复，但别的表不能拿外键引用它
  if (index.origin === "u" && dialect === "postgres")
    notes.push(
      "源表上它来自 UNIQUE 约束，这里建的是唯一索引：一样保证不重复，但别的表不能拿外键引用它；需要约束的请在 SQL 编辑器里自己写",
    );
  if (notes.length > 0) out.note = notes.join("；");
  return out;
}

export function dropIndex(dialect: SchemaDialect, table: string, index: TableIndex): SchemaChange {
  const short = shortName(index.name);
  // 来自 UNIQUE 约束的索引（u）在 PostgreSQL 里是约束，要用 DROP CONSTRAINT（短名）；SQLite 根本删不掉（要重建表）。
  // PostgreSQL 的索引名要带着模式才找得到
  const constraint = index.origin === "u";
  const statement =
    dialect === "mysql"
      ? `ALTER TABLE ${table} DROP INDEX ${quote(dialect, short)}`
      : (dialect === "postgres" || dialect === "mssql") && constraint
        ? `ALTER TABLE ${table} DROP CONSTRAINT ${quote(dialect, short)}`
        : dialect === "mssql"
          ? `DROP INDEX ${quote(dialect, short)} ON ${table}`
          : dialect === "postgres"
            ? `DROP INDEX ${quoteQualified(dialect, index.name)}`
            : dialect === "sqlite" && constraint
              ? null
              : `DROP INDEX ${quote(dialect, short)}`;
  return change(
    "remove",
    "index",
    short,
    "",
    indexText(index),
    statement,
    dialect === "sqlite" && constraint
      ? "来自 UNIQUE 约束的索引，SQLite 不能直接删（要重建表）；请在 SQL 编辑器里自己写"
      : null,
  );
}

export function addForeignKey(
  dialect: SchemaDialect,
  table: string,
  shortTable: string,
  key: ForeignKey,
): SchemaChange {
  const out = change("add", "foreignKey", key.column, foreignKeyText(key), "", null, null);
  if (dialect === "sqlite") {
    out.note = "SQLite 不能给已有的表加外键（要重建表）；请在 SQL 编辑器里自己写";
    return out;
  }
  const referenced = key.referencesColumn
    ? `${quoteQualified(dialect, key.referencesTable)} (${quote(dialect, key.referencesColumn)})`
    : quoteQualified(dialect, key.referencesTable);
  out.statement =
    `ALTER TABLE ${table} ADD CONSTRAINT ${quote(dialect, `${shortTable}_${key.column}_fkey`)} ` +
    `FOREIGN KEY (${quote(dialect, key.column)}) REFERENCES ${referenced}`;
  out.note =
    "外键的 ON DELETE / ON UPDATE 规则内省里没有，这里是默认的（不级联）；源表上有级联的话请在 SQL 编辑器里自己写";
  return out;
}

/** 与后端 `schema::diff_structures` 同一个算法：`table` 是目标表带引号的限定名，`taken` 是目标连接上已被占用的索引名。 */
export function diffStructures(
  source: TableStructure,
  target: TableStructure,
  table: string,
  shortTable: string,
  dialect: SchemaDialect,
  sameEngine: boolean,
  taken: string[],
): SchemaDiff {
  const indexesRemoved: SchemaChange[] = [];
  const indexesAdded: SchemaChange[] = [];
  const columnsRemoved: SchemaChange[] = [];
  const columnsAdded: SchemaChange[] = [];
  const columnsModified: SchemaChange[] = [];
  const foreignKeysAdded: SchemaChange[] = [];
  const foreignKeysRemoved: SchemaChange[] = [];

  // 目标表自己的索引名也在占用之列
  const names = [...taken];
  for (const index of target.indexes) {
    if (!names.includes(shortName(index.name))) names.push(shortName(index.name));
  }
  for (const index of target.indexes.filter(comparable)) {
    if (!source.indexes.filter(comparable).some((other) => signature(other) === signature(index))) {
      indexesRemoved.push(dropIndex(dialect, table, index));
    }
  }
  for (const index of source.indexes.filter(comparable)) {
    if (!target.indexes.filter(comparable).some((other) => signature(other) === signature(index))) {
      indexesAdded.push(createIndex(dialect, table, shortTable, index, names));
    }
  }
  for (const column of target.columns) {
    if (!source.columns.some((other) => other.name === column.name)) {
      columnsRemoved.push(dropColumn(dialect, table, column));
    }
  }
  for (const column of source.columns) {
    const other = target.columns.find((candidate) => candidate.name === column.name);
    if (!other) columnsAdded.push(addColumn(dialect, table, column));
    else columnsModified.push(...modifyColumn(dialect, table, column, other));
  }
  for (const key of source.foreignKeys) {
    if (!target.foreignKeys.some((other) => keySignature(other) === keySignature(key))) {
      foreignKeysAdded.push(addForeignKey(dialect, table, shortTable, key));
    }
  }
  for (const key of target.foreignKeys) {
    if (!source.foreignKeys.some((other) => keySignature(other) === keySignature(key))) {
      foreignKeysRemoved.push(
        change(
          "remove",
          "foreignKey",
          key.column,
          "",
          foreignKeyText(key),
          null,
          "内省里没有外键约束的名字，删不了；请在 SQL 编辑器里自己写",
        ),
      );
    }
  }
  const script = [
    ...indexesRemoved,
    ...columnsRemoved,
    ...columnsAdded,
    ...columnsModified,
    ...indexesAdded,
    ...foreignKeysAdded,
  ].flatMap((one) => (one.statement ? [one.statement] : []));
  return {
    dialect,
    changes: [
      ...columnsAdded,
      ...columnsModified,
      ...columnsRemoved,
      ...indexesAdded,
      ...indexesRemoved,
      ...foreignKeysAdded,
      ...foreignKeysRemoved,
    ],
    script,
    ...(sameEngine
      ? {}
      : {
          note: "两边不是同一种数据库：类型和默认值的写法没有翻译，语句里照源表的写法原样给出。请逐句核对",
        }),
  };
}

export function createSchemaMock(deps: SchemaMockDeps): Pick<IpcApi, "schemaDiff"> {
  return {
    schemaDiff: async (source: DiffSide, target: DiffSide) => {
      await new Promise((resolve) => setTimeout(resolve, 150));
      for (const side of [source, target]) {
        if (deps.structureOf(side.connectionId, side.table).structure.kind !== "table") {
          fail(`「${side.table}」不是表：视图没有可以迁移的结构`);
        }
      }
      const from = deps.structureOf(source.connectionId, source.table);
      const to = deps.structureOf(target.connectionId, target.table);
      // 新索引的名字不能与目标这边已有的重复，范围按方言来：SQLite 整个库、PostgreSQL 一个模式、
      // MySQL / MariaDB 一张表（目标表自己的索引在 diffStructures 里另算）
      const scope = target.table.includes(".")
        ? `${target.table.slice(0, target.table.lastIndexOf("."))}.`
        : null;
      const taken =
        to.dialect === "mysql" || to.dialect === "mssql"
          ? []
          : deps
              .indexNamesOf(target.connectionId)
              .filter((name) => to.dialect === "sqlite" || scope === null || name.startsWith(scope))
              .map(shortName);
      return diffStructures(
        from.structure,
        to.structure,
        quoteQualified(to.dialect, target.table),
        shortName(target.table),
        to.dialect,
        from.dialect === to.dialect,
        taken,
      );
    },
  };
}
