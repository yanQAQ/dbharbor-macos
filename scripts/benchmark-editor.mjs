#!/usr/bin/env node
// 同一进程对比新旧 SQL 补全构建。不包括远程元数据查询、编辑器挂载和浏览器绘制。
import assert from "node:assert/strict";
import { PostgreSQL, sql } from "@codemirror/lang-sql";
import { EditorState } from "@codemirror/state";
import { createServer } from "vite";

const server = await createServer({
  server: { middlewareMode: true, hmr: false, watch: null },
  optimizeDeps: { noDiscovery: true },
  logLevel: "error",
});
try {
  const { languageExtension } = await server.ssrLoadModule("/src/features/editor/language.ts");
  const { columnsSource, completionSchema } = await server.ssrLoadModule(
    "/src/features/editor/shared.ts",
  );

  // 原路径每加入一张表都复制一次同级字典。输入固定为 public 下的表。
  function previous(entries) {
    const columns = columnsSource(entries);
    const schema = {};
    for (const entry of entries) {
      const dot = entry.name.lastIndexOf(".");
      const scope = entry.name.slice(0, dot);
      const level = { ...(schema[scope] ?? {}) };
      level[entry.name.slice(dot + 1)] = entry.columns;
      schema[scope] = level;
    }
    const extension = [
      sql({ dialect: PostgreSQL, schema, defaultSchema: "public" }),
      EditorState.languageData.of(() => [{ autocomplete: columns }]),
    ];
    return { extension, schema };
  }

  const times = [];
  for (let run = 0; run <= 5; run++) {
    const entries = Array.from({ length: 3000 }, (_, i) => ({
      kind: "table",
      name: "public.table_" + i,
      columns: ["id", "name", "value", "created_at"],
    }));
    const start = performance.now();
    const baseline = previous(entries);
    const built = performance.now();
    const first = languageExtension("postgres", entries, "public");
    const ready = performance.now();
    const second = languageExtension("postgres", entries, "public");
    const end = performance.now();

    assert.equal(second, first);
    assert.deepEqual(
      Object.entries(completionSchema(entries).public),
      Object.entries(baseline.schema.public),
    );
    const sample = [built - start, ready - built, end - ready];
    console.log("run", run, "ms", ...sample.map((value) => value.toFixed(4)));
    if (run > 0) times.push(sample);
  }
  const medians = ["previous", "first", "reuse"].map((name, column) => {
    const sorted = times.map((row) => row[column]).sort((a, b) => a - b);
    return [name, sorted[2].toFixed(4)];
  });
  console.log("median (ms)", Object.fromEntries(medians));
} finally {
  await server.close();
}
