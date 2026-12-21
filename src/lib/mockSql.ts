/**
 * 浏览器预览用的 SQL 小工具：分词、按语句拆分、认几种最简单的语句。
 *
 * 只为让 SQL 编辑器在预览里走通流程（读出结果、写语句进内存版的闸门）。它不是 SQL 解析器：
 * 认不出的语句原样报"浏览器预览不支持"，不猜。真正的解析与分级在后端（`sql::analyze`），
 * 那里的规则才是规格；这里给的等级只求与后端最常见的情形一致，让界面能演示。
 */

import type { DbCell, SqlCategory, SafetyLevel, SqlPart } from "./types";

export interface Token {
  kind: "word" | "string" | "number" | "ident" | "op" | "semi" | "param";
  /** 词的内容：字符串是去掉引号的文本，标识符是去掉引号的名字，其余是原文。 */
  value: string;
  /** 在原文里的位置（含头不含尾），与 JavaScript 字符串的下标一致。 */
  start: number;
  end: number;
}

const isDigit = (ch: string | undefined): boolean => ch !== undefined && ch >= "0" && ch <= "9";
const isWordStart = (ch: string | undefined): boolean => ch !== undefined && /[A-Za-z_]/.test(ch);
const isWordChar = (ch: string | undefined): boolean =>
  ch !== undefined && /[A-Za-z0-9_$]/.test(ch);
const TWO_CHAR_OPS = ["<=", ">=", "<>", "!="];
const ONE_CHAR_OPS = "=<>(),*.;+-";

/**
 * 分词。跳过空白与注释（`--` 行注释与块注释）；字符串、加了引号的标识符各是一个词元。
 * 字符串或注释没闭合时返回 null。
 */
export function tokenize(sql: string): Token[] | null {
  const tokens: Token[] = [];
  let index = 0;
  const push = (kind: Token["kind"], value: string, start: number): void => {
    tokens.push({ kind, value, start, end: index });
  };
  while (index < sql.length) {
    const start = index;
    const ch = sql[index] ?? "";
    if (/\s/.test(ch)) {
      index += 1;
      continue;
    }
    if (sql.startsWith("--", index)) {
      const end = sql.indexOf("\n", index);
      if (end < 0) break;
      index = end + 1;
      continue;
    }
    if (sql.startsWith("/*", index)) {
      const end = sql.indexOf("*/", index + 2);
      if (end < 0) return null;
      index = end + 2;
      continue;
    }
    if (ch === "[") {
      index += 1;
      let value = "";
      let closed = false;
      while (index < sql.length) {
        const current = sql[index] ?? "";
        if (current === "]") {
          if (sql[index + 1] === "]") {
            value += "]";
            index += 2;
            continue;
          }
          index += 1;
          closed = true;
          break;
        }
        value += current;
        index += 1;
      }
      if (!closed) return null;
      push("ident", value, start);
      continue;
    }
    if (ch === "'" || ch === '"' || ch === "`") {
      const quote = ch;
      index += 1;
      let value = "";
      let closed = false;
      while (index < sql.length) {
        const current = sql[index] ?? "";
        if (current === quote) {
          if (sql[index + 1] === quote) {
            value += quote;
            index += 2;
            continue;
          }
          index += 1;
          closed = true;
          break;
        }
        value += current;
        index += 1;
      }
      if (!closed) return null;
      push(quote === "'" ? "string" : "ident", value, start);
      continue;
    }
    if (isDigit(ch)) {
      while (isDigit(sql[index])) index += 1;
      if (sql[index] === "." && isDigit(sql[index + 1])) {
        index += 1;
        while (isDigit(sql[index])) index += 1;
      }
      push("number", sql.slice(start, index), start);
      continue;
    }
    if (isWordStart(ch)) {
      while (isWordChar(sql[index])) index += 1;
      push("word", sql.slice(start, index), start);
      continue;
    }
    if (ch === "?" || ch === "$") {
      index += 1;
      while (isWordChar(sql[index])) index += 1;
      push("param", sql.slice(start, index), start);
      continue;
    }
    const two = sql.slice(index, index + 2);
    if (TWO_CHAR_OPS.includes(two)) {
      index += 2;
      push("op", two, start);
      continue;
    }
    if (ONE_CHAR_OPS.includes(ch)) {
      index += 1;
      push(ch === ";" ? "semi" : "op", ch, start);
      continue;
    }
    // 认不得的字符：当成一个运算符，免得死循环
    index += 1;
    push("op", ch, start);
  }
  return tokens;
}

