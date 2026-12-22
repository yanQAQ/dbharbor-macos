import { lazy, Suspense, useEffect, type ReactElement } from "react";
import type { ViewId } from "@/app/navigation";
import { Sidebar } from "@/app/Sidebar";
import { StatusBar } from "@/app/StatusBar";
import { TitleBar } from "@/app/TitleBar";
import { useGlobalShortcuts } from "@/app/useGlobalShortcuts";
import { ErrorBoundary } from "@/components/ErrorBoundary";
import { ToastHost } from "@/components/ui/Alert";
import { Loading } from "@/components/ui/Loading";
import { ConnectionForm } from "@/features/connections/ConnectionForm";
import { ConnectionsView } from "@/features/connections/ConnectionsView";
import { HistoryView } from "@/features/history/HistoryView";
import { QuickOpen } from "@/features/connections/QuickOpen";
import { ChatView } from "@/features/ai/ChatView";
import { HelpModal } from "@/features/help/HelpModal";
import { HomeView } from "@/features/home/HomeView";
import { SettingsView } from "@/features/settings/SettingsView";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import { applyTheme } from "@/lib/theme";
import { useTranslate } from "@/lib/useTranslate";
import { useConnectionsStore } from "@/stores/connections";
import { useConnectionFormStore } from "@/stores/connectionForm";
import { checkOnStartup } from "@/stores/updates";
import { useUiStore } from "@/stores/ui";
import { useWorkspaceStore } from "@/stores/workspace";

// 首页不需要初始化 CodeMirror 和 SQL 格式化器。
const EditorView = lazy(() =>
  import("@/features/editor/EditorView").then((module) => ({ default: module.EditorView })),
);

function renderView(view: ViewId): ReactElement {
  switch (view) {
    case "home":
      return <HomeView />;
    case "connections":
      return <ConnectionsView />;
    case "editor":
      return <EditorView />;
    case "ai":
      return <ChatView />;
    case "history":
      return <HistoryView />;
    case "settings":
      return <SettingsView />;
  }
}

export function AppShell() {
  const t = useTranslate();
  const view = useUiStore((state) => state.activeView);
  const helpOpen = useUiStore((state) => state.helpOpen);
  const formOpen = useConnectionFormStore((state) => state.isOpen);
  const formEditing = useConnectionFormStore((state) => state.editing);
  const pickerOpen = useWorkspaceStore((state) => state.pickerOpen);
  const compact = useUiStore((state) => state.compact);
  useGlobalShortcuts();
  useEffect(() => {
    if (!useConnectionsStore.getState().loaded) void useConnectionsStore.getState().load();
  }, []);

  // 启动时读取应用信息（来自 Rust），同时验证 IPC 通路
  useEffect(() => {
    let cancelled = false;
    ipc.getAppInfo().then(
      (info) => {
        if (cancelled) return;
        useUiStore.getState().setAppInfo(info);
        checkOnStartup(info);
      },
      (err: unknown) => {
        if (!cancelled) useUiStore.getState().setAppInfoError(errorMessage(err));
      },
    );
    return () => {
      cancelled = true;
    };
  }, []);

  // 跟随系统主题时，响应外观切换
  useEffect(() => {
    const query = window.matchMedia("(prefers-color-scheme: dark)");
    const onChange = () => applyTheme(useUiStore.getState().theme);
    query.addEventListener("change", onChange);
    return () => query.removeEventListener("change", onChange);
  }, []);

  return (
    <div
      data-compact={compact}
      className="harbor flex h-full flex-col overflow-hidden bg-white text-neutral-900 select-none dark:bg-neutral-950 dark:text-neutral-100"
    >
      <div className="flex min-h-0 flex-1">
        <Sidebar />
        <div className="shell-stage flex min-w-0 flex-1 flex-col">
          <TitleBar />
          <main data-view={view} className="min-h-0 flex-1 overflow-hidden">
            <ErrorBoundary resetKey={view}>
              <Suspense fallback={<Loading label={t("common.loading")} />}>
                {renderView(view)}
              </Suspense>
            </ErrorBoundary>
          </main>
        </div>
      </div>
      <StatusBar />

      {/* 这些面板由全局快捷键打开，所以在任何视图下都要能显示 */}
      {formOpen && <ConnectionForm key={formEditing?.id ?? "new"} />}
      {pickerOpen && <QuickOpen />}
      {helpOpen && <HelpModal />}
      <ToastHost />
    </div>
  );
}
