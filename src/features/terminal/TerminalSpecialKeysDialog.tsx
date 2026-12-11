import { useState } from "react";
import { useI18n } from "../../shared/i18n";
import { AppSelect } from "../../shared/ui/AppSelect";
import { WorkflowDialog } from "../../shared/ui/WorkflowDialog";

import type { SshSpecialKey } from "./terminalSpecialKeys";
const choices: SshSpecialKey[] = ["interrupt", "suspend", "eof"];

export function TerminalSpecialKeysDialog({ title, onSend, onClose, onReturnFocus }: {
  title: string;
  onSend(key: SshSpecialKey): void;
  onClose(): void;
  onReturnFocus(): void;
}) {
  const { t } = useI18n();
  const [key, setKey] = useState<SshSpecialKey | undefined>();
  const label = t("terminal.specialKeys.action");
  return <WorkflowDialog title={t("terminal.specialKeys.title")}
    description={t("terminal.specialKeys.scope", { title })} onClose={onClose} onReturnFocus={onReturnFocus}
    actions={<>
      <button type="button" onClick={onClose}>{t("common.cancel")}</button>
      <button type="button" className="primary-button" disabled={!key} onClick={() => {
        if (key) onSend(key);
      }}>{t("terminal.specialKeys.send")}</button>
    </>}>
    <div className="remote-file-name-field">
      <span>{label}</span>
      <AppSelect ariaLabel={label} value={key ?? ""} placeholder={t("terminal.specialKeys.choose")}
        options={choices.map((value) => ({ value, label: t(`terminal.specialKeys.${value}`) }))}
        onChange={(value) => setKey(choices.find((option) => option === value))} />
      {key && <p className="dialog-subtitle" role="status">{t(`terminal.specialKeys.${key}Detail`)}</p>}
    </div>
  </WorkflowDialog>;
}
