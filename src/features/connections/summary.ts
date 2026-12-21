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
    return connection.ssh ? `${base} · 经 SSH 隧道` : base;
  }
  if (connection.kind === "mongo") {
    const auth = connection.user.trim() ? `${connection.user}@` : "";
    const database = connection.database.trim() ? `/${connection.database.trim()}` : "";
    const base = `${auth}${connection.host}:${connection.port}${database}`;
    return connection.ssh ? `${base} · 经 SSH 隧道` : base;
  }
  const database = connection.database ? `/${connection.database}` : "";
  const base = `${connection.user}@${connection.host}:${connection.port}${database}`;
  return connection.ssh ? `${base} · 经 SSH 隧道` : base;
}

/** 搜索框里能匹配到的文字：名称加摘要，再加种类。 */
export function connectionSearchText(connection: ConnectionConfig): string {
  return `${connection.name}\n${connectionSummary(connection)}\n${connection.kind}`.toLowerCase();
}

export const SSL_MODE_LABEL: Readonly<Record<SslMode, string>> = {
  disabled: "禁用（不加密）",
  preferred: "优先（能加密就加密）",
  required: "必填（校验证书）",
  custom_ca: "自定义 CA（校验证书）",
};

/** 每种 SSL 模式下给用户看的一句话说明，以及要不要选 CA 文件。 */
export const SSL_MODE_HINT: Readonly<Record<SslMode, string>> = {
  disabled: "流量不加密。只在本机或可信的内网里用。",
  preferred: "服务器支持 TLS 就加密，不支持就明文连接；不校验证书，只防窃听。",
  required: "必须加密，并用内置的公共根证书校验服务器证书和主机名。",
  custom_ca: "必须加密，用你指定的 CA 证书校验服务器。自签名或内部 CA 签的证书用这一档。",
};

export const needsCaFile = (ssl: SslSettings): boolean => ssl.mode === "custom_ca";
