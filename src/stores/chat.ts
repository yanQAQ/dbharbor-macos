import { create } from "zustand";
import { ensureConnected } from "@/features/editor/run";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type {
  AiDayUsage,
  ChatEvent,
  ContextReport,
  ConversationSummary,
  Proposal,
  ProposalDecision,
  ProviderView,
  StoredMessage,
  ToolArguments,
  ToolOutcome,
  ToolStatus,
} from "@/lib/types";

/** 一轮里边跑边显示的一步。一轮结束后以落盘的消息为准，这些就丢掉了。 */
export type LiveItem =
  | { kind: "text"; id: number; text: string }
  | { kind: "reasoning"; id: number; text: string }
  | {
      kind: "tool";
      id: number;
      callId: string;
      name: string;
      /** 模型给的参数（后端解析过的）。工具名或参数不合法时为 null。 */
      arguments: ToolArguments | null;
      status: "running" | ToolStatus;
      outcome: ToolOutcome | null;
      /** 不合法的调用：为什么不执行。 */
      reason: string | null;
    };

/** 落盘记录之外的临时详情。每条消息仍以数据库里的正文和摘要为准。 */
export interface SessionDetail {
  conversationId: string;
  messageId: number;
  outcome?: ToolOutcome;
  reasoning?: string;
}

interface Progress {
  startedAt: number;
  updatedAt: number;
  round: number;
  phase:
    | "connecting"
    | "starting"
    | "schema"
    | "model"
    | "reasoning"
    | "answer"
    | "tool"
    | "confirm"
    | "stopping";
}

const PAGE_SIZE = 60;
const MAX_DETAILS = 8;
const MAX_LIVE_ITEMS = 80;
const MAX_PREVIEW_TEXT = 100_000;

/** 确认卡片正等着用户决定的一份写提议。 */
export interface AwaitingProposal {
  turnId: string;
  callId: string;
  proposal: Proposal;
}

let nextLiveId = 1;

const statusOf = (outcome: ToolOutcome): ToolStatus =>
  outcome.status === "refused"
    ? "refused"
    : outcome.status === "declined"
      ? "declined"
      : outcome.status === "failed"
        ? "failed"
        : "done";

type ToolItem = Extract<LiveItem, { kind: "tool" }>;

/** 工具编号只在单次模型请求内唯一，下一次请求可能复用。代码块协议可能直接发来 started。 */
export function applyEvent(live: LiveItem[], event: ChatEvent): LiveItem[] {
  if (event.kind === "text_delta" || event.kind === "reasoning_delta") {
    const kind = event.kind === "text_delta" ? "text" : "reasoning";
    const last = live.at(-1);
    const append = last?.kind === kind;
    if (append && last.text.length >= MAX_PREVIEW_TEXT) return live;
    const text = (append ? last.text : "") + event.text;
    const item: LiveItem = {
      kind,
      id: append ? last.id : nextLiveId++,
      text:
        text.length > MAX_PREVIEW_TEXT ? text.slice(0, MAX_PREVIEW_TEXT) + "…（预览已截断）" : text,
    };
    const items = live.slice(!append && live.length === MAX_LIVE_ITEMS ? 1 : 0);
    if (append) items[items.length - 1] = item;
    else items.push(item);
    return items;
  }
  if (
    event.kind !== "tool_started" &&
    event.kind !== "tool_finished" &&
    event.kind !== "tool_invalid" &&
    event.kind !== "tool_announced"
  )
    return live;

  const items = [...live];
  const index = items.findIndex(
    (item) => item.kind === "tool" && item.callId === event.callId && item.status === "running",
  );
  const existing = items[index];
  if (event.kind === "tool_finished") {
    if (existing?.kind !== "tool") return live;
    items[index] = { ...existing, status: statusOf(event.outcome), outcome: event.outcome };
    let kept = 0;
    for (let i = items.length - 1; i >= 0; i--) {
      const item = items[i];
      if (item?.kind === "tool" && item.outcome && ++kept > MAX_DETAILS) {
        items[i] = { ...item, outcome: null };
      }
    }
  } else {
    const item: ToolItem = {
      kind: "tool",
      id: existing?.id ?? nextLiveId++,
      callId: event.callId,
      name: event.kind === "tool_started" ? event.arguments.tool : event.name,
      arguments: event.kind === "tool_started" ? event.arguments : null,
      status: event.kind === "tool_invalid" ? "refused" : "running",
      outcome: null,
      reason: event.kind === "tool_invalid" ? event.reason : null,
    };
    // 渠道报出名字的顺序不一定是最终执行顺序，按工具实际执行的顺序关联落盘记录。
    if (existing) items.splice(index, 1);
    items.push(item);
  }
  return items.slice(-MAX_LIVE_ITEMS);
}