/** 按动词给出等级与类别（只求与后端最常见的情形一致）。 */
function grade(
  words: string[],
  tokens: Token[],
): { category: SqlCategory; level: SafetyLevel; refused: string | null; isQuery: boolean } {
  const [first = "", second = ""] = words;
  const verb = first.toUpperCase();
  const keyword = (index: number): string => (words[index] ?? "").toUpperCase();
  const hasWhere = words.some((word) => word.toUpperCase() === "WHERE");
  switch (verb) {
    case "SELECT":
    case "SHOW":
    case "DESCRIBE":
    case "DESC":
    case "VALUES":
      return {
        category: "read",
        level: "l0",
        refused: null,
        isQuery: verb === "SELECT" || verb === "VALUES",
      };
    case "EXPLAIN":
      if (second.toUpperCase() === "ANALYZE")
        return { category: "read", level: "l1", refused: null, isQuery: false };
      return { category: "read", level: "l0", refused: null, isQuery: false };
    case "PRAGMA":
      if (tokens.some((token) => token.kind === "op" && token.value === "="))
        return {
          category: "admin",
          level: "l2",
          refused: null,
          isQuery: false,
        };
      return { category: "read", level: "l0", refused: null, isQuery: false };
    case "INSERT":
    case "REPLACE":
      return { category: "dml", level: "l1", refused: null, isQuery: false };
    case "UPDATE":
    case "DELETE":
      return hasWhere
        ? { category: "dml", level: "l1", refused: null, isQuery: false }
        : { category: "dml", level: "l2", refused: null, isQuery: false };
    case "CREATE":
      if (["USER", "ROLE", "EXTENSION", "SERVER"].includes(keyword(1)))
        return { category: "admin", level: "l3", refused: null, isQuery: false };
      return { category: "ddl", level: "l2", refused: null, isQuery: false };
    case "DROP":
      if (["DATABASE", "SCHEMA", "USER", "ROLE"].includes(keyword(1)))
        return {
          category: /DATABASE|SCHEMA/.test(keyword(1)) ? "ddl" : "admin",
          level: "l3",
          refused: null,
          isQuery: false,
        };
      return { category: "ddl", level: "l2", refused: null, isQuery: false };
    case "ALTER":
    case "TRUNCATE":
    case "RENAME":
      return { category: "ddl", level: "l2", refused: null, isQuery: false };
    case "GRANT":
    case "REVOKE":
      return { category: "admin", level: "l3", refused: null, isQuery: false };
    case "BEGIN":
    case "COMMIT":
    case "ROLLBACK":
    case "SAVEPOINT":
    case "START":
      return {
        category: "admin",
        level: "l3",
        refused: "事务由 DBHarbor 的闸门统一开启和提交，语句里不能自己开关事务",
        isQuery: false,
      };
    case "SET":
    case "RESET":
    case "USE":
    case "COPY":
    case "ATTACH":
    case "DETACH":
    case "PREPARE":
    case "EXECUTE":
    case "DEALLOCATE":
      return {
        category: "admin",
        level: "l3",
        refused: "这条语句会改变连接的会话状态，闸门无法为它留镜像，不能执行",
        isQuery: false,
      };
    default:
      return {
        category: "unknown",
        level: "l3",
        refused: "无法识别的语句类型，不执行",
        isQuery: false,
      };
  }
}

function reasonsFor(verb: string, hasWhere: boolean, level: SafetyLevel): string[] {
  const upper = verb.toUpperCase();
  if (upper === "SELECT") return [];
  if (upper === "EXPLAIN") return [];
  if (upper === "UPDATE" || upper === "DELETE")
    return hasWhere
      ? [
          upper === "UPDATE"
            ? "按条件修改行：执行前把要改的行完整留底"
            : "按条件删除行：被删的行完整留底，可以从回收站恢复",
        ]
      : [`${upper} 没有 WHERE：会改到表里的每一行`];
  if (upper === "INSERT") return ["新增行：执行后读回实际生成的主键，撤销时按主键删除"];
  if (level === "l2") return ["新建或修改数据库对象（结构、设置）"];
  if (level === "l3") return ["高风险的语句"];
  return [];
}

