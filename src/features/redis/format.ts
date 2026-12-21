export const REDIS_TYPE_BADGE: Readonly<Record<string, string>> = {
  string: "bg-blue-500/15 text-blue-700 dark:text-blue-300",
  hash: "bg-purple-500/15 text-purple-700 dark:text-purple-300",
  list: "bg-teal-500/15 text-teal-700 dark:text-teal-300",
  set: "bg-green-500/15 text-green-700 dark:text-green-300",
  zset: "bg-amber-500/15 text-amber-700 dark:text-amber-300",
  stream: "bg-pink-500/15 text-pink-700 dark:text-pink-300",
};

export const MAX_REDIS_TTL_SECS = 315_360_000;

/** 严格解析正整数 TTL（1..=315360000 秒），拒绝科学计数法/十六进制/溢出值。 */
export function parsePositiveTtl(raw: string): number | null {
  const trimmed = raw.trim();
  if (!/^\d+$/.test(trimmed)) return null;
  const parsed = Number(trimmed);
  if (!Number.isSafeInteger(parsed) || parsed < 1 || parsed > MAX_REDIS_TTL_SECS) return null;
  return parsed;
}

/** 严格解析有限数值分值，拒绝空串/纯空白（避免 `Number("") === 0`）。 */
export function parseFiniteScore(raw: string): number | null {
  const trimmed = raw.trim();
  if (trimmed === "") return null;
  const parsed = Number(trimmed);
  return Number.isFinite(parsed) ? parsed : null;
}

export function formatTtl(ttlSecs: number): string {
  if (ttlSecs === -1) return "永不过期";
  if (ttlSecs < 0) return "已过期";
  if (ttlSecs < 60) return `${ttlSecs} 秒`;
  if (ttlSecs < 3600) {
    const m = Math.floor(ttlSecs / 60);
    const s = ttlSecs % 60;
    return s > 0 ? `${m} 分 ${s} 秒` : `${m} 分`;
  }
  const h = Math.floor(ttlSecs / 3600);
  const m = Math.floor((ttlSecs % 3600) / 60);
  return m > 0 ? `${h} 小时 ${m} 分` : `${h} 小时`;
}
