import { useEffect, useState, type FormEvent } from "react";
import {
  Ban,
  FileKey,
  FilePlus2,
  FolderOpen,
  LoaderCircle,
  Network,
  Server,
  ShieldCheck,
} from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Modal } from "@/components/ui/Modal";
import { Field, FormSection as Section, SecretField } from "@/components/ui/form";
import { emptySecret, type SecretDraft } from "@/lib/secretDraft";
import { Input, Select, Toggle } from "@/components/ui/controls";
import { cn } from "@/lib/cn";
import { AppError, errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import { SafetyThresholdSection } from "@/features/settings/SafetyThresholdSection";
import {
  safetyDraftFrom,
  safetyDraftIncomplete,
  safetyOverrideOf,
  type SafetyDraft,
} from "@/features/settings/thresholds";
import {
  DEFAULT_PORT,
  type ConnectionConfig,
  type ConnectionInput,
  type ConnectionKind,
  type ConnectionSecrets,
  type SshAuth,
  type SshHop,
  type SslMode,
  type TestReport,
} from "@/lib/types";
import { EngineMark } from "./EngineMark";
import { CONNECTION_KIND_LABEL, CONNECTION_COLORS } from "./colors";
import { SSL_MODE_HINT, SSL_MODE_LABEL, needsCaFile } from "./summary";
import { useConnectionFormStore } from "@/stores/connectionForm";
import { useConnectionsStore } from "@/stores/connections";
import { toast } from "@/stores/toast";
import { refreshSession, useWorkspaceStore } from "@/stores/workspace";

type TestResult = { ok: true; report: TestReport } | { ok: false; message: string };

/** SSH 的一跳用什么认证：密码，或私钥文件（口令另算）。 */
type AuthKind = "password" | "private_key";

const AUTH_LABEL: Readonly<Record<AuthKind, string>> = {
  password: "密码",
  private_key: "私钥文件",
};

/** 一台 SSH 服务器在表单里的字段。输入框都是字符串，提交时再换算。 */
interface HopDraft {
  host: string;
  port: string;
  user: string;
  auth: AuthKind;
  keyFile: string;
  hostKey: string;
  /** 密码认证时的密码，或私钥认证时的私钥口令。 */
  password: SecretDraft;
}

const emptyHop = (): HopDraft => ({
  host: "",
  port: "22",
  user: "",
  auth: "password",
  keyFile: "",
  hostKey: "",
  password: emptySecret(),
});

interface Draft {
  id?: string;
  name: string;
  color?: string;
  favorite: boolean;
  readOnly: boolean;
  kind: ConnectionKind;
  // SQLite
  path: string;
  // MySQL / PostgreSQL / Redis / MongoDB
  host: string;
  port: string;
  user: string;
  database: string;
  authSource: string;
  password: SecretDraft;
  sslMode: SslMode;
  caFile: string;
  ssh: boolean;
  sshHop: HopDraft;
  jump: boolean;
  jumpHop: HopDraft;
}

function emptyDraft(): Draft {
  return {
    name: "",
    favorite: false,
    readOnly: false,
    kind: "sqlite",
    path: "",
    host: "",
    port: "",
    user: "",
    database: "",
    authSource: "",
    password: emptySecret(),
    sslMode: "preferred",
    caFile: "",
    ssh: false,
    sshHop: emptyHop(),
    jump: false,
    jumpHop: emptyHop(),
  };
}

const authKind = (auth: SshAuth | undefined): AuthKind =>
  auth === undefined || auth === "password" ? "password" : "private_key";

function hopDraft(hop: SshHop | undefined): HopDraft {
  if (!hop) return emptyHop();
  return {
    host: hop.host,
    port: String(hop.port),
    user: hop.user,
    auth: authKind(hop.auth),
    keyFile: hop.auth === "password" ? "" : hop.auth.private_key.file,
    hostKey: hop.hostKey,
    password: emptySecret(),
  };
}

function draftFrom(config: ConnectionConfig | null): Draft {
  const draft = emptyDraft();
  if (!config) return draft;
  Object.assign(draft, {
    id: config.id,
    name: config.name,
    color: config.color,
    favorite: config.favorite,
    readOnly: config.readOnly,
    kind: config.kind,
  });
  if (config.kind === "sqlite") {
    draft.path = config.path;
    return draft;
  }
  Object.assign(draft, {
    host: config.host,
    port: String(config.port),
    user: config.user,
    database: config.database,
    authSource: config.authSource ?? "",
    sslMode: config.ssl.mode,
    caFile: config.ssl.caFile ?? "",
    ssh: config.ssh !== undefined,
  });
  draft.sshHop = hopDraft(config.ssh);
  draft.jump = config.ssh?.jump !== undefined;
  draft.jumpHop = hopDraft(config.ssh?.jump);
  return draft;
}

function portOf(field: string, text: string): number {
  const value = text.trim();
  const port = Number(value);
  if (!/^\d{1,5}$/.test(value) || port < 1 || port > 65535) {
    throw new AppError("validation", `${field}必须是 1 到 65535 之间的整数`);
  }
  return port;
}

function hopOf(hop: HopDraft, port: number): SshHop {
  return {
    host: hop.host.trim(),
    port,
    user: hop.user.trim(),
    auth: hop.auth === "private_key" ? { private_key: { file: hop.keyFile.trim() } } : "password",
    hostKey: hop.hostKey.trim(),
  };
}

/** 把草稿变成提交给后端的输入。端口在这里先校验一次，其余字段由后端校验。 */
function inputFrom(draft: Draft): ConnectionInput {
  const common = {
    id: draft.id,
    name: draft.name.trim(),
    color: draft.color,
    favorite: draft.favorite,
    readOnly: draft.readOnly,
  };
  if (draft.kind === "sqlite") {
    return { ...common, kind: "sqlite", path: draft.path };
  }
  const port = portOf("端口", draft.port);
  const input: ConnectionInput = {
    ...common,
    kind: draft.kind,
    host: draft.host.trim(),
    port,
    user: draft.user.trim(),
    database: draft.database.trim(),
    ...(draft.kind === "mongo" && draft.authSource.trim()
      ? { authSource: draft.authSource.trim() }
      : {}),
    ssl:
      draft.sslMode === "custom_ca"
        ? { mode: "custom_ca", caFile: draft.caFile.trim() || undefined }
        : { mode: draft.sslMode },
  };
  if (draft.ssh) {
    const ssh = hopOf(draft.sshHop, portOf("SSH 的端口", draft.sshHop.port));
    if (draft.jump) {
      ssh.jump = hopOf(draft.jumpHop, portOf("跳板机的端口", draft.jumpHop.port));
    }
    input.ssh = ssh;
  }
  return input;
}

/** 只收集当前配置用得到的那几项凭据：没填也没勾"清除"的不出现在结果里（表示不改动）。 */
function secretsOf(draft: Draft): ConnectionSecrets | null {
  const secrets: ConnectionSecrets = {};
  const put = (slot: keyof ConnectionSecrets, field: SecretDraft) => {
    if (field.clear) secrets[slot] = null;
    else if (field.value !== "") secrets[slot] = field.value;
  };
  if (draft.kind !== "sqlite") {
    put("password", draft.password);
    if (draft.ssh) {
      const hop = draft.sshHop;
      if (hop.auth === "private_key") put("sshKeyPassphrase", hop.password);
      else put("sshPassword", hop.password);
      if (draft.jump) {
        if (draft.jumpHop.auth === "private_key") put("jumpKeyPassphrase", draft.jumpHop.password);
        else put("jumpPassword", draft.jumpHop.password);
      }
    }
  }
  return Object.keys(secrets).length === 0 ? null : secrets;
}

/**
 * 新建 / 编辑连接的表单。
 * 调用方通过 `key` 区分不同的连接，这样切换编辑对象时表单状态会重新初始化。
 */
export function ConnectionForm() {
  const editing = useConnectionFormStore((state) => state.editing);
  const close = useConnectionFormStore((state) => state.close);
  const save = useConnectionsStore((state) => state.save);

  const [draft, setDraft] = useState<Draft>(() => {
    const kind = useConnectionFormStore.getState().initialKind;
    if (editing || kind === "sqlite") return draftFrom(editing);
    return {
      ...emptyDraft(),
      kind,
      port: String(DEFAULT_PORT[kind]),
      sslMode: kind === "redis" || kind === "mongo" ? "disabled" : "preferred",
    };
  });
  /** 用户是否手动改过 SSL 下拉框；新建连接切到 Redis 时默认关闭 TLS（Redis 明文与 TLS 通常分端口）。 */
  const [sslTouched, setSslTouched] = useState(false);
  /** 通过"新建数据库文件"选的路径：文件还不存在，保存时才创建，这样取消表单不会留下空文件。 */
  const [createOnSave, setCreateOnSave] = useState(false);
  const [picking, setPicking] = useState(false);
  const [testing, setTesting] = useState(false);
  const [testResult, setTestResult] = useState<TestResult | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /** 这个连接的安全阈值：全局的一份加上它自己的覆盖。加载失败时一直是 null，保存时不动已有的覆盖。 */
  const [safety, setSafety] = useState<SafetyDraft | null>(null);
  const [safetyError, setSafetyError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    const load = editing
      ? ipc.getConnectionSafetyThresholds(editing.id)
      : ipc.getSafetyThresholds().then((thresholds) => ({ thresholds, over: {} }));
    load.then(
      ({ thresholds, over }) => {
        if (!cancelled) setSafety(safetyDraftFrom(thresholds, over));
      },
      (err: unknown) => {
        if (!cancelled) setSafetyError(errorMessage(err));
      },
    );
    return () => {
      cancelled = true;
    };
  }, [editing]);

  const patch = (changes: Partial<Draft>) => {
    setDraft((previous) => ({ ...previous, ...changes }));
    setTestResult(null);
  };

  const switchKind = (kind: ConnectionKind) => {
    // 在服务型数据源之间切换时，端口还是默认端口（或还没填）就跟着换成新类型的默认端口
    let port = draft.port;
    let sslMode = draft.sslMode;
    if (kind !== "sqlite" && kind !== draft.kind) {
      const defaults = Object.values(DEFAULT_PORT);
      if (port.trim() === "" || defaults.includes(Number(port))) {
        port = String(DEFAULT_PORT[kind]);
      }
      if (!editing && !sslTouched) {
        sslMode = kind === "redis" || kind === "mongo" ? "disabled" : "preferred";
      }
    }
    patch({ kind, port, sslMode });
  };

  const pickSqlite = async (pickFile: () => Promise<string | null>, isNew: boolean) => {
    setPicking(true);
    setError(null);
    try {
      const path = await pickFile();
      if (path) {
        patch({ path });
        setCreateOnSave(isNew);
      }
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setPicking(false);
    }
  };

  /** 选一个证书或私钥文件，结果填进 `assign` 指定的字段。 */
  const pickFile = async (pick: () => Promise<string | null>, assign: (path: string) => void) => {
    setPicking(true);
    setError(null);
    try {
      const path = await pick();
      if (path) {
        assign(path);
        setTestResult(null);
      }
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setPicking(false);
    }
  };

  const runTest = async () => {
    setTesting(true);
    setTestResult(null);
    try {
      const report = await ipc.testConnection(inputFrom(draft), secretsOf(draft));
      setTestResult({ ok: true, report });
    } catch (err) {
      setTestResult({ ok: false, message: errorMessage(err) });
    } finally {
      setTesting(false);
    }
  };

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    setSaving(true);
    setError(null);
    try {
      const input = inputFrom(draft);
      if (createOnSave) {
        await ipc.createSqliteFile(draft.path);
        setCreateOnSave(false);
      }
      const saved = await save(input, secretsOf(draft));
      toast(editing ? "连接已更新" : "连接已保存", "success");
      close();

      // 连接级的阈值覆盖跟着连接一起保存；已经没有覆盖项时把它清掉。
      // 保存失败只影响阈值，不影响已经存好的连接，所以单独提示
      if (safety) {
        const over = safetyOverrideOf(safety);
        if (over !== null || safety.hadOverride) {
          try {
            await ipc.saveConnectionSafetyThresholds(saved.id, over);
          } catch (err) {
            toast(`连接已保存，但它的安全阈值没有保存：${errorMessage(err)}`, "error");
          }
        }
      }

      // 这个连接正开在标签里：后端可能已经关闭了它的会话（连接目标变了），重新连一次
      const workspace = useWorkspaceStore.getState();
      if (workspace.tabs.some((tab) => tab.connectionId === saved.id)) {
        try {
          await workspace.openTab(saved.id);
        } catch (err) {
          refreshSession(saved.id);
          toast(`连接已保存，但重新连接失败：${errorMessage(err)}`, "error");
        }
      }
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSaving(false);
    }
  };

  const server = draft.kind !== "sqlite";
  const isRedis = draft.kind === "redis";
  const isMongo = draft.kind === "mongo";
  const userOptional = isRedis || isMongo;
  /** 编辑的是已存在的服务器连接：钥匙串里可能存着凭据，所以给出"清除"的选项。 */
  const mayHaveSecrets = server && editing !== null && editing.kind !== "sqlite";
  const canTest = server
    ? draft.host.trim() !== "" && (userOptional || draft.user.trim() !== "")
    : draft.path !== "";
  const safetyIncomplete = safety !== null && safetyDraftIncomplete(safety);

  return (
    <Modal
      title={editing ? "编辑连接" : "新建连接"}
      onClose={close}
      width="max-w-2xl"
      footer={
        <>
          <Button onClick={close} disabled={saving}>
            取消
          </Button>
          <Button
            variant="primary"
            type="submit"
            form="connection-form"
            disabled={saving || safetyIncomplete}
          >
            {saving && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
            保存
          </Button>
        </>
      }
    >
      <form
        id="connection-form"
        onSubmit={(event) => void submit(event)}
        className="flex flex-col gap-5"
      >
        {error && <Alert>{error}</Alert>}

        <div className="engine-choice" role="group" aria-label="数据源类型">
          {(Object.keys(CONNECTION_KIND_LABEL) as ConnectionKind[]).map((kind) => (
            <button
              key={kind}
              data-engine={kind}
              type="button"
              aria-pressed={kind === draft.kind}
              onClick={() => switchKind(kind)}
              title={kind === "mysql" ? "MySQL / MariaDB" : CONNECTION_KIND_LABEL[kind]}
            >
              <EngineMark kind={kind} className="size-8" />
              {CONNECTION_KIND_LABEL[kind]}
            </button>
          ))}
        </div>
        <div className="flex flex-wrap items-center gap-4">
          <div className="min-w-48 flex-1">
            <Field label="名称" htmlFor="connection-name">
              <Input
                id="connection-name"
                autoFocus
                value={draft.name}
                onChange={(event) => patch({ name: event.target.value })}
                placeholder="例如：本地开发库"
                maxLength={200}
                required
              />
            </Field>
          </div>
          <Field label="颜色标签">
            <div
              role="radiogroup"
              aria-label="颜色标签"
              className="flex flex-wrap items-center gap-1.5"
            >
              <button
                type="button"
                role="radio"
                aria-checked={draft.color === undefined}
                aria-label="不设置颜色"
                onClick={() => patch({ color: undefined })}
                className={cn(
                  "flex h-7 w-7 items-center justify-center rounded-full text-neutral-400 hover:bg-neutral-100 dark:hover:bg-neutral-800",
                  draft.color === undefined &&
                    "bg-neutral-100 ring-2 ring-brand dark:bg-neutral-800 dark:ring-blue-400",
                )}
              >
                <Ban className="h-4 w-4" aria-hidden />
              </button>
              {CONNECTION_COLORS.map((color) => (
                <button
                  key={color.name}
                  type="button"
                  role="radio"
                  aria-checked={draft.color === color.name}
                  aria-label={color.label}
                  title={color.label}
                  onClick={() => patch({ color: color.name })}
                  className={cn(
                    "flex h-7 w-7 items-center justify-center rounded-full",
                    draft.color === color.name &&
                      "ring-2 ring-brand ring-offset-2 dark:ring-blue-400 dark:ring-offset-neutral-900",
                  )}
                >
                  <span className={cn("h-4 w-4 rounded-full", color.dot)} />
                </button>
              ))}
            </div>
          </Field>
        </div>
        {draft.kind === "sqlite" ? (
          <Section icon={FolderOpen} title="数据库文件">
            <Field label="文件" htmlFor="connection-path">
              <Input
                id="connection-path"
                value={draft.path}
                readOnly
                placeholder="尚未选择文件"
                className="font-mono text-xs"
              />
              <div className="mt-2 flex flex-wrap gap-2">
                <Button
                  onClick={() => void pickSqlite(ipc.pickExistingSqlite, false)}
                  disabled={picking}
                >
                  <FolderOpen className="h-4 w-4" aria-hidden />
                  选择现有文件…
                </Button>
                <Button onClick={() => void pickSqlite(ipc.pickNewSqlite, true)} disabled={picking}>
                  <FilePlus2 className="h-4 w-4" aria-hidden />
                  新建数据库文件…
                </Button>
              </div>
              {createOnSave && draft.path && (
                <p className="mt-2 text-xs leading-5 text-neutral-500 dark:text-neutral-400">
                  这个文件还不存在，保存连接时才会创建一个空的数据库。
                </p>
              )}
            </Field>
          </Section>
        ) : (
          <>
            <Section icon={Server} title="服务器">
              <div className="grid grid-cols-[1fr_7rem] gap-3">
                <Field
                  label={draft.ssh ? "数据库主机（SSH 服务器那边的地址）" : "主机"}
                  htmlFor="connection-host"
                >
                  <Input
                    id="connection-host"
                    value={draft.host}
                    onChange={(event) => patch({ host: event.target.value })}
                    placeholder={draft.ssh ? "例如 10.0.0.5 或 db.internal" : "例如 localhost"}
                    className="font-mono text-xs"
                    required
                    spellCheck={false}
                  />
                </Field>
                <Field label="端口" htmlFor="connection-port">
                  <Input
                    id="connection-port"
                    value={draft.port}
                    onChange={(event) => patch({ port: event.target.value })}
                    inputMode="numeric"
                    className="font-mono text-xs"
                    required
                  />
                </Field>
              </div>
              <div className="grid grid-cols-2 gap-3">
                <Field
                  label={
                    isRedis
                      ? "用户名（可留空，Redis 6+ ACL）"
                      : isMongo
                        ? "用户名（可留空，无认证实例）"
                        : "用户名"
                  }
                  htmlFor="connection-user"
                >
                  <Input
                    id="connection-user"
                    value={draft.user}
                    onChange={(event) => patch({ user: event.target.value })}
                    placeholder={
                      isRedis ? "传统 requirepass 模式留空" : isMongo ? "无认证模式留空" : undefined
                    }
                    autoComplete="off"
                    spellCheck={false}
                    required={!userOptional}
                  />
                </Field>
                <Field
                  label={isRedis ? "逻辑库号（0–255，默认 0）" : "数据库（可留空）"}
                  htmlFor="connection-database"
                >
                  <Input
                    id="connection-database"
                    value={draft.database}
                    onChange={(event) => patch({ database: event.target.value })}
                    placeholder={
                      isRedis
                        ? "0"
                        : isMongo
                          ? "例如 app_prod"
                          : draft.kind === "mssql"
                            ? "例如 master 或业务库名"
                            : undefined
                    }
                    inputMode={isRedis ? "numeric" : undefined}
                    className="font-mono text-xs"
                    spellCheck={false}
                  />
                </Field>
              </div>
              {isMongo && (
                <Field
                  label="认证数据库（authSource，默认 admin）"
                  htmlFor="connection-auth-source"
                >
                  <Input
                    id="connection-auth-source"
                    value={draft.authSource}
                    onChange={(event) => patch({ authSource: event.target.value })}
                    placeholder="admin"
                    className="font-mono text-xs"
                    spellCheck={false}
                  />
                </Field>
              )}
              <SecretField
                id="connection-password"
                label="密码"
                field={draft.password}
                stored={mayHaveSecrets}
                onChange={(value) =>
                  patch({ password: { ...draft.password, value, clear: false } })
                }
                onClear={(clear) => patch({ password: { ...draft.password, clear } })}
              />
            </Section>

            <Section icon={ShieldCheck} title="SSL">
              <Field
                label="加密方式"
                htmlFor="connection-ssl"
                hint={
                  isRedis
                    ? `${SSL_MODE_HINT[draft.sslMode]} Redis 明文与 TLS 通常分端口监听，连普通端口建议选「不使用」，连 TLS 端口请选「必填」或「自定义 CA」。`
                    : SSL_MODE_HINT[draft.sslMode]
                }
              >
                <Select
                  id="connection-ssl"
                  value={draft.sslMode}
                  onChange={(event) => {
                    setSslTouched(true);
                    patch({ sslMode: event.target.value as SslMode });
                  }}
                  className="w-full"
                >
                  {(Object.keys(SSL_MODE_LABEL) as SslMode[]).map((mode) => (
                    <option key={mode} value={mode}>
                      {SSL_MODE_LABEL[mode]}
                    </option>
                  ))}
                </Select>
              </Field>
              {needsCaFile({ mode: draft.sslMode }) && (
                <Field label="CA 证书" htmlFor="connection-ca">
                  <div className="flex gap-2">
                    <Input
                      id="connection-ca"
                      value={draft.caFile}
                      readOnly
                      placeholder="尚未选择文件（PEM 格式）"
                      className="font-mono text-xs"
                    />
                    <Button
                      onClick={() =>
                        void pickFile(ipc.pickCertificateFile, (path) => patch({ caFile: path }))
                      }
                      disabled={picking}
                      className="shrink-0"
                    >
                      选择文件…
                    </Button>
                  </div>
                </Field>
              )}
            </Section>

            <Section icon={Network} title="SSH 隧道">
              <Toggle
                checked={draft.ssh}
                onChange={(ssh) => patch({ ssh })}
                label="通过 SSH 隧道连接"
                description="数据库不对本机开放时，先登录 SSH 服务器，再由它转发连接。"
              />
              {draft.ssh && (
                <>
                  <HopFields
                    title="SSH 服务器"
                    idPrefix="connection-ssh"
                    hop={draft.sshHop}
                    stored={mayHaveSecrets}
                    picking={picking}
                    onChange={(changes) => patch({ sshHop: { ...draft.sshHop, ...changes } })}
                    onPickKey={() =>
                      void pickFile(ipc.pickPrivateKeyFile, (keyFile) =>
                        patch({ sshHop: { ...draft.sshHop, keyFile } }),
                      )
                    }
                  />
                  <div className="border-t border-neutral-200 dark:border-neutral-800">
                    <Toggle
                      checked={draft.jump}
                      onChange={(jump) => patch({ jump })}
                      label="经跳板机"
                      description="SSH 服务器要先登录另一台跳板机才到得了时打开。"
                    />
                  </div>
                  {draft.jump && (
                    <HopFields
                      title="跳板机"
                      idPrefix="connection-jump"
                      hop={draft.jumpHop}
                      stored={mayHaveSecrets}
                      picking={picking}
                      onChange={(changes) => patch({ jumpHop: { ...draft.jumpHop, ...changes } })}
                      onPickKey={() =>
                        void pickFile(ipc.pickPrivateKeyFile, (keyFile) =>
                          patch({ jumpHop: { ...draft.jumpHop, keyFile } }),
                        )
                      }
                    />
                  )}
                </>
              )}
            </Section>
          </>
        )}

        <Field label="选项">
          <div className="flex flex-col gap-3 rounded-lg border border-neutral-200 p-3 dark:border-neutral-800">
            <Toggle
              checked={draft.readOnly}
              onChange={(readOnly) => patch({ readOnly })}
              label="只读连接"
              description="只能浏览和查询，不能修改数据和结构。连接生产环境或重要数据时建议打开。"
            />
            <Toggle
              checked={draft.favorite}
              onChange={(favorite) => patch({ favorite })}
              label="收藏"
              description="在连接列表里置顶显示。"
            />
          </div>
        </Field>

        <Field
          label="安全阈值"
          hint={safetyIncomplete ? "有没填完的项：填上数字，或者关掉「单独设置」。" : undefined}
        >
          <SafetyThresholdSection state={safety} error={safetyError} onChange={setSafety} />
        </Field>

        <div className="flex flex-col gap-2">
          <Button
            onClick={() => void runTest()}
            disabled={testing || saving || !canTest}
            className="self-start"
          >
            {testing && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
            测试连接
          </Button>
          {testResult &&
            (testResult.ok ? (
              <Alert tone="info">
                {testResult.report.keys !== undefined
                  ? `连接成功 · ${testResult.report.engine} · 当前库共 ${testResult.report.keys} 个键`
                  : testResult.report.collections !== undefined
                    ? `连接成功 · ${testResult.report.engine} · 当前库共 ${testResult.report.collections} 个集合`
                    : `连接成功 · ${testResult.report.engine} · ${testResult.report.tables} 张表、${testResult.report.views} 个视图`}
              </Alert>
            ) : (
              <Alert>{testResult.message}</Alert>
            ))}
        </div>
      </form>
    </Modal>
  );
}

/** 一台 SSH 服务器的字段：地址、账号、认证方式，以及对应的那一项凭据。 */
function HopFields({
  title,
  idPrefix,
  hop,
  stored,
  picking,
  onChange,
  onPickKey,
}: {
  title: string;
  idPrefix: string;
  hop: HopDraft;
  /** 编辑的是已存在的连接，钥匙串里可能存着这一项凭据。 */
  stored: boolean;
  picking: boolean;
  onChange: (changes: Partial<HopDraft>) => void;
  onPickKey: () => void;
}) {
  return (
    <div className="flex flex-col gap-3 border-t border-neutral-200 pt-3 dark:border-neutral-800">
      <h4 className="text-xs font-medium text-neutral-600 dark:text-neutral-400">{title}</h4>
      <div className="grid grid-cols-[1fr_7rem] gap-3">
        <Field label="主机" htmlFor={`${idPrefix}-host`}>
          <Input
            id={`${idPrefix}-host`}
            value={hop.host}
            onChange={(event) => onChange({ host: event.target.value })}
            className="font-mono text-xs"
            required
            spellCheck={false}
          />
        </Field>
        <Field label="端口" htmlFor={`${idPrefix}-port`}>
          <Input
            id={`${idPrefix}-port`}
            value={hop.port}
            onChange={(event) => onChange({ port: event.target.value })}
            inputMode="numeric"
            className="font-mono text-xs"
            required
          />
        </Field>
      </div>
      <div className="grid grid-cols-2 gap-3">
        <Field label="用户名" htmlFor={`${idPrefix}-user`}>
          <Input
            id={`${idPrefix}-user`}
            value={hop.user}
            onChange={(event) => onChange({ user: event.target.value })}
            autoComplete="off"
            spellCheck={false}
            required
          />
        </Field>
        <Field label="认证方式" htmlFor={`${idPrefix}-auth`}>
          <Select
            id={`${idPrefix}-auth`}
            value={hop.auth}
            onChange={(event) =>
              onChange({ auth: event.target.value as AuthKind, password: emptySecret() })
            }
            className="w-full"
          >
            <option value="password">{AUTH_LABEL.password}</option>
            <option value="private_key">{AUTH_LABEL.private_key}</option>
          </Select>
        </Field>
      </div>
      {hop.auth === "private_key" && (
        <Field label="私钥文件" htmlFor={`${idPrefix}-key`}>
          <div className="flex gap-2">
            <Input
              id={`${idPrefix}-key`}
              value={hop.keyFile}
              readOnly
              placeholder="尚未选择文件（OpenSSH 或 PEM 格式）"
              className="font-mono text-xs"
            />
            <Button onClick={onPickKey} disabled={picking} className="shrink-0">
              <FileKey className="h-4 w-4" aria-hidden />
              选择文件…
            </Button>
          </div>
        </Field>
      )}
      <SecretField
        id={`${idPrefix}-password`}
        label={hop.auth === "private_key" ? "私钥口令" : "密码"}
        field={hop.password}
        stored={stored}
        onChange={(value) => onChange({ password: { ...hop.password, value, clear: false } })}
        onClear={(clear) => onChange({ password: { ...hop.password, clear } })}
      />
      <Field
        label="主机密钥指纹"
        htmlFor={`${idPrefix}-hostkey`}
        hint={
          <>
            必填，而且对不上就不连。取法：
            <code className="font-mono">
              ssh-keygen -lf
              {" <(ssh-keyscan -p 端口 主机)"}
            </code>
          </>
        }
      >
        <Input
          id={`${idPrefix}-hostkey`}
          value={hop.hostKey}
          onChange={(event) => onChange({ hostKey: event.target.value })}
          placeholder="SHA256:…"
          className="font-mono text-xs"
          required
          spellCheck={false}
        />
      </Field>
    </div>
  );
}
