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

/**
 * 这一回里说完的一轮。落盘的消息里工具只有一句摘要（行数据不落盘）；完整的结局——
 * 包括结果表格——只留在内存里，直到离开这条连接。重新打开这次对话时看到的仍是摘要。
 */
export interface SessionTurn {
  /** 这一轮用户那句话落盘后的编号：界面上从这句话起用内存里的版本。 */
  userMessageId: number;
  items: LiveItem[];
}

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

/** 把后端报的一个事件并进"这一轮到目前为止的样子"。 */
export function applyEvent(live: LiveItem[], event: ChatEvent): LiveItem[] {
  switch (event.kind) {
    case "started":
    case "round":
    case "proposal_resolved":
      return live;
    case "text_delta":
    case "reasoning_delta": {
      const kind = event.kind === "text_delta" ? "text" : "reasoning";
      const last = live.at(-1);
      if (last && last.kind === kind) {
        return [...live.slice(0, -1), { ...last, text: last.text + event.text }];
      }
      return [...live, { kind, id: nextLiveId++, text: event.text }];
    }
    case "tool_announced":
      return [
        ...live,
        {
          kind: "tool",
          id: nextLiveId++,
          callId: event.callId,
          name: event.name,
          arguments: null,
          status: "running",
          outcome: null,
          reason: null,
        },
      ];
    case "tool_started":
      return live.map((item) =>
        item.kind === "tool" && item.callId === event.callId
          ? { ...item, arguments: event.arguments }
          : item,
      );
    case "tool_finished":
      return live.map((item) =>
        item.kind === "tool" && item.callId === event.callId
          ? { ...item, status: statusOf(event.outcome), outcome: event.outcome }
          : item,
      );
    case "tool_invalid":
      return [
        ...live,
        {
          kind: "tool",
          id: nextLiveId++,
          callId: event.callId,
          name: event.name,
          arguments: null,
          status: "refused",
          outcome: null,
          reason: event.reason,
        },
      ];
    case "awaiting_proposal":
      return live;
    case "context":
      return live;
  }
}

interface ChatState {
  /** 当前对话属于哪条连接。 */
  connectionId: string | null;
  /** 当前对话；为空表示下一条消息会新开一次对话。 */
  conversationId: string | null;
  /** 这条连接的对话列表，最近用过的在前。 */
  conversations: ConversationSummary[];
  /** 当前对话落盘的消息。 */
  messages: StoredMessage[];
  /** 正在跑的那一轮到目前为止的样子；不在跑时为空。 */
  live: LiveItem[];
  /** 正在跑的那一轮属于哪次对话：用户中途切到别的对话时，它的内容不跟过去。 */
  liveConversationId: string | null;
  running: boolean;
  turnId: string | null;
  awaiting: AwaitingProposal | null;
  usage: AiDayUsage | null;
  context: ContextReport | null;
  warning: string | null;
  /** 这一轮没能完成时的原因。 */
  error: string | null;
  /** 这次带上哪些表的结构。 */
  schemaTables: string[];
  /** 这一回里说完了的几轮，按对话分。只在内存里。 */
  sessionTurns: Record<string, SessionTurn[]>;

  setConnection: (connectionId: string | null) => Promise<void>;
  refreshConversations: () => Promise<void>;
  newConversation: () => void;
  openConversation: (conversationId: string) => Promise<void>;
  deleteConversation: (conversationId: string) => Promise<void>;
  toggleTable: (name: string) => void;
  send: (text: string, provider: ProviderView) => Promise<void>;
  cancel: () => Promise<void>;
  decide: (decision: ProposalDecision) => Promise<void>;
}

