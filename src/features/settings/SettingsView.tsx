import { useTranslate } from "@/lib/useTranslate";
import { UpdatePanel } from "./UpdatePanel";
import {
  CircleHelp,
  Monitor,
  Moon,
  Sun,
  ShieldCheck,
  Sparkles,
  HardDrive,
  Info,
  Palette,
} from "@/components/ui/icons";
import { useEffect, useState, type ReactNode } from "react";
import appIcon from "../../../src-tauri/icons/128x128.png";
import { Button } from "@/components/ui/Button";
import type { SegmentedOption } from "@/components/ui/SegmentedControl";
import { Select } from "@/components/ui/controls";
import { localeCodes, locales, type Locale } from "@/lib/i18n";
import type { ThemePreference } from "@/lib/theme";
import { APP_VERSION } from "@/lib/version";
import { useUiStore } from "@/stores/ui";
import { SafetySettingsSection } from "./SafetySettingsSection";
import { AiChannelsSection } from "./AiChannelsSection";
import { StorageSection } from "./StorageSection";

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section>
      <div className="mb-2 flex items-center gap-2 px-1">
        <h2 className="text-[13px] font-semibold text-neutral-500 dark:text-neutral-400">
          {title}
        </h2>
      </div>
      <div className="divide-y divide-neutral-200 rounded-lg border border-neutral-200 bg-white dark:divide-neutral-800 dark:border-neutral-800 dark:bg-neutral-900">
        {children}
      </div>
    </section>
  );
}

function Row({
  label,
  description,
  children,
}: {
  label: string;
  description: string;
  children?: ReactNode;
}) {
  return (
    <div className="flex items-center justify-between gap-6 px-4 py-3">
      <div className="min-w-0">
        <div className="text-[13px] font-medium">{label}</div>
        <div className="text-xs leading-5 text-neutral-500 dark:text-neutral-400">
          {description}
        </div>
      </div>
      {children && <div className="shrink-0">{children}</div>}
    </div>
  );
}

function InfoRow({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex items-baseline justify-between gap-6 px-4 py-3">
      <div className="text-[13px] font-medium">{label}</div>
      <div className="truncate text-[13px] text-neutral-500 dark:text-neutral-400" title={value}>
        {value}
      </div>
    </div>
  );
}

export function SettingsView() {
  const theme = useUiStore((state) => state.theme);
  const setTheme = useUiStore((state) => state.setTheme);
  const locale = useUiStore((state) => state.locale);
  const setLocale = useUiStore((state) => state.setLocale);
  const setHelpOpen = useUiStore((state) => state.setHelpOpen);
  const info = useUiStore((state) => state.appInfo);
  const t = useTranslate();

  const target = useUiStore((s) => s.settingsTarget);
  const groups = [
    { id: "appearance", icon: Palette, label: t("settings.appearance") },
    { id: "safety", icon: ShieldCheck, label: t("settings.safety") },
    { id: "storage", icon: HardDrive, label: t("settings.storage") },
    { id: "channels", icon: Sparkles, label: t("settings.channels") },
    { id: "about", icon: Info, label: t("settings.about") },
  ] as const;
  const [selected, setSelected] = useState<string>(target);
  useEffect(() => setSelected(target), [target]);
  const themeOptions: readonly SegmentedOption<ThemePreference>[] = [
    { value: "system", label: t("settings.theme.system"), icon: Monitor },
    { value: "light", label: t("settings.theme.light"), icon: Sun },
    { value: "dark", label: t("settings.theme.dark"), icon: Moon },
  ];

  return (
    <div className="settings-scroll h-full overflow-y-auto">
      <nav className="settings-nav" aria-label={t("settings.title")}>
        {groups.map(({ id, icon: Icon, label }) => (
          <button
            key={id}
            aria-current={selected === id ? "location" : undefined}
            aria-controls={"settings-" + id}
            onClick={(e) => {
              setSelected(id);
              useUiStore.setState({ settingsTarget: id });
              e.currentTarget.closest(".settings-scroll")?.scrollTo({ top: 0 });
            }}
          >
            <Icon size={15} />
            {label}
          </button>
        ))}
      </nav>
      <div className="settings-content mx-auto flex max-w-4xl flex-col gap-8 px-8 py-7">
        <div id="settings-appearance" hidden={selected !== "appearance"}>
          <Section title={t("settings.appearance")}>
            <div>
              <div
                className="appearance-choices"
                role="group"
                aria-label={t("settings.theme.label")}
              >
                {themeOptions.map(({ value, label, icon: Icon }) => (
                  <button
                    key={value}
                    aria-pressed={value === theme}
                    onClick={() => setTheme(value)}
                  >
                    <span className="theme-preview" data-scheme={value} aria-hidden />
                    <span className="flex items-center justify-center gap-2">
                      {Icon && <Icon size={15} />}
                      {label}
                    </span>
                  </button>
                ))}
              </div>
              <p className="mt-3 text-xs text-neutral-500 dark:text-neutral-400">
                {t("settings.theme.desc")}
              </p>
            </div>
            <Row label={t("settings.language.label")} description={t("settings.language.desc")}>
              <Select
                data-locale-control
                aria-label={t("settings.language.label")}
                value={locale}
                onChange={(event) => setLocale(event.target.value as Locale)}
              >
                {localeCodes.map((code) => (
                  <option key={code} value={code} lang={code}>
                    {locales[code].label}
                  </option>
                ))}
              </Select>
            </Row>
          </Section>
        </div>
        <div id="settings-safety" hidden={selected !== "safety"} className="flex flex-col gap-6">
          <SafetySettingsSection />

          <Section title={t("settings.readonly.section")}>
            <Row label={t("settings.readonly.label")} description={t("settings.readonly.desc")} />
          </Section>
        </div>
        <div id="settings-storage" hidden={selected !== "storage"}>
          <StorageSection />
        </div>
        <div id="settings-channels" hidden={selected !== "channels"}>
          <AiChannelsSection />
        </div>
        <div id="settings-about" hidden={selected !== "about"}>
          <Section title={t("settings.about")}>
            <div className="flex items-center gap-3 p-4">
              <img width="52" height="52" src={appIcon} alt="" />
              <div>
                <h3 className="text-lg font-semibold tracking-tight">DBHarbor</h3>
                <span className="text-xs text-neutral-500">
                  {t("settings.version")} {info?.version ?? APP_VERSION}
                </span>
              </div>
            </div>
            <UpdatePanel />
            {info?.appDataDir && <InfoRow label={t("settings.dataDir")} value={info.appDataDir} />}
            <InfoRow label={t("settings.repo")} value={t("settings.repoValue")} />
            <div className="px-4 py-3">
              <Button variant="secondary" onClick={() => setHelpOpen(true)}>
                <CircleHelp className="h-3.5 w-3.5" aria-hidden />
                {t("settings.helpLink")}
              </Button>
            </div>
          </Section>
        </div>
      </div>
    </div>
  );
}
