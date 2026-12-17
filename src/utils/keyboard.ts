import type { GlobalHotkeysState } from "../types/protocol";

export function keyboardEventToAccelerator(event: KeyboardEvent): string | null {
  if (
    event.key === "Control" ||
    event.key === "Shift" ||
    event.key === "Alt" ||
    event.key === "Meta"
  ) {
    return null;
  }

  let primary: string | null = null;
  if (/^F([1-9]|1[0-2])$/.test(event.code)) {
    primary = event.code;
  } else if (
    event.code === "ArrowLeft" ||
    event.code === "ArrowRight" ||
    event.code === "ArrowUp" ||
    event.code === "ArrowDown" ||
    event.code === "Space" ||
    event.code === "Home" ||
    event.code === "End" ||
    event.code === "PageUp" ||
    event.code === "PageDown" ||
    event.code === "Minus" ||
    event.code === "Equal" ||
    event.code === "BracketLeft" ||
    event.code === "BracketRight" ||
    event.code === "Comma" ||
    event.code === "Period" ||
    event.code === "Slash"
  ) {
    primary = event.code;
  } else if (/^Key[A-Z]$/.test(event.code)) {
    primary = event.code.slice(3);
  } else if (/^Digit[0-9]$/.test(event.code)) {
    primary = event.code.slice(5);
  }

  if (!primary) return null;

  const parts: string[] = [];
  if (event.ctrlKey) parts.push("Ctrl");
  if (event.altKey) parts.push("Alt");
  if (event.shiftKey) parts.push("Shift");
  parts.push(primary);
  return parts.join("+");
}

const reservedShortcuts = new Set([
  "Ctrl+F",
  "Ctrl+ArrowUp",
  "Ctrl+ArrowDown",
  "Ctrl+ArrowLeft",
  "Ctrl+ArrowRight",
]);

export function isReservedShortcut(accelerator: string): boolean {
  return reservedShortcuts.has(accelerator);
}

export function matchPlaybackShortcut(event: KeyboardEvent, hotkeys: GlobalHotkeysState) {
  if (!hotkeys.enabled || event.metaKey || !(event.ctrlKey || event.altKey || event.shiftKey)) {
    return null;
  }
  const accelerator = keyboardEventToAccelerator(event);
  if (!accelerator || isReservedShortcut(accelerator)) return null;
  if (accelerator === hotkeys.bindings.togglePlay) return "togglePlay";
  if (accelerator === hotkeys.bindings.prevTrack) return "prevTrack";
  if (accelerator === hotkeys.bindings.nextTrack) return "nextTrack";
  return null;
}
