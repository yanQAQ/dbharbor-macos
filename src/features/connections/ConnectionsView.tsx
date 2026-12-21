import { useUiStore } from "@/stores/ui";
import { ConnectionList } from "./ConnectionList";
import { Workspace } from "./Workspace";
import { useWorkspaceStore } from "@/stores/workspace";

/** "连接"视图：没有打开的标签时显示连接列表，否则显示工作区。 */
export function ConnectionsView() {
  const tabs = useWorkspaceStore((state) => state.tabs);
  const catalog = useUiStore((s) => s.catalog);
  return tabs.length === 0 || catalog ? <ConnectionList /> : <Workspace />;
}
