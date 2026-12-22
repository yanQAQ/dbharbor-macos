import { shortcuts } from "@/lib/platform";
import {
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
  type ReactNode,
} from "react";
import {
  ArrowUpRight,
  LoaderCircle,
  MessageSquarePlus,
  Send,
  Sparkles,
  Square,
  Table2,
  Trash2,
} from "@/components/ui/icons";
import { requestRefresh, useFocusChatEffect } from "@/app/events";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { IconButton } from "@/components/ui/IconButton";
import { ConfirmDialog } from "@/components/ui/Modal";
import { Input, Select, TextArea, Toggle } from "@/components/ui/controls";
import { ensureConnected } from "@/features/editor/run";
import { hostOf } from "@/features/settings/providers";
import { ConfirmCard } from "@/features/safety/ConfirmCard";
import { toastExecuted } from "@/features/safety/undo";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import {
  isSqlKind,
  type ConversationSummary,
  type ProviderView,
  type SchemaGroup,
  type StoredMessage,
} from "@/lib/types";
import { useLoader } from "@/lib/useLoader";
import { useChatStore, type LiveItem, type SessionDetail } from "@/stores/chat";
import { useConnectionsStore } from "@/stores/connections";
import { toast } from "@/stores/toast";
import { useUiStore } from "@/stores/ui";
import { useWorkspaceStore } from "@/stores/workspace";
import { Markdown } from "./Markdown";
import { ToolCard } from "./ToolCard";
import { QUICK_PROMPTS } from "./quickPrompts";

function unfinishedQuestion(messages: StoredMessage[]): string | null {
  for (let i = messages.length - 1; i >= 0; i--) {
    const message = messages[i];
    if (message?.role === "assistant" && message.kind === "answer") break;
    if (message?.role === "user") return message.text;
  }
  return null;
}

function ago(millis: number): string {
  const minutes = Math.round((Date.now() - millis) / 60_000);
  if (minutes < 1) return "刚刚";
  if (minutes < 60) return `${minutes} 分钟前`;
  const hours = Math.round(minutes / 60);
  if (hours < 24) return `${hours} 小时前`;
  const days = Math.round(hours / 24);
  return days < 30 ? `${days} 天前` : formatDay(millis);
}

function formatDay(millis: number): string {
  const time = new Date(millis);
  return `${time.getFullYear()}-${String(time.getMonth() + 1).padStart(2, "0")}-${String(
    time.getDate(),
  ).padStart(2, "0")}`;
}

const EXAMPLES: readonly string[] = ["看看有哪些表", "梳理表之间的关联", "找出可能缺少索引的列"];

/**
 * AI 助手（PLAN 5.4）。这里能做的事只有三样：发起一轮对话、把确认卡片上的决定告诉后端、中止。
 * 写操作在这页上只有一个出口——确认卡片上的"执行"（ConfirmCard → safetyConfirm）。
 */
