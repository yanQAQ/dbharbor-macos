/**
 * 连接的颜色标签。后端只校验字符集，具体有哪些颜色由界面决定。
 * 类名必须写成完整的静态字符串，Tailwind 才能把它们收进样式表。
 */
export const CONNECTION_COLORS = [
  { name: "slate", dot: "bg-slate-400 dark:bg-slate-500" },
  { name: "red", dot: "bg-red-500" },
  { name: "amber", dot: "bg-amber-500" },
  { name: "green", dot: "bg-green-500" },
  { name: "teal", dot: "bg-teal-500" },
  { name: "blue", dot: "bg-blue-500" },
  { name: "purple", dot: "bg-purple-500" },
  { name: "pink", dot: "bg-pink-500" },
] as const;

const NO_COLOR = "bg-neutral-300 dark:bg-neutral-600";

/** 取颜色对应的小圆点样式；没有设置或颜色未知时用灰色。 */
export function colorDot(color: string | undefined): string {
  return CONNECTION_COLORS.find((candidate) => candidate.name === color)?.dot ?? NO_COLOR;
}

export const CONNECTION_KIND_LABEL: Readonly<Record<string, string>> = {
  sqlite: "SQLite",
  // MariaDB 也走 MySQL 协议；具体连上的是哪一家，状态栏会显示
  mysql: "MySQL",
  postgres: "PostgreSQL",
  mssql: "SQL Server",
  redis: "Redis",
  mongo: "MongoDB",
};
