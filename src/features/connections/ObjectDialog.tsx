import { useEffect, useRef, useState } from "react";
import { Copy, LoaderCircle, Plus, RotateCcw } from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Loading } from "@/components/ui/Loading";
import { Modal } from "@/components/ui/Modal";
import { TextArea, Toggle } from "@/components/ui/controls";
import { cn } from "@/lib/cn";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { DbObject, ManagedKind, ObjectEditDraft, Proposal } from "@/lib/types";
import { toast } from "@/stores/toast";
import { copyText } from "./valueFormat";
import { asManagedKind, objectDisplayName, objectIcon, objectKindLabel } from "./objects";

const KINDS: readonly ManagedKind[] = ["view", "trigger", "function", "procedure"];

export interface CreateObjectDialogProps {
  connectionId: string;
  engine: string;
  readOnly: boolean;
  initialKind?: ManagedKind;
  /** 从不可原地替换的对象点"以此定义新建…"带入的初始 SQL。 */
  initialSql?: string;
  sampleTable?: string | null;
  onClose: () => void;
  onProposal: (proposal: Proposal, request: { kind: ManagedKind; sql: string }) => void;
}

/**
 * 新建可编程对象（视图 / 触发器 / 函数 / 存储过程）对话框。
 *
 * 这里只负责取模板和校验输入，提交后向安全闸门要提议并交给 ConfirmCard 确认，不直接写数据库。
 */
