import { useEffect, useMemo, useRef, useState } from "react";
import {
  Check,
  Copy,
  FolderOpen,
  HardDriveDownload,
  LoaderCircle,
  ShieldCheck,
  Terminal,
} from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Modal } from "@/components/ui/Modal";
import { Input, Select } from "@/components/ui/controls";
import { Field } from "@/components/ui/form";
import { formatBytes } from "@/features/safety/labels";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type {
  BackupContent,
  BackupEngine,
  BackupEnvironment,
  BackupFormat,
  BackupPreview,
  BackupReport,
  BackupRequest,
} from "@/lib/types";
import { toast } from "@/stores/toast";

const ENGINE_LABEL: Record<BackupEngine, string> = {
  sqlite_builtin: "内置在线热备（.db，无需外部工具）",
  sqlite_cli: "sqlite3 命令行导出（.sql）",
  pg_dump: "pg_dump（PostgreSQL 官方工具）",
  mysqldump: "mysqldump（MySQL 官方工具）",
  mariadb_dump: "mariadb-dump（MariaDB 官方工具）",
};

const ENGINE_BIN_NAME: Record<BackupEngine, string> = {
  sqlite_builtin: "",
  sqlite_cli: "sqlite3",
  pg_dump: "pg_dump",
  mysqldump: "mysqldump",
  mariadb_dump: "mariadb-dump",
};

function defaultFormatFor(engine: BackupEngine): BackupFormat {
  if (engine === "sqlite_builtin") return "sqlite_db";
  return "sql";
}

function extensionFor(format: BackupFormat): string {
  if (format === "sqlite_db") return "db";
  if (format === "pg_custom") return "dump";
  return "sql";
}

function replaceExtension(fileName: string, nextExt: string): string {
  const slash = Math.max(fileName.lastIndexOf("/"), fileName.lastIndexOf("\\"));
  const dot = fileName.lastIndexOf(".");
  if (dot > slash + 1) return `${fileName.slice(0, dot)}.${nextExt}`;
  return `${fileName}.${nextExt}`;
}

/**
 * 外部备份入口对话框（只读导出，不向数据库写入）。
 *
 * SQLite 支持内置在线热备（VACUUM INTO）与外部 sqlite3 .dump；
 * PostgreSQL 支持 pg_dump（纯 SQL 与自定义归档）；MySQL / MariaDB 支持 mysqldump / mariadb-dump。
 * 所有密码只经 Rust 子进程环境变量或 0600 临时凭据文件传递，绝不进入命令行预览或日志。
 */
