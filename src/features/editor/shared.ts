import type {
  CompletionContext,
  CompletionResult,
  CompletionSource,
} from "@codemirror/autocomplete";
import type { SchemaEntry, SqlPart } from "@/lib/types";
import {
  MSSQL,
  MySQL,
  PostgreSQL,
  SQLite,
  type SQLDialect,
  type SQLNamespace,
} from "@codemirror/lang-sql";
import type { SqlLanguage } from "sql-formatter";

/** 执行的范围：光标所在的那一句、选中的部分、整段脚本，或者给当前这句加 EXPLAIN。 */
export type RunKind = "current" | "selection" | "all" | "explain";

export type SqlDialectName = "sqlite" | "mysql" | "postgres" | "mssql";

const DIALECTS: Readonly<Record<SqlDialectName, SQLDialect>> = {
  sqlite: SQLite,
  mysql: MySQL,
  // MariaDB 走的是 MySQL 的语法
  postgres: PostgreSQL,
  mssql: MSSQL,
};

export const dialectFor = (kind: SqlDialectName): SQLDialect => DIALECTS[kind];

const FORMAT_LANGUAGES: Readonly<Record<SqlDialectName, SqlLanguage>> = {
  sqlite: "sqlite",
  mysql: "mysql",
  postgres: "postgresql",
  mssql: "tsql",
};

/** sql-formatter 认的语言名（PostgreSQL 在它那里叫 `postgresql`）。 */
export const formatLanguage = (kind: SqlDialectName): SqlLanguage => FORMAT_LANGUAGES[kind];

/** 不是纯读的语句：要先经用户在确认卡片上同意才会执行。 */
export const isWrite = (part: SqlPart): boolean =>
  !(part.category === "read" && part.level === "l0");

/** 把后端给的"对象名 → 列"整理成补全要的层级：`模式.表` 是两级，不带模式的表只有一级。 */
export function completionSchema(entries: SchemaEntry[]): SQLNamespace {
  const root: Record<string, SQLNamespace> = {};
  for (const entry of entries) {
    const dot = entry.name.lastIndexOf(".");
    if (dot > 0) {
      const scope = entry.name.slice(0, dot);
      const table = entry.name.slice(dot + 1);
      const level = { ...((root[scope] as Record<string, SQLNamespace> | undefined) ?? {}) };
      level[table] = entry.columns;
      root[scope] = level;
    } else {
      root[entry.name] = entry.columns;
    }
  }
  return root;
}

/**
 * 猜一个默认的库 / 模式：表最多地出现在哪个里，不带前缀写表名时就按它补全。
 * 只在数据库没有报出默认的那个时用（`useDefaultSchema`）——别的模式下表更多的库很常见，一猜就错。
 */
export function defaultSchemaOf(entries: SchemaEntry[]): string | null {
  const counts = new Map<string, number>();
  for (const entry of entries) {
    const dot = entry.name.lastIndexOf(".");
    if (dot <= 0) continue;
    const scope = entry.name.slice(0, dot);
    counts.set(scope, (counts.get(scope) ?? 0) + 1);
  }
  let best: string | null = null;
  let most = 0;
  // public 是 PostgreSQL 的默认模式：表一样多时优先它
  for (const [scope, count] of counts) {
    if (count > most || (count === most && scope === "public")) {
      best = scope;
      most = count;
    }
  }
  return best;
}

/** 光标落在哪一句上：句子的范围里，或者它后面到下一句之间的空白上。找不到时返回 -1。 */
export function statementAt(parts: SqlPart[], cursor: number): number {
  let current = -1;
  for (let index = 0; index < parts.length; index += 1) {
    const part = parts[index] as SqlPart;
    if (cursor < part.start) break;
    current = index;
    if (cursor <= part.end) break;
  }
  return current;
}

/** 语句在一轮执行里的状态：标签文字与配色。 */
export const STATUS_LABEL: Readonly<Record<string, string>> = {
  pending: "等待执行",
  running: "执行中",
  awaiting: "等待确认",
  done: "完成",
  failed: "失败",
  blocked: "被拦下",
  unknown: "结果未知",
  cancelled: "已放弃",
  skipped: "未执行",
};

