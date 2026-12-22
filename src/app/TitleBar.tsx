import { shortcuts } from "@/lib/platform";
import { useSyncExternalStore } from "react";
import { Moon, PanelLeftClose, PanelLeftOpen, Search, Sun, Plus } from "@/components/ui/icons";
import { IconButton } from "@/components/ui/IconButton";
import { translate } from "@/lib/i18n";
import { useConnectionFormStore } from "@/stores/connectionForm";
import { useUiStore } from "@/stores/ui";
import { useWorkspaceStore } from "@/stores/workspace";

const scheme = window.matchMedia("(prefers-color-scheme: dark)");
function watchScheme(listener: () => void) {
  scheme.addEventListener("change", listener);
  return () => scheme.removeEventListener("change", listener);
}

export function TitleBar() {
  const { locale, theme, compact, toggleSidebar, setTheme, activeView } = useUiStore();
  const setPickerOpen = useWorkspaceStore((s) => s.setPickerOpen);
  const systemDark = useSyncExternalStore(watchScheme, () => scheme.matches);
  const dark = theme === "dark" || (theme === "system" && systemDark);
  return (
    <header data-tauri-drag-region className="shell-bar min-w-0 gap-3 px-5">
      <div data-tauri-drag-region className="shell-title">
        <IconButton
          icon={compact ? PanelLeftOpen : PanelLeftClose}
          label={
            translate(locale, compact ? "nav.expand" : "nav.collapse") +
            ` (${shortcuts.label("B")})`
          }
          aria-expanded={!compact}
          onClick={toggleSidebar}
        />
        <span className="pointer-events-none hidden text-sm font-semibold md:inline">
          {translate(locale, `nav.${activeView}`)}
        </span>
      </div>
      <button type="button" className="command-trigger" onClick={() => setPickerOpen(true)}>
        <Search size={15} />
        <span className="truncate">{translate(locale, "nav.search")}</span>
        <kbd>{shortcuts.label("K")}</kbd>
      </button>
      <div className="shell-actions" data-tauri-drag-region>
        <IconButton
          icon={dark ? Sun : Moon}
          label={translate(locale, dark ? "title.switchLight" : "title.switchDark")}
          onClick={() => setTheme(dark ? "light" : "dark")}
        />
        <IconButton
          icon={Plus}
          label={translate(locale, "nav.new") + ` (${shortcuts.label("N")})`}
          className="create-trigger"
          onClick={() => useConnectionFormStore.getState().openNew()}
        />
      </div>
    </header>
  );
}
