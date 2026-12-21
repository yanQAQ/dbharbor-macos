/**
 * 浏览器预览模式下的对象管理替身（对应 Rust 端 `src-tauri/src/objects.rs`）。
 *
 * 模板、替换能力判定、编辑草稿改写、删除语句和拒绝文案与后端共享对账样例
 * （见 `scripts/check-mock-parity.mjs` 与 `objects.rs::parity_samples_are_shared_with_the_browser_preview`）。
 */
import { AppError, type ErrorCode } from "./error";
import type { DbObject, ManagedKind, ObjectEditDraft, ObjectTemplate, Proposal } from "./types";

export type MockDialect = "sqlite" | "mysql" | "postgres" | "mssql";

const LABELS: Readonly<Record<ManagedKind, string>> = {
  view: "视图",
  trigger: "触发器",
  function: "函数",
  procedure: "存储过程",
};

function fail(code: ErrorCode, message: string): never {
  throw new AppError(code, message);
}

function quoteIdent(dialect: MockDialect, name: string): string {
  if (dialect === "mysql") return `\`${name.replaceAll("`", "``")}\``;
  if (dialect === "mssql") return `[${name.replaceAll("]", "]]")}]`;
  return `"${name.replaceAll('"', '""')}"`;
}

export function quoteObjectName(dialect: MockDialect, name: string): string {
  if (dialect === "sqlite") return quoteIdent(dialect, name);
  const dot = name.indexOf(".");
  if (dot >= 0) {
    return `${quoteIdent(dialect, name.slice(0, dot))}.${quoteIdent(dialect, name.slice(dot + 1))}`;
  }
  return quoteIdent(dialect, name);
}

function shortIdent(dialect: MockDialect, name: string): string {
  if (dialect === "sqlite") return name;
  const dot = name.indexOf(".");
  return dot >= 0 ? name.slice(dot + 1) : name;
}

function requireManagedKind(dialect: MockDialect, kind: DbObject["kind"]): ManagedKind {
  if (kind !== "view" && kind !== "trigger" && kind !== "function" && kind !== "procedure") {
    fail("validation", "对象管理仅支持视图、触发器、函数与存储过程");
  }
  if (dialect === "sqlite" && (kind === "function" || kind === "procedure")) {
    fail("validation", "SQLite 不支持存储函数或存储过程");
  }
  return kind;
}

function leadingKeywords(ddl: string, count: number): string[] {
  const words: string[] = [];
  for (const line of ddl.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith("--")) continue;
    for (const token of trimmed.split(/\s+/)) {
      words.push(token.toUpperCase());
      if (words.length >= count) return words;
    }
  }
  return words;
}

export function isPgMaterializedView(ddl: string): boolean {
  const words = leadingKeywords(ddl, 3);
  return words[0] === "CREATE" && words[1] === "MATERIALIZED" && words[2] === "VIEW";
}

export function isPgConstraintTrigger(ddl: string): boolean {
  const words = leadingKeywords(ddl, 3);
  return words[0] === "CREATE" && words[1] === "CONSTRAINT" && words[2] === "TRIGGER";
}

function ensureOrReplace(ddl: string): string {
  const trimmed = ddl.trimStart();
  const indent = ddl.slice(0, ddl.length - trimmed.length);
  const upper = trimmed.toUpperCase();
  if (!upper.startsWith("CREATE")) return ddl;
  const afterCreate = trimmed.slice("CREATE".length);
  if (!/^\s/.test(afterCreate)) return ddl;
  const rest = afterCreate.trimStart();
  if (/^OR\s+REPLACE\s/i.test(rest)) return ddl;
  return `${indent}CREATE OR REPLACE ${rest}`;
}

