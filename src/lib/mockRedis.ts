/**
 * 浏览器预览模式下的 Redis 内存替身，与后端 `drivers::redis::{resp, policy}` 保持同口径：
 * - 同款命令行词法分词器与 fail-closed 命令分级（由 `scripts/check-mock-parity.mjs` 逐字对账）
 * - 内置 String / Hash / List / Set / ZSet / Stream 示例数据与多逻辑库（db0..db15）
 * - 全部写操作仅产出 Proposal，经统一 `safetyConfirm` 执行并记入变更历史
 */

import { AppError } from "./error";
import type {
  Proposal,
  RedisConsoleOutcome,
  RedisKeyDetail,
  RedisMutation,
  RedisOverview,
  RedisScanPage,
  SafetyLevel,
} from "./types";

const MAX_TTL_SECS = 315_360_000;

type MockRedisEntry =
  | { type: "string"; value: string; ttlSecs: number }
  | { type: "hash"; value: Map<string, string>; ttlSecs: number }
  | { type: "list"; value: string[]; ttlSecs: number }
  | { type: "set"; value: Set<string>; ttlSecs: number }
  | { type: "zset"; value: Map<string, number>; ttlSecs: number }
  | {
      type: "stream";
      value: Array<{ id: string; fields: Array<[string, string]> }>;
      ttlSecs: number;
    };

export interface MockRedisWriteSpec {
  level: SafetyLevel;
  kind: string;
  targetKey: string | null;
  affectedKeys: string[];
  explicitPhrase: string | null;
  reasons: string[];
}

export type MockRedisCommandClass =
  | { kind: "readonly" }
  | { kind: "write"; spec: MockRedisWriteSpec }
  | { kind: "blocked"; reason: string };

function fail(code: AppError["code"], message: string): never {
  throw new AppError(code, message);
}

/** 与 Rust `drivers::redis::resp::parse_command_line` 同口径的分词器。 */
export function parseRedisCommandLine(input: string): string[] {
  if (input.length > 65_536) fail("validation", "Redis 命令过长（最多 65536 个字符）");
  if (input.includes("\0")) fail("validation", "Redis 命令不能包含空字符");
  if (input.includes("\n") || input.includes("\r")) {
    fail("validation", "控制台一次只能执行一条命令，请不要包含换行符");
  }
  const args: string[] = [];
  let i = 0;
  while (i < input.length) {
    while (i < input.length && (input[i] === " " || input[i] === "\t")) i++;
    if (i >= input.length) break;
    if (args.length >= 1024) fail("validation", "Redis 命令参数过多（最多 1024 个）");
    let token = "";
    const ch = input[i];
    if (ch === '"') {
      i++;
      let closed = false;
      while (i < input.length) {
        if (input[i] === '"') {
          i++;
          closed = true;
          break;
        }
        if (input[i] === "\\") {
          i++;
          if (i >= input.length) fail("validation", "双引号内存在未完成的转义符");
          const esc = input[i]!;
          if (esc === "n") {
            token += "\n";
            i++;
          } else if (esc === "r") {
            token += "\r";
            i++;
          } else if (esc === "t") {
            token += "\t";
            i++;
          } else if (esc === "b") {
            token += "\b";
            i++;
          } else if (esc === "a") {
            token += "\x07";
            i++;
          } else if (esc === '"') {
            token += '"';
            i++;
          } else if (esc === "\\") {
            token += "\\";
            i++;
          } else if (esc === "x") {
            const hex = input.slice(i + 1, i + 3);
            if (hex.length < 2) fail("validation", "双引号内的 \\x 十六进制转义不完整");
            if (!/^[0-9a-fA-F]{2}$/.test(hex)) {
              fail("validation", "双引号内的 \\x 后面必须是两位十六进制字符");
            }
            const code = parseInt(hex, 16);
            if (code === 0) fail("validation", "Redis 命令不能通过 \\x00 写入空字符");
            token += String.fromCharCode(code);
            i += 3;
          } else {
            token += esc;
            i++;
          }
        } else {
          token += input[i];
          i++;
        }
      }
      if (!closed) fail("validation", "命令里的双引号没有闭合");
      if (i < input.length && input[i] !== " " && input[i] !== "\t") {
        fail("validation", "闭合引号后面必须留空格");
      }
    } else if (ch === "'") {
      i++;
      let closed = false;
      while (i < input.length) {
        if (input[i] === "'") {
          i++;
          closed = true;
          break;
        }
        if (
          input[i] === "\\" &&
          i + 1 < input.length &&
          (input[i + 1] === "'" || input[i + 1] === "\\")
        ) {
          token += input[i + 1];
          i += 2;
        } else {
          token += input[i];
          i++;
        }
      }
      if (!closed) fail("validation", "命令里的单引号没有闭合");
      if (i < input.length && input[i] !== " " && input[i] !== "\t") {
        fail("validation", "闭合引号后面必须留空格");
      }
    } else {
      while (i < input.length && input[i] !== " " && input[i] !== "\t") {
        if (input[i] === '"' || input[i] === "'") {
          fail("validation", "参数中间不能直接夹杂引号，请用引号包裹整个参数");
        }
        token += input[i];
        i++;
      }
    }
    args.push(token);
  }
  if (args.length === 0) fail("validation", "请输入要执行的 Redis 命令");
  return args;
}

