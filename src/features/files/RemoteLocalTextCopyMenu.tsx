import * as ContextMenu from "@radix-ui/react-context-menu";
import { ChevronRight, FileText } from "lucide-react";
import { useI18n } from "../../shared/i18n";
import type { LocalTextCopyApp } from "../../shared/tauri/commands";

const appChoices: LocalTextCopyApp[] = ["notepad", "associated", "choose"];

export function RemoteLocalTextCopyMenu({ busy, onSelect }: { busy: boolean; onSelect(app: LocalTextCopyApp): void }) {
  const { t } = useI18n();
  return <ContextMenu.Sub>
    <ContextMenu.SubTrigger className="context-menu-item" disabled={busy}>
      <FileText className="ui-icon" aria-hidden="true" />
      <span>{t("files.panel.action.openLocalTextCopy")}</span>
      <ChevronRight className="ui-icon" aria-hidden="true" />
    </ContextMenu.SubTrigger>
    <ContextMenu.Portal>
      <ContextMenu.SubContent className="context-menu-content">
        {appChoices.map((app) => (
          <ContextMenu.Item key={app} className="context-menu-item" disabled={busy} onSelect={() => onSelect(app)}>
            {t(`files.panel.localTextCopy.app.${app}`)}
          </ContextMenu.Item>
        ))}
      </ContextMenu.SubContent>
    </ContextMenu.Portal>
  </ContextMenu.Sub>;
}
