import { shortcuts } from "@/lib/platform";
import { useTranslate } from "@/lib/useTranslate";
import { useEffect, useMemo, useRef, useState, type KeyboardEvent } from "react";
import {
  Database,
  Eye,
  LoaderCircle,
  Plus,
  RefreshCw,
  Search,
  CornerDownLeft,
  Table2,
  X,
  type HarborIcon,
} from "@/components/ui/icons";
import { NAV_ITEMS } from "@/app/navigation";
import { activateConnection } from "./access";
import { CONNECTION_KIND_LABEL } from "./colors";
import { requestCloseActiveTab, requestRefresh } from "@/app/events";
import { Alert } from "@/components/ui/Alert";
import { Modal } from "@/components/ui/Modal";
import { Input } from "@/components/ui/controls";
import { cn } from "@/lib/cn";
import { errorMessage } from "@/lib/error";
import type { DbObject } from "@/lib/types";
import { useConnectionFormStore } from "@/stores/connectionForm";
import { useConnectionsStore } from "@/stores/connections";
import { toast } from "@/stores/toast";
import { useUiStore } from "@/stores/ui";
import { useWorkspaceStore } from "@/stores/workspace";
import { isRoutine, objectDisplayName, objectIcon, objectKey } from "./objects";
import { connectionSummary } from "./summary";

interface Item {
  readonly key: string;
  readonly label: string;
  readonly hint: string;
  readonly section: "quick.commands" | "quick.connections" | "quick.tables" | "quick.routines";
  readonly icon: HarborIcon;
  readonly run: () => void | Promise<void>;
}

const SECTIONS: readonly Item["section"][] = [
  "quick.commands",
  "quick.connections",
  "quick.tables",
  "quick.routines",
];
const NO_OBJECTS: DbObject[] = [];

/**
 * ⌘K 的命令面板（⌘T 和标签栏的"+"也打开它）：上半部分是命令，下面是能跳过去的地方——
 * 打开一个连接，或跳到已打开连接里的某张表、某个视图。
 */
