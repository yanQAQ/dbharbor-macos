import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { App } from "@/App";
import { applyTheme, readThemePreference } from "@/lib/theme";
import { ipc } from "@/lib/ipc";
import { useChatStore } from "@/stores/chat";
import { toast } from "@/stores/toast";
import { useUiStore } from "@/stores/ui";
import "@/styles.css";

// 在首次渲染前把主题写到 <html>，避免暗色模式下闪白
applyTheme(readThemePreference());

const rootElement = document.getElementById("root");
if (!rootElement) {
  throw new Error("找不到 #root 挂载点，index.html 可能被破坏了");
}

createRoot(rootElement).render(
  <StrictMode>
    <App />
  </StrictMode>,
);

// 每次窗口启动只消费一次恢复位置。用户点开时只读本地记录，不自动连接、请求模型或恢复确认卡片。
void ipc
  .chatTakeInterrupted()
  .then((last) => {
    if (!last) return;
    toast("窗口已恢复，已请求停止中断的 AI 对话。", "info", {
      label: "查看对话",
      onClick: () => {
        const chat = useChatStore.getState();
        if (chat.running) {
          toast("请先停止正在进行的对话，再从历史中查看。");
          return;
        }
        void chat.setConnection(last.connectionId);
        void chat.openConversation(last.conversationId);
        useUiStore.getState().navigate("ai");
      },
    });
  })
  .catch(() => {});
