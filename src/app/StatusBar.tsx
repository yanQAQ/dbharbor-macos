import { useUpdates } from "@/stores/updates";
import { ActivityCenter } from "@/features/jobs/Activity";
import { useWorkspaceStore } from "@/stores/workspace";
import { cn } from "@/lib/cn";
import { translate, type Locale, type MessageKey } from "@/lib/i18n";
import type { AppInfo } from "@/lib/types";
import { APP_VERSION } from "@/lib/version";
import { pendingCount, usePendingStore } from "@/stores/pendingEdits";
import { useUiStore } from "@/stores/ui";

type StatusTone = "ok" | "busy" | "error";

interface EngineStatus {
  tone: StatusTone;
  text: string;
  title: string;
}

const TONE_CLASSES: Record<StatusTone, string> = {
  ok: "bg-green-500",
  busy: "animate-pulse bg-amber-400",
  error: "bg-red-500",
};

const OS_LABELS: Readonly<Record<string, string>> = {
  macos: "macOS",
  linux: "Linux",
  windows: "Windows",
  browser: "Browser",
};

const ARCH_LABELS: Readonly<Record<string, string>> = {
  aarch64: "Apple Silicon",
  x86_64: "Intel",
  web: "Preview",
};

function engineStatus(info: AppInfo | null, error: string | null, locale: Locale): EngineStatus {
  const t = (key: MessageKey) => translate(locale, key);
  if (error) return { tone: "error", text: t("status.engineError"), title: error };
  if (!info) return { tone: "busy", text: t("status.engineBusy"), title: "" };
  if (info.os === "browser") {
    return {
      tone: "ok",
      text: t("status.enginePreview"),
      title: t("status.enginePreviewTitle"),
    };
  }
  return {
    tone: "ok",
    text: t("status.engineReady"),
    title: `${t("status.dataDir")}${info.appDataDir}`,
  };
}

function versionLabel(info: AppInfo | null): string {
  if (!info) return `v${APP_VERSION}`;
  if (info.os === "browser") return info.version;
  const os = OS_LABELS[info.os] ?? info.os;
  const arch = ARCH_LABELS[info.arch] ?? info.arch;
  return `${info.version} · ${os} · ${arch}`;
}

export function StatusBar() {
  const info = useUiStore((state) => state.appInfo);
  const error = useUiStore((state) => state.appInfoError);
  const count = useWorkspaceStore((s) => s.tabs.length);
  const locale = useUiStore((state) => state.locale);
  const navigate = useUiStore((state) => state.navigate);
  const setHelpOpen = useUiStore((state) => state.setHelpOpen);
  const pendingEdits = usePendingStore((state) =>
    Object.values(state.edits).reduce((total, edits) => total + pendingCount(edits), 0),
  );

  const update = useUpdates((s) => s.phase);
  const status = engineStatus(info, error, locale);

  return (
    <footer className="flex h-6 shrink-0 items-center gap-3 px-4 text-[11px] text-neutral-500 dark:text-neutral-400">
      <span className="flex items-center gap-1.5" title={status.title || undefined}>
        <span className={cn("engine-light size-1.5 rounded-full", TONE_CLASSES[status.tone])} />
        {status.text}
      </span>
      <ActivityCenter />
      {count > 0 && (
        <button onClick={() => navigate("connections")} className="hover:underline">
          {translate(locale, "nav.open")} · {count}
        </button>
      )}
      {pendingEdits > 0 && (
        <button
          type="button"
          onClick={() => navigate("connections")}
          title={translate(locale, "status.pendingTitle")}
          className="flex shrink-0 items-center gap-1.5 rounded px-1.5 py-px text-amber-700 hover:bg-amber-500/10 dark:text-amber-300"
        >
          <span className="h-2 w-2 rounded-full bg-amber-500" aria-hidden />
          <span className="tabular-nums">
            {pendingEdits} {translate(locale, "status.pendingSuffix")}
          </span>
        </button>
      )}
      <button
        type="button"
        onClick={() => setHelpOpen(true)}
        className="ml-auto shrink-0 rounded px-1.5 py-px hover:bg-neutral-200/70 hover:text-neutral-800 dark:hover:bg-neutral-800 dark:hover:text-neutral-200"
      >
        {translate(locale, "status.help")} (?)
      </button>
      <button
        type="button"
        className="shrink-0 tabular-nums hover:underline"
        title={locale === "en-US" ? "About and updates" : "关于与更新"}
        onClick={() =>
          useUiStore.setState({ activeView: "settings", settingsTarget: "about", catalog: false })
        }
      >
        {update === "available" && (
          <span className="mr-2 text-brand">
            {locale === "en-US" ? "Update available" : "发现新版本"}
          </span>
        )}
        {versionLabel(info)}
      </button>
    </footer>
  );
}