export function CreateObjectDialog({
  connectionId,
  engine,
  readOnly,
  initialKind = "view",
  initialSql,
  sampleTable = null,
  onClose,
  onProposal,
}: CreateObjectDialogProps) {
  const isSqlite = engine.toLowerCase().includes("sqlite");
  const safeInitialKind: ManagedKind =
    isSqlite && (initialKind === "function" || initialKind === "procedure") ? "view" : initialKind;

  const [kind, setKind] = useState<ManagedKind>(safeInitialKind);
  const [sql, setSql] = useState(initialSql ?? "");
  const [note, setNote] = useState<string | null>(null);
  const [loadingTemplate, setLoadingTemplate] = useState(initialSql === undefined);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // 首次打开若已带入外部 SQL（"以此定义新建…"），不自动用空模板覆盖
  const preserveInitialRef = useRef(initialSql !== undefined);
  const templateReqRef = useRef(0);

  const loadTemplate = async (target: ManagedKind) => {
    const seq = ++templateReqRef.current;
    setLoadingTemplate(true);
    setError(null);
    try {
      const tpl = await ipc.objectTemplate(connectionId, target, sampleTable);
      if (seq !== templateReqRef.current) return;
      setSql(tpl.sql);
      setNote(tpl.note ?? null);
    } catch (err) {
      if (seq !== templateReqRef.current) return;
      setError(errorMessage(err));
      setNote(null);
    } finally {
      if (seq === templateReqRef.current) setLoadingTemplate(false);
    }
  };

  useEffect(() => {
    if (preserveInitialRef.current) {
      preserveInitialRef.current = false;
      setLoadingTemplate(false);
      return;
    }
    void loadTemplate(kind);
    return () => {
      // StrictMode 双重触发或快速切换类型时作废在途请求，防止慢响应覆盖新模板或用户输入
      templateReqRef.current += 1;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [connectionId, kind]);

  const submit = async () => {
    if (submitting || readOnly) return;
    setSubmitting(true);
    setError(null);
    try {
      const proposal = await ipc.objectProposeCreate(connectionId, kind, sql);
      onProposal(proposal, { kind, sql });
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Modal
      title="新建数据库对象"
      onClose={onClose}
      width="max-w-2xl"
      footer={
        <>
          <Button onClick={onClose} disabled={submitting}>
            取消
          </Button>
          <Button
            variant="primary"
            onClick={() => void submit()}
            disabled={readOnly || loadingTemplate || submitting || sql.trim().length === 0}
            data-object-submit
          >
            {submitting && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
            评估并执行…
          </Button>
        </>
      }
    >
      <div className="flex flex-col gap-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div
            className="flex flex-wrap items-center gap-1.5"
            role="radiogroup"
            aria-label="对象类型"
          >
            {KINDS.map((item) => {
              const Icon = objectIcon(item);
              const disabled = isSqlite && (item === "function" || item === "procedure");
              const active = kind === item;
              return (
                <button
                  key={item}
                  type="button"
                  role="radio"
                  aria-checked={active}
                  disabled={disabled || submitting}
                  title={disabled ? "SQLite 不支持存储函数或存储过程" : undefined}
                  data-object-kind={item}
                  onClick={() => setKind(item)}
                  className={cn(
                    "inline-flex h-7 items-center gap-1.5 rounded-md border px-2.5 text-xs font-medium transition-colors",
                    active
                      ? "border-brand bg-brand/10 text-brand dark:border-blue-500 dark:bg-blue-500/15 dark:text-blue-300"
                      : "border-neutral-200 bg-white text-neutral-700 hover:bg-neutral-50 dark:border-neutral-700 dark:bg-neutral-900 dark:text-neutral-300 dark:hover:bg-neutral-800",
                    disabled &&
                      "cursor-not-allowed opacity-45 hover:bg-white dark:hover:bg-neutral-900",
                  )}
                >
                  <Icon className="h-3.5 w-3.5" aria-hidden />
                  {objectKindLabel(item)}
                </button>
              );
            })}
          </div>
          <Button
            size="sm"
            onClick={() => void loadTemplate(kind)}
            disabled={loadingTemplate || submitting}
            data-object-reset-template
          >
            <RotateCcw className="h-3.5 w-3.5" aria-hidden />
            重置模板
          </Button>
        </div>

        {isSqlite && (
          <p className="text-xs text-neutral-500 dark:text-neutral-400">
            SQLite 支持视图与触发器，不支持存储函数或存储过程。
          </p>
        )}

        {readOnly && (
          <Alert tone="warning">只读连接不能创建对象：你可以预览模板，但无法提交执行。</Alert>
        )}

        {note && <Alert tone="info">{note}</Alert>}

        <div>
          <label
            htmlFor="object-create-sql"
            className="mb-1 block text-xs font-medium text-neutral-500 dark:text-neutral-400"
          >
            定义 SQL（只允许单条 CREATE {objectKindLabel(kind)} 语句，执行前将进入安全确认卡片）
          </label>
          {loadingTemplate ? (
            <Loading label="正在生成模板…" />
          ) : (
            <TextArea
              id="object-create-sql"
              data-object-sql
              rows={12}
              value={sql}
              onChange={(event) => setSql(event.target.value)}
              spellCheck={false}
              className="w-full font-mono text-xs leading-5"
              placeholder={`输入 CREATE ${kind.toUpperCase()} 语句…`}
            />
          )}
        </div>

        {error && <Alert tone="error">{error}</Alert>}
      </div>
    </Modal>
  );
}

export interface EditObjectDialogProps {
  connectionId: string;
  object: DbObject;
  readOnly: boolean;
  onClose: () => void;
  onProposal: (
    proposal: Proposal,
    request: { object: DbObject; sql: string; expectedDdl: string },
  ) => void;
  /** 不支持原地替换时，允许带着当前定义一键转到"新建对象"对话框。 */
  onCreateFromDdl?: (kind: ManagedKind, ddl: string) => void;
}

/**
 * 编辑可编程对象定义对话框：读取当前定义和引擎替换能力，支持原地替换时走安全闸门出提议，
 * 不支持原子替换时以只读模式展示定义与原因，提供"复制定义"和"以此定义新建…"。
 */
export function EditObjectDialog({
  connectionId,
  object,
  readOnly,
  onClose,
  onProposal,
  onCreateFromDdl,
}: EditObjectDialogProps) {
  const [draft, setDraft] = useState<ObjectEditDraft | null>(null);
  const [sql, setSql] = useState("");
  const [loading, setLoading] = useState(true);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const draftReqRef = useRef(0);

  const loadDraft = async () => {
    const seq = ++draftReqRef.current;
    setLoading(true);
    setError(null);
    try {
      const next = await ipc.objectEditDraft(connectionId, object);
      if (seq !== draftReqRef.current) return;
      setDraft(next);
      setSql(next.editableSql);
    } catch (err) {
      if (seq !== draftReqRef.current) return;
      setError(errorMessage(err));
    } finally {
      if (seq === draftReqRef.current) setLoading(false);
    }
  };

  useEffect(() => {
    void loadDraft();
    return () => {
      draftReqRef.current += 1;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [connectionId, object.kind, object.name, object.table, object.signature]);

  const copyDdl = async () => {
    if (!draft) return;
    const ok = await copyText(draft.currentDdl);
    toast(ok ? "已复制对象定义到剪贴板" : "复制失败", ok ? "success" : "error");
  };

  const submit = async () => {
    if (!draft || !draft.canReplace || readOnly || submitting) return;
    setSubmitting(true);
    setError(null);
    try {
      const proposal = await ipc.objectProposeReplace(
        connectionId,
        draft.object,
        sql,
        draft.currentDdl,
      );
      onProposal(proposal, { object: draft.object, sql, expectedDdl: draft.currentDdl });
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSubmitting(false);
    }
  };

  const managedKind = asManagedKind(object.kind);
  const editable = Boolean(draft?.canReplace && !readOnly);

  return (
    <Modal
      title={
        <span className="flex items-center gap-2">
          <span>编辑{objectKindLabel(object.kind)}定义</span>
          <code className="rounded bg-neutral-100 px-1.5 py-0.5 font-mono text-xs font-normal dark:bg-neutral-800">
            {objectDisplayName(object)}
          </code>
        </span>
      }
      onClose={onClose}
      width="max-w-2xl"
      footer={
        <>
          <Button onClick={onClose} disabled={submitting}>
            {editable ? "取消" : "关闭"}
          </Button>
          {draft && !draft.canReplace && (
            <>
              <Button onClick={() => void copyDdl()} data-object-copy-ddl>
                <Copy className="h-3.5 w-3.5" aria-hidden />
                复制定义
              </Button>
              {!readOnly && managedKind && onCreateFromDdl && (
                <Button
                  variant="primary"
                  onClick={() => onCreateFromDdl(managedKind, draft.currentDdl)}
                  data-object-create-from-ddl
                >
                  <Plus className="h-3.5 w-3.5" aria-hidden />
                  以此定义新建…
                </Button>
              )}
            </>
          )}
          {draft && draft.canReplace && (
            <Button
              variant="primary"
              onClick={() => void submit()}
              disabled={!editable || submitting || sql.trim().length === 0}
              data-object-submit
            >
              {submitting && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
              评估并保存…
            </Button>
          )}
        </>
      }
    >
      <div className="flex flex-col gap-3">
        {loading && <Loading label="正在读取当前定义…" />}

        {!loading && draft && (
          <>
            {readOnly && (
              <Alert tone="warning">只读连接不能修改对象定义，当前仅可查看与复制。</Alert>
            )}
            {draft.notice && (
              <Alert tone={draft.canReplace ? "info" : "warning"} className="text-xs">
                {draft.notice}
              </Alert>
            )}
            <div>
              <div className="mb-1 flex items-center justify-between gap-2">
                <label
                  htmlFor="object-edit-sql"
                  className="text-xs font-medium text-neutral-500 dark:text-neutral-400"
                >
                  {editable ? "编辑定义 SQL" : "当前定义（只读）"}
                </label>
                {editable && (
                  <Button
                    size="sm"
                    onClick={() => setSql(draft.editableSql)}
                    disabled={submitting || sql === draft.editableSql}
                  >
                    <RotateCcw className="h-3.5 w-3.5" aria-hidden />
                    还原当前定义
                  </Button>
                )}
              </div>
              <TextArea
                id="object-edit-sql"
                data-object-sql
                rows={13}
                value={sql}
                readOnly={!editable}
                onChange={(event) => setSql(event.target.value)}
                spellCheck={false}
                className={cn(
                  "w-full font-mono text-xs leading-5",
                  !editable &&
                    "bg-neutral-50 text-neutral-700 dark:bg-neutral-950/60 dark:text-neutral-300",
                )}
              />
            </div>
          </>
        )}

        {error && (
          <Alert
            tone="error"
            action={
              !draft ? (
                <Button size="sm" onClick={() => void loadDraft()}>
                  重试
                </Button>
              ) : undefined
            }
          >
            {error}
          </Alert>
        )}
      </div>
    </Modal>
  );
}

/**
 * PostgreSQL 专属删除选项对话框：让用户决定是否勾选 `CASCADE`，随后进入安全确认卡片。
 */
export function DropObjectDialog({
  connectionId,
  object,
  onClose,
  onProposal,
}: {
  connectionId: string;
  object: DbObject;
  onClose: () => void;
  onProposal: (proposal: Proposal, cascade: boolean) => void;
}) {
  const [cascade, setCascade] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const submit = async () => {
    if (submitting) return;
    setSubmitting(true);
    setError(null);
    try {
      const proposal = await ipc.objectProposeDrop(connectionId, object, cascade);
      onProposal(proposal, cascade);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Modal
      title={`删除${objectKindLabel(object.kind)}`}
      onClose={onClose}
      width="max-w-md"
      footer={
        <>
          <Button onClick={onClose} disabled={submitting}>
            取消
          </Button>
          <Button
            variant="secondary"
            className="border-red-300 bg-red-600 text-white hover:bg-red-700 disabled:bg-neutral-300 disabled:text-neutral-500 dark:border-red-900/60 dark:bg-red-700 dark:hover:bg-red-600 dark:disabled:bg-neutral-800 dark:disabled:text-neutral-600"
            onClick={() => void submit()}
            disabled={submitting}
            data-object-drop-confirm
          >
            {submitting && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
            下一步：评估删除…
          </Button>
        </>
      }
    >
      <div className="flex flex-col gap-3">
        <p className="text-[13px] leading-5 text-neutral-700 dark:text-neutral-300">
          准备删除{objectKindLabel(object.kind)}{" "}
          <code className="rounded bg-neutral-100 px-1 font-mono text-xs dark:bg-neutral-800">
            {objectDisplayName(object)}
          </code>
          。删除前会自动保留对象定义快照，确认卡片上核对后再真正执行。
        </p>
        <Toggle
          checked={cascade}
          onChange={setCascade}
          label="连带删除依赖对象（CASCADE）"
          description="若其他视图或触发器依赖该对象，勾选后将使用 DROP … CASCADE 一并删除，并为全部连带删除的对象保留定义快照。"
        />
        {error && <Alert tone="error">{error}</Alert>}
      </div>
    </Modal>
  );
}