const READONLY_COMMANDS = new Set([
  "PING",
  "ECHO",
  "DBSIZE",
  "TIME",
  "LASTSAVE",
  "ROLE",
  "RANDOMKEY",
  "EXISTS",
  "TYPE",
  "TTL",
  "PTTL",
  "EXPIRETIME",
  "PEXPIRETIME",
  "SCAN",
  "HSCAN",
  "SSCAN",
  "ZSCAN",
  "GET",
  "MGET",
  "STRLEN",
  "GETRANGE",
  "SUBSTR",
  "GETBIT",
  "BITCOUNT",
  "BITPOS",
  "LCS",
  "BITFIELD_RO",
  "SORT_RO",
  "HGET",
  "HMGET",
  "HGETALL",
  "HKEYS",
  "HVALS",
  "HLEN",
  "HEXISTS",
  "HSTRLEN",
  "HRANDFIELD",
  "LRANGE",
  "LLEN",
  "LINDEX",
  "LPOS",
  "SMEMBERS",
  "SCARD",
  "SISMEMBER",
  "SMISMEMBER",
  "SRANDMEMBER",
  "SINTER",
  "SINTERCARD",
  "SUNION",
  "SDIFF",
  "ZRANGE",
  "ZREVRANGE",
  "ZRANGEBYSCORE",
  "ZREVRANGEBYSCORE",
  "ZRANGEBYLEX",
  "ZREVRANGEBYLEX",
  "ZCARD",
  "ZCOUNT",
  "ZLEXCOUNT",
  "ZSCORE",
  "ZMSCORE",
  "ZRANK",
  "ZREVRANK",
  "ZRANDMEMBER",
  "XLEN",
  "XRANGE",
  "XREVRANGE",
  "XPENDING",
  "GEOHASH",
  "GEOPOS",
  "GEODIST",
  "GEOSEARCH",
]);

const L1_WRITE_COMMANDS = new Set([
  "SET",
  "SETNX",
  "SETEX",
  "PSETEX",
  "GETSET",
  "GETEX",
  "APPEND",
  "INCR",
  "DECR",
  "INCRBY",
  "DECRBY",
  "INCRBYFLOAT",
  "SETRANGE",
  "SETBIT",
  "HSET",
  "HSETNX",
  "HMSET",
  "HDEL",
  "HINCRBY",
  "HINCRBYFLOAT",
  "LPUSH",
  "LPUSHX",
  "RPUSH",
  "RPUSHX",
  "LPOP",
  "RPOP",
  "LSET",
  "LREM",
  "LINSERT",
  "LMOVE",
  "RPOPLPUSH",
  "SADD",
  "SREM",
  "SPOP",
  "SMOVE",
  "ZADD",
  "ZREM",
  "ZINCRBY",
  "ZPOPMIN",
  "ZPOPMAX",
  "XADD",
  "XDEL",
  "XTRIM",
  "PERSIST",
  "RENAMENX",
  "PFADD",
  "PFCOUNT",
  "GEOADD",
]);

