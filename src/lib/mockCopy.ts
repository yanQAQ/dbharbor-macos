import type {
  CellKind,
  ColumnTypeMapping,
  CopyCreatePreview,
  CopyCreateRequest,
  CopyDataRequest,
  CopyExistingPreview,
  CreateColumnSpec,
  DbCell,
  DbObject,
  ExistingColumnMapping,
  Proposal,
  SchemaDialect,
  TableChangeset,
  TableColumn,
  TableStructure,
  WriteSource,
} from "./types";
import type { IpcApi } from "./ipc";
import { AppError } from "./error";

/**
 * 跨库复制与类型映射的浏览器预览替身（与 Rust `src-tauri/src/copy.rs` 同规则，
 * 由 `scripts/check-mock-parity.mjs` 拿后端钉住的样例逐字对账）。
 */

const MAX_COPY_COLUMNS = 500;
const MAX_TYPE_CHARS = 120;

const quoteIdent = (dialect: SchemaDialect, name: string): string =>
  dialect === "mysql"
    ? `\`${name.replaceAll("`", "``")}\``
    : dialect === "mssql"
      ? `[${name.replaceAll("]", "]]")}]`
      : `"${name.replaceAll('"', '""')}"`;

const hasControl = (text: string): boolean => {
  for (let i = 0; i < text.length; i++) {
    const code = text.charCodeAt(i);
    if (code < 0x20 || code === 0x7f) return true;
  }
  return false;
};

export function checkCopyIdentifier(dialect: SchemaDialect, what: string, name: string): void {
  if (!name) throw new AppError("validation", `${what}不能为空`);
  if (name.trim() !== name) throw new AppError("validation", `${what}首尾不能包含空白字符`);
  if (hasControl(name)) throw new AppError("validation", `${what}不能包含控制字符`);
  const byChars = dialect === "mysql" || dialect === "mssql";
  const length = byChars ? [...name].length : new TextEncoder().encode(name).length;
  const limit =
    dialect === "mysql" ? 64 : dialect === "mssql" ? 128 : dialect === "postgres" ? 63 : 255;
  if (length > limit) {
    const unit = byChars ? "个字符" : "字节";
    throw new AppError("validation", `${what}不能超过 ${limit} ${unit}（当前 ${length}）`);
  }
}

export function isSystemSchema(dialect: SchemaDialect, schema: string): boolean {
  const lower = schema.toLowerCase();
  if (dialect === "postgres") {
    return lower === "information_schema" || lower.startsWith("pg_");
  }
  if (dialect === "mysql") {
    return (
      lower === "information_schema" ||
      lower === "mysql" ||
      lower === "performance_schema" ||
      lower === "sys"
    );
  }
  if (dialect === "mssql") {
    return [
      "sys",
      "information_schema",
      "guest",
      "db_owner",
      "db_accessadmin",
      "db_securityadmin",
      "db_ddladmin",
      "db_backupoperator",
      "db_datareader",
      "db_datawriter",
      "db_denydatareader",
      "db_denydatawriter",
    ].includes(lower);
  }
  return lower === "sqlite_temp_master" || lower === "sqlite_master";
}

const FORBIDDEN_TYPE_TOKENS = new Set([
  "notnull",
  "serial",
  "smallserial",
  "bigserial",
  "auto_increment",
  "autoincrement",
  "default",
  "check",
  "unique",
  "primary",
  "references",
  "generated",
  "constraint",
  "collate",
  "table",
  "object",
  "nested",
  "struct",
  "union",
  "enum",
  "set",
]);

function checkTypeText(colName: string, raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) throw new AppError("validation", `列「${colName}」的目标类型不能为空`);
  if ([...trimmed].length > MAX_TYPE_CHARS) {
    throw new AppError("validation", `列「${colName}」的目标类型不能超过 ${MAX_TYPE_CHARS} 个字符`);
  }
  if (hasControl(trimmed)) {
    throw new AppError("validation", `列「${colName}」的目标类型不能包含换行或控制字符`);
  }
  if (
    trimmed.includes(";") ||
    trimmed.includes("#") ||
    trimmed.includes("--") ||
    trimmed.includes("/*") ||
    trimmed.includes("*/")
  ) {
    throw new AppError("validation", `列「${colName}」的目标类型不能包含分号或 SQL 注释`);
  }
  const tokens = trimmed
    .toLowerCase()
    .split(/[^a-z0-9_]+/)
    .filter(Boolean);
  if (tokens.some((tok) => FORBIDDEN_TYPE_TOKENS.has(tok))) {
    throw new AppError(
      "validation",
      "生成的建表语句未通过安全复核：请检查自定义类型名是否包含非法关键字、约束或多余子句",
    );
  }
  return trimmed;
}

interface ParsedType {
  base: string;
  args: string | null;
  unsigned: boolean;
  isArray: boolean;
}

function parseDeclaredType(raw: string): ParsedType {
  const trimmed = raw.trim();
  if (!trimmed) return { base: "", args: null, unsigned: false, isArray: false };
  let work = trimmed.toLowerCase();
  const isArray = work.endsWith("[]");
  while (work.endsWith("[]")) {
    work = work.slice(0, -2).trimEnd();
  }
  const tokens = work.split(/\s+/);
  const unsigned = tokens.includes("unsigned");
  const cleaned = tokens
    .filter((w) => w !== "unsigned" && w !== "zerofill" && w !== "signed")
    .join(" ");
  const open = cleaned.indexOf("(");
  if (open >= 0) {
    const close = cleaned.indexOf(")", open + 1);
    if (close >= 0) {
      const before = cleaned.slice(0, open).trim();
      const inside = cleaned.slice(open + 1, close).trim();
      const after = cleaned.slice(close + 1).trim();
      return {
        base: after ? `${before} ${after}` : before,
        args: inside || null,
        unsigned,
        isArray,
      };
    }
  }
  return { base: cleaned, args: null, unsigned, isArray };
}

function parseSingleLen(args: string | null): number | null {
  if (!args) return null;
  if (!/^\d+$/.test(args.trim())) return null;
  const n = Number(args.trim());
  return n > 0 ? n : null;
}

function parsePrecisionScale(args: string | null): [number, number] | null {
  if (!args) return null;
  const parts = args.split(",").map((p) => p.trim());
  if (parts.length > 2) return null;
  if (!/^\d+$/.test(parts[0] ?? "")) return null;
  const p = Number(parts[0]);
  if (p <= 0) return null;
  if (parts.length === 1) return [p, 0];
  if (!/^\d+$/.test(parts[1] ?? "")) return null;
  return [p, Number(parts[1])];
}

export interface MappedType {
  targetType: string;
  lossy: boolean;
  note?: string;
}

