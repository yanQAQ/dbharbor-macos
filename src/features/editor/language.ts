import { MSSQL, MySQL, PostgreSQL, SQLite, sql } from "@codemirror/lang-sql";
import { EditorState, type Extension } from "@codemirror/state";
import type { SchemaEntry } from "@/lib/types";
import { columnsSource, completionSchema, type SqlDialectName } from "./shared";

const dialects = { sqlite: SQLite, mysql: MySQL, postgres: PostgreSQL, mssql: MSSQL };

// 同一连接的编辑器标签共享结构快照。CodeMirror 的语言支持和补全源不含文档状态，
// 只按快照复用，换方言、默认模式或刷新结构时重建，旧快照可以随会话一起回收。
const extensions = new WeakMap<
  SchemaEntry[],
  { dialect: SqlDialectName; defaultSchema: string | null; extension: Extension }
>();

export function languageExtension(
  dialect: SqlDialectName,
  schema: SchemaEntry[] | null,
  defaultSchema: string | null,
): Extension {
  if (!schema) return sql({ dialect: dialects[dialect] });
  const cached = extensions.get(schema);
  if (cached?.dialect === dialect && cached.defaultSchema === defaultSchema)
    return cached.extension;

  const columns = columnsSource(schema);
  const extension = [
    sql({
      dialect: dialects[dialect],
      schema: completionSchema(schema),
      defaultSchema: defaultSchema ?? undefined,
    }),
    EditorState.languageData.of(() => [{ autocomplete: columns }]),
  ];
  extensions.set(schema, { dialect, defaultSchema, extension });
  return extension;
}