/** 与 Rust `drivers::redis::policy::classify_command` 逐字一致的分类器。 */
export function classifyRedisCommand(args: string[]): MockRedisCommandClass {
  const first = args[0];
  if (!first) return { kind: "blocked", reason: "命令不能为空" };
  if (!/^[A-Za-z0-9_-]+$/.test(first)) {
    return { kind: "blocked", reason: `无法识别的命令名「${first}」，已拒绝执行` };
  }
  const cmd = first.toUpperCase();
  const sub = args[1]?.toUpperCase();

  if (cmd === "KEYS") {
    return {
      kind: "blocked",
      reason:
        "`KEYS` 会全量扫描并阻塞 Redis 服务，已禁止在控制台直接执行；请使用左侧键浏览器（基于 `SCAN`）或执行 `SCAN 0 MATCH 模式 COUNT 100`",
    };
  }
  if (cmd === "SELECT") {
    return {
      kind: "blocked",
      reason: "请使用左侧顶部的逻辑库下拉框切换数据库，避免控制台与界面显示的当前库不一致",
    };
  }
  if (["AUTH", "HELLO", "QUIT", "RESET", "CLIENT"].includes(cmd)) {
    return { kind: "blocked", reason: `\`${cmd}\` 会改动连接认证或会话状态，已禁止在控制台执行` };
  }
  if (["MULTI", "EXEC", "DISCARD", "WATCH", "UNWATCH"].includes(cmd)) {
    return {
      kind: "blocked",
      reason: `\`${cmd}\` 会使单条连接进入事务挂起状态，控制台暂不支持交互式事务命令`,
    };
  }
  if (
    [
      "SUBSCRIBE",
      "PSUBSCRIBE",
      "SSUBSCRIBE",
      "UNSUBSCRIBE",
      "PUNSUBSCRIBE",
      "SUNSUBSCRIBE",
      "MONITOR",
      "SYNC",
      "PSYNC",
      "REPLCONF",
    ].includes(cmd)
  ) {
    return {
      kind: "blocked",
      reason: `\`${cmd}\` 会将连接切为持久阻塞/推送流，已禁止在控制台执行`,
    };
  }
  if (["EVAL", "EVALSHA", "EVAL_RO", "EVALSHA_RO", "FCALL", "FCALL_RO"].includes(cmd)) {
    return {
      kind: "blocked",
      reason: `\`${cmd}\` 执行服务器端脚本，可能绕过命令分级调用 FLUSHALL / KEYS / SELECT，已禁止通过控制台执行`,
    };
  }
  if (
    [
      "CONFIG",
      "ACL",
      "MODULE",
      "DEBUG",
      "SHUTDOWN",
      "SLAVEOF",
      "REPLICAOF",
      "MIGRATE",
      "FAILOVER",
      "CLUSTER",
      "SWAPDB",
      "SAVE",
      "BGSAVE",
      "BGREWRITEAOF",
      "LATENCY",
      "SLOWLOG",
      "RESTORE",
      "RESTORE-ASKING",
      "SCRIPT",
      "FUNCTION",
    ].includes(cmd)
  ) {
    return {
      kind: "blocked",
      reason: `\`${cmd}\` 属于服务端运维、凭据或高危管理命令，已禁止通过控制台执行`,
    };
  }

  if (cmd === "OBJECT") {
    return sub && ["ENCODING", "FREQ", "IDLETIME", "REFCOUNT"].includes(sub)
      ? { kind: "readonly" }
      : {
          kind: "blocked",
          reason: "`OBJECT` 仅允许只读子命令 `ENCODING` / `FREQ` / `IDLETIME` / `REFCOUNT`",
        };
  }
  if (cmd === "MEMORY") {
    return sub && ["USAGE", "STATS", "DOCTOR"].includes(sub)
      ? { kind: "readonly" }
      : { kind: "blocked", reason: "`MEMORY` 仅允许只读子命令 `USAGE` / `STATS` / `DOCTOR`" };
  }
  if (cmd === "XINFO") {
    return sub && ["STREAM", "GROUPS", "CONSUMERS"].includes(sub)
      ? { kind: "readonly" }
      : { kind: "blocked", reason: "`XINFO` 仅允许只读子命令 `STREAM` / `GROUPS` / `CONSUMERS`" };
  }
  if (cmd === "INFO") {
    if (args.length > 2) return { kind: "blocked", reason: "`INFO` 最多接受一个分段名参数" };
    if (sub && !/^[A-Za-z0-9_-]+$/.test(sub)) {
      return { kind: "blocked", reason: "`INFO` 分段名只能包含字母、数字和连字符" };
    }
    return { kind: "readonly" };
  }

  if (READONLY_COMMANDS.has(cmd)) return { kind: "readonly" };

  if (cmd === "FLUSHDB" || cmd === "FLUSHALL") {
    return {
      kind: "write",
      spec: {
        level: "l3",
        kind: "admin",
        targetKey: null,
        affectedKeys: [],
        explicitPhrase: cmd === "FLUSHALL" ? "FLUSHALL" : null,
        reasons: [
          cmd === "FLUSHALL"
            ? "FLUSHALL 会清空当前 Redis 实例里的全部逻辑库，且无法撤销"
            : "FLUSHDB 会清空当前逻辑库里的全部键，且无法撤销",
        ],
      },
    };
  }

  if (cmd === "COPY") {
    if (args.length < 3) return { kind: "blocked", reason: "`COPY` 至少需要源键名和目标键名" };
    const opts = args.slice(3).map((x) => x.toUpperCase());
    if (opts.includes("DB")) {
      return {
        kind: "blocked",
        reason: "`COPY ... DB` 会跨逻辑库写入，绕过当前库保护，已禁止通过控制台执行",
      };
    }
    const src = args[1] ?? null;
    const dst = args[2] ?? null;
    const affectedKeys = [src, dst].filter((x): x is string => x !== null);
    if (opts.includes("REPLACE")) {
      return {
        kind: "write",
        spec: {
          level: "l2",
          kind: "update",
          targetKey: dst,
          affectedKeys,
          explicitPhrase: null,
          reasons: ["COPY ... REPLACE 会在目标键已存在时直接覆盖原有数据，且无法撤销"],
        },
      };
    }
    return {
      kind: "write",
      spec: {
        level: "l1",
        kind: "insert",
        targetKey: dst,
        affectedKeys,
        explicitPhrase: null,
        reasons: ["执行 Redis 写入命令 `COPY`（目标键已存在时不会覆盖）"],
      },
    };
  }

  if (cmd === "DEL" || cmd === "UNLINK") {
    if (args.length < 2) return { kind: "blocked", reason: `\`${cmd}\` 至少需要指定一个键名` };
    const keys = args.slice(1);
    return {
      kind: "write",
      spec: {
        level: "l2",
        kind: "delete",
        targetKey: args.length === 2 ? (args[1] ?? null) : null,
        affectedKeys: keys,
        explicitPhrase: null,
        reasons: [
          `${cmd} 将永久删除 ${args.length - 1} 个键，且无法自动撤销`,
          "请核对命令和当前逻辑库后输入确认短语",
        ],
      },
    };
  }
  if (cmd === "GETDEL") {
    if (args.length !== 2) return { kind: "blocked", reason: "`GETDEL` 需要指定一个键名" };
    const key = args[1] ?? null;
    return {
      kind: "write",
      spec: {
        level: "l2",
        kind: "delete",
        targetKey: key,
        affectedKeys: key ? [key] : [],
        explicitPhrase: null,
        reasons: ["GETDEL 会在读取后永久删除该键，且无法自动撤销"],
      },
    };
  }
  if (cmd === "RENAME") {
    if (args.length !== 3) {
      return { kind: "blocked", reason: "`RENAME` 需要两个参数：原键名和新键名" };
    }
    const src = args[1] ?? null;
    const dst = args[2] ?? null;
    return {
      kind: "write",
      spec: {
        level: "l2",
        kind: "update",
        targetKey: src,
        affectedKeys: [src, dst].filter((x): x is string => x !== null),
        explicitPhrase: null,
        reasons: ["RENAME 会在目标键已存在时直接覆盖原有数据，且无法撤销"],
      },
    };
  }
  if (cmd === "EXPIRE" || cmd === "PEXPIRE") {
    const key = args[1] ?? null;
    const rawTtl = args[2] ?? "";
    const ttlOk = /^-?\d+$/.test(rawTtl) && Number(rawTtl) > 0;
    if (!ttlOk) {
      return {
        kind: "write",
        spec: {
          level: "l2",
          kind: "delete",
          targetKey: key,
          affectedKeys: key ? [key] : [],
          explicitPhrase: null,
          reasons: [`\`${cmd}\` 设置非正过期时间会立即删除该键，按高风险删除确认`],
        },
      };
    }
    return {
      kind: "write",
      spec: {
        level: "l1",
        kind: "update",
        targetKey: key,
        affectedKeys: key ? [key] : [],
        explicitPhrase: null,
        reasons: [`执行 Redis 写入命令 \`${cmd}\`（执行后将记录到变更历史）`],
      },
    };
  }
  if (cmd === "EXPIREAT" || cmd === "PEXPIREAT") {
    const key = args[1] ?? null;
    return {
      kind: "write",
      spec: {
        level: "l2",
        kind: "update",
        targetKey: key,
        affectedKeys: key ? [key] : [],
        explicitPhrase: null,
        reasons: [`\`${cmd}\` 使用绝对时间戳，若填成过去时间会立即删除该键，需按高风险确认`],
      },
    };
  }
  if (cmd === "MSET" || cmd === "MSETNX") {
    const keys = args.slice(1).filter((_, idx) => idx % 2 === 0);
    const multiOverwrite = cmd === "MSET" && keys.length > 1;
    return {
      kind: "write",
      spec: {
        level: multiOverwrite ? "l2" : "l1",
        kind: "update",
        targetKey: keys.length === 1 ? (keys[0] ?? null) : null,
        affectedKeys: keys,
        explicitPhrase: null,
        reasons: multiOverwrite
          ? [`MSET 将无条件覆盖 ${keys.length} 个键，无法自动撤销，需按高风险确认`]
          : [`执行 Redis 写入命令 \`${cmd}\`（执行后将记录到变更历史）`],
      },
    };
  }
  if (
    [
      "LTRIM",
      "ZREMRANGEBYRANK",
      "ZREMRANGEBYSCORE",
      "ZREMRANGEBYLEX",
      "SINTERSTORE",
      "SUNIONSTORE",
      "SDIFFSTORE",
      "ZUNIONSTORE",
      "ZINTERSTORE",
      "ZDIFFSTORE",
      "ZRANGESTORE",
      "GEOSEARCHSTORE",
      "PFMERGE",
    ].includes(cmd)
  ) {
    const key = args[1] ?? null;
    const isTrim = ["LTRIM", "ZREMRANGEBYRANK", "ZREMRANGEBYSCORE", "ZREMRANGEBYLEX"].includes(cmd);
    return {
      kind: "write",
      spec: {
        level: "l2",
        kind: isTrim ? "delete" : "update",
        targetKey: key,
        affectedKeys: key ? [key] : [],
        explicitPhrase: null,
        reasons: [
          isTrim
            ? `\`${cmd}\` 会批量删除范围内的元素（可能清空整键），需按高风险确认`
            : `\`${cmd}\` 会直接覆写目标键原有内容，无法自动撤销，需按高风险确认`,
        ],
      },
    };
  }

  if (L1_WRITE_COMMANDS.has(cmd)) {
    const targetKey = args[1] ?? null;
    return {
      kind: "write",
      spec: {
        level: "l1",
        kind: [
          "HDEL",
          "LPOP",
          "RPOP",
          "LREM",
          "SREM",
          "SPOP",
          "ZREM",
          "ZPOPMIN",
          "ZPOPMAX",
          "XDEL",
          "XTRIM",
        ].includes(cmd)
          ? "delete"
          : "update",
        targetKey,
        affectedKeys: targetKey ? [targetKey] : [],
        explicitPhrase: null,
        reasons: [
          cmd === "PFCOUNT"
            ? "Redis 内部将 `PFCOUNT` 标记为写命令（可能更新 HLL 内部缓存），不归入只读白名单"
            : `执行 Redis 写入命令 \`${cmd}\`（执行后将记录到变更历史）`,
        ],
      },
    };
  }

  return {
    kind: "blocked",
    reason: `命令 \`${cmd}\` 不在允许的安全清单里，已按默认拒绝原则拦截`,
  };
}

