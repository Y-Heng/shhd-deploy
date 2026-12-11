export const defaultTerminalShortcuts = { copy: "Ctrl+C", paste: "Ctrl+V" };
export type TerminalShortcuts = typeof defaultTerminalShortcuts;

const storageKey = "shhd-deploy.terminal-shortcuts";

function readTerminalShortcuts(): TerminalShortcuts {
  try {
    const saved = JSON.parse(localStorage.getItem(storageKey) ?? "null");
    if (typeof saved?.copy === "string" && typeof saved?.paste === "string" && saved.copy !== saved.paste) {
      return saved;
    }
  } catch {
    // Use the defaults if local preferences are unavailable or unreadable.
  }
  return defaultTerminalShortcuts;
}

let shortcuts = readTerminalShortcuts();
window.addEventListener("storage", (event) => {
  if (event.key === storageKey || event.key === null) shortcuts = readTerminalShortcuts();
});

export function getTerminalShortcuts() {
  return shortcuts;
}

export function saveTerminalShortcuts(value: TerminalShortcuts) {
  localStorage.setItem(storageKey, JSON.stringify(value));
  shortcuts = { ...value };
}

export function terminalShortcutFromEvent(event: KeyboardEvent): string | undefined {
  if (event.isComposing || event.getModifierState("AltGraph")) return;
  if (!event.ctrlKey && !event.altKey && !event.metaKey && !event.shiftKey) return;

  const { key } = event;
  if (!event.ctrlKey && !event.altKey && !event.metaKey && key !== "Insert" && !/^F(?:[1-9]|1[0-2])$/.test(key)) return;
  if (!/^(?:[a-z0-9]|Insert|F(?:[1-9]|1[0-2]))$/i.test(key)) return;

  return `${event.ctrlKey ? "Ctrl+" : ""}${event.altKey ? "Alt+" : ""}${event.shiftKey ? "Shift+" : ""}${event.metaKey ? "Cmd+" : ""}${key.length === 1 ? key.toUpperCase() : key}`;
}
