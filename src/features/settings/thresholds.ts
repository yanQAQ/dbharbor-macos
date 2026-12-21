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
): { values: SafetyThresholds } | { problem: string } {
  const values = {} as SafetyThresholds;
  for (const field of THRESHOLD_FIELDS) {
    const text = draft[field.key].trim();
    const value = Number(text);
    const problem = text === "" ? `${field.label}不能为空` : thresholdProblem(field, value);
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
  readonly label: string;
  readonly unit: string;
  readonly min: number;
  readonly max: number;
  readonly hint: string;
}

export const THRESHOLD_FIELDS: readonly ThresholdField[] = [
  {
    key: "affectedRowThreshold",
    label: "高风险写的影响行数阈值",
    unit: "行",
    min: 1,
    max: 1_000_000,
    hint: "一次写操作预计影响的行数超过它，就要输入表名确认，并先做整表快照。逐行留底最多 10000 行：超过这个数即使没到阈值也只留快照。",
  },
  {
    key: "statementTimeoutSecs",
    label: "语句超时",
    unit: "秒",
    min: 1,
    max: 600,
    hint: "单条语句最多允许执行这么久，超过就中止。重新连接后生效。",
  },
  {
    key: "lockTimeoutSecs",
    label: "等待锁的超时",
    unit: "秒",
    min: 1,
    max: 300,
    hint: "别的连接占着锁时最多等这么久，超过就失败并整体回滚。重新连接后生效。",
  },
  {
    key: "queryRowLimit",
    label: "查询最多返回的行数",
    unit: "行",
    min: 1,
    max: 100_000,
    hint: "没有 LIMIT 的查询自动加上 LIMIT，超出部分不取回。",
  },
  {
    key: "snapshotLimitMb",
    label: "整表快照的大小上限",
    unit: "MB",
    min: 1,
    max: 10_000,
    hint: "需要先做整表快照的操作，表超过这个大小就不执行。",
  },
  {
    key: "retentionDays",
    label: "变更历史与快照的保留时间",
    unit: "天",
    min: 1,
    max: 3_650,
    hint: "超过这么多天的变更历史、回收站条目和快照会在清理时删除。",
  },
  {
    key: "storageLimitMb",
    label: "历史与快照的总占用上限",
    unit: "MB",
    min: 16,
    max: 1_048_576,
    hint: "总占用超过它时，清理会从最旧的开始删。",
  },
];

/** 某一项不合法时的说明；合法时返回 null。 */
export function thresholdProblem(field: ThresholdField, value: number): string | null {
  if (!Number.isInteger(value)) return `${field.label}必须是整数`;
  if (value < field.min || value > field.max) {
    return `${field.label}必须在 ${field.min} 到 ${field.max} ${field.unit}之间`;
  }
  return null;
}

/** 一份阈值里第一处不合法的说明；全部合法时返回 null。 */
export function thresholdsProblem(values: Partial<SafetyThresholds>): string | null {
  for (const field of THRESHOLD_FIELDS) {
    const value = values[field.key];
    if (value === undefined) continue;
    const problem = thresholdProblem(field, value);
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
