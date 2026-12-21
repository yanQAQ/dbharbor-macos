import {
  isSqlKind,
  type BackupEngine,
  type BackupEnvironment,
  type BackupFormat,
  type BackupPreview,
  type BackupReport,
  type BackupRequest,
  type ConnectionConfig,
  type DbObject,
  type DetectedTool,
  type ExportTarget,
  type SchemaDialect,
} from "./types";
import type { IpcApi } from "./ipc";
import { AppError } from "./error";
import { isSystemSchema } from "./mockCopy";

/**
 * 外部备份入口的浏览器预览替身（与 Rust `src-tauri/src/backup.rs` 同口径，
 * 由 `scripts/check-mock-parity.mjs` 拿后端钉住的样例逐字对账）。
 */

const MIN_TIMEOUT_SECS = 10;
const MAX_TIMEOUT_SECS = 3600;
const MAX_FILTER_ITEMS = 200;

const hasControl = (text: string): boolean => {
  for (let i = 0; i < text.length; i++) {
    const code = text.charCodeAt(i);
    if (code < 0x20 || code === 0x7f) return true;
  }
  return false;
};

export function shellQuote(arg: string): string {
  if (arg && /^[A-Za-z0-9/._:=@+-]+$/.test(arg)) return arg;
  return `'${arg.replaceAll("'", "'\"'\"'")}'`;
}

function checkCliName(what: string, raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) throw new AppError("validation", `${what}不能为空`);
  if ([...trimmed].length > 255) {
    throw new AppError("validation", `${what}不能超过 255 个字符`);
  }
  if (hasControl(trimmed)) {
    throw new AppError("validation", `${what}不能包含换行或控制字符`);
  }
  if (trimmed.startsWith("-")) {
    throw new AppError("validation", `${what}「${trimmed}」不能以短横线（-）开头`);
  }
  return trimmed;
}

function quotePgDumpIdent(ident: string): string {
  return `"${ident.replaceAll('"', '""')}"`;
}

function validateAndQuotePgTable(table: string): string {
  const dot = table.indexOf(".");
  if (dot >= 0) {
    const schema = table.slice(0, dot);
    const name = table.slice(dot + 1);
    if (!schema || !name) {
      throw new AppError("validation", `表名「${table}」格式不完整（缺少模式名或表名）`);
    }
    if (isSystemSchema("postgres", schema)) {
      throw new AppError("validation", `不支持备份系统模式「${schema}」中的表`);
    }
    return `${quotePgDumpIdent(schema)}.${quotePgDumpIdent(name)}`;
  }
  return quotePgDumpIdent(table);
}

function sqlStringLiteral(text: string): string {
  return `'${text.replaceAll("'", "''")}'`;
}

function hostWithoutBrackets(host: string): string {
  const trimmed = host.trim();
  return trimmed.startsWith("[") && trimmed.endsWith("]") ? trimmed.slice(1, -1) : trimmed;
}

export function defaultBackupFileName(base: string, ext: string): string {
  const cleaned = base
    .trim()
    .replace(/\.(db|sqlite|sqlite3)$/i, "")
    .replace(/[^A-Za-z0-9._\-\u0080-\uFFFF]/g, "_")
    .slice(0, 64);
  const stem = !cleaned || cleaned.startsWith(".") ? "backup" : cleaned;
  const now = new Date();
  const y = now.getFullYear();
  const m = String(now.getMonth() + 1).padStart(2, "0");
  const d = String(now.getDate()).padStart(2, "0");
  return `${stem}-${y}${m}${d}.${ext}`;
}

