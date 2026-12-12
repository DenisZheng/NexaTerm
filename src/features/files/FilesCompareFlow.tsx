import * as Dialog from "@radix-ui/react-dialog";
import { X } from "lucide-react";
import { useState } from "react";
import { useI18n } from "../../shared/i18n";
import { RemoteFileCompareDialog, type RemoteFileCompareRequest } from "../editor/RemoteFileCompareDialog";
import { isAbsoluteComparisonPath, readLocalComparisonText } from "./remoteFileComparison";

export function FilesCompareFlow({ path, connectionName, readRemote, onClose, onReturnFocus }: {
  path: string;
  connectionName: string;
  readRemote: (path: string) => Promise<string>;
  onClose: () => void;
  onReturnFocus: () => void;
}) {
  const { t } = useI18n();
  const [source, setSource] = useState<"remote" | "local">("remote");
  const [remotePath, setRemotePath] = useState("");
  const [file, setFile] = useState<File>();
  const [comparison, setComparison] = useState<RemoteFileCompareRequest>();
  const allowed = source === "remote" ? isAbsoluteComparisonPath(remotePath) : Boolean(file);

  function compare() {
    if (!allowed) return;
    const other = source === "local" ? file : undefined;
    const otherPath = remotePath;
    const loadOther = async () => {
      if (!other) return readRemote(otherPath);
      try {
        return await readLocalComparisonText(other);
      } catch (error) {
        throw new Error(t(error instanceof Error && error.message === "size"
          ? "files.compare.localTooLarge" : "files.compare.localInvalid"));
      }
    };
    setComparison({
      path,
      connectionName,
      originalLabel: path,
      modifiedLabel: other ? t("files.compare.localLabel", { name: other.name }) : otherPath,
      load: async () => {
        // Validate local input first. Failing local decoding must not make a request to the server.
        if (other) {
          const modified = await loadOther();
          return { original: await readRemote(path), modified };
        }
        const [original, modified] = await Promise.all([readRemote(path), loadOther()]);
        return { original, modified };
      },
    });
  }

  if (comparison) return <RemoteFileCompareDialog request={comparison} onClose={onClose}
    onReturnFocus={onReturnFocus} fontSize={13} fontFamily="monospace" />;

  return (
    <Dialog.Root open onOpenChange={(open) => { if (!open) onClose(); }}>
      <Dialog.Portal>
        <Dialog.Overlay className="dialog-backdrop" />
        <Dialog.Content className="files-compare-chooser" onCloseAutoFocus={(event) => {
          event.preventDefault();
          onReturnFocus();
        }}>
          <header className="dialog-head">
            <div className="dialog-title-group">
              <Dialog.Title asChild><strong>{t("files.compare.choose")}</strong></Dialog.Title>
              <Dialog.Description className="dialog-subtitle">{connectionName} · {path}</Dialog.Description>
            </div>
            <Dialog.Close asChild><button className="icon-button dialog-close-button" type="button"
              aria-label={t("files.editor.close")}><X className="ui-icon" aria-hidden="true" /></button></Dialog.Close>
          </header>
          <form onSubmit={(event) => { event.preventDefault(); compare(); }}>
            <div className="files-compare-fields">
              <fieldset>
                <legend>{t("files.compare.source")}</legend>
                <label><input type="radio" name="comparison-source" checked={source === "remote"}
                  onChange={() => setSource("remote")} />{t("files.compare.sameServer")}</label>
                <label><input type="radio" name="comparison-source" checked={source === "local"}
                  onChange={() => setSource("local")} />{t("files.compare.local")}</label>
              </fieldset>
              {source === "remote" ? (
                <label className="files-compare-input">{t("files.compare.absolutePath")}
                  <input value={remotePath} onChange={(event) => setRemotePath(event.currentTarget.value)}
                    placeholder="/etc/example.conf" spellCheck={false} />
                </label>
              ) : (
                <label className="files-compare-input">{t("files.compare.chooseLocal")}
                  <input type="file" onChange={(event) => setFile(event.currentTarget.files?.[0])} />
                  {file ? <small>{file.name}</small> : null}
                </label>
              )}
            </div>
            <footer className="dialog-actions">
              <span>{t("files.compare.readOnlyHint")}</span>
              <button className="primary-button" type="submit" disabled={!allowed}>{t("files.compare.run")}</button>
            </footer>
          </form>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