/** 按语句拆开：每句带着它在原文里的位置与大致的结论。 */
export function splitSql(sql: string): SqlPart[] {
  const tokens = tokenize(sql) ?? [];
  const parts: SqlPart[] = [];
  let depth = 0;
  let start: number | null = null;
  let end = -1;
  let piece: Token[] = [];
  const flush = (): void => {
    if (start === null || piece.length === 0) return;
    const words = piece.filter((token) => token.kind === "word").map((token) => token.value);
    const { category, level, refused, isQuery } = grade(words, piece);
    const verb = piece.find((token) => token.kind === "word")?.value.toUpperCase() ?? "";
    const analyzed = ["EXPLAIN", "CREATE", "DROP"].includes(verb)
      ? [verb, (words[1] ?? "").toUpperCase()].filter(Boolean).join(" ")
      : verb;
    parts.push({
      start,
      end,
      sql: sql.slice(start, end),
      verb: analyzed,
      category,
      level,
      reasons: reasonsFor(
        verb,
        words.some((w) => w.toUpperCase() === "WHERE"),
        level,
      ),
      tables: [],
      target: null,
      isQuery,
      blacklisted: [],
      placeholders: piece.filter((token) => token.kind === "param").length,
      refused,
      hasCredentials: false,
    });
    start = null;
    piece = [];
  };
  for (const token of tokens) {
    if (token.kind === "semi" && depth === 0) {
      end = token.start;
      flush();
      continue;
    }
    if (token.kind === "op" && token.value === "(") depth += 1;
    if (token.kind === "op" && token.value === ")") depth = Math.max(0, depth - 1);
    if (start === null) start = token.start;
    end = token.end;
    piece.push(token);
  }
  flush();
  return parts;
}

// ---------------------------------------------------------------------------
// 认几种最简单的语句
// ---------------------------------------------------------------------------

export type MockCondition = {
  column: string;
  op: "=" | "!=" | "<" | ">" | "<=" | ">=" | "like" | "is_null" | "is_not_null";
  value?: DbCell;
};

export interface MockSelect {
  type: "select";
  /** `star` 是全部列，`count` 是 count(*)，否则是点名的列。 */
  columns: "star" | "count" | string[];
  /** count(*) 的列名。 */
  alias: string;
  /** 没有 FROM（`SELECT 1`）时为 null，结果由 `constants` 给出。 */
  table: string | null;
  where: MockCondition[];
  orderBy: { column: string; desc: boolean } | null;
  limit: number | null;
  /** 没有 FROM 的查询里各个位置的值与列名。 */
  constants: { name: string; value: DbCell }[];
}

export interface MockStatement {
  type: "select" | "insert" | "update" | "delete" | "explain" | "unsupported";
  select?: MockSelect;
  /** EXPLAIN ANALYZE 会真的执行里面的语句。 */
  analyze?: boolean;
  insert?: { table: string; columns: string[]; values: DbCell[] };
  update?: { table: string; sets: { column: string; value: DbCell }[]; where: MockCondition[] };
  delete?: { table: string; where: MockCondition[] };
  /** `unsupported` 时的说明。 */
  reason?: string;
}

class Unsupported extends Error {}

/** 认一句话。认不出（或者不是支持的那几种）时返回 `unsupported`，说明里写明原因。 */
export function parseSql(sql: string): MockStatement {
  const tokens = tokenize(sql);
  if (!tokens) return { type: "unsupported", reason: "字符串或注释没有闭合" };
  const significant = tokens.filter((token) => token.kind !== "semi");
  if (significant.length === 0) return { type: "unsupported", reason: "没有可执行的语句" };
  const first = significant[0];
  if (!first || first.kind !== "word")
    return {
      type: "unsupported",
      reason: "浏览器预览只支持简单的 SELECT / INSERT / UPDATE / DELETE / EXPLAIN",
    };
  try {
    return parseStatement(significant);
  } catch (err) {
    if (err instanceof Unsupported) return { type: "unsupported", reason: err.message };
    throw err;
  }
}

const nope = (why: string): Unsupported =>
  new Unsupported(`浏览器预览只支持简单的 SELECT / INSERT / UPDATE / DELETE / EXPLAIN（${why}）`);

class Reader {
  index = 0;
  constructor(private readonly tokens: Token[]) {}