export function ChatView() {
  const connections = useConnectionsStore((state) => state.connections);
  const connectionsLoaded = useConnectionsStore((state) => state.loaded);
  const loadConnections = useConnectionsStore((state) => state.load);
  const activeConnection = useWorkspaceStore((state) => state.activeId);
  const connectionId = useChatStore((state) => state.connectionId);
  const setConnection = useChatStore((state) => state.setConnection);
  const conversationId = useChatStore((state) => state.conversationId);
  const conversations = useChatStore((state) => state.conversations);
  const refreshConversations = useChatStore((state) => state.refreshConversations);
  const newConversation = useChatStore((state) => state.newConversation);
  const deleteConversation = useChatStore((state) => state.deleteConversation);
  const messages = useChatStore((state) => state.messages);
  const liveConversationId = useChatStore((state) => state.liveConversationId);
  const retryText = useChatStore((state) => state.retryText);
  const running = useChatStore((state) => state.running);
  const awaiting = useChatStore((state) => state.awaiting);
  const context = useChatStore((state) => state.context);
  const warning = useChatStore((state) => state.warning);
  const error = useChatStore((state) => state.error);
  const schemaTables = useChatStore((state) => state.schemaTables);
  const send = useChatStore((state) => state.send);
  const cancel = useChatStore((state) => state.cancel);
  const decide = useChatStore((state) => state.decide);

  const [draft, setDraft] = useState("");
  const [search, setSearch] = useState("");
  const [hits, setHits] = useState<ConversationSummary[] | null>(null);
  const [schemaOpen, setSchemaOpen] = useState(false);
  const [deleting, setDeleting] = useState<ConversationSummary | null>(null);
  /** 确认卡片上点了"执行"却没成功时的原因：关掉卡片时如实告诉模型。 */
  const [cardFailure, setCardFailure] = useState<string | null>(null);

  useEffect(() => {
    if (!useConnectionsStore.getState().loaded) void loadConnections();
  }, [loadConnections]);

  // ⌘L：光标放到输入框里
  useFocusChatEffect(() => document.getElementById("chat-input")?.focus());

  // 没选过连接时跟着"连接"视图的当前 SQL 标签；没有就取第一条 SQL 连接（AI 助手目前面向 SQL 数据源）
  const sqlConnections = useMemo(
    () => connections.filter((item) => isSqlKind(item.kind)),
    [connections],
  );
  const activeIsSql =
    activeConnection !== null && sqlConnections.some((item) => item.id === activeConnection);
  const fallback = (activeIsSql ? activeConnection : null) ?? sqlConnections[0]?.id ?? null;
  const current =
    connectionId !== null && sqlConnections.some((item) => item.id === connectionId)
      ? connectionId
      : fallback;
  useEffect(() => {
    if (!connectionsLoaded) return;
    if (connectionId === null) {
      if (fallback) void setConnection(fallback);
    } else if (!sqlConnections.some((item) => item.id === connectionId)) {
      void setConnection(fallback);
    }
  }, [connectionsLoaded, connectionId, fallback, setConnection, sqlConnections]);

  useEffect(() => void setCardFailure(null), [awaiting]);

  const providers = useLoader(() => ipc.listProviders(), "chat-providers");
  const provider: ProviderView | null =
    providers.data?.find((candidate) => candidate.isDefault) ?? providers.data?.[0] ?? null;
  const preferences = useLoader(
    () => (current ? ipc.chatPreferences(current) : Promise.resolve({ sampleData: false })),
    `chat-preferences|${current}`,
  );
  const rowLimit = useLoader(
    () => (current ? ipc.chatRowLimit(current) : Promise.resolve(200)),
    `chat-row-limit|${current}`,
  );
  // 查看本机历史无需连接数据库。仅在展开面板时枚举表，避免大库拖慢对话恢复。
  const schema = useLoader<SchemaGroup[]>(async (signal) => {
    if (!current || !schemaOpen) return [];
    await ensureConnected(current);
    return signal.aborted ? [] : ipc.chatSchemaOptions(current);
  }, `chat-schema|${current}|${schemaOpen}`);

  // 搜索对话：输入停下来再查
  useEffect(() => {
    const needle = search.trim();
    if (!needle) {
      setHits(null);
      return;
    }
    let cancelled = false;
    const timer = window.setTimeout(() => {
      const id = useChatStore.getState().connectionId;
      if (!id) return;
      ipc
        .chatSearch(id, needle)
        .then((found) => {
          if (!cancelled) setHits(found);
        })
        .catch((err: unknown) => toast(errorMessage(err), "error"));
    }, 250);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [search, connectionId]);

  const listed = hits ?? conversations;
  const retry = running ? null : (retryText ?? unfinishedQuestion(messages));

  const pickConnection = (id: string): void => {
    setHits(null);
    setDraft("");
    setSchemaOpen(false);
    void setConnection(id);
  };

  const submit = (text: string): void => {
    const content = text.trim();
    if (!content || running || !current) return;
    if (!provider) {
      toast(
        providers.loading
          ? "正在读取 AI 渠道，稍等一下再发送"
          : "还没有 AI 渠道：先到设置里添加一个",
        "error",
      );
      return;
    }
    setDraft("");
    // 连接没打开、渠道不可用这些都由 send 处理：它在 store 里把这一轮标成进行中
    void send(content, provider);
  };

  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>): void => {
    if (event.key === "Enter" && !event.shiftKey && !event.nativeEvent.isComposing) {
      event.preventDefault();
      submit(draft);
    }
  };

  const followUp = useCallback((prompt: string): void => {
    setDraft(prompt);
    document.getElementById("chat-input")?.focus();
  }, []);

  const runPrompt = (id: (typeof QUICK_PROMPTS)[number]["id"]): void => {
    const prompt = QUICK_PROMPTS.find((candidate) => candidate.id === id)?.build(
      schemaTables[0] ?? null,
    );
    if (!prompt) return;
    if ("problem" in prompt) toast(prompt.problem, "info");
    else followUp(prompt.prompt);
  };

  const card = awaiting?.proposal ?? null;

  return (
    <div className="flex h-full min-h-0" data-chat-view>
      {/* 对话历史：按连接保存 */}
      <aside className="chat-history flex w-52 shrink-0 flex-col bg-neutral-50 dark:bg-neutral-950/40">
        <div className="flex items-center gap-2 px-3 pt-3 pb-1">
          <Button variant="primary" className="w-full" onClick={newConversation} data-chat-new>
            <MessageSquarePlus className="h-3.5 w-3.5" aria-hidden />
            新对话
          </Button>
        </div>
        <div className="px-3 py-2">
          <Input
            value={search}
            onChange={(event) => setSearch(event.target.value)}
            className="w-full"
            placeholder="搜索对话"
            aria-label="搜索对话"
          />
        </div>
        <div className="min-h-0 flex-1 overflow-y-auto p-2" data-chat-history>
          {listed.length === 0 ? (
            <p className="px-2 py-3 text-xs text-neutral-500 dark:text-neutral-400">
              {search.trim() ? "没有搜到的对话" : "这条连接上还没有对话"}
            </p>
          ) : (
            <ConversationList listed={listed} onDelete={setDeleting} />
          )}
        </div>
      </aside>

      <section className="flex min-w-0 flex-1 flex-col">
        <header className="flex shrink-0 flex-wrap items-center gap-x-4 gap-y-2 border-b border-neutral-200 px-4 py-2 dark:border-neutral-800">
          <Select
            value={current ?? ""}
            onChange={(event) => void pickConnection(event.target.value)}
            aria-label="AI 助手使用的连接"
          >
            {sqlConnections.length === 0 && <option value="">还没有 SQL 连接</option>}
            {sqlConnections.map((connection) => (
              <option key={connection.id} value={connection.id}>
                {connection.name}
              </option>
            ))}
          </Select>

          <div className="flex min-w-0 items-center gap-2 text-xs text-neutral-500 dark:text-neutral-400">
            <span data-chat-provider>
              {provider
                ? `${provider.name} · ${provider.model}`
                : providers.loading
                  ? "正在读取 AI 渠道…"
                  : "没有可用的 AI 渠道"}
            </span>
            {provider && hostOf(provider.baseUrl) && (
              <span
                className="rounded bg-neutral-100 px-1.5 py-0.5 font-mono dark:bg-neutral-800"
                data-chat-host
              >
                请求发往 {hostOf(provider.baseUrl)}
              </span>
            )}
            {provider && !provider.tools && (
              <span title="这个渠道没有启用工具调用：模型用带标记的代码块表达意图，走的仍是同一套闸门">
                代码块协议
              </span>
            )}
          </div>

          <div className="ml-auto flex items-center gap-4">
            {context && context.availableTokens > 0 && (
              <span
                className="text-xs text-neutral-500 dark:text-neutral-400"
                title="上次请求的输入估算和单次输入容量。窗口不足时会先省略较早的对话，不影响本地记录。"
                data-chat-context
              >
                单次上下文约 {context.estimatedInputTokens.toLocaleString("zh-CN")} /{" "}
                {context.availableTokens.toLocaleString("zh-CN")} tokens
                {context.droppedTurns > 0 && ` · 已省略较早的 ${context.droppedTurns} 轮`}
              </span>
            )}
            <Button
              size="sm"
              variant={schemaOpen ? "primary" : "secondary"}
              onClick={() => setSchemaOpen((open) => !open)}
              data-chat-schema-toggle
            >
              <Table2 className="h-3.5 w-3.5" aria-hidden />
              表结构{schemaTables.length > 0 && `（${schemaTables.length}）`}
            </Button>
          </div>
        </header>

        {providers.error && (
          <div className="px-4 pt-2">
            <Alert
              action={
                <Button size="sm" onClick={() => providers.reload()}>
                  重试
                </Button>
              }
            >
              {providers.error.message}
            </Alert>
          </div>
        )}
        {!providers.data && providers.loading && (
          <p className="px-4 pt-2 text-xs text-neutral-500">正在读取 AI 渠道…</p>
        )}
        {providers.data && !provider && (
          <div className="px-4 pt-2">
            <Alert
              tone="info"
              action={
                <Button size="sm" onClick={() => useUiStore.getState().openChannels()}>
                  配置 AI 渠道
                </Button>
              }
            >
              还没有 AI 渠道。添加一个之后就能在这里用自然语言查数据。
            </Alert>
          </div>
        )}
        {warning && (
          <div className="px-4 pt-2">
            <Alert tone="warning">{warning}</Alert>
          </div>
        )}
        {error && (
          // 标记挂在外面的 div 上：Alert 不往外传 data-* 属性
          <div className="px-4 pt-2" data-chat-error>
            <Alert>{error}</Alert>
          </div>
        )}

        {/* 示例数据：默认关闭，打开时有醒目提示 */}
        <div className="flex shrink-0 flex-wrap items-center gap-x-6 gap-y-1 px-4 py-2">
          <div className="min-w-64">
            <Toggle
              checked={preferences.fresh && preferences.data?.sampleData === true}
              onChange={(checked) => {
                if (!current) return;
                ipc
                  .chatSetSampleData(current, checked)
                  .then(() => preferences.reload())
                  .catch((err: unknown) => toast(errorMessage(err), "error"));
              }}
              disabled={!current || !preferences.fresh || preferences.data === null}
              label="允许发送示例数据"
              description="关闭时只发送表的结构；AI 主动查询的结果照常回传"
            />
          </div>
          {preferences.fresh && preferences.data?.sampleData && (
            <div className="flex-1" data-chat-sample-warning>
              <Alert tone="warning" className="py-1.5">
                已打开：AI 可以主动读取每张表的前几行，示例数据会发往
                {provider && hostOf(provider.baseUrl) ? ` ${hostOf(provider.baseUrl)} ` : "渠道"}
                ——只在你信任这个渠道时打开。
              </Alert>
            </div>
          )}
        </div>

        <MessageStream
          key={conversationId ?? "new"}
          conversationId={conversationId}
          connectionId={current}
          onFollowUp={followUp}
        />

        {/* 输入区 */}
        <footer className="composer shrink-0 px-5 pb-4">
          <div className="mx-auto flex max-w-3xl flex-col gap-2">
            {running && <TurnProgress other={conversationId !== liveConversationId} />}
            {retry && (
              <div
                className="flex flex-wrap items-center gap-2 text-xs text-neutral-500 dark:text-neutral-400"
                data-chat-retry
              >
                <span>上一轮未完成。已确认的写入请先核对变更历史。</span>
                <Button
                  size="sm"
                  onClick={() => followUp(retry)}
                  disabled={!!draft.trim()}
                  title={draft.trim() ? "请先清空输入框" : "仅填入原问题，不自动发送"}
                >
                  找回原问题
                </Button>
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={() => useUiStore.getState().navigate("history")}
                >
                  变更历史
                </Button>
              </div>
            )}
            <div className="flex flex-wrap items-center gap-1">
              <Sparkles className="h-3.5 w-3.5 text-neutral-400" aria-hidden />
              {QUICK_PROMPTS.map((prompt) => (
                <Button
                  key={prompt.id}
                  size="sm"
                  variant="ghost"
                  title={prompt.title}
                  onClick={() => runPrompt(prompt.id)}
                  data-quick-prompt={prompt.id}
                >
                  {prompt.label}
                </Button>
              ))}
            </div>
            <div className="flex items-end gap-2">
              <TextArea
                id="chat-input"
                className="min-h-16 min-w-0 flex-1 resize-none"
                value={draft}
                onChange={(event) => setDraft(event.target.value)}
                onKeyDown={onKeyDown}
                placeholder={
                  current ? `输入问题或粘贴 SQL…（${shortcuts.shiftEnter} 换行）` : "先选择一条连接"
                }
                rows={Math.min(8, Math.max(2, draft.split("\n").length + 1))}
                disabled={!current}
                data-chat-input
              />
              {running ? (
                <Button variant="secondary" onClick={() => void cancel()} data-chat-stop>
                  <Square className="h-3.5 w-3.5" aria-hidden />
                  停止
                </Button>
              ) : (
                <Button
                  variant="primary"
                  onClick={() => submit(draft)}
                  disabled={!current || !provider || draft.trim() === ""}
                  data-chat-send
                >
                  <Send className="h-3.5 w-3.5" aria-hidden />
                  发送
                </Button>
              )}
            </div>
            <p className="text-[11px] leading-4 text-neutral-500 dark:text-neutral-400">
              AI 只能执行只读查询；写操作只能提议，执行与否由你在确认卡片上决定
              {rowLimit.data && ` · 一次查询最多带回 ${rowLimit.data} 行`}
              {schemaTables.length > 0 && ` · 随请求发送 ${schemaTables.length} 张表的结构`}
            </p>
          </div>
        </footer>
      </section>

      {/* Schema 勾选：只有勾选的表、只有结构会发给模型 */}
      {schemaOpen && (
        <aside className="flex w-64 shrink-0 flex-col border-l border-neutral-200 dark:border-neutral-800">
          <div className="flex items-center justify-between border-b border-neutral-200 px-3 py-2 dark:border-neutral-800">
            <span className="text-[13px] font-medium">随请求发送的表结构</span>
            <Button size="sm" variant="ghost" onClick={() => setSchemaOpen(false)}>
              收起
            </Button>
          </div>
          <p className="border-b border-neutral-200 px-3 py-2 text-[11px] leading-4 text-neutral-500 dark:border-neutral-800 dark:text-neutral-400">
            勾选的表结构会随问题发送。AI 还可以通过工具查看其他表的结构和查询结果。
          </p>
          <div className="min-h-0 flex-1 overflow-y-auto p-2" data-chat-schema>
            {schema.fresh && schema.error && <Alert>{schema.error.message}</Alert>}
            {(!schema.fresh || schema.loading) && <p className="text-xs">正在读取…</p>}
            {schema.fresh && !schema.error && schema.data && <SchemaTables groups={schema.data} />}
            {schema.fresh && !schema.error && schema.data && schema.data.length === 0 && (
              <p className="px-1 text-xs text-neutral-500">这条连接上没有表。</p>
            )}
          </div>
        </aside>
      )}

      {/* 写提议的确认卡片：与 SQL 编辑器、数据网格用的是同一个 */}
      {awaiting && card && (
        <ConfirmCard
          key={card.id}
          proposal={card}
          onDone={(report) => {
            if (current) toastExecuted(current, report, "AI 提议的写操作已执行");
            // 打开着的表要按写入后的数据重画
            requestRefresh();
            void decide({ decision: "confirmed", changeId: report.changeId }, card.id);
            void refreshConversations();
          }}
          onClose={() =>
            void decide(
              {
                decision: "rejected",
                reason: cardFailure
                  ? `用户点了执行，但没有成功：${cardFailure}`
                  : "用户关闭了确认卡片，没有执行",
              },
              card.id,
            )
          }
          onFailed={setCardFailure}
        />
      )}

      {deleting && (
        <ConfirmDialog
          title="删除这次对话？"
          description={`「${deleting.title || "（空）"}」会从对话历史里删掉。已经执行过的写操作不受影响，它们的记录仍在变更历史里。`}
          confirmLabel="删除"
          destructive
          onClose={() => setDeleting(null)}
          onConfirm={() => {
            setDeleting(null);
            void deleteConversation(deleting.id).catch((err: unknown) =>
              toast(errorMessage(err), "error"),
            );
          }}
        />
      )}
    </div>
  );
}

