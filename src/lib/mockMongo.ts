/**
 * 浏览器预览模式下的 MongoDB 内存替身，与后端 `drivers::mongo::{policy, mod}` 保持同口径：
 * - 同款 fail-closed 聚合管道分类器与 JS 操作符拦截（由 `scripts/check-mock-parity.mjs` 逐字对账）
 * - 内置 `shop` / `analytics` 示例库与嵌套文档、数组、索引、分页筛选与常用聚合阶段
 * - 全部写操作及 `$out` / `$merge` 仅产出 Proposal，经统一 `safetyConfirm` 执行并记入变更历史
 */

import { AppError } from "./error";
import type {
  MongoAggregateOutcome,
  MongoAggregateRequest,
  MongoCollectionInfo,
  MongoDocItem,
  MongoFindPage,
  MongoFindRequest,
  MongoIndexInfo,
  MongoMutation,
  MongoOverview,
  Proposal,
  SafetyLevel,
} from "./types";

const MAX_DOC_JSON_BYTES = 4 * 1024 * 1024;
const MAX_FILTER_JSON_BYTES = 64 * 1024;
const MAX_PIPELINE_JSON_BYTES = 512 * 1024;
const MAX_PIPELINE_STAGES = 64;
const MAX_JSON_DEPTH = 64;
const MAX_COLLECTION_BYTES = 120;
const MAX_PAGE_SIZE = 200;
const MAX_AGG_LIMIT = 1000;

const SYSTEM_DATABASES = new Set(["admin", "local", "config"]);

const READONLY_STAGES = new Set([
  "$match",
  "$project",
  "$addFields",
  "$set",
  "$unset",
  "$group",
  "$sort",
  "$limit",
  "$skip",
  "$count",
  "$unwind",
  "$lookup",
  "$graphLookup",
  "$facet",
  "$bucket",
  "$bucketAuto",
  "$sortByCount",
  "$sample",
  "$replaceRoot",
  "$replaceWith",
  "$redact",
  "$unionWith",
  "$densify",
  "$fill",
  "$setWindowFields",
  "$geoNear",
  "$documents",
  "$collStats",
  "$indexStats",
]);

const BLOCKED_ADMIN_STAGES = new Set([
  "$currentOp",
  "$listSessions",
  "$listLocalSessions",
  "$planCacheStats",
]);

export interface MockMongoWriteSpec {
  level: SafetyLevel;
  kind: string;
  database: string;
  collection: string;
  target: string;
  tables: string[];
  explicitPhrase: string | null;
  statements: string[];
  reasons: string[];
  estimatedRows: number;
}

export type MockPipelineClass =
  | { kind: "readonly"; stages: Array<Record<string, unknown>> }
  | {
      kind: "write";
      spec: MockMongoWriteSpec;
      stages: Array<Record<string, unknown>>;
      outDb: string;
      outColl: string;
      stageName: "$out" | "$merge";
    }
  | { kind: "blocked"; reason: string };

function fail(code: AppError["code"], message: string): never {
  throw new AppError(code, message);
}