  get current(): Token | undefined {
    return this.tokens[this.index];
  }

  peek(offset = 0): Token | undefined {
    return this.tokens[this.index + offset];
  }

  next(): Token {
    const token = this.tokens[this.index];
    if (!token) throw nope("语句在中间就结束了");
    this.index += 1;
    return token;
  }

  /** 当前位置是不是这个关键字（不区分大小写）。 */
  atKeyword(word: string): boolean {
    const token = this.current;
    return token?.kind === "word" && token.value.toUpperCase() === word;
  }

  takeKeyword(word: string): boolean {
    if (!this.atKeyword(word)) return false;
    this.index += 1;
    return true;
  }

  expectKeyword(word: string): void {
    if (!this.takeKeyword(word)) throw nope(`这里应当是 ${word}`);
  }

  takeOp(value: string): boolean {
    const token = this.current;
    if (token?.kind !== "op" || token.value !== value) return false;
    this.index += 1;
    return true;
  }

  expectOp(value: string): void {
    if (!this.takeOp(value)) throw nope(`这里应当是 ${value}`);
  }

  name(): string {
    const token = this.next();
    if (token.kind === "ident" || token.kind === "word") return token.value;
    throw nope("这里应当是一个名字");
  }

  literal(): DbCell {
    const token = this.next();
    if (token.kind === "string") return { kind: "text", value: token.value };
    if (token.kind === "number")
      return token.value.includes(".")
        ? { kind: "float", value: token.value }
        : { kind: "int", value: token.value };
    if (token.kind === "param") throw nope("带参数的语句");
    if (token.kind === "word") {
      const word = token.value.toUpperCase();
      if (word === "NULL") return { kind: "null" };
      if (word === "TRUE" || word === "FALSE")
        return { kind: "bool", value: word === "TRUE" ? "true" : "false" };
    }
    if (token.kind === "op" && (token.value === "-" || token.value === "+")) {
      const number = this.next();
      if (number.kind !== "number") throw nope("这里应当是一个数");
      return {
        kind: number.value.includes(".") ? "float" : "int",
        value: token.value === "-" ? `-${number.value}` : number.value,
      };
    }
    throw nope("这里应当是一个值");
  }

  /** 剩下的全是没认出来的东西。 */
  expectEnd(): void {
    if (this.index < this.tokens.length)
      throw nope(`到「${this.tokens[this.index]?.value}」就认不出了`);
  }
}

function parseStatement(tokens: Token[]): MockStatement {
  const reader = new Reader(tokens);
  if (reader.takeKeyword("EXPLAIN")) {
    const analyze = reader.takeKeyword("ANALYZE");
    if (!analyze) {
      // EXPLAIN QUERY PLAN（SQLite 的写法）
      if (reader.takeKeyword("QUERY")) reader.expectKeyword("PLAN");
    }
    if (reader.atKeyword("SELECT")) {
      const select = parseSelect(reader);
      reader.expectEnd();
      return { type: "explain", analyze, select };
    }
    throw nope("浏览器预览只能解释 SELECT");
  }
  if (reader.atKeyword("SELECT") || reader.atKeyword("WITH")) {
    const select = parseSelect(reader);
    reader.expectEnd();
    return { type: "select", select };
  }
  if (reader.takeKeyword("INSERT")) {
    // INSERT OR REPLACE / OR IGNORE：这里不区分
    if (reader.takeKeyword("OR")) reader.name();
    reader.expectKeyword("INTO");
    const table = reader.name();
    const columns: string[] = [];
    if (reader.takeOp("(")) {
      columns.push(reader.name());
      while (reader.takeOp(",")) columns.push(reader.name());
      reader.expectOp(")");
    }
    reader.expectKeyword("VALUES");
    reader.expectOp("(");
    const values: DbCell[] = [reader.literal()];
    while (reader.takeOp(",")) values.push(reader.literal());
    reader.expectOp(")");
    reader.expectEnd();
    if (columns.length > 0 && columns.length !== values.length) throw nope("列数与值的个数对不上");
    return { type: "insert", insert: { table, columns, values } };
  }
  if (reader.takeKeyword("UPDATE")) {
    const table = reader.name();
    if (reader.takeKeyword("AS")) reader.name();
    reader.expectKeyword("SET");
    const sets: { column: string; value: DbCell }[] = [];
    do {
      const column = reader.name();
      reader.expectOp("=");
      sets.push({ column, value: reader.literal() });
    } while (reader.takeOp(","));
    const where = parseWhere(reader);
    if (reader.takeKeyword("LIMIT")) reader.next();
    reader.expectEnd();
    return { type: "update", update: { table, sets, where } };
  }
  if (reader.takeKeyword("DELETE")) {
    reader.expectKeyword("FROM");
    const table = reader.name();
    const where = parseWhere(reader);
    reader.expectEnd();
    return { type: "delete", delete: { table, where } };
  }
  throw nope(`不支持以 ${tokens[0]?.value} 开头的语句`);
}