export function mapColumnType(
  sourceDialect: SchemaDialect,
  targetDialect: SchemaDialect,
  declaredType: string,
  isPk: boolean,
): MappedType {
  const parsed = parseDeclaredType(declaredType);
  const ok = (targetType: string, lossy = false, note?: string): MappedType =>
    note ? { targetType, lossy, note } : { targetType, lossy };

  if (parsed.isArray || parsed.base === "array") {
    if (targetDialect === "postgres") {
      return sourceDialect === "postgres" && declaredType.trim()
        ? ok(declaredType.trim())
        : ok("TEXT[]", true, "数组元素类型未明确，暂映射为 TEXT[]");
    }
    if (targetDialect === "mysql") {
      return ok(isPk ? "VARCHAR(255)" : "TEXT", true, "MySQL 没有原生数组类型，保留源数组文本写法");
    }
    if (targetDialect === "mssql") {
      return ok(
        isPk ? "NVARCHAR(255)" : "NVARCHAR(MAX)",
        true,
        "SQL Server 没有原生数组类型，按文本保留源数组原文",
      );
    }
    return ok("TEXT", true, "SQLite 没有原生数组类型，按文本保留数组原文");
  }

  if (!parsed.base) {
    if (targetDialect === "sqlite") return ok("TEXT", false, "源列未声明类型，默认使用 TEXT");
    if (targetDialect === "postgres") return ok("TEXT", true, "源列未声明类型，默认映射为 TEXT");
    if (targetDialect === "mssql") {
      return ok(
        isPk ? "NVARCHAR(255)" : "NVARCHAR(MAX)",
        true,
        "源列未声明类型，默认映射为 Unicode 文本类型",
      );
    }
    return ok(isPk ? "VARCHAR(255)" : "TEXT", true, "源列未声明类型，默认映射为文本类型");
  }

  if (sourceDialect === "mysql" && parsed.base === "tinyint" && parseSingleLen(parsed.args) === 1) {
    if (parsed.unsigned) {
      if (targetDialect === "mysql") return ok("TINYINT(1) UNSIGNED");
      if (targetDialect === "postgres") return ok("SMALLINT");
      if (targetDialect === "mssql") return ok("TINYINT");
      return ok("INTEGER");
    }
    if (targetDialect === "mysql") return ok("TINYINT(1)");
    if (targetDialect === "postgres") {
      return ok(
        "BOOLEAN",
        false,
        "MySQL 的 tinyint(1) 通常作布尔值（0/1）；若含其他整数请改为 SMALLINT",
      );
    }
    if (targetDialect === "mssql") {
      return ok(
        "BIT",
        false,
        "MySQL 的 tinyint(1) 通常作布尔值（0/1）；若含其他整数请改为 SMALLINT",
      );
    }
    return ok("INTEGER");
  }

  switch (parsed.base) {
    case "bool":
    case "boolean":
      if (targetDialect === "postgres") return ok("BOOLEAN");
      if (targetDialect === "mysql") return ok("TINYINT(1)");
      if (targetDialect === "mssql") return ok("BIT");
      return ok("INTEGER", false, "SQLite 无独立布尔类型，以 0 / 1 整数存储");
    case "tinyint":
      if (targetDialect === "mysql") return ok(parsed.unsigned ? "TINYINT UNSIGNED" : "TINYINT");
      if (targetDialect === "postgres") return ok("SMALLINT");
      if (targetDialect === "mssql") {
        return ok(parsed.unsigned || sourceDialect === "mssql" ? "TINYINT" : "SMALLINT");
      }
      return ok("INTEGER");
    case "smallint":
    case "int2":
    case "smallserial":
      if (targetDialect === "mysql") return ok(parsed.unsigned ? "SMALLINT UNSIGNED" : "SMALLINT");
      if (targetDialect === "postgres") {
        return parsed.unsigned
          ? ok(
              "INTEGER",
              false,
              "SMALLINT UNSIGNED 范围超过 PostgreSQL 有符号 SMALLINT，已提升为 INTEGER",
            )
          : ok("SMALLINT");
      }
      if (targetDialect === "mssql") {
        return parsed.unsigned
          ? ok("INT", false, "SMALLINT UNSIGNED 范围超过 SQL Server 有符号 SMALLINT，已提升为 INT")
          : ok("SMALLINT");
      }
      return ok("INTEGER");
    case "mediumint":
      if (targetDialect === "mysql") {
        return ok(parsed.unsigned ? "MEDIUMINT UNSIGNED" : "MEDIUMINT");
      }
      if (targetDialect === "postgres") return ok("INTEGER");
      if (targetDialect === "mssql") return ok("INT");
      return ok("INTEGER");
    case "int":
    case "integer":
    case "int4":
    case "serial":
      if (targetDialect === "mysql") {
        if (sourceDialect === "sqlite") {
          return ok(
            "BIGINT",
            false,
            "SQLite 的 INTEGER 最多存 64 位有符号整数，映射为 BIGINT 防溢出",
          );
        }
        return ok(parsed.unsigned ? "INT UNSIGNED" : "INT");
      }
      if (targetDialect === "postgres") {
        if (sourceDialect === "sqlite") {
          return ok(
            "BIGINT",
            false,
            "SQLite 的 INTEGER 最多存 64 位有符号整数，映射为 BIGINT 防溢出",
          );
        }
        return parsed.unsigned
          ? ok("BIGINT", false, "INT UNSIGNED 范围超过 PostgreSQL 有符号 INTEGER，已提升为 BIGINT")
          : ok("INTEGER");
      }
      if (targetDialect === "mssql") {
        if (sourceDialect === "sqlite") {
          return ok(
            "BIGINT",
            false,
            "SQLite 的 INTEGER 最多存 64 位有符号整数，映射为 BIGINT 防溢出",
          );
        }
        return parsed.unsigned
          ? ok("BIGINT", false, "INT UNSIGNED 范围超过 SQL Server 有符号 INT，已提升为 BIGINT")
          : ok("INT");
      }
      return ok("INTEGER");
    case "bigint":
    case "int8":
    case "bigserial":
      if (targetDialect === "mysql") return ok(parsed.unsigned ? "BIGINT UNSIGNED" : "BIGINT");
      if (targetDialect === "postgres") {
        return parsed.unsigned
          ? ok(
              "NUMERIC(20, 0)",
              false,
              "PostgreSQL 无无符号 64 位整数，映射为 NUMERIC(20, 0) 保留完整范围",
            )
          : ok("BIGINT");
      }
      if (targetDialect === "mssql") {
        return parsed.unsigned
          ? ok(
              "DECIMAL(20, 0)",
              false,
              "SQL Server 无无符号 64 位整数，映射为 DECIMAL(20, 0) 保留完整范围",
            )
          : ok("BIGINT");
      }
      return parsed.unsigned
        ? ok(
            "TEXT",
            false,
            "BIGINT UNSIGNED 可能超过 SQLite 64 位有符号整数上限，映射为 TEXT 保精度",
          )
        : ok("INTEGER");
    case "year":
      if (targetDialect === "mysql") return ok("YEAR");
      if (targetDialect === "postgres" || targetDialect === "mssql") return ok("SMALLINT");
      return ok("INTEGER");
    case "bit":
    case "bit varying":
    case "varbit": {
      const len = parseSingleLen(parsed.args);
      if (sourceDialect === "mssql") {
        if (targetDialect === "mssql") return ok("BIT");
        if (targetDialect === "postgres") return ok("BOOLEAN");
        if (targetDialect === "mysql") return ok("TINYINT(1)");
        return ok("INTEGER", false, "SQLite 无独立布尔类型，以 0 / 1 整数存储");
      }
      if (sourceDialect === "postgres") {
        const varying = parsed.base === "bit varying" || parsed.base === "varbit";
        if (targetDialect === "postgres") {
          const base = varying ? "BIT VARYING" : "BIT";
          return ok(len ? `${base}(${len})` : base);
        }
        if (targetDialect === "mysql") {
          const ty = len && len <= 255 ? `VARCHAR(${len})` : isPk ? "VARCHAR(255)" : "TEXT";
          return ok(
            ty,
            true,
            "PostgreSQL 的 BIT 位串按 '0101' 文本读出，映射为文本避免被按十进制误解析",
          );
        }
        if (targetDialect === "mssql") {
          const ty =
            len && len <= 255 ? `NVARCHAR(${len})` : isPk ? "NVARCHAR(255)" : "NVARCHAR(MAX)";
          return ok(ty, true, "PostgreSQL 的 BIT 位串按 '0101' 文本读出，映射为文本原样保留");
        }
        return ok("TEXT", true, "PostgreSQL 的 BIT 位串按 '0101' 文本原样保留");
      }
      if (targetDialect === "mysql") {
        return ok(len && len <= 64 ? `BIT(${len})` : "BIT(1)");
      }
      if (targetDialect === "postgres") {
        if (len && len > 63) {
          return ok(
            "NUMERIC(20, 0)",
            false,
            "MySQL 的 BIT(64) 可超出有符号 64 位整数，映射为 NUMERIC(20, 0) 保留完整范围",
          );
        }
        return ok("BIGINT", false, "MySQL 的 BIT 按无符号整数读出，映射为 BIGINT");
      }
      if (targetDialect === "mssql") {
        if (len === 1) return ok("BIT");
        if (len && len > 63) {
          return ok(
            "DECIMAL(20, 0)",
            false,
            "MySQL 的 BIT(64) 可超出有符号 64 位整数，映射为 DECIMAL(20, 0) 保留完整范围",
          );
        }
        return ok("BIGINT", false, "MySQL 的多位 BIT 按无符号整数读出，映射为 BIGINT");
      }
      if (len && len > 63) {
        return ok(
          "TEXT",
          false,
          "MySQL 的 BIT(64) 可能超出 SQLite 有符号 64 位上限，映射为 TEXT 保精度",
        );
      }
      return ok("INTEGER");
    }
    case "decimal":
    case "numeric":
    case "dec":
    case "fixed":
    case "money":
    case "smallmoney": {
      const ps = parsePrecisionScale(parsed.args);
      if (targetDialect === "postgres") {
        if (ps && ps[0] <= 1000 && ps[1] <= ps[0]) return ok(`NUMERIC(${ps[0]}, ${ps[1]})`);
        if (parsed.base === "money") return ok("NUMERIC(19, 4)");
        if (parsed.base === "smallmoney") return ok("NUMERIC(10, 4)");
        return ok("NUMERIC");
      }
      if (targetDialect === "mysql") {
        if (ps && ps[0] <= 65 && ps[1] <= 30 && ps[1] <= ps[0]) {
          return ok(`DECIMAL(${ps[0]}, ${ps[1]})`);
        }
        if (ps) {
          const p = Math.min(ps[0], 65);
          const s = Math.min(ps[1], 30, p);
          return ok(
            `DECIMAL(${p}, ${s})`,
            true,
            "精度超出 MySQL DECIMAL(65, 30) 上限，已按上限截断",
          );
        }
        if (parsed.base === "money") return ok("DECIMAL(19, 4)");
        if (parsed.base === "smallmoney") return ok("DECIMAL(10, 4)");
        return ok(
          "DECIMAL(38, 10)",
          true,
          "源列未指定精度，MySQL 默认映射为 DECIMAL(38, 10)，可按需调整",
        );
      }
      if (targetDialect === "mssql") {
        if (ps && ps[0] <= 38 && ps[1] <= ps[0]) return ok(`DECIMAL(${ps[0]}, ${ps[1]})`);
        if (ps) {
          const p = Math.min(ps[0], 38);
          const s = Math.min(ps[1], p);
          return ok(
            `DECIMAL(${p}, ${s})`,
            true,
            "精度超出 SQL Server DECIMAL(38) 上限，已按上限截断",
          );
        }
        if (parsed.base === "money") return ok("DECIMAL(19, 4)");
        if (parsed.base === "smallmoney") return ok("DECIMAL(10, 4)");
        return ok(
          "DECIMAL(38, 10)",
          true,
          "源列未指定精度，SQL Server 默认映射为 DECIMAL(38, 10)，可按需调整",
        );
      }
      return ok(
        "TEXT",
        false,
        "SQLite 的 NUMERIC 会转成 64 位浮点丢精度，映射为 TEXT 原样保留十进制小数",
      );
    }
    case "float":
    case "float4":
    case "real":
      if (targetDialect === "postgres") {
        return ok(
          sourceDialect === "sqlite" || (sourceDialect === "mssql" && parsed.base === "float")
            ? "DOUBLE PRECISION"
            : "REAL",
        );
      }
      if (targetDialect === "mysql") {
        return ok(
          sourceDialect === "sqlite" || (sourceDialect === "mssql" && parsed.base === "float")
            ? "DOUBLE"
            : "FLOAT",
        );
      }
      if (targetDialect === "mssql") {
        return ok(sourceDialect === "sqlite" || parsed.base === "float" ? "FLOAT" : "REAL");
      }
      return ok("REAL");
    case "double":
    case "double precision":
    case "float8":
      if (targetDialect === "postgres") return ok("DOUBLE PRECISION");
      if (targetDialect === "mysql") return ok("DOUBLE");
      if (targetDialect === "mssql") return ok("FLOAT");
      return ok("REAL");
    case "bytea":
    case "blob":
    case "tinyblob":
    case "mediumblob":
    case "longblob":
    case "binary":
    case "varbinary":
    case "image": {
      if (targetDialect === "postgres") return ok("BYTEA");
      if (targetDialect === "sqlite") return ok("BLOB");
      if (targetDialect === "mssql") {
        if (isPk) {
          return ok(
            "VARBINARY(255)",
            true,
            "SQL Server 主键不能使用 VARBINARY(MAX)，已映射为 VARBINARY(255)",
          );
        }
        if (parsed.base === "binary") {
          const len = parseSingleLen(parsed.args);
          if (len && len <= 8000) return ok(`BINARY(${len})`);
          return ok("VARBINARY(MAX)");
        }
        if (parsed.base === "varbinary") {
          const len = parseSingleLen(parsed.args);
          if (len && len <= 8000) return ok(`VARBINARY(${len})`);
          return ok("VARBINARY(MAX)");
        }
        return ok("VARBINARY(MAX)");
      }
      if (isPk) {
        return ok("VARBINARY(255)", true, "MySQL 主键不能是无长度的 BLOB，已映射为 VARBINARY(255)");
      }
      if (parsed.base === "binary") {
        const len = parseSingleLen(parsed.args);
        if (len && len <= 255) return ok(`BINARY(${len})`);
        return ok("LONGBLOB");
      }
      if (parsed.base === "varbinary") {
        const len = parseSingleLen(parsed.args);
        if (len && len <= 16383) return ok(`VARBINARY(${len})`);
        return ok("LONGBLOB");
      }
      return ok("LONGBLOB");
    }
    case "json":
    case "jsonb":
      if (targetDialect === "postgres") {
        return ok(sourceDialect === "postgres" && parsed.base === "json" ? "JSON" : "JSONB");
      }
      if (targetDialect === "mysql") {
        return isPk
          ? ok("VARCHAR(255)", true, "MySQL 的 JSON 列不能作主键，已映射为 VARCHAR(255)")
          : ok("JSON");
      }
      if (targetDialect === "mssql") {
        return ok(
          isPk ? "NVARCHAR(255)" : "NVARCHAR(MAX)",
          false,
          "SQL Server 以 NVARCHAR 存储 JSON 文本",
        );
      }
      return ok("TEXT", false, "SQLite 以 TEXT 存储 JSON 文本");
    case "uuid":
    case "uniqueidentifier":
      if (targetDialect === "postgres") return ok("UUID");
      if (targetDialect === "mysql") return ok("CHAR(36)");
      if (targetDialect === "mssql") return ok("UNIQUEIDENTIFIER");
      return ok("TEXT");
    case "date":
      return ok(targetDialect === "sqlite" ? "TEXT" : "DATE");
    case "time":
    case "time without time zone":
      if (targetDialect === "postgres") {
        return ok(
          "TIME",
          sourceDialect === "mysql",
          sourceDialect === "mysql"
            ? "MySQL 的 TIME 允许负值或超过 24 小时，若包含此类值请改为 TEXT"
            : undefined,
        );
      }
      if (targetDialect === "mysql") {
        if (sourceDialect === "mysql") {
          const len = parseSingleLen(parsed.args);
          return ok(len && len <= 6 ? `TIME(${len})` : "TIME");
        }
        return ok("TIME(6)");
      }
      if (targetDialect === "mssql") {
        return ok(
          "TIME(6)",
          sourceDialect === "mysql",
          sourceDialect === "mysql"
            ? "MySQL 的 TIME 允许负值或超过 24 小时，若包含此类值请改为 NVARCHAR(32)"
            : undefined,
        );
      }
      return ok("TEXT");
    case "timetz":
    case "time with time zone":
      if (targetDialect === "postgres") return ok("TIME WITH TIME ZONE");
      if (targetDialect === "mysql") {
        return ok("VARCHAR(32)", true, "MySQL 的 TIME 不支持时区偏移，默认按 VARCHAR(32) 原样保留");
      }
      if (targetDialect === "mssql") {
        return ok(
          "NVARCHAR(32)",
          true,
          "SQL Server 的 TIME 不支持时区偏移，默认按 NVARCHAR(32) 原样保留",
        );
      }
      return ok("TEXT");
    case "datetime":
    case "datetime2":
    case "smalldatetime":
    case "timestamp":
    case "timestamp without time zone":
      if (targetDialect === "postgres") return ok("TIMESTAMP");
      if (targetDialect === "mysql") return ok("DATETIME(6)");
      if (targetDialect === "mssql") return ok("DATETIME2(6)");
      return ok("TEXT");
    case "timestamptz":
    case "timestamp with time zone":
    case "datetimeoffset":
      if (targetDialect === "postgres") return ok("TIMESTAMP WITH TIME ZONE");
      if (targetDialect === "mysql") {
        return ok(
          "VARCHAR(64)",
          true,
          "MySQL 的 DATETIME 不保存时区偏移、TIMESTAMP 仅支持到 2038 年，默认按 VARCHAR(64) 原样保留含时区的时间文本",
        );
      }
      if (targetDialect === "mssql") return ok("DATETIMEOFFSET(6)");
      return ok("TEXT");
    case "interval":
      if (targetDialect === "postgres") return ok("INTERVAL");
      if (targetDialect === "mysql") {
        return ok("VARCHAR(128)", true, "MySQL 没有原生 INTERVAL 列类型，按文本保留");
      }
      if (targetDialect === "mssql") {
        return ok("NVARCHAR(128)", true, "SQL Server 没有原生 INTERVAL 列类型，按文本保留");
      }
      return ok("TEXT", true, "SQLite 没有原生 INTERVAL 类型，按文本保留");
    case "char":
    case "character":
    case "nchar": {
      const len = parseSingleLen(parsed.args);
      if (targetDialect === "postgres") return ok(len ? `CHAR(${len})` : "TEXT");
      if (targetDialect === "mysql") {
        if (len && len <= 255) return ok(`CHAR(${len})`);
        if (len && len <= 16383) return ok(`VARCHAR(${len})`);
        if (isPk) return ok("VARCHAR(255)", true, "MySQL 主键长度受限，已映射为 VARCHAR(255)");
        return ok("LONGTEXT");
      }
      if (targetDialect === "mssql") {
        if (len && isPk && len > 255) {
          return ok(
            "NVARCHAR(255)",
            true,
            "SQL Server 主键索引长度受限（900 字节），已调整为 NVARCHAR(255)",
          );
        }
        if (len && len <= 4000) return ok(`NCHAR(${len})`);
        if (isPk)
          return ok("NVARCHAR(255)", true, "SQL Server 主键需要明确长度，已映射为 NVARCHAR(255)");
        return ok("NVARCHAR(MAX)");
      }
      return ok("TEXT");
    }
    case "varchar":
    case "character varying":
    case "nvarchar":
    case "varying character": {
      const len = parseSingleLen(parsed.args);
      if (targetDialect === "postgres") return ok(len ? `VARCHAR(${len})` : "TEXT");
      if (targetDialect === "mysql") {
        if (len && isPk && len > 255) {
          return ok("VARCHAR(255)", true, "MySQL utf8mb4 主键索引长度受限，已调整为 VARCHAR(255)");
        }
        if (len && len <= 4096) return ok(`VARCHAR(${len})`);
        if (isPk) return ok("VARCHAR(255)", true, "MySQL 主键需要明确长度，已映射为 VARCHAR(255)");
        return ok("LONGTEXT");
      }
      if (targetDialect === "mssql") {
        if (len && isPk && len > 255) {
          return ok(
            "NVARCHAR(255)",
            true,
            "SQL Server 主键索引长度受限（900 字节），已调整为 NVARCHAR(255)",
          );
        }
        if (len && len <= 4000) return ok(`NVARCHAR(${len})`);
        if (isPk)
          return ok("NVARCHAR(255)", true, "SQL Server 主键需要明确长度，已映射为 NVARCHAR(255)");
        return ok("NVARCHAR(MAX)");
      }
      return ok("TEXT");
    }
    case "text":
    case "ntext":
    case "tinytext":
    case "mediumtext":
    case "longtext":
    case "clob":
    case "citext":
    case "xml":
    case "name":
      if (targetDialect === "mysql") {
        return isPk
          ? ok("VARCHAR(255)", true, "MySQL 主键不能是无长度的 TEXT，已映射为 VARCHAR(255)")
          : ok("LONGTEXT");
      }
      if (targetDialect === "mssql") {
        return isPk
          ? ok(
              "NVARCHAR(255)",
              true,
              "SQL Server 主键不能使用 NVARCHAR(MAX)，已映射为 NVARCHAR(255)",
            )
          : ok("NVARCHAR(MAX)");
      }
      return ok("TEXT");
    case "enum":
    case "set":
      if (targetDialect === "postgres") {
        return ok("TEXT", true, "源表的枚举 / 集合定义未迁移，映射为 TEXT 保留值");
      }
      if (targetDialect === "sqlite") {
        return ok("TEXT", true, "SQLite 无枚举类型，映射为 TEXT 保留值");
      }
      if (targetDialect === "mssql") {
        return ok(
          isPk ? "NVARCHAR(255)" : "NVARCHAR(MAX)",
          true,
          "SQL Server 无原生枚举类型，映射为 Unicode 文本保留值",
        );
      }
      return ok(
        isPk ? "VARCHAR(255)" : "TEXT",
        true,
        "未自动迁移枚举值约束，映射为文本类型（可按需手动修改）",
      );
    default: {
      if (parsed.base.startsWith("interval ")) {
        if (targetDialect === "postgres") return ok("INTERVAL");
        if (targetDialect === "mysql") {
          return ok("VARCHAR(128)", true, "MySQL 没有原生 INTERVAL 列类型，按文本保留");
        }
        if (targetDialect === "mssql") {
          return ok("NVARCHAR(128)", true, "SQL Server 没有原生 INTERVAL 列类型，按文本保留");
        }
        return ok("TEXT", true, "SQLite 没有原生 INTERVAL 类型，按文本保留");
      }
      const raw = declaredType.trim();
      if (targetDialect === "postgres") {
        return ok("TEXT", true, `类型「${raw}」无法直接映射，默认降级为 TEXT（可手动调整）`);
      }
      if (targetDialect === "sqlite") {
        return ok("TEXT", true, `类型「${raw}」在 SQLite 中默认按 TEXT 保留原文`);
      }
      if (targetDialect === "mssql") {
        const ty = isPk ? "NVARCHAR(255)" : "NVARCHAR(MAX)";
        return ok(ty, true, `类型「${raw}」无法直接映射，默认降级为 ${ty}（可手动调整）`);
      }
      const ty = isPk ? "VARCHAR(255)" : "TEXT";
      return ok(ty, true, `类型「${raw}」无法直接映射，默认降级为 ${ty}（可手动调整）`);
    }
  }
}

