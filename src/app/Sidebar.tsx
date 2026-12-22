import { isMac, shortcuts } from "@/lib/platform";
import { CircleHelp, LoaderCircle, LockKeyhole } from "@/components/ui/icons";
import icon from "../../src-tauri/icons/128x128.png";
import { NAV_ITEMS, type NavItem } from "@/app/navigation";
import { useOpenConnection } from "@/features/connections/access";
import { colorDot } from "@/features/connections/colors";
import { cn } from "@/lib/cn";
import { translate } from "@/lib/i18n";
import { isTauri } from "@/lib/tauri";
import { useConnectionsStore } from "@/stores/connections";
import { useUiStore } from "@/stores/ui";
import { useWorkspaceStore } from "@/stores/workspace";

export function Sidebar() {
  const { activeView, locale, navigate, compact, setHelpOpen, catalog } = useUiStore();
  const connections = useConnectionsStore((s) => s.connections);
  const tabs = useWorkspaceStore((s) => s.tabs);
  const activeId = useWorkspaceStore((s) => s.activeId);
  const { open, opening } = useOpenConnection();
  const opened = connections.filter((c) => tabs.some((tab) => tab.connectionId === c.id));
  const favorites = connections.filter((c) => c.favorite && !opened.includes(c));
  const link = ({ id, icon: Icon, shortcut }: NavItem) => {
    const label = translate(locale, `nav.${id}`);
    return (
      <button
        type="button"
        key={id}
        data-tip={compact ? label + "　" + shortcuts.label(shortcut) : undefined}
        title={compact ? undefined : translate(locale, `nav.${id}.desc`)}
        aria-label={label}
        aria-current={activeView === id ? "page" : undefined}
        onClick={() => navigate(id)}
        className="rail-link"
      >
        <Icon aria-hidden size={18} />
        <span>{label}</span>
        <kbd>{shortcuts.label(shortcut)}</kbd>
      </button>
    );
  };
  return (
    <aside className="sidebar" data-native={isMac && isTauri()}>
      <div className="logo-slot" data-tauri-drag-region>
        <button type="button" onClick={() => navigate("home")} aria-label="DBHarbor">
          <img src={icon} alt="" width="44" height="44" draggable={false} />
          <span>DBHarbor</span>
        </button>
      </div>
      <nav
        aria-label={translate(locale, "nav.aria")}
        className="flex min-h-0 flex-1 flex-col gap-1"
      >
        <div className="min-h-0 flex-1 overflow-y-auto">
          <div className="flex flex-col gap-1">
            {NAV_ITEMS.filter((i) => i.id !== "settings").map(link)}
          </div>
          {!compact &&
            (
              [
                ["nav.open", opened],
                ["nav.favorites", favorites],
              ] as const
            ).map(
              ([title, items]) =>
                items.length > 0 && (
                  <section key={title} className="rail-group">
                    <h2>{translate(locale, title)}</h2>
                    {items.map((c) => (
                      <button
                        type="button"
                        key={c.id}
                        title={c.name}
                        onClick={() => void open(c.id)}
                        className="rail-link"
                        disabled={!!opening}
                        data-selected={
                          title === "nav.open" &&
                          activeId === c.id &&
                          activeView === "connections" &&
                          !catalog
                        }
                      >
                        {opening === c.id ? (
                          <LoaderCircle size={14} className="animate-spin" />
                        ) : (
                          <i
                            className={cn("mx-1 size-2 shrink-0 rounded-full", colorDot(c.color))}
                          />
                        )}
                        <span className="truncate">{c.name}</span>
                        {c.readOnly && <LockKeyhole size={12} />}
                      </button>
                    ))}
                  </section>
                ),
            )}
        </div>
        <div className="flex flex-col gap-1 pt-3">
          <button
            className="rail-link"
            data-tip={compact ? translate(locale, "title.help") : undefined}
            title={compact ? undefined : translate(locale, "title.help")}
            aria-label={translate(locale, "nav.help")}
            data-help-open
            onClick={() => setHelpOpen(true)}
          >
            <CircleHelp size={17} />
            <span>{translate(locale, "nav.help")}</span>
            <kbd>?</kbd>
          </button>
          {NAV_ITEMS.filter((i) => i.id === "settings").map(link)}
        </div>
      </nav>
    </aside>
  );
}