function globToRegex(pattern: string): RegExp {
  const escaped = pattern
    .replace(/[.+^${}()|[\]\\]/g, "\\$&")
    .replace(/\*/g, ".*")
    .replace(/\?/g, ".");
  return new RegExp(`^${escaped}$`);
}

function seedRedisDbs(): Map<number, Map<string, MockRedisEntry>> {
  const db0 = new Map<string, MockRedisEntry>([
    [
      "app:config",
      {
        type: "string",
        value: JSON.stringify({ env: "preview", rateLimit: 1200, featureFlags: ["redis-ui"] }),
        ttlSecs: -1,
      },
    ],
    [
      "session:u1001",
      {
        type: "hash",
        value: new Map([
          ["userId", "1001"],
          ["name", "林知远"],
          ["role", "admin"],
        ]),
        ttlSecs: 3580,
      },
    ],
    [
      "queue:emails",
      {
        type: "list",
        value: ["welcome:1001", "invoice:2048", "digest:daily"],
        ttlSecs: -1,
      },
    ],
    [
      "tags:featured",
      {
        type: "set",
        value: new Set(["sqlite", "postgres", "mysql", "redis"]),
        ttlSecs: -1,
      },
    ],
    [
      "rank:weekly",
      {
        type: "zset",
        value: new Map([
          ["alice", 98.5],
          ["bob", 84],
          ["carol", 120],
        ]),
        ttlSecs: 86400,
      },
    ],
    [
      "events:audit",
      {
        type: "stream",
        value: [
          {
            id: "1734567890000-0",
            fields: [
              ["action", "login"],
              ["user", "alice"],
            ],
          },
          {
            id: "1734567905000-0",
            fields: [
              ["action", "export"],
              ["format", "xlsx"],
            ],
          },
        ],
        ttlSecs: -1,
      },
    ],
  ]);
  const db1 = new Map<string, MockRedisEntry>([
    ["cache:homepage", { type: "string", value: "rendered-v2", ttlSecs: 600 }],
  ]);
  return new Map([
    [0, db0],
    [1, db1],
  ]);
}