function byteLength(text: string): number {
  return new TextEncoder().encode(text).length;
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isSystemDatabase(name: string): boolean {
  return SYSTEM_DATABASES.has(name.toLowerCase());
}

export function checkMongoDbName(label: string, name: string): void {
  if (name.length === 0) fail("validation", `${label}不能为空`);
  if (byteLength(name) > 63) fail("validation", `${label}过长（MongoDB 限制最多 63 字节）`);
  for (const ch of name) {
    const code = ch.charCodeAt(0);
    if (
      ch === "/" ||
      ch === "\\" ||
      ch === "." ||
      ch === '"' ||
      ch === "$" ||
      ch === "*" ||
      ch === "<" ||
      ch === ">" ||
      ch === ":" ||
      ch === "|" ||
      ch === "?" ||
      /\s/.test(ch) ||
      code <= 0x1f ||
      code === 0x7f
    ) {
      fail("validation", `${label}包含 MongoDB 不允许的字符`);
    }
  }
}

export function validateCollectionName(name: string): void {
  if (name.trim().length === 0) fail("validation", "集合名不能为空或仅包含空白字符");
  if (byteLength(name) > MAX_COLLECTION_BYTES) {
    fail("validation", `集合名过长（最多 ${MAX_COLLECTION_BYTES} 字节）`);
  }
  for (const ch of name) {
    const code = ch.charCodeAt(0);
    if (ch === "\0" || ch === "$" || code <= 0x1f || code === 0x7f) {
      fail("validation", "集合名不能包含 `$`、空字符或控制字符");
    }
  }
  if (name.startsWith("system.")) {
    fail("blocked", "不允许操作 MongoDB 内部系统集合（system.*）");
  }
}

function validateReadTarget(database: string, collection: string): void {
  checkMongoDbName("数据库名", database);
  validateCollectionName(collection);
}

function validateWriteTarget(database: string, collection: string): void {
  checkMongoDbName("数据库名", database);
  if (isSystemDatabase(database)) {
    fail("blocked", `不能修改或删除 MongoDB 系统库「${database}」中的数据或集合`);
  }
  validateCollectionName(collection);
}

/** 与 Rust `drivers::mongo::policy::forbid_js_operators` 同口径。 */
export function forbidJsOperators(value: unknown, depth = 0): void {
  if (depth > MAX_JSON_DEPTH) fail("validation", "JSON 嵌套层数过深（最多 64 层）");
  if (Array.isArray(value)) {
    for (const item of value) forbidJsOperators(item, depth + 1);
    return;
  }
  if (isPlainObject(value)) {
    for (const [k, v] of Object.entries(value)) {
      if (k === "$where" || k === "$function" || k === "$accumulator") {
        fail(
          "blocked",
          `禁止使用 \`${k}\`：该操作符会在 MongoDB 服务端执行任意 JavaScript，已按安全策略拦截`,
        );
      }
      forbidJsOperators(v, depth + 1);
    }
  }
}

function compactPreview(raw: string, maxChars: number): string {
  const compact = raw.trim().replace(/\s+/g, " ");
  const chars = Array.from(compact);
  return chars.length > maxChars ? `${chars.slice(0, maxChars).join("")}…` : compact;
}

function parseJsonObject(
  raw: string,
  label: string,
  maxBytes: number,
  rejectJs: boolean,
): Record<string, unknown> {
  if (byteLength(raw) > maxBytes) {
    fail("validation", `${label}过大（最多 ${Math.floor(maxBytes / 1024)} KiB）`);
  }
  const trimmed = raw.trim();
  if (trimmed.length === 0) return {};
  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch (err) {
    fail(
      "validation",
      `${label}不是合法 JSON：${err instanceof Error ? err.message : String(err)}`,
    );
  }
  if (!isPlainObject(parsed)) {
    fail("validation", `${label}必须是 JSON 对象（例如 { ... }）`);
  }
  if (rejectJs) forbidJsOperators(parsed);
  return parsed;
}

function parseNonEmptyObject(raw: string, label: string): Record<string, unknown> {
  if (raw.trim().length === 0) fail("validation", `${label}不能为空`);
  return parseJsonObject(raw, label, MAX_DOC_JSON_BYTES, false);
}

function extractWriteStageTarget(
  currentDb: string,
  op: "$out" | "$merge",
  body: unknown,
): { db: string; coll: string } {
  if (op === "$out") {
    if (typeof body === "string") return { db: currentDb, coll: body };
    if (isPlainObject(body)) {
      if ("db" in body && typeof body.db !== "string") {
        throw new Error("`$out.db` 字段必须是字符串");
      }
      const db = typeof body.db === "string" ? body.db : currentDb;
      if (typeof body.coll !== "string") {
        throw new Error("`$out` 对象写法必须指定字符串字段 `coll`");
      }
      return { db, coll: body.coll };
    }
    throw new Error("`$out` 必须是目标集合名字符串或 `{ db, coll }` 对象");
  }
  if (!isPlainObject(body)) throw new Error("`$merge` 必须是包含 `into` 字段的对象");
  if (!("into" in body)) throw new Error("`$merge` 必须指定 `into` 目标集合");
  const into = body.into;
  if (typeof into === "string") return { db: currentDb, coll: into };
  if (isPlainObject(into)) {
    if ("db" in into && typeof into.db !== "string") {
      throw new Error("`$merge.into.db` 字段必须是字符串");
    }
    const db = typeof into.db === "string" ? into.db : currentDb;
    if (typeof into.coll !== "string") {
      throw new Error("`$merge.into` 对象必须指定字符串字段 `coll`");
    }
    return { db, coll: into.coll };
  }
  throw new Error("`$merge.into` 必须是集合名字符串或 `{ db, coll }` 对象");
}

/** 与 Rust `drivers::mongo::policy::classify_pipeline` 逐字一致的聚合管道分类器。 */
export function classifyMongoPipeline(
  database: string,
  collection: string,
  pipelineJson: string,
): MockPipelineClass {
  try {
    validateReadTarget(database, collection);
  } catch (err) {
    return { kind: "blocked", reason: err instanceof Error ? err.message : String(err) };
  }
  if (byteLength(pipelineJson) > MAX_PIPELINE_JSON_BYTES) {
    return {
      kind: "blocked",
      reason: `聚合管道 JSON 过长（最多 ${Math.floor(MAX_PIPELINE_JSON_BYTES / 1024)} KiB）`,
    };
  }
  const trimmed = pipelineJson.trim();
  if (trimmed.length === 0) {
    return { kind: "blocked", reason: '请输入聚合管道 JSON 数组（例如 [{"$limit": 20}]）' };
  }
  let val: unknown;
  try {
    val = JSON.parse(trimmed);
  } catch (err) {
    return {
      kind: "blocked",
      reason: `聚合管道不是合法 JSON：${err instanceof Error ? err.message : String(err)}`,
    };
  }
  if (!Array.isArray(val)) {
    return { kind: "blocked", reason: '聚合管道必须是 JSON 数组（例如 [{ "$match": {} }]）' };
  }
  if (val.length === 0) return { kind: "readonly", stages: [] };
  try {
    forbidJsOperators(val);
  } catch (err) {
    return { kind: "blocked", reason: err instanceof Error ? err.message : String(err) };
  }

  let counter = 0;
  let writeOutput: { db: string; coll: string; stageName: "$out" | "$merge" } | null = null;

  const validateStage = (stage: unknown, isLast: boolean, inSubpipeline: boolean): void => {
    counter += 1;
    if (counter > MAX_PIPELINE_STAGES) {
      throw new Error(`聚合管道阶段数过多（最多 ${MAX_PIPELINE_STAGES} 个）`);
    }
    if (!isPlainObject(stage)) {
      throw new Error("聚合管道的每个阶段都必须是 JSON 对象");
    }
    const entries = Object.entries(stage);
    if (entries.length !== 1) {
      throw new Error("聚合管道的每个阶段对象只能包含一个以 `$` 开头的阶段操作符");
    }
    const [op, body] = entries[0]!;
    if (!op.startsWith("$")) {
      throw new Error(`聚合阶段名「${op}」必须以 \`$\` 开头`);
    }
    if (BLOCKED_ADMIN_STAGES.has(op)) {
      throw new Error(`\`${op}\` 属于服务端运维或会话诊断阶段，已按安全策略禁止执行`);
    }
    if (op === "$out" || op === "$merge") {
      if (inSubpipeline) throw new Error(`子管道中禁止出现写入阶段 \`${op}\``);
      if (!isLast) throw new Error(`写入阶段 \`${op}\` 只能出现在聚合管道的最后一个阶段`);
      const target = extractWriteStageTarget(database, op, body);
      if (op === "$merge" && isPlainObject(body) && "whenMatched" in body) {
        if (Array.isArray(body.whenMatched)) {
          for (const sub of body.whenMatched) validateStage(sub, false, true);
        } else if (typeof body.whenMatched !== "string") {
          throw new Error("`$merge.whenMatched` 必须是策略字符串或阶段数组");
        }
      }
      writeOutput = { ...target, stageName: op };
      return;
    }
    if (!READONLY_STAGES.has(op)) {
      throw new Error(`聚合阶段 \`${op}\` 不在允许的安全白名单内，已按默认拒绝原则拦截`);
    }
    if (op === "$unionWith") {
      if (typeof body === "string") {
        validateCollectionName(body);
      } else if (isPlainObject(body)) {
        if (typeof body.coll !== "string") {
          throw new Error("`$unionWith` 对象写法必须指定字符串字段 `coll`");
        }
        validateCollectionName(body.coll);
        if ("pipeline" in body) {
          if (!Array.isArray(body.pipeline)) throw new Error("`$unionWith.pipeline` 必须是数组");
          for (const sub of body.pipeline) validateStage(sub, false, true);
        }
      } else {
        throw new Error("`$unionWith` 必须是集合名字符串或 `{ coll, pipeline }` 对象");
      }
    } else if (op === "$lookup") {
      if (!isPlainObject(body)) throw new Error("`$lookup` 的值必须是对象");
      if ("from" in body) {
        if (typeof body.from !== "string") throw new Error("`$lookup.from` 必须是字符串集合名");
        validateCollectionName(body.from);
      }
      if ("pipeline" in body) {
        if (!Array.isArray(body.pipeline)) throw new Error("`$lookup.pipeline` 必须是数组");
        for (const sub of body.pipeline) validateStage(sub, false, true);
      }
    } else if (op === "$graphLookup") {
      if (!isPlainObject(body) || typeof body.from !== "string") {
        throw new Error("`$graphLookup` 必须指定字符串字段 `from`");
      }
      validateCollectionName(body.from);
    } else if (op === "$facet") {
      if (!isPlainObject(body)) throw new Error("`$facet` 的值必须是对象");
      for (const [branch, branchVal] of Object.entries(body)) {
        if (!Array.isArray(branchVal)) throw new Error(`\`$facet.${branch}\` 必须是阶段数组`);
        for (const sub of branchVal) validateStage(sub, false, true);
      }
    }
  };

  try {
    for (let idx = 0; idx < val.length; idx += 1) {
      validateStage(val[idx], idx + 1 === val.length, false);
    }
  } catch (err) {
    return { kind: "blocked", reason: err instanceof Error ? err.message : String(err) };
  }

  const stages = val as Array<Record<string, unknown>>;
  if (writeOutput !== null) {
    const {
      db: outDb,
      coll: outColl,
      stageName,
    } = writeOutput as {
      db: string;
      coll: string;
      stageName: "$out" | "$merge";
    };
    try {
      validateWriteTarget(outDb, outColl);
    } catch (err) {
      return { kind: "blocked", reason: err instanceof Error ? err.message : String(err) };
    }
    const crossDb = outDb !== database;
    const outputTarget = `${outDb}.${outColl}`;
    const preview = compactPreview(trimmed, 280);
    const reasons = [
      `聚合管道末尾包含写入阶段 \`${stageName}\`，会将结果写入集合「${outputTarget}」`,
      stageName === "$out"
        ? "`$out` 会直接替换目标集合的原有全部文档，无法自动撤销"
        : "`$merge` 会向目标集合写入或覆盖匹配文档，无法自动撤销",
    ];
    if (crossDb) {
      reasons.push(`注意：本次输出跨越到另一个数据库「${outDb}」，需输入目标数据库名确认`);
    }
    const tables = [`${database}.${collection}`];
    if (!tables.includes(outputTarget)) tables.push(outputTarget);
    return {
      kind: "write",
      stages,
      outDb,
      outColl,
      stageName,
      spec: {
        level: "l2",
        kind: "update",
        database: outDb,
        collection: outColl,
        target: outputTarget,
        tables,
        explicitPhrase: crossDb ? outDb : null,
        statements: [`db.${collection}.aggregate(${preview})`],
        reasons,
        estimatedRows: 1,
      },
    };
  }

  return { kind: "readonly", stages };
}

interface MockCollection {
  name: string;
  kind: string;
  docs: Array<Record<string, unknown>>;
  indexes: MongoIndexInfo[];
}

interface MockMongoState {
  dbs: Map<string, Map<string, MockCollection>>;
  idSeq: number;
}

function deepClone<T>(value: T): T {
  return JSON.parse(JSON.stringify(value)) as T;
}

function idDisplayOf(idVal: unknown): string {
  if (isPlainObject(idVal) && typeof idVal.$oid === "string") {
    return `ObjectId("${idVal.$oid}")`;
  }
  if (typeof idVal === "string") return idVal;
  return JSON.stringify(idVal);
}

function canonicalIdJsonOf(idVal: unknown): string {
  if (typeof idVal === "number" && Number.isInteger(idVal)) {
    return JSON.stringify({ $numberInt: String(idVal) });
  }
  return JSON.stringify(idVal);
}

function normalizeId(val: unknown): unknown {
  if (isPlainObject(val) && typeof val.$numberInt === "string") {
    return Number.parseInt(val.$numberInt, 10);
  }
  if (isPlainObject(val) && typeof val.$numberLong === "string") {
    return Number.parseInt(val.$numberLong, 10);
  }
  return val;
}

function isMatchAllFilter(filter: Record<string, unknown>, depth = 0): boolean {
  if (depth > MAX_JSON_DEPTH) return false;
  const meaningful = Object.entries(filter).filter(([k]) => k !== "$comment");
  if (meaningful.length === 0) return true;
  return meaningful.every(([k, v]) => {
    if (k === "$and" && Array.isArray(v)) {
      return v.length === 0 || v.every((s) => isPlainObject(s) && isMatchAllFilter(s, depth + 1));
    }
    if (k === "$or" && Array.isArray(v)) {
      return v.some((s) => isPlainObject(s) && isMatchAllFilter(s, depth + 1));
    }
    if (k === "$expr") {
      if (v === true) return true;
      if (typeof v === "number") return v !== 0 && !Number.isNaN(v);
      if (typeof v === "string") return v.length > 0 && !v.startsWith("$");
      return false;
    }
    if (k === "_id" && isPlainObject(v)) {
      const ops = Object.entries(v);
      return (
        ops.length > 0 &&
        ops.every(
          ([op, rhs]) =>
            (op === "$exists" && (rhs === true || rhs === 1)) || (op === "$ne" && rhs === null),
        )
      );
    }
    return false;
  });
}

function sameId(a: unknown, b: unknown): boolean {
  return JSON.stringify(normalizeId(a)) === JSON.stringify(normalizeId(b));
}

function getField(doc: Record<string, unknown>, path: string): unknown {
  const parts = path.split(".");
  let cur: unknown = doc;
  for (const part of parts) {
    if (!isPlainObject(cur)) return undefined;
    cur = cur[part];
  }
  return cur;
}

function matchesCondition(actual: unknown, expected: unknown): boolean {
  if (isPlainObject(expected) && Object.keys(expected).some((k) => k.startsWith("$"))) {
    if ("$oid" in expected || "$numberInt" in expected || "$numberLong" in expected) {
      return sameId(actual, expected);
    }
    for (const [op, rhs] of Object.entries(expected)) {
      if (op === "$eq" && !sameId(actual, rhs)) return false;
      if (op === "$ne" && sameId(actual, rhs)) return false;
      if (op === "$gt" && !(typeof actual === "number" && typeof rhs === "number" && actual > rhs))
        return false;
      if (
        op === "$gte" &&
        !(typeof actual === "number" && typeof rhs === "number" && actual >= rhs)
      )
        return false;
      if (op === "$lt" && !(typeof actual === "number" && typeof rhs === "number" && actual < rhs))
        return false;
      if (
        op === "$lte" &&
        !(typeof actual === "number" && typeof rhs === "number" && actual <= rhs)
      )
        return false;
      if (op === "$in" && (!Array.isArray(rhs) || !rhs.some((item) => sameId(actual, item))))
        return false;
      if (op === "$exists") {
        const exists = actual !== undefined;
        if (Boolean(rhs) !== exists) return false;
      }
      if (op === "$regex") {
        if (typeof actual !== "string") return false;
        const flags = typeof expected.$options === "string" ? expected.$options : "";
        try {
          if (!new RegExp(String(rhs), flags).test(actual)) return false;
        } catch {
          return false;
        }
      }
    }
    return true;
  }
  return sameId(actual, expected);
}

function matchesFilter(doc: Record<string, unknown>, filter: Record<string, unknown>): boolean {
  for (const [key, cond] of Object.entries(filter)) {
    if (key === "$and" && Array.isArray(cond)) {
      if (!cond.every((sub) => isPlainObject(sub) && matchesFilter(doc, sub))) return false;
      continue;
    }
    if (key === "$or" && Array.isArray(cond)) {
      if (!cond.some((sub) => isPlainObject(sub) && matchesFilter(doc, sub))) return false;
      continue;
    }
    const val = getField(doc, key);
    if (!matchesCondition(val, cond)) return false;
  }
  return true;
}

function compareUnknown(a: unknown, b: unknown): number {
  if (a === b) return 0;
  if (a === undefined || a === null) return -1;
  if (b === undefined || b === null) return 1;
  if (typeof a === "number" && typeof b === "number") return a - b;
  return String(a).localeCompare(String(b));
}

function sortDocs(
  docs: Array<Record<string, unknown>>,
  sortObj: Record<string, unknown>,
): Array<Record<string, unknown>> {
  const entries = Object.entries(sortObj);
  if (entries.length === 0) return docs;
  return [...docs].sort((left, right) => {
    for (const [field, dir] of entries) {
      const sign = Number(dir) < 0 ? -1 : 1;
      const cmp = compareUnknown(getField(left, field), getField(right, field));
      if (cmp !== 0) return cmp * sign;
    }
    return 0;
  });
}

function resolveExpr(doc: Record<string, unknown>, expr: unknown): unknown {
  if (typeof expr === "string" && expr.startsWith("$")) {
    return getField(doc, expr.slice(1));
  }
  return expr;
}

function runPipelineInMemory(
  initial: Array<Record<string, unknown>>,
  stages: Array<Record<string, unknown>>,
): Array<Record<string, unknown>> {
  let docs = initial.map((d) => deepClone(d));
  for (const stage of stages) {
    const [op, body] = Object.entries(stage)[0]!;
    if (op === "$match" && isPlainObject(body)) {
      docs = docs.filter((d) => matchesFilter(d, body));
    } else if (op === "$sort" && isPlainObject(body)) {
      docs = sortDocs(docs, body);
    } else if (op === "$skip" && typeof body === "number" && body >= 0) {
      docs = docs.slice(Math.floor(body));
    } else if (op === "$limit" && typeof body === "number" && body >= 0) {
      docs = docs.slice(0, Math.floor(body));
    } else if (op === "$count" && typeof body === "string" && body.length > 0) {
      docs = docs.length === 0 ? [] : [{ [body]: docs.length }];
    } else if (op === "$project" && isPlainObject(body)) {
      const keys = Object.entries(body);
      const inclusion = keys.some(([k, v]) => k !== "_id" && (v === 1 || v === true));
      docs = docs.map((d) => {
        if (!inclusion) {
          const next = deepClone(d);
          for (const [k, v] of keys) {
            if (v === 0 || v === false) delete next[k];
          }
          return next;
        }
        const next: Record<string, unknown> = {};
        if (body._id !== 0 && body._id !== false && "_id" in d) next._id = d._id;
        for (const [k, v] of keys) {
          if (k === "_id") continue;
          if (v === 1 || v === true) {
            const val = getField(d, k);
            if (val !== undefined) next[k] = val;
          } else if (typeof v === "string" && v.startsWith("$")) {
            next[k] = getField(d, v.slice(1));
          }
        }
        return next;
      });
    } else if ((op === "$addFields" || op === "$set") && isPlainObject(body)) {
      docs = docs.map((d) => {
        const next = deepClone(d);
        for (const [k, v] of Object.entries(body)) next[k] = resolveExpr(d, v);
        return next;
      });
    } else if (op === "$unset") {
      const fields = typeof body === "string" ? [body] : Array.isArray(body) ? body : [];
      docs = docs.map((d) => {
        const next = deepClone(d);
        for (const f of fields) if (typeof f === "string") delete next[f];
        return next;
      });
    } else if (op === "$group" && isPlainObject(body)) {
      const groups = new Map<string, { key: unknown; items: Array<Record<string, unknown>> }>();
      for (const d of docs) {
        const key = resolveExpr(d, body._id);
        const bucketKey = JSON.stringify(key ?? null);
        const existing = groups.get(bucketKey);
        if (existing) existing.items.push(d);
        else groups.set(bucketKey, { key: key ?? null, items: [d] });
      }
      const out: Array<Record<string, unknown>> = [];
      for (const { key, items } of groups.values()) {
        const row: Record<string, unknown> = { _id: key };
        for (const [field, acc] of Object.entries(body)) {
          if (field === "_id" || !isPlainObject(acc)) continue;
          const [accOp, expr] = Object.entries(acc)[0] ?? [];
          if (!accOp) continue;
          const values = items.map((item) => resolveExpr(item, expr));
          const nums = values.filter((v): v is number => typeof v === "number");
          if (accOp === "$sum") {
            row[field] = nums.reduce((a, b) => a + b, 0);
          } else if (accOp === "$avg") {
            row[field] = nums.length > 0 ? nums.reduce((a, b) => a + b, 0) / nums.length : null;
          } else if (accOp === "$min") {
            row[field] = nums.length > 0 ? Math.min(...nums) : null;
          } else if (accOp === "$max") {
            row[field] = nums.length > 0 ? Math.max(...nums) : null;
          } else if (accOp === "$first") {
            row[field] = values[0] ?? null;
          } else if (accOp === "$last") {
            row[field] = values[values.length - 1] ?? null;
          }
        }
        out.push(row);
      }
      docs = out;
    } else if (op === "$unwind") {
      const path =
        typeof body === "string"
          ? body.replace(/^\$/, "")
          : isPlainObject(body) && typeof body.path === "string"
            ? body.path.replace(/^\$/, "")
            : null;
      if (path) {
        const unwound: Array<Record<string, unknown>> = [];
        for (const d of docs) {
          const arr = getField(d, path);
          if (Array.isArray(arr)) {
            for (const elem of arr) unwound.push({ ...deepClone(d), [path]: elem });
          }
        }
        docs = unwound;
      }
    }
  }
  return docs;
}

function seedState(): MockMongoState {
  const shop = new Map<string, MockCollection>();
  shop.set("orders", {
    name: "orders",
    kind: "collection",
    docs: [
      {
        _id: { $oid: "660100000000000000000101" },
        orderNo: "ORD-2026-001",
        city: "上海",
        status: "paid",
        amount: 299.5,
        tags: ["vip", "express"],
        customer: { name: "林晓", level: 3 },
      },
      {
        _id: { $oid: "660100000000000000000102" },
        orderNo: "ORD-2026-002",
        city: "北京",
        status: "paid",
        amount: 640,
        tags: ["standard"],
        customer: { name: "周明", level: 2 },
      },
      {
        _id: { $oid: "660100000000000000000103" },
        orderNo: "ORD-2026-003",
        city: "上海",
        status: "pending",
        amount: 128,
        tags: ["promo"],
        customer: { name: "陈琪", level: 1 },
      },
      {
        _id: { $oid: "660100000000000000000104" },
        orderNo: "ORD-2026-004",
        city: "杭州",
        status: "paid",
        amount: 512,
        tags: ["vip"],
        customer: { name: "沈悦", level: 4 },
      },
    ],
    indexes: [
      { name: "_id_", keysJson: '{"_id":1}', unique: false, sparse: false },
      { name: "idx_orderNo_unique", keysJson: '{"orderNo":1}', unique: true, sparse: false },
      { name: "idx_city_status", keysJson: '{"city":1,"status":1}', unique: false, sparse: false },
    ],
  });
  shop.set("customers", {
    name: "customers",
    kind: "collection",
    docs: [
      {
        _id: { $oid: "660200000000000000000201" },
        name: "林晓",
        email: "linxiao@example.com",
        city: "上海",
        active: true,
      },
      {
        _id: { $oid: "660200000000000000000202" },
        name: "周明",
        email: "zhouming@example.com",
        city: "北京",
        active: true,
      },
      {
        _id: { $oid: "660200000000000000000203" },
        name: "陈琪",
        email: "chenqi@example.com",
        city: "上海",
        active: false,
      },
    ],
    indexes: [
      { name: "_id_", keysJson: '{"_id":1}', unique: false, sparse: false },
      { name: "idx_email", keysJson: '{"email":1}', unique: true, sparse: false },
    ],
  });
  shop.set("events", {
    name: "events",
    kind: "collection",
    docs: [
      { _id: 1, type: "checkout", ok: true, latencyMs: 42 },
      { _id: 2, type: "payment", ok: true, latencyMs: 118 },
    ],
    indexes: [{ name: "_id_", keysJson: '{"_id":1}', unique: false, sparse: false }],
  });

  const analytics = new Map<string, MockCollection>();
  analytics.set("daily_stats", {
    name: "daily_stats",
    kind: "collection",
    docs: [
      { _id: "2026-04-01", revenue: 1579.5, orders: 4 },
      { _id: "2026-04-02", revenue: 2180.0, orders: 6 },
    ],
    indexes: [{ name: "_id_", keysJson: '{"_id":1}', unique: false, sparse: false }],
  });

  const dbs = new Map<string, Map<string, MockCollection>>();
  dbs.set("shop", shop);
  dbs.set("analytics", analytics);
  return { dbs, idSeq: 1000 };
}

export interface MongoMockHost {
  assertConnected: (connectionId: string) => { readOnly: boolean; defaultDb: string };
  registerProposal: (params: {
    connectionId: string;
    spec: MockMongoWriteSpec;
    run: () => string;
  }) => Proposal;
}

export function createMongoMock(host: MongoMockHost) {
  const states = new Map<string, MockMongoState>();

  const stateOf = (connectionId: string): MockMongoState => {
    let state = states.get(connectionId);
    if (!state) {
      state = seedState();
      states.set(connectionId, state);
    }
    return state;
  };

  const ensureDb = (state: MockMongoState, dbName: string): Map<string, MockCollection> => {
    let db = state.dbs.get(dbName);
    if (!db) {
      db = new Map();
      state.dbs.set(dbName, db);
    }
    return db;
  };

  const ensureColl = (state: MockMongoState, dbName: string, collName: string): MockCollection => {
    const db = ensureDb(state, dbName);
    let coll = db.get(collName);
    if (!coll) {
      coll = {
        name: collName,
        kind: "collection",
        docs: [],
        indexes: [{ name: "_id_", keysJson: '{"_id":1}', unique: false, sparse: false }],
      };
      db.set(collName, coll);
    }
    return coll;
  };

  const docToItem = (doc: Record<string, unknown>): MongoDocItem => {
    const hasId = "_id" in doc;
    const json = JSON.stringify(doc, null, 2);
    return {
      ...(hasId ? { idJson: canonicalIdJsonOf(doc._id) } : {}),
      idDisplay: hasId ? idDisplayOf(doc._id) : "（无 _id）",
      json,
      editJson: json,
      preview: compactPreview(JSON.stringify(doc), 160),
    };
  };

  return {
    collectionCountOf: (connectionId: string, database?: string): number => {
      const state = stateOf(connectionId);
      const dbName = database?.trim() || "shop";
      return state.dbs.get(dbName)?.size ?? 3;
    },

    mongoOverview: async (connectionId: string): Promise<MongoOverview> => {
      const { defaultDb, readOnly } = host.assertConnected(connectionId);
      const state = stateOf(connectionId);
      const databases = Array.from(state.dbs.entries()).map(([name, colls]) => {
        let totalBytes = 0;
        let empty = true;
        for (const coll of colls.values()) {
          if (coll.docs.length > 0) empty = false;
          totalBytes += byteLength(JSON.stringify(coll.docs));
        }
        return {
          name,
          sizeBytes: totalBytes,
          empty,
          system: isSystemDatabase(name),
        };
      });
      const chosenDefault = defaultDb || "shop";
      if (!databases.some((d) => d.name === chosenDefault)) {
        databases.unshift({
          name: chosenDefault,
          sizeBytes: 0,
          empty: true,
          system: isSystemDatabase(chosenDefault),
        });
      }
      databases.sort((a, b) => Number(a.system) - Number(b.system) || a.name.localeCompare(b.name));
      return {
        engine: "MongoDB 7.0（浏览器预览）",
        version: "7.0.14",
        defaultDatabase: chosenDefault,
        databases,
        readOnly,
      };
    },

    mongoListCollections: async (
      connectionId: string,
      database: string,
    ): Promise<MongoCollectionInfo[]> => {
      host.assertConnected(connectionId);
      checkMongoDbName("数据库名", database);
      const state = stateOf(connectionId);
      const db = state.dbs.get(database);
      if (!db) return [];
      return Array.from(db.values())
        .sort((a, b) => a.name.localeCompare(b.name))
        .map((coll) => ({
          name: coll.name,
          kind: coll.kind,
          estimatedCount: coll.docs.length,
        }));
    },

    mongoFind: async (connectionId: string, request: MongoFindRequest): Promise<MongoFindPage> => {
      const start = performance.now();
      host.assertConnected(connectionId);
      validateReadTarget(request.database, request.collection);
      const filterObj = parseJsonObject(
        request.filterJson ?? "",
        "筛选条件",
        MAX_FILTER_JSON_BYTES,
        true,
      );
      const sortObj = parseJsonObject(
        request.sortJson ?? "",
        "排序规则",
        MAX_FILTER_JSON_BYTES,
        true,
      );
      const pageSize = Math.min(Math.max(request.pageSize ?? 50, 1), MAX_PAGE_SIZE);
      const page = Math.max(request.page ?? 0, 0);
      const skip = page * pageSize;
      const state = stateOf(connectionId);
      const coll = state.dbs.get(request.database)?.get(request.collection);
      const matched = (coll?.docs ?? []).filter((d) => matchesFilter(d, filterObj));
      const sorted = sortDocs(matched, sortObj);
      const slice = sorted.slice(skip, skip + pageSize + 1);
      const hasMore = slice.length > pageSize;
      const documents = (hasMore ? slice.slice(0, pageSize) : slice).map(docToItem);
      return {
        documents,
        total: matched.length,
        page,
        pageSize,
        hasMore,
        elapsedMs: Math.max(1, Math.round(performance.now() - start)),
      };
    },

    mongoCollectionIndexes: async (
      connectionId: string,
      database: string,
      collection: string,
    ): Promise<MongoIndexInfo[]> => {
      host.assertConnected(connectionId);
      validateReadTarget(database, collection);
      const state = stateOf(connectionId);
      return deepClone(state.dbs.get(database)?.get(collection)?.indexes ?? []);
    },

    mongoProposeMutation: async (
      connectionId: string,
      mutation: MongoMutation,
    ): Promise<Proposal> => {
      const { readOnly } = host.assertConnected(connectionId);
      if (readOnly) {
        fail(
          "blocked",
          "这是一个只读连接：任何来源都不能通过它修改数据。要写入请编辑连接，去掉「只读」",
        );
      }
      const state = stateOf(connectionId);
      switch (mutation.op) {
        case "insert_document": {
          validateWriteTarget(mutation.database, mutation.collection);
          const doc = parseNonEmptyObject(mutation.document, "新文档");
          const target = `${mutation.database}.${mutation.collection}`;
          return host.registerProposal({
            connectionId,
            spec: {
              level: "l1",
              kind: "insert",
              database: mutation.database,
              collection: mutation.collection,
              target,
              tables: [target],
              explicitPhrase: null,
              statements: [
                `db.${mutation.collection}.insertOne(${compactPreview(mutation.document, 240)})`,
              ],
              reasons: [`向集合「${target}」插入 1 条新文档`],
              estimatedRows: 1,
            },
            run: () => {
              const coll = ensureColl(state, mutation.database, mutation.collection);
              const nextDoc = deepClone(doc);
              if (!("_id" in nextDoc)) {
                state.idSeq += 1;
                nextDoc._id = { $oid: `660900000000000000${String(state.idSeq).padStart(6, "0")}` };
              } else if (coll.docs.some((d) => sameId(d._id, nextDoc._id))) {
                fail("conflict", "唯一键或 `_id` 冲突：已存在相同 _id 的文档");
              }
              coll.docs.push(nextDoc);
              return `已插入文档，_id = ${idDisplayOf(nextDoc._id)}`;
            },
          });
        }
        case "replace_document": {
          validateWriteTarget(mutation.database, mutation.collection);
          let idVal: unknown;
          try {
            idVal = JSON.parse(mutation.idJson.trim());
          } catch (err) {
            fail(
              "validation",
              `文档 _id 不是合法 Extended JSON：${err instanceof Error ? err.message : String(err)}`,
            );
          }
          const doc = parseNonEmptyObject(mutation.document, "修改后的文档");
          if ("_id" in doc && !sameId(doc._id, idVal)) {
            fail("validation", "MongoDB 文档的 `_id` 是不可变主键，不能在编辑文档时修改 `_id`");
          }
          const target = `${mutation.database}.${mutation.collection}`;
          return host.registerProposal({
            connectionId,
            spec: {
              level: "l1",
              kind: "update",
              database: mutation.database,
              collection: mutation.collection,
              target,
              tables: [target],
              explicitPhrase: null,
              statements: [
                `db.${mutation.collection}.replaceOne({ _id: ${compactPreview(mutation.idJson, 120)} }, ${compactPreview(mutation.document, 200)})`,
              ],
              reasons: [`按主键 _id 替换集合「${target}」中的 1 条文档`],
              estimatedRows: 1,
            },
            run: () => {
              const coll = state.dbs.get(mutation.database)?.get(mutation.collection);
              const idx = coll ? coll.docs.findIndex((d) => sameId(d._id, idVal)) : -1;
              if (!coll || idx < 0) {
                fail("not_found", "未找到指定 _id 的文档（可能已被他人修改或删除）");
              }
              const replacement = { _id: coll.docs[idx]!._id, ...deepClone(doc) };
              replacement._id = coll.docs[idx]!._id;
              coll.docs[idx] = replacement;
              return "已替换 1 条文档";
            },
          });
        }
        case "delete_document": {
          validateWriteTarget(mutation.database, mutation.collection);
          let idVal: unknown;
          try {
            idVal = JSON.parse(mutation.idJson.trim());
          } catch (err) {
            fail(
              "validation",
              `文档 _id 不是合法 Extended JSON：${err instanceof Error ? err.message : String(err)}`,
            );
          }
          const target = `${mutation.database}.${mutation.collection}`;
          const idPreview = compactPreview(mutation.idJson, 120);
          return host.registerProposal({
            connectionId,
            spec: {
              level: "l2",
              kind: "delete",
              database: mutation.database,
              collection: mutation.collection,
              target,
              tables: [target],
              explicitPhrase: null,
              statements: [`db.${mutation.collection}.deleteOne({ _id: ${idPreview} })`],
              reasons: [
                `永久删除集合「${target}」中 _id = ${idPreview} 的文档`,
                "MongoDB 删除操作无法自动撤销，请核对集合名后确认",
              ],
              estimatedRows: 1,
            },
            run: () => {
              const coll = state.dbs.get(mutation.database)?.get(mutation.collection);
              const idx = coll ? coll.docs.findIndex((d) => sameId(d._id, idVal)) : -1;
              if (!coll || idx < 0) fail("not_found", "未找到指定 _id 的文档（可能已被删除）");
              coll.docs.splice(idx, 1);
              return "已删除 1 条文档";
            },
          });
        }
        case "delete_many": {
          validateWriteTarget(mutation.database, mutation.collection);
          const filter = parseJsonObject(
            mutation.filterJson,
            "删除筛选条件",
            MAX_FILTER_JSON_BYTES,
            true,
          );
          const isMatchAll = isMatchAllFilter(filter);
          const target = `${mutation.database}.${mutation.collection}`;
          const coll = state.dbs.get(mutation.database)?.get(mutation.collection);
          const matchedCount = (coll?.docs ?? []).filter((d) => matchesFilter(d, filter)).length;
          const preview =
            Object.keys(filter).length === 0 ? "{}" : compactPreview(mutation.filterJson, 200);
          return host.registerProposal({
            connectionId,
            spec: {
              level: isMatchAll ? "l3" : "l2",
              kind: "delete",
              database: mutation.database,
              collection: mutation.collection,
              target,
              tables: [target],
              explicitPhrase: isMatchAll ? mutation.database : null,
              statements: [`db.${mutation.collection}.deleteMany(${preview})`],
              reasons: isMatchAll
                ? [
                    `筛选条件会匹配全集合（${preview}），将清空集合「${target}」中的全部文档`,
                    "此操作为灾难级清空且无法自动撤销，请输入数据库名确认",
                  ]
                : [
                    `按筛选条件批量删除集合「${target}」中匹配的文档`,
                    "MongoDB 批量删除无法自动撤销，请核对预计命中文档数与集合名",
                  ],
              estimatedRows: matchedCount,
            },
            run: () => {
              const targetColl = state.dbs.get(mutation.database)?.get(mutation.collection);
              if (!targetColl) return "已删除 0 条文档";
              const before = targetColl.docs.length;
              targetColl.docs = targetColl.docs.filter((d) => !matchesFilter(d, filter));
              return `已删除 ${before - targetColl.docs.length} 条文档`;
            },
          });
        }
        case "create_collection": {
          validateWriteTarget(mutation.database, mutation.collection);
          const target = `${mutation.database}.${mutation.collection}`;
          return host.registerProposal({
            connectionId,
            spec: {
              level: "l1",
              kind: "ddl",
              database: mutation.database,
              collection: mutation.collection,
              target,
              tables: [target],
              explicitPhrase: null,
              statements: [`db.createCollection("${mutation.collection}")`],
              reasons: [`在数据库「${mutation.database}」下新建集合「${mutation.collection}」`],
              estimatedRows: 1,
            },
            run: () => {
              const db = ensureDb(state, mutation.database);
              if (db.has(mutation.collection)) {
                fail("conflict", `集合「${target}」已存在`);
              }
              ensureColl(state, mutation.database, mutation.collection);
              return `已创建集合 ${target}`;
            },
          });
        }
        case "drop_collection": {
          validateWriteTarget(mutation.database, mutation.collection);
          const target = `${mutation.database}.${mutation.collection}`;
          const existingCount =
            state.dbs.get(mutation.database)?.get(mutation.collection)?.docs.length ?? 0;
          return host.registerProposal({
            connectionId,
            spec: {
              level: "l2",
              kind: "ddl",
              database: mutation.database,
              collection: mutation.collection,
              target,
              tables: [target],
              explicitPhrase: null,
              statements: [`db.${mutation.collection}.drop()`],
              reasons: [
                `永久删除整个集合「${target}」及其全部文档和索引`,
                "此操作无法自动撤销，请输入集合名确认",
              ],
              estimatedRows: existingCount,
            },
            run: () => {
              state.dbs.get(mutation.database)?.delete(mutation.collection);
              return `已删除集合 ${target}`;
            },
          });
        }
      }
    },

    mongoRunAggregate: async (
      connectionId: string,
      request: MongoAggregateRequest,
    ): Promise<MongoAggregateOutcome> => {
      const { readOnly } = host.assertConnected(connectionId);
      const cls = classifyMongoPipeline(request.database, request.collection, request.pipelineJson);
      if (cls.kind === "blocked") {
        fail("blocked", cls.reason);
      }
      const state = stateOf(connectionId);
      if (cls.kind === "readonly") {
        const start = performance.now();
        const limit = Math.min(Math.max(request.limit ?? 200, 1), MAX_AGG_LIMIT);
        const srcDocs = state.dbs.get(request.database)?.get(request.collection)?.docs ?? [];
        const all = runPipelineInMemory(srcDocs, cls.stages);
        const truncated = all.length > limit;
        const documents = (truncated ? all.slice(0, limit) : all).map(docToItem);
        return {
          kind: "read",
          result: {
            documents,
            truncated,
            elapsedMs: Math.max(1, Math.round(performance.now() - start)),
          },
        };
      }
      if (readOnly) {
        fail(
          "blocked",
          "这是一个只读连接：任何来源都不能通过它修改数据。要写入请编辑连接，去掉「只读」",
        );
      }
      const srcCount = state.dbs.get(request.database)?.get(request.collection)?.docs.length ?? 0;
      const proposal = host.registerProposal({
        connectionId,
        spec: { ...cls.spec, estimatedRows: srcCount },
        run: () => {
          const srcDocs = state.dbs.get(request.database)?.get(request.collection)?.docs ?? [];
          const computed = runPipelineInMemory(srcDocs, cls.stages.slice(0, -1));
          const targetColl = ensureColl(state, cls.outDb, cls.outColl);
          if (cls.stageName === "$out") {
            targetColl.docs = computed.map((d, idx) =>
              "_id" in d ? deepClone(d) : { _id: idx + 1, ...deepClone(d) },
            );
          } else {
            for (const doc of computed) {
              const idx =
                "_id" in doc ? targetColl.docs.findIndex((e) => sameId(e._id, doc._id)) : -1;
              if (idx >= 0) targetColl.docs[idx] = { ...targetColl.docs[idx], ...deepClone(doc) };
              else targetColl.docs.push(deepClone(doc));
            }
          }
          return `聚合写入已完成，输出目标：${cls.outDb}.${cls.outColl}`;
        },
      });
      return { kind: "proposed", proposal };
    },
  };
}