export function validateBackupShape(dialect: SchemaDialect, req: BackupRequest): string {
  const timeout = req.timeoutSecs ?? 300;
  if (!Number.isInteger(timeout) || timeout < MIN_TIMEOUT_SECS || timeout > MAX_TIMEOUT_SECS) {
    throw new AppError(
      "validation",
      `超时时间必须在 ${MIN_TIMEOUT_SECS} 到 ${MAX_TIMEOUT_SECS} 秒之间`,
    );
  }
  if (req.schemas.length > MAX_FILTER_ITEMS) {
    throw new AppError("validation", `一次最多勾选 ${MAX_FILTER_ITEMS} 个模式`);
  }
  if (req.tables.length > MAX_FILTER_ITEMS) {
    throw new AppError("validation", `一次最多勾选 ${MAX_FILTER_ITEMS} 张表`);
  }
  if (dialect === "sqlite" && req.engine === "sqlite_builtin") {
    if (req.format !== "sqlite_db") {
      throw new AppError("validation", "SQLite 内置在线热备只支持导出 .db 数据库文件格式");
    }
    if (req.content !== "both") {
      throw new AppError("validation", "SQLite 内置在线热备始终备份完整数据库（含结构与数据）");
    }
    if (req.schemas.length > 0 || req.tables.length > 0) {
      throw new AppError("validation", "SQLite 内置在线热备只支持整库备份，不支持按表过滤");
    }
    if (req.binaryPath?.trim()) {
      throw new AppError("validation", "内置在线热备不需要指定外部可执行文件路径");
    }
    return "db";
  }
  if (dialect === "sqlite" && req.engine === "sqlite_cli") {
    if (req.format !== "sql") {
      throw new AppError("validation", "sqlite3 命令行导出只支持 SQL 脚本（.sql）格式");
    }
    if (req.content !== "both") {
      throw new AppError("validation", "sqlite3 .dump 始终导出完整数据库的结构与数据");
    }
    if (req.schemas.length > 0 || req.tables.length > 0) {
      throw new AppError("validation", "sqlite3 .dump 只支持整库导出，不支持按表过滤");
    }
    return "sql";
  }
  if (dialect === "postgres" && req.engine === "pg_dump") {
    if (req.format === "sqlite_db") {
      throw new AppError(
        "validation",
        "PostgreSQL 不支持 SQLite 文件格式，请选择 SQL 或自定义归档",
      );
    }
    if (req.schemas.length > 0 && req.tables.length > 0) {
      throw new AppError("validation", "请单独按模式过滤或按表过滤，不要同时勾选两项");
    }
    return req.format === "pg_custom" ? "dump" : "sql";
  }
  if (dialect === "mysql" && (req.engine === "mysqldump" || req.engine === "mariadb_dump")) {
    if (req.format !== "sql") {
      throw new AppError("validation", "MySQL / MariaDB 外部备份只支持 SQL 脚本（.sql）格式");
    }
    if (req.schemas.length > 0) {
      throw new AppError("validation", "MySQL / MariaDB 请直接选择目标数据库或表，不使用模式过滤");
    }
    return "sql";
  }
  throw new AppError("validation", "所选备份工具与当前连接的数据库类型不匹配");
}

function backupDialectOf(config: ConnectionConfig): SchemaDialect {
  if (config.kind === "mssql") {
    throw new AppError(
      "validation",
      "SQL Server 暂不支持通过外部命令行导出本地备份文件（请使用 T-SQL BACKUP DATABASE 或 sqlcmd / Azure Data Studio）",
    );
  }
  if (!isSqlKind(config.kind)) {
    throw new AppError("validation", "外部备份目前仅支持 SQLite / MySQL / PostgreSQL");
  }
  return config.kind;
}

