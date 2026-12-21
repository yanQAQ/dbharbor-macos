/**
 * 后端实际会产生的错误码，与 Rust 端 error::ErrorCode 的序列化值一一对应。
 * 新码出现时两端一起加；`unknown` 是前端兜底，后端不会产生。
 */
export type ErrorCode =
  | "internal"
  | "io"
  | "validation"
  | "not_found"
  | "database"
  | "not_connected"
  | "read_only"
  | "config"
  | "keychain"
  | "connection"
  | "tls"
  | "ssh"
  | "cancelled"
  | "timeout"
  | "conflict"
  | "blocked"
  | "confirmation"
  | "proposal_expired"
  | "provider_auth"
  | "provider_response"
  | "provider_model"
  | "budget_exhausted"
  | "unknown";

const KNOWN_CODES: ReadonlySet<string> = new Set<ErrorCode>([
  "internal",
  "io",
  "validation",
  "not_found",
  "database",
  "not_connected",
  "read_only",
  "config",
  "keychain",
  "connection",
  "tls",
  "ssh",
  "cancelled",
  "timeout",
  "conflict",
  "blocked",
  "confirmation",
  "proposal_expired",
  "provider_auth",
  "provider_response",
  "provider_model",
  "budget_exhausted",
]);

function toErrorCode(code: string): ErrorCode {
  return KNOWN_CODES.has(code) ? (code as ErrorCode) : "unknown";
}

/** 后端统一错误。Tauri command 拒绝时给出的就是这个形状。 */
export class AppError extends Error {
  override readonly name = "AppError";
  readonly code: ErrorCode;
  readonly details: unknown;

  constructor(code: ErrorCode, message: string, details?: unknown) {
    super(message);
    this.code = code;
    this.details = details;
  }
}

interface SerializedAppError {
  code: string;
  message: string;
  details?: unknown;
}

function isSerializedAppError(value: unknown): value is SerializedAppError {
  if (typeof value !== "object" || value === null) return false;
  const record = value as Record<string, unknown>;
  return typeof record.code === "string" && typeof record.message === "string";
}

/** 把任意抛出值归一成 AppError，方便界面统一展示。 */
export function toAppError(err: unknown): AppError {
  if (err instanceof AppError) return err;
  if (typeof err === "string") return new AppError("unknown", err);
  if (isSerializedAppError(err)) {
    return new AppError(toErrorCode(err.code), err.message, err.details);
  }
  if (err instanceof Error) return new AppError("unknown", err.message);
  return new AppError("unknown", "发生未知错误");
}

export function errorMessage(err: unknown): string {
  return toAppError(err).message;
}

/**
 * 写操作提交途中连接断开：后端在错误的 `details` 里带上 `outcome: "unknown"`。
 * 这时没法确认那条语句有没有生效，界面必须如实说"不知道"，不能当成失败让人直接重跑。
 */
export function isUnknownOutcome(err: unknown): boolean {
  const details = toAppError(err).details;
  return (
    typeof details === "object" &&
    details !== null &&
    (details as { outcome?: unknown }).outcome === "unknown"
  );
}
