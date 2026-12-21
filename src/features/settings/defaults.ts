import type { SafetyThresholds } from "@/lib/types";

/** 与后端 `Thresholds::default()` 一致的默认安全阈值（设置页的"恢复默认"用）。 */
export const DEFAULT_SAFETY_THRESHOLDS: Readonly<SafetyThresholds> = Object.freeze({
  affectedRowThreshold: 1000,
  statementTimeoutSecs: 30,
  lockTimeoutSecs: 10,
  queryRowLimit: 1000,
  snapshotLimitMb: 256,
  retentionDays: 90,
  storageLimitMb: 2048,
});
