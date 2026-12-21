import { Button } from "@/components/ui/Button";
import { Toggle } from "@/components/ui/controls";
import { isTauri } from "@/lib/tauri";
import { pendingCount, usePendingStore } from "@/stores/pendingEdits";
import { useUiStore } from "@/stores/ui";
import { useUpdates } from "@/stores/updates";

export function UpdatePanel() {
  const en = useUiStore((s) => s.locale === "en-US");
  const pending = usePendingStore((s) =>
    Object.values(s.edits).some((edits) => pendingCount(edits) > 0),
  );
  const { phase, release, startup, progress, error, check, install, setStartup, openReleases } =
    useUpdates();
  if (!isTauri()) return null;
  const installing = phase === "installing";
  return (
    <div className="space-y-3 p-4 text-[13px]" data-updates>
      <Toggle
        label={en ? "Check for updates at startup" : "启动时检查更新"}
        description={
          en
            ? "Check GitHub for new versions. Downloads require your confirmation."
            : "从 GitHub 获取版本信息。只有点击「下载并安装」后才会下载更新包。"
        }
        checked={startup}
        onChange={setStartup}
      />
      <div className="space-y-1" role="status">
        {phase === "current" && <p>{en ? "You’re up to date." : "已是最新版本。"}</p>}
        {release && phase === "available" && (
          <>
            <p className="font-medium">
              {en ? "Update available" : "发现新版本"} v{release.version}
            </p>
            <p className="whitespace-pre-wrap break-words text-xs leading-5 text-neutral-500 dark:text-neutral-400">
              {release.notes}
            </p>
            <p>
              {pending
                ? en
                  ? "Save or discard pending edits first."
                  : "请先保存或放弃待提交的编辑。"
                : en
                  ? "The signature will be verified. Relaunch when ready."
                  : "安装前会校验签名。完成后请自行退出并重新打开应用。"}
            </p>
          </>
        )}
        {installing && (
          <div className="flex items-center gap-3">
            <progress max={100} value={progress || undefined} />
            {progress === 100
              ? en
                ? "Installing…"
                : "正在安装…"
              : en
                ? "Downloading and verifying…"
                : "正在下载并校验…"}
            {progress > 0 && progress < 100 && `${progress}%`}
          </div>
        )}
        {phase === "installed" && (
          <p>
            {en
              ? "Update installed. Save your work, quit and reopen DBHarbor."
              : "安装完成。请先保存工作，退出并重新打开 DBHarbor 后使用新版本。"}
          </p>
        )}
        {error && <p className="text-red-700 dark:text-red-300">{error}</p>}
      </div>
      <div className="flex flex-wrap gap-2">
        {phase === "available" && (
          <Button variant="primary" disabled={pending} onClick={() => void install()}>
            {en ? "Download and install" : "下载并安装"}
          </Button>
        )}
        {!installing && phase !== "installed" && (
          <Button variant="secondary" onClick={() => void check()} disabled={phase === "checking"}>
            {phase === "checking"
              ? en
                ? "Checking…"
                : "正在检查…"
              : en
                ? "Check for updates"
                : "检查更新"}
          </Button>
        )}
        <Button variant="secondary" onClick={() => void openReleases()}>
          {en ? "GitHub Releases" : "打开 GitHub 发布页"}
        </Button>
      </div>
    </div>
  );
}
