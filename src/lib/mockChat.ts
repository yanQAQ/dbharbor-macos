import { shortcuts } from "@/lib/platform";
import type { IpcApi } from "./ipc";
import { AppError } from "./error";
import type {
  AiAction,
  AiDayUsage,
  AiEvent,
  ChatEvent,
  ChatTurnInput,
  ChatTurnOutcome,
  ConversationSummary,
  Proposal,
  ProviderView,
  RawRows,
  SchemaGroup,
  StoredMessage,
  TableStructure,
  ToolArguments,
  ToolOutcome,
  ToolStatus,
} from "./types";

/** 浏览器预览里 AI 助手用到的那几个命令。 */
export type ChatMockApi = Pick<
  IpcApi,
  | "chatSend"
  | "chatTakeInterrupted"
  | "chatDecide"
  | "chatCancel"
  | "chatConversations"
  | "chatSearch"
  | "chatMessages"
  | "chatDeleteConversation"
  | "chatSchemaOptions"
  | "chatRowLimit"
  | "chatPreferences"
  | "chatSetSampleData"
  | "safetyAiEvents"
>;

/** 预览里的"模型"要用到的几样东西，都由 createMockApi 交进来。 */
export interface ChatMockContext {
  newId: () => string;
  /** 这条连接上所有的表和视图（对象树里的名字）。连接没打开时抛错。 */
  relationsOf: (connectionId: string) => string[];
  structureOf: (connectionId: string, table: string) => TableStructure;
  /** 这条连接的"查询行数上限"（已经与 200 取过较小者）。 */
  rowLimit: () => number;
  /** 只读查询，走与 SQL 编辑器同一条路。 */
  runSelect: (connectionId: string, sql: string) => RawRows;
  /** 让 AI"提议"一条写语句：与 SQL 编辑器同一个提议，来源记成 ai。 */
  proposeSql: (connectionId: string, sql: string) => Proposal;
  /** 变更历史里的一条记录（按变更编号找）。 */
  changeOf: (
    connectionId: string,
    changeId: string,
  ) => { rowsAffected: number; undoable: boolean } | null;
  listProviders: () => Promise<ProviderView[]>;
  /** 某个渠道今天的用量。 */
  dayUsage: (providerId: string) => Promise<AiDayUsage | null>;
}

interface Conversation {
  id: string;
  connectionId: string;
  title: string;
  createdAt: number;
  updatedAt: number;
  messages: StoredMessage[];
}

/** 正在跑的一轮。 */
interface Turn {
  id: string;
  connectionId: string;
  conversation: Conversation;
}

type Verdict =
  { decision: "confirmed"; changeId: string } | { decision: "rejected"; reason: string };

/** 还没有编号和时间的一条消息（落盘前）。 */
type NewMessage = StoredMessage extends infer M
  ? M extends StoredMessage
    ? Omit<M, "id" | "createdAt">
    : never
  : never;

function fail(message: string): never {
  throw new AppError("validation", message);
}

/** 写提议等用户决定最多等多久（后端是提议的有效期，10 分钟）。 */
const PROPOSAL_WAIT_MS = 10 * 60_000;

const now = (): number => Date.now();
const delay = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

/** 预览里报出来的上下文预算：一个看着合理的数。 */
const CONTEXT = {
  estimatedInputTokens: 1180,
  availableTokens: 120_000,
  droppedTurns: 0,
  droppedMessages: 0,
};

const titleOf = (text: string): string => {
  const line = text.trim().split("\n")[0] ?? "";
  return line.length > 30 ? `${line.slice(0, 30)}…` : line;
};

/** 文本里用 ```sql 包起来的第一段 SQL。 */
const sqlIn = (text: string): string | null =>
  /```(?:sql)?\s*\n([\s\S]*?)```/i.exec(text)?.[1]?.trim() || null;

const isSelect = (sql: string): boolean => /^\s*(select|with)\b/i.test(sql);

const messageOf = (err: unknown): string =>
  err instanceof AppError ? err.message : "操作没有成功";

const statusOf = (outcome: ToolOutcome): ToolStatus =>
  outcome.status === "refused"
    ? "refused"
    : outcome.status === "declined"
      ? "declined"
      : outcome.status === "failed"
        ? "failed"
        : "done";