export function QuickOpen() {
  const t = useTranslate();
  const setPickerOpen = useWorkspaceStore((state) => state.setPickerOpen);
  const catalog = useUiStore((state) => state.catalog);
  const select = useWorkspaceStore((state) => state.select);
  const setActive = useWorkspaceStore((state) => state.setActive);
  const tabs = useWorkspaceStore((state) => state.tabs);
  const objects = useWorkspaceStore((state) => state.objects);
  const view = useUiStore((state) => state.activeView);
  const connections = useConnectionsStore((state) => state.connections);
  const connectionsLoaded = useConnectionsStore((state) => state.loaded);
  const connectionsError = useConnectionsStore((state) => state.error);
  const loadConnections = useConnectionsStore((state) => state.load);
  const inputRef = useRef<HTMLInputElement>(null);
  const [query, setQuery] = useState("");
  const [scope, setScope] = useState<"home.all" | Item["section"]>("home.all");
  const [highlight, setHighlight] = useState(0);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // 面板可能在“连接”页还没打开过的时候就被 ⌘K 叫出来，那时连接清单还没读
  useEffect(() => {
    if (!connectionsLoaded) void loadConnections();
  }, [connectionsLoaded, loadConnections]);

  const items = useMemo<Item[]>(() => {
    // “关闭当前标签”靠工作区响应事件，只有工作区在屏幕上时才有意义
    const canCloseTab =
      (tabs.length > 0 && view === "connections" && !catalog) || view === "editor";
    const commands: Item[] = [
      {
        key: "command:new-connection",
        label: t("nav.new") + "…",
        hint: shortcuts.label("N"),
        section: "quick.commands",
        icon: Plus,
        run: () => useConnectionFormStore.getState().openNew(),
      },
      ...(canCloseTab
        ? [
            {
              key: "command:close-tab",
              label: t("quick.closeTab"),
              hint: shortcuts.label("W"),
              section: "quick.commands" as const,
              icon: X,
              run: () => requestCloseActiveTab(),
            },
          ]
        : []),
      {
        key: "command:refresh",
        label: t("quick.refresh"),
        hint: shortcuts.label("R"),
        section: "quick.commands",
        icon: RefreshCw,
        run: () => requestRefresh(),
      },
      ...NAV_ITEMS.map((item): Item => ({
        key: "view:" + item.id,
        label: t(`nav.${item.id}`),
        hint: shortcuts.label(item.shortcut),
        section: "quick.commands",
        icon: item.icon,
        run: () => useUiStore.getState().navigate(item.id),
      })),
      {
        key: "command:manage",
        label: t("nav.manage"),
        hint: "",
        section: "quick.commands",
        icon: Database,
        run: () => useUiStore.getState().showCatalog(),
      },
    ];
    const connectionItems: Item[] = connections.map((connection) => ({
      key: `connection:${connection.id}`,
      label: connection.name,
      hint: CONNECTION_KIND_LABEL[connection.kind] + " · " + connectionSummary(connection),
      section: "quick.connections",
      icon: Database,
      run: async () => {
        await activateConnection(connection.id);
      },
    }));
    const objectItems = tabs.flatMap<Item>((tab) =>
      (objects[tab.connectionId] ?? NO_OBJECTS)
        .filter((object) => object.kind === "table" || object.kind === "view")
        .map((object) => ({
          key: `object:${tab.connectionId}:${objectKey(object)}`,
          label: object.name,
          hint: connections.find((connection) => connection.id === tab.connectionId)?.name ?? "",
          section: "quick.tables" as const,
          icon: object.kind === "table" ? Table2 : Eye,
          run: () => {
            setActive(tab.connectionId);
            select(tab.connectionId, object);
          },
        })),
    );
    const routineItems = tabs.flatMap<Item>((tab) =>
      (objects[tab.connectionId] ?? NO_OBJECTS).filter(isRoutine).map((object) => ({
        key: `routine:${tab.connectionId}:${objectKey(object)}`,
        label: objectDisplayName(object),
        hint: connections.find((connection) => connection.id === tab.connectionId)?.name ?? "",
        section: "quick.routines" as const,
        icon: objectIcon(object.kind),
        run: () => {
          setActive(tab.connectionId);
          select(tab.connectionId, object);
        },
      })),
    );
    return [...commands, ...connectionItems, ...objectItems, ...routineItems];
  }, [connections, objects, catalog, t, select, setActive, tabs, view]);

  const needle = query.trim().toLowerCase();
  const visible = items.filter(
    (item) =>
      (scope === "home.all" || item.section === scope) &&
      (!needle || (item.label + " " + item.hint).toLowerCase().includes(needle)),
  );
  const indexByKey = new Map(visible.map((item, i) => [item.key, i]));
  const current = Math.min(highlight, Math.max(0, visible.length - 1));
  const close = () => setPickerOpen(false);

  const run = async (item: Item | undefined) => {
    if (!item || busy) return;
    if (item.section === "quick.commands") {
      // 先收起面板再执行：有的命令会打开别的对话框，不能叠在面板上面
      close();
      try {
        await item.run();
      } catch (err) {
        toast(errorMessage(err), "error");
      }
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await item.run();
      useUiStore.getState().navigate("connections");
      close();
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const onKeyDown = (event: KeyboardEvent<HTMLInputElement>) => {
    if (event.nativeEvent.isComposing) return;
    if (event.key === "ArrowDown") {
      event.preventDefault();
      setHighlight((current) => Math.min(current + 1, Math.max(visible.length - 1, 0)));
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      setHighlight((current) => Math.max(current - 1, 0));
    } else if (event.key === "Enter") {
      event.preventDefault();
      void run(visible[current]);
    }
  };

  return (
    <Modal
      title={
        <span className="flex items-center gap-2">
          <Search size={16} />
          {t("quick.title")}
        </span>
      }
      onClose={close}
      width="max-w-xl"
      footer={
        <span className="flex w-full items-center gap-3 text-xs text-neutral-500 dark:text-neutral-400">
          <span className="mr-auto">{t("quick.count", { count: visible.length })}</span> ↑↓{" "}
          {t("quick.select")} <span>↵ {t("home.launch")}</span> Esc {t("common.close")}
        </span>
      }
    >
      <div className="flex flex-col gap-3">
        <Input
          ref={inputRef}
          data-quick-input
          autoFocus
          value={query}
          onChange={(event) => {
            setQuery(event.target.value);
            setHighlight(0);
          }}
          onKeyDown={onKeyDown}
          placeholder={t("quick.search")}
          aria-label={t("nav.search")}
        />
        <div className="flex flex-wrap gap-1 text-xs">
          {(["home.all", ...SECTIONS] as const).map((section) => (
            <button
              type="button"
              key={section}
              aria-pressed={scope === section}
              className="rounded-md px-2.5 py-1.5 hover:bg-[var(--soft)] aria-pressed:bg-[var(--tint)] aria-pressed:text-[var(--accent)]"
              onClick={() => {
                setScope(section);
                setHighlight(0);
                inputRef.current?.focus();
              }}
            >
              {t(section)}
            </button>
          ))}
        </div>
        {error && <Alert>{error}</Alert>}
        {connectionsError && <Alert>{connectionsError}</Alert>}
        {!connectionsLoaded && (
          <p className="px-1 text-xs text-neutral-500 dark:text-neutral-400">{t("home.loading")}</p>
        )}
        {visible.length === 0 ? (
          <p className="px-1 py-6 text-center text-[13px] text-neutral-500 dark:text-neutral-400">
            {t("quick.empty", { query: query.trim() })}
          </p>
        ) : (
          <div className="flex max-h-[45vh] flex-col gap-3 overflow-y-auto">
            {SECTIONS.map((section) => {
              const sectionItems = visible.filter((item) => item.section === section);
              if (sectionItems.length === 0) return null;
              return (
                <div key={section}>
                  <div className="px-1 pb-1 text-xs font-semibold text-neutral-500 dark:text-neutral-400">
                    {t(section)}
                  </div>
                  <ul>
                    {sectionItems.map((item) => {
                      const index = indexByKey.get(item.key) ?? 0;
                      const active = index === current;
                      const Icon = item.icon;
                      return (
                        <li key={item.key}>
                          <button
                            type="button"
                            ref={(node) => {
                              if (active) node?.scrollIntoView({ block: "nearest" });
                            }}
                            onMouseMove={() => setHighlight(index)}
                            onClick={() => void run(item)}
                            className={cn(
                              "flex w-full min-w-0 items-center gap-2.5 rounded-md px-2.5 py-1.5 text-left text-[13px]",
                              active
                                ? "bg-[var(--tint)] text-[var(--accent)]"
                                : "text-neutral-800 hover:bg-neutral-100 dark:text-neutral-200 dark:hover:bg-neutral-800",
                            )}
                          >
                            <Icon className="h-4 w-4 shrink-0 opacity-80" aria-hidden />
                            <span className="min-w-0 flex-1 truncate">
                              {/* 连接名、表名用等宽字体；命令是普通文字 */}
                              <span
                                className={
                                  item.section === "quick.commands" ? undefined : "font-mono"
                                }
                              >
                                {item.label}
                              </span>
                              {item.hint && (
                                <span
                                  className={cn(
                                    "ml-2 truncate text-xs",
                                    active
                                      ? "opacity-80"
                                      : "text-neutral-500 dark:text-neutral-400",
                                  )}
                                >
                                  {item.hint}
                                </span>
                              )}
                            </span>
                            {active && !busy && <CornerDownLeft size={13} />}
                            {active && busy && (
                              <LoaderCircle className="h-4 w-4 shrink-0 animate-spin" aria-hidden />
                            )}
                          </button>
                        </li>
                      );
                    })}
                  </ul>
                </div>
              );
            })}
          </div>
        )}
      </div>
    </Modal>
  );
}