export function defaultCreateColumns(
  sourceDialect: SchemaDialect,
  targetDialect: SchemaDialect,
  source: TableStructure,
): ColumnTypeMapping[] {
  return source.columns.map((col) => {
    const mapped = mapColumnType(sourceDialect, targetDialect, col.declaredType, col.primaryKey);
    const nullable = col.primaryKey && targetDialect !== "sqlite" ? false : col.nullable;
    const notes: string[] = [];
    if (mapped.note) notes.push(mapped.note);
    if (col.generated) {
      notes.push("源列是生成列：建表时按普通列创建，复制数据时写入计算后的结果值");
    }
    return {
      sourceName: col.name,
      sourceType: col.declaredType,
      sourceNullable: col.nullable,
      sourcePrimaryKey: col.primaryKey,
      sourceGenerated: col.generated,
      targetName: col.name,
      targetType: mapped.targetType,
      nullable,
      primaryKey: col.primaryKey,
      include: true,
      lossy: mapped.lossy,
      ...(notes.length > 0 ? { note: notes.join("；") } : {}),
    };
  });
}

export function buildCopyCreatePlan(
  sourceDialect: SchemaDialect,
  targetDialect: SchemaDialect,
  source: TableStructure,
  targetSchema: string | null | undefined,
  targetTable: string,
  userColumns?: CreateColumnSpec[] | null,
): {
  qualifiedName: string;
  columns: ColumnTypeMapping[];
  pkOrder: string[];
  createSql: string;
  warnings: string[];
} {
  if (source.kind !== "table") throw new AppError("validation", "只能复制普通表，不能复制视图");
  if (source.columns.length === 0) throw new AppError("validation", "源表没有任何列，无法建表");
  checkCopyIdentifier(targetDialect, "目标表名", targetTable);

  let qualifiedName = targetTable;
  let quotedTable = quoteIdent(targetDialect, targetTable);
  if (targetDialect === "sqlite") {
    const s = targetSchema?.trim();
    if (s) throw new AppError("validation", `SQLite 不支持指定模式名「${s}」，请留空`);
  } else {
    const schema = targetSchema?.trim();
    if (!schema) {
      throw new AppError(
        "validation",
        targetDialect === "mysql" ? "请选择目标数据库" : "请选择目标模式（schema）",
      );
    }
    checkCopyIdentifier(targetDialect, "目标模式 / 库名", schema);
    if (schema.includes(".")) {
      throw new AppError("validation", "目标模式 / 库名不能包含点号（.）");
    }
    if (isSystemSchema(targetDialect, schema)) {
      throw new AppError("validation", `不能向系统模式 / 系统库「${schema}」建表`);
    }
    qualifiedName = `${schema}.${targetTable}`;
    quotedTable = `${quoteIdent(targetDialect, schema)}.${quoteIdent(targetDialect, targetTable)}`;
  }

  const defaults = defaultCreateColumns(sourceDialect, targetDialect, source);
  let columns: ColumnTypeMapping[];
  if (!userColumns) {
    columns = defaults;
  } else {
    if (userColumns.length > MAX_COPY_COLUMNS) {
      throw new AppError("validation", `一次建表最多包含 ${MAX_COPY_COLUMNS} 列`);
    }
    const seenSrc = new Set<string>();
    columns = userColumns.map((spec) => {
      if (seenSrc.has(spec.sourceName)) {
        throw new AppError("validation", `源列「${spec.sourceName}」重复出现`);
      }
      const base = defaults.find((d) => d.sourceName === spec.sourceName);
      if (!base) {
        throw new AppError(
          "validation",
          `「${spec.sourceName}」不是源表的列（源表结构可能已变化，请重新打开）`,
        );
      }
      seenSrc.add(spec.sourceName);
      const newType = spec.targetType.trim();
      const typeChanged = newType !== base.targetType;
      const next: ColumnTypeMapping = {
        ...base,
        targetName: spec.targetName,
        targetType: newType,
        nullable: spec.primaryKey && targetDialect !== "sqlite" ? false : spec.nullable,
        primaryKey: spec.primaryKey,
        include: spec.include,
        lossy: typeChanged ? false : base.lossy,
      };
      if (typeChanged) {
        delete next.note;
      }
      return next;
    });
  }

  const included = columns.filter((c) => c.include);
  if (included.length === 0) throw new AppError("validation", "至少选择一列才能建表");
  if (included.length > MAX_COPY_COLUMNS) {
    throw new AppError("validation", `一次建表最多包含 ${MAX_COPY_COLUMNS} 列`);
  }

  const MYSQL_NON_PK_BASES = new Set([
    "text",
    "tinytext",
    "mediumtext",
    "longtext",
    "blob",
    "tinyblob",
    "mediumblob",
    "longblob",
    "json",
  ]);
  const seenTarget = new Set<string>();
  const colDefs: string[] = [];
  const pkCols: { pos: number; idx: number; name: string }[] = [];

  included.forEach((col, idx) => {
    checkCopyIdentifier(targetDialect, "目标列名", col.targetName);
    const folded = col.targetName.toLowerCase();
    if (seenTarget.has(folded)) {
      throw new AppError("validation", `目标列名「${col.targetName}」重复（不区分大小写）`);
    }
    seenTarget.add(folded);
    const ty = checkTypeText(col.targetName, col.targetType);
    if (targetDialect === "mysql" && col.primaryKey) {
      const parsedTy = parseDeclaredType(ty);
      if (MYSQL_NON_PK_BASES.has(parsedTy.base)) {
        throw new AppError(
          "validation",
          `MySQL 主键列「${col.targetName}」不能使用 ${ty} 类型，请改用 VARCHAR(255) 或 VARBINARY(255)`,
        );
      }
    }
    if (targetDialect === "mssql" && col.primaryKey) {
      const parsedTy = parseDeclaredType(ty);
      const isMax = parsedTy.args?.toLowerCase() === "max";
      if (
        ["text", "ntext", "image", "xml"].includes(parsedTy.base) ||
        (isMax && ["varchar", "nvarchar", "varbinary"].includes(parsedTy.base))
      ) {
        throw new AppError(
          "validation",
          `SQL Server 主键列「${col.targetName}」不能使用 ${ty} 类型，请改用 NVARCHAR(255) 或 VARBINARY(255)`,
        );
      }
    }
    colDefs.push(
      `  ${quoteIdent(targetDialect, col.targetName)} ${ty}${col.nullable ? "" : " NOT NULL"}`,
    );
    if (col.primaryKey) {
      const srcCol = source.columns.find((s) => s.name === col.sourceName);
      const pos = srcCol && srcCol.primaryKeyPosition > 0 ? srcCol.primaryKeyPosition : 1e9;
      pkCols.push({ pos, idx, name: col.targetName });
    }
  });

  pkCols.sort((a, b) => a.pos - b.pos || a.idx - b.idx);
  const pkOrder = pkCols.map((p) => p.name);
  if (pkOrder.length > 0) {
    const pkList = pkOrder.map((name) => quoteIdent(targetDialect, name)).join(", ");
    colDefs.push(`  PRIMARY KEY (${pkList})`);
  }

  const createSql = `CREATE TABLE ${quotedTable} (\n${colDefs.join(",\n")}\n);`;
  const warnings: string[] = [];
  if (source.autoincrement) {
    warnings.push(
      "建表不会自动迁移自增序列与默认值表达式，复制数据时将保留源表原主键值；如需自增请建表后补充",
    );
  }
  if (source.indexes.some((i) => i.origin !== "pk") || source.foreignKeys.length > 0) {
    warnings.push("二级索引、外键约束与触发器不会随建表自动迁移");
  }
  if (included.some((c) => c.lossy)) {
    warnings.push("部分列存在跨方言有损或降级类型映射，请在列映射表中核对");
  }
  return { qualifiedName, columns, pkOrder, createSql, warnings };
}