// 输入草稿时不重新生成整个对话列表和表结构树。
const ConversationList = memo(function ConversationList({
  listed,
  onDelete,
}: {
  listed: ConversationSummary[];
  onDelete: (conversation: ConversationSummary) => void;
}) {
  const conversationId = useChatStore((state) => state.conversationId);
  const openConversation = useChatStore((state) => state.openConversation);
  return (
    <ul className="flex flex-col gap-0.5">
      {listed.map((conversation) => (
        // 删除按钮与打开对话的按钮是并排的两个按钮（按钮里不能再套按钮）
        <li key={conversation.id} className="relative">
          <button
            type="button"
            onClick={() => void openConversation(conversation.id)}
            className={`flex w-full items-start gap-1 rounded-md py-1.5 pr-9 pl-2 text-left hover:bg-neutral-200/60 dark:hover:bg-neutral-800 ${
              conversation.id === conversationId ? "bg-[var(--tint)]" : ""
            }`}
            data-chat-conversation={conversation.id}
          >
            <span className="min-w-0 flex-1">
              <span className="block truncate text-[13px] text-neutral-800 dark:text-neutral-200">
                {conversation.title || "（空）"}
              </span>
              <span className="block text-[11px] text-neutral-500 dark:text-neutral-400">
                {conversation.messageCount} 条 · {ago(conversation.updatedAt)}
              </span>
            </span>
          </button>
          <IconButton
            label="删除这次对话"
            icon={Trash2}
            className="absolute top-1.5 right-1"
            onClick={() => onDelete(conversation)}
          />
        </li>
      ))}
    </ul>
  );
});

