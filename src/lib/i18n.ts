import en from "@/locales/en-US.json";
import es from "@/locales/es-ES.json";
import fr from "@/locales/fr-FR.json";
import ja from "@/locales/ja-JP.json";
import zh from "@/locales/zh-CN.json";

export type MessageKey = keyof typeof en;
type Messages = Record<MessageKey, string>;

export const locales = {
  "en-US": { label: "English", messages: en },
  "zh-CN": { label: "简体中文", messages: zh },
  "es-ES": { label: "Español", messages: es },
  "fr-FR": { label: "Français", messages: fr },
  "ja-JP": { label: "日本語", messages: ja },
} satisfies Record<string, { label: string; messages: Messages }>;

export type Locale = keyof typeof locales;
export const localeCodes = Object.keys(locales) as Locale[];
const STORAGE_KEY = "dbharbor:locale";

export function detectLocale(languages: readonly string[]): Locale {
  for (const language of languages) {
    const tag = language.toLowerCase().replaceAll("_", "-");
    const exact = localeCodes.find((code) => code.toLowerCase() === tag);
    if (exact) return exact;
    const match = localeCodes.find((code) => code.split("-")[0] === tag.split("-")[0]);
    if (match) return match;
  }
  return "en-US";
}

export function readLocale(): Locale {
  if (typeof window === "undefined") return "en-US";
  try {
    const saved = window.localStorage.getItem(STORAGE_KEY);
    const match = localeCodes.find((code) => code === saved);
    if (match) return match;
  } catch {
    // Storage can be blocked in an embedded preview.
  }
  const { languages, language } = window.navigator;
  return detectLocale(languages?.length ? languages : [language]);
}

export function writeLocale(locale: Locale): void {
  try {
    window.localStorage.setItem(STORAGE_KEY, locale);
  } catch {
    // The current session still switches languages.
  }
}

export function applyLocale(locale: Locale): void {
  if (typeof document !== "undefined") document.documentElement.lang = locale;
}

export type MessageValues = Record<string, string | number>;

export function translate(locale: Locale, key: MessageKey, values?: MessageValues): string {
  const message = locales[locale].messages[key];
  if (!values) return message;
  // Substitute once so that names containing braces or $ sequences stay literal.
  return message.replace(/\{(\w+)\}/g, (token, name: string) =>
    Object.prototype.hasOwnProperty.call(values, name) ? String(values[name]) : token,
  );
}

export type Translator = (key: MessageKey, values?: MessageValues) => string;
