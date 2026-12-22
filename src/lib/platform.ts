// Match CodeMirror's Mod key before the first asynchronous app_info response.
export const isMac = typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.platform);

type Modifiers = Pick<KeyboardEvent, "metaKey" | "ctrlKey" | "altKey">;

export function platformShortcuts(mac: boolean) {
  const keys = (key: string, shift = false) => {
    const modifiers = mac ? (shift ? ["⇧", "⌘"] : ["⌘"]) : shift ? ["Ctrl", "Shift"] : ["Ctrl"];
    return [...modifiers, mac && key === "Enter" ? "⏎" : key];
  };

  return {
    keys,
    label: (key: string, shift = false) => keys(key, shift).join(mac ? "" : "+"),
    alt: mac ? "⌥" : "Alt",
    shiftEnter: mac ? "⇧ ↵" : "Shift+Enter",
    // AltGr may emit Ctrl+Alt on Windows. Leave that combination to the input method.
    matches: ({ metaKey, ctrlKey, altKey }: Modifiers) =>
      !altKey && (mac ? metaKey && !ctrlKey : ctrlKey && !metaKey),
  };
}

export const shortcuts = platformShortcuts(isMac);
