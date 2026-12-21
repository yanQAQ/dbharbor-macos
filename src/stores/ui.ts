import { applyLocale, readLocale, writeLocale, type Locale } from "@/lib/i18n";
import {
  applyTheme,
  readThemePreference,
  writeThemePreference,
  type ThemePreference,
} from "@/lib/theme";
import type { AppInfo } from "@/lib/types";
import type { ViewId } from "@/app/navigation";
import { create } from "zustand";

export interface UiState {
  activeView: ViewId;
  compact: boolean;
  toggleSidebar: () => void;
  settingsTarget: "appearance" | "channels" | "safety" | "storage" | "about";
  openChannels: () => void;
  catalog: boolean;
  showCatalog: () => void;
  theme: ThemePreference;
  locale: Locale;
  helpOpen: boolean;
  appInfo: AppInfo | null;
  appInfoError: string | null;
  navigate: (view: ViewId) => void;
  setTheme: (theme: ThemePreference) => void;
  setLocale: (locale: Locale) => void;
  setHelpOpen: (open: boolean) => void;
  setAppInfo: (appInfo: AppInfo) => void;
  setAppInfoError: (message: string) => void;
}

function readCompact() {
  try {
    return window.localStorage.getItem("dbharbor.compact") !== "0";
  } catch {
    return true;
  }
}

const initialLocale = readLocale();
applyLocale(initialLocale);

export const useUiStore = create<UiState>()((set) => ({
  activeView: "home",
  settingsTarget: "appearance",
  openChannels: () => set({ activeView: "settings", settingsTarget: "channels" }),
  catalog: false,
  showCatalog: () => set({ activeView: "connections", catalog: true }),
  compact: readCompact(),
  toggleSidebar: () =>
    set(({ compact }) => {
      try {
        window.localStorage.setItem("dbharbor.compact", compact ? "0" : "1");
      } catch {
        /* 无本地存储时仍可在本次会话调整布局 */
      }
      return { compact: !compact };
    }),
  theme: readThemePreference(),
  locale: initialLocale,
  helpOpen: false,
  appInfo: null,
  appInfoError: null,
  navigate: (activeView) => set({ activeView, catalog: false, settingsTarget: "appearance" }),
  setTheme: (theme) => {
    writeThemePreference(theme);
    applyTheme(theme);
    set({ theme });
  },
  setLocale: (locale) => {
    writeLocale(locale);
    applyLocale(locale);
    set({ locale });
  },
  setHelpOpen: (helpOpen) => set({ helpOpen }),
  setAppInfo: (appInfo) => set({ appInfo, appInfoError: null }),
  setAppInfoError: (message) => set({ appInfoError: message }),
}));