type TypeFamily =
  | "int"
  | "float"
  | "decimal"
  | "bool"
  | "bytes"
  | "text"
  | "json"
  | "date"
  | "time"
  | "datetime"
  | "uuid"
  | "other";

function typeFamily(declaredType: string): TypeFamily {
  const parsed = parseDeclaredType(declaredType);
  if (parsed.isArray || parsed.base === "array") return "other";
  switch (parsed.base) {
    case "bool":
    case "boolean":
      return "bool";
    case "tinyint":
      return parseSingleLen(parsed.args) === 1 ? "bool" : "int";
    case "smallint":
    case "mediumint":
    case "int":
    case "integer":
    case "bigint":
    case "int2":
    case "int4":
    case "int8":
    case "serial":
    case "smallserial":
    case "bigserial":
    case "year":
    case "bit":
      return "int";
    case "decimal":
    case "numeric":
    case "dec":
    case "fixed":
      return "decimal";
    case "float":
    case "float4":
    case "real":
    case "double":
    case "double precision":
    case "float8":
      return "float";
    case "bytea":
    case "blob":
    case "tinyblob":
    case "mediumblob":
    case "longblob":
    case "binary":
    case "varbinary":
      return "bytes";
    case "json":
    case "jsonb":
      return "json";
    case "uuid":
      return "uuid";
    case "date":
      return "date";
    case "time":
    case "timetz":
    case "time without time zone":
    case "time with time zone":
      return "time";
    case "datetime":
    case "timestamp":
    case "timestamptz":
    case "timestamp without time zone":
    case "timestamp with time zone":
      return "datetime";
    case "char":
    case "character":
    case "nchar":
    case "varchar":
    case "character varying":
    case "nvarchar":
    case "text":
    case "tinytext":
    case "mediumtext":
    case "longtext":
    case "clob":
    case "citext":
    case "xml":
    case "enum":
    case "set":
    case "":
      return "text";
    default:
      return "other";
  }
}

