import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { App } from "@/App";
import { applyTheme, readThemePreference } from "@/lib/theme";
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
