import { shortcuts } from "@/lib/platform";
import { useState } from "react";
import { Database, Keyboard, ShieldCheck } from "@/components/ui/icons";
import { Modal } from "@/components/ui/Modal";
import { cn } from "@/lib/cn";
import { translate, type MessageKey } from "@/lib/i18n";
import { APP_VERSION } from "@/lib/version";
import { useUiStore } from "@/stores/ui";

type HelpTab = "shortcuts" | "safety" | "engines";

interface ShortcutItem {
  readonly keys: readonly string[];
  readonly descKey: MessageKey;
}

const GLOBAL_SHORTCUTS: readonly ShortcutItem[] = [
  { keys: shortcuts.keys(","), descKey: "help.sc.settings" },
  { keys: shortcuts.keys("B"), descKey: "help.sc.sidebar" },
  { keys: shortcuts.keys("1…6"), descKey: "help.sc.views" },
  { keys: shortcuts.keys("K / T"), descKey: "help.sc.quickOpen" },
  { keys: shortcuts.keys("N"), descKey: "help.sc.newConn" },
  { keys: shortcuts.keys("W"), descKey: "help.sc.closeTab" },
  { keys: shortcuts.keys("R"), descKey: "help.sc.refresh" },
  { keys: shortcuts.keys("L"), descKey: "help.sc.focusAi" },
  { keys: ["?"], descKey: "help.sc.help" },
];

const EDITOR_SHORTCUTS: readonly ShortcutItem[] = [
  { keys: shortcuts.keys("Enter"), descKey: "help.sc.run" },
  { keys: shortcuts.keys("Enter", true), descKey: "help.sc.runAll" },
  { keys: shortcuts.keys("F", true), descKey: "help.sc.format" },
  { keys: shortcuts.keys("E"), descKey: "help.sc.explain" },
  { keys: shortcuts.keys("/"), descKey: "help.sc.comment" },
  { keys: shortcuts.keys("Z", true), descKey: "help.sc.undo" },
];

interface SafetyLevelItem {
  readonly badge: string;
  readonly badgeClass: string;
  readonly nameKey: MessageKey;
  readonly ruleKey: MessageKey;
  readonly actionKey: MessageKey;
}

const SAFETY_LEVELS: readonly SafetyLevelItem[] = [
  {
    badge: "L0",
    badgeClass: "bg-emerald-500/15 text-emerald-700 dark:text-emerald-300",
    nameKey: "help.safety.l0.name",
    ruleKey: "help.safety.l0.rule",
    actionKey: "help.safety.l0.action",
  },
  {
    badge: "L1",
    badgeClass: "bg-blue-500/15 text-blue-700 dark:text-blue-300",
    nameKey: "help.safety.l1.name",
    ruleKey: "help.safety.l1.rule",
    actionKey: "help.safety.l1.action",
  },
  {
    badge: "L2",
    badgeClass: "bg-amber-500/15 text-amber-800 dark:text-amber-300",
    nameKey: "help.safety.l2.name",
    ruleKey: "help.safety.l2.rule",
    actionKey: "help.safety.l2.action",
  },
  {
    badge: "L3",
    badgeClass: "bg-red-500/15 text-red-700 dark:text-red-300",
    nameKey: "help.safety.l3.name",
    ruleKey: "help.safety.l3.rule",
    actionKey: "help.safety.l3.action",
  },
];

interface EngineItem {
  readonly name: string;
  readonly port: string;
  readonly descKey: MessageKey;
}

const ENGINES: readonly EngineItem[] = [
  { name: "SQLite", port: "—", descKey: "help.engines.sqlite" },
  { name: "MySQL / MariaDB", port: "3306", descKey: "help.engines.mysql" },
  { name: "PostgreSQL", port: "5432", descKey: "help.engines.postgres" },
  { name: "Redis", port: "6379", descKey: "help.engines.redis" },
  { name: "MongoDB", port: "27017", descKey: "help.engines.mongo" },
  { name: "SQL Server", port: "1433", descKey: "help.engines.mssql" },
];