const SchemaTables = memo(function SchemaTables({ groups }: { groups: SchemaGroup[] }) {
  const schemaTables = useChatStore((state) => state.schemaTables);
  const toggleTable = useChatStore((state) => state.toggleTable);
  const selected = new Set(schemaTables);
  return groups.map((group) => (
    <div key={group.schema || "_"} className="mb-2">
      {group.schema && (
        <p className="px-1 py-0.5 font-mono text-[11px] text-neutral-500 dark:text-neutral-400">
          {group.schema}
        </p>
      )}
      <ul>
        {group.tables.map((table) => (
          <li key={table.name}>
            <label className="flex cursor-pointer items-center gap-2 rounded px-1 py-0.5 text-[13px] hover:bg-neutral-100 dark:hover:bg-neutral-800">
              <input
                type="checkbox"
                checked={selected.has(table.name)}
                onChange={() => toggleTable(table.name)}
                data-schema-table={table.name}
              />
              <span className="min-w-0 flex-1 truncate" title={table.name}>
                {table.name}
              </span>
              <span className="shrink-0 text-[11px] text-neutral-500 dark:text-neutral-400">
                {table.columns} 列
              </span>
            </label>
          </li>
        ))}
      </ul>
    </div>
  ));
});

function EmptyState({ onPick }: { onPick: (text: string) => void }) {
  return (
    <div className="mx-auto flex min-h-full max-w-3xl flex-col items-center justify-center gap-3 py-4 text-center">
      <div className="brand-symbol">
        <Sparkles size={26} aria-hidden />
      </div>
      <h2 className="text-xl font-semibold">想从数据库中了解什么？</h2>
      <p className="max-w-md text-[13px] leading-6 text-neutral-500 dark:text-neutral-400">
        可以从表结构、查询或索引开始。涉及写入时，需要你确认后才会执行。
      </p>
      <div className="mt-2 flex flex-wrap justify-center gap-2">
        {EXAMPLES.map((example) => (
          <button
            key={example}
            type="button"
            onClick={() => onPick(example)}
            className="flex items-center gap-2 rounded-xl bg-[var(--soft)] px-3 py-2.5 text-xs text-neutral-700 transition-colors hover:bg-[var(--tint)] hover:text-[var(--accent)] dark:text-neutral-300"
          >
            {example} <ArrowUpRight size={13} />
          </button>
        ))}
      </div>
    </div>
  );
}