export const STATUS_TONE: Readonly<Record<string, string>> = {
  pending: "text-neutral-400 dark:text-neutral-600",
  running: "text-blue-600 dark:text-blue-400",
  awaiting: "text-amber-600 dark:text-amber-400",
  done: "text-green-700 dark:text-green-400",
  failed: "text-red-600 dark:text-red-400",
  blocked: "text-amber-700 dark:text-amber-400",
  unknown: "text-red-600 dark:text-red-400",
  cancelled: "text-neutral-500 dark:text-neutral-400",
  skipped: "text-neutral-400 dark:text-neutral-600",
};

/**
 * 这一句的结果要不要按"一行一步"的文本显示：PostgreSQL 的 EXPLAIN 只有单独一列。
 * MySQL 的 EXPLAIN、SQLite 的 EXPLAIN QUERY PLAN 是多列的，按表格显示更清楚。
 */
export const isPlan = (verb: string, columns: number): boolean =>
  verb.toUpperCase().startsWith("EXPLAIN") && columns === 1;

/** `12.3 秒` / `456 ms` 这样的耗时。 */
export function formatDuration(ms: number): string {
  if (ms < 1000) return `${ms} ms`;
  return `${(ms / 1000).toFixed(ms < 10_000 ? 2 : 1)} 秒`;
}

/** 这些词后面要的是表名（语言包会补表），不是列名。 */
const TABLE_POSITIONS: ReadonlySet<string> = new Set(["from", "join", "into", "update", "table"]);

/**
 * 补全的一个补充来源：当前这一句里提到的表，它们的列名在哪儿都能补。
 *
 * 语言包只在 `表.` 之后、或者 FROM 之前的 WHERE 里补列名；`select na| from customers` 这种
 * 列名写在表名前面的形式它补不出来。这里只是给提示：把这一句的文本拿来看哪些词是已知的表名，
 * 不做任何解析，也不参与执行（执行用的拆分在后端）。
 */
export function columnsSource(schema: SchemaEntry[]): CompletionSource {
  // 小写的名字 → 列：不带前缀的短名和 `模式.表` 都认
  const byName = new Map<string, readonly string[]>();
  for (const entry of schema) {
    byName.set(entry.name.toLowerCase(), entry.columns);
    const short = entry.name.slice(entry.name.lastIndexOf(".") + 1).toLowerCase();
    if (!byName.has(short)) byName.set(short, entry.columns);
  }

  return (context: CompletionContext): CompletionResult | null => {
    const word = context.matchBefore(/\w+/);
    // 还没开始输入时不主动弹（显式请求补全时除外）
    if (!word || (word.from === word.to && !context.explicit)) return null;
    const text = context.state.doc.toString();
    // `表.` 之后交给语言包：它知道别名和 `模式.表` 的层级
    if (word.from > 0 && text.charAt(word.from - 1) === ".") return null;
    const before = text.slice(Math.max(0, word.from - 12), word.from);
    const previous = before.match(/([A-Za-z_]\w*)\s*$/);
    if (previous && TABLE_POSITIONS.has(previous[1]?.toLowerCase() ?? "")) return null;

    // 这一句的文本：光标前后最近的分号之间。字符串、注释里的分号这里不去分辨，只影响提示
    const start = text.lastIndexOf(";", word.from - 1) + 1;
    const next = text.indexOf(";", context.pos);
    const statement = text.slice(start, next < 0 ? text.length : next);
    const columns = new Set<string>();
    for (const match of statement.matchAll(/[\w.]+/g)) {
      const found = byName.get(match[0].toLowerCase());
      if (found) for (const column of found) columns.add(column);
    }
    if (columns.size === 0) return null;
    return {
      from: word.from,
      to: context.pos,
      options: [...columns].map((label) => ({ label, type: "property" })),
      validFor: /^\w*$/,
    };
  };
}
