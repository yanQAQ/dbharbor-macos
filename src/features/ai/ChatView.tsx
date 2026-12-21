import { useEffect, useMemo, useRef, useState, type KeyboardEvent, type ReactNode } from "react";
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
import { UsageBar } from "@/features/settings/AiChannelsSection";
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
  type ToolArguments,
  type ToolOutcome,
  type ToolStatus,
} from "@/lib/types";
import { useLoader } from "@/lib/useLoader";
import { useChatStore, type LiveItem, type SessionTurn } from "@/stores/chat";
import { useConnectionsStore } from "@/stores/connections";
import { toast } from "@/stores/toast";
import { useUiStore } from "@/stores/ui";
import { useWorkspaceStore } from "@/stores/workspace";
import { Markdown } from "./Markdown";
import { ToolCard } from "./ToolCard";
import { QUICK_PROMPTS } from "./quickPrompts";

/** 消息流里的一项：落盘的消息和正在跑的那一轮拼在一起。 */
type Item =
  | { key: string; kind: "user"; text: string }
  | { key: string; kind: "assistant"; text: string; note: boolean }
  | {
      key: string;
      kind: "tool";
      name: string;
      args: ToolArguments | null;
      status: ToolStatus | "running";
      summary?: string;
      outcome: ToolOutcome | null;
      reason: string | null;
    }
  | { key: string; kind: "notice"; text: string }
  | { key: string; kind: "reasoning"; text: string };

function storedItem(message: StoredMessage): Item {
  switch (message.role) {
    case "user":
      return { key: `m${message.id}`, kind: "user", text: message.text };
    case "assistant":
      return {
        key: `m${message.id}`,
        kind: "assistant",
        text: message.text,
        note: message.kind === "note",
      };
    case "tool":
      return {
        key: `m${message.id}`,
        kind: "tool",
        name: message.name,
        args: message.arguments,
        status: message.status,
        summary: message.summary,
        outcome: null,
        reason: null,
      };
    case "notice":
      return { key: `m${message.id}`, kind: "notice", text: message.text };
  }
}

function liveItems(live: LiveItem[], prefix: string): Item[] {
  return live.map((item, index): Item => {
    switch (item.kind) {
      case "text":
        // 工具调用之前说的话是过程说明；最后的那段才是（正在写的）回答
        return {
          key: `${prefix}${item.id}`,
          kind: "assistant",
          text: item.text,
          note: index < live.length - 1,
        };
      case "reasoning":
        return { key: `${prefix}${item.id}`, kind: "reasoning", text: item.text };
      case "tool":
        return {
          key: `${prefix}${item.id}`,
          kind: "tool",
          name: item.name,
          args: item.arguments,
          status: item.status,
          outcome: item.outcome,
          reason: item.reason,
        };
    }
  });
}

/**
 * 消息流里要显示的各项：落盘的消息，加上正在跑的那一轮。
 * 这一回里说完了的几轮（sessionTurns）用内存里的完整版本——落盘的工具消息只有摘要，
 * 结果表格从这里来；别的轮次（重新打开对话时）只有落盘的。
 */
function itemsOf(
  messages: StoredMessage[],
  live: LiveItem[],
  sessionTurns: readonly SessionTurn[],
): Item[] {
  const turns = new Map(sessionTurns.map((turn) => [turn.userMessageId, turn]));
  const items: Item[] = [];
  let inTurn = false;
  for (const message of messages) {
    if (message.role === "user") {
      items.push(storedItem(message));
      const turn = turns.get(message.id);
      if (turn) {
        items.push(...liveItems(turn.items, `s${message.id}-`));
        inTurn = true;
      } else {
        inTurn = false;
      }
      continue;
    }
    if (!inTurn) items.push(storedItem(message));
  }
  return [...items, ...liveItems(live, "l")];
}

