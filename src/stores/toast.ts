import { create } from "zustand";

export type ToastTone = "info" | "success" | "error";

export interface Toast {
  readonly id: number;
  readonly tone: ToastTone;
  readonly message: string;
  /** 可以顺手做的一件事，例如"撤销"。 */
  readonly action?: ToastAction;
}

export interface ToastAction {
  readonly label: string;
  readonly onClick: () => void;
}

interface ToastState {
  toasts: Toast[];
  show: (message: string, tone?: ToastTone, action?: ToastAction) => void;
  dismiss: (id: number) => void;
}

/** 同时最多显示 3 条，避免刷屏。 */
const MAX_VISIBLE = 3;
const DISMISS_AFTER_MS = 5000;
/** 带操作的提示多留一会儿，让人来得及点。 */
const DISMISS_WITH_ACTION_MS = 10000;
let nextId = 1;

const without = (toasts: Toast[], id: number) => toasts.filter((toast) => toast.id !== id);

export const useToastStore = create<ToastState>()((set) => ({
  toasts: [],
  dismiss: (id) => set((state) => ({ toasts: without(state.toasts, id) })),
  show: (message, tone = "info", action) => {
    const id = nextId++;
    set((state) => ({
      toasts: [...state.toasts.slice(-(MAX_VISIBLE - 1)), { id, tone, message, action }],
    }));
    window.setTimeout(
      () => set((state) => ({ toasts: without(state.toasts, id) })),
      action ? DISMISS_WITH_ACTION_MS : DISMISS_AFTER_MS,
    );
  },
}));

export function toast(message: string, tone: ToastTone = "info", action?: ToastAction): void {
  useToastStore.getState().show(message, tone, action);
}
