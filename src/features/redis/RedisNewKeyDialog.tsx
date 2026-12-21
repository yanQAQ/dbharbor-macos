import { useState, type FormEvent } from "react";
import { LoaderCircle } from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Input, Select, TextArea } from "@/components/ui/controls";
import { Field } from "@/components/ui/form";
import { Modal } from "@/components/ui/Modal";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { Proposal, RedisMutation } from "@/lib/types";
import { MAX_REDIS_TTL_SECS, parseFiniteScore, parsePositiveTtl } from "./format";

type NewKeyKind = "string" | "hash" | "list" | "set" | "zset";

interface Props {
  connectionId: string;
  dbIndex: number;
  onProposed: (proposal: Proposal, createdKey: string) => void;
  onClose: () => void;
}

/**
 * 新建 Redis 键弹窗。本身不写库：提交后调用 `redisProposeMutation` 产出确认提议，
 * 由父工作区弹出统一 `ConfirmCard`，经用户确认后执行并记录审计。
 */
export function RedisNewKeyDialog({ connectionId, dbIndex, onProposed, onClose }: Props) {
  const [kind, setKind] = useState<NewKeyKind>("string");
  const [key, setKey] = useState("");
  const [value, setValue] = useState("");
  const [field, setField] = useState("");
  const [score, setScore] = useState("1");
  const [ttl, setTtl] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const buildMutation = (): RedisMutation | null => {
    const trimmedKey = key.trim();
    if (!trimmedKey) {
      setError("请填写键名");
      return null;
    }
    switch (kind) {
      case "string": {
        let ttlSecs: number | null = null;
        if (ttl.trim() !== "") {
          const parsed = parsePositiveTtl(ttl);
          if (parsed === null) {
            setError(
              `过期时间必须是 1 到 ${MAX_REDIS_TTL_SECS} 之间的正整数（秒），留空表示永不过期`,
            );
            return null;
          }
          ttlSecs = parsed;
        }
        return { op: "set_string", key: trimmedKey, value, ttlSecs, keepTtl: false };
      }
      case "hash": {
        if (field.length === 0) {
          setError("请填写首个 Hash 字段名");
          return null;
        }
        return { op: "hash_set", key: trimmedKey, field, value };
      }
      case "list":
        return { op: "list_push", key: trimmedKey, value, head: false };
      case "set":
        return { op: "set_add", key: trimmedKey, member: value };
      case "zset": {
        const parsedScore = parseFiniteScore(score);
        if (parsedScore === null) {
          setError("请填写合法的数值分值");
          return null;
        }
        return { op: "zset_add", key: trimmedKey, member: value, score: parsedScore };
      }
    }
  };

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    setError(null);
    const mutation = buildMutation();
    if (!mutation) return;
    setSubmitting(true);
    try {
      const proposal = await ipc.redisProposeMutation(connectionId, mutation);
      onProposed(proposal, key.trim());
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Modal
      title={`在 db${dbIndex} 新建键`}
      onClose={onClose}
      width="max-w-lg"
      footer={
        <>
          <Button onClick={onClose} disabled={submitting}>
            取消
          </Button>
          <Button
            variant="primary"
            type="submit"
            form="redis-new-key-form"
            disabled={submitting}
            data-redis-new-submit
          >
            {submitting && <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />}
            下一步：确认写入
          </Button>
        </>
      }
    >
      <form
        id="redis-new-key-form"
        onSubmit={(event) => void submit(event)}
        className="flex flex-col gap-3.5"
      >
        {error && <Alert>{error}</Alert>}

        <div className="grid grid-cols-[1fr_9rem] gap-3">
          <Field label="键名" htmlFor="redis-new-key">
            <Input
              id="redis-new-key"
              autoFocus
              value={key}
              onChange={(event) => setKey(event.target.value)}
              placeholder="例如 user:1001:profile"
              className="font-mono text-xs"
              spellCheck={false}
              required
            />
          </Field>
          <Field label="数据类型" htmlFor="redis-new-kind">
            <Select
              id="redis-new-kind"
              value={kind}
              onChange={(event) => setKind(event.target.value as NewKeyKind)}
              className="w-full"
            >
              <option value="string">String</option>
              <option value="hash">Hash</option>
              <option value="list">List</option>
              <option value="set">Set</option>
              <option value="zset">ZSet</option>
            </Select>
          </Field>
        </div>

        {kind === "hash" && (
          <Field label="初始字段名" htmlFor="redis-new-field">
            <Input
              id="redis-new-field"
              value={field}
              onChange={(event) => setField(event.target.value)}
              placeholder="例如 name"
              className="font-mono text-xs"
              spellCheck={false}
              required
            />
          </Field>
        )}

        {kind === "zset" && (
          <Field label="分值（Score）" htmlFor="redis-new-score">
            <Input
              id="redis-new-score"
              value={score}
              onChange={(event) => setScore(event.target.value)}
              inputMode="decimal"
              className="font-mono text-xs"
              required
            />
          </Field>
        )}

        <Field
          label={
            kind === "string"
              ? "值"
              : kind === "hash"
                ? "字段值"
                : kind === "list"
                  ? "初始元素"
                  : "初始成员"
          }
          htmlFor="redis-new-value"
        >
          <TextArea
            id="redis-new-value"
            rows={4}
            value={value}
            onChange={(event) => setValue(event.target.value)}
            placeholder="输入内容…"
            className="font-mono text-xs"
            spellCheck={false}
          />
        </Field>

        {kind === "string" && (
          <Field label="过期时间（秒，留空表示永不过期）" htmlFor="redis-new-ttl">
            <Input
              id="redis-new-ttl"
              value={ttl}
              onChange={(event) => setTtl(event.target.value)}
              placeholder="例如 3600"
              inputMode="numeric"
              className="font-mono text-xs"
            />
          </Field>
        )}
      </form>
    </Modal>
  );
}
