import { shortcuts } from "@/lib/platform";
import { useTranslate } from "@/lib/useTranslate";
import { useEffect, useImperativeHandle, useRef, useState, type Ref } from "react";
import { sql } from "@codemirror/lang-sql";
import { HighlightStyle, syntaxHighlighting } from "@codemirror/language";
import {
  Compartment,
  EditorState,
  Prec,
  StateEffect,
  StateField,
  Transaction,
  type Extension,
  type Range,
} from "@codemirror/state";
import { Decoration, EditorView, keymap, placeholder, type DecorationSet } from "@codemirror/view";
import { basicSetup } from "codemirror";
import { tags } from "@lezer/highlight";
import { format as formatSql } from "sql-formatter";
import type { SchemaEntry, SqlPart } from "@/lib/types";
import { toast } from "@/stores/toast";
import {
  columnsSource,
  completionSchema,
  dialectFor,
  formatLanguage,
  isWrite,
  statementAt,
  type RunKind,
  type SqlDialectName,
} from "./shared";

export interface SqlEditorHandle {
  /** 把整段文本格式化（⇧⌘F）。格式化不了时提示原因，文本不动。 */
  format: () => void;
  focus: () => void;
  /** 整个换掉文档内容（从历史、收藏载入）。 */
  replaceDoc: (text: string) => void;
  /** 在光标处插入文本（片段），光标落到插入的内容之后。 */
  insertText: (text: string) => void;
  /** 当前选中的文本；没有选中时是空串。 */
  selectedText: () => string;
}

interface SqlEditorProps {
  /** 挂载时的文本与光标；之后的内容只由用户在编辑器里改，这两个属性的变化不再生效。 */
  initialDoc: string;
  initialCursor: number;
  dialect: SqlDialectName;
  /** 补全用的结构；还没取到时为 null（只补关键字）。 */
  schema: SchemaEntry[] | null;
  /** 表名不带库名 / 模式名时，默认它是哪个库 / 模式下面的。 */
  defaultSchema: string | null;
  /** 拆分的结果：用来标出写语句和光标所在的语句。 */
  parts: SqlPart[] | null;
  /** 是不是显示着的那个标签：隐藏期间量不到尺寸，刚显示时要重新量一遍。 */
  active: boolean;
  onChange: (doc: string) => void;
  onCursor: (position: number) => void;
  onRun: (kind: RunKind) => void;
  ref?: Ref<SqlEditorHandle>;
}

// ---------------------------------------------------------------------------
// 语句标记：写语句左边一道琥珀色竖线，不让执行的红色，光标所在的语句铺一层底色
// ---------------------------------------------------------------------------

interface MarkState {
  /** 最近一次拆分的结果；还没拆过时为 null。 */
  parts: SqlPart[] | null;
  decorations: DecorationSet;
}

const setParts = StateEffect.define<SqlPart[] | null>();

function buildMarks(parts: SqlPart[] | null, cursor: number, docLength: number): DecorationSet {
  if (!parts || parts.length === 0) return Decoration.none;
  const current = statementAt(parts, cursor);
  const ranges: Range<Decoration>[] = [];
  parts.forEach((part, index) => {
    // 拆分结果可能落后于文本（改动之后要防抖一会儿才重新拆）：位置不超出当前的文本
    const from = Math.min(part.start, docLength);
    const to = Math.min(part.end, docLength);
    if (to <= from) return;
    const classes = [
      part.refused !== null ? "cm-sql-refused" : isWrite(part) ? "cm-sql-write" : "",
      index === current ? "cm-sql-current" : "",
    ]
      .filter(Boolean)
      .join(" ");
    if (classes) ranges.push(Decoration.mark({ class: classes }).range(from, to));
  });
  return Decoration.set(ranges);
}

const marksField = StateField.define<MarkState>({
  create: () => ({ parts: null, decorations: Decoration.none }),
  update(value, transaction) {
    let parts = value.parts;
    for (const effect of transaction.effects) {
      if (effect.is(setParts)) parts = effect.value;
    }
    if (parts !== value.parts || transaction.selection) {
      return {
        parts,
        decorations: buildMarks(
          parts,
          transaction.state.selection.main.head,
          transaction.state.doc.length,
        ),
      };
    }
    if (transaction.docChanged) {
      // 新的拆分结果还没到：标记先跟着文本走，到了再重画
      return { parts, decorations: value.decorations.map(transaction.changes) };
    }
    return value;
  },
  provide: (field) => EditorView.decorations.from(field, (state) => state.decorations),
});

// ---------------------------------------------------------------------------
// 外观：颜色都取自 styles.css 里的变量，随明暗主题切换
// ---------------------------------------------------------------------------

