import { formatCell } from "@/features/connections/valueFormat";
import { useChatStore } from "@/stores/chat";
import { useEditorStore } from "@/stores/editor";
import { useGridSelectionStore } from "@/stores/gridSelection";

/** 快捷指令的结果：填进输入框的一句话，或者"现在用不了"的原因。 */
export type QuickPrompt = { prompt: string } | { problem: string };

const editorSql = (): string | null => {
  const editor = useEditorStore.getState();
  const tab = editor.tabs.find((candidate) => candidate.id === editor.activeId);
  return tab?.sql.trim() || null;
};

/** 解释这条 SQL：取 SQL 编辑器当前标签里的语句。 */
export function explainSqlPrompt(): QuickPrompt {
  const sql = editorSql();
  if (!sql) return { problem: "SQL 编辑器里没有打开的语句：先在那里写好或者选中一条" };
  return {
    prompt: `请逐句解释这条 SQL 做了什么，有没有风险或者明显的性能问题：\n\n\`\`\`sql\n${sql}\n\`\`\``,
  };
}

/** 优化建议：同样取 SQL 编辑器当前标签里的语句。 */
export function optimizeSqlPrompt(): QuickPrompt {
  const sql = editorSql();
  if (!sql) return { problem: "SQL 编辑器里没有打开的语句：先在那里写好或者选中一条" };
  return {
    prompt: `请给出这条 SQL 的优化建议（索引、改写）。需要的话可以看表的结构或者执行计划：\n\n\`\`\`sql\n${sql}\n\`\`\``,
  };
}

/**
 * 由选中行生成 INSERT：把数据网格里此刻选中的行（原值）交给模型，让它逐行生成一条 INSERT
 * 并**提议**给用户确认。选中的行会原样发给渠道——这是用户点了这个按钮才发生的。
 */
export function insertFromSelectionPrompt(): QuickPrompt {
  const selection = useGridSelectionStore.getState().selection;
  if (!selection) return { problem: "先在数据网格里选中几行，再来这里生成 INSERT" };
  // 选中的行属于哪条连接，就把它们交给哪条连接上的 AI 助手
  const chatConnection = useChatStore.getState().connectionId;
  if (chatConnection !== null && chatConnection !== selection.connectionId) {
    return { problem: "选中的行属于另一条连接：先在 AI 助手里切到那条连接" };
  }
  const rows = selection.rows.map((cells) =>
    Object.fromEntries(
      selection.columns.map((column, index) => [column, formatCell(cells[index])]),
    ),
  );
  return {
    prompt: [
      `下面是表 ${selection.table} 里选中的 ${rows.length} 行。请为每一行生成一条 INSERT 语句：主键换成不冲突的新值，其余照搬。`,
      "用 propose_sql_change 提议给我，不要自己执行。",
      "",
      "```json",
      JSON.stringify(rows, null, 2),
      "```",
    ].join("\n"),
  };
}

/** 生成测试数据：先看选中表的结构，再提议若干行 INSERT。 */
export function testDataPrompt(table: string | null): QuickPrompt {
  // 表名放进反引号、后面留一个空格："表 customers生成"这样中英文挨在一起不好读
  const name = table ? `表 \`${table}\` ` : "我勾选的那几张表";
  return {
    prompt: `请为${name}生成 5 行符合列类型和约束的测试数据，先用 get_table_schema 看清结构，再用 propose_sql_change 把 INSERT 语句提议给我，不要自己执行。`,
  };
}

export const QUICK_PROMPTS: readonly {
  id: "explain" | "optimize" | "insert" | "testdata";
  label: string;
  title: string;
  build: (table: string | null) => QuickPrompt;
}[] = [
  {
    id: "explain",
    label: "解释这条 SQL",
    title: "把 SQL 编辑器当前标签里的语句交给 AI 解释",
    build: () => explainSqlPrompt(),
  },
  {
    id: "optimize",
    label: "优化建议",
    title: "让 AI 给 SQL 编辑器当前标签里的语句提优化建议",
    build: () => optimizeSqlPrompt(),
  },
  {
    id: "insert",
    label: "由选中行生成 INSERT",
    title: "把数据网格里选中的行发给 AI，让它生成 INSERT 的提议",
    build: () => insertFromSelectionPrompt(),
  },
  {
    id: "testdata",
    label: "生成测试数据",
    title: "让 AI 提议几行测试数据的 INSERT",
    build: testDataPrompt,
  },
];