export interface RedisMockHost {
  assertConnected: (connectionId: string) => { readOnly: boolean; initialDb: number };
  registerProposal: (opts: {
    connectionId: string;
    dbIndex: number;
    spec: MockRedisWriteSpec;
    statements: string[];
    run: () => string;
  }) => Proposal;
}

export function createRedisMock(host: RedisMockHost) {
  const stores = new Map<
    string,
    { dbIndex: number; dbs: Map<number, Map<string, MockRedisEntry>> }
  >();

  const stateOf = (connectionId: string) => {
    const { readOnly, initialDb } = host.assertConnected(connectionId);
    let state = stores.get(connectionId);
    if (!state) {
      state = { dbIndex: initialDb, dbs: seedRedisDbs() };
      stores.set(connectionId, state);
    }
    const ensureDb = (idx: number) => {
      let map = state.dbs.get(idx);
      if (!map) {
        map = new Map();
        state.dbs.set(idx, map);
      }
      return map;
    };
    return { state, readOnly, currentMap: () => ensureDb(state.dbIndex), ensureDb };
  };

  const buildOverview = (connectionId: string): RedisOverview => {
    const { state, readOnly, currentMap } = stateOf(connectionId);
    const databases = [];
    for (let i = 0; i < 16; i++) {
      databases.push({ index: i, keys: state.dbs.get(i)?.size ?? 0 });
    }
    if (state.dbIndex >= 16) {
      databases.push({ index: state.dbIndex, keys: currentMap().size });
    }
    return {
      engine: "Redis 7.2（浏览器预览）",
      version: "7.2.5",
      dbIndex: state.dbIndex,
      dbSize: currentMap().size,
      databases,
      usedMemory: "2.41M",
      readOnly,
    };
  };

  const formatDisplay = (args: string[]): string =>
    args
      .map((a, idx) =>
        idx === 0 ? a.toUpperCase() : a === "" || /[\s"'\\]/.test(a) ? JSON.stringify(a) : a,
      )
      .join(" ");

  const execCommandInMemory = (
    state: { dbIndex: number; dbs: Map<number, Map<string, MockRedisEntry>> },
    args: string[],
  ): string => {
    const cmd = args[0]!.toUpperCase();
    const map = state.dbs.get(state.dbIndex) ?? new Map<string, MockRedisEntry>();
    state.dbs.set(state.dbIndex, map);

    switch (cmd) {
      case "PING":
        return args[1] ?? "PONG";
      case "ECHO":
        return args[1] ?? "";
      case "DBSIZE":
        return `(integer) ${map.size}`;
      case "INFO":
        return `# Server\nredis_version:7.2.5\n# Keyspace\ndb${state.dbIndex}:keys=${map.size},expires=0,avg_ttl=0`;
      case "TYPE": {
        const e = map.get(args[1] ?? "");
        return e ? e.type : "none";
      }
      case "TTL":
      case "PTTL": {
        const e = map.get(args[1] ?? "");
        if (!e) return "(integer) -2";
        return `(integer) ${cmd === "PTTL" && e.ttlSecs >= 0 ? e.ttlSecs * 1000 : e.ttlSecs}`;
      }
      case "EXISTS":
        return `(integer) ${args.slice(1).filter((k) => map.has(k)).length}`;
      case "GET": {
        const e = map.get(args[1] ?? "");
        if (!e) return "(nil)";
        if (e.type !== "string")
          fail("database", "WRONGTYPE Operation against a key holding the wrong kind of value");
        return e.value;
      }
      case "HGETALL": {
        const e = map.get(args[1] ?? "");
        if (!e) return "(empty array)";
        if (e.type !== "hash") fail("database", "WRONGTYPE");
        const lines: string[] = [];
        let i = 1;
        for (const [f, v] of e.value.entries()) {
          lines.push(`${i++}) ${f}`);
          lines.push(`${i++}) ${v}`);
        }
        return lines.join("\n") || "(empty array)";
      }
      case "SCAN": {
        const list = Array.from(map.keys()).sort();
        return `1) 0\n2) ${list.map((k, idx) => `${idx + 1}) ${k}`).join("\n   ") || "(empty array)"}`;
      }
      case "SET": {
        const key = args[1] ?? fail("validation", "缺少键名");
        const val = args[2] ?? "";
        const prev = map.get(key);
        let ttlSecs = -1;
        const upperRest = args.slice(3).map((x) => x.toUpperCase());
        const exIdx = upperRest.indexOf("EX");
        if (exIdx >= 0) {
          ttlSecs = Number(args[3 + exIdx + 1] ?? -1);
        } else if (upperRest.includes("KEEPTTL") && prev) {
          ttlSecs = prev.ttlSecs;
        }
        map.set(key, { type: "string", value: val, ttlSecs });
        return "OK";
      }
      case "EXPIRE": {
        const e = map.get(args[1] ?? "");
        if (!e) return "(integer) 0";
        e.ttlSecs = Number(args[2] ?? -1);
        return "(integer) 1";
      }
      case "PERSIST": {
        const e = map.get(args[1] ?? "");
        if (!e) return "(integer) 0";
        e.ttlSecs = -1;
        return "(integer) 1";
      }
      case "DEL":
      case "UNLINK": {
        let removed = 0;
        for (const k of args.slice(1)) {
          if (map.delete(k)) removed++;
        }
        return `(integer) ${removed}`;
      }
      case "RENAME":
      case "RENAMENX": {
        const from = args[1] ?? "";
        const to = args[2] ?? "";
        const e = map.get(from);
        if (!e) fail("database", "ERR no such key");
        if (cmd === "RENAMENX" && map.has(to)) {
          fail("conflict", "目标键已存在，安全重命名（RENAMENX）未覆盖原键");
        }
        map.delete(from);
        map.set(to, e);
        return cmd === "RENAMENX" ? "(integer) 1" : "OK";
      }
      case "HSET": {
        const key = args[1] ?? "";
        const field = args[2] ?? "";
        const val = args[3] ?? "";
        let e = map.get(key);
        if (!e) {
          e = { type: "hash", value: new Map(), ttlSecs: -1 };
          map.set(key, e);
        }
        if (e.type !== "hash") fail("database", "WRONGTYPE");
        const existed = e.value.has(field);
        e.value.set(field, val);
        return `(integer) ${existed ? 0 : 1}`;
      }
      case "HDEL": {
        const e = map.get(args[1] ?? "");
        if (!e || e.type !== "hash") return "(integer) 0";
        return `(integer) ${e.value.delete(args[2] ?? "") ? 1 : 0}`;
      }
      case "LPUSH":
      case "RPUSH": {
        const key = args[1] ?? "";
        let e = map.get(key);
        if (!e) {
          e = { type: "list", value: [], ttlSecs: -1 };
          map.set(key, e);
        }
        if (e.type !== "list") fail("database", "WRONGTYPE");
        for (const v of args.slice(2)) {
          if (cmd === "LPUSH") e.value.unshift(v);
          else e.value.push(v);
        }
        return `(integer) ${e.value.length}`;
      }
      case "LSET": {
        const e = map.get(args[1] ?? "");
        if (!e || e.type !== "list") fail("database", "WRONGTYPE");
        const idx = Number(args[2]);
        if (idx < 0 || idx >= e.value.length) fail("database", "ERR index out of range");
        e.value[idx] = args[3] ?? "";
        return "OK";
      }
      case "LREM": {
        const e = map.get(args[1] ?? "");
        if (!e || e.type !== "list") return "(integer) 0";
        const pos = e.value.indexOf(args[3] ?? "");
        if (pos >= 0) {
          e.value.splice(pos, 1);
          return "(integer) 1";
        }
        return "(integer) 0";
      }
      case "SADD": {
        const key = args[1] ?? "";
        let e = map.get(key);
        if (!e) {
          e = { type: "set", value: new Set(), ttlSecs: -1 };
          map.set(key, e);
        }
        if (e.type !== "set") fail("database", "WRONGTYPE");
        let added = 0;
        for (const m of args.slice(2)) {
          if (!e.value.has(m)) {
            e.value.add(m);
            added++;
          }
        }
        return `(integer) ${added}`;
      }
      case "SREM": {
        const e = map.get(args[1] ?? "");
        if (!e || e.type !== "set") return "(integer) 0";
        return `(integer) ${e.value.delete(args[2] ?? "") ? 1 : 0}`;
      }
      case "ZADD": {
        const key = args[1] ?? "";
        const score = Number(args[2]);
        const member = args[3] ?? "";
        let e = map.get(key);
        if (!e) {
          e = { type: "zset", value: new Map(), ttlSecs: -1 };
          map.set(key, e);
        }
        if (e.type !== "zset") fail("database", "WRONGTYPE");
        const existed = e.value.has(member);
        e.value.set(member, score);
        return `(integer) ${existed ? 0 : 1}`;
      }
      case "ZREM": {
        const e = map.get(args[1] ?? "");
        if (!e || e.type !== "zset") return "(integer) 0";
        return `(integer) ${e.value.delete(args[2] ?? "") ? 1 : 0}`;
      }
      case "FLUSHDB":
        map.clear();
        return "OK";
      case "FLUSHALL":
        state.dbs.clear();
        return "OK";
      default:
        return "OK";
    }
  };

  return {
    keyCountOf: (connectionId: string): number =>
      stores.get(connectionId)?.dbs.get(stores.get(connectionId)?.dbIndex ?? 0)?.size ?? 6,
    redisOverview: async (connectionId: string): Promise<RedisOverview> =>
      buildOverview(connectionId),
    redisSelectDb: async (connectionId: string, db: number): Promise<RedisOverview> => {
      if (!Number.isInteger(db) || db < 0 || db > 255) {
        fail("validation", "Redis 逻辑库号不能超过 255");
      }
      const { state } = stateOf(connectionId);
      state.dbIndex = db;
      return buildOverview(connectionId);
    },
    redisScan: async (
      connectionId: string,
      options: {
        cursor?: string | null;
        pattern?: string | null;
        count?: number | null;
        keyType?: string | null;
      } = {},
    ): Promise<RedisScanPage> => {
      const { currentMap } = stateOf(connectionId);
      const map = currentMap();
      const pat = (options.pattern ?? "*").trim() || "*";
      const rx = globToRegex(pat);
      const kt = options.keyType?.trim().toLowerCase() || null;
      const keys = Array.from(map.entries())
        .filter(([k, v]) => rx.test(k) && (!kt || v.type === kt))
        .sort(([a], [b]) => a.localeCompare(b))
        .map(([key, v]) => ({ key, keyType: v.type, ttlSecs: v.ttlSecs, binaryKey: false }));
      return { cursor: "0", finished: true, keys, dbSize: map.size };
    },
    redisGetKey: async (connectionId: string, key: string): Promise<RedisKeyDetail> => {
      const { currentMap } = stateOf(connectionId);
      const entry = currentMap().get(key);
      if (!entry) fail("not_found", `键「${key}」不存在或已过期`);
      const common = {
        key,
        keyType: entry.type,
        ttlSecs: entry.ttlSecs,
        encoding: entry.type === "string" ? "embstr" : "listpack",
        memoryBytes: 128,
      };
      switch (entry.type) {
        case "string":
          return {
            ...common,
            value: {
              kind: "string",
              text: entry.value,
              binary: false,
              bytes: new TextEncoder().encode(entry.value).length,
              truncated: false,
            },
          };
        case "hash":
          return {
            ...common,
            value: {
              kind: "hash",
              total: entry.value.size,
              entries: Array.from(entry.value.entries()).map(([field, value]) => ({
                field,
                value,
                binary: false,
                fieldBinary: false,
              })),
              truncated: false,
            },
          };
        case "list":
          return {
            ...common,
            value: {
              kind: "list",
              total: entry.value.length,
              items: entry.value.map((value, index) => ({ index, value, binary: false })),
              truncated: false,
            },
          };
        case "set":
          return {
            ...common,
            value: {
              kind: "set",
              total: entry.value.size,
              members: Array.from(entry.value.values())
                .sort()
                .map((value) => ({ value, binary: false })),
              truncated: false,
            },
          };
        case "zset":
          return {
            ...common,
            value: {
              kind: "zset",
              total: entry.value.size,
              entries: Array.from(entry.value.entries())
                .sort((a, b) => a[1] - b[1] || a[0].localeCompare(b[0]))
                .map(([member, score]) => ({ member, score: String(score), binary: false })),
              truncated: false,
            },
          };
        case "stream":
          return {
            ...common,
            value: {
              kind: "stream",
              total: entry.value.length,
              entries: entry.value.map((row) => ({
                id: row.id,
                fields: row.fields.map(([field, value]) => ({
                  field,
                  value,
                  binary: false,
                  fieldBinary: false,
                })),
              })),
              truncated: false,
            },
          };
      }
    },
    redisProposeMutation: async (
      connectionId: string,
      mutation: RedisMutation,
    ): Promise<Proposal> => {
      const { state, readOnly } = stateOf(connectionId);
      if (readOnly) {
        fail(
          "blocked",
          "这是一个只读连接：任何来源都不能通过它修改数据。要写入请编辑连接，去掉「只读」",
        );
      }
      let args: string[];
      let spec: MockRedisWriteSpec;
      switch (mutation.op) {
        case "set_string": {
          if (!mutation.key) fail("validation", "键名不能为空");
          args = ["SET", mutation.key, mutation.value];
          const reasons = [`写入 String 键「${mutation.key}」`];
          if (mutation.ttlSecs != null) {
            if (
              !Number.isInteger(mutation.ttlSecs) ||
              mutation.ttlSecs < 1 ||
              mutation.ttlSecs > MAX_TTL_SECS
            ) {
              fail("validation", `TTL 必须是 1 到 ${MAX_TTL_SECS} 之间的正整数（秒）`);
            }
            args.push("EX", String(mutation.ttlSecs));
            reasons.push(`同时设置过期时间为 ${mutation.ttlSecs} 秒`);
          } else if (mutation.keepTtl) {
            args.push("KEEPTTL");
          }
          spec = {
            level: "l1",
            kind: "update",
            targetKey: mutation.key,
            affectedKeys: [mutation.key],
            explicitPhrase: null,
            reasons,
          };
          break;
        }
        case "set_ttl": {
          if (!mutation.key) fail("validation", "键名不能为空");
          if (mutation.ttlSecs != null) {
            if (
              !Number.isInteger(mutation.ttlSecs) ||
              mutation.ttlSecs < 1 ||
              mutation.ttlSecs > MAX_TTL_SECS
            ) {
              fail("validation", `TTL 必须是 1 到 ${MAX_TTL_SECS} 之间的正整数（秒）`);
            }
            args = ["EXPIRE", mutation.key, String(mutation.ttlSecs)];
            spec = {
              level: "l1",
              kind: "update",
              targetKey: mutation.key,
              affectedKeys: [mutation.key],
              explicitPhrase: null,
              reasons: [`将键「${mutation.key}」的过期时间设为 ${mutation.ttlSecs} 秒`],
            };
          } else {
            args = ["PERSIST", mutation.key];
            spec = {
              level: "l1",
              kind: "update",
              targetKey: mutation.key,
              affectedKeys: [mutation.key],
              explicitPhrase: null,
              reasons: [`移除键「${mutation.key}」的过期时间（改为永不过期）`],
            };
          }
          break;
        }
        case "rename_key": {
          if (!mutation.key || !mutation.newKey) fail("validation", "键名不能为空");
          if (mutation.key === mutation.newKey) fail("validation", "新键名与原键名相同");
          args = [mutation.overwrite ? "RENAME" : "RENAMENX", mutation.key, mutation.newKey];
          spec = {
            level: mutation.overwrite ? "l2" : "l1",
            kind: "update",
            targetKey: mutation.key,
            affectedKeys: [mutation.key, mutation.newKey],
            explicitPhrase: null,
            reasons: mutation.overwrite
              ? [
                  `将键「${mutation.key}」重命名为「${mutation.newKey}」`,
                  "允许覆盖目标键：若新键名已存在，原有数据会被直接覆盖",
                ]
              : [
                  `安全重命名键「${mutation.key}」为「${mutation.newKey}」（若目标键已存在则不执行）`,
                ],
          };
          break;
        }
        case "delete_key": {
          if (!mutation.key) fail("validation", "键名不能为空");
          args = ["DEL", mutation.key];
          spec = {
            level: "l2",
            kind: "delete",
            targetKey: mutation.key,
            affectedKeys: [mutation.key],
            explicitPhrase: null,
            reasons: [
              `永久删除键「${mutation.key}」`,
              "Redis 删除操作无法自动撤销，请核对键名后输入确认",
            ],
          };
          break;
        }
        case "hash_set": {
          if (!mutation.key) fail("validation", "键名不能为空");
          if (!mutation.field) fail("validation", "Hash 字段名不能为空");
          args = ["HSET", mutation.key, mutation.field, mutation.value];
          spec = {
            level: "l1",
            kind: "update",
            targetKey: mutation.key,
            affectedKeys: [mutation.key],
            explicitPhrase: null,
            reasons: [`写入 Hash 键「${mutation.key}」的字段「${mutation.field}」`],
          };
          break;
        }
        case "hash_delete": {
          if (!mutation.key) fail("validation", "键名不能为空");
          if (!mutation.field) fail("validation", "Hash 字段名不能为空");
          args = ["HDEL", mutation.key, mutation.field];
          spec = {
            level: "l1",
            kind: "delete",
            targetKey: mutation.key,
            affectedKeys: [mutation.key],
            explicitPhrase: null,
            reasons: [`删除 Hash 键「${mutation.key}」的字段「${mutation.field}」`],
          };
          break;
        }
        case "list_push": {
          if (!mutation.key) fail("validation", "键名不能为空");
          args = [mutation.head ? "LPUSH" : "RPUSH", mutation.key, mutation.value];
          spec = {
            level: "l1",
            kind: "insert",
            targetKey: mutation.key,
            affectedKeys: [mutation.key],
            explicitPhrase: null,
            reasons: [`向 List 键「${mutation.key}」${mutation.head ? "头部" : "尾部"}插入元素`],
          };
          break;
        }
        case "list_set": {
          if (!mutation.key) fail("validation", "键名不能为空");
          if (mutation.index < 0) fail("validation", "列表索引不能为负数");
          args = ["LSET", mutation.key, String(mutation.index), mutation.value];
          spec = {
            level: "l1",
            kind: "update",
            targetKey: mutation.key,
            affectedKeys: [mutation.key],
            explicitPhrase: null,
            reasons: [`修改 List 键「${mutation.key}」第 ${mutation.index} 项的值`],
          };
          break;
        }
        case "list_remove": {
          if (!mutation.key) fail("validation", "键名不能为空");
          args = ["LREM", mutation.key, "1", mutation.value];
          spec = {
            level: "l1",
            kind: "delete",
            targetKey: mutation.key,
            affectedKeys: [mutation.key],
            explicitPhrase: null,
            reasons: [`从 List 键「${mutation.key}」按值移除首个匹配项（LREM 1）`],
          };
          break;
        }
        case "set_add": {
          if (!mutation.key) fail("validation", "键名不能为空");
          args = ["SADD", mutation.key, mutation.member];
          spec = {
            level: "l1",
            kind: "insert",
            targetKey: mutation.key,
            affectedKeys: [mutation.key],
            explicitPhrase: null,
            reasons: [`向 Set 键「${mutation.key}」添加成员`],
          };
          break;
        }
        case "set_remove": {
          if (!mutation.key) fail("validation", "键名不能为空");
          args = ["SREM", mutation.key, mutation.member];
          spec = {
            level: "l1",
            kind: "delete",
            targetKey: mutation.key,
            affectedKeys: [mutation.key],
            explicitPhrase: null,
            reasons: [`从 Set 键「${mutation.key}」移除成员`],
          };
          break;
        }
        case "zset_add": {
          if (!mutation.key) fail("validation", "键名不能为空");
          if (!Number.isFinite(mutation.score)) fail("validation", "有序集合分值必须是有限数值");
          args = ["ZADD", mutation.key, String(mutation.score), mutation.member];
          spec = {
            level: "l1",
            kind: "update",
            targetKey: mutation.key,
            affectedKeys: [mutation.key],
            explicitPhrase: null,
            reasons: [`更新 ZSet 键「${mutation.key}」的成员分值`],
          };
          break;
        }
        case "zset_remove": {
          if (!mutation.key) fail("validation", "键名不能为空");
          args = ["ZREM", mutation.key, mutation.member];
          spec = {
            level: "l1",
            kind: "delete",
            targetKey: mutation.key,
            affectedKeys: [mutation.key],
            explicitPhrase: null,
            reasons: [`从 ZSet 键「${mutation.key}」移除成员`],
          };
          break;
        }
      }
      const expectedDb = state.dbIndex;
      return host.registerProposal({
        connectionId,
        dbIndex: expectedDb,
        spec,
        statements: [formatDisplay(args)],
        run: () => {
          if (state.dbIndex !== expectedDb) {
            fail(
              "conflict",
              `当前会话已切换到 db${state.dbIndex}，与评估时的 db${expectedDb} 不一致，什么都没有执行。请重新发起操作`,
            );
          }
          return execCommandInMemory(state, args);
        },
      });
    },
    redisConsoleRun: async (
      connectionId: string,
      command: string,
    ): Promise<RedisConsoleOutcome> => {
      const { state, readOnly } = stateOf(connectionId);
      const args = parseRedisCommandLine(command);
      const cls = classifyRedisCommand(args);
      if (cls.kind === "blocked") fail("blocked", cls.reason);
      if (cls.kind === "readonly") {
        const output = execCommandInMemory(state, args);
        return {
          kind: "read",
          result: {
            command: formatDisplay(args),
            output,
            rawType: output.startsWith("(integer)") ? "integer" : "bulk",
            elapsedMs: 2,
          },
        };
      }
      if (readOnly) {
        fail(
          "blocked",
          "这是一个只读连接：任何来源都不能通过它修改数据。要写入请编辑连接，去掉「只读」",
        );
      }
      const expectedDb = state.dbIndex;
      const proposal = host.registerProposal({
        connectionId,
        dbIndex: expectedDb,
        spec: cls.spec,
        statements: [formatDisplay(args)],
        run: () => {
          if (state.dbIndex !== expectedDb) {
            fail(
              "conflict",
              `当前会话已切换到 db${state.dbIndex}，与评估时的 db${expectedDb} 不一致，什么都没有执行。请重新发起操作`,
            );
          }
          return execCommandInMemory(state, args);
        },
      });
      return { kind: "proposed", proposal };
    },
  };
}
