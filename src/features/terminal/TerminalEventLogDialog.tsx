import * as Dialog from "@radix-ui/react-dialog";
import { X } from "lucide-react";

import { useI18n } from "../../shared/i18n";
import type { TerminalLifecycleEvent } from "./terminalEventLog";

export function TerminalEventLogDialog({ entries, onClose, onReturnFocus }: {
  entries: readonly TerminalLifecycleEvent[];
  onClose: () => void;
  onReturnFocus: () => void;
}) {
  const { locale, t } = useI18n();
  const time = new Intl.DateTimeFormat(locale, { dateStyle: "medium", timeStyle: "medium" });
  return (
    <Dialog.Root open onOpenChange={(open) => { if (!open) onClose(); }}>
      <Dialog.Portal>
        <Dialog.Overlay className="dialog-backdrop" onPointerDown={(event) => event.stopPropagation()} />
        <Dialog.Content
          className="terminal-event-log-dialog"
          onPointerDown={(event) => event.stopPropagation()}
          onCloseAutoFocus={(event) => {
            event.preventDefault();
            onReturnFocus();
          }}
        >
          <header className="dialog-head">
            <div className="dialog-title-group">
              <Dialog.Title asChild><strong>{t("terminal.menu.eventLog")}</strong></Dialog.Title>
              <Dialog.Description className="dialog-subtitle">
                {t("terminal.eventLog.description")}
              </Dialog.Description>
            </div>
            <Dialog.Close asChild>
              <button className="icon-button dialog-close-button" type="button" aria-label={t("terminal.eventLog.close")}>
                <X className="ui-icon" aria-hidden="true" />
              </button>
            </Dialog.Close>
          </header>
          {entries.length > 0 ? (
            <ol className="terminal-event-log-list" tabIndex={0} aria-label={t("terminal.menu.eventLog")}>
              {entries.map((entry, index) => (
                <li key={`${entry.at}-${index}`}>
                  <time dateTime={new Date(entry.at).toISOString()}>{time.format(entry.at)}</time>
                  <span>{entry.exitCode === null
                    ? t(`terminal.eventLog.${entry.kind}`)
                    : t("terminal.eventLog.disconnectedWithCode", { code: entry.exitCode })}
                  </span>
                </li>
              ))}
            </ol>
          ) : (
            <p className="terminal-event-log-empty">{t("terminal.eventLog.empty")}</p>
          )}
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
