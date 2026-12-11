import { useEffect, useState } from "react";
import { useI18n } from "../../shared/i18n";
import { AppSelect } from "../../shared/ui/AppSelect";
import { WorkflowDialog } from "../../shared/ui/WorkflowDialog";
import { terminalFontPresets, type TerminalCursorStyle } from "../settings/settingsTypes";
import {
  getTerminalColorSchemes, isTerminalColorSchemesReady, loadTerminalColorSchemes, type TerminalColorScheme,
} from "../settings/terminalColorSchemes";
import type { TerminalDisplayOverrides } from "./terminalDisplayOverrides";

const fontSizes = [10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 22, 24, 26, 28, 30, 32];
const cursorStyles: TerminalCursorStyle[] = ["block", "bar", "underline"];
const inherit = "";

export function TerminalDisplayDialog({ title, value, onApply, onClose, onReturnFocus }: {
  title: string;
  value: TerminalDisplayOverrides;
  onApply(value: TerminalDisplayOverrides): void;
  onClose(): void;
  onReturnFocus(): void;
}) {
  const { t } = useI18n();
  const [draft, setDraft] = useState(value);
  const [schemes, setSchemes] = useState<TerminalColorScheme[] | null>(() =>
    isTerminalColorSchemesReady() ? getTerminalColorSchemes() : null);
  const [catalogError, setCatalogError] = useState(false);
  const [catalogRequest, setCatalogRequest] = useState(0);

  useEffect(() => {
    let current = true;
    void loadTerminalColorSchemes().then(
      (next) => { if (current) setSchemes(next); },
      () => { if (current) setCatalogError(true); },
    );
    return () => { current = false; };
  }, [catalogRequest]);

  const defaults = { value: inherit, label: t("terminal.display.inherit") };
  const sizeLabel = t("settings.appearance.terminalFontSize.title");
  const familyLabel = t("settings.appearance.terminalFont.title");
  const cursorLabel = t("settings.localTerminal.cursor.title");
  const blinkLabel = t("settings.localTerminal.blink.title");
  const themeLabel = t("terminal.display.colorScheme");

  return <WorkflowDialog title={t("terminal.display.title")} description={t("terminal.display.scope", { title })}
    onClose={onClose} onReturnFocus={onReturnFocus} actions={<>
      <button type="button" className="text-tool-button" disabled={Object.values(draft).every((v) => v === undefined)}
        onClick={() => setDraft({})}>{t("terminal.display.reset")}</button>
      <button type="button" onClick={onClose}>{t("common.cancel")}</button>
      <button type="button" className="primary-button" onClick={() => onApply(draft)}>{t("terminal.display.apply")}</button>
    </>}>
    <div className="remote-file-name-field">
      <span>{familyLabel}</span>
      <AppSelect ariaLabel={familyLabel} value={draft.font?.value ?? inherit}
        options={[defaults, ...terminalFontPresets]}
        onChange={(choice) => setDraft((previous) => ({
          ...previous, font: terminalFontPresets.find(({ value }) => value === choice),
        }))} />
    </div>
    <div className="remote-file-name-field">
      <span>{sizeLabel}</span>
      <AppSelect ariaLabel={sizeLabel} value={draft.fontSize?.toString() ?? inherit}
        options={[defaults, ...fontSizes.map((size) => ({ value: String(size), label: String(size) }))]}
        onChange={(choice) => setDraft((previous) => ({
          ...previous, fontSize: fontSizes.find((size) => String(size) === choice),
        }))} />
    </div>
    <div className="remote-file-name-field">
      <span>{themeLabel}</span>
      <AppSelect ariaLabel={themeLabel} value={draft.scheme?.id ?? inherit} searchable disabled={!schemes}
        options={[defaults, ...(schemes ?? (draft.scheme ? [draft.scheme] : [])).map(({ id, name }) => ({ value: id, label: name }))]}
        onChange={(choice) => setDraft((previous) => ({ ...previous, scheme: schemes?.find(({ id }) => id === choice) }))} />
      {!schemes && (catalogError ? <span role="alert">{t("terminal.display.catalogFailed")}{" "}
        <button type="button" className="text-tool-button" onClick={() => { setCatalogError(false); setCatalogRequest((value) => value + 1); }}>
          {t("terminal.display.retry")}
        </button></span> : <span role="status">{t("terminal.display.catalogLoading")}</span>)}
    </div>
    <div className="remote-file-name-field">
      <span>{cursorLabel}</span>
      <AppSelect ariaLabel={cursorLabel} value={draft.cursorStyle ?? inherit}
        options={[defaults, ...cursorStyles.map((value) => ({ value, label: t(`settings.localTerminal.cursor.${value}`) }))]}
        onChange={(choice) => setDraft((previous) => ({
          ...previous, cursorStyle: cursorStyles.find((style) => style === choice),
        }))} />
    </div>
    <div className="remote-file-name-field">
      <span>{blinkLabel}</span>
      <AppSelect ariaLabel={blinkLabel} value={draft.cursorBlink === undefined ? inherit : String(draft.cursorBlink)}
        options={[defaults, { value: "true", label: t("terminal.display.on") }, { value: "false", label: t("terminal.display.off") }]}
        onChange={(choice) => setDraft((previous) => ({
          ...previous, cursorBlink: choice === inherit ? undefined : choice === "true",
        }))} />
    </div>
  </WorkflowDialog>;
}
