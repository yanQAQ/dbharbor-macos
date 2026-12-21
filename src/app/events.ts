import { useEffect } from "react";

const REFRESH_EVENT = "dbharbor:refresh";
const CLOSE_ACTIVE_TAB_EVENT = "dbharbor:close-active-tab";
const FOCUS_CHAT_EVENT = "dbharbor:focus-chat";

/**
 * 全局快捷键和各个界面之间靠这几个自定义事件解耦：
 * 快捷键只负责广播，谁需要响应谁自己监听。
 */

/** ⌘R：让当前界面重新加载它的数据。 */
export function requestRefresh(): void {
  window.dispatchEvent(new CustomEvent(REFRESH_EVENT));
}

/** ⌘W：关闭当前标签。没有打开的标签时什么也不发生。 */
export function requestCloseActiveTab(): void {
  window.dispatchEvent(new CustomEvent(CLOSE_ACTIVE_TAB_EVENT));
}

export function useRefreshEffect(handler: () => void): void {
  useWindowEvent(REFRESH_EVENT, handler);
}

export function useCloseActiveTabEffect(handler: () => void): void {
  useWindowEvent(CLOSE_ACTIVE_TAB_EVENT, handler);
}

/** ⌘L：把光标放到 AI 助手的输入框里。 */
export function requestFocusChat(): void {
  window.dispatchEvent(new CustomEvent(FOCUS_CHAT_EVENT));
}

export function useFocusChatEffect(handler: () => void): void {
  useWindowEvent(FOCUS_CHAT_EVENT, handler);
}

function useWindowEvent(eventName: string, handler: () => void): void {
  useEffect(() => {
    const listener = () => handler();
    window.addEventListener(eventName, listener);
    return () => window.removeEventListener(eventName, listener);
  }, [eventName, handler]);
}
