import { invoke as tauriInvoke } from "@tauri-apps/api/core";
import { toAppError } from "./error";

/** 是否运行在 Tauri 桌面壳内；否则处于浏览器预览模式（使用 Mock IPC）。 */
export function isTauri(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

export async function invoke<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  if (!isTauri()) {
    throw new Error(`浏览器预览模式下不能调用 ${command}`);
  }
  try {
    return await tauriInvoke<T>(command, args);
  } catch (err) {
    throw toAppError(err);
  }
}
