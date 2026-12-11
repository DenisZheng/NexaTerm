import { lazy, Suspense, useEffect, useRef, useState } from "react";
import { useI18n } from "../../shared/i18n";
import { remoteFileRead } from "../../shared/tauri/commands";
import type { ConnectionProfile } from "../connections/connectionTypes";
import { COMPARISON_TEXT_BYTES } from "./remoteFileComparison";

const FilesCompareFlow = lazy(() => import("./FilesCompareFlow").then((module) => ({ default: module.FilesCompareFlow })));

export function useFilesComparison(
  owner: string | null, connection: ConnectionProfile | null, returnFocus: (path: string) => void,
  formatError: (error: unknown) => string,
) {
  const { t } = useI18n();
  const ownerRef = useRef(owner);
  ownerRef.current = owner;
  const [selection, setSelection] = useState<{ path: string; owner: string } | null>(null);
  const currentRef = useRef<typeof selection>(null);

  useEffect(() => {
    if (selection && selection.owner !== owner) {
      currentRef.current = null;
      setSelection(null);
    }
  }, [owner, selection]);
  useEffect(() => () => { currentRef.current = null; }, []);

  function offer(path: string) {
    if (!owner) return;
    const target = { path, owner };
    currentRef.current = target;
    setSelection(target);
  }

  const dialog = selection && connection && selection.owner === owner ? (
    <Suspense fallback={<p className="file-panel-empty" role="status">{t("files.compare.loading")}</p>}>
      <FilesCompareFlow path={selection.path} connectionName={connection.name}
        readRemote={async (path) => {
          if (currentRef.current !== selection || ownerRef.current !== selection.owner) {
            throw new Error(t("files.compare.stale"));
          }
          try {
            const { content } = await remoteFileRead(connection.id, path);
            if (new TextEncoder().encode(content).length > COMPARISON_TEXT_BYTES) {
              throw new Error(t("files.compare.remoteTooLarge"));
            }
            return content;
          } catch (error) {
            throw new Error(formatError(error));
          }
        }}
        onClose={() => { currentRef.current = null; setSelection(null); }}
        onReturnFocus={() => {
          if (ownerRef.current === selection.owner) returnFocus(selection.path);
        }} />
    </Suspense>
  ) : null;

  return { dialog, offer };
}
