import { useState } from "react";
import { errorMessage } from "@/lib/error";
import { toast } from "@/stores/toast";
import { useUiStore } from "@/stores/ui";
import { useWorkspaceStore } from "@/stores/workspace";

// 导航到已打开的标签时切勿重连，否则会清空对象缓存并重置当前会话。
export async function activateConnection(id: string) {
  const workspace = useWorkspaceStore.getState();
  if (workspace.tabs.some((tab) => tab.connectionId === id)) workspace.setActive(id);
  else await workspace.openTab(id);
}

export function useOpenConnection() {
  const [opening, setOpening] = useState<string | null>(null);
  const open = async (id: string) => {
    if (opening) return;
    setOpening(id);
    const from = useUiStore.getState().activeView;
    try {
      await activateConnection(id);
      const ui = useUiStore.getState();
      if (ui.activeView === from) ui.navigate("connections");
    } catch (error) {
      toast(errorMessage(error), "error");
    } finally {
      setOpening(null);
    }
  };
  return { opening, open };
}
