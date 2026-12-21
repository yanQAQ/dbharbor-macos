import { Children, isValidElement, useMemo, type ReactNode } from "react";
import ReactMarkdown, { type Components } from "react-markdown";
import remarkGfm from "remark-gfm";
import { SqlBlock } from "./SqlBlock";

const INLINE_CODE =
  "rounded bg-neutral-100 px-1 py-0.5 font-mono text-[12px] text-neutral-800 dark:bg-neutral-800 dark:text-neutral-200";

function codeOf(preChild: ReactNode): { language: string; code: string } | null {
  if (!isValidElement(preChild)) return null;
  const props = preChild.props as { className?: string; children?: ReactNode };
  const language = /language-([\w:-]+)/.exec(props.className ?? "")?.[1]?.toLowerCase();
  if (!language) return null;
  return { language, code: String(props.children ?? "").replace(/\n$/, "") };
}

/**
 * 模型回答的 Markdown。不使用 innerHTML：react-markdown 把 Markdown 解析成 React 元素，
 * 回答里的 HTML（包括查询结果里夹带的脚本）只会被当成文字。
 *
 * SQL 代码块换成带"复制 / 在编辑器中打开 / 执行（只读）"的块；降级协议下模型写的
 * ```sql:readonly / ```sql:write 也是 SQL 块——它们出现在回答里时只是文字，不会被执行
 * （要执行的是后端解析出来的工具调用）。
 */
export function Markdown({
  text,
  connectionId,
  onFollowUp,
}: {
  text: string;
  connectionId: string | null;
  onFollowUp?: (prompt: string) => void;
}) {
  const components = useMemo<Components>(
    () => ({
      code: ({ node, className, children, ...rest }) => {
        void node;
        return className ? (
          <code className={className} {...rest}>
            {children}
          </code>
        ) : (
          <code className={INLINE_CODE} {...rest}>
            {children}
          </code>
        );
      },
      pre: ({ node, children }) => {
        void node;
        const block = codeOf(Children.toArray(children)[0]);
        if (block?.language.startsWith("sql")) {
          return <SqlBlock sql={block.code} connectionId={connectionId} onFollowUp={onFollowUp} />;
        }
        return (
          <pre className="my-2 overflow-x-auto rounded-md border border-neutral-200 bg-neutral-50 p-3 font-mono text-xs leading-5 dark:border-neutral-800 dark:bg-neutral-900">
            {children}
          </pre>
        );
      },
      a: ({ node, ...rest }) => {
        void node;
        return <a {...rest} target="_blank" rel="noopener noreferrer" />;
      },
      // 表格可能很宽：让它自己横向滚动
      table: ({ node, ...rest }) => {
        void node;
        return (
          <div className="my-2 overflow-x-auto">
            <table {...rest} />
          </div>
        );
      },
    }),
    [connectionId, onFollowUp],
  );

  return (
    <div className="min-w-0 space-y-2 text-[13px] leading-6 text-neutral-800 dark:text-neutral-200 [&_a]:text-blue-700 [&_a]:underline dark:[&_a]:text-blue-300 [&_blockquote]:border-l-2 [&_blockquote]:border-neutral-300 [&_blockquote]:pl-3 [&_blockquote]:text-neutral-500 [&_h1]:text-lg [&_h1]:font-semibold [&_h2]:text-base [&_h2]:font-semibold [&_h3]:text-[14px] [&_h3]:font-semibold [&_li]:my-0.5 [&_ol]:list-decimal [&_ol]:pl-5 [&_p]:my-1 [&_table]:w-full [&_td]:border [&_td]:border-neutral-200 [&_td]:px-2 [&_td]:py-1 [&_td]:text-left [&_td]:align-top dark:[&_blockquote]:border-neutral-700 dark:[&_td]:border-neutral-800 [&_th]:border [&_th]:border-neutral-200 [&_th]:bg-neutral-100 [&_th]:text-neutral-900 [&_th]:px-2 [&_th]:py-1 [&_th]:text-left [&_th]:font-medium dark:[&_th]:border-neutral-800 dark:[&_th]:bg-neutral-800 dark:[&_th]:text-neutral-100 [&_ul]:list-disc [&_ul]:pl-5">
      <ReactMarkdown remarkPlugins={[remarkGfm]} components={components}>
        {text}
      </ReactMarkdown>
    </div>
  );
}
