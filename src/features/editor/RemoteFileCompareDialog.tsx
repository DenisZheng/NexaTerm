import * as Dialog from "@radix-ui/react-dialog";
import { X } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import * as monaco from "monaco-editor";
import { useI18n } from "../../shared/i18n";
import { remoteFileLanguageForPath } from "./remoteFileLanguages";

export interface RemoteFileCompareRequest {
  path: string;
  connectionName: string;
  draft: string;
  readRemote: () => Promise<string>;
}

type ReadState = { kind: "loading" } | { kind: "error"; message: string } |
  { kind: "ready"; remote: string };

export function RemoteFileCompareDialog({ request, onClose, onReturnFocus, fontFamily, fontSize }: {
  request: RemoteFileCompareRequest;
  onClose: () => void;
  onReturnFocus: () => void;
  fontFamily: string;
  fontSize: number;
}) {
  const { t } = useI18n();
  const [state, setState] = useState<ReadState>({ kind: "loading" });
  const host = useRef<HTMLDivElement>(null);

  useEffect(() => {
    let current = true;
    void request.readRemote().then(
      (remote) => { if (current) setState({ kind: "ready", remote }); },
      (error: unknown) => {
        if (current) setState({ kind: "error", message: error instanceof Error ? error.message : String(error) });
      },
    );
    return () => { current = false; };
  }, [request]);

  useEffect(() => {
    if (!host.current || state.kind !== "ready") return;
    const language = remoteFileLanguageForPath(request.path);
    // Independent scratch models: no URI or callbacks shared with the writable editor.
    const original = monaco.editor.createModel(state.remote, language);
    const modified = monaco.editor.createModel(request.draft, language);
    const diff = monaco.editor.createDiffEditor(host.current, {
      automaticLayout: true,
      contextmenu: false,
      fontFamily,
      fontSize,
      minimap: { enabled: false },
      originalEditable: false,
      originalAriaLabel: t("files.editor.compareRemote"),
      modifiedAriaLabel: t("files.editor.compareDraft"),
      readOnly: true,
      renderSideBySide: true,
      scrollBeyondLastLine: false,
    });
    diff.setModel({ original, modified });
    return () => {
      diff.dispose();
      original.dispose();
      modified.dispose();
    };
  }, [fontFamily, fontSize, request, state, t]);

  return (
    <Dialog.Root open onOpenChange={(open) => { if (!open) onClose(); }}>
      <Dialog.Portal>
        <Dialog.Overlay className="dialog-backdrop" />
        <Dialog.Content className="remote-file-compare-dialog" onCloseAutoFocus={(event) => {
          event.preventDefault();
          onReturnFocus();
        }}>
          <header className="dialog-head">
            <div className="dialog-title-group">
              <Dialog.Title asChild><strong>{t("files.editor.compare")}</strong></Dialog.Title>
              <Dialog.Description className="dialog-subtitle">{request.connectionName} · {request.path}</Dialog.Description>
            </div>
            <Dialog.Close asChild>
              <button className="icon-button dialog-close-button" type="button" aria-label={t("files.editor.close")}>
                <X className="ui-icon" aria-hidden="true" />
              </button>
            </Dialog.Close>
          </header>
          {state.kind === "loading" ? (
            <p className="remote-file-compare-message" role="status">{t("files.editor.compareLoading")}</p>
          ) : state.kind === "error" ? (
            <p className="remote-file-compare-message" role="alert">{t("files.editor.compareFailed", { error: state.message })}</p>
          ) : (
            <>
              <div className="remote-file-compare-labels">
                <span>{t("files.editor.compareRemote")}</span>
                <span>{t("files.editor.compareDraft")}</span>
              </div>
              <div className="remote-file-compare-host" ref={host} />
            </>
          )}
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
