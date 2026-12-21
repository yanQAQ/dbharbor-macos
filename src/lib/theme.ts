export type ThemePreference = "system" | "light" | "dark";

const STORAGE_KEY = "dbharbor.theme";

export function readThemePreference(): ThemePreference {
  try {
    const stored = window.localStorage.getItem(STORAGE_KEY);
    if (stored === "light" || stored === "dark" || stored === "system") return stored;
  } catch {
    // localStorage 不可用时退回跟随系统
  }
  return "system";
}

export function writeThemePreference(theme: ThemePreference): void {
  try {
    window.localStorage.setItem(STORAGE_KEY, theme);
  } catch {
    // 同上：存储失败不影响本次会话的主题切换
  }
}

function systemPrefersDark(): boolean {
  return window.matchMedia("(prefers-color-scheme: dark)").matches;
}

/** 把主题偏好应用到 <html>；Tailwind 的 dark 变体依赖 .dark 类。 */
export function applyTheme(theme: ThemePreference): void {
  const dark = theme === "dark" || (theme === "system" && systemPrefersDark());
  const root = document.documentElement;
  root.classList.toggle("dark", dark);
  root.classList.toggle("light", !dark);
  root.style.colorScheme = dark ? "dark" : "light";
}