type SqliteAffinity = "integer" | "text" | "blob" | "real" | "numeric";

function sqliteAffinity(declaredType: string): SqliteAffinity {
  const upper = declaredType.toUpperCase();
  if (upper.includes("INT")) return "integer";
  if (upper.includes("CHAR") || upper.includes("CLOB") || upper.includes("TEXT")) return "text";
  if (!upper || upper.includes("BLOB")) return "blob";
  if (upper.includes("REAL") || upper.includes("FLOA") || upper.includes("DOUB")) return "real";
  return "numeric";
}

function sqliteNumericLosesPrecision(raw: string): boolean {
  const trimmed = raw.trim();
  if (/^[+-]?\d+$/.test(trimmed)) {
    try {
      const n = BigInt(trimmed);
      if (n >= -9223372036854775808n && n <= 9223372036854775807n) return false;
    } catch {
      return true;
    }
  }
  const asNum = Number(trimmed);
  if (!Number.isFinite(asNum)) return true;
  // 有效数字超过 15 位在 IEEE 754 f64 中可能舍入
  const sig = trimmed.replace(/^[+-]/, "").replace(".", "").replace(/^0+/, "").replace(/0+$/, "");
  return sig.length > 15;
}

function hasTimeOnlyTz(text: string): boolean {
  const trimmed = text.trim();
  const body = trimmed.startsWith("-") ? trimmed.slice(1) : trimmed;
  return body.endsWith("Z") || body.endsWith("z") || body.includes("+") || body.includes("-");
}