export function BackupDialog({
  connectionId,
  onClose,
}: {
  connectionId: string;
  onClose: () => void;
}) {
  const [env, setEnv] = useState<BackupEnvironment | null>(null);
  const [loadingEnv, setLoadingEnv] = useState(true);
  const [envError, setEnvError] = useState<string | null>(null);

  const [engine, setEngine] = useState<BackupEngine>("sqlite_builtin");
  const [binaryPath, setBinaryPath] = useState("");
  const [format, setFormat] = useState<BackupFormat>("sqlite_db");
  const [content, setContent] = useState<BackupContent>("both");
  const [database, setDatabase] = useState("");
  const [scopeMode, setScopeMode] = useState<"all" | "schemas" | "tables">("all");
  const [selectedSchemas, setSelectedSchemas] = useState<string[]>([]);
  const [selectedTables, setSelectedTables] = useState<string[]>([]);
  const [noOwner, setNoOwner] = useState(true);
  const [singleTransaction, setSingleTransaction] = useState(true);
  const [includeRoutines, setIncludeRoutines] = useState(true);
  const [timeoutSecs, setTimeoutSecs] = useState("300");
  const [outputPath, setOutputPath] = useState("");
  const [overwrite, setOverwrite] = useState(false);

  const [preview, setPreview] = useState<BackupPreview | null>(null);
  const [previewing, setPreviewing] = useState(false);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [running, setRunning] = useState(false);
  const [runError, setRunError] = useState<string | null>(null);
  const [report, setReport] = useState<BackupReport | null>(null);
  const [copied, setCopied] = useState(false);

  const mountedRef = useRef(true);
  const previewReqRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // 1. 打开时只读探测环境与可用工具（不碰钥匙串）
  useEffect(() => {
    let active = true;
    previewReqRef.current += 1;
    setEnv(null);
    setPreview(null);
    setPreviewError(null);
    setRunError(null);
    setReport(null);
    setLoadingEnv(true);
    setEnvError(null);
    void ipc
      .backupInspect(connectionId)
      .then((res) => {
        if (!active || !mountedRef.current) return;
        setEnv(res);
        setEngine(res.recommendedEngine);
        setFormat(defaultFormatFor(res.recommendedEngine));
        const defaultDb =
          res.databaseName &&
          (res.availableDatabases.length === 0 || res.availableDatabases.includes(res.databaseName))
            ? res.databaseName
            : (res.availableDatabases[0] ?? "");
        setDatabase(defaultDb);
        setContent("both");
        setScopeMode("all");
        setSelectedSchemas([]);
        setSelectedTables([]);
        setBinaryPath("");
        setOutputPath("");
        setOverwrite(false);
        setReport(null);
      })
      .catch((err) => {
        if (!active || !mountedRef.current) return;
        setEnvError(errorMessage(err));
      })
      .finally(() => {
        if (active && mountedRef.current) setLoadingEnv(false);
      });
    return () => {
      active = false;
    };
  }, [connectionId]);

  const engineOptions = useMemo<BackupEngine[]>(() => {
    if (!env) return [];
    if (env.dialect === "sqlite") return ["sqlite_builtin", "sqlite_cli"];
    if (env.dialect === "postgres") return ["pg_dump"];
    return ["mysqldump", "mariadb_dump"];
  }, [env]);

  const detectedForEngine = useMemo(
    () => env?.detectedTools.find((t) => t.engine === engine) ?? null,
    [env, engine],
  );

  // MySQL 切库时只展示该库下的表
  const tablesForScope = useMemo(() => {
    if (!env) return [];
    if (env.dialect !== "mysql" || !database.trim()) return env.availableTables;
    const prefix = `${database.trim().toLowerCase()}.`;
    return env.availableTables.filter((t) => t.toLowerCase().startsWith(prefix));
  }, [env, database]);

  const scopeHint = useMemo(() => {
    if (!env || env.dialect === "sqlite") return null;
    if (env.dialect === "postgres" && scopeMode === "schemas" && selectedSchemas.length === 0) {
      return "请至少勾选一个模式，或切回「整个数据库」";
    }
    if (scopeMode === "tables" && selectedTables.length === 0) {
      return "请至少勾选一张表，或切回「整个数据库」";
    }
    return null;
  }, [env, scopeMode, selectedSchemas.length, selectedTables.length]);

  const trimmedTimeout = timeoutSecs.trim();
  const parsedTimeout = /^\d+$/.test(trimmedTimeout) ? Number(trimmedTimeout) : Number.NaN;
  const timeoutValid =
    trimmedTimeout === "" ||
    (Number.isSafeInteger(parsedTimeout) && parsedTimeout >= 10 && parsedTimeout <= 3600);
  const timeoutError = timeoutValid ? null : "超时时间必须在 10 到 3600 秒之间";
  const effectiveTimeout = trimmedTimeout === "" ? 300 : parsedTimeout;

  const buildRequest = (): BackupRequest => ({
    connectionId,
    engine,
    binaryPath: engine === "sqlite_builtin" ? null : binaryPath.trim() || null,
    format,
    content: env?.dialect === "sqlite" ? "both" : content,
    database: env?.dialect === "sqlite" ? null : database.trim() || null,
    schemas: env?.dialect === "postgres" && scopeMode === "schemas" ? selectedSchemas : [],
    tables: env?.dialect !== "sqlite" && scopeMode === "tables" ? selectedTables : [],
    noOwner,
    singleTransaction,
    includeRoutines,
    outputPath: outputPath.trim(),
    overwrite,
    timeoutSecs: effectiveTimeout,
  });

  // 2. 选项变化时防抖刷新命令预览（只读，不碰钥匙串）
  useEffect(() => {
    if (!env || loadingEnv) return;
    const reqId = ++previewReqRef.current;
    if (scopeHint || timeoutError) {
      setPreview(null);
      setPreviewError(scopeHint ?? timeoutError);
      setPreviewing(false);
      return;
    }
    setPreviewing(true);
    setPreviewError(null);
    const timer = window.setTimeout(() => {
      const req: BackupRequest = {
        connectionId,
        engine,
        binaryPath: engine === "sqlite_builtin" ? null : binaryPath.trim() || null,
        format,
        content: env.dialect === "sqlite" ? "both" : content,
        database: env.dialect === "sqlite" ? null : database.trim() || null,
        schemas: env.dialect === "postgres" && scopeMode === "schemas" ? selectedSchemas : [],
        tables: env.dialect !== "sqlite" && scopeMode === "tables" ? selectedTables : [],
        noOwner,
        singleTransaction,
        includeRoutines,
        outputPath: outputPath.trim(),
        overwrite,
        timeoutSecs: effectiveTimeout,
      };
      void ipc
        .backupPreview(req)
        .then((res) => {
          if (!mountedRef.current || previewReqRef.current !== reqId) return;
          setPreview(res);
          setPreviewError(null);
        })
        .catch((err) => {
          if (!mountedRef.current || previewReqRef.current !== reqId) return;
          setPreview(null);
          setPreviewError(errorMessage(err));
        })
        .finally(() => {
          if (mountedRef.current && previewReqRef.current === reqId) setPreviewing(false);
        });
    }, 180);
    return () => window.clearTimeout(timer);
  }, [
    env,
    loadingEnv,
    connectionId,
    engine,
    binaryPath,
    format,
    content,
    database,
    scopeMode,
    selectedSchemas,
    selectedTables,
    noOwner,
    singleTransaction,
    includeRoutines,
    outputPath,
    overwrite,
    effectiveTimeout,
    scopeHint,
    timeoutError,
  ]);

  const handleEngineChange = (next: BackupEngine) => {
    setEngine(next);
    const nextFmt = defaultFormatFor(next);
    setFormat(nextFmt);
    setBinaryPath("");
    setReport(null);
    setRunError(null);
    if (outputPath.trim()) {
      setOutputPath(replaceExtension(outputPath.trim(), extensionFor(nextFmt)));
      setOverwrite(false);
    }
  };

  const handleFormatChange = (next: BackupFormat) => {
    setFormat(next);
    setReport(null);
    setRunError(null);
    if (outputPath.trim()) {
      setOutputPath(replaceExtension(outputPath.trim(), extensionFor(next)));
      setOverwrite(false);
    }
  };

  const pickOutput = async () => {
    if (!env) return;
    const ext = extensionFor(format);
    const baseName = replaceExtension(env.defaultFileName, ext);
    try {
      const picked = await ipc.pickBackupFile(baseName, [ext]);
      if (!picked || !mountedRef.current) return;
      setOutputPath(picked.path);
      setOverwrite(picked.overwrite);
      setRunError(null);
      setReport(null);
    } catch (err) {
      if (mountedRef.current) setRunError(errorMessage(err));
    }
  };

  const pickBinary = async () => {
    try {
      const picked = await ipc.pickBackupBinary(ENGINE_BIN_NAME[engine]);
      if (!picked || !mountedRef.current) return;
      setBinaryPath(picked);
      setRunError(null);
    } catch (err) {
      if (mountedRef.current) setRunError(errorMessage(err));
    }
  };

  const copyCommand = async () => {
    if (!preview?.commandPreview) return;
    try {
      await navigator.clipboard.writeText(preview.commandPreview);
      setCopied(true);
      window.setTimeout(() => {
        if (mountedRef.current) setCopied(false);
      }, 1500);
    } catch {
      toast("复制命令失败，请手动选中复制", "error");
    }
  };

  const toggleItem = (list: string[], item: string, setter: (next: string[]) => void) => {
    setter(list.includes(item) ? list.filter((x) => x !== item) : [...list, item]);
  };

  const runBackup = async () => {
    if (
      !env ||
      !preview ||
      !preview.toolAvailable ||
      Boolean(scopeHint) ||
      !timeoutValid ||
      running ||
      previewing
    ) {
      return;
    }
    if (!outputPath.trim()) {
      setRunError("请先选择备份文件的保存位置");
      return;
    }
    setRunning(true);
    setRunError(null);
    setReport(null);
    try {
      const res = await ipc.backupRun(buildRequest());
      if (!mountedRef.current) return;
      setReport(res);
      toast(`备份完成：${formatBytes(res.bytes)}`, "info");
    } catch (err) {
      if (mountedRef.current) setRunError(errorMessage(err));
    } finally {
      if (mountedRef.current) setRunning(false);
    }
  };

  const canRun =
    Boolean(env) &&
    Boolean(preview) &&
    Boolean(preview?.toolAvailable) &&
    Boolean(outputPath.trim()) &&
    !scopeHint &&
    timeoutValid &&
    !previewing &&
    !previewError &&
    !running;

  return (
    <Modal
      title={
        <span className="flex items-center gap-2">
          <HardDriveDownload className="h-4 w-4 text-brand dark:text-blue-400" aria-hidden />
          <span>外部备份</span>
          {env && (
            <span className="rounded bg-neutral-500/10 px-1.5 py-0.5 text-[11px] leading-4 font-normal text-neutral-700 dark:text-neutral-300">
              {env.connectionName}
            </span>
          )}
        </span>
      }
      onClose={() => {
        if (!running) onClose();
      }}
      width="max-w-2xl"
      footer={
        <>
          <Button onClick={onClose} disabled={running}>
            {report ? "完成" : "取消"}
          </Button>
          <Button
            variant="primary"
            onClick={() => void runBackup()}
            disabled={!canRun}
            data-backup-run
          >
            {running ? (
              <>
                <LoaderCircle className="h-3.5 w-3.5 animate-spin" aria-hidden />
                <span>备份中…</span>
              </>
            ) : (
              <span>开始备份</span>
            )}
          </Button>
        </>
      }
    >
      {loadingEnv && (
        <div className="flex items-center gap-2 py-8 text-xs text-neutral-500">
          <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />
          <span>正在探测数据库环境与本地备份工具…</span>
        </div>
      )}

      {envError && <Alert tone="error">{envError}</Alert>}

      {env && !loadingEnv && (
        <div className="flex flex-col gap-4">
          {/* 只读安全边界提示 */}
          <div className="flex items-start gap-2 rounded-lg border border-emerald-500/20 bg-emerald-500/5 px-3 py-2 text-xs text-emerald-900 dark:text-emerald-200">
            <ShieldCheck className="mt-0.5 h-4 w-4 shrink-0 text-emerald-600 dark:text-emerald-400" />
            <div className="space-y-0.5">
              <p className="font-medium">只读导出到本地文件，不会修改数据库</p>
              <p className="text-[11px] opacity-85">
                只读与可写连接均可执行。恢复备份请使用官方命令行（psql / pg_restore / mysql /
                sqlite3）在目标环境核对后执行，应用内不直接代跑外部恢复以免绕过安全闸门。
              </p>
            </div>
          </div>

          {/* 备份工具与可执行路径 */}
          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <Field label="备份工具">
              <Select
                value={engine}
                onChange={(e) => handleEngineChange(e.target.value as BackupEngine)}
                disabled={running || engineOptions.length <= 1}
                wrapperClassName="w-full"
                className="w-full"
                data-backup-engine
              >
                {engineOptions.map((opt) => (
                  <option key={opt} value={opt}>
                    {ENGINE_LABEL[opt]}
                  </option>
                ))}
              </Select>
            </Field>

            <Field label="导出格式">
              <Select
                value={format}
                onChange={(e) => handleFormatChange(e.target.value as BackupFormat)}
                disabled={running || env.dialect !== "postgres"}
                wrapperClassName="w-full"
                className="w-full"
                data-backup-format
              >
                {engine === "sqlite_builtin" && (
                  <option value="sqlite_db">SQLite 数据库文件（.db）</option>
                )}
                {engine !== "sqlite_builtin" && <option value="sql">SQL 脚本（.sql）</option>}
                {engine === "pg_dump" && (
                  <option value="pg_custom">PostgreSQL 自定义压缩归档（.dump）</option>
                )}
              </Select>
            </Field>
          </div>

          {/* 外部工具探测状态与自定义路径 */}
          {engine !== "sqlite_builtin" && (
            <div className="rounded-lg border border-neutral-200 bg-neutral-50/70 p-3 dark:border-neutral-800 dark:bg-neutral-900/50">
              <div className="mb-2 flex items-center justify-between gap-2 text-xs">
                <span className="font-medium text-neutral-700 dark:text-neutral-300">
                  工具路径（{ENGINE_BIN_NAME[engine]}）
                </span>
                {preview?.toolAvailable ? (
                  <span
                    className="rounded bg-emerald-500/15 px-1.5 py-0.5 text-[11px] leading-4 font-medium text-emerald-700 dark:text-emerald-300"
                    data-backup-tool-status="available"
                  >
                    已就绪
                  </span>
                ) : (
                  <span
                    className="rounded bg-amber-500/15 px-1.5 py-0.5 text-[11px] leading-4 font-medium text-amber-700 dark:text-amber-300"
                    data-backup-tool-status="missing"
                  >
                    未检测到
                  </span>
                )}
              </div>
              <div className="flex items-center gap-2">
                <Input
                  value={binaryPath}
                  onChange={(e) => setBinaryPath(e.target.value)}
                  placeholder={
                    detectedForEngine
                      ? `自动检测：${detectedForEngine.path}`
                      : `留空自动检测，或点击右侧选择 ${ENGINE_BIN_NAME[engine]} 绝对路径`
                  }
                  disabled={running}
                  className="font-mono text-xs"
                  data-backup-binary-path
                />
                <Button onClick={() => void pickBinary()} disabled={running}>
                  <FolderOpen className="h-3.5 w-3.5" aria-hidden />
                  <span>选择程序…</span>
                </Button>
              </div>
              {detectedForEngine?.version && !binaryPath.trim() && (
                <p className="mt-1.5 text-[11px] text-neutral-500">
                  已检测到：{detectedForEngine.version}
                </p>
              )}
              {!preview?.toolAvailable && (
                <p className="mt-2 text-[11px] leading-relaxed text-amber-700 dark:text-amber-300">
                  {env.installHint ??
                    `未在系统 PATH 或常用目录检测到 ${ENGINE_BIN_NAME[engine]}，请先安装或点击上方「选择程序…」指定可执行路径。`}
                </p>
              )}
            </div>
          )}

          {/* 服务型数据库的库名、内容与过滤范围 */}
          {env.dialect !== "sqlite" && (
            <div className="flex flex-col gap-3 rounded-lg border border-neutral-200 p-3 dark:border-neutral-800">
              <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                <Field label={env.dialect === "postgres" ? "目标数据库" : "要备份的数据库"}>
                  {env.availableDatabases.length > 0 ? (
                    <Select
                      value={database}
                      onChange={(e) => {
                        setDatabase(e.target.value);
                        setSelectedTables([]);
                        if (env.dialect === "mysql") setScopeMode("all");
                      }}
                      disabled={running}
                      wrapperClassName="w-full"
                      className="w-full"
                      data-backup-database
                    >
                      {env.availableDatabases.map((db) => (
                        <option key={db} value={db}>
                          {db}
                        </option>
                      ))}
                    </Select>
                  ) : (
                    <Input
                      value={database}
                      onChange={(e) => setDatabase(e.target.value)}
                      placeholder="输入要备份的数据库名"
                      disabled={running}
                      className="w-full"
                      data-backup-database
                    />
                  )}
                </Field>

                <Field label="导出内容">
                  <Select
                    value={content}
                    onChange={(e) => setContent(e.target.value as BackupContent)}
                    disabled={running}
                    wrapperClassName="w-full"
                    className="w-full"
                    data-backup-content
                  >
                    <option value="both">结构与数据</option>
                    <option value="schema_only">仅结构（不含行数据）</option>
                    <option value="data_only">仅数据（不含建表语句）</option>
                  </Select>
                </Field>
              </div>

              <div className="flex flex-wrap items-center gap-4 text-xs">
                <span className="text-neutral-500">备份范围：</span>
                <label className="flex items-center gap-1.5">
                  <input
                    type="radio"
                    name="backup-scope"
                    checked={scopeMode === "all"}
                    onChange={() => setScopeMode("all")}
                    disabled={running}
                  />
                  <span>整个数据库</span>
                </label>
                {env.dialect === "postgres" && env.availableSchemas.length > 0 && (
                  <label className="flex items-center gap-1.5">
                    <input
                      type="radio"
                      name="backup-scope"
                      checked={scopeMode === "schemas"}
                      onChange={() => setScopeMode("schemas")}
                      disabled={running}
                    />
                    <span>指定模式（{selectedSchemas.length}）</span>
                  </label>
                )}
                {tablesForScope.length > 0 && (
                  <label className="flex items-center gap-1.5">
                    <input
                      type="radio"
                      name="backup-scope"
                      checked={scopeMode === "tables"}
                      onChange={() => setScopeMode("tables")}
                      disabled={running}
                    />
                    <span>指定表（{selectedTables.length}）</span>
                  </label>
                )}
              </div>

              {scopeMode === "schemas" && env.dialect === "postgres" && (
                <div className="max-h-28 overflow-y-auto rounded border border-neutral-200 p-2 dark:border-neutral-800">
                  <div className="flex flex-wrap gap-2">
                    {env.availableSchemas.map((schema) => (
                      <label key={schema} className="flex items-center gap-1.5 text-xs">
                        <input
                          type="checkbox"
                          className="h-3.5 w-3.5 accent-brand"
                          checked={selectedSchemas.includes(schema)}
                          onChange={() => toggleItem(selectedSchemas, schema, setSelectedSchemas)}
                          disabled={running}
                        />
                        <span className="font-mono">{schema}</span>
                      </label>
                    ))}
                  </div>
                </div>
              )}

              {scopeMode === "tables" && (
                <div className="max-h-32 overflow-y-auto rounded border border-neutral-200 p-2 dark:border-neutral-800">
                  <div className="grid grid-cols-2 gap-1.5">
                    {tablesForScope.map((table) => (
                      <label key={table} className="flex items-center gap-1.5 truncate text-xs">
                        <input
                          type="checkbox"
                          className="h-3.5 w-3.5 accent-brand"
                          checked={selectedTables.includes(table)}
                          onChange={() => toggleItem(selectedTables, table, setSelectedTables)}
                          disabled={running}
                        />
                        <span className="truncate font-mono" title={table}>
                          {table}
                        </span>
                      </label>
                    ))}
                  </div>
                </div>
              )}

              {scopeHint && (
                <p
                  className="text-[11px] text-amber-700 dark:text-amber-300"
                  data-backup-scope-hint
                >
                  {scopeHint}
                </p>
              )}

              {/* 方言专项选项 */}
              <div className="flex flex-wrap items-center gap-4 pt-1 text-xs">
                {env.dialect === "postgres" && (
                  <label className="flex items-center gap-1.5">
                    <input
                      type="checkbox"
                      className="h-3.5 w-3.5 accent-brand"
                      checked={noOwner}
                      onChange={(e) => setNoOwner(e.target.checked)}
                      disabled={running}
                    />
                    <span>忽略对象归属与权限（--no-owner --no-privileges）</span>
                  </label>
                )}
                {env.dialect === "mysql" && (
                  <>
                    <label className="flex items-center gap-1.5">
                      <input
                        type="checkbox"
                        className="h-3.5 w-3.5 accent-brand"
                        checked={singleTransaction}
                        onChange={(e) => setSingleTransaction(e.target.checked)}
                        disabled={running || content === "schema_only"}
                      />
                      <span>单事务一致性快照（--single-transaction）</span>
                    </label>
                    <label className="flex items-center gap-1.5">
                      <input
                        type="checkbox"
                        className="h-3.5 w-3.5 accent-brand"
                        checked={includeRoutines}
                        onChange={(e) => setIncludeRoutines(e.target.checked)}
                        disabled={running || content === "data_only" || scopeMode === "tables"}
                      />
                      <span>包含函数 / 过程与触发器</span>
                    </label>
                  </>
                )}
              </div>
            </div>
          )}

          {/* 保存位置与超时 */}
          <div className="grid grid-cols-1 gap-3 sm:grid-cols-[1fr_120px]">
            <Field label="保存位置">
              <div className="flex items-center gap-2">
                <Input
                  value={outputPath}
                  onChange={(e) => {
                    setOutputPath(e.target.value);
                    setOverwrite(false);
                    setReport(null);
                  }}
                  placeholder={`点击右侧选择保存位置（默认 ${replaceExtension(env.defaultFileName, extensionFor(format))}）`}
                  disabled={running}
                  className="font-mono text-xs"
                  data-backup-output-path
                />
                <Button onClick={() => void pickOutput()} disabled={running} data-backup-pick-file>
                  <FolderOpen className="h-3.5 w-3.5" aria-hidden />
                  <span>选择位置…</span>
                </Button>
              </div>
            </Field>

            <Field label="超时（秒）">
              <Input
                type="number"
                min={10}
                max={3600}
                value={timeoutSecs}
                onChange={(e) => setTimeoutSecs(e.target.value)}
                disabled={running}
                className="tabular-nums"
                data-backup-timeout
              />
              {timeoutError && (
                <p
                  className="mt-1 text-[11px] text-red-600 dark:text-red-400"
                  data-backup-timeout-error
                >
                  {timeoutError}
                </p>
              )}
            </Field>
          </div>

          {/* 透明命令预览 */}
          <div className="rounded-lg border border-neutral-200 bg-neutral-50/70 p-3 dark:border-neutral-800 dark:bg-neutral-950/60">
            <div className="mb-1.5 flex items-center justify-between gap-2">
              <span className="flex items-center gap-1.5 text-xs font-medium text-neutral-700 dark:text-neutral-300">
                <Terminal className="h-3.5 w-3.5" aria-hidden />
                <span>命令预览</span>
              </span>
              <Button
                onClick={() => void copyCommand()}
                disabled={!preview?.commandPreview}
                className="h-6 px-2 text-[11px]"
                data-backup-copy-cmd
              >
                {copied ? (
                  <>
                    <Check className="h-3 w-3 text-emerald-600" aria-hidden />
                    <span>已复制</span>
                  </>
                ) : (
                  <>
                    <Copy className="h-3 w-3" aria-hidden />
                    <span>复制命令</span>
                  </>
                )}
              </Button>
            </div>
            {previewError ? (
              <p className="text-xs text-red-600 dark:text-red-400">{previewError}</p>
            ) : (
              <pre
                className="max-h-28 overflow-x-auto rounded bg-neutral-900 px-2.5 py-2 font-mono text-[11px] leading-relaxed whitespace-pre-wrap text-neutral-100"
                data-backup-command-preview
              >
                {preview?.commandPreview ?? "正在生成命令预览…"}
              </pre>
            )}
            {preview?.secretNote && (
              <p className="mt-1.5 text-[11px] text-neutral-500">{preview.secretNote}</p>
            )}
          </div>

          {/* 警告列表 */}
          {[...env.warnings, ...(preview?.warnings ?? [])].length > 0 && (
            <Alert tone="warning">
              <ul className="list-disc space-y-1 pl-4 text-xs">
                {[...new Set([...env.warnings, ...(preview?.warnings ?? [])])].map((w) => (
                  <li key={w}>{w}</li>
                ))}
              </ul>
            </Alert>
          )}

          {runError && <Alert tone="error">{runError}</Alert>}

          {report && (
            <Alert tone="info">
              <div className="space-y-1 text-xs" data-backup-report>
                <p className="font-medium">
                  备份完成：共 {formatBytes(report.bytes)}，耗时{" "}
                  {(report.durationMs / 1000).toFixed(2)} 秒
                </p>
                <p className="font-mono text-[11px] break-all">{report.path}</p>
                {report.warnings.map((w) => (
                  <p key={w} className="text-[11px] opacity-85">
                    {w}
                  </p>
                ))}
              </div>
            </Alert>
          )}
        </div>
      )}
    </Modal>
  );
}