export function buildBackupPreviewPlan(
  config: ConnectionConfig,
  activeDatabase: string | null,
  req: BackupRequest,
  resolvedBinary: string | null,
  outputDisplayPath: string,
): {
  commandPreview: string;
  secretNote: string;
  warnings: string[];
  suggestedExtension: string;
} {
  const dialect = backupDialectOf(config);
  const ext = validateBackupShape(dialect, req);
  const warnings: string[] = [];

  if (config.kind === "sqlite") {
    if (req.engine === "sqlite_builtin") {
      return {
        commandPreview: `-- 内置 SQLite 在线热备（只读打开源库）\nVACUUM INTO ${sqlStringLiteral(outputDisplayPath)};`,
        secretNote: "SQLite 本地文件备份无需密码。",
        warnings,
        suggestedExtension: ext,
      };
    }
    const bin = resolvedBinary ?? "sqlite3";
    return {
      commandPreview: `${shellQuote(bin)} -readonly ${shellQuote(config.path)} .dump > ${shellQuote(outputDisplayPath)}`,
      secretNote: "SQLite 本地文件备份无需密码。",
      warnings,
      suggestedExtension: ext,
    };
  }

  if (config.kind === "postgres") {
    const rawDb =
      req.database?.trim() ||
      config.database.trim() ||
      activeDatabase?.trim() ||
      config.user.trim();
    if (!rawDb) throw new AppError("validation", "请先指定要备份的 PostgreSQL 数据库名");
    const db = checkCliName("数据库名", rawDb);
    const lowerDb = db.toLowerCase();
    if (
      db.includes("=") ||
      /\s/.test(db) ||
      lowerDb.startsWith("postgresql://") ||
      lowerDb.startsWith("postgres://")
    ) {
      throw new AppError(
        "validation",
        "PostgreSQL 数据库名不能包含等号、空白字符或连接串前缀（postgres:// / postgresql://）",
      );
    }
    const bin = resolvedBinary ?? "pg_dump";
    const args: string[] = [`--host=${hostWithoutBrackets(config.host)}`, `--port=${config.port}`];
    if (config.user.trim()) args.push(`--username=${config.user.trim()}`);
    args.push(req.format === "pg_custom" ? "--format=custom" : "--format=plain");
    if (req.content === "schema_only") args.push("--schema-only");
    if (req.content === "data_only") args.push("--data-only");
    if (req.noOwner) {
      args.push("--no-owner", "--no-privileges");
    }
    for (const schema of req.schemas) {
      const clean = checkCliName("模式名", schema);
      if (isSystemSchema("postgres", clean)) {
        throw new AppError("validation", `不支持备份系统模式「${clean}」`);
      }
      args.push(`--schema=${quotePgDumpIdent(clean)}`);
    }
    for (const table of req.tables) {
      const clean = checkCliName("表名", table);
      args.push(`--table=${validateAndQuotePgTable(clean)}`);
    }
    args.push(`--dbname=${db}`);
    args.push(`--file=${outputDisplayPath}`);

    const pgSslMode =
      config.ssl.mode === "disabled"
        ? "disable"
        : config.ssl.mode === "preferred"
          ? "prefer"
          : "verify-full";
    const envPrefix = [`PGSSLMODE=${pgSslMode}`];
    if (config.ssl.mode === "custom_ca" && config.ssl.caFile) {
      envPrefix.push(`PGSSLROOTCERT=${shellQuote(config.ssl.caFile)}`);
    }
    if (config.ssh) {
      warnings.push(
        "该连接启用了 SSH 隧道：执行备份时应用会自动建立临时本地隧道并通过 PGHOSTADDR 转发，保留远端主机名用于 TLS 校验",
      );
    }
    return {
      commandPreview: `${envPrefix.join(" ")} ${[shellQuote(bin), ...args.map(shellQuote)].join(" ")}`,
      secretNote: "数据库密码仅通过子进程环境变量 PGPASSWORD 传递，不进入命令行参数、预览或日志。",
      warnings,
      suggestedExtension: ext,
    };
  }

  // MySQL / MariaDB
  const rawDb = req.database?.trim() || config.database.trim() || activeDatabase?.trim();
  if (!rawDb) throw new AppError("validation", "请先选择要备份的 MySQL / MariaDB 数据库");
  const db = checkCliName("数据库名", rawDb);
  if (isSystemSchema("mysql", db)) {
    throw new AppError("validation", `不支持直接备份系统库「${db}」`);
  }
  const binBase = resolvedBinary?.split("/").at(-1)?.toLowerCase() ?? "";
  const mariadb = req.engine === "mariadb_dump" || binBase.includes("mariadb");
  const bin = resolvedBinary ?? (req.engine === "mariadb_dump" ? "mariadb-dump" : "mysqldump");
  const args: string[] = [
    "--protocol=TCP",
    `--host=${hostWithoutBrackets(config.host)}`,
    `--port=${config.port}`,
  ];
  if (config.user.trim()) args.push(`--user=${config.user.trim()}`);
  args.push("--default-character-set=utf8mb4", "--hex-blob");
  if (req.singleTransaction && req.content !== "schema_only") {
    args.push("--single-transaction");
  }
  if (req.content === "schema_only") args.push("--no-data");
  if (req.content === "data_only") args.push("--no-create-info");
  if (req.includeRoutines && req.content !== "data_only" && req.tables.length === 0) {
    args.push("--routines", "--triggers");
  }
  if (mariadb) {
    if (config.ssl.mode === "disabled") args.push("--skip-ssl");
    else if (config.ssl.mode === "preferred") args.push("--ssl", "--ssl-verify-server-cert=0");
    else {
      args.push("--ssl", "--ssl-verify-server-cert");
      if (config.ssl.mode === "custom_ca" && config.ssl.caFile) {
        args.push(`--ssl-ca=${config.ssl.caFile}`);
      }
    }
  } else {
    if (config.ssl.mode === "disabled") args.push("--ssl-mode=DISABLED");
    else if (config.ssl.mode === "preferred") args.push("--ssl-mode=PREFERRED");
    else {
      args.push("--ssl-mode=VERIFY_IDENTITY");
      if (config.ssl.mode === "custom_ca" && config.ssl.caFile) {
        args.push(`--ssl-ca=${config.ssl.caFile}`);
      }
    }
  }
  if (config.ssh) {
    if (config.ssl.mode === "required" || config.ssl.mode === "custom_ca") {
      warnings.push(
        "该连接同时启用了 SSH 隧道与严格 TLS 主机名校验：mysqldump / mariadb-dump 经本机 127.0.0.1 转发时无法单独指定 TLS 主机名，可能触发证书主机名不匹配（不会自动降级校验）",
      );
    } else {
      warnings.push("该连接启用了 SSH 隧道：执行备份时应用会自动建立临时本地隧道供备份工具连接");
    }
  }
  const tableNames = req.tables.map((rawTable) => {
    const clean = checkCliName("表名", rawTable);
    const dot = clean.indexOf(".");
    if (dot >= 0) {
      const prefix = clean.slice(0, dot);
      const name = clean.slice(dot + 1);
      if (prefix.toLowerCase() !== db.toLowerCase()) {
        throw new AppError(
          "validation",
          `表「${clean}」不属于当前备份数据库「${db}」，MySQL 一次只能备份单个数据库里的表`,
        );
      }
      return checkCliName("表名", name);
    }
    return clean;
  });
  args.push(`--result-file=${outputDisplayPath}`);
  const previewParts = [
    shellQuote(bin),
    ...args.map(shellQuote),
    "--",
    shellQuote(db),
    ...tableNames.map(shellQuote),
  ];
  return {
    commandPreview: previewParts.join(" "),
    secretNote:
      "数据库密码通过本机临时目录中的 0600 私有凭据文件（--defaults-file，隔离 ~/.my.cnf）或子进程环境变量传递，结束时立即清零删除，不进入命令行参数、预览或日志。",
    warnings,
    suggestedExtension: ext,
  };
}