const editorTheme = EditorView.theme({
  "&": { height: "100%", backgroundColor: "var(--cm-bg)", color: "var(--cm-fg)", fontSize: "14px" },
  ".cm-scroller": { fontFamily: "var(--font-mono)", lineHeight: "1.6", overflow: "auto" },
  ".cm-content": { padding: "10px 0", caretColor: "var(--cm-cursor)" },
  ".cm-placeholder": {
    color: "var(--cm-gutter)",
    fontFamily: "var(--font-sans)",
    fontSize: "13px",
  },
  ".cm-line": { padding: "0 16px" },
  "&.cm-focused": { outline: "none" },
  ".cm-gutters": {
    backgroundColor: "var(--cm-bg)",
    color: "var(--cm-gutter)",
    border: "none",
    paddingLeft: "6px",
  },
  ".cm-activeLineGutter": { backgroundColor: "var(--cm-active)", color: "var(--cm-fg)" },
  ".cm-activeLine": { backgroundColor: "var(--cm-active)" },
  "&.cm-focused .cm-selectionBackground, .cm-selectionBackground, .cm-content ::selection": {
    backgroundColor: "var(--cm-selection)",
  },
  ".cm-cursor, .cm-dropCursor": { borderLeftColor: "var(--cm-cursor)", borderLeftWidth: "2px" },
  ".cm-matchingBracket, &.cm-focused .cm-matchingBracket": {
    backgroundColor: "var(--cm-matching)",
    outline: "none",
  },
  ".cm-nonmatchingBracket": { color: "var(--cm-error)", outline: "none" },
  ".cm-foldGutter .cm-gutterElement": { padding: "0 2px" },
  ".cm-panels": { backgroundColor: "var(--cm-bg)", color: "var(--cm-fg)" },
  ".cm-panels.cm-panels-top": { borderBottom: "1px solid var(--cm-border)" },
  ".cm-searchMatch": {
    backgroundColor: "var(--cm-matching)",
    outline: "1px solid var(--cm-cursor)",
  },
  ".cm-searchMatch.cm-searchMatch-selected": { backgroundColor: "var(--cm-selection)" },
  ".cm-tooltip": {
    backgroundColor: "var(--cm-bg)",
    color: "var(--cm-fg)",
    border: "1px solid var(--cm-border)",
    borderRadius: "6px",
    overflow: "hidden",
  },
  ".cm-tooltip.cm-tooltip-autocomplete > ul > li": { fontFamily: "var(--font-mono)" },
  ".cm-tooltip.cm-tooltip-autocomplete > ul > li[aria-selected]": {
    backgroundColor: "var(--cm-active)",
    color: "var(--cm-fg)",
  },
  ".cm-completionIcon": { opacity: "0.9", width: "1.1em", marginRight: "0.4em" },
  ".cm-sql-write": { boxShadow: "inset 3px 0 0 var(--cm-write)" },
  ".cm-sql-refused": { boxShadow: "inset 3px 0 0 var(--cm-error)" },
  ".cm-sql-current": { backgroundColor: "var(--cm-current)" },
});

const highlight = HighlightStyle.define([
  { tag: tags.keyword, color: "var(--sql-keyword)" },
  { tag: [tags.string, tags.special(tags.string)], color: "var(--sql-string)" },
  { tag: [tags.number, tags.bool, tags.null], color: "var(--sql-number)" },
  {
    tag: [tags.comment, tags.lineComment, tags.blockComment],
    color: "var(--sql-comment)",
    fontStyle: "italic",
  },
  { tag: tags.standard(tags.variableName), color: "var(--sql-builtin)" },
  {
    tag: [tags.function(tags.variableName), tags.function(tags.propertyName)],
    color: "var(--sql-function)",
  },
  { tag: [tags.typeName, tags.standard(tags.name)], color: "var(--sql-type)" },
  { tag: [tags.operator, tags.punctuation, tags.paren], color: "var(--sql-operator)" },
]);

const baseExtensions: Extension = [
  basicSetup,
  EditorState.tabSize.of(2),
  EditorView.lineWrapping,
  syntaxHighlighting(highlight),
  editorTheme,
  marksField,
];

/** 把补全用的结构交给语言包；取不到结构时只补关键字。 */
function languageExtension(
  dialect: SqlDialectName,
  schema: SchemaEntry[] | null,
  defaultSchema: string | null,
): Extension {
  // 这个函数每来一次事务都会被叫一次：补全来源必须在这里面只建一次，每次都新建的话
  // CodeMirror 会把上一回的结果当成别的来源的丢掉
  const columns = columnsSource(schema ?? []);
  return [
    sql({
      dialect: dialectFor(dialect),
      schema: schema ? completionSchema(schema) : undefined,
      defaultSchema: defaultSchema ?? undefined,
    }),
    // 语言包之外再补一层：这一句里提到的表的列名，写在表名前面也能补
    EditorState.languageData.of(() => [{ autocomplete: columns }]),
  ];
}