function TurnProgress({ other }: { other: boolean }) {
  const progress = useChatStore((state) => state.progress);
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, []);
  if (!progress) return null;
  const labels = {
    connecting: "正在连接数据库",
    starting: "正在启动对话",
    schema: "正在准备上下文",
    model: "等待模型响应",
    reasoning: "正在思考",
    answer: "正在回答",
    tool: "正在处理工具调用",
    confirm: "等待写入确认",
    stopping: "正在停止",
  };
  const idle = Math.floor((now - progress.updatedAt) / 1000);
  return (
    <div
      className="flex items-center gap-2 text-xs text-neutral-500 tabular-nums dark:text-neutral-400"
      data-chat-progress
    >
      <LoaderCircle className="h-3.5 w-3.5 animate-spin" aria-hidden />
      <span role="status">
        {other && "其他对话 · "}
        {labels[progress.phase]}
      </span>
      {progress.round > 0 && <span>第 {progress.round} 次请求</span>}
      <span>{Math.max(0, Math.floor((now - progress.startedAt) / 1000))} 秒</span>
      {idle >= 15 && progress.phase !== "confirm" && (
        <span className="text-amber-700 dark:text-amber-400">{idle} 秒没有新进度</span>
      )}
    </div>
  );
}

/** 流式更新只订阅在消息区。历史记录按需展开，正在输出的文字在一轮结束后才解析 Markdown。 */
const MessageStream = memo(function MessageStream({
  connectionId,
  conversationId,
  onFollowUp,
}: {
  connectionId: string | null;
  conversationId: string | null;
  onFollowUp: (prompt: string) => void;
}) {
  const messages = useChatStore((state) => state.messages);
  const details = useChatStore((state) => state.details);
  const live = useChatStore((state) =>
    state.liveConversationId === conversationId ? state.live : null,
  );
  const hasEarlier = useChatStore((state) => state.hasEarlier);
  const loadEarlier = useChatStore((state) => state.loadEarlier);
  const [loading, setLoading] = useState(false);
  const scrollRef = useRef<HTMLDivElement>(null);
  const stick = useRef(true);
  const before = useRef<number | null>(null);
  useLayoutEffect(() => {
    const node = scrollRef.current;
    if (!node) return;
    if (before.current !== null) {
      if (loading) return;
      node.scrollTop += node.scrollHeight - before.current;
      before.current = null;
    } else if (stick.current) node.scrollTop = node.scrollHeight;
  }, [messages, details, live, loading]);

  return (
    <div
      ref={scrollRef}
      onScroll={(event) => {
        const node = event.currentTarget;
        stick.current = node.scrollHeight - node.scrollTop - node.clientHeight < 80;
      }}
      className="min-h-0 flex-1 overflow-y-auto px-6 py-4 [overflow-anchor:none]"
      data-chat-stream
    >
      {messages.length === 0 && !live?.length ? (
        <EmptyState onPick={onFollowUp} />
      ) : (
        <ul className="mx-auto flex max-w-3xl flex-col gap-3">
          {hasEarlier && (
            <li className="text-center">
              <Button
                size="sm"
                disabled={loading}
                onClick={() => {
                  before.current = scrollRef.current?.scrollHeight ?? null;
                  setLoading(true);
                  void loadEarlier().finally(() => setLoading(false));
                }}
              >
                {loading ? "正在读取…" : "查看更早的消息"}
              </Button>
            </li>
          )}
          <HistoryRows
            messages={messages}
            details={details}
            conversationId={conversationId}
            connectionId={connectionId}
            onFollowUp={onFollowUp}
          />
          {live?.map((item) => (
            <MessageRow
              key={item.id}
              item={item}
              connectionId={connectionId}
              onFollowUp={onFollowUp}
            />
          ))}
        </ul>
      )}
    </div>
  );
});