function detailsOf(
  conversationId: string,
  messages: StoredMessage[],
  live: LiveItem[],
): SessionDetail[] {
  const details: SessionDetail[] = [];
  const user = messages[0];
  let reasoning = "";
  for (const item of live) {
    if (item.kind !== "reasoning") continue;
    if (reasoning) reasoning += "\n";
    reasoning += item.text.slice(0, MAX_PREVIEW_TEXT - reasoning.length);
    if (reasoning.length >= MAX_PREVIEW_TEXT) break;
  }
  if (user && reasoning)
    details.push({
      conversationId,
      messageId: user.id,
      reasoning,
    });
  const tools = live.filter((item): item is ToolItem => item.kind === "tool");
  const stored = messages.filter((message) => message.role === "tool");
  // Channel 与命令返回值可能先后到达。不完整时仅展示落盘的摘要，避免把结果挂到错误的 SQL 上。
  if (
    tools.length === stored.length &&
    tools.every((tool, i) => tool.name === stored[i]?.name && tool.status === stored[i]?.status)
  ) {
    stored.forEach((message, index) => {
      const outcome = tools[index]?.outcome;
      if (outcome) details.push({ conversationId, messageId: message.id, outcome });
    });
  }
  return details;
}

interface ChatState {
  connectionId: string | null;
  conversationId: string | null;
  conversations: ConversationSummary[];
  messages: StoredMessage[];
  hasEarlier: boolean;
  loadEarlier: () => Promise<void>;
  live: LiveItem[];
  liveConversationId: string | null;
  running: boolean;
  turnId: string | null;
  progress: Progress | null;
  awaiting: AwaitingProposal | null;
  usage: AiDayUsage | null;
  context: ContextReport | null;
  warning: string | null;
  error: string | null;
  retryText: string | null;
  schemaTables: string[];
  details: SessionDetail[];

  setConnection: (connectionId: string | null) => Promise<void>;
  refreshConversations: () => Promise<void>;
  newConversation: () => void;
  openConversation: (conversationId: string) => Promise<void>;
  deleteConversation: (conversationId: string) => Promise<void>;
  toggleTable: (name: string) => void;
  send: (text: string, provider: ProviderView) => Promise<void>;
  cancel: () => void;
  decide: (decision: ProposalDecision, proposalId: string) => Promise<void>;
}

const idle = {
  running: false,
  turnId: null,
  live: [],
  liveConversationId: null,
  progress: null,
  awaiting: null,
};
const blank = {
  conversationId: null,
  messages: [],
  hasEarlier: false,
  context: null,
  warning: null,
  error: null,
  retryText: null,
};

