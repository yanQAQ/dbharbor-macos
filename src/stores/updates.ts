import type { AppInfo } from "@/lib/types";
import { currentTranslation } from "@/lib/useTranslate";
import { Channel } from "@tauri-apps/api/core";
import { create } from "zustand";
import { errorMessage } from "@/lib/error";
import { invoke, isTauri } from "@/lib/tauri";

const STARTUP = "dbharbor:check-updates";

function optedIn() {
  try {
    return localStorage.getItem(STARTUP) === "1";
  } catch {
    return false;
  }
}

type Release = { version: string; notes: string };
type Phase = "idle" | "checking" | "current" | "available" | "installing" | "installed";

interface Updates {
  startup: boolean;
  phase: Phase;
  release: Release | null;
  error: string | null;
  progress: number;
  setStartup: (enabled: boolean) => void;
  check: () => Promise<void>;
  install: () => Promise<void>;
  openReleases: () => Promise<void>;
}

export const useUpdates = create<Updates>()((set, get) => ({
  startup: optedIn(),
  phase: "idle",
  release: null,
  error: null,
  progress: 0,
  setStartup: (enabled) => {
    try {
      localStorage.setItem(STARTUP, enabled ? "1" : "0");
      set({ startup: enabled });
    } catch {
      set({ error: currentTranslation("updates.saveError") });
    }
  },
  check: async () => {
    if (!isTauri() || ["checking", "installing", "installed"].includes(get().phase)) return;
    set({ phase: "checking", error: null, release: null });
    try {
      const release = await invoke<Release | null>("check_update");
      set({ release, phase: release ? "available" : "current" });
    } catch (err) {
      set({ phase: "idle", error: errorMessage(err) });
    }
  },
  install: async () => {
    const { release, phase } = get();
    if (!release || phase !== "available" || !isTauri()) return;
    set({ phase: "installing", progress: 0, error: null });
    const progress = new Channel<number>();
    progress.onmessage = (value) => set({ progress: value });
    try {
      await invoke("install_update", { version: release.version, progress });
      set({ phase: "installed" });
    } catch (err) {
      set({ phase: "available", error: errorMessage(err) });
    }
  },
  openReleases: async () => {
    try {
      await invoke("open_releases");
    } catch (err) {
      set({ error: errorMessage(err) });
    }
  },
}));

export function canUpdateInApp(info: AppInfo | null): boolean {
  return info?.os === "macos" && info.arch === "aarch64";
}

export function checkOnStartup(info: AppInfo) {
  if (!canUpdateInApp(info)) return;
  const { startup, phase, check } = useUpdates.getState();
  if (startup && phase === "idle") void check();
}
