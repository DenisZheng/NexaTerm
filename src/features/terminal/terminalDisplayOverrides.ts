import type { ITheme } from "@xterm/xterm";
import type { TerminalCursorStyle, TerminalFontPreset } from "../settings/settingsTypes";
import type { TerminalColorScheme } from "../settings/terminalColorSchemes";

export interface TerminalDisplayOverrides {
  font?: { value: TerminalFontPreset; stack: string };
  fontSize?: number;
  scheme?: TerminalColorScheme;
  cursorStyle?: TerminalCursorStyle;
  cursorBlink?: boolean;
}

export interface SessionDisplayOverrides {
  sessionId: string;
  options: TerminalDisplayOverrides;
}

interface TerminalPresentation {
  fontFamily: string;
  fontSize: number;
  theme: ITheme;
  cursorStyle: TerminalCursorStyle;
  cursorBlink: boolean;
}

export function resolveTerminalPresentation(
  defaults: TerminalPresentation, sessionId: string | null, override: SessionDisplayOverrides | null,
): TerminalPresentation {
  if (!override || override.sessionId !== sessionId) return defaults;
  const { options } = override;
  return {
    fontFamily: options.font?.stack ?? defaults.fontFamily,
    fontSize: options.fontSize ?? defaults.fontSize,
    theme: options.scheme?.theme ?? defaults.theme,
    cursorStyle: options.cursorStyle ?? defaults.cursorStyle,
    cursorBlink: options.cursorBlink ?? defaults.cursorBlink,
  };
}
