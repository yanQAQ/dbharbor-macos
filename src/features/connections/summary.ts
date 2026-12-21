import type { ConnectionConfig, SslMode, SslSettings } from "@/lib/types";

/**
 * 连接在列表、标签页、命令面板里的一行摘要。
 * SQLite 是文件路径；MySQL / PostgreSQL 是 `用户@主机:端口/数据库`，经隧道时在后面标出来。
 */
export function connectionSummary(connection: ConnectionConfig): string {
  if (connection.kind === "sqlite") return connection.path;
  if (connection.kind === "redis") {
    const db = connection.database.trim() || "0";
    const auth = connection.user.trim() ? `${connection.user}@` : "";
    const base = `${auth}${connection.host}:${connection.port}/db${db}`;
    return connection.ssh ? `${base} · SSH` : base;
  }
  if (connection.kind === "mongo") {
    const auth = connection.user.trim() ? `${connection.user}@` : "";
    const database = connection.database.trim() ? `/${connection.database.trim()}` : "";
    const base = `${auth}${connection.host}:${connection.port}${database}`;
    return connection.ssh ? `${base} · SSH` : base;
  }
  const database = connection.database ? `/${connection.database}` : "";
  const base = `${connection.user}@${connection.host}:${connection.port}${database}`;
  return connection.ssh ? `${base} · SSH` : base;
}

/** 搜索框里能匹配到的文字：名称加摘要，再加种类。 */
export function connectionSearchText(connection: ConnectionConfig): string {
  return `${connection.name}\n${connectionSummary(connection)}\n${connection.kind}`.toLowerCase();
}

export const SSL_MODES: readonly SslMode[] = ["disabled", "preferred", "required", "custom_ca"];

export const needsCaFile = (ssl: SslSettings): boolean => ssl.mode === "custom_ca";