function hasTimezoneOffset(text: string): boolean {
  const trimmed = text.trim();
  const idx = trimmed.search(/[ Tt]/);
  if (idx < 0) return false;
  const tail = trimmed.slice(idx + 1);
  return tail.endsWith("Z") || tail.endsWith("z") || tail.includes("+") || tail.includes("-");
}

export function assessExistingPair(
  sourceType: string,
  targetDialect: SchemaDialect,
  targetType: string,
): { compatible: boolean; note?: string } {
  const srcParsed = parseDeclaredType(sourceType);
  const dstParsed = parseDeclaredType(targetType);
  const src = typeFamily(sourceType);
  const dst = typeFamily(targetType);

  if (targetDialect === "sqlite") {
    const affinity = sqliteAffinity(targetType);
    if (
      (affinity === "numeric" || affinity === "integer" || affinity === "real") &&
      (src === "decimal" || srcParsed.unsigned)
    ) {
      return {
        compatible: false,
        note: "SQLite 数值亲和性列会把超长小数或超大无符号整数转成 64 位浮点并丢失精度；建议使用 TEXT 列",
      };
    }
    return { compatible: true };
  }

  if (
    (srcParsed.base === "timestamptz" || srcParsed.base === "timestamp with time zone") &&
    (dstParsed.base === "datetime" ||
      dstParsed.base === "timestamp" ||
      dstParsed.base === "timestamp without time zone")
  ) {
    return {
      compatible: false,
      note: "源列含时区偏移，目标列不保存时区，评估时会拦截带时区的值以防静默丢时区",
    };
  }
  if (
    (srcParsed.base === "timetz" || srcParsed.base === "time with time zone") &&
    (dstParsed.base === "time" || dstParsed.base === "time without time zone")
  ) {
    return {
      compatible: false,
      note: "源列含时区偏移，目标 TIME 列不保存时区，评估时会拦截带时区的值",
    };
  }

  if (src === dst || dst === "text") {
    if (src === "bytes" && dst === "text") {
      return {
        compatible: false,
        note: "源列是二进制而目标列是文本：将按十六进制文本写入，请确认是否预期",
      };
    }
    return { compatible: true };
  }
  if (
    (src === "int" && (dst === "decimal" || dst === "float" || dst === "bool")) ||
    (src === "bool" && dst === "int") ||
    (src === "decimal" && dst === "float") ||
    (src === "text" &&
      (dst === "json" ||
        dst === "uuid" ||
        dst === "date" ||
        dst === "time" ||
        dst === "datetime" ||
        dst === "decimal" ||
        dst === "int" ||
        dst === "float" ||
        dst === "bool"))
  ) {
    return {
      compatible: true,
      note: "写入时将逐行按目标列类型校验，不合法的值会在碰目标库前报错",
    };
  }
  if (src === "bytes" || dst === "bytes") {
    return {
      compatible: false,
      note: "二进制列与非二进制列类型不匹配，除非源值是合法十六进制",
    };
  }
  return {
    compatible: false,
    note: "源列与目标列类型大类不同，评估时将按目标列严格校验每行值",
  };
}

export function suggestExistingMappings(
  source: TableStructure,
  targetDialect: SchemaDialect,
  target: TableStructure,
): ExistingColumnMapping[] {
  const writableTargets: TableColumn[] = target.columns.filter((c) => !c.generated);
  const used = new Set<string>();
  return source.columns.map((srcCol) => {
    let matched = writableTargets.find((t) => t.name === srcCol.name && !used.has(t.name));
    if (!matched) {
      const folded = writableTargets.filter(
        (t) => t.name.toLowerCase() === srcCol.name.toLowerCase() && !used.has(t.name),
      );
      if (folded.length === 1) matched = folded[0];
    }
    if (!matched) {
      return { sourceName: srcCol.name, sourceType: srcCol.declaredType, compatible: true };
    }
    used.add(matched.name);
    const { compatible, note } = assessExistingPair(
      srcCol.declaredType,
      targetDialect,
      matched.declaredType,
    );
    return {
      sourceName: srcCol.name,
      sourceType: srcCol.declaredType,
      targetName: matched.name,
      targetType: matched.declaredType,
      compatible,
      ...(note ? { note } : {}),
    };
  });
}

function cellKindForType(dialect: SchemaDialect, declaredType: string): CellKind {
  if (dialect === "sqlite") return "text";
  const parsed = parseDeclaredType(declaredType);
  if (parsed.isArray) return "array";
  switch (parsed.base) {
    case "bool":
    case "boolean":
      return "bool";
    case "tinyint":
    case "smallint":
    case "mediumint":
    case "int":
    case "integer":
    case "bigint":
    case "int2":
    case "int4":
    case "int8":
      return parsed.unsigned ? "uint" : "int";
    case "decimal":
    case "numeric":
      return "numeric";
    case "float":
    case "float4":
    case "real":
    case "double":
    case "double precision":
    case "float8":
      return "float";
    case "bytea":
    case "blob":
    case "tinyblob":
    case "mediumblob":
    case "longblob":
    case "binary":
    case "varbinary":
      return "bytes";
    case "json":
    case "jsonb":
      return "json";
    case "uuid":
      return "uuid";
    case "date":
      return "date";
    case "time":
    case "timetz":
    case "time without time zone":
    case "time with time zone":
      return "time";
    case "datetime":
    case "timestamp":
    case "timestamptz":
    case "timestamp without time zone":
    case "timestamp with time zone":
      return "datetime";
    default:
      return "text";
  }
}

function sameObjName(dialect: SchemaDialect, a: string, b: string): boolean {
  return dialect === "postgres" ? a === b : a.toLowerCase() === b.toLowerCase();
}

export interface MockCopyTableSpec {
  name: string;
  ddl: string;
  columns: {
    name: string;
    declaredType: string;
    nullable: boolean;
    primaryKey: boolean;
    primaryKeyPosition: number;
    cellKind: CellKind;
  }[];
  keyColumns: string[] | null;
}