function ensureOrAlter(ddl: string): string {
  const trimmed = ddl.trimStart();
  const indent = ddl.slice(0, ddl.length - trimmed.length);
  const upper = trimmed.toUpperCase();
  if (!upper.startsWith("CREATE")) return ddl;
  const afterCreate = trimmed.slice("CREATE".length);
  if (!/^\s/.test(afterCreate)) return ddl;
  const rest = afterCreate.trimStart();
  if (/^OR\s+ALTER\s/i.test(rest)) return ddl;
  return `${indent}CREATE OR ALTER ${rest}`;
}

function qualifyMysqlView(ddl: string, objectName: string): string {
  const dot = objectName.indexOf(".");
  if (dot < 0) return ddl;
  const schema = objectName.slice(0, dot);
  const short = objectName.slice(dot + 1);
  const quotedShort = quoteIdent("mysql", short);
  const quotedFull = `${quoteIdent("mysql", schema)}.${quotedShort}`;
  const needleUpper = `VIEW ${quotedShort.toUpperCase()}`;
  const upper = ddl.toUpperCase();
  let start = 0;
  while (true) {
    const pos = upper.indexOf(needleUpper, start);
    if (pos < 0) return ddl;
    const beforeOk = pos === 0 || /\s/.test(ddl[pos - 1] ?? "");
    const end = pos + `VIEW ${quotedShort}`.length;
    const afterChar = ddl[end];
    const afterOk = afterChar === undefined || /\s|\(/.test(afterChar);
    if (beforeOk && afterOk) {
      return `${ddl.slice(0, pos)}VIEW ${quotedFull}${ddl.slice(end)}`;
    }
    start = pos + 4;
  }
}

/** 生成新建对象 SQL 模板（与 `objects.rs::template` 一致）。 */
export function buildObjectTemplate(
  dialect: MockDialect,
  kind: ManagedKind,
  defaultSchema: string | null,
  sampleTable: string | null,
): ObjectTemplate {
  requireManagedKind(dialect, kind);
  const schema =
    dialect === "sqlite"
      ? null
      : dialect === "mysql"
        ? defaultSchema && defaultSchema.length > 0
          ? defaultSchema
          : "your_db"
        : dialect === "mssql"
          ? defaultSchema && defaultSchema.length > 0
            ? defaultSchema
            : "dbo"
          : defaultSchema && defaultSchema.length > 0
            ? defaultSchema
            : "public";
  const qual = (name: string) =>
    schema
      ? `${quoteIdent(dialect, schema)}.${quoteIdent(dialect, name)}`
      : quoteIdent(dialect, name);
  const table =
    sampleTable && sampleTable.trim().length > 0
      ? quoteObjectName(dialect, sampleTable.trim())
      : qual("your_table");

  if (dialect === "sqlite" && kind === "view") {
    return { kind, sql: `CREATE VIEW ${qual("new_view")} AS\nSELECT *\nFROM ${table}\nLIMIT 100;` };
  }
  if (kind === "view") {
    return { kind, sql: `CREATE VIEW ${qual("new_view")} AS\nSELECT *\nFROM ${table};` };
  }
  if (dialect === "sqlite" && kind === "trigger") {
    return {
      kind,
      sql: `CREATE TRIGGER ${qual("new_trigger")}\nAFTER INSERT ON ${table}\nBEGIN\n  SELECT 1;\nEND;`,
    };
  }
  if (dialect === "mysql" && kind === "trigger") {
    return {
      kind,
      sql: `CREATE TRIGGER ${qual("new_trigger")}\nAFTER INSERT ON ${table}\nFOR EACH ROW\nBEGIN\n  SET @last_inserted = 1;\nEND;`,
    };
  }
  if (dialect === "postgres" && kind === "trigger") {
    return {
      kind,
      sql: `-- PostgreSQL 触发器需绑定一个 RETURNS trigger 的触发器函数\nCREATE TRIGGER ${quoteIdent("postgres", "new_trigger")}\nAFTER INSERT ON ${table}\nFOR EACH ROW\nEXECUTE FUNCTION ${qual("your_trigger_fn")}();`,
      note: "PostgreSQL 的触发器需要指向一个已存在的 RETURNS trigger 函数",
    };
  }
  if (dialect === "mysql" && kind === "function") {
    return {
      kind,
      sql: `CREATE FUNCTION ${qual("new_function")}(n INT)\nRETURNS INT\nDETERMINISTIC\nBEGIN\n  RETURN n + 1;\nEND;`,
    };
  }
  if (dialect === "postgres" && kind === "function") {
    return {
      kind,
      sql: `CREATE FUNCTION ${qual("new_function")}(n integer)\nRETURNS integer\nLANGUAGE sql\nAS $$\n  SELECT n + 1;\n$$;`,
    };
  }
  if (dialect === "mysql" && kind === "procedure") {
    return {
      kind,
      sql: `CREATE PROCEDURE ${qual("new_procedure")}(IN n INT)\nBEGIN\n  SELECT n;\nEND;`,
    };
  }
  if (dialect === "mssql" && kind === "trigger") {
    return {
      kind,
      sql: `CREATE TRIGGER ${qual("new_trigger")}\nON ${table}\nAFTER INSERT\nAS\nBEGIN\n  SET NOCOUNT ON;\n  SELECT 1;\nEND;`,
    };
  }
  if (dialect === "mssql" && kind === "function") {
    return {
      kind,
      sql: `CREATE FUNCTION ${qual("new_function")}(@n INT)\nRETURNS INT\nAS\nBEGIN\n  RETURN @n + 1;\nEND;`,
    };
  }
  if (dialect === "mssql" && kind === "procedure") {
    return {
      kind,
      sql: `CREATE PROCEDURE ${qual("new_procedure")}\n  @n INT\nAS\nBEGIN\n  SET NOCOUNT ON;\n  SELECT @n;\nEND;`,
    };
  }
  return {
    kind,
    sql: `CREATE PROCEDURE ${qual("new_procedure")}(IN n integer)\nLANGUAGE plpgsql\nAS $$\nBEGIN\n  PERFORM n;\nEND;\n$$;`,
  };
}

/** 按方言与对象当前 DDL 生成编辑草稿（与 `objects.rs::edit_draft` 一致）。 */
export function buildObjectEditDraft(
  dialect: MockDialect,
  object: DbObject,
  currentDdl: string,
): ObjectEditDraft {
  const managed = requireManagedKind(dialect, object.kind);
  if (dialect === "sqlite") {
    return {
      object: { ...object },
      currentDdl,
      editableSql: currentDdl,
      canReplace: true,
      notice:
        managed === "view"
          ? "SQLite 不支持 CREATE OR REPLACE VIEW：确认后将在同一事务内先 DROP 再 CREATE（失败自动回滚），执行前保留当前定义快照"
          : "SQLite 不支持 CREATE OR REPLACE TRIGGER：确认后将在同一事务内先 DROP 再 CREATE（失败自动回滚），执行前保留当前定义快照",
    };
  }
  if (dialect === "mysql") {
    if (managed === "view") {
      return {
        object: { ...object },
        currentDdl,
        editableSql: qualifyMysqlView(ensureOrReplace(currentDdl), object.name),
        canReplace: true,
        notice: "将通过 CREATE OR REPLACE VIEW 原地替换；执行前会自动保留当前定义快照",
      };
    }
    return {
      object: { ...object },
      currentDdl,
      editableSql: currentDdl,
      canReplace: false,
      notice: `MySQL / MariaDB 的 DDL 会隐式提交，且不支持对${LABELS[managed]}原子执行 CREATE OR REPLACE；为避免删除后重建失败无法回滚，请复制定义后按需先删除再新建（删除前会自动保留定义快照）`,
    };
  }
  if (dialect === "mssql") {
    return {
      object: { ...object },
      currentDdl,
      editableSql: ensureOrAlter(currentDdl),
      canReplace: true,
      notice: `将通过 CREATE OR ALTER 原地替换${LABELS[managed]}（需 SQL Server 2016 SP1+）；执行前会自动保留当前定义快照`,
    };
  }
  // PostgreSQL
  if (managed === "view") {
    if (isPgMaterializedView(currentDdl)) {
      return {
        object: { ...object },
        currentDdl,
        editableSql: currentDdl,
        canReplace: false,
        notice:
          "PostgreSQL 不支持 CREATE OR REPLACE MATERIALIZED VIEW：请新建物化视图或先删除后再重建（删除前会自动保留定义快照）",
      };
    }
    return {
      object: { ...object },
      currentDdl,
      editableSql: ensureOrReplace(currentDdl),
      canReplace: true,
      notice:
        "将通过 CREATE OR REPLACE VIEW 原地替换；执行前会自动保留当前定义快照（PostgreSQL 不允许删除已有列或改变已有列的类型）",
    };
  }
  if (managed === "trigger") {
    if (isPgConstraintTrigger(currentDdl)) {
      return {
        object: { ...object },
        currentDdl,
        editableSql: currentDdl,
        canReplace: false,
        notice:
          "PostgreSQL 不支持 CREATE OR REPLACE CONSTRAINT TRIGGER：请先删除后再重建（删除前会自动保留定义快照）",
      };
    }
    return {
      object: { ...object },
      currentDdl,
      editableSql: ensureOrReplace(currentDdl),
      canReplace: true,
      notice:
        "将通过 CREATE OR REPLACE TRIGGER 原地替换（需 PostgreSQL 14+）；执行前会自动保留当前定义快照",
    };
  }
  if (managed === "function") {
    return {
      object: { ...object },
      currentDdl,
      editableSql: ensureOrReplace(currentDdl),
      canReplace: true,
      notice:
        "将通过 CREATE OR REPLACE FUNCTION 原地替换；执行前会自动保留当前定义快照（修改参数签名会变成重载函数，请保持原参数类型）",
    };
  }
  return {
    object: { ...object },
    currentDdl,
    editableSql: ensureOrReplace(currentDdl),
    canReplace: true,
    notice:
      "将通过 CREATE OR REPLACE PROCEDURE 原地替换；执行前会自动保留当前定义快照（修改参数签名会变成重载过程，请保持原参数类型）",
  };
}

/** 生成删除对象的标准 `DROP …` 语句（与 `objects.rs::drop_sql` 一致）。 */
export function buildObjectDropSql(
  dialect: MockDialect,
  object: DbObject,
  currentDdl: string,
  cascade: boolean,
): string {
  const managed = requireManagedKind(dialect, object.kind);
  if (cascade && dialect !== "postgres") {
    fail("validation", "只有 PostgreSQL 支持 DROP … CASCADE");
  }
  const suffix = cascade ? " CASCADE" : "";
  if (managed === "view") {
    const kw =
      dialect === "postgres" && isPgMaterializedView(currentDdl) ? "MATERIALIZED VIEW" : "VIEW";
    return `DROP ${kw} ${quoteObjectName(dialect, object.name)}${suffix}`;
  }
  if (managed === "trigger") {
    if (dialect !== "postgres") {
      return `DROP TRIGGER ${quoteObjectName(dialect, object.name)}`;
    }
    const table = object.table?.trim();
    if (!table) fail("validation", "PostgreSQL 删除触发器需要指定所属表");
    const trg = quoteIdent("postgres", shortIdent("postgres", object.name));
    return `DROP TRIGGER ${trg} ON ${quoteObjectName("postgres", table)}${suffix}`;
  }
  const kw = managed === "function" ? "FUNCTION" : "PROCEDURE";
  if (dialect === "mysql" || dialect === "mssql") {
    return `DROP ${kw} ${quoteObjectName(dialect, object.name)}`;
  }
  if (object.signature === undefined) {
    fail("validation", "PostgreSQL 删除函数或存储过程需要明确参数签名");
  }
  if (object.signature.includes(";")) {
    fail("blocked", "无法安全生成删除语句");
  }
  return `DROP ${kw} ${quoteObjectName("postgres", object.name)}(${object.signature})${suffix}`;
}

export interface ObjectsMockHost {
  dialectOf: (connectionId: string) => MockDialect;
  readOnlyOf: (connectionId: string) => boolean;
  defaultSchemaOf: (connectionId: string) => string | null;
  listObjectsOf: (connectionId: string) => DbObject[];
  ddlOf: (connectionId: string, object: DbObject) => string;
  createObject: (connectionId: string, object: DbObject, ddl: string) => void;
  replaceObject: (connectionId: string, object: DbObject, ddl: string) => void;
  dropObject: (connectionId: string, object: DbObject) => void;
  registerObjectProposal: (args: {
    connectionId: string;
    statements: string[];
    reasons: string[];
    target: string;
    tables: string[];
    protections: string[];
    run: () => void;
  }) => Proposal;
}

const unquoteIdent = (raw: string): string =>
  raw
    .split(".")
    .map((part) => {
      const trimmed = part.trim();
      if (trimmed.startsWith("[") && trimmed.endsWith("]")) {
        return trimmed.slice(1, -1).replace(/\]\]/g, "]");
      }
      return trimmed.replace(/^["`]|["`]$/g, "");
    })
    .join(".");

function stripLeadingComments(sql: string): string {
  return sql.replace(/^(?:\s|--[^\n]*\n|\/\*[\s\S]*?\*\/)+/g, "").trim();
}

/** 轻量解析浏览器预览里的 CREATE 语句，提取对象名、是否 OR REPLACE / OR ALTER、是否 TEMP、触发器所属表与 PG 参数签名。 */
function parseCreateInMock(
  dialect: MockDialect,
  kind: ManagedKind,
  sql: string,
  defaultSchema: string | null,
): { name: string; orReplace: boolean; temporary: boolean; table?: string; signature?: string } {
  const clean = stripLeadingComments(sql).replace(/;\s*$/, "").trim();
  if (!clean) fail("validation", "请输入对象定义的 SQL 语句");
  const keyword =
    kind === "procedure" && dialect === "mssql" ? "(?:PROCEDURE|PROC)" : kind.toUpperCase();
  const identPat = `(?:["\`][^"\`]+["\`]|\\[(?:[^\\]]|\\]\\])+\\]|\\w+)`;
  const replacePat = dialect === "mssql" ? `(OR\\s+ALTER\\s+)?` : `(OR\\s+REPLACE\\s+)?`;
  const re =
    kind === "view"
      ? new RegExp(
          `^CREATE\\s+${replacePat}(?:(TEMP(?:ORARY)?)\\s+)?(?:(?:ALGORITHM\\s*=\\s*\\S+|DEFINER\\s*=\\s*\\S+|SQL\\s+SECURITY\\s+\\S+|MATERIALIZED)\\s+)*VIEW\\s+(?:IF\\s+NOT\\s+EXISTS\\s+)?(${identPat}(?:\\.${identPat})?)`,
          "i",
        )
      : new RegExp(
          `^CREATE\\s+${replacePat}(?:(TEMP(?:ORARY)?)\\s+)?(?:DEFINER\\s*=\\s*\\S+\\s+)?${keyword}\\s+(?:IF\\s+NOT\\s+EXISTS\\s+)?(${identPat}(?:\\.${identPat})?)`,
          "i",
        );
  const match = re.exec(clean);
  if (!match) {
    fail(
      "blocked",
      `当前选择新建「${LABELS[kind]}」，但输入的语句不是对应的 CREATE ${LABELS[kind]} 语句；其他语句请在 SQL 编辑器里执行`,
    );
  }
  const orReplace = Boolean(match[1]);
  const temporary = Boolean(match[2]);
  let name = unquoteIdent(match[3]!);
  let table: string | undefined;
  if (kind === "trigger") {
    const onMatch = new RegExp(`\\bON\\s+(${identPat}(?:\\.${identPat})?)`, "i").exec(clean);
    if (!onMatch) fail("blocked", "无法解析触发器的 ON 表名");
    table = unquoteIdent(onMatch[1]!);
    if (dialect !== "sqlite" && !table.includes(".") && defaultSchema) {
      table = `${defaultSchema}.${table}`;
    }
    // PostgreSQL 触发器名不带模式前缀，所属模式随 ON 表决定
    if (dialect === "postgres" && !name.includes(".")) {
      const tableSchema = table.includes(".") ? table.slice(0, table.indexOf(".")) : defaultSchema;
      if (tableSchema) name = `${tableSchema}.${name}`;
    }
  }
  if (dialect !== "sqlite" && !name.includes(".") && defaultSchema) {
    name = `${defaultSchema}.${name}`;
  }
  let signature: string | undefined;
  if (dialect === "postgres" && (kind === "function" || kind === "procedure")) {
    const afterName = clean.slice(match.index + match[0].length).trimStart();
    const paren = /^\(([^)]*)\)/.exec(afterName);
    signature = paren ? paren[1]!.trim() : "";
  }
  return { name, orReplace, temporary, table, signature };
}

export function createObjectsMock(host: ObjectsMockHost) {
  const requireWritable = (connectionId: string) => {
    if (host.readOnlyOf(connectionId)) {
      fail(
        "blocked",
        "这是一个只读连接：任何来源都不能通过它修改数据。要写入请编辑连接，去掉「只读」",
      );
    }
  };

  return {
    objectTemplate: async (
      connectionId: string,
      kind: ManagedKind,
      table: string | null = null,
    ): Promise<ObjectTemplate> => {
      const dialect = host.dialectOf(connectionId);
      const sample =
        table ??
        (kind === "view" || kind === "trigger"
          ? (host.listObjectsOf(connectionId).find((o) => o.kind === "table")?.name ?? null)
          : null);
      return buildObjectTemplate(dialect, kind, host.defaultSchemaOf(connectionId), sample);
    },

    objectEditDraft: async (connectionId: string, object: DbObject): Promise<ObjectEditDraft> => {
      const dialect = host.dialectOf(connectionId);
      const currentDdl = host.ddlOf(connectionId, object);
      return buildObjectEditDraft(dialect, object, currentDdl);
    },

    objectProposeCreate: async (
      connectionId: string,
      kind: ManagedKind,
      sql: string,
    ): Promise<Proposal> => {
      requireWritable(connectionId);
      const dialect = host.dialectOf(connectionId);
      requireManagedKind(dialect, kind);
      const parsed = parseCreateInMock(dialect, kind, sql, host.defaultSchemaOf(connectionId));
      const clean = sql.trim().replace(/;\s*$/, "");
      const created: DbObject = {
        kind,
        name: parsed.name,
        ...(parsed.table ? { table: parsed.table } : {}),
        ...(parsed.signature !== undefined ? { signature: parsed.signature } : {}),
      };
      return host.registerObjectProposal({
        connectionId,
        statements: [clean],
        reasons: [`新建数据库对象（${LABELS[kind]}）`],
        target: created.name,
        tables: [],
        protections: ["浏览器预览不留快照文件：在应用里，写操作执行前会留存定义快照"],
        run: () => host.createObject(connectionId, created, `${clean};`),
      });
    },

    objectProposeReplace: async (
      connectionId: string,
      object: DbObject,
      sql: string,
      expectedDdl: string,
    ): Promise<Proposal> => {
      requireWritable(connectionId);
      const dialect = host.dialectOf(connectionId);
      const currentDdl = host.ddlOf(connectionId, object);
      if (currentDdl !== expectedDdl) {
        fail("conflict", `对象「${object.name}」的定义已被其他会话修改，请刷新最新定义后再改`);
      }
      const draft = buildObjectEditDraft(dialect, object, currentDdl);
      if (!draft.canReplace) {
        fail("validation", draft.notice ?? "这种数据库上的这类对象不支持原地替换");
      }
      const managed = requireManagedKind(dialect, object.kind);
      const parsed = parseCreateInMock(dialect, managed, sql, host.defaultSchemaOf(connectionId));
      if (parsed.temporary) {
        fail("validation", "修改永久对象的定义时不能改成 TEMPORARY / TEMP 临时对象");
      }
      if (parsed.name.toLowerCase() !== object.name.toLowerCase()) {
        fail("validation", `修改定义时不能改动对象名或所属库 / 模式（请保留「${object.name}」）`);
      }
      if (
        managed === "trigger" &&
        object.table &&
        parsed.table?.toLowerCase() !== object.table.toLowerCase()
      ) {
        fail("validation", `修改触发器定义时不能更换所属表（原所属表为「${object.table}」）`);
      }
      if (dialect === "sqlite" && parsed.orReplace) {
        fail("validation", "SQLite 不支持 CREATE OR REPLACE 语法");
      }
      if (dialect === "mssql" && !parsed.orReplace) {
        fail(
          "validation",
          `SQL Server 原地替换${LABELS[managed]}需要包含 CREATE OR ALTER（这样可由数据库原子替换，不会先删后建）`,
        );
      }
      if (dialect !== "sqlite" && dialect !== "mssql" && !parsed.orReplace) {
        fail(
          "validation",
          `原地替换${LABELS[managed]}需要包含 CREATE OR REPLACE（这样可由数据库原子替换，不会先删后建）`,
        );
      }
      const clean = sql.trim().replace(/;\s*$/, "");
      const statements =
        dialect === "sqlite"
          ? [buildObjectDropSql(dialect, object, currentDdl, false), clean]
          : [clean];
      const displayLabel =
        object.signature !== undefined ? `${object.name}(${object.signature})` : object.name;
      return host.registerObjectProposal({
        connectionId,
        statements,
        reasons: [
          dialect === "sqlite"
            ? `在同一事务内重建${LABELS[managed]}「${displayLabel}」（先 DROP 再 CREATE，失败整体回滚）`
            : dialect === "mssql"
              ? `原地替换${LABELS[managed]}「${displayLabel}」（CREATE OR ALTER）`
              : `原地替换${LABELS[managed]}「${displayLabel}」（CREATE OR REPLACE）`,
        ],
        target: object.name,
        tables: [displayLabel],
        protections: [`执行前留下定义：${displayLabel}（浏览器预览不落盘）`],
        run: () => {
          if (host.ddlOf(connectionId, object) !== currentDdl) {
            fail("conflict", `对象「${displayLabel}」的定义在评估之后变过，什么都没有执行`);
          }
          host.replaceObject(connectionId, object, `${clean};`);
        },
      });
    },

    objectProposeDrop: async (
      connectionId: string,
      object: DbObject,
      cascade = false,
    ): Promise<Proposal> => {
      requireWritable(connectionId);
      const dialect = host.dialectOf(connectionId);
      const currentDdl = host.ddlOf(connectionId, object);
      const stmt = buildObjectDropSql(dialect, object, currentDdl, cascade);
      const managed = requireManagedKind(dialect, object.kind);
      const displayLabel =
        object.signature !== undefined ? `${object.name}(${object.signature})` : object.name;
      return host.registerObjectProposal({
        connectionId,
        statements: [stmt],
        reasons: [`删除${LABELS[managed]}「${displayLabel}」${cascade ? "（带 CASCADE）" : ""}`],
        target: object.name,
        tables: [displayLabel],
        protections: [`执行前留下定义：${displayLabel}（浏览器预览不落盘）`],
        run: () => {
          if (host.ddlOf(connectionId, object) !== currentDdl) {
            fail("conflict", `对象「${displayLabel}」的定义在评估之后变过，什么都没有执行`);
          }
          host.dropObject(connectionId, object);
        },
      });
    },
  };
}
