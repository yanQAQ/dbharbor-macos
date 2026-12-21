import type { Translator } from "@/lib/i18n";
import type { SafetyThresholds, SafetyThresholdsOverride } from "@/lib/types";

export type ThresholdKey = keyof SafetyThresholds;

/** 输入框里的值都是字符串：用户可能正输到一半（空、带小数点），提交时才整体校验。 */
export type ThresholdDraft = Record<ThresholdKey, string>;

export const draftFrom = (values: Partial<SafetyThresholds>): ThresholdDraft =>
  Object.fromEntries(
    THRESHOLD_FIELDS.map((field) => [field.key, String(values[field.key] ?? "")]),
  ) as ThresholdDraft;

/** 整份输入是否都合法；合法时返回解析后的数值。 */
export function parseDraft(
  draft: ThresholdDraft,
  t: Translator,
): { values: SafetyThresholds } | { problem: string } {
  const values = {} as SafetyThresholds;
  for (const field of THRESHOLD_FIELDS) {
    const text = draft[field.key].trim();
    const value = Number(text);
    const problem =
      text === ""
        ? t("safety.required", { field: t(`limit.${field.key}`) })
        : thresholdProblem(field, value, t);
    if (problem) return { problem };
    values[field.key] = value;
  }
  return { values };
}

/**
 * 安全阈值的每一项：标签、单位、合法范围与说明。
 * `min` / `max` 必须与后端 vault::settings::FIELDS 一致：前端只为了早点提示，后端保存时会再校验一次。
 */
export interface ThresholdField {
  readonly key: keyof SafetyThresholds;
  readonly unit: "unit.mb" | "unit.days" | "unit.rows" | "unit.seconds";
  readonly min: number;
  readonly max: number;
}

export const THRESHOLD_FIELDS: readonly ThresholdField[] = [
  {
    key: "affectedRowThreshold",
    unit: "unit.rows",
    min: 1,
    max: 1_000_000,
  },
  {
    key: "statementTimeoutSecs",
    unit: "unit.seconds",
    min: 1,
    max: 600,
  },
  {
    key: "lockTimeoutSecs",
    unit: "unit.seconds",
    min: 1,
    max: 300,
  },
  {
    key: "queryRowLimit",
    unit: "unit.rows",
    min: 1,
    max: 100_000,
  },
  {
    key: "snapshotLimitMb",
    unit: "unit.mb",
    min: 1,
    max: 10_000,
  },
  {
    key: "retentionDays",
    unit: "unit.days",
    min: 1,
    max: 3_650,
  },
  {
    key: "storageLimitMb",
    unit: "unit.mb",
    min: 16,
    max: 1_048_576,
  },
];

/** 某一项不合法时的说明；合法时返回 null。 */
export function thresholdProblem(
  field: ThresholdField,
  value: number,
  t: Translator,
): string | null {
  if (!Number.isInteger(value)) return t("safety.integer", { field: t(`limit.${field.key}`) });
  if (value < field.min || value > field.max) {
    return t("safety.range", {
      field: t(`limit.${field.key}`),
      min: field.min,
      max: field.max,
      unit: t(field.unit),
    });
  }
  return null;
}

/** 一份阈值里第一处不合法的说明；全部合法时返回 null。 */
export function thresholdsProblem(values: Partial<SafetyThresholds>, t: Translator): string | null {
  for (const field of THRESHOLD_FIELDS) {
    const value = values[field.key];
    if (value === undefined) continue;
    const problem = thresholdProblem(field, value, t);
    if (problem) return problem;
  }
  return null;
}

/** 覆盖里不再有任何项时返回 null（表示"沿用全局"）。 */
export function normalizeOverride(over: SafetyThresholdsOverride): SafetyThresholdsOverride | null {
  const kept = Object.fromEntries(
    Object.entries(over).filter(([, value]) => value !== undefined),
  ) as SafetyThresholdsOverride;
  return Object.keys(kept).length === 0 ? null : kept;
}

/** 连接表单里"安全阈值"的状态：全局的一份、是否单独设置、每个输入框里的文本。 */
export interface SafetyDraft {
  /** 全局阈值：没覆盖的项沿用它。 */
  base: SafetyThresholds;
  custom: boolean;
  draft: ThresholdDraft;
  /** 打开表单时这个连接已经有覆盖。 */
  hadOverride: boolean;
}

export const safetyDraftFrom = (
  base: SafetyThresholds,
  over: SafetyThresholdsOverride,
): SafetyDraft => ({
  base,
  custom: Object.keys(over).length > 0,
  draft: draftFrom({ ...base, ...over }),
  hadOverride: Object.keys(over).length > 0,
});

/** 这个连接当前生效的覆盖；没有与全局不同的项时为 null（沿用全局）。 */
export function safetyOverrideOf(state: SafetyDraft): SafetyThresholdsOverride | null {
  if (!state.custom) return null;
  const over: SafetyThresholdsOverride = {};
  for (const field of THRESHOLD_FIELDS) {
    const text = state.draft[field.key].trim();
    const value = Number(text);
    if (text !== "" && Number.isInteger(value) && value !== state.base[field.key]) {
      over[field.key] = value;
    }
  }
  return Object.keys(over).length === 0 ? null : over;
}

/** 输入框里有没填完整或超出范围的项。 */
export function safetyDraftIncomplete(state: SafetyDraft): boolean {
  return state.custom && Object.values(state.draft).some((text) => text.trim() === "");
}
