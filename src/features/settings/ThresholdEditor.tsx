import { useTranslate } from "@/lib/useTranslate";
import { Input } from "@/components/ui/controls";
import type { SafetyThresholds } from "@/lib/types";
import {
  THRESHOLD_FIELDS,
  thresholdProblem,
  type ThresholdDraft,
  type ThresholdField,
  type ThresholdKey,
} from "./thresholds";

/**
 * 安全阈值的输入区。设置页用它编辑全局阈值；连接表单用它编辑连接级的覆盖
 * （`inherited` 给出全局值时，每一项旁边显示“沿用全局”或“已覆盖”）。
 */
export function ThresholdEditor({
  draft,
  inherited,
  onChange,
}: {
  draft: ThresholdDraft;
  /** 这个连接没有覆盖时沿用的全局值；省略表示正在编辑的就是全局阈值。 */
  inherited?: Partial<SafetyThresholds>;
  onChange: (key: ThresholdKey, text: string) => void;
}) {
  return (
    <div className="flex flex-col divide-y divide-neutral-200 dark:divide-neutral-800">
      {THRESHOLD_FIELDS.map((field) => (
        <ThresholdRow
          key={field.key}
          field={field}
          text={draft[field.key]}
          inherited={inherited?.[field.key]}
          onChange={onChange}
        />
      ))}
    </div>
  );
}

function ThresholdRow({
  field,
  text,
  inherited,
  onChange,
}: {
  field: ThresholdField;
  text: string;
  inherited: number | undefined;
  onChange: (key: ThresholdKey, text: string) => void;
}) {
  const t = useTranslate();
  const value = Number(text.trim());
  const problem = text.trim() === "" ? null : thresholdProblem(field, value, t);
  const overridden = inherited !== undefined && text.trim() !== "" && value !== inherited;
  return (
    <label className="flex items-start justify-between gap-6 px-4 py-3">
      <span className="min-w-0">
        <span className="block text-[13px] font-medium">
          {t(`limit.${field.key}`)}
          {inherited !== undefined && (
            <span className="ml-2 rounded bg-neutral-100 px-1.5 text-[10px] leading-4 font-normal text-neutral-500 dark:bg-neutral-800 dark:text-neutral-400">
              {overridden ? t("safety.override") : t("safety.inherit")}
            </span>
          )}
        </span>
        <span className="block text-xs leading-5 text-neutral-500 dark:text-neutral-400">
          {t(`limit.${field.key}.hint`)} ({field.min}–{field.max} {t(field.unit)})
        </span>
      </span>
      <span className="flex shrink-0 items-center gap-2">
        <Input
          type="number"
          inputMode="numeric"
          min={field.min}
          max={field.max}
          step={1}
          value={text}
          aria-label={t(`limit.${field.key}`)}
          aria-invalid={problem !== null}
          onChange={(event) => onChange(field.key, event.target.value)}
          className="w-28 text-right font-mono text-xs tabular-nums"
        />
        <span className="w-10 text-xs text-neutral-500 dark:text-neutral-400">{t(field.unit)}</span>
      </span>
    </label>
  );
}