export interface CopyMockContext {
  dialectOf: (id: string) => SchemaDialect;
  readOnlyOf: (id: string) => boolean;
  defaultSchemaOf: (id: string) => string | null;
  listObjectsOf: (id: string) => DbObject[];
  structureOf: (id: string, table: string) => TableStructure;
  rowsOf: (id: string, table: string) => DbCell[][];
  createTable: (id: string, spec: MockCopyTableSpec) => void;
  registerCreateProposal: (input: {
    connectionId: string;
    statements: string[];
    reasons: string[];
    target: string;
    run: () => void;
  }) => Proposal;
  proposeData: (
    connectionId: string,
    changeset: TableChangeset,
    source: WriteSource,
    replaceAll: boolean,
  ) => Proposal;
}

const sleep = (ms = 60) => new Promise((resolve) => setTimeout(resolve, ms));

export function createCopyMock(
  ctx: CopyMockContext,
): Pick<
  IpcApi,
  "copyPreviewCreate" | "copyProposeCreate" | "copyPreviewExisting" | "copyProposeData"
> {
  const schemasOf = (id: string): string[] => {
    const dialect = ctx.dialectOf(id);
    if (dialect === "sqlite") return [];
    const set = new Set<string>();
    const def = ctx.defaultSchemaOf(id);
    if (def && !isSystemSchema(dialect, def)) set.add(def);
    for (const obj of ctx.listObjectsOf(id)) {
      const dot = obj.name.indexOf(".");
      if (dot > 0) {
        const prefix = obj.name.slice(0, dot);
        if (!isSystemSchema(dialect, prefix)) set.add(prefix);
      }
    }
    return [...set].sort();
  };

  const resolveEffectiveSchema = (
    dialect: SchemaDialect,
    requested: string | null | undefined,
    defaultSchema: string | null,
    available: string[],
  ): string | null => {
    if (dialect === "sqlite") return requested ?? null;
    const trimmed = requested?.trim();
    if (trimmed) return trimmed;
    return defaultSchema ?? available[0] ?? null;
  };

  const existsOnTarget = (id: string, dialect: SchemaDialect, qualified: string): boolean =>
    ctx
      .listObjectsOf(id)
      .some(
        (obj) =>
          (obj.kind === "table" || obj.kind === "view") &&
          sameObjName(dialect, obj.name, qualified),
      );

  const adaptPreviewCell = (
    cell: DbCell,
    targetDialect: SchemaDialect,
    targetKind: CellKind,
    targetDeclaredType: string,
  ): DbCell => {
    if (cell.kind === "null" || cell.value === undefined) return { kind: "null" };
    const raw = cell.value;
    const dstParsed = parseDeclaredType(targetDeclaredType);

    if (targetDialect === "sqlite") {
      const affinity = sqliteAffinity(targetDeclaredType);
      const numericAffinity =
        affinity === "integer" || affinity === "numeric" || affinity === "real";
      if (cell.kind === "bool") {
        return { kind: "int", value: raw === "true" || raw === "1" ? "1" : "0" };
      }
      if (cell.kind === "uint") {
        try {
          const n = BigInt(raw.trim());
          if (n >= -9223372036854775808n && n <= 9223372036854775807n) {
            return { kind: "int", value: n.toString() };
          }
        } catch {
          // 落入下方溢出处理
        }
        if (numericAffinity) {
          throw new AppError(
            "validation",
            "超出 64 位有符号整数上限，写入 SQLite 数值列会被转成浮点并丢失精度；请将目标列改为 TEXT",
          );
        }
        return { kind: "text", value: raw };
      }
      if (cell.kind === "numeric") {
        if (numericAffinity && sqliteNumericLosesPrecision(raw)) {
          throw new AppError(
            "validation",
            "高精度十进制数写入 SQLite 数值列会被转成 64 位浮点并丢失精度；请将目标列改为 TEXT",
          );
        }
        return { kind: "text", value: raw };
      }
      if (cell.kind === "float") {
        const parsed = Number(raw.trim());
        if (Number.isNaN(parsed)) {
          throw new AppError("validation", "SQLite 不能保存 NaN（会被静默存成 NULL）");
        }
        return { kind: "float", value: raw.trim() };
      }
      if (cell.kind === "int" || cell.kind === "bytes") return { ...cell };
      return { kind: "text", value: raw };
    }

    if (targetDialect === "postgres" && targetKind !== "bytes" && raw.includes("\0")) {
      throw new AppError("validation", "包含空字符（\\0），PostgreSQL 文本类列不接受它");
    }

    if (cell.kind === "bool" && (targetKind === "int" || targetKind === "uint")) {
      return { kind: targetKind, value: raw === "true" || raw === "1" ? "1" : "0" };
    }
    if (targetKind === "bool") {
      const low = raw.trim().toLowerCase();
      if (["true", "t", "1", "yes", "on"].includes(low)) return { kind: "bool", value: "true" };
      if (["false", "f", "0", "no", "off"].includes(low)) return { kind: "bool", value: "false" };
      throw new AppError("validation", `「${raw}」不是合法的布尔值`);
    }

    if (targetDialect === "mysql" || targetDialect === "mssql") {
      const engine = targetDialect === "mysql" ? "MySQL" : "SQL Server";
      const lower = raw.trim().toLowerCase();
      if (targetKind === "float" && !Number.isFinite(Number(raw.trim()))) {
        throw new AppError("validation", `${engine} 浮点列不支持 NaN 或 Infinity`);
      }
      if (
        targetKind === "numeric" &&
        (lower === "nan" || lower === "infinity" || lower === "-infinity" || lower === "+infinity")
      ) {
        throw new AppError("validation", `${engine} DECIMAL 列不支持 NaN 或 Infinity`);
      }
      if (
        (targetKind === "date" || targetKind === "datetime") &&
        (lower === "infinity" || lower === "-infinity")
      ) {
        throw new AppError("validation", `${engine} 日期时间列不支持 infinity / -infinity`);
      }
      if (dstParsed.base === "time" && hasTimeOnlyTz(raw)) {
        throw new AppError(
          "validation",
          `包含时区偏移，${engine} TIME 列不支持时区；请将目标列映射为文本类型`,
        );
      }
    }

    if (
      targetKind === "datetime" &&
      (dstParsed.base === "datetime" ||
        dstParsed.base === "datetime2" ||
        dstParsed.base === "smalldatetime" ||
        dstParsed.base === "timestamp" ||
        dstParsed.base === "timestamp without time zone") &&
      hasTimezoneOffset(raw)
    ) {
      throw new AppError(
        "validation",
        "包含时区偏移，写入不带时区的日期时间列会丢失时区或被拒绝；请将目标列改为 TIMESTAMPTZ / DATETIMEOFFSET 或文本类型",
      );
    }
    if (
      targetKind === "time" &&
      (dstParsed.base === "time" || dstParsed.base === "time without time zone") &&
      hasTimeOnlyTz(raw)
    ) {
      throw new AppError(
        "validation",
        "包含时区偏移，写入不带时区的 TIME 列会丢失时区；请将目标列改为 TIMETZ 或 VARCHAR(32)",
      );
    }

    return { kind: targetKind, value: raw };
  };

  return {
    copyPreviewCreate: async (request: CopyCreateRequest): Promise<CopyCreatePreview> => {
      await sleep();
      const sourceDialect = ctx.dialectOf(request.sourceConnectionId);
      const targetDialect = ctx.dialectOf(request.targetConnectionId);
      const source = ctx.structureOf(request.sourceConnectionId, request.sourceTable);
      const rows = ctx.rowsOf(request.sourceConnectionId, request.sourceTable);
      const defaultSchema = ctx.defaultSchemaOf(request.targetConnectionId);
      const availableSchemas = schemasOf(request.targetConnectionId);
      const effectiveSchema = resolveEffectiveSchema(
        targetDialect,
        request.targetSchema,
        defaultSchema,
        availableSchemas,
      );
      const plan = buildCopyCreatePlan(
        sourceDialect,
        targetDialect,
        source,
        effectiveSchema,
        request.targetTable,
        request.columns,
      );
      const targetExists = existsOnTarget(
        request.targetConnectionId,
        targetDialect,
        plan.qualifiedName,
      );
      const isSelf =
        request.sourceConnectionId === request.targetConnectionId &&
        sameObjName(targetDialect, request.sourceTable, plan.qualifiedName);
      const warnings = [...plan.warnings];
      if (isSelf) {
        warnings.unshift("目标表与源表是同一张表，请换一个新表名");
      } else if (targetExists) {
        warnings.unshift(
          `目标库里已存在名为「${plan.qualifiedName}」的表或视图，请换一个表名或改用「写入已有表」`,
        );
      }
      return {
        sourceDialect,
        targetDialect,
        ...(defaultSchema ? { defaultSchema } : {}),
        availableSchemas,
        targetTable: plan.qualifiedName,
        targetExists,
        sourceRows: rows.length,
        columns: plan.columns,
        ...(!targetExists && !isSelf ? { createSql: plan.createSql } : {}),
        warnings,
        sampleRows: rows.slice(0, 5),
      };
    },

    copyProposeCreate: async (request: CopyCreateRequest): Promise<Proposal> => {
      await sleep();
      if (ctx.readOnlyOf(request.targetConnectionId)) {
        throw new AppError(
          "blocked",
          "这是一个只读连接：任何来源都不能通过它修改数据。要写入请编辑连接，去掉「只读」",
        );
      }
      const sourceDialect = ctx.dialectOf(request.sourceConnectionId);
      const targetDialect = ctx.dialectOf(request.targetConnectionId);
      const source = ctx.structureOf(request.sourceConnectionId, request.sourceTable);
      const defaultSchema = ctx.defaultSchemaOf(request.targetConnectionId);
      const availableSchemas = schemasOf(request.targetConnectionId);
      const effectiveSchema = resolveEffectiveSchema(
        targetDialect,
        request.targetSchema,
        defaultSchema,
        availableSchemas,
      );
      const plan = buildCopyCreatePlan(
        sourceDialect,
        targetDialect,
        source,
        effectiveSchema,
        request.targetTable,
        request.columns,
      );
      if (
        request.sourceConnectionId === request.targetConnectionId &&
        sameObjName(targetDialect, request.sourceTable, plan.qualifiedName)
      ) {
        throw new AppError("validation", "源表和目标表是同一张表，不能复制到自身");
      }
      if (existsOnTarget(request.targetConnectionId, targetDialect, plan.qualifiedName)) {
        throw new AppError(
          "conflict",
          `目标库里已存在名为「${plan.qualifiedName}」的表或视图，请换一个表名或改用「写入已有表」`,
        );
      }
      const included = plan.columns.filter((c) => c.include);
      const pkIndex = new Map(plan.pkOrder.map((name, i) => [name, i + 1]));
      const mockCols = included.map((c) => ({
        name: c.targetName,
        declaredType: c.targetType,
        nullable: c.nullable,
        primaryKey: c.primaryKey,
        primaryKeyPosition: pkIndex.get(c.targetName) ?? 0,
        cellKind: cellKindForType(targetDialect, c.targetType),
      }));
      const shortSrc = request.sourceTable.split(".").at(-1) ?? request.sourceTable;
      return ctx.registerCreateProposal({
        connectionId: request.targetConnectionId,
        statements: [plan.createSql],
        reasons: [
          `跨库复制：按类型映射从「${shortSrc}」新建目标表「${plan.qualifiedName}」`,
          "新建或修改表结构",
        ],
        target: plan.qualifiedName,
        run: () => {
          ctx.createTable(request.targetConnectionId, {
            name: plan.qualifiedName,
            ddl: plan.createSql,
            columns: mockCols,
            keyColumns: plan.pkOrder.length > 0 ? plan.pkOrder : null,
          });
        },
      });
    },

    copyPreviewExisting: async (
      sourceConnectionId,
      sourceTable,
      targetConnectionId,
      targetTable,
    ): Promise<CopyExistingPreview> => {
      await sleep();
      const sourceDialect = ctx.dialectOf(sourceConnectionId);
      const targetDialect = ctx.dialectOf(targetConnectionId);
      if (
        sourceConnectionId === targetConnectionId &&
        sameObjName(targetDialect, sourceTable, targetTable)
      ) {
        throw new AppError("validation", "源表和目标表是同一张表，不能复制到自身");
      }
      const source = ctx.structureOf(sourceConnectionId, sourceTable);
      const target = ctx.structureOf(targetConnectionId, targetTable);
      if (source.kind !== "table") throw new AppError("validation", "只能从普通表复制数据");
      if (target.kind !== "table") throw new AppError("validation", "只能往普通表里写入数据");
      const srcRows = ctx.rowsOf(sourceConnectionId, sourceTable);
      const tgtRows = ctx.rowsOf(targetConnectionId, targetTable);
      const mappings = suggestExistingMappings(source, targetDialect, target);
      const warnings: string[] = [];
      if (srcRows.length === 0) warnings.push("源表当前为空，没有数据可以复制");
      const incompatible = mappings.filter((m) => m.targetName && !m.compatible).length;
      if (incompatible > 0) {
        warnings.push(`有 ${incompatible} 处列映射类型存在差异或风险，请在下方逐列确认`);
      }
      return {
        sourceDialect,
        targetDialect,
        targetTable,
        sourceRows: srcRows.length,
        targetRows: tgtRows.length,
        mappings,
        targetColumns: target.columns.map((c) => ({ ...c })),
        warnings,
        sampleRows: srcRows.slice(0, 5),
      };
    },

    copyProposeData: async (request: CopyDataRequest): Promise<Proposal> => {
      await sleep();
      if (ctx.readOnlyOf(request.targetConnectionId)) {
        throw new AppError(
          "blocked",
          "这是一个只读连接：任何来源都不能通过它修改数据。要写入请编辑连接，去掉「只读」",
        );
      }
      const targetDialect = ctx.dialectOf(request.targetConnectionId);
      if (
        request.sourceConnectionId === request.targetConnectionId &&
        sameObjName(targetDialect, request.sourceTable, request.targetTable)
      ) {
        throw new AppError("validation", "源表和目标表是同一张表，不能复制到自身");
      }
      if (request.mapping.length === 0) {
        throw new AppError("validation", "没有选择要复制的列");
      }
      const source = ctx.structureOf(request.sourceConnectionId, request.sourceTable);
      const target = ctx.structureOf(request.targetConnectionId, request.targetTable);
      if (source.kind !== "table") throw new AppError("validation", "只能从普通表复制数据");
      if (target.kind !== "table") throw new AppError("validation", "只能往普通表里写入数据");
      const rows = ctx.rowsOf(request.sourceConnectionId, request.sourceTable);
      if (rows.length === 0) throw new AppError("validation", "源表里没有数据可以复制");

      const seenTarget = new Set<string>();
      const pairs = request.mapping.map((spec) => {
        const srcIdx = source.columns.findIndex((c) => c.name === spec.sourceName);
        if (srcIdx < 0) throw new AppError("validation", `「${spec.sourceName}」不是源表的列`);
        const tgtCol = target.columns.find((c) => c.name === spec.targetName);
        if (!tgtCol) throw new AppError("validation", `「${spec.targetName}」不是目标表的列`);
        if (tgtCol.generated) {
          throw new AppError("validation", `「${spec.targetName}」是生成列，不能直接写入`);
        }
        if (seenTarget.has(tgtCol.name)) {
          throw new AppError("validation", `目标列「${tgtCol.name}」被重复映射`);
        }
        seenTarget.add(tgtCol.name);
        return {
          srcIdx,
          targetName: spec.targetName,
          targetKind: cellKindForType(targetDialect, tgtCol.declaredType),
          targetDeclaredType: tgtCol.declaredType,
        };
      });

      const inserts = rows.map((row) => ({
        values: pairs.map((pair) => ({
          column: pair.targetName,
          value: adaptPreviewCell(
            row[pair.srcIdx] ?? { kind: "null" },
            targetDialect,
            pair.targetKind,
            pair.targetDeclaredType,
          ),
        })),
      }));
      return ctx.proposeData(
        request.targetConnectionId,
        {
          table: request.targetTable,
          updates: [],
          inserts,
          deletes: [],
        },
        "copy",
        request.mode === "replace",
      );
    },
  };
}