function parseSelect(reader: Reader): MockSelect {
  reader.expectKeyword("SELECT");
  let columns: MockSelect["columns"] = [];
  let alias = "count";
  /** 没有 FROM 的查询（`SELECT 1`、`SELECT now() AS t` 在预览里只能是具体的值）。 */
  const constants: { name: string; value: DbCell }[] = [];
  let star = false;
  let count = false;
  if (reader.takeOp("*")) {
    star = true;
  } else {
    for (;;) {
      if (reader.atKeyword("COUNT")) {
        reader.next();
        reader.expectOp("(");
        if (!reader.takeOp("*")) reader.name();
        reader.expectOp(")");
        count = true;
        if (reader.takeKeyword("AS")) alias = reader.name();
      } else if (
        reader.atKeyword("NULL") ||
        reader.atKeyword("TRUE") ||
        reader.atKeyword("FALSE")
      ) {
        const value = reader.literal();
        const name = reader.takeKeyword("AS") ? reader.name() : (value.value ?? "null");
        constants.push({ name, value });
      } else {
        const token = reader.current;
        if (!token) throw nope("SELECT 后面缺了内容");
        if (token.kind === "string" || token.kind === "number") {
          const value = reader.literal();
          const name = reader.takeKeyword("AS") ? reader.name() : (value.value ?? "");
          constants.push({ name, value });
        } else {
          columns.push(reader.name());
          // 列别名不参与求值
          if (reader.takeKeyword("AS")) reader.name();
        }
      }
      if (!reader.takeOp(",")) break;
    }
  }
  if (star) columns = "star";
  else if (count) columns = "count";
  else if (columns.length === 0 && constants.length > 0)
    columns = constants.map((item) => item.name);
  let table: string | null = null;
  const where: MockCondition[] = [];
  let orderBy: MockSelect["orderBy"] = null;
  let limit: number | null = null;
  if (reader.takeKeyword("FROM")) {
    table = reader.name();
    where.push(...parseWhere(reader));
    if (reader.takeKeyword("ORDER")) {
      reader.expectKeyword("BY");
      const column = reader.name();
      const desc = reader.takeKeyword("DESC");
      reader.takeKeyword("ASC");
      orderBy = { column, desc };
    }
    if (reader.takeKeyword("LIMIT")) {
      const token = reader.next();
      if (token.kind !== "number") throw nope("LIMIT 后面应当是一个数");
      limit = Number(token.value);
    }
  } else if (count || columns.length > constants.length || columns.includes("")) {
    // 没有 FROM 却点了列名（或 count(*)）：预览里算不出来
    throw nope("没有 FROM 的查询只能是具体的值");
  }
  return { type: "select", columns, alias, table, where, orderBy, limit, constants };
}

function parseWhere(reader: Reader): MockCondition[] {
  const conditions: MockCondition[] = [];
  if (!reader.takeKeyword("WHERE")) return conditions;
  for (;;) {
    const column = reader.name();
    if (reader.takeKeyword("IS")) {
      const not = reader.takeKeyword("NOT");
      reader.expectKeyword("NULL");
      conditions.push({ column, op: not ? "is_not_null" : "is_null" });
    } else if (reader.takeKeyword("LIKE")) {
      conditions.push({ column, op: "like", value: reader.literal() });
    } else {
      const token = reader.next();
      if (token.kind !== "op" || !["=", "!=", "<>", "<", ">", "<=", ">="].includes(token.value))
        throw nope("这里应当是比较运算符");
      conditions.push({
        column,
        op: token.value === "<>" ? "!=" : (token.value as MockCondition["op"]),
        value: reader.literal(),
      });
    }
    if (!reader.takeKeyword("AND")) break;
  }
  return conditions;
}
