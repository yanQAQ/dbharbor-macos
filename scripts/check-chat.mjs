#!/usr/bin/env node
// 用应用实际的对话 store 模拟 IPC 迟到、失联和连接切换。无需真实凭据或网络。
import assert from "node:assert/strict";
import { mock } from "node:test";
import { createServer } from "vite";

const server = await createServer({
  server: { middlewareMode: true, hmr: false, watch: null },
  optimizeDeps: { noDiscovery: true },
  logLevel: "error",
});
try {
  const { useChatStore: chat, applyEvent } = await server.ssrLoadModule("/src/stores/chat.ts");
  const { ipc } = await server.ssrLoadModule("/src/lib/ipc.ts");
  const state = chat.getState;
  const provider = { id: "test", timeoutSecs: 5 };
  const started = (id, userMessageId = 1) => ({
    kind: "started",
    turnId: "turn-" + id,
    conversationId: id,
    userMessageId,
  });
  const cancelled = [];
  const discarded = [];
  ipc.chatCancel = async (turnId) => cancelled.push(turnId);
  ipc.safetyDiscard = async (id) => discarded.push(id);
  ipc.chatConversations = async () => [];
  ipc.chatMessages = async () => [];
  let sendCount = 0;
  ipc.chatSend = () => {
    sendCount++;
    throw Error("不应发送");
  };
  let connected;
  ipc.connectDatabase = () =>
    new Promise((resolve) => {
      connected = resolve;
    });
  await state().setConnection("a");
  const connecting = state().send("未发送的问题", provider);
  state().cancel();
  await connecting;
  assert.equal(state().running, false);
  assert.equal(state().retryText, "未发送的问题");
  connected({ engine: "test" });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(sendCount, 0, "建立连接期间停止不能向模型发送问题");

  let late;
  const pending = () => new Promise(() => {});
  ipc.chatSend = (_, sink) => {
    late = sink;
    return pending();
  };
  const sending = state().send("第一条", provider);
  await Promise.resolve();
  state().cancel();
  await sending;
  late(started("old"));
  late({ kind: "text_delta", text: "迟到的回答" });
  assert.deepEqual(cancelled, ["turn-old"]);
  assert.equal(state().conversationId, null);
  assert.deepEqual(state().live, []);

  ipc.connectDatabase = async () => ({ engine: "test" });
  const previous = state().send("连接 A", provider);
  await Promise.resolve();
  late(started("a"));
  const stale = late;
  await state().setConnection("b");
  await previous;
  stale({ kind: "awaiting_proposal", callId: "x", proposal: { id: "abandoned" } });
  assert.deepEqual(discarded, ["abandoned"]);
  assert.equal(state().awaiting, null);
  assert.equal(state().connectionId, "b");
  assert.equal(state().running, false);
  assert.ok(cancelled.includes("turn-a"));

  let finish;
  ipc.chatSend = (_, sink) =>
    new Promise((resolve) => {
      finish = resolve;
      sink(started("origin"));
    });
  const original = state().send("内容", provider);
  await new Promise((resolve) => setImmediate(resolve));
  await state().openConversation("other");
  finish({
    conversationId: "origin",
    stop: "answered",
    messages: [
      { id: 1, role: "user", text: "内容" },
      { id: 2, role: "assistant", kind: "answer", text: "回答" },
    ],
  });
  await original;
  assert.equal(state().conversationId, "other");
  assert.deepEqual(state().messages, [], "切换后旧回答不能覆盖新对话");

  mock.timers.enable({ apis: ["setTimeout"] });
  ipc.chatSend = (_, sink) => {
    late = sink;
    sink(started("other"));
    return pending();
  };
  ipc.chatConversations = pending;
  ipc.chatMessages = pending;
  const stalled = state().send("渠道失联", provider);
  await Promise.resolve();
  mock.timers.tick(55_000);
  late({ kind: "text_delta", text: "有进度" });
  mock.timers.tick(10_000);
  assert.ok(state().running, "有进度时不能按发送时刻超时");
  mock.timers.tick(50_000);
  await stalled;
  assert.equal(state().running, false, "历史读取挂起时仍需解除等待");
  assert.match(state().error, /没有收到进度/);
  assert.equal(state().retryText, "渠道失联");
  const confirmation = state().send("等待确认", provider);
  await Promise.resolve();
  late({
    kind: "awaiting_proposal",
    callId: "x",
    proposal: { id: "p", expiresAt: Date.now() + 600_000 },
  });
  mock.timers.tick(80_000);
  assert.ok(state().running && state().awaiting, "等待确认不能套用渠道超时");
  state().cancel();
  mock.timers.tick(3000);
  await confirmation;
  assert.equal(state().running, false);
  assert.ok(discarded.includes("p"));
  mock.timers.reset();

  let live = [];
  for (let i = 0; i < 100; i++) {
    live = applyEvent(live, {
      kind: "tool_started",
      callId: "reused",
      arguments: { tool: "run_readonly_sql", sql: "SELECT " + i },
    });
    live = applyEvent(live, {
      kind: "tool_finished",
      callId: "reused",
      outcome: { status: "count", rows: i },
    });
  }
  assert.ok(live.length <= 80);
  assert.equal(live.filter((item) => item.outcome).length, 8);
  assert.equal(live.at(-2).outcome.rows, 98, "重复调用编号不能改动旧工具结果");
  const firstPiece = applyEvent(live, { kind: "text_delta", text: "前" });
  const secondPiece = applyEvent(firstPiece, { kind: "text_delta", text: "后" });
  assert.equal(secondPiece.length, 80);
  assert.equal(firstPiece.at(-1).text, "前");
  assert.equal(secondPiece.at(-1).text, "前后");
  assert.equal(secondPiece.at(-2), live.at(-1), "流式更新应复用已完成的工具卡片");
  ipc.chatSend = async (_, sink) => {
    sink(started("other", 3));
    sink({ kind: "text_delta", text: "片段" });
    return {
      conversationId: "other",
      messages: [
        { id: 3, role: "user", text: "继续" },
        { id: 4, role: "assistant", kind: "answer", text: "完整回答" },
      ],
      stop: "answered",
    };
  };
  const snapshots = [];
  const unsubscribe = chat.subscribe(({ messages, live }) => {
    if (messages.at(-1)?.role === "assistant") snapshots.push(live.length);
  });
  await state().send("继续", provider);
  unsubscribe();
  assert.deepEqual(snapshots, [0], "落盘回答和临时预览应在同一次更新中切换");
  assert.equal(state().messages.at(-1).text, "完整回答", "以最终回答为准，避免 IPC 末段丢失");
  assert.equal(state().error, null);
  assert.equal(state().running, false);
  const archive = Array.from({ length: 145 }, (_, i) => ({
    id: i + 1,
    role: "user",
    text: "问题" + i,
  }));
  let reads = 0;
  ipc.chatMessages = async (_, limit, beforeId = Infinity) => {
    reads++;
    return archive.filter((m) => m.id < beforeId).slice(-limit);
  };
  await state().openConversation("archive");
  assert.equal(state().messages.length, 60);
  assert.equal(state().messages[0].id, 86);
  await Promise.all([state().loadEarlier(), state().loadEarlier()]);
  assert.equal(reads, 2, "首次读取后并发翻页只应增加一次 IPC");
  assert.equal(state().messages.length, 120, "并发加载同一页只合并一次");
  await state().loadEarlier();
  assert.deepEqual(state().messages, archive, "分页合并顺序保持不变");
  assert.equal(state().hasEarlier, false);
  await state().openConversation("retry");
  const readPage = ipc.chatMessages;
  ipc.chatMessages = async () => {
    throw Error("分页读取失败");
  };
  await state().loadEarlier();
  assert.equal(state().messages.length, 60);
  ipc.chatMessages = readPage;
  await state().loadEarlier();
  assert.equal(state().messages.length, 120, "读取失败后同一页可以重新加载");
  let release;
  ipc.chatMessages = () =>
    new Promise((resolve) => {
      release = resolve;
    });
  const slow = state().openConversation("slow");
  state().newConversation();
  release(archive);
  await slow;
  assert.deepEqual(state().messages, [], "迟到的历史不能覆盖新对话");
  console.log("AI 对话停止、跨连接隔离、迟到事件、响应超时、写提议、历史分页和预览上限检查通过");
} finally {
  mock.timers.reset();
  await server.close();
}