export function HelpModal() {
  const locale = useUiStore((state) => state.locale);
  const info = useUiStore((state) => state.appInfo);
  const setHelpOpen = useUiStore((state) => state.setHelpOpen);
  const [tab, setTab] = useState<HelpTab>("shortcuts");
  const t = (key: MessageKey) => translate(locale, key);
  const displayVersion = info?.version ?? APP_VERSION;

  const tabs: { id: HelpTab; label: string; icon: typeof Keyboard }[] = [
    { id: "shortcuts", label: t("help.tab.shortcuts"), icon: Keyboard },
    { id: "safety", label: t("help.tab.safety"), icon: ShieldCheck },
    { id: "engines", label: t("help.tab.engines"), icon: Database },
  ];

  return (
    <Modal
      title={t("help.title")}
      subtitle={t("help.subtitle")}
      ariaLabel={t("help.title")}
      closeLabel={t("help.close")}
      width="max-w-2xl"
      dataHelpModal
      bodyClassName="p-0"
      footerClassName="justify-between bg-neutral-50 py-2.5 text-[11px] text-neutral-500 dark:bg-neutral-950/50 dark:text-neutral-400"
      onClose={() => setHelpOpen(false)}
      footer={
        <>
          <span>{t("help.trouble.footer")}</span>
          <span className="font-mono">v{displayVersion}</span>
        </>
      }
    >
      <div
        role="tablist"
        aria-label={t("help.title")}
        className="sticky top-0 z-10 flex gap-1 border-b border-neutral-200 bg-neutral-50 px-5 py-2 dark:border-neutral-800 dark:bg-neutral-950/90"
      >
        {tabs.map((item) => {
          const Icon = item.icon;
          const active = tab === item.id;
          return (
            <button
              key={item.id}
              id={`help-tab-${item.id}`}
              type="button"
              role="tab"
              aria-selected={active}
              aria-controls={`help-panel-${item.id}`}
              data-help-tab={item.id}
              onClick={() => setTab(item.id)}
              className={cn(
                "flex items-center gap-1.5 rounded-md px-3 py-1.5 text-xs font-medium transition-colors",
                active
                  ? "bg-white text-neutral-900 shadow-xs dark:bg-neutral-800 dark:text-neutral-50"
                  : "text-neutral-600 hover:text-neutral-900 dark:text-neutral-400 dark:hover:text-neutral-100",
              )}
            >
              <Icon className="h-3.5 w-3.5" aria-hidden />
              {item.label}
            </button>
          );
        })}
      </div>

      <div
        id={`help-panel-${tab}`}
        role="tabpanel"
        aria-labelledby={`help-tab-${tab}`}
        className="px-5 py-4"
      >
        {tab === "shortcuts" && (
          <div className="flex flex-col gap-5">
            <ShortcutGroup title={t("help.shortcuts.global")} items={GLOBAL_SHORTCUTS} t={t} />
            <ShortcutGroup title={t("help.shortcuts.editor")} items={EDITOR_SHORTCUTS} t={t} />
          </div>
        )}

        {tab === "safety" && (
          <div className="flex flex-col gap-4">
            <p className="text-xs leading-5 text-neutral-600 dark:text-neutral-300">
              {t("help.safety.intro")}
            </p>
            <div className="divide-y divide-neutral-200 rounded-lg border border-neutral-200 dark:divide-neutral-800 dark:border-neutral-800">
              {SAFETY_LEVELS.map((lv) => (
                <div key={lv.badge} className="flex items-start gap-3 px-3.5 py-3">
                  <span
                    className={cn(
                      "mt-0.5 inline-flex w-8 shrink-0 items-center justify-center rounded px-1.5 py-0.5 font-mono text-[11px] font-semibold",
                      lv.badgeClass,
                    )}
                  >
                    {lv.badge}
                  </span>
                  <div className="min-w-0 flex-1 text-xs leading-5">
                    <div className="font-semibold text-neutral-900 dark:text-neutral-100">
                      {t(lv.nameKey)}
                    </div>
                    <div className="text-neutral-600 dark:text-neutral-400">{t(lv.ruleKey)}</div>
                    <div className="mt-0.5 text-neutral-800 dark:text-neutral-200">
                      {t(lv.actionKey)}
                    </div>
                  </div>
                </div>
              ))}
            </div>
            <div className="rounded-lg border border-blue-200 bg-blue-50 px-3.5 py-2.5 text-xs leading-5 text-blue-900 dark:border-blue-900/50 dark:bg-blue-950/40 dark:text-blue-200">
              {t("help.safety.failClosed")}
            </div>
          </div>
        )}

        {tab === "engines" && (
          <div className="flex flex-col gap-5">
            <div>
              <h3 className="mb-2 text-xs font-semibold text-neutral-500 dark:text-neutral-400">
                {t("help.engines.listTitle")}
              </h3>
              <div className="overflow-hidden rounded-lg border border-neutral-200 dark:border-neutral-800">
                <table className="w-full text-left text-xs">
                  <thead className="bg-neutral-50 text-neutral-500 dark:bg-neutral-950/60 dark:text-neutral-400">
                    <tr>
                      <th className="px-3 py-2 font-medium">{t("help.engines.colEngine")}</th>
                      <th className="px-3 py-2 font-medium">{t("help.engines.colPort")}</th>
                      <th className="px-3 py-2 font-medium">{t("help.engines.colFeatures")}</th>
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-neutral-200 dark:divide-neutral-800">
                    {ENGINES.map((e) => (
                      <tr key={e.name}>
                        <td className="px-3 py-2 font-medium whitespace-nowrap">{e.name}</td>
                        <td className="px-3 py-2 font-mono text-neutral-500 dark:text-neutral-400">
                          {e.port}
                        </td>
                        <td className="px-3 py-2 text-neutral-600 dark:text-neutral-300">
                          {t(e.descKey)}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </div>

            <div className="flex flex-col gap-2">
              <h3 className="text-xs font-semibold text-neutral-500 dark:text-neutral-400">
                {t("help.trouble.title")}
              </h3>
              <div className="rounded-lg border border-neutral-200 bg-neutral-50 px-3.5 py-2.5 text-xs leading-5 text-neutral-700 dark:border-neutral-800 dark:bg-neutral-950/50 dark:text-neutral-300">
                <div className="font-mono text-[11px] text-neutral-500 dark:text-neutral-400">
                  DBHarbor v{displayVersion}
                  {info ? ` · ${info.os} (${info.arch})` : ""}
                </div>
                {info?.appDataDir && (
                  <div className="mt-1 truncate font-mono text-[11px]" title={info.appDataDir}>
                    {t("status.dataDir")}
                    {info.appDataDir}
                  </div>
                )}
              </div>
              {info?.os === "windows" && (
                <p className="text-xs leading-5 text-neutral-600 dark:text-neutral-400">
                  • {t("help.trouble.windows")}
                </p>
              )}
              {info?.os === "macos" && (
                <>
                  <p className="text-xs leading-5 text-neutral-600 dark:text-neutral-400">
                    • {t("help.trouble.gatekeeper")}
                  </p>
                  <p className="text-xs leading-5 text-neutral-600 dark:text-neutral-400">
                    • {t("help.trouble.keychain")}
                  </p>
                </>
              )}
            </div>
          </div>
        )}
      </div>
    </Modal>
  );
}

function ShortcutGroup({
  title,
  items,
  t,
}: {
  title: string;
  items: readonly ShortcutItem[];
  t: (key: MessageKey) => string;
}) {
  return (
    <div>
      <h3 className="mb-2 text-xs font-semibold text-neutral-500 dark:text-neutral-400">{title}</h3>
      <div className="divide-y divide-neutral-200 rounded-lg border border-neutral-200 dark:divide-neutral-800 dark:border-neutral-800">
        {items.map((item) => (
          <div key={item.descKey} className="flex items-center justify-between gap-4 px-3.5 py-2">
            <span className="text-xs text-neutral-700 dark:text-neutral-200">
              {t(item.descKey)}
            </span>
            <span className="flex shrink-0 items-center gap-1">
              {item.keys.map((key) => (
                <kbd
                  key={key}
                  className="inline-flex min-w-5 items-center justify-center rounded border border-neutral-300 bg-neutral-100 px-1.5 py-0.5 font-mono text-[11px] text-neutral-700 dark:border-neutral-700 dark:bg-neutral-800 dark:text-neutral-200"
                >
                  {key}
                </kbd>
              ))}
            </span>
          </div>
        ))}
      </div>
    </div>
  );
}
