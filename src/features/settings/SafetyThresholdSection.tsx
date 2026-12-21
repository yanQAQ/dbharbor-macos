import { useTranslate } from "@/lib/useTranslate";
import { Alert } from "@/components/ui/Alert";
import { Toggle } from "@/components/ui/controls";
import {
  safetyDraftFrom,
  safetyOverrideOf,
  type SafetyDraft,
  type ThresholdKey,
} from "./thresholds";
import { ThresholdEditor } from "./ThresholdEditor";

/** 连接表单里的安全阈值区块。状态由表单持有，保存连接时一起提交。 */
export function SafetyThresholdSection({
  state,
  error,
  onChange,
}: {
  state: SafetyDraft | null;
  /** 加载失败时的说明。 */
  error: string | null;
  onChange: (state: SafetyDraft) => void;
}) {
  const t = useTranslate();
  const over = state ? safetyOverrideOf(state) : null;
  return (
    <section
      aria-label={t("safety.label")}
      className="flex flex-col gap-3 rounded-lg border border-neutral-200 p-4 dark:border-neutral-800"
    >
      <Toggle
        checked={state?.custom ?? false}
        disabled={state === null}
        onChange={(custom) => {
          if (!state) return;
          // 关掉"单独设置"时把输入框恢复成全局值，避免留下改了一半的数字；
          // "原来有覆盖"要保留：保存时据此把已有的覆盖清掉
          onChange(
            custom
              ? { ...state, custom }
              : { ...safetyDraftFrom(state.base, {}), hadOverride: state.hadOverride },
          );
        }}
        label={t("safety.custom")}
        description={t("safety.example")}
      />
      {error && <Alert>{error}</Alert>}
      {state?.custom && (
        <>
          <ThresholdEditor
            draft={state.draft}
            inherited={state.base}
            onChange={(key: ThresholdKey, text: string) =>
              onChange({ ...state, draft: { ...state.draft, [key]: text } })
            }
          />
          <p className="text-xs leading-5 text-neutral-500 dark:text-neutral-400">
            {over ? t("safety.changed", { count: Object.keys(over).length }) : t("safety.same")}{" "}
            {t("safety.reconnect")}
          </p>
        </>
      )}
    </section>
  );
}
