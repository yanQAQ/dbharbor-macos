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
    const parsed = parseDraft(draft);
    if ("problem" in parsed) {
      setSaveError(parsed.problem);
      return;
    }
    setSaving(true);
    setSaveError(null);
    try {
      await ipc.saveSafetyThresholds(parsed.values);
      toast("安全阈值已保存", "success");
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
        <h2 className="text-[13px] font-semibold text-neutral-500 dark:text-neutral-400">安全</h2>
        <p className="mt-0.5 text-xs leading-5 text-neutral-500 dark:text-neutral-400">
          所有写入都要经过安全闸门：按这里的阈值分级、确认、留下前镜像或整表快照。
          单个连接可以在它的编辑表单里单独覆盖。
        </p>
      </div>
      {error && (
        <Alert
          className="mb-2"
          tone={error.code === "config" ? "warning" : "error"}
          action={
            <Button size="sm" onClick={reload}>
              重试
            </Button>
          }
        >
          {error.message}
        </Alert>
      )}
      {!error && !draft && loading && (
        <p className="px-1 text-[13px] text-neutral-500">正在读取…</p>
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
                有尚未保存的修改
              </span>
            )}
            <Button
              size="sm"
              disabled={saving || !differsFromDefaults}
              onClick={() => data && setDraft(draftFrom(DEFAULT_SAFETY_THRESHOLDS))}
            >
              恢复默认
            </Button>
            <Button
              variant="primary"
              size="sm"
              disabled={saving || !dirty}
              onClick={() => void save()}
            >
              保存修改
            </Button>
          </div>
        </div>
      )}
    </section>
  );
}