/** SQL 编辑器（CodeMirror 6）。一个标签一个实例；回调走 ref，实例只在挂载时建一次。 */
export function SqlEditor({
  ref,
  initialDoc,
  initialCursor,
  dialect,
  schema,
  defaultSchema,
  parts,
  active,
  onChange,
  onCursor,
  onRun,
}: SqlEditorProps) {
  const t = useTranslate();
  const containerRef = useRef<HTMLDivElement>(null);
  const viewRef = useRef<EditorView | null>(null);
  const interfaceText = useRef(new Compartment()).current;
  const language = useRef(new Compartment()).current;
  const [initial] = useState(() => ({
    doc: initialDoc,
    cursor: Math.max(0, Math.min(initialCursor, initialDoc.length)),
  }));

  // 回调走 ref：编辑器只建一次，不该因为回调的身份变了就重建
  const callbacks = useRef({ onChange, onCursor, onRun });
  callbacks.current = { onChange, onCursor, onRun };
  const formatRef = useRef<() => void>(() => {});
  formatRef.current = () => {
    const view = viewRef.current;
    if (!view) return;
    const doc = view.state.doc.toString();
    try {
      const formatted = formatSql(doc, {
        language: formatLanguage(dialect),
        keywordCase: "preserve",
      });
      if (formatted === doc) return;
      view.dispatch({
        changes: { from: 0, to: doc.length, insert: formatted },
        // 光标大致留在原处
        selection: { anchor: Math.min(view.state.selection.main.head, formatted.length) },
        annotations: Transaction.userEvent.of("input.format"),
      });
    } catch (err) {
      // 格式化库看不懂的写法（例如函数体）：原文不动，把原因告诉用户
      toast(t("editor.formatError", { error: (err as Error).message }), "error");
    }
  };

  useEffect(() => {
    const parent = containerRef.current;
    if (!parent) return;
    const view = new EditorView({
      parent,
      state: EditorState.create({
        doc: initial.doc,
        selection: { anchor: initial.cursor },
        extensions: [
          baseExtensions,
          interfaceText.of([]),
          language.of(languageExtension(dialect, schema, defaultSchema)),
          EditorView.updateListener.of((update) => {
            if (update.docChanged) callbacks.current.onChange(update.state.doc.toString());
            if (update.selectionSet) callbacks.current.onCursor(update.state.selection.main.head);
          }),
          Prec.high(
            keymap.of([
              {
                key: "Mod-Enter",
                run: () => {
                  callbacks.current.onRun("current");
                  return true;
                },
              },
              {
                key: "Mod-Shift-Enter",
                run: () => {
                  callbacks.current.onRun("all");
                  return true;
                },
              },
              {
                key: "Mod-e",
                run: () => {
                  callbacks.current.onRun("explain");
                  return true;
                },
              },
              {
                key: "Mod-Shift-f",
                run: () => {
                  formatRef.current();
                  return true;
                },
              },
            ]),
          ),
        ],
      }),
    });
    viewRef.current = view;
    return () => {
      view.destroy();
      viewRef.current = null;
    };
    // 实例只在挂载时建一次；语言、结构、标记的变化由下面的 effect 派发进去
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [initial, language, interfaceText]);

  useEffect(() => {
    viewRef.current?.dispatch({
      effects: interfaceText.reconfigure([
        EditorView.contentAttributes.of({ spellcheck: "false", "aria-label": t("nav.editor") }),
        placeholder(t("editor.placeholder", { shortcut: shortcuts.label("Enter") })),
      ]),
    });
  }, [interfaceText, t]);

  useEffect(() => {
    viewRef.current?.dispatch({
      effects: language.reconfigure(languageExtension(dialect, schema, defaultSchema)),
    });
  }, [language, dialect, schema, defaultSchema]);

  useEffect(() => {
    viewRef.current?.dispatch({ effects: setParts.of(parts) });
  }, [parts]);

  useEffect(() => {
    if (active) viewRef.current?.requestMeasure();
  }, [active]);

  useImperativeHandle(ref, () => ({
    format: () => formatRef.current(),
    focus: () => viewRef.current?.focus(),
    replaceDoc: (text) => {
      const view = viewRef.current;
      if (!view) return;
      view.dispatch({
        changes: { from: 0, to: view.state.doc.length, insert: text },
        selection: { anchor: text.length },
      });
    },
    insertText: (text) => {
      const view = viewRef.current;
      if (!view) return;
      const { from, to } = view.state.selection.main;
      // 紧挨着别的词时留出空格，别粘成一个词
      const doc = view.state.doc.toString();
      const word = (char: string | undefined): boolean => char !== undefined && /[\w]/.test(char);
      const insert =
        (word(doc.charAt(from - 1)) ? " " : "") + text + (word(doc.charAt(to)) ? " " : "");
      view.dispatch({
        changes: { from, to, insert },
        selection: { anchor: from + insert.length },
        scrollIntoView: true,
      });
      view.focus();
    },
    selectedText: () => {
      const view = viewRef.current;
      if (!view) return "";
      const { from, to } = view.state.selection.main;
      return view.state.sliceDoc(from, to);
    },
  }));

  return <div ref={containerRef} className="h-full min-h-0 overflow-hidden" />;
}