export interface BackupMockContext {
  configOf: (id: string) => ConnectionConfig;
  databaseNameOf: (id: string) => string;
  objectsOf: (id: string) => DbObject[];
}

const sleep = (ms = 80) => new Promise((resolve) => setTimeout(resolve, ms));

export function createBackupMock(
  ctx: BackupMockContext,
): Pick<
  IpcApi,
  "pickBackupFile" | "pickBackupBinary" | "backupInspect" | "backupPreview" | "backupRun"
> {
  const mockTools = (dialect: SchemaDialect): DetectedTool[] => {
    if (dialect === "sqlite") {
      return [
        {
          engine: "sqlite_builtin",
          name: "内置在线热备（VACUUM INTO）",
          path: "内置",
          version: "SQLite 3.51.0",
        },
        {
          engine: "sqlite_cli",
          name: "sqlite3",
          path: "/usr/bin/sqlite3",
          version: "3.51.0 (浏览器预览)",
        },
      ];
    }
    if (dialect === "postgres") {
      return [
        {
          engine: "pg_dump",
          name: "pg_dump",
          path: "/opt/homebrew/opt/libpq/bin/pg_dump",
          version: "pg_dump (PostgreSQL) 16.4（浏览器预览）",
        },
      ];
    }
    return [
      {
        engine: "mysqldump",
        name: "mysqldump",
        path: "/opt/homebrew/opt/mysql-client/bin/mysqldump",
        version: "mysqldump Ver 8.0.40（浏览器预览）",
      },
    ];
  };

  const resolveTool = (dialect: SchemaDialect, req: BackupRequest): string | null => {
    if (req.engine === "sqlite_builtin") return null;
    if (req.binaryPath?.trim()) {
      const p = req.binaryPath.trim();
      if (hasControl(p)) throw new AppError("validation", "备份工具路径不能包含控制字符");
      if (!p.startsWith("/")) throw new AppError("validation", "备份工具路径必须是绝对路径");
      return p;
    }
    const found = mockTools(dialect).find((t) => t.engine === req.engine);
    return found?.path ?? null;
  };

  const installHintFor = (dialect: SchemaDialect): string | undefined => {
    if (dialect === "postgres") {
      return "未在系统 PATH 或常用 Homebrew 目录检测到 pg_dump。可使用 `brew install libpq`（安装后位于 /opt/homebrew/opt/libpq/bin/pg_dump）或安装 Postgres.app，再点「选择程序…」指定路径。";
    }
    if (dialect === "mysql") {
      return "未在系统 PATH 或常用 Homebrew 目录检测到 mysqldump / mariadb-dump。可使用 `brew install mysql-client`（或 `brew install mariadb`）安装后点「选择程序…」指定路径。";
    }
    return undefined;
  };

  return {
    pickBackupFile: async (fileName): Promise<ExportTarget | null> => {
      await sleep(40);
      return {
        path: `/Users/demo/Backups/${fileName.trim() || "backup.sql"}`,
        overwrite: false,
      };
    },
    pickBackupBinary: async (toolName): Promise<string | null> => {
      await sleep(40);
      const name = toolName?.trim() || "pg_dump";
      return `/opt/homebrew/bin/${name}`;
    },
    backupInspect: async (connectionId): Promise<BackupEnvironment> => {
      await sleep();
      const config = ctx.configOf(connectionId);
      const dialect = backupDialectOf(config);
      const databaseName = ctx.databaseNameOf(connectionId);
      const objects = ctx.objectsOf(connectionId);
      const tables = objects.filter((o) => o.kind === "table").map((o) => o.name);
      const schemas =
        dialect === "postgres"
          ? [...new Set(tables.map((t) => t.split(".")[0]).filter(Boolean) as string[])].sort()
          : [];
      const databases =
        dialect === "mysql"
          ? [
              ...new Set(
                [databaseName, ...tables.map((t) => t.split(".")[0])].filter(Boolean) as string[],
              ),
            ].sort()
          : dialect === "postgres" && databaseName
            ? [databaseName]
            : [];
      const detectedTools = mockTools(dialect);
      const recommendedEngine: BackupEngine =
        dialect === "sqlite" ? "sqlite_builtin" : dialect === "postgres" ? "pg_dump" : "mysqldump";
      const ext: BackupFormat extends never ? never : string = dialect === "sqlite" ? "db" : "sql";
      const warnings: string[] = [];
      if (
        config.kind === "mysql" &&
        config.ssh &&
        (config.ssl.mode === "required" || config.ssl.mode === "custom_ca")
      ) {
        warnings.push(
          "该 MySQL / MariaDB 连接同时启用了 SSH 隧道与严格 TLS 证书主机名校验：外部备份工具经本机端口转发时可能触发主机名不匹配",
        );
      }
      return {
        dialect,
        connectionName: config.name,
        databaseName,
        availableDatabases: databases,
        availableSchemas: schemas,
        availableTables: tables,
        detectedTools,
        recommendedEngine,
        defaultFileName: defaultBackupFileName(databaseName || config.name, ext),
        usesSsh: config.kind !== "sqlite" && Boolean(config.ssh),
        sslMode: config.kind === "sqlite" ? "disabled" : config.ssl.mode,
        warnings,
      };
    },
    backupPreview: async (request): Promise<BackupPreview> => {
      await sleep(30);
      const config = ctx.configOf(request.connectionId);
      const dialect = backupDialectOf(config);
      const activeDb = ctx.databaseNameOf(request.connectionId) || null;
      const ext = validateBackupShape(dialect, request);
      const resolvedBin = resolveTool(dialect, request);
      const displayOut =
        request.outputPath.trim() ||
        `/path/to/${defaultBackupFileName(activeDb || config.name, ext)}`;
      const plan = buildBackupPreviewPlan(config, activeDb, request, resolvedBin, displayOut);
      return {
        engine: request.engine,
        ...(resolvedBin ? { binaryPath: resolvedBin } : {}),
        toolAvailable: request.engine === "sqlite_builtin" || Boolean(resolvedBin),
        commandPreview: plan.commandPreview,
        secretNote: plan.secretNote,
        warnings: plan.warnings,
        suggestedExtension: plan.suggestedExtension,
      };
    },
    backupRun: async (request): Promise<BackupReport> => {
      await sleep(180);
      const config = ctx.configOf(request.connectionId);
      const dialect = backupDialectOf(config);
      const activeDb = ctx.databaseNameOf(request.connectionId) || null;
      const outPath = request.outputPath.trim();
      if (!outPath) throw new AppError("validation", "请选择备份文件的保存位置");
      if (hasControl(outPath)) {
        throw new AppError("validation", "备份文件保存位置不能包含换行或控制字符");
      }
      if (!outPath.startsWith("/")) {
        throw new AppError("validation", "备份文件保存位置必须是绝对路径");
      }
      if (outPath.endsWith("/")) {
        throw new AppError("validation", "保存位置必须是具体文件路径，不能以路径分隔符结尾");
      }
      if (config.kind === "sqlite") {
        const lowerOut = outPath.toLowerCase();
        const lowerSrc = config.path.toLowerCase();
        if (
          lowerOut === lowerSrc ||
          lowerOut === `${lowerSrc}-wal` ||
          lowerOut === `${lowerSrc}-shm` ||
          lowerOut === `${lowerSrc}-journal`
        ) {
          throw new AppError(
            "validation",
            "备份文件不能保存到源 SQLite 数据库自身（或其 WAL / SHM / Journal 文件），请换一个文件名",
          );
        }
      }
      const resolvedBin = resolveTool(dialect, request);
      if (request.engine !== "sqlite_builtin" && !resolvedBin) {
        throw new AppError("not_found", installHintFor(dialect) ?? "请先安装对应的命令行备份工具");
      }
      const plan = buildBackupPreviewPlan(config, activeDb, request, resolvedBin, outPath);
      return {
        path: outPath,
        engine: request.engine,
        format: request.format,
        bytes: 48_128,
        durationMs: 180,
        commandPreview: plan.commandPreview,
        warnings: [
          ...plan.warnings,
          "浏览器预览模式不实际写本地磁盘；在桌面应用中将通过只读连接与原子落盘写入该文件。",
        ],
      };
    },
  };
}
