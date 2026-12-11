import { useRef, useState, type MouseEvent } from "react";

import type { InsertTerminalPath } from "../terminal/terminalPathInsertion";

function isPlainMiddleClick(event: MouseEvent<HTMLButtonElement>) {
  return event.button === 1 && !event.altKey && !event.ctrlKey && !event.metaKey && !event.shiftKey;
}

export function useMiddlePathInsertion(
  active: boolean,
  capture: (() => InsertTerminalPath | null) | undefined,
  insert: (invoke: InsertTerminalPath, path: string) => void,
) {
  const [enabled, setEnabled] = useState(false);
  const pending = useRef<{ path: string; invoke: InsertTerminalPath } | null>(null);

  function setOptIn(checked: boolean) {
    pending.current = null;
    setEnabled(checked);
  }

  function begin(event: MouseEvent<HTMLButtonElement>, path: string) {
    pending.current = null;
    if (!active || !enabled || !capture || !isPlainMiddleClick(event)) return;
    event.preventDefault();
    const invoke = capture();
    if (invoke) pending.current = { path, invoke };
  }

  function finish(event: MouseEvent<HTMLButtonElement>, path: string) {
    const press = pending.current;
    pending.current = null;
    if (!active || !enabled || !capture || !isPlainMiddleClick(event)) return;
    event.preventDefault();
    if (press?.path === path) insert(press.invoke, path);
  }

  return { begin, enabled, finish, setOptIn };
}
