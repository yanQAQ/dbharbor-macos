export type ClassValue = string | false | null | undefined;

/** 把条件类名拼成一个字符串。 */
export function cn(...values: ClassValue[]): string {
  return values.filter(Boolean).join(" ");
}