const NO_TURNS: readonly SessionTurn[] = [];
const NO_LIVE: LiveItem[] = [];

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
  const openTabs = useWorkspaceStore((state) => state.tabs);
  const connectionId = useChatStore((state) => state.connectionId);
  const setConnection = useChatStore((state) => state.setConnection);
  const conversationId = useChatStore((state) => state.conversationId);
  const conversations = useChatStore((state) => state.conversations);
  const refreshConversations = useChatStore((state) => state.refreshConversations);
  const newConversation = useChatStore((state) => state.newConversation);
  const openConversation = useChatStore((state) => state.openConversation);
  const deleteConversation = useChatStore((state) => state.deleteConversation);
  const messages = useChatStore((state) => state.messages);
  const live = useChatStore((state) => state.live);
  const liveConversationId = useChatStore((state) => state.liveConversationId);
  const sessionTurns = useChatStore((state) => state.sessionTurns);
  const running = useChatStore((state) => state.running);
  const awaiting = useChatStore((state) => state.awaiting);
  const usage = useChatStore((state) => state.usage);
  const context = useChatStore((state) => state.context);
  const warning = useChatStore((state) => state.warning);
  const error = useChatStore((state) => state.error);
  const schemaTables = useChatStore((state) => state.schemaTables);
  const toggleTable = useChatStore((state) => state.toggleTable);
  const send = useChatStore((state) => state.send);
  const cancel = useChatStore((state) => state.cancel);
  const decide = useChatStore((state) => state.decide);

  const [draft, setDraft] = useState("");
  const [search, setSearch] = useState("");
  const scrollRef = useRef<HTMLDivElement>(null);
  /** 用户没有往上翻的时候，新内容到了就跟着滚到底。 */
  const [stick, setStick] = useState(true);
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
  const schema = useLoader(
    () => (current ? ipc.chatSchemaOptions(current) : Promise.resolve([] as SchemaGroup[])),
    `chat-schema|${current}`,
  );

  // 进页面时连接可能还没打开，表结构那一次读不成。等连接打开了（发送、选连接、点"表结构"
  // 都会打开它）补读一次，之后不再重试
  const connected = openTabs.some((tab) => tab.connectionId === current);
  const wasConnected = useRef(connected);
  const schemaError = schema.error;
  const reloadSchema = schema.reload;
  useEffect(() => {
    if (connected && !wasConnected.current && schemaError) void reloadSchema();
    wasConnected.current = connected;
  }, [connected, schemaError, reloadSchema]);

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
  }, [search]);

  // 正在跑的那一轮属于别的对话时（用户中途切走了），它的内容不跟过来
  const shownLive = conversationId === liveConversationId ? live : NO_LIVE;
  const finishedTurns =
    conversationId !== null ? (sessionTurns[conversationId] ?? NO_TURNS) : NO_TURNS;
  const items = useMemo(
    () => itemsOf(messages, shownLive, finishedTurns),
    [messages, shownLive, finishedTurns],
  );
  const listed = hits ?? conversations;

  useEffect(() => {
    const node = scrollRef.current;
    if (node && stick) node.scrollTop = items.length ? node.scrollHeight : 0;
  }, [items, stick]);

  const pickConnection = async (id: string): Promise<void> => {
    try {
      // AI 要在这条连接上查询和提议，会话得先打开（与 SQL 编辑器同一个办法：没打开才打开）
      await ensureConnected(id);
      await setConnection(id);
      setHits(null);
    } catch (err) {
      toast(errorMessage(err), "error");
    }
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

  const toggleSchemaPanel = (): void => {
    if (!schemaOpen && current) {
      // 表结构要从数据库里读：连接没打开就先打开，打开了之后会补读（见上面的 effect）
      void ensureConnected(current).catch((err: unknown) => toast(errorMessage(err), "error"));
    }
    setSchemaOpen((open) => !open);
  };

  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>): void => {
    if (event.key === "Enter" && !event.shiftKey && !event.nativeEvent.isComposing) {
      event.preventDefault();
      submit(draft);
    }
  };

  const followUp = (prompt: string): void => {
    setDraft(prompt);
    document.getElementById("chat-input")?.focus();
  };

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
                    onClick={() => setDeleting(conversation)}
                  />
                </li>
              ))}
            </ul>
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
            {usage && (
              <div className="w-48" data-chat-usage>
                <UsageBar used={usage.tokens} limit={usage.tokenLimit}>
                  今日 tokens
                </UsageBar>
              </div>
            )}
            {context && context.availableTokens > 0 && (
              <span className="text-xs text-neutral-500 dark:text-neutral-400" data-chat-context>
                上次请求约 {context.estimatedInputTokens.toLocaleString("zh-CN")} / 可用{" "}
                {context.availableTokens.toLocaleString("zh-CN")} tokens
              </span>
            )}
            <Button
              size="sm"
              variant={schemaOpen ? "primary" : "secondary"}
              onClick={toggleSchemaPanel}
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
              checked={preferences.data?.sampleData === true}
              onChange={(checked) => {
                if (!current) return;
                ipc
                  .chatSetSampleData(current, checked)
                  .then(() => preferences.reload())
                  .catch((err: unknown) => toast(errorMessage(err), "error"));
              }}
              disabled={!current || preferences.data === null}
              label="允许发送示例数据"
              description="关闭时只发送表的结构；AI 主动查询的结果照常回传"
            />
          </div>
          {preferences.data?.sampleData && (
            <div className="flex-1" data-chat-sample-warning>
              <Alert tone="warning" className="py-1.5">
                已打开：AI 可以主动读取每张表的前几行，示例数据会发往
                {provider && hostOf(provider.baseUrl) ? ` ${hostOf(provider.baseUrl)} ` : "渠道"}
                ——只在你信任这个渠道时打开。
              </Alert>
            </div>
          )}
        </div>

        {/* 消息流 */}
        <div
          ref={scrollRef}
          onScroll={(event) => {
            const node = event.currentTarget;
            setStick(node.scrollHeight - node.scrollTop - node.clientHeight < 80);
          }}
          className="min-h-0 flex-1 overflow-y-auto px-6 py-4"
          data-chat-stream
        >
          {items.length === 0 && !running ? (
            <EmptyState onPick={followUp} />
          ) : (
            <ul className="mx-auto flex max-w-3xl flex-col gap-3">
              {items.map((item) => (
                <MessageRow
                  key={item.key}
                  item={item}
                  connectionId={current}
                  onFollowUp={followUp}
                />
              ))}
              {running && live.length === 0 && (
                <li className="flex items-center gap-2 text-xs text-neutral-500 dark:text-neutral-400">
                  <LoaderCircle className="h-3.5 w-3.5 animate-spin" aria-hidden />
                  正在思考
                </li>
              )}
            </ul>
          )}
        </div>

        {/* 输入区 */}
        <footer className="composer shrink-0 px-5 pb-4">
          <div className="mx-auto flex max-w-3xl flex-col gap-2">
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
                placeholder={current ? "输入问题或粘贴 SQL…（⇧ ↵ 换行）" : "先选择一条连接"}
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
            只发送勾选的表的结构（表名、列、类型、外键、索引），不发送任何数据。没勾选的表 AI
            看不到。
          </p>
          <div className="min-h-0 flex-1 overflow-y-auto p-2" data-chat-schema>
            {schema.error && <Alert>{schema.error.message}</Alert>}
            {!schema.error && !schema.data && schema.loading && (
              <p className="text-xs">正在读取…</p>
            )}
            {!schema.error &&
              schema.data &&
              schema.data.map((group) => (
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
                            checked={schemaTables.includes(table.name)}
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
              ))}
            {!schema.error && schema.data && schema.data.length === 0 && (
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
            void decide({ decision: "confirmed", changeId: report.changeId });
            void refreshConversations();
          }}
          onClose={() =>
            void decide({
              decision: "rejected",
              reason: cardFailure
                ? `用户点了执行，但没有成功：${cardFailure}`
                : "用户关闭了确认卡片，没有执行",
            })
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

function MessageRow({
  item,
  connectionId,
  onFollowUp,
}: {
  item: Item;
  connectionId: string | null;
  onFollowUp: (prompt: string) => void;
}) {
  let body: ReactNode;
  switch (item.kind) {
    case "user":
      return (
        <li className="flex justify-end">
          <p className="max-w-[85%] rounded-2xl rounded-br-md bg-[var(--tint)] px-3.5 py-2 text-[13px] leading-6 whitespace-pre-wrap">
            {item.text}
          </p>
        </li>
      );
    case "assistant":
      body = item.text ? (
        item.note ? (
          <div className="border-l-2 border-neutral-200 pl-3 text-neutral-500 dark:border-neutral-700 dark:text-neutral-400">
            <Markdown text={item.text} connectionId={connectionId} />
          </div>
        ) : (
          <Markdown text={item.text} connectionId={connectionId} onFollowUp={onFollowUp} />
        )
      ) : null;
      break;
    case "tool":
      body = (
        <ToolCard
          name={item.name}
          args={item.args}
          status={item.status}
          summary={item.summary}
          outcome={item.outcome}
          reason={item.reason}
          connectionId={connectionId}
          onFollowUp={onFollowUp}
        />
      );
      break;
    case "notice":
      return (
        <li>
          <p className="text-center text-xs text-neutral-500 dark:text-neutral-400">{item.text}</p>
        </li>
      );
    case "reasoning":
      return (
        <li>
          <details className="text-xs text-neutral-500 dark:text-neutral-400">
            <summary className="cursor-pointer">思考过程</summary>
            <p className="mt-1 whitespace-pre-wrap border-l-2 border-neutral-200 pl-3 dark:border-neutral-700">
              {item.text}
            </p>
          </details>
        </li>
      );
  }
  if (!body) return null;
  return (
    <li className="flex items-start gap-2.5">
      <Sparkles className="mt-0.5 h-4 w-4 shrink-0 text-[var(--accent)]" aria-hidden />
      <div className="min-w-0 flex-1">{body}</div>
    </li>
  );
}
