import { useState, type FormEvent } from "react";
import { LoaderCircle } from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { TextArea } from "@/components/ui/controls";
import { Modal } from "@/components/ui/Modal";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { Proposal } from "@/lib/types";

interface Props {
  connectionId: string;
  database: string;
  collection: string;
  /** 非空表示编辑已有文档（按精确 Canonical Extended JSON `_id` 替换），否则为新增文档。 */
  editTarget?: { idJson: string; idDisplay: string; initialJson: string };
  onProposed: (proposal: Proposal) => void;
  onClose: () => void;
}

/**
 * 新增 / 编辑 MongoDB 文档弹窗。
 * 本身不写库：先在前端校验为合法 JSON 对象，再调用 `mongoProposeMutation` 产出提议交 `ConfirmCard` 确认。
 */
export function MongoDocDialog({
  connectionId,
  database,
  collection,
  editTarget,
  onProposed,
  onClose,
}: Props) {
  const [text, setText] = useState(
    editTarget ? editTarget.initialJson : '{\n  "name": "",\n  "status": "active"\n}',
  );
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    setError(null);
    const trimmed = text.trim();
    if (!trimmed) {
      setError("文档内容不能为空");
      return;
    }
    try {
      const parsed: unknown = JSON.parse(trimmed);
      if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) {
        setError("文档必须是 JSON 对象（例如 { ... }）");
        return;
      }
    } catch (err) {
      setError(`JSON 格式错误：${err instanceof Error ? err.message : String(err)}`);
      return;
    }

    setSubmitting(true);
    try {
      const proposal = await ipc.mongoProposeMutation(
        connectionId,
        editTarget
          ? {
              op: "replace_document",
              database,
              collection,
              idJson: editTarget.idJson,
              document: trimmed,
            }
          : {
              op: "insert_document",
              database,
              collection,
              document: trimmed,
            },
      );
      onProposed(proposal);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Modal
      title={
        editTarget
          ? `编辑文档 · ${database}.${collection}（_id: ${editTarget.idDisplay}）`
          : `向 ${database}.${collection} 新增文档`
      }
      onClose={onClose}
      width="max-w-2xl"
      footer={
        <>
          <Button onClick={onClose} disabled={submitting}>
            取消
          </Button>
          <Button
            variant="primary"
            type="submit"
            form="mongo-doc-form"
            disabled={submitting}
            data-mongo-doc-submit
          >
            {submitting && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
            下一步：确认写入
          </Button>
        </>
      }
    >
      <form
        id="mongo-doc-form"
        onSubmit={(event) => void submit(event)}
        className="flex flex-col gap-3"
      >
        {error && <Alert>{error}</Alert>}
        <p className="text-xs text-neutral-500 dark:text-neutral-400">
          支持 MongoDB Extended JSON（如 <code className="font-mono">{'{"$oid": "..."}'}</code>、
          <code className="font-mono">{'{"$date": "..."}'}</code>、
          <code className="font-mono">{'{"$numberDecimal": "12.34"}'}</code>）。
          {editTarget && "编辑时不可更改 `_id` 字段。"}
        </p>
        <TextArea
          rows={14}
          value={text}
          onChange={(event) => setText(event.target.value)}
          className="font-mono text-xs leading-5"
          spellCheck={false}
          autoFocus
          data-mongo-doc-editor
        />
      </form>
    </Modal>
  );
}
