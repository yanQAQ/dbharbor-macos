import { useState, type FormEvent } from "react";
import { LoaderCircle } from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Input } from "@/components/ui/controls";
import { Field } from "@/components/ui/form";
import { Modal } from "@/components/ui/Modal";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { Proposal } from "@/lib/types";

interface Props {
  connectionId: string;
  database: string;
  onProposed: (proposal: Proposal, collectionName: string) => void;
  onClose: () => void;
}

export function MongoNewCollectionDialog({ connectionId, database, onProposed, onClose }: Props) {
  const [name, setName] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    setError(null);
    const trimmed = name.trim();
    if (!trimmed) {
      setError("请输入集合名");
      return;
    }
    setSubmitting(true);
    try {
      const proposal = await ipc.mongoProposeMutation(connectionId, {
        op: "create_collection",
        database,
        collection: trimmed,
      });
      onProposed(proposal, trimmed);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Modal
      title={`在数据库「${database}」新建集合`}
      onClose={onClose}
      width="max-w-md"
      footer={
        <>
          <Button onClick={onClose} disabled={submitting}>
            取消
          </Button>
          <Button
            variant="primary"
            type="submit"
            form="mongo-new-coll-form"
            disabled={submitting}
            data-mongo-new-coll-submit
          >
            {submitting && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
            下一步：确认创建
          </Button>
        </>
      }
    >
      <form
        id="mongo-new-coll-form"
        onSubmit={(event) => void submit(event)}
        className="flex flex-col gap-3"
      >
        {error && <Alert>{error}</Alert>}
        <Field label="集合名" htmlFor="mongo-new-coll-name">
          <Input
            id="mongo-new-coll-name"
            autoFocus
            value={name}
            onChange={(event) => setName(event.target.value)}
            placeholder="例如 orders"
            className="font-mono text-xs"
            spellCheck={false}
            required
          />
        </Field>
      </form>
    </Modal>
  );
}