export const useChatStore = create<ChatState>()((set, get) => {
  const loadMessages = async (conversationId: string): Promise<void> => {
    const messages = await ipc.chatMessages(conversationId);
    // 读回来的时候用户可能已经切走了
    if (get().conversationId === conversationId) set({ messages });
  };

  /** 离开当前的对话：还开着的确认卡片按"用户没有执行"收场——卡片跟着对话走了，不会再有人决定它。 */
  const leaveAwaiting = async (): Promise<void> => {
    const { awaiting, decide } = get();
    if (awaiting) {
      await decide({ decision: "rejected", reason: "用户离开了这次对话，没有执行" });
    }
  };

  return {
    connectionId: null,
    conversationId: null,
    conversations: [],
    messages: [],
    live: [],
    liveConversationId: null,
    running: false,
    turnId: null,
    awaiting: null,
    usage: null,
    context: null,
    warning: null,
    error: null,
    schemaTables: [],
    sessionTurns: {},

    setConnection: async (connectionId) => {
      set({
        connectionId,
        conversationId: null,
        messages: [],
        live: [],
        awaiting: null,
        error: null,
        warning: null,
        usage: null,
        // 勾选的表、留在内存里的结果是另一条连接上的：不带过来
        schemaTables: [],
        sessionTurns: {},
      });
      if (!connectionId) {
        set({ conversations: [] });
        return;
      }
      // 正在跑的那一轮不跨连接留着：它记的是另一条连接上的对话
      if (get().running) await get().cancel();
      const conversations = await ipc.chatConversations(connectionId);
      if (get().connectionId === connectionId) set({ conversations });
    },

    refreshConversations: async () => {
      const { connectionId } = get();
      if (!connectionId) return;
      const conversations = await ipc.chatConversations(connectionId);
      if (get().connectionId === connectionId) set({ conversations });
    },

    newConversation: () => {
      void leaveAwaiting();
      set({
        conversationId: null,
        messages: [],
        awaiting: null,
        error: null,
        warning: null,
        context: null,
      });
    },

    openConversation: async (conversationId) => {
      await leaveAwaiting();
      set({
        conversationId,
        messages: [],
        awaiting: null,
        error: null,
        warning: null,
        context: null,
      });
      await loadMessages(conversationId);
    },

    deleteConversation: async (conversationId) => {
      await ipc.chatDeleteConversation(conversationId);
      set((state) => {
        const sessionTurns = { ...state.sessionTurns };
        delete sessionTurns[conversationId];
        return { sessionTurns };
      });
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
      let userMessageId: number | null = null;
      let stop: "answered" | "cancelled" | null = null;
      const optimisticId = -Date.now();
      set({
        running: true,
        live: [],
        awaiting: null,
        error: null,
        warning: null,
        turnId: null,
        // 先把用户这句话摆上去；一轮结束后以落盘的消息为准
        messages: [
          ...get().messages,
          { role: "user", id: optimisticId, text: content, createdAt: Date.now() },
        ],
      });
      try {
        // 连接没打开就先打开（与 SQL 编辑器同一个办法：已打开的不重连）；打不开这一轮就不开始
        await ensureConnected(connectionId);
        const outcome = await ipc.chatSend(
          { conversationId, connectionId, providerId: provider.id, text: content, schemaTables },
          (event) => {
            if (event.kind === "started") {
              userMessageId = event.userMessageId;
              set({
                conversationId: event.conversationId,
                turnId: event.turnId,
                liveConversationId: event.conversationId,
              });
              return;
            }
            if (event.kind === "awaiting_proposal") {
              set({
                awaiting: {
                  turnId: get().turnId ?? "",
                  callId: event.callId,
                  proposal: event.proposal,
                },
              });
              return;
            }
            if (event.kind === "proposal_resolved") {
              // 提议有了结局（或者过期了）：卡片收起
              set({ awaiting: null });
              return;
            }
            if (event.kind === "context") {
              set({ context: event.context });
              return;
            }
            set((state) => ({ live: applyEvent(state.live, event) }));
          },
        );
        stop = outcome.stop;
        set({
          usage: outcome.usage ?? get().usage,
          context: outcome.context,
          warning: outcome.warning,
        });
      } catch (err) {
        set({ error: errorMessage(err) });
      } finally {
        // 不管成没成，都以落盘的为准重新读一遍；再读一遍对话列表（标题、条数可能变了）。
        // 读完之前这一轮还算在跑：这中间不能再发下一句，读回来的东西也不会盖到它上面
        const current = get();
        // 这一轮没等到决定就结束了：卡片上那份提议叫闸门作废，不留一个还能被确认的
        if (current.awaiting) {
          void ipc.safetyDiscard(current.awaiting.proposal.id).catch(() => {});
        }
        const { connectionId: owner, conversationId: ownerConversation } = current;
        let reloaded: { messages: StoredMessage[]; conversations: ConversationSummary[] } | null =
          null;
        if (owner && ownerConversation) {
          try {
            const [messages, conversations] = await Promise.all([
              ipc.chatMessages(ownerConversation),
              ipc.chatConversations(owner),
            ]);
            reloaded = { messages, conversations };
          } catch (err) {
            set({ error: errorMessage(err) });
          }
        }
        const now = get();
        // 说完了的那一轮：完整的结局留在内存里（落盘的只有摘要）。没说完的以落盘的为准
        const finished: SessionTurn | null =
          stop === "answered" && userMessageId !== null && current.live.length > 0
            ? { userMessageId, items: current.live }
            : null;
        const sessionTurns =
          finished && ownerConversation
            ? {
                ...now.sessionTurns,
                [ownerConversation]: [...(now.sessionTurns[ownerConversation] ?? []), finished],
              }
            : now.sessionTurns;
        // 这一轮根本没开始（没落盘）：摆上去的那句话撤回来
        const messages =
          reloaded && now.conversationId === ownerConversation
            ? reloaded.messages
            : userMessageId === null
              ? now.messages.filter((message) => message.id !== optimisticId)
              : now.messages;
        set({
          running: false,
          live: [],
          liveConversationId: null,
          awaiting: null,
          sessionTurns,
          messages,
          ...(reloaded && now.connectionId === owner
            ? { conversations: reloaded.conversations }
            : {}),
        });
      }
    },

    cancel: async () => {
      const { turnId } = get();
      if (!turnId) return;
      try {
        await ipc.chatCancel(turnId);
      } catch (err) {
        set({ error: errorMessage(err) });
      }
    },

    decide: async (decision) => {
      const { turnId, awaiting } = get();
      if (!turnId || !awaiting) return;
      set({ awaiting: null });
      try {
        await ipc.chatDecide(turnId, decision);
      } catch (err) {
        // 提议已经不在等待了（过期、这一轮已结束）：如实告诉用户，别的什么都不做
        set({ error: errorMessage(err) });
      }
    },
  };
});
