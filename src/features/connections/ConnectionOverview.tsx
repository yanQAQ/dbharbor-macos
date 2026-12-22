import { shortcuts } from "@/lib/platform";
import { useTranslate } from "@/lib/useTranslate";
import { ChevronRight, Network, Search, SquareTerminal } from "@/components/ui/icons";
import { Button } from "@/components/ui/Button";
import { useConnection } from "@/stores/connections";
import { useEditorStore } from "@/stores/editor";
import { useUiStore } from "@/stores/ui";
import { useWorkspaceStore, type WorkspaceTab } from "@/stores/workspace";
import { EngineMark } from "./EngineMark";
import { isContainer, objectDisplayName, objectIcon, objectKey } from "./objects";
import { connectionSummary } from "./summary";

/** 会话概览只使用对象树已读到的元数据，点开对象后才会读取详细信息。 */
export function ConnectionOverview({ tab }: { tab: WorkspaceTab }) {
  const t = useTranslate();
  const id = tab.connectionId;
  const connection = useConnection(id);
  const objects = useWorkspaceStore((s) => s.objects[id]);
  const { select, setPickerOpen, setPane } = useWorkspaceStore.getState();
  const tables = objects?.filter(isContainer) ?? [];
  const newQuery = async () => {
    // 等已保存的草稿载入后再创建标签，防止自动保存先于读取完成。
    await useEditorStore.getState().hydrate();
    const editor = useEditorStore.getState();
    const first = editor.tabs[0];
    if (
      editor.tabs.length === 1 &&
      first &&
      !first.connectionId &&
      !first.sql &&
      !editor.runs[first.id]
    ) {
      editor.setTab(first.id, { connectionId: id });
    } else editor.addTab({ connectionId: id });
    useUiStore.getState().navigate("editor");
  };
  return (
    <section className="min-w-0 flex-1 overflow-auto">
      <div className="mx-auto max-w-3xl px-8 py-10">
        <div className="flex items-center gap-4">
          {connection && <EngineMark kind={connection.kind} className="size-14" />}
          <div className="min-w-0">
            <h2 className="truncate text-xl font-semibold">{connection?.name ?? tab.engine}</h2>
            <p className="mt-1 truncate font-mono text-xs text-neutral-500 dark:text-neutral-400">
              {connection && connectionSummary(connection)}
            </p>
          </div>
        </div>
        <div className="my-6 flex flex-wrap gap-2">
          <Button variant="primary" onClick={newQuery}>
            <SquareTerminal size={15} />
            {t("overview.new")}
          </Button>
          <Button onClick={() => setPane(id, "er")}>
            <Network size={15} />
            {t("overview.er")}
          </Button>
          <Button onClick={() => setPickerOpen(true)}>
            <Search size={15} />
            {t("quick.title")} <kbd className="opacity-60">{shortcuts.label("K")}</kbd>
          </Button>
        </div>
        <div className="mb-3 flex items-center gap-2 font-semibold">
          {t("quick.tables")}{" "}
          <span className="font-mono text-xs text-neutral-500">{objects && tables.length}</span>
        </div>
        {tables.length > 0 ? (
          <div className="grid grid-cols-2 gap-2.5">
            {tables.slice(0, 8).map((obj) => {
              const Icon = objectIcon(obj.kind);
              return (
                <button
                  key={objectKey(obj)}
                  className="flex w-full items-center min-w-0 gap-3 rounded-xl bg-[var(--soft)] px-4 py-3.5 text-[13px] transition-colors hover:bg-[var(--hover)]"
                  onClick={() => select(id, obj)}
                >
                  <Icon size={16} className="text-neutral-500" />
                  <span className="truncate font-mono">{objectDisplayName(obj)}</span>
                  <span className="ml-auto shrink-0 text-xs text-neutral-500 dark:text-neutral-400">
                    {obj.kind === "table" ? t("tree.table") : t("tree.view")}
                  </span>
                  <ChevronRight size={14} className="text-neutral-400" />
                </button>
              );
            })}
          </div>
        ) : (
          <p className="text-[13px] text-neutral-500">
            {objects ? t("overview.empty") : t("overview.left")}
          </p>
        )}
        {tables.length > 8 && (
          <button className="link-action mt-3" onClick={() => setPickerOpen(true)}>
            {t("overview.search")} <ChevronRight size={14} />
          </button>
        )}
        <p className="mt-5 text-xs leading-5 text-neutral-500 dark:text-neutral-400">
          {tab.readOnly ? t("overview.readonly") : t("overview.edit")}
        </p>
      </div>
    </section>
  );
}
