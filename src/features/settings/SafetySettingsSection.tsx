import { useTranslate } from "@/lib/useTranslate";
import { useState } from "react";
import { Alert } from "@/components/ui/Alert";
import { Button } from "@/components/ui/Button";
import { ipc } from "@/lib/ipc";
import { errorMessage } from "@/lib/error";
import type { SafetyThresholds } from "@/lib/types";
import { useLoader } from "@/lib/useLoader";
import { toast } from "@/stores/toast";
import { DEFAULT_SAFETY_THRESHOLDS } from "./defaults";
import { THRESHOLD_FIELDS, draftFrom, parseDraft, type ThresholdDraft } from "./thresholds";
import { ThresholdEditor } from "./ThresholdEditor";

/** 设置页的"安全"：全局安全阈值。连接级的覆盖在连接的编辑表单里设置。 */
export function SafetySettingsSection() {
  const t = useTranslate();
  const { data, error, loading, reload } = useLoader<SafetyThresholds>(
    () => ipc.getSafetyThresholds(),
    "safety-thresholds",
  );
  const [draft, setDraft] = useState<ThresholdDraft | null>(null);
  const [seen, setSeen] = useState(data);
  // 加载结果变了就重置输入框。写在渲染过程中而不是 effect：effect 晚一帧，
  // 会把紧跟着到达的输入冲掉
  if (seen !== data) {
    setSeen(data);
    setDraft(data ? draftFrom(data) : null);
  }
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);

  const differsFrom = (values: SafetyThresholds): boolean =>
    draft !== null &&
    THRESHOLD_FIELDS.some((field) => draft[field.key].trim() !== String(values[field.key]));
  const dirty = data !== null && differsFrom(data);
  const differsFromDefaults = draft !== null && differsFrom(DEFAULT_SAFETY_THRESHOLDS);

  const save = async () => {
    if (!draft) return;
    const parsed = parseDraft(draft, t);
    if ("problem" in parsed) {
      setSaveError(parsed.problem);
      return;
    }
    setSaving(true);
    setSaveError(null);
    try {
      await ipc.saveSafetyThresholds(parsed.values);
      toast(t("safety.saved"), "success");
      reload();
    } catch (err) {
      setSaveError(errorMessage(err));
    } finally {
      setSaving(false);
    }
  };

  return (
    <section>
      <div className="mb-2 px-1">
        <h2 className="text-[13px] font-semibold text-neutral-500 dark:text-neutral-400">
          {t("settings.safety")}
        </h2>
        <p className="mt-0.5 text-xs leading-5 text-neutral-500 dark:text-neutral-400">
          {t("safety.intro")}
        </p>
      </div>
      {error && (
        <Alert
          className="mb-2"
          tone={error.code === "config" ? "warning" : "error"}
          action={
            <Button size="sm" onClick={reload}>
              {t("home.retry")}
            </Button>
          }
        >
          {error.message}
        </Alert>
      )}
      {!error && !draft && loading && (
        <p className="px-1 text-[13px] text-neutral-500">{t("common.loading")}</p>
      )}
      {draft && (
        <div className="rounded-lg border border-neutral-200 bg-white dark:border-neutral-800 dark:bg-neutral-900">
          <ThresholdEditor
            draft={draft}
            onChange={(key, text) => setDraft({ ...draft, [key]: text })}
          />
          <div className="flex items-center gap-2 border-t border-neutral-200 px-4 py-3 dark:border-neutral-800">
            {saveError && (
              <span className="min-w-0 flex-1 text-xs text-red-600 dark:text-red-400">
                {saveError}
              </span>
            )}
            {!saveError && dirty && (
              <span className="flex-1 text-xs text-neutral-500 dark:text-neutral-400">
                {t("safety.unsaved")}
              </span>
            )}
            <Button
              size="sm"
              disabled={saving || !differsFromDefaults}
              onClick={() => data && setDraft(draftFrom(DEFAULT_SAFETY_THRESHOLDS))}
            >
              {t("safety.reset")}
            </Button>
            <Button
              variant="primary"
              size="sm"
              disabled={saving || !dirty}
              onClick={() => void save()}
            >
              {t("safety.save")}
            </Button>
          </div>
        </div>
      )}
    </section>
  );
}