// 流式片段只更新本轮发生变化的行。向上翻页时，保留原消息对象以复用已解析的 Markdown。
const HistoryRows = memo(function HistoryRows({
  messages,
  details,
  conversationId,
  connectionId,
  onFollowUp,
}: {
  messages: StoredMessage[];
  details: SessionDetail[];
  conversationId: string | null;
  connectionId: string | null;
  onFollowUp: (prompt: string) => void;
}) {
  const extra = new Map(
    details.filter((d) => d.conversationId === conversationId).map((d) => [d.messageId, d]),
  );
  return messages.map((item) => (
    <MessageRow
      key={item.id}
      item={item}
      detail={extra.get(item.id)}
      connectionId={connectionId}
      onFollowUp={onFollowUp}
    />
  ));
});

function Reasoning({ text }: { text: string }) {
  return (
    <li>
      <details className="text-xs text-neutral-500 dark:text-neutral-400">
        <summary className="cursor-pointer">思考过程</summary>
        <p className="mt-1 whitespace-pre-wrap border-l-2 border-neutral-200 pl-3 dark:border-neutral-700">
          {text}
        </p>
      </details>
    </li>
  );
}

const MessageRow = memo(function MessageRow({
  item,
  detail,
  connectionId,
  onFollowUp,
}: {
  item: StoredMessage | LiveItem;
  detail?: SessionDetail;
  connectionId: string | null;
  onFollowUp: (prompt: string) => void;
}) {
  if ("role" in item && item.role === "user") {
    return (
      <>
        <li className="flex justify-end">
          <p className="max-w-[85%] rounded-2xl rounded-br-md bg-[var(--tint)] px-3.5 py-2 text-[13px] leading-6 whitespace-pre-wrap">
            {item.text}
          </p>
        </li>
        {detail?.reasoning && <Reasoning text={detail.reasoning} />}
      </>
    );
  }
  if ("role" in item && item.role === "notice") {
    return (
      <li>
        <p className="text-center text-xs text-neutral-500 dark:text-neutral-400">{item.text}</p>
      </li>
    );
  }
  if ("kind" in item && item.kind === "reasoning") return <Reasoning text={item.text} />;

  let body: ReactNode;
  if ("arguments" in item) {
    body = (
      <ToolCard
        name={item.name}
        args={item.arguments}
        status={item.status}
        summary={"summary" in item ? item.summary : undefined}
        outcome={"outcome" in item ? item.outcome : detail?.outcome}
        reason={"reason" in item ? item.reason : null}
        connectionId={connectionId}
        onFollowUp={onFollowUp}
      />
    );
  } else if (!item.text) {
    return null;
  } else if (item.kind === "text" || item.text.length > 32_000) {
    body = <p className="text-[13px] leading-6 whitespace-pre-wrap wrap-anywhere">{item.text}</p>;
  } else if (item.kind === "note") {
    body = (
      <div className="border-l-2 border-neutral-200 pl-3 text-neutral-500 dark:border-neutral-700 dark:text-neutral-400">
        <Markdown text={item.text} connectionId={connectionId} />
      </div>
    );
  } else {
    body = <Markdown text={item.text} connectionId={connectionId} onFollowUp={onFollowUp} />;
  }
  return (
    <li className="flex items-start gap-2.5">
      <Sparkles className="mt-0.5 h-4 w-4 shrink-0 text-[var(--accent)]" aria-hidden />
      <div className="min-w-0 flex-1">{body}</div>
    </li>
  );
});