export const useChatStore = create<ChatState>()((set, get) => {
  let active: {
    stop: (immediate: boolean) => void;
    resume: () => void;
    userId: number | null;
  } | null = null;
  let historyVersion = 0;
  let listVersion = 0;
  let earlier: { version: number; first: number; request: Promise<void> } | undefined;

  const loadMessages = async (conversationId: string): Promise<void> => {
    const version = ++historyVersion;
    try {
      const cutoff = get().liveConversationId === conversationId ? active?.userId : null;
      const page = await ipc.chatMessages(
        conversationId,
        PAGE_SIZE + 1,
        cutoff ? cutoff + 1 : undefined,
      );
      if (version !== historyVersion || get().conversationId !== conversationId) return;
      set({ messages: page.slice(-PAGE_SIZE), hasEarlier: page.length > PAGE_SIZE });
    } catch (err) {
      if (version === historyVersion) set({ error: get().error ?? errorMessage(err) });
    }
  };

  const leave = () => {
    historyVersion++;
    // 没收到轮次编号时，无法把一个迟到的新对话与当前空白页区分开。
    if (active && !get().turnId) {
      active.stop(true);
      active = null;
      set(idle);
    }
    const { awaiting, decide } = get();
    if (awaiting)
      void decide(
        { decision: "rejected", reason: "用户离开了这次对话，没有执行" },
        awaiting.proposal.id,
      );
  };

  return {
    ...idle,
    ...blank,
    connectionId: null,
    conversations: [],
    usage: null,
    schemaTables: [],
    details: [],

    setConnection: async (connectionId) => {
      active?.stop(true);
      active = null;
      historyVersion++;
      listVersion++;
      set({
        ...idle,
        ...blank,
        connectionId,
        conversations: [],
        usage: null,
        schemaTables: [],
        details: [],
      });
      await get().refreshConversations();
    },

    refreshConversations: async () => {
      const { connectionId } = get();
      if (!connectionId) return;
      const version = ++listVersion;
      try {
        const conversations = await ipc.chatConversations(connectionId);
        if (version === listVersion) set({ conversations });
      } catch (err) {
        if (version === listVersion) set({ error: get().error ?? errorMessage(err) });
      }
    },

    newConversation: () => {
      leave();
      set(blank);
    },

    openConversation: async (conversationId) => {
      if (conversationId === get().conversationId) return;
      leave();
      set({ ...blank, conversationId });
      await loadMessages(conversationId);
    },

    loadEarlier: async () => {
      const { conversationId, messages, hasEarlier } = get();
      const first = messages[0]?.id;
      if (!conversationId || !first || !hasEarlier) return;
      const version = historyVersion;
      if (earlier?.version === version && earlier.first === first) return earlier.request;
      const request = ipc
        .chatMessages(conversationId, PAGE_SIZE + 1, first)
        .then((page) => {
          if (version !== historyVersion || get().messages[0]?.id !== first) return;
          set({
            messages: [...page.slice(-PAGE_SIZE), ...get().messages],
            hasEarlier: page.length > PAGE_SIZE,
          });
        })
        .catch((err: unknown) => {
          if (version === historyVersion) set({ error: errorMessage(err) });
        });
      earlier = { version, first, request };
      try {
        await request;
      } finally {
        if (earlier?.request === request) earlier = undefined;
      }
    },

    deleteConversation: async (conversationId) => {
      if (conversationId === get().liveConversationId) throw new Error("请先停止这轮对话再删除");
      await ipc.chatDeleteConversation(conversationId);
      set(({ details }) => ({
        details: details.filter((item) => item.conversationId !== conversationId),
      }));
      if (get().conversationId === conversationId) get().newConversation();
      await get().refreshConversations();
    },

    toggleTable: (name) =>
      set((state) => ({
        schemaTables: state.schemaTables.includes(name)
          ? state.schemaTables.filter((table) => table !== name)
          : [...state.schemaTables, name],
      })),

    send: async (text, provider) => {
      const { connectionId, conversationId, schemaTables, running } = get();
      const content = text.trim();
      if (!connectionId || !content || running) return;
      const startedAt = Date.now();
      const optimisticId = -startedAt;
      let owner = conversationId;
      let turnId: string | null = null;
      let stopping = false;
      let timer: ReturnType<typeof setTimeout> | undefined;
      let interrupt!: (reason: string | null) => void;
      const interrupted = new Promise<string | null>((resolve) => {
        interrupt = resolve;
      });
      const stopBackend = () => {
        if (turnId) void ipc.chatCancel(turnId).catch(() => {});
        const card = get().awaiting;
        if (card?.turnId === turnId) void ipc.safetyDiscard(card.proposal.id).catch(() => {});
      };
      const stop = (immediate: boolean) => {
        if (immediate || !turnId) {
          stopping = true;
          stopBackend();
          interrupt(null);
        } else if (!stopping) {
          stopping = true;
          stopBackend();
          if (timer !== undefined) clearTimeout(timer);
          timer = setTimeout(
            () => interrupt("停止请求未收到回复。请在变更历史中核对已确认的写入。"),
            3000,
          );
          const progress = get().progress;
          if (progress) set({ awaiting: null, progress: { ...progress, phase: "stopping" } });
        }
      };
      const run = {
        stop,
        resume: () => set({ progress: update("tool") }),
        userId: null as number | null,
      };
      active = run;
      // 只有收到新事件才续期。等待用户确认按提议有效期计算，不占用渠道超时。
      const update = (
        phase: Progress["phase"],
        round = get().progress?.round ?? 0,
        wait = Math.max(60, provider.timeoutSecs + 15) * 1000,
      ) => {
        if (timer !== undefined) clearTimeout(timer);
        timer = setTimeout(() => {
          stopping = true;
          stopBackend();
          interrupt(
            "长时间没有收到进度，已请求停止。请检查连接和渠道，已确认的写入请到变更历史核对。",
          );
        }, wait);
        return { startedAt, updatedAt: Date.now(), round, phase };
      };
      historyVersion++;
      set({
        ...idle,
        running: true,
        liveConversationId: owner,
        progress: update("connecting", 0, 90_000),
        error: null,
        warning: null,
        retryText: null,
        messages: [
          ...get().messages,
          { role: "user", id: optimisticId, text: content, createdAt: startedAt },
        ],
      });
      const receive = (event: ChatEvent) => {
        if (active !== run || stopping) {
          if (event.kind === "started") void ipc.chatCancel(event.turnId).catch(() => {});
          if (event.kind === "awaiting_proposal")
            void ipc.safetyDiscard(event.proposal.id).catch(() => {});
          return;
        }
        switch (event.kind) {
          case "started":
            owner = event.conversationId;
            turnId = event.turnId;
            run.userId = event.userMessageId;
            set({
              conversationId: owner,
              turnId,
              liveConversationId: owner,
              progress: update("schema"),
              messages: get().messages.map((message) =>
                message.id === optimisticId ? { ...message, id: event.userMessageId } : message,
              ),
            });
            void get().refreshConversations();
            return;
          case "round":
            set({ progress: update("model", event.round) });
            return;
          case "awaiting_proposal":
            if (!turnId || get().conversationId !== owner) {
              stop(false);
              return;
            }
            set({
              awaiting: { turnId, callId: event.callId, proposal: event.proposal },
              progress: update(
                "confirm",
                undefined,
                Math.max(0, event.proposal.expiresAt - Date.now()) + 15_000,
              ),
            });
            return;
          case "proposal_resolved":
            set({ awaiting: null, progress: update("tool") });
            return;
          case "context":
            set({ context: event.context });
            return;
          default:
            set({
              live: applyEvent(get().live, event),
              progress: update(
                event.kind === "text_delta"
                  ? "answer"
                  : event.kind === "reasoning_delta"
                    ? "reasoning"
                    : "tool",
              ),
            });
        }
      };
      const request = async () => {
        await ensureConnected(connectionId);
        if (active !== run || stopping) return null;
        set({ progress: update("starting", 0, 90_000) });
        return ipc.chatSend(
          { conversationId, connectionId, providerId: provider.id, text: content, schemaTables },
          receive,
        );
      };
      let failure: string | null = null;
      let completed: Partial<ChatState> | null = null;
      try {
        const outcome = await Promise.race([request(), interrupted]);
        if (active !== run) return;
        if (!outcome || typeof outcome === "string") {
          failure = outcome;
          return;
        }
        owner = outcome.conversationId;
        const now = get();
        const shown =
          now.conversationId === owner || (!turnId && now.conversationId === conversationId);
        const first = outcome.messages[0]?.id;
        const details = detailsOf(owner, outcome.messages, now.live);
        completed = {
          usage: outcome.usage ?? now.usage,
          details: details.length ? [...now.details, ...details].slice(-MAX_DETAILS) : now.details,
        };
        if (shown) {
          historyVersion++;
          const messages = [
            ...now.messages.filter((m) => m.id !== optimisticId && (!first || m.id < first)),
            ...outcome.messages,
          ];
          completed = {
            ...completed,
            conversationId: owner,
            messages: messages.slice(-PAGE_SIZE),
            hasEarlier: now.hasEarlier || messages.length > PAGE_SIZE,
            retryText: outcome.stop === "cancelled" ? content : null,
            context: outcome.context,
            warning: outcome.warning,
          };
        }
      } catch (err) {
        failure = errorMessage(err);
      } finally {
        if (timer !== undefined) clearTimeout(timer);
        if (active === run) {
          active = null;
          const now = get();
          if (now.awaiting) void ipc.safetyDiscard(now.awaiting.proposal.id).catch(() => {});
          const shown = now.conversationId === owner;
          // 一次替换临时预览和落盘消息，避免订阅者短暂看到两份回答。
          set({
            ...idle,
            ...completed,
            ...(shown && !completed
              ? {
                  error: failure,
                  retryText: content,
                  messages: now.messages.filter((m) => m.id !== optimisticId),
                }
              : {}),
          });
          // 刷新记录不能阻塞下一轮。失败时再读历史，成功时直接用命令返回的落盘记录。
          if (shown && !completed && owner) void loadMessages(owner);
          void get().refreshConversations();
        }
      }
    },

    cancel: () => active?.stop(false),

    decide: async (decision, proposalId) => {
      const { awaiting } = get();
      if (!awaiting || awaiting.proposal.id !== proposalId) return;
      set({ awaiting: null });
      active?.resume();
      try {
        await ipc.chatDecide(awaiting.turnId, decision);
      } catch (err) {
        if (get().turnId === awaiting.turnId) {
          set({ error: errorMessage(err) });
          get().cancel();
        }
      }
    },
  };
});