/** 一句摘要：只有数字和说明，没有单元格的值（与后端落盘的摘要同一个规矩）。 */
function summaryOf(outcome: ToolOutcome): string {
  switch (outcome.status) {
    case "tables":
      return `列出 ${outcome.tables.length} 张表和视图`;
    case "schema":
      return `${outcome.table} 有 ${outcome.structure.columns.length} 列`;
    case "count":
      return `${outcome.table} 有 ${outcome.rows} 行`;
    case "rows":
      return `返回 ${outcome.rows.rows.length} 行、${outcome.rows.columns.length} 列`;
    case "written":
      return `用户确认后已执行，影响 ${outcome.rowsAffected} 行`;
    case "refused":
    case "declined":
    case "failed":
      return outcome.reason;
  }
}

/**
 * 浏览器预览里的 AI 助手。这里的"模型"是按关键词决定的剧本：查数据、看结构、看示例数据、
 * 提议一条写语句，或者只是聊天。写操作与后端一样**只有提议**——执行仍然只能经
 * safetyConfirm（确认卡片），chatDecide 只是把结局告诉这一轮。
 */
export function createChatMock(context: ChatMockContext): ChatMockApi {
  /** 新的在前。 */
  const conversations: Conversation[] = [];
  /** 正等着用户在确认卡片上做决定的那一轮：这一轮的编号 → 怎么把决定交给它。 */
  const awaiting = new Map<string, (verdict: Verdict) => void>();
  /** 被用户中止的那几轮的编号：还在跑的那一轮下次送文字之前就会停下。 */
  const cancelledTurns = new Set<string>();
  const running = new Set<string>();
  const preferences = new Map<string, boolean>();
  /** 新的在前。 */
  const aiEvents: AiEvent[] = [];
  let nextId = 1;

  const record = (
    turn: Turn,
    action: AiAction,
    statement: string | null,
    reason: string | null,
    rows: number | null,
    changeId: string | null = null,
  ): void => {
    aiEvents.unshift({
      id: `mock-ai-${nextId++}`,
      connectionId: turn.connectionId,
      conversationId: turn.conversation.id,
      action,
      statement,
      reason,
      rows,
      truncated: rows !== null && rows >= 200,
      changeId,
      createdAt: now(),
    });
  };

  const append = (conversation: Conversation, message: NewMessage): void => {
    conversation.messages.push({ ...message, id: nextId++, createdAt: now() } as StoredMessage);
    conversation.updatedAt = now();
  };

  const findConversation = (id: string): Conversation =>
    conversations.find((candidate) => candidate.id === id) ??
    fail("找不到这次对话，它可能已经被删除");

  const conversationOf = (id: string, connectionId: string): Conversation => {
    const found = findConversation(id);
    if (found.connectionId !== connectionId) {
      fail("这次对话属于另一条连接：请在这里新开一次对话");
    }
    return found;
  };

  const toSummary = (conversation: Conversation): ConversationSummary => ({
    id: conversation.id,
    connectionId: conversation.connectionId,
    title: conversation.title,
    messageCount: conversation.messages.length,
    createdAt: conversation.createdAt,
    updatedAt: conversation.updatedAt,
  });

  /** 一小块一小块地送文字，看起来像流式。 */
  const stream = (sink: (event: ChatEvent) => void, turn: Turn, text: string): Promise<void> => {
    let index = 0;
    return new Promise((resolve, reject) => {
      const step = (): void => {
        if (cancelledTurns.has(turn.id)) {
          reject(new AppError("validation", "用户中止了这一轮"));
          return;
        }
        if (index >= text.length) {
          resolve();
          return;
        }
        const size = 3 + ((index * 7) % 9);
        sink({ kind: "text_delta", text: text.slice(index, index + size) });
        index += size;
        window.setTimeout(step, 18);
      };
      step();
    });
  };

  /** 一次只读查询：与后端一样记审计。 */
  const query = (turn: Turn, action: "read" | "sample", sql: string): ToolOutcome => {
    try {
      const rows = context.runSelect(turn.connectionId, sql);
      record(turn, action, sql, null, rows.rows.length);
      return { status: "rows", rows, elapsedMs: 12, clipped: false };
    } catch (err) {
      record(turn, action, sql, "数据库报错", null);
      return { status: "failed", reason: messageOf(err), unknown: false };
    }
  };

  /** 一次用不着等用户的工具调用：从开始到结局一次走完，结局落盘。 */
  const callTool = (
    sink: (event: ChatEvent) => void,
    turn: Turn,
    args: ToolArguments,
    run: () => ToolOutcome,
  ): ToolOutcome => {
    const callId = `mock-call-${nextId++}`;
    sink({ kind: "tool_announced", callId, name: args.tool });
    sink({ kind: "tool_started", callId, arguments: args });
    const outcome = run();
    sink({ kind: "tool_finished", callId, outcome });
    append(turn.conversation, {
      role: "tool",
      name: args.tool,
      arguments: args,
      status: statusOf(outcome),
      summary: summaryOf(outcome),
    });
    return outcome;
  };

  /** 提议一条写语句，等用户在确认卡片上决定。 */
  const propose = async (
    sink: (event: ChatEvent) => void,
    turn: Turn,
    sql: string,
  ): Promise<ToolOutcome> => {
    const callId = `mock-call-${nextId++}`;
    const args: ToolArguments = { tool: "propose_sql_change", sql };
    sink({ kind: "tool_announced", callId, name: args.tool });
    sink({ kind: "tool_started", callId, arguments: args });
    let proposal: Proposal;
    try {
      proposal = context.proposeSql(turn.connectionId, sql);
    } catch (err) {
      const reason = messageOf(err);
      record(turn, "blocked", sql, reason, null);
      const outcome: ToolOutcome = { status: "refused", reason };
      sink({ kind: "tool_finished", callId, outcome });
      append(turn.conversation, {
        role: "tool",
        name: args.tool,
        arguments: null,
        status: "refused",
        summary: summaryOf(outcome),
      });
      return outcome;
    }
    record(turn, "proposed", sql, null, null);
    sink({ kind: "awaiting_proposal", callId, proposal });
    // 用户在卡片上点"执行"走的是 safetyConfirm（与 SQL 编辑器同一个入口），点完由 chatDecide 交回结局
    const verdict = await new Promise<Verdict>((resolve) => {
      const timer = window.setTimeout(
        () => resolve({ decision: "rejected", reason: "这份提议在有效期内没有得到用户的决定" }),
        PROPOSAL_WAIT_MS,
      );
      awaiting.set(turn.id, (decision) => {
        window.clearTimeout(timer);
        resolve(decision);
      });
    });
    awaiting.delete(turn.id);
    sink({ kind: "proposal_resolved", callId });
    if (verdict.decision === "confirmed") {
      // 前端说执行了不算数：到变更历史里找那条记录，找不到按没有执行处理
      const change = context.changeOf(turn.connectionId, verdict.changeId);
      if (!change) {
        const outcome: ToolOutcome = {
          status: "failed",
          reason: "没有找到这次提议对应的执行记录，按没有执行处理",
          unknown: false,
        };
        record(turn, "failed", sql, outcome.reason, null);
        sink({ kind: "tool_finished", callId, outcome });
        append(turn.conversation, {
          role: "tool",
          name: args.tool,
          arguments: args,
          status: "failed",
          summary: summaryOf(outcome),
        });
        return outcome;
      }
      record(turn, "confirmed", sql, null, change.rowsAffected, verdict.changeId);
      const outcome: ToolOutcome = {
        status: "written",
        changeId: verdict.changeId,
        rowsAffected: change.rowsAffected,
        undoable: change.undoable,
      };
      sink({ kind: "tool_finished", callId, outcome });
      append(turn.conversation, {
        role: "tool",
        name: args.tool,
        arguments: args,
        status: "done",
        summary: summaryOf(outcome),
      });
      return outcome;
    }
    record(turn, "declined", sql, null, null);
    const outcome: ToolOutcome = { status: "declined", reason: verdict.reason };
    sink({ kind: "tool_finished", callId, outcome });
    append(turn.conversation, {
      role: "tool",
      name: args.tool,
      arguments: args,
      status: "declined",
      summary: "用户没有执行这份提议",
    });
    return outcome;
  };

  const runTurn = async (
    input: ChatTurnInput,
    sink: (event: ChatEvent) => void,
  ): Promise<ChatTurnOutcome> => {
    const text = input.text.trim();
    if (!text) fail("没有要发送的内容");
    const providers = await context.listProviders();
    if (!providers.some((provider) => provider.id === input.providerId)) {
      throw new AppError("not_found", "找不到这个 AI 渠道，它可能已经被删除");
    }
    // 连接必须已经打开（没打开时 relationsOf 会抛"还没有连接"）
    const tables = context.relationsOf(input.connectionId);

    let conversation: Conversation;
    if (input.conversationId === null) {
      conversation = {
        id: context.newId(),
        connectionId: input.connectionId,
        title: titleOf(text),
        createdAt: now(),
        updatedAt: now(),
        messages: [],
      };
      conversations.unshift(conversation);
    } else {
      conversation = conversationOf(input.conversationId, input.connectionId);
    }
    if (running.has(conversation.id)) {
      fail("这次对话正在回答中：请等它说完，或者先中止");
    }
    running.add(conversation.id);
    const turn: Turn = {
      id: context.newId(),
      connectionId: input.connectionId,
      conversation,
    };
    cancelledTurns.delete(turn.id);

    const since = conversation.messages.length;
    let round = 0;
    const nextRound = (): void => sink({ kind: "round", round: ++round });
    let stop: ChatTurnOutcome["stop"] = "answered";
    let answer = "";

    append(conversation, { role: "user", text });
    sink({
      kind: "started",
      turnId: turn.id,
      conversationId: conversation.id,
      userMessageId: conversation.messages.at(-1)?.id ?? 0,
    });
    try {
      nextRound();
      const sql = sqlIn(text);
      const wantsWrite =
        sql !== null
          ? !isSelect(sql)
          : /(删除|删掉|改成|修改|更新|清空|新建|创建|插入|写入|drop|delete|update|insert|truncate)/i.test(
              text,
            );
      const wantsSample = /(示例数据|样例|sample)/i.test(text);
      const wantsSchema = !wantsWrite && /(结构|字段|有哪些列|schema)/i.test(text);
      const table =
        tables.find((name) => new RegExp(`\\b${name}\\b`, "i").test(text)) ?? tables[0] ?? null;
      // 用户点名的写语句（```sql 块里给的）才能提议；没点名的只是聊聊怎么写
      const explicitWrite = wantsWrite && sql !== null;

      if (explicitWrite && sql !== null) {
        const outcome = await propose(sink, turn, sql);
        nextRound();
        if (outcome.status === "written") {
          answer = [
            `已经按你的确认执行了这条语句，影响 ${outcome.rowsAffected} 行。`,
            "",
            "```sql",
            sql,
            "```",
            "",
            outcome.undoable
              ? `要撤销可以按 ${shortcuts.label("Z", true)}，或者到变更历史里操作。`
              : "",
          ]
            .filter(Boolean)
            .join("\n");
        } else if (outcome.status === "declined") {
          answer = [
            "好的，这条语句没有执行：",
            "",
            "```sql",
            sql,
            "```",
            "",
            "需要我换个写法再提议一次吗？",
          ].join("\n");
        } else {
          answer = `这条语句我没法提议：${"reason" in outcome ? outcome.reason : "没有执行"}\n\n可以换一种写法，或者自己核对后在 SQL 编辑器里执行。`;
        }
      } else if (wantsSample && table !== null) {
        const args: ToolArguments = { tool: "get_sample_rows", table, limit: 5 };
        const outcome = callTool(sink, turn, args, () => {
          if (preferences.get(input.connectionId) !== true) {
            record(turn, "sample_off", null, "没有打开「允许发送示例数据」", null);
            return {
              status: "refused",
              reason:
                "用户没有在这条连接上打开「允许发送示例数据」，看不到示例数据。可以请用户在 AI 助手页打开它",
            };
          }
          return query(turn, "sample", `SELECT * FROM ${table} LIMIT 5`);
        });
        nextRound();
        answer =
          outcome.status === "rows"
            ? `这是 \`${table}\` 的前 ${outcome.rows.rows.length} 行。`
            : `示例数据没有发给我：${"reason" in outcome ? outcome.reason : ""}`;
      } else if (wantsSchema && table !== null) {
        const target = table;
        callTool(sink, turn, { tool: "get_table_schema", table: target }, () => ({
          status: "schema",
          table: target,
          structure: context.structureOf(input.connectionId, target),
        }));
        nextRound();
        const structure = context.structureOf(input.connectionId, target);
        answer = [
          `表 \`${target}\` 有 ${structure.columns.length} 列：`,
          "",
          "| 列 | 类型 | 可空 |",
          "|---|---|---|",
          ...structure.columns.map(
            (column) =>
              `| ${column.name} | ${column.declaredType} | ${column.nullable ? "是" : "否"} |`,
          ),
          "",
          "需要我基于这张表写一条查询吗？",
        ].join("\n");
      } else if (table !== null) {
        const select = sql ?? `SELECT * FROM ${table} LIMIT ${Math.min(5, context.rowLimit())}`;
        const outcome = callTool(sink, turn, { tool: "run_readonly_sql", sql: select }, () =>
          query(turn, "read", select),
        );
        nextRound();
        answer =
          outcome.status === "rows"
            ? [
                `我在 \`${table}\` 里查到 ${outcome.rows.rows.length} 行：`,
                "",
                "```sql",
                select,
                "```",
                "",
                "结果在下面的表格里。需要我接着分析吗？",
              ].join("\n")
            : `这条查询没有成功：${"reason" in outcome ? outcome.reason : ""}`;
      } else {
        answer = [
          "我可以帮你：",
          "",
          "- 用自然语言查询数据（只读，一次最多带回 200 行）；",
          "- 查看表的结构、行数和执行计划；",
          "- 提议写操作——**由你在确认卡片上决定**执不执行，我没有任何办法自己写入。",
          "",
          "例如可以对我说：「看看 customers 里有哪些数据」；要提议写操作，把语句放在 ```sql 代码块里。",
        ].join("\n");
      }
      await stream(sink, turn, answer);
      append(conversation, { role: "assistant", kind: "answer", text: answer });
    } catch (err) {
      if (!(err instanceof AppError) || err.message !== "用户中止了这一轮") throw err;
      stop = "cancelled";
    } finally {
      running.delete(conversation.id);
      cancelledTurns.delete(turn.id);
    }
    if (stop === "cancelled") append(conversation, { role: "notice", text: "用户中止了这一轮" });
    sink({ kind: "context", context: CONTEXT });
    return {
      turnId: turn.id,
      conversationId: conversation.id,
      messages: conversation.messages.slice(since),
      context: CONTEXT,
      usage: await context.dayUsage(input.providerId),
      warning: null,
      stop,
    };
  };

  return {
    chatTakeInterrupted: async () => null,
    chatSend: (input, onEvent) => runTurn(input, onEvent),

    chatDecide: async (turnId, decision) => {
      const settle = awaiting.get(turnId);
      if (!settle) fail("这份提议已经不在等待确认了（已过期，或者这一轮已经结束）");
      settle(decision);
    },

    chatCancel: async (turnId) => {
      const settle = awaiting.get(turnId);
      if (settle) {
        settle({ decision: "rejected", reason: "用户中止了这一轮，这个写操作没有执行" });
      }
      // 不在等用户的那一轮：下一次送文字之前就会停下（见 stream）
      cancelledTurns.add(turnId);
    },

    chatConversations: async (connectionId) => {
      await delay(40);
      return conversations
        .filter((conversation) => !connectionId || conversation.connectionId === connectionId)
        .map(toSummary);
    },
    chatSearch: async (connectionId, query) => {
      await delay(40);
      const needle = query.trim().toLowerCase();
      if (!needle) return [];
      return conversations
        .filter((conversation) => !connectionId || conversation.connectionId === connectionId)
        .filter((conversation) =>
          conversation.messages.some(
            (message) =>
              (message.role === "user" || message.role === "assistant") &&
              message.text.toLowerCase().includes(needle),
          ),
        )
        .map(toSummary);
    },
    chatMessages: async (conversationId, limit, beforeId) => {
      await delay(40);
      const messages = findConversation(conversationId).messages;
      if (limit === undefined) return [...messages];
      return messages
        .filter((m) => beforeId === undefined || m.id < beforeId)
        .slice(-Math.max(1, Math.min(limit, 200)));
    },
    chatDeleteConversation: async (conversationId) => {
      await delay(40);
      conversations.splice(conversations.indexOf(findConversation(conversationId)), 1);
    },
    chatSchemaOptions: async (connectionId) => {
      await delay(40);
      const groups = new Map<string, SchemaGroup>();
      for (const name of context.relationsOf(connectionId)) {
        const dot = name.lastIndexOf(".");
        const schema = dot < 0 ? "" : name.slice(0, dot);
        const group = groups.get(schema) ?? { schema, tables: [] };
        group.tables.push({
          name,
          kind: "table",
          columns: context.structureOf(connectionId, name).columns.length,
        });
        groups.set(schema, group);
      }
      return [...groups.values()];
    },
    // 偏好和行数上限是本地配置，用不着连接已经打开（与后端一致）
    chatRowLimit: async () => {
      await delay(40);
      return context.rowLimit();
    },
    chatPreferences: async (connectionId) => {
      await delay(40);
      return { sampleData: preferences.get(connectionId) === true };
    },
    chatSetSampleData: async (connectionId, enabled) => {
      await delay(40);
      preferences.set(connectionId, enabled);
      return { sampleData: enabled };
    },

    safetyAiEvents: async (connectionId) => {
      await delay(40);
      return aiEvents.filter((event) => !connectionId || event.connectionId === connectionId);
    },
  };
}
