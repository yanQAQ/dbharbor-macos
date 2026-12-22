#!/usr/bin/env node
// 通过 Vite 直接加载应用中的缓存和工作区，不启动 WebView 或数据库。
import assert from "node:assert/strict";
import { CompletionContext } from "@codemirror/autocomplete";
import { EditorState } from "@codemirror/state";
import { createServer } from "vite";

const server = await createServer({
  server: { middlewareMode: true, hmr: false, watch: null },
  optimizeDeps: { noDiscovery: true },
  logLevel: "error",
});
try {
  const { QueryCache, SessionCache } = await server.ssrLoadModule("/src/lib/sessionCache.ts");
  const { useWorkspaceStore: workspace, refreshAfterWrite } = await server.ssrLoadModule(
    "/src/stores/workspace.ts",
  );
  const { ipc } = await server.ssrLoadModule("/src/lib/ipc.ts");
  const cache = new QueryCache(2);
  let calls = 0;
  const read = async () => ++calls;
  await Promise.all([cache.load("a", read), cache.load("a", read)]);
  await cache.load("b", read);
  await cache.load("a", read);
  assert.equal(calls, 2, "并发和重复读取同一键都只发一次请求");
  await cache.load("c", read);
  assert.equal(cache.peek("b"), undefined, "淘汰最久未使用的条目");
  assert.equal(cache.peek("a").data, 1);

  let finish;
  const late = cache.load(
    "a",
    () =>
      new Promise((resolve) => {
        finish = resolve;
      }),
    true,
  );
  cache.clear();
  await cache.load("a", async () => "new");
  finish("old");
  await late;
  assert.equal(cache.peek("a").data, "new", "刷新前发出的旧请求不能覆盖新结果");
  await cache.load(
    "a",
    async () => {
      throw new Error("offline");
    },
    true,
  );
  assert.equal(cache.peek("a").error.message, "offline");
  await cache.load("a", read);
  assert.equal(cache.peek("a").data, 4, "失败后允许重试");

  const stale = new QueryCache(1, 0);
  await stale.load("a", async () => "before");
  const pending = stale.load("a", async () => "after");
  assert.equal(stale.peek("a").data, "before", "元数据再验证时保留原值");
  await pending;
  assert.equal(stale.peek("a").data, "after");

  const previews = new QueryCache(2);
  const live = previews.load(
    "objects",
    () =>
      new Promise((resolve) => {
        finish = resolve;
      }),
    false,
    async () => "disk",
  );
  await Promise.resolve();
  assert.equal(previews.peek("objects").data, "disk", "等待实时请求时先展示本机预览");
  assert.ok(previews.peek("objects").pending);
  finish("live");
  await live;
  assert.equal(previews.peek("objects").data, "live");
  await previews.load(
    "diagram",
    async () => "current",
    false,
    () =>
      new Promise((resolve) => {
        finish = resolve;
      }),
  );
  finish("late preview");
  await Promise.resolve();
  assert.equal(previews.peek("diagram").data, "current", "迟到的预览不能覆盖实时结果");
  previews.clear();
  let previewCalls = 0;
  await previews.load(
    "diagram",
    async () => "refreshed",
    false,
    async () => ++previewCalls,
  );
  assert.equal(previewCalls, 0, "手动刷新后不再回读旧预览");
  const badDisk = new QueryCache(1);
  await badDisk.load(
    "objects",
    async () => "connected",
    false,
    async () => {
      throw new Error("unavailable");
    },
  );
  assert.equal(badDisk.peek("objects").data, "connected", "磁盘故障不影响在线读取");
  const expired = new QueryCache(1, 0, "rows");
  const unsubscribe = expired.subscribe("a", () => {});
  await expired.load("a", async () => "old");
  assert.equal(expired.peek("a").data, "old", "当前页面上的编辑不受过期影响");
  unsubscribe();
  assert.equal(expired.peek("a"), undefined, "过期的行不能在下次打开时继续显示");

  const { rows } = new SessionCache();
  const leave = rows.subscribe("page", () => {});
  let cancelled = false;
  const request = rows.load(
    "page",
    (signal) =>
      new Promise((resolve) => {
        signal.addEventListener("abort", () => {
          cancelled = true;
          resolve({ rows: [] });
        });
      }),
  );
  leave();
  await request;
  assert.ok(cancelled && !rows.peek("page"), "离开数据页时取消读取，结果不能回填");
  const close = rows.subscribe("large", () => {});
  await rows.load("large", async () => ({
    rows: [{ key: [], cells: [{ value: "x".repeat(2_000_000) }] }],
  }));
  close();
  assert.equal(rows.peek("large"), undefined, "大字段不留在缓存里");

  const clearedIds = [];
  ipc.metadataForget = async (id) => {
    clearedIds.push(id);
  };
  ipc.connectDatabase = async () => ({ engine: "test", readOnly: false });
  ipc.disconnectDatabase = async () => {};
  for (const id of ["a", "b"]) await workspace.getState().openTab(id);
  const [a, b] = workspace.getState().tabs;
  for (const tab of [a, b]) {
    await tab.cache.diagrams.load("graph", async () => tab.connectionId);
    await tab.cache.rows.load("page", async () => ({ rows: [] }));
  }
  refreshAfterWrite({ connectionId: "a", source: "editor", statements: ["UPDATE t SET x = 1"] });
  assert.ok(!a.cache.rows.peek("page") && a.cache.diagrams.peek("graph"), "普通写入只刷新行");
  refreshAfterWrite({ connectionId: "a", source: "copy", statements: ["CREATE TABLE t (id int)"] });
  assert.ok(
    !a.cache.diagrams.peek("graph") && b.cache.diagrams.peek("graph"),
    "只刷新实际目标连接",
  );
  assert.deepEqual(clearedIds, ["a"], "只有结构写入清除目标连接的磁盘预览");
  refreshAfterWrite({ connectionId: "temporary", source: "schema", statements: [] });
  assert.deepEqual(clearedIds, ["a", "temporary"], "临时连接也需要清除旧预览");
  await workspace.getState().openTab("b");
  const reconnected = workspace.getState().tabs.at(-1);
  assert.notEqual(reconnected.cache, b.cache);
  assert.equal(b.cache.rows.peek("page"), undefined, "重连时清空旧会话的网格");
  assert.equal(reconnected.cache.diagrams.peek("graph"), undefined);
  await workspace.getState().closeTab("b");
  assert.equal(workspace.getState().tabs.length, 1);

  const { completionSchema } = await server.ssrLoadModule("/src/features/editor/shared.ts");
  const { languageExtension } = await server.ssrLoadModule("/src/features/editor/language.ts");
  const schema = [
    { name: "public.orders", columns: ["order_id", "amount"] },
    { name: "public.customers", columns: ["customer_id"] },
    { name: "sales.orders", columns: ["sales_id"] },
  ];
  const index = completionSchema([
    ...schema,
    { name: "__proto__.constructor", columns: ["id"] },
    { name: "public.__proto__", columns: ["field"] },
    { name: "unqualified", columns: ["name"] },
  ]);
  assert.deepEqual(index.public.orders, ["order_id", "amount"]);
  assert.deepEqual(index.public.customers, ["customer_id"]);
  assert.deepEqual(index.public.__proto__, ["field"]);
  assert.deepEqual(index.__proto__.constructor, ["id"]);
  assert.deepEqual(index.unqualified, ["name"]);
  const labels = async (extensions) => {
    const doc = "SELECT orders.";
    const state = EditorState.create({ doc, extensions });
    const context = new CompletionContext(state, doc.length, true);
    const sources = state.languageDataAt("autocomplete", doc.length);
    const results = await Promise.all(sources.map((source) => source(context)));
    return results.flatMap((result) => result?.options.map((option) => option.label) ?? []);
  };
  const original = languageExtension("postgres", schema, "public");
  assert.equal(languageExtension("postgres", schema, "public"), original, "同一结构可跨标签复用");
  assert.deepEqual(await labels(original), ["order_id", "amount"]);
  const sales = languageExtension("postgres", schema, "sales");
  assert.deepEqual(await labels(sales), ["sales_id"], "默认模式变化后需要重新补全");
  assert.notEqual(languageExtension("mysql", schema, "sales"), sales, "方言变化后需要重建");
  const updated = [{ name: "public.orders", columns: ["new_id"] }];
  assert.deepEqual(await labels(languageExtension("postgres", updated, "public")), ["new_id"]);
  assert.deepEqual(await labels(original), ["order_id", "amount"], "不同快照的补全互不影响");
  console.log("会话缓存、请求合并、过期、取消、写入失效、重连和 SQL 补全检查通过");
} finally {
  await server.close();
}
