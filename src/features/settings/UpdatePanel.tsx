import { Button } from "@/components/ui/Button";
import { Toggle } from "@/components/ui/controls";
import { isTauri } from "@/lib/tauri";
import { pendingCount, usePendingStore } from "@/stores/pendingEdits";
import { useTranslate } from "@/lib/useTranslate";
import { useUiStore } from "@/stores/ui";
import { canUpdateInApp, useUpdates } from "@/stores/updates";

export function UpdatePanel() {
  const t = useTranslate();
  const pending = usePendingStore((s) =>
    Object.values(s.edits).some((edits) => pendingCount(edits) > 0),
  );
  const { phase, release, startup, progress, error, check, install, setStartup, openReleases } =
    useUpdates();
  const info = useUiStore((s) => s.appInfo);
  if (!isTauri() || !info) return null;
  const supported = canUpdateInApp(info);
  const installing = phase === "installing";
  return (
    <div className="space-y-3 p-4 text-[13px]" data-updates>
      {supported ? (
        <Toggle
          label={t("updates.startup")}
          description={t("updates.desc")}
          checked={startup}
          onChange={setStartup}
        />
      ) : (
        <p>{t("updates.manual")}</p>
      )}
      <div className="space-y-1" role="status">
        {phase === "current" && <p>{t("updates.current")}</p>}
        {release && phase === "available" && (
          <>
            <p className="font-medium">
              {t("updates.available")} v{release.version}
            </p>
            <p className="whitespace-pre-wrap break-words text-xs leading-5 text-neutral-500 dark:text-neutral-400">
              {release.notes}
            </p>
            <p>{pending ? t("updates.pending") : t("updates.verify")}</p>
          </>
        )}
        {installing && (
          <div className="flex items-center gap-3">
            <progress max={100} value={progress || undefined} />
            {progress === 100 ? t("updates.installing") : t("updates.downloading")}
            {progress > 0 && progress < 100 && `${progress}%`}
          </div>
        )}
        {phase === "installed" && <p>{t("updates.installed")}</p>}
        {error && <p className="text-red-700 dark:text-red-300">{error}</p>}
      </div>
      <div className="flex flex-wrap gap-2">
        {phase === "available" && (
          <Button variant="primary" disabled={pending} onClick={() => void install()}>
            {t("updates.install")}
          </Button>
        )}
        {supported && !installing && phase !== "installed" && (
          <Button variant="secondary" onClick={() => void check()} disabled={phase === "checking"}>
            {phase === "checking" ? t("updates.checking") : t("updates.check")}
          </Button>
        )}
        <Button variant="secondary" onClick={() => void openReleases()}>
          {t("updates.releases")}
        </Button>
      </div>
    </div>
  );
}
