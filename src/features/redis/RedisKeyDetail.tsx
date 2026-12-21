import { useEffect, useMemo, useState } from "react";
import {
  Braces,
  Clock,
  Edit3,
  LoaderCircle,
  Plus,
  RefreshCw,
  Save,
  Trash2,
} from "@/components/ui/icons";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { Input, TextArea } from "@/components/ui/controls";
import { formatBytes } from "@/features/safety/labels";
import { cn } from "@/lib/cn";
import type { RedisKeyDetail as KeyDetailData, RedisMutation } from "@/lib/types";
import {
  MAX_REDIS_TTL_SECS,
  REDIS_TYPE_BADGE,
  formatTtl,
  parseFiniteScore,
  parsePositiveTtl,
} from "./format";

interface Props {
  detail: KeyDetailData | null;
  loading: boolean;
  error: string | null;
  readOnly: boolean;
  submitting: boolean;
  onRefresh: () => void;
  onMutate: (mutation: RedisMutation, nextKey?: string) => void;
}

/**
 * 单个 Redis 键的查看与编辑区。
 * 所有写操作均通过 `onMutate` 交由后端安全闸门评估出提议，经统一确认卡片后执行。
 */
export function RedisKeyDetail({
  detail,
  loading,
  error,
  readOnly,
  submitting,
  onRefresh,
  onMutate,
}: Props) {
  // TTL & 重命名小面板状态
  const [ttlDraft, setTtlDraft] = useState("");
  const [ttlError, setTtlError] = useState<string | null>(null);
  const [renaming, setRenaming] = useState(false);
  const [newKeyName, setNewKeyName] = useState("");
  const [renameOverwrite, setRenameOverwrite] = useState(false);

  // String 编辑状态
  const [stringDraft, setStringDraft] = useState("");
  const [prettyJson, setPrettyJson] = useState(false);

  // Hash / List / Set / ZSet 新增项状态
  const [hashField, setHashField] = useState("");
  const [hashValue, setHashValue] = useState("");
  const [listValue, setListValue] = useState("");
  const [listHead, setListHead] = useState(false);
  const [editingListIndex, setEditingListIndex] = useState<number | null>(null);
  const [editingListValue, setEditingListValue] = useState("");
  const [setMember, setSetMember] = useState("");
  const [zsetMember, setZsetMember] = useState("");
  const [zsetScore, setZsetScore] = useState("1");
  const [localError, setLocalError] = useState<string | null>(null);

  useEffect(() => {
    setTtlError(null);
    setLocalError(null);
    setRenaming(false);
    setRenameOverwrite(false);
    setEditingListIndex(null);
    setPrettyJson(false);
    setHashField("");
    setHashValue("");
    setListValue("");
    setSetMember("");
    setZsetMember("");
    setZsetScore("1");
    if (!detail) return;
    setTtlDraft(detail.ttlSecs >= 0 ? String(detail.ttlSecs) : "");
    setNewKeyName(detail.key);
    if (detail.value.kind === "string") {
      setStringDraft(detail.value.text);
    }
  }, [detail]);

  const formattedJson = useMemo(() => {
    if (!detail || detail.value.kind !== "string" || detail.value.binary) return null;
    const trimmed = detail.value.text.trim();
    if (!trimmed.startsWith("{") && !trimmed.startsWith("[")) return null;
    try {
      return JSON.stringify(JSON.parse(trimmed), null, 2);
    } catch {
      return null;
    }
  }, [detail]);

  if (loading && !detail) {
    return (
      <div className="flex flex-1 items-center justify-center gap-2 text-xs text-neutral-500">
        <LoaderCircle className="h-4 w-4 animate-spin" aria-hidden />
        正在读取键值…
      </div>
    );
  }

  if (error) {
    return (
      <div className="p-4">
        <Alert
          action={
            <Button size="sm" onClick={onRefresh}>
              重试
            </Button>
          }
        >
          {error}
        </Alert>
      </div>
    );
  }

  if (!detail) {
    return (
      <div className="flex flex-1 items-center justify-center p-6 text-xs text-neutral-500 dark:text-neutral-400">
        从左侧选择一个键查看详情，或切换到上方「安全控制台」执行命令。
      </div>
    );
  }

  const applyTtl = () => {
    setTtlError(null);
    const trimmed = ttlDraft.trim();
    if (trimmed === "" || trimmed === "-1") {
      onMutate({ op: "set_ttl", key: detail.key, ttlSecs: null });
      return;
    }
    const parsed = parsePositiveTtl(trimmed);
    if (parsed === null) {
      setTtlError(
        `TTL 必须是 1 到 ${MAX_REDIS_TTL_SECS} 之间的正整数（秒）；留空或点击「永不过期」可清除过期时间`,
      );
      return;
    }
    onMutate({ op: "set_ttl", key: detail.key, ttlSecs: parsed });
  };

  const applyRename = () => {
    const trimmed = newKeyName.trim();
    if (!trimmed || trimmed === detail.key) {
      setLocalError("请输入不同于原键名的新键名");
      return;
    }
    setLocalError(null);
    onMutate(
      { op: "rename_key", key: detail.key, newKey: trimmed, overwrite: renameOverwrite },
      trimmed,
    );
  };

  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
      {/* 头部：键名、类型徽章、元信息与快捷操作 */}
      <div className="flex shrink-0 flex-col gap-2.5 border-b border-neutral-200 px-4 py-3 dark:border-neutral-800">
        <div className="flex flex-wrap items-center gap-2">
          <span
            className={cn(
              "rounded px-1.5 py-0.5 font-mono text-[11px] font-semibold uppercase",
              REDIS_TYPE_BADGE[detail.keyType] ?? "bg-neutral-200 text-neutral-700",
            )}
          >
            {detail.keyType}
          </span>
          <h2
            className="min-w-0 flex-1 truncate font-mono text-sm font-semibold text-neutral-900 dark:text-neutral-100"
            title={detail.key}
            data-redis-detail-key
          >
            {detail.key}
          </h2>
          <Button size="sm" onClick={onRefresh} disabled={loading || submitting}>
            <RefreshCw className={cn("h-3.5 w-3.5", loading && "animate-spin")} aria-hidden />
            刷新
          </Button>
          {!readOnly && (
            <>
              <Button
                size="sm"
                onClick={() => {
                  setRenaming((v) => !v);
                  setNewKeyName(detail.key);
                  setLocalError(null);
                }}
                disabled={submitting}
                data-redis-rename-toggle
              >
                <Edit3 className="h-3.5 w-3.5" aria-hidden />
                重命名
              </Button>
              <Button
                size="sm"
                className="border-red-300 text-red-700 hover:bg-red-50 dark:border-red-900/60 dark:text-red-400 dark:hover:bg-red-950/40"
                onClick={() => onMutate({ op: "delete_key", key: detail.key })}
                disabled={submitting}
                data-redis-delete-key
              >
                <Trash2 className="h-3.5 w-3.5" aria-hidden />
                删除键
              </Button>
            </>
          )}
        </div>

        {/* 元信息与 TTL 控件 */}
        <div className="flex flex-wrap items-center gap-x-4 gap-y-2 text-xs text-neutral-500 dark:text-neutral-400">
          <span className="inline-flex items-center gap-1 tabular-nums">
            <Clock className="h-3.5 w-3.5" aria-hidden />
            TTL：{formatTtl(detail.ttlSecs)}
          </span>
          {detail.encoding && <span>编码：{detail.encoding}</span>}
          {detail.memoryBytes !== undefined && (
            <span className="tabular-nums">内存：{formatBytes(detail.memoryBytes)}</span>
          )}
          {!readOnly && (
            <div className="ml-auto flex items-center gap-1.5">
              <Input
                value={ttlDraft}
                onChange={(event) => setTtlDraft(event.target.value)}
                placeholder="秒（空=永久）"
                inputMode="numeric"
                className="h-7 w-28 font-mono text-xs"
                aria-label="设置过期秒数"
                disabled={submitting}
                data-redis-ttl-input
              />
              <Button size="sm" onClick={applyTtl} disabled={submitting} data-redis-ttl-apply>
                设 TTL
              </Button>
              {detail.ttlSecs >= 0 && (
                <Button
                  size="sm"
                  onClick={() => onMutate({ op: "set_ttl", key: detail.key, ttlSecs: null })}
                  disabled={submitting}
                  data-redis-ttl-persist
                >
                  永不过期
                </Button>
              )}
            </div>
          )}
        </div>

        {ttlError && <Alert>{ttlError}</Alert>}
        {localError && <Alert>{localError}</Alert>}

        {renaming && !readOnly && (
          <div className="flex flex-wrap items-center gap-2 rounded-md border border-neutral-200 bg-neutral-50 p-2.5 dark:border-neutral-800 dark:bg-neutral-900/60">
            <Input
              value={newKeyName}
              onChange={(event) => setNewKeyName(event.target.value)}
              placeholder="输入新键名"
              className="h-7 min-w-48 flex-1 font-mono text-xs"
              spellCheck={false}
              data-redis-rename-input
            />
            <label className="flex items-center gap-1.5 text-xs text-neutral-600 dark:text-neutral-300">
              <input
                type="checkbox"
                checked={renameOverwrite}
                onChange={(event) => setRenameOverwrite(event.target.checked)}
              />
              允许覆盖已有键（高风险 L2）
            </label>
            <Button
              size="sm"
              variant="primary"
              onClick={applyRename}
              disabled={submitting}
              data-redis-rename-submit
            >
              确认重命名
            </Button>
          </div>
        )}
      </div>

      {/* 主体：按数据类型展示与编辑 */}
      <div className="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto p-4">
        {detail.value.kind === "string" && (
          <div className="flex min-h-0 flex-1 flex-col gap-2.5">
            <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-neutral-500">
              <span className="tabular-nums">
                大小：{formatBytes(detail.value.bytes)}
                {detail.value.binary ? " · 二进制内容（仅预览，禁止文本覆写）" : ""}
                {detail.value.truncated ? " · 内容超 256 KiB 已截断（禁止文本覆写以防丢数据）" : ""}
              </span>
              <div className="flex items-center gap-2">
                {formattedJson && (
                  <Button size="sm" onClick={() => setPrettyJson((v) => !v)} data-redis-json-toggle>
                    <Braces className="h-3.5 w-3.5" aria-hidden />
                    {prettyJson ? "切换原文编辑" : "JSON 格式化预览"}
                  </Button>
                )}
                {!readOnly && !detail.value.binary && !detail.value.truncated && !prettyJson && (
                  <Button
                    size="sm"
                    variant="primary"
                    disabled={submitting || stringDraft === detail.value.text}
                    onClick={() =>
                      onMutate({
                        op: "set_string",
                        key: detail.key,
                        value: stringDraft,
                        keepTtl: true,
                      })
                    }
                    data-redis-string-save
                  >
                    <Save className="h-3.5 w-3.5" aria-hidden />
                    保存修改
                  </Button>
                )}
              </div>
            </div>
            {prettyJson && formattedJson ? (
              <pre className="min-h-48 flex-1 overflow-auto rounded-md border border-neutral-200 bg-neutral-50 p-3 font-mono text-xs leading-5 dark:border-neutral-800 dark:bg-neutral-900/60">
                {formattedJson}
              </pre>
            ) : (
              <TextArea
                rows={12}
                value={stringDraft}
                readOnly={readOnly || detail.value.binary || detail.value.truncated}
                onChange={(event) => setStringDraft(event.target.value)}
                className="min-h-48 flex-1 font-mono text-xs leading-5"
                spellCheck={false}
                data-redis-string-editor
              />
            )}
          </div>
        )}

        {detail.value.kind === "hash" && (
          <div className="flex flex-col gap-3">
            <div className="flex items-center justify-between text-xs text-neutral-500">
              <span className="tabular-nums">
                共 {detail.value.total} 个字段
                {detail.value.truncated ? `（当前展示前 ${detail.value.entries.length} 个）` : ""}
              </span>
            </div>
            {!readOnly && (
              <div className="flex flex-wrap items-center gap-2 rounded-md border border-neutral-200 bg-neutral-50/80 p-2.5 dark:border-neutral-800 dark:bg-neutral-900/50">
                <Input
                  value={hashField}
                  onChange={(event) => setHashField(event.target.value)}
                  placeholder="字段名（已有字段将覆盖）"
                  className="h-7 w-44 font-mono text-xs"
                  spellCheck={false}
                  data-redis-hash-field
                />
                <Input
                  value={hashValue}
                  onChange={(event) => setHashValue(event.target.value)}
                  placeholder="字段值"
                  className="h-7 min-w-44 flex-1 font-mono text-xs"
                  spellCheck={false}
                  data-redis-hash-value
                />
                <Button
                  size="sm"
                  variant="primary"
                  disabled={submitting || hashField.length === 0}
                  onClick={() =>
                    onMutate({
                      op: "hash_set",
                      key: detail.key,
                      field: hashField,
                      value: hashValue,
                    })
                  }
                  data-redis-hash-save
                >
                  <Plus className="h-3.5 w-3.5" aria-hidden />
                  写入字段
                </Button>
              </div>
            )}
            <div className="overflow-hidden rounded-md border border-neutral-200 dark:border-neutral-800">
              <table className="w-full border-collapse text-left font-mono text-xs">
                <thead className="bg-neutral-50 text-neutral-500 dark:bg-neutral-900">
                  <tr>
                    <th className="w-1/3 border-b border-neutral-200 px-3 py-1.5 font-medium dark:border-neutral-800">
                      Field
                    </th>
                    <th className="border-b border-neutral-200 px-3 py-1.5 font-medium dark:border-neutral-800">
                      Value
                    </th>
                    {!readOnly && (
                      <th className="w-24 border-b border-neutral-200 px-2 py-1.5 text-right font-medium dark:border-neutral-800">
                        操作
                      </th>
                    )}
                  </tr>
                </thead>
                <tbody className="divide-y divide-neutral-100 dark:divide-neutral-800/80">
                  {detail.value.entries.map((entry) => (
                    <tr
                      key={entry.field}
                      className="hover:bg-neutral-50/70 dark:hover:bg-neutral-900/40"
                    >
                      <td className="px-3 py-1.5 align-top font-medium break-all text-neutral-800 dark:text-neutral-200">
                        {entry.field}
                      </td>
                      <td className="px-3 py-1.5 align-top break-all text-neutral-700 dark:text-neutral-300">
                        {entry.value}
                      </td>
                      {!readOnly && (
                        <td className="px-2 py-1.5 text-right align-top">
                          {entry.fieldBinary ? (
                            <span
                              className="text-[11px] text-neutral-400"
                              title="非 UTF-8 字段名暂不支持图形化操作"
                            >
                              二进制
                            </span>
                          ) : (
                            <div className="inline-flex items-center gap-1">
                              {!entry.binary && (
                                <button
                                  type="button"
                                  disabled={submitting}
                                  className="rounded px-1.5 py-0.5 text-[11px] text-blue-600 hover:bg-blue-50 disabled:opacity-40 dark:text-blue-400 dark:hover:bg-blue-950/40"
                                  onClick={() => {
                                    setHashField(entry.field);
                                    setHashValue(entry.value);
                                  }}
                                >
                                  编辑
                                </button>
                              )}
                              <button
                                type="button"
                                disabled={submitting}
                                className="rounded px-1.5 py-0.5 text-[11px] text-red-600 hover:bg-red-50 disabled:opacity-40 dark:text-red-400 dark:hover:bg-red-950/40"
                                onClick={() =>
                                  onMutate({
                                    op: "hash_delete",
                                    key: detail.key,
                                    field: entry.field,
                                  })
                                }
                              >
                                删
                              </button>
                            </div>
                          )}
                        </td>
                      )}
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </div>
        )}

        {detail.value.kind === "list" && (
          <div className="flex flex-col gap-3">
            <div className="text-xs text-neutral-500 tabular-nums">
              共 {detail.value.total} 项
              {detail.value.truncated ? `（当前展示前 ${detail.value.items.length} 项）` : ""}
            </div>
            {!readOnly && (
              <div className="flex flex-wrap items-center gap-2 rounded-md border border-neutral-200 bg-neutral-50/80 p-2.5 dark:border-neutral-800 dark:bg-neutral-900/50">
                <Input
                  value={listValue}
                  onChange={(event) => setListValue(event.target.value)}
                  placeholder="新元素内容"
                  className="h-7 min-w-48 flex-1 font-mono text-xs"
                  spellCheck={false}
                  data-redis-list-input
                />
                <label className="flex items-center gap-1.5 text-xs text-neutral-600 dark:text-neutral-300">
                  <input
                    type="checkbox"
                    checked={listHead}
                    onChange={(event) => setListHead(event.target.checked)}
                  />
                  插到头部（LPUSH）
                </label>
                <Button
                  size="sm"
                  variant="primary"
                  disabled={submitting || listValue === ""}
                  onClick={() =>
                    onMutate({
                      op: "list_push",
                      key: detail.key,
                      value: listValue,
                      head: listHead,
                    })
                  }
                  data-redis-list-push
                >
                  <Plus className="h-3.5 w-3.5" aria-hidden />
                  追加
                </Button>
              </div>
            )}
            <div className="overflow-hidden rounded-md border border-neutral-200 dark:border-neutral-800">
              <table className="w-full border-collapse text-left font-mono text-xs">
                <thead className="bg-neutral-50 text-neutral-500 dark:bg-neutral-900">
                  <tr>
                    <th className="w-16 border-b border-neutral-200 px-3 py-1.5 font-medium dark:border-neutral-800">
                      #
                    </th>
                    <th className="border-b border-neutral-200 px-3 py-1.5 font-medium dark:border-neutral-800">
                      元素
                    </th>
                    {!readOnly && (
                      <th className="w-28 border-b border-neutral-200 px-2 py-1.5 text-right font-medium dark:border-neutral-800">
                        操作
                      </th>
                    )}
                  </tr>
                </thead>
                <tbody className="divide-y divide-neutral-100 dark:divide-neutral-800/80">
                  {detail.value.items.map((item) => (
                    <tr key={item.index}>
                      <td className="px-3 py-1.5 text-neutral-400 tabular-nums">{item.index}</td>
                      <td className="px-3 py-1.5 break-all">
                        {editingListIndex === item.index ? (
                          <div className="flex items-center gap-1.5">
                            <Input
                              value={editingListValue}
                              onChange={(event) => setEditingListValue(event.target.value)}
                              className="h-7 flex-1 font-mono text-xs"
                            />
                            <Button
                              size="sm"
                              variant="primary"
                              disabled={submitting}
                              onClick={() => {
                                onMutate({
                                  op: "list_set",
                                  key: detail.key,
                                  index: item.index,
                                  value: editingListValue,
                                });
                              }}
                            >
                              保存
                            </Button>
                            <Button
                              size="sm"
                              disabled={submitting}
                              onClick={() => setEditingListIndex(null)}
                            >
                              取消
                            </Button>
                          </div>
                        ) : (
                          item.value
                        )}
                      </td>
                      {!readOnly && (
                        <td className="px-2 py-1.5 text-right">
                          {item.binary ? (
                            <span
                              className="text-[11px] text-neutral-400"
                              title="非 UTF-8 元素暂不支持图形化编辑或按值移除"
                            >
                              二进制
                            </span>
                          ) : (
                            <div className="inline-flex items-center gap-1">
                              {editingListIndex !== item.index && (
                                <button
                                  type="button"
                                  disabled={submitting}
                                  className="rounded px-1.5 py-0.5 text-[11px] text-blue-600 hover:bg-blue-50 disabled:opacity-40 dark:text-blue-400 dark:hover:bg-blue-950/40"
                                  onClick={() => {
                                    setEditingListIndex(item.index);
                                    setEditingListValue(item.value);
                                  }}
                                >
                                  编辑
                                </button>
                              )}
                              <button
                                type="button"
                                disabled={submitting}
                                title="按值移除首个匹配项（LREM key 1 value）"
                                className="rounded px-1.5 py-0.5 text-[11px] text-red-600 hover:bg-red-50 disabled:opacity-40 dark:text-red-400 dark:hover:bg-red-950/40"
                                onClick={() =>
                                  onMutate({
                                    op: "list_remove",
                                    key: detail.key,
                                    value: item.value,
                                  })
                                }
                              >
                                删
                              </button>
                            </div>
                          )}
                        </td>
                      )}
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </div>
        )}

        {detail.value.kind === "set" && (
          <div className="flex flex-col gap-3">
            <div className="text-xs text-neutral-500 tabular-nums">
              共 {detail.value.total} 个成员
              {detail.value.truncated ? `（当前展示前 ${detail.value.members.length} 个）` : ""}
            </div>
            {!readOnly && (
              <div className="flex items-center gap-2 rounded-md border border-neutral-200 bg-neutral-50/80 p-2.5 dark:border-neutral-800 dark:bg-neutral-900/50">
                <Input
                  value={setMember}
                  onChange={(event) => setSetMember(event.target.value)}
                  placeholder="新成员值"
                  className="h-7 flex-1 font-mono text-xs"
                  spellCheck={false}
                  data-redis-set-input
                />
                <Button
                  size="sm"
                  variant="primary"
                  disabled={submitting || setMember === ""}
                  onClick={() => onMutate({ op: "set_add", key: detail.key, member: setMember })}
                  data-redis-set-add
                >
                  <Plus className="h-3.5 w-3.5" aria-hidden />
                  添加成员
                </Button>
              </div>
            )}
            <ul className="divide-y divide-neutral-100 rounded-md border border-neutral-200 font-mono text-xs dark:divide-neutral-800/80 dark:border-neutral-800">
              {detail.value.members.map((member, idx) => (
                <li
                  key={`${member.value}-${idx}`}
                  className="flex items-center justify-between gap-2 px-3 py-1.5 hover:bg-neutral-50/70 dark:hover:bg-neutral-900/40"
                >
                  <span className="break-all">{member.value}</span>
                  {!readOnly &&
                    (member.binary ? (
                      <span
                        className="shrink-0 text-[11px] text-neutral-400"
                        title="非 UTF-8 成员暂不支持图形化移除"
                      >
                        二进制
                      </span>
                    ) : (
                      <button
                        type="button"
                        disabled={submitting}
                        className="shrink-0 rounded px-1.5 py-0.5 text-[11px] text-red-600 hover:bg-red-50 disabled:opacity-40 dark:text-red-400 dark:hover:bg-red-950/40"
                        onClick={() =>
                          onMutate({ op: "set_remove", key: detail.key, member: member.value })
                        }
                      >
                        移除
                      </button>
                    ))}
                </li>
              ))}
            </ul>
          </div>
        )}

        {detail.value.kind === "zset" && (
          <div className="flex flex-col gap-3">
            <div className="text-xs text-neutral-500 tabular-nums">
              共 {detail.value.total} 个成员
              {detail.value.truncated ? `（当前展示前 ${detail.value.entries.length} 个）` : ""}
            </div>
            {!readOnly && (
              <div className="flex flex-wrap items-center gap-2 rounded-md border border-neutral-200 bg-neutral-50/80 p-2.5 dark:border-neutral-800 dark:bg-neutral-900/50">
                <Input
                  value={zsetMember}
                  onChange={(event) => setZsetMember(event.target.value)}
                  placeholder="成员名（已有成员将更新分值）"
                  className="h-7 min-w-44 flex-1 font-mono text-xs"
                  spellCheck={false}
                  data-redis-zset-member
                />
                <Input
                  value={zsetScore}
                  onChange={(event) => setZsetScore(event.target.value)}
                  placeholder="Score"
                  inputMode="decimal"
                  className="h-7 w-28 font-mono text-xs"
                  data-redis-zset-score
                />
                <Button
                  size="sm"
                  variant="primary"
                  disabled={submitting || zsetMember === ""}
                  onClick={() => {
                    const parsed = parseFiniteScore(zsetScore);
                    if (parsed === null) {
                      setLocalError("分值必须是合法数值");
                      return;
                    }
                    setLocalError(null);
                    onMutate({
                      op: "zset_add",
                      key: detail.key,
                      member: zsetMember,
                      score: parsed,
                    });
                  }}
                  data-redis-zset-add
                >
                  <Plus className="h-3.5 w-3.5" aria-hidden />
                  写入成员
                </Button>
              </div>
            )}
            <div className="overflow-hidden rounded-md border border-neutral-200 dark:border-neutral-800">
              <table className="w-full border-collapse text-left font-mono text-xs">
                <thead className="bg-neutral-50 text-neutral-500 dark:bg-neutral-900">
                  <tr>
                    <th className="w-28 border-b border-neutral-200 px-3 py-1.5 font-medium dark:border-neutral-800">
                      Score
                    </th>
                    <th className="border-b border-neutral-200 px-3 py-1.5 font-medium dark:border-neutral-800">
                      Member
                    </th>
                    {!readOnly && (
                      <th className="w-24 border-b border-neutral-200 px-2 py-1.5 text-right font-medium dark:border-neutral-800">
                        操作
                      </th>
                    )}
                  </tr>
                </thead>
                <tbody className="divide-y divide-neutral-100 dark:divide-neutral-800/80">
                  {detail.value.entries.map((entry) => (
                    <tr key={entry.member}>
                      <td className="px-3 py-1.5 text-amber-700 tabular-nums dark:text-amber-300">
                        {entry.score}
                      </td>
                      <td className="px-3 py-1.5 break-all">{entry.member}</td>
                      {!readOnly && (
                        <td className="px-2 py-1.5 text-right">
                          {entry.binary ? (
                            <span
                              className="text-[11px] text-neutral-400"
                              title="非 UTF-8 成员暂不支持图形化编辑或移除"
                            >
                              二进制
                            </span>
                          ) : (
                            <div className="inline-flex items-center gap-1">
                              <button
                                type="button"
                                disabled={submitting}
                                className="rounded px-1.5 py-0.5 text-[11px] text-blue-600 hover:bg-blue-50 disabled:opacity-40 dark:text-blue-400 dark:hover:bg-blue-950/40"
                                onClick={() => {
                                  setZsetMember(entry.member);
                                  setZsetScore(entry.score);
                                }}
                              >
                                改分
                              </button>
                              <button
                                type="button"
                                disabled={submitting}
                                className="rounded px-1.5 py-0.5 text-[11px] text-red-600 hover:bg-red-50 disabled:opacity-40 dark:text-red-400 dark:hover:bg-red-950/40"
                                onClick={() =>
                                  onMutate({
                                    op: "zset_remove",
                                    key: detail.key,
                                    member: entry.member,
                                  })
                                }
                              >
                                删
                              </button>
                            </div>
                          )}
                        </td>
                      )}
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </div>
        )}

        {detail.value.kind === "stream" && (
          <div className="flex flex-col gap-3">
            <div className="text-xs text-neutral-500 tabular-nums">
              共 {detail.value.total} 条流消息（只读浏览；写入请使用安全控制台 XADD）
            </div>
            <div className="flex flex-col gap-2">
              {detail.value.entries.map((entry) => (
                <div
                  key={entry.id}
                  className="rounded-md border border-neutral-200 p-2.5 font-mono text-xs dark:border-neutral-800"
                >
                  <div className="mb-1.5 font-semibold text-pink-700 dark:text-pink-300">
                    {entry.id}
                  </div>
                  <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1">
                    {entry.fields.map((f, idx) => (
                      <div key={`${f.field}-${idx}`} className="contents">
                        <dt className="text-neutral-500">{f.field}</dt>
                        <dd className="break-all text-neutral-800 dark:text-neutral-200">
                          {f.value}
                        </dd>
                      </div>
                    ))}
                  </dl>
                </div>
              ))}
            </div>
          </div>
        )}

        {detail.value.kind === "unknown" && (
          <Alert tone="info">
            键类型为 {detail.value.rawType}，暂不支持图形化编辑器，请在安全控制台使用只读命令查看。
          </Alert>
        )}
      </div>
    </div>
  );
}
