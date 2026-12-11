import {
  Activity,
  ArrowUp,
  Bot,
  Check,
  ChevronDown,
  ChevronUp,
  ChevronRight,
  Clipboard,
  Crosshair,
  Download,
  Eye,
  EyeOff,
  FileDiff,
  FilePlus,
  FileText,
  Folder,
  FolderPlus,
  Info,
  ListTree,
  Network,
  PanelRightClose,
  Pencil,
  RefreshCw,
  Trash2,
  Terminal,
  Upload,
  Wrench,
  X,
} from "lucide-react";
import * as ContextMenu from "@radix-ui/react-context-menu";
import {
  memo,
  startTransition,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type DragEvent,
  type FormEvent,
  type MouseEvent,
  type ReactNode,
} from "react";

import type { ConnectionProfile } from "../connections/connectionTypes";
import type { InsertTerminalPath } from "../terminal/terminalPathInsertion";
import { remoteFileList, remoteFileMetadata, type LocalTextCopyApp } from "../../shared/tauri/commands";
import { hasTauriRuntime } from "../../shared/tauri/runtime";
import { Tooltip } from "../../shared/ui/Tooltip";
import { useI18n, type Translate } from "../../shared/i18n";
import { RemoteFileIcon } from "./RemoteFileIcon";
import { RemoteFileInfoTooltip, type RemoteFileInfoState } from "./RemoteFileInfoTooltip";
import {
  isRemotePathStrictDescendant,
  normalizeRemotePath,
  remotePathAncestors,
  remotePathParent,
  shouldShowRemoteDirectoryEmptyRow,
  sortRemoteFileEntries,
} from "./remoteFilePaths";
import type { RemoteFileEntry, RemoteFileEntryMetadata } from "./remoteFileTypes";
import { useMiddlePathInsertion } from "./useMiddlePathInsertion";
import { RemoteLocalTextCopyMenu } from "./RemoteLocalTextCopyMenu";
import type { RemoteLocalTextCopyResult } from "./remoteFileLocalTextCopy";
import {
  canApplyRemoteFileDirectoryResponse,
  currentRemoteFileFollowPolicy,
  followStateAfterManualBrowse,
  remoteFileInstanceOwnerKey,
  shouldResetRemoteFileNavigation,
  type RemoteFileDirectoryRequestToken,
} from "./remoteFileInstanceState";
import {
  getWorkspaceRemoteFileNavigation,
  publishWorkspaceRemoteFileNavigation,
} from "../workspace/restore/remoteFileSnapshotBridge";

import { useFilesComparison } from "./useFilesComparison";

export type RemoteFileTool = "files" | "monitor" | "commands" | "tools" | "ai" | "tunnels";

export interface RemoteFileUploadItem {
  file: File;
  relativePath: string;
}

interface RemoteFilePanelProps {
  active: boolean;
  hideToolTabs?: boolean;
  activeTool: RemoteFileTool;
  availableTools?: RemoteFileTool[];
  connection: ConnectionProfile | null;
  locateRequest?: RemoteFileLocateRequest | null;
  refreshRequest?: RemoteFileRefreshRequest | null;
  resolveTerminalPath?: () => string | null;
  transferPanel?: ReactNode;
  nativeDropTargetPath?: string | null;
  monitorPanel?: ReactNode;
  aiPanel?: ReactNode;
  commandPanel?: ReactNode;
  tunnelPanel?: ReactNode;
  onCopyPath?: (path: string) => void;
  capturePathInsertion?: () => InsertTerminalPath | null;
  onCreateDirectory?: (parentPath: string) => void;
  onCreateFile?: (parentPath: string) => void;
  onDeleteEntries?: (entries: RemoteFileEntry[]) => void;
  onDeleteEntry?: (entry: RemoteFileEntry) => void;
  onDownloadEntries?: (entries: RemoteFileEntry[]) => void;
  onDownloadEntry?: (entry: RemoteFileEntry) => void;
  onOpenFile?: (entry: RemoteFileEntry) => void;
  onOpenLocalTextCopy?: (entry: RemoteFileEntry, app: LocalTextCopyApp) => Promise<RemoteLocalTextCopyResult>;
  onRenameEntry?: (entry: RemoteFileEntry) => void;
  onShowProperties?: (entry: RemoteFileEntry) => void;
  onToolChange?: (tool: RemoteFileTool) => void;
  onToggleRightPane?: () => void;
  onUploadDirectory?: (parentPath: string) => void;
  onUploadFile?: (parentPath: string) => void;
  onUploadItems?: (parentPath: string, items: RemoteFileUploadItem[]) => void;
  stateKey?: string;
  terminalPath?: string | null;
  toolsPanel?: ReactNode;
}

interface RemoteFileRefreshRequest {
  connectionId: string;
  id: number;
  path: string;
}

interface RemoteFileLocateRequest {
  connectionId: string;
  id: number;
  path: string;
}

interface FileSystemEntryLike {
  isDirectory: boolean;
  isFile: boolean;
  name: string;
}

interface FileSystemFileEntryLike extends FileSystemEntryLike {
  file: (success: (file: File) => void, error?: (error: DOMException) => void) => void;
}

interface FileSystemDirectoryReaderLike {
  readEntries: (
    success: (entries: FileSystemEntryLike[]) => void,
    error?: (error: DOMException) => void,
  ) => void;
}

interface FileSystemDirectoryEntryLike extends FileSystemEntryLike {
  createReader: () => FileSystemDirectoryReaderLike;
}

interface DataTransferItemWithEntry {
  webkitGetAsEntry?: () => FileSystemEntryLike | null;
}

interface RemoteFileVisibleRow {
  depth: number;
  entry: RemoteFileEntry;
}

interface RemoteFileInfoTarget {
  cacheKey: string;
  entry: RemoteFileEntry;
}

interface RemoteFileInfoCandidate extends RemoteFileInfoTarget {
  anchor: HTMLButtonElement;
  connectionId: string;
}

const previewDirectoryEntries: Record<string, RemoteFileEntry[]> = {
  "/": [
    { name: "logs", path: "/opt/app/logs", type: "directory" },
    { name: "config", path: "/opt/app/config", type: "directory" },
    { name: "app.log", path: "/opt/app/app.log", type: "file" },
    { name: "nginx.conf", path: "/opt/app/nginx.conf", type: "file" },
  ],
  "/opt/app/config": [
    { name: "app.conf", path: "/opt/app/config/app.conf", type: "file" },
    { name: "sites-enabled", path: "/opt/app/config/sites-enabled", type: "directory" },
  ],
  "/opt/app/config/sites-enabled": [
    { name: "default.conf", path: "/opt/app/config/sites-enabled/default.conf", type: "file" },
  ],
  "/opt/app/logs": [
    { name: "app.log", path: "/opt/app/logs/app.log", type: "file" },
    { name: "deploy.log", path: "/opt/app/logs/deploy.log", type: "file" },
  ],
};

const defaultRemotePath = "/";
const loadingIndicatorDelayMs = 180;
const remoteFileInfoDelayMs = 2000;
const remoteFileInfoTooltipId = "remote-file-info-tooltip";
const defaultRemoteFileTools: RemoteFileTool[] = ["files", "monitor", "commands", "tools", "tunnels", "ai"];

interface RemoteFilePanelStateSnapshot {
  activeDirectoryPath: string;
  currentPath: string;
  directoryEntries: Record<string, RemoteFileEntry[]>;
  expandedDirectories: Record<string, boolean>;
  locatedDirectoryPath: string | null;
  showHidden: boolean;
  followTerminalDirectory: boolean;
}

const remoteFilePanelStateCache = new Map<string, RemoteFilePanelStateSnapshot>();

function RemoteFilePanelComponent({
  active = true,
  hideToolTabs = false,
  activeTool,
  availableTools,
  connection,
  locateRequest,
  refreshRequest,
  resolveTerminalPath,
  transferPanel,
  nativeDropTargetPath = null,
  monitorPanel,
  aiPanel,
  commandPanel,
  tunnelPanel,
  onCopyPath,
  capturePathInsertion,
  onCreateDirectory,
  onCreateFile,
  onDeleteEntries,
  onDeleteEntry,
  onDownloadEntries,
  onDownloadEntry,
  onOpenFile,
  onOpenLocalTextCopy,
  onRenameEntry,
  onShowProperties,
  onToolChange,
  onToggleRightPane,
  onUploadDirectory,
  onUploadFile,
  onUploadItems,
  stateKey,
  terminalPath,
  toolsPanel,
}: RemoteFilePanelProps) {
  const { t } = useI18n();
  const connectionId = connection?.id || null;
  const terminalDirectory = terminalPath ? normalizeRemotePath(terminalPath) : null;
  const restoredNavigation = stateKey && !remoteFilePanelStateCache.has(stateKey)
    ? getWorkspaceRemoteFileNavigation(stateKey) : null;
  const restoredDirectoryRef = useRef(restoredNavigation?.path || null);
  const initialStateRef = useRef<RemoteFilePanelStateSnapshot | null>(
    stateKey
      ? remoteFilePanelStateCache.get(stateKey) ||
          (restoredNavigation
            ? {
                activeDirectoryPath: restoredNavigation.path,
                currentPath: defaultRemotePath,
                directoryEntries: {},
                expandedDirectories: {},
                followTerminalDirectory: restoredNavigation.followTerminalDirectory,
                locatedDirectoryPath: null,
                showHidden: false,
              }
            : null)
      : null,
  );
  const initialState = initialStateRef.current;
  const [currentPath, setCurrentPath] = useState(initialState?.currentPath || defaultRemotePath);
  const [activeDirectoryPath, setActiveDirectoryPath] = useState(
    initialState?.activeDirectoryPath || defaultRemotePath,
  );
  const [directoryEntries, setDirectoryEntries] = useState<Record<string, RemoteFileEntry[]>>(
    initialState?.directoryEntries || {},
  );
  const [expandedDirectories, setExpandedDirectories] = useState<Record<string, boolean>>(
    initialState?.expandedDirectories || {},
  );
  const [locatedDirectoryPath, setLocatedDirectoryPath] = useState<string | null>(
    initialState?.locatedDirectoryPath || null,
  );
  const [showHidden, setShowHidden] = useState(initialState?.showHidden || false);
  const [followTerminalDirectory, setFollowTerminalDirectory] = useState(
    initialState?.followTerminalDirectory ?? currentRemoteFileFollowPolicy.defaultEnabled,
  );
  const [uploadMenuOpen, setUploadMenuOpen] = useState(false);
  const [dropTargetPath, setDropTargetPath] = useState<string | null>(null);
  const [loadingPath, setLoadingPath] = useState<string | null>(null);
  const [visibleLoadingPath, setVisibleLoadingPath] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [pathInsertionError, setPathInsertionError] = useState<string | null>(null);
  const [localTextCopyPending, setLocalTextCopyPending] = useState(false);
  const [localTextCopyNotice, setLocalTextCopyNotice] = useState<{ text: string; error: boolean } | null>(null);
  const middlePath = useMiddlePathInsertion(active, capturePathInsertion, insertPath);
  const [pathInsertion, setPathInsertion] = useState<{ path: string; invoke: InsertTerminalPath } | null>(null);
  const [pendingRevealScrollPath, setPendingRevealScrollPath] = useState<string | null>(null);
  const [selectedEntriesByPath, setSelectedEntriesByPath] = useState<Record<string, RemoteFileEntry>>({});
  const [selectionAnchorPath, setSelectionAnchorPath] = useState<string | null>(null);
  const [remoteFileInfoTarget, setRemoteFileInfoTarget] = useState<RemoteFileInfoTarget | null>(null);
  const [remoteFileInfoState, setRemoteFileInfoState] = useState<RemoteFileInfoState | null>(null);
  const loadingIndicatorTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const remoteFileInfoTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const remoteFileInfoAnchorRef = useRef<HTMLElement | null>(null);
  const remoteFileInfoCandidateRef = useRef<RemoteFileInfoCandidate | null>(null);
  const remoteFileInfoVisibleKeyRef = useRef<string | null>(null);
  const remoteFileMetadataCacheRef = useRef(new Map<string, RemoteFileInfoState>());
  const remoteFileMetadataRequestRef = useRef(new Map<string, Promise<RemoteFileEntryMetadata>>());
  const remoteFileMetadataGenerationRef = useRef(new Map<string, number>());
  const fileListRef = useRef<HTMLDivElement | null>(null);
  const remoteFileRowRefs = useRef(new Map<string, HTMLButtonElement>());
  const connectionLoadScopeRef = useRef(0);
  const directoryLoadRequestRef = useRef(0);
  const ownerKey = remoteFileInstanceOwnerKey(stateKey, connectionId);
  const lastOwnerKeyRef = useRef(ownerKey);
  const directoryEntriesRef = useRef<Record<string, RemoteFileEntry[]>>(initialState?.directoryEntries || {});
  const lastConnectionIdRef = useRef(connectionId);
  const mountedRef = useRef(true);
  const visibleTools = availableTools?.length ? availableTools : defaultRemoteFileTools;
  const effectiveActiveTool = visibleTools.includes(activeTool) ? activeTool : visibleTools[0] || "commands";
  const compareScope = active && connectionId && stateKey && effectiveActiveTool === "files"
    ? JSON.stringify([connectionId, stateKey]) : null;
  const { dialog: comparisonDialog, offer: offerComparison } = useFilesComparison(
    compareScope, connection, (path) => remoteFileRowRefs.current.get(path)?.focus(), formatError,
  );
  const filePanelRenderKey = `${stateKey || connectionId || "preview"}:${effectiveActiveTool}:${currentPath}`;
  const [readyFilePanelRenderKey, setReadyFilePanelRenderKey] = useState("");
  const fileTreeReady = active && readyFilePanelRenderKey === filePanelRenderKey;

  const entries = useMemo(
    () => (fileTreeReady ? visibleEntries(directoryEntries[currentPath] || [], showHidden) : []),
    [currentPath, directoryEntries, fileTreeReady, showHidden],
  );
  const hasExpandedDirectories = useMemo(
    () => fileTreeReady && Object.values(expandedDirectories).some(Boolean),
    [expandedDirectories, fileTreeReady],
  );
  const visibleRows = useMemo(
    () => (fileTreeReady ? flattenVisibleRows(entries, directoryEntries, expandedDirectories, showHidden, 0) : []),
    [directoryEntries, entries, expandedDirectories, fileTreeReady, showHidden],
  );
  const selectedEntries = useMemo(
    () => (fileTreeReady ? selectedEntriesInVisibleOrder(selectedEntriesByPath, visibleRows) : []),
    [fileTreeReady, selectedEntriesByPath, visibleRows],
  );

  useEffect(() => {
    const nextConnectionId = connectionId;
    const previousOwnerKey = lastOwnerKeyRef.current;
    const ownerChanged = shouldResetRemoteFileNavigation(previousOwnerKey, ownerKey);
    const connectionChanged = lastConnectionIdRef.current !== nextConnectionId;
    if (!ownerChanged && !connectionChanged) {
      return;
    }

    lastOwnerKeyRef.current = ownerKey;
    lastConnectionIdRef.current = nextConnectionId;
    connectionLoadScopeRef.current += 1;
    directoryLoadRequestRef.current += 1;
    setLoadingPath(null);
    setVisibleLoadingPath(null);
    setError(null);
    clearLoadingIndicatorTimer();
    closeRemoteFileInfo();
    remoteFileMetadataCacheRef.current.clear();
    remoteFileMetadataRequestRef.current.clear();
    remoteFileMetadataGenerationRef.current.clear();

    if (!ownerChanged) {
      return;
    }

    directoryEntriesRef.current = {};
    setDirectoryEntries({});
    setExpandedDirectories({});
    setLocatedDirectoryPath(null);
    setUploadMenuOpen(false);
    setDropTargetPath(null);
    clearSelection();
    setCurrentPath(defaultRemotePath);
    setActiveDirectoryPath(defaultRemotePath);
    setPendingRevealScrollPath(null);
    setFollowTerminalDirectory(currentRemoteFileFollowPolicy.defaultEnabled);
  }, [connectionId, ownerKey]);

  useLayoutEffect(() => {
    if (!stateKey) {
      return;
    }
    remoteFilePanelStateCache.set(stateKey, {
      activeDirectoryPath,
      currentPath,
      directoryEntries,
      expandedDirectories,
      locatedDirectoryPath,
      showHidden,
      followTerminalDirectory,
    });
    publishWorkspaceRemoteFileNavigation(stateKey, activeDirectoryPath, followTerminalDirectory);
  }, [
    activeDirectoryPath,
    currentPath,
    directoryEntries,
    expandedDirectories,
    locatedDirectoryPath,
    showHidden,
    followTerminalDirectory,
    stateKey,
  ]);

  useLayoutEffect(() => {
    if (active && effectiveActiveTool === "files" && connectionId) {
      return;
    }
    setReadyFilePanelRenderKey("");
    closeRemoteFileInfo();
  }, [active, connectionId, effectiveActiveTool]);

  useEffect(() => {
    if (!active || effectiveActiveTool !== "files" || !connectionId) {
      return;
    }
    const frameId = requestAnimationFrame(() => {
      if (mountedRef.current) {
        startTransition(() => {
          setReadyFilePanelRenderKey(filePanelRenderKey);
        });
      }
    });
    return () => cancelAnimationFrame(frameId);
  }, [active, connectionId, effectiveActiveTool, filePanelRenderKey]);

  useLayoutEffect(() => {
    if (!fileTreeReady || !pendingRevealScrollPath) {
      return;
    }

    const targetPath = pendingRevealScrollPath;
    if (targetPath === defaultRemotePath) {
      fileListRef.current?.scrollTo({ top: 0, left: 0, behavior: "smooth" });
      setPendingRevealScrollPath(null);
      return;
    }

    const targetRow = remoteFileRowRefs.current.get(targetPath);
    if (!targetRow) {
      return;
    }

    const frameId = requestAnimationFrame(() => {
      targetRow.scrollIntoView({ block: "center", inline: "nearest", behavior: "smooth" });
      setPendingRevealScrollPath(null);
    });
    return () => cancelAnimationFrame(frameId);
  }, [fileTreeReady, pendingRevealScrollPath, visibleRows]);

  useEffect(() => {
    // 隐藏的常驻面板不发起远程请求；切回后复用已缓存的路径和展开状态。
    if (!active || !connectionId) {
      return;
    }
    const restoredDirectory = restoredDirectoryRef.current;
    if (restoredDirectory) {
      restoredDirectoryRef.current = null;
      revealDirectoryPath(restoredDirectory, false);
      return;
    }
    void loadDirectory(currentPath);
  }, [active, connectionId, currentPath]);

  useEffect(() => {
    if (!active) {
      return;
    }
    if (!refreshRequest || !connection || refreshRequest.connectionId !== connection.id) {
      return;
    }
    void loadDirectory(refreshRequest.path, true);
  }, [active, connectionId, refreshRequest?.connectionId, refreshRequest?.id, refreshRequest?.path]);

  useEffect(() => {
    if (!active || effectiveActiveTool !== "files") {
      return;
    }
    if (!locateRequest || !connection || locateRequest.connectionId !== connection.id) {
      return;
    }

    const path = normalizeRemotePath(locateRequest.path);
    navigateToPath(path);
  }, [active, connectionId, effectiveActiveTool, locateRequest?.connectionId, locateRequest?.id, locateRequest?.path]);

  useEffect(() => {
    if (
      !active ||
      effectiveActiveTool !== "files" ||
      !connection ||
      !followTerminalDirectory ||
      !terminalDirectory ||
      locatedDirectoryPath === terminalDirectory
    ) {
      return;
    }
    revealDirectoryPath(terminalDirectory, true);
  }, [
    active,
    connectionId,
    effectiveActiveTool,
    followTerminalDirectory,
    terminalDirectory,
  ]);

  useEffect(
    () => () => {
      mountedRef.current = false;
      connectionLoadScopeRef.current += 1;
      directoryLoadRequestRef.current += 1;
      clearLoadingIndicatorTimer();
      clearRemoteFileInfoTimer();
    },
    [],
  );

  const isCurrentPathLoading = loadingPath === currentPath;
  const showCurrentPathLoading = visibleLoadingPath === currentPath;
  const disabled = !connection;
  const effectiveDropTargetPath = dropTargetPath || nativeDropTargetPath;

  if (!active) {
    return (
      <aside
        className={`tool-pane ${hideToolTabs ? "remote-files-view " : ""}is-hidden`}
        aria-label={hideToolTabs ? t("rightPanel.filesAria") : t("rightPanel.aria")}
        aria-hidden="true"
        data-remote-file-panel-placeholder="true"
      />
    );
  }

  return (
    <aside className={`tool-pane ${hideToolTabs ? "remote-files-view " : ""}${active ? "" : "is-hidden"}`} aria-label={hideToolTabs ? t("rightPanel.filesAria") : t("rightPanel.aria")} aria-hidden={!active}>
      {hideToolTabs ? null : (
        <FilePanelTabs
          activeTool={effectiveActiveTool}
          availableTools={visibleTools}
          onToolChange={onToolChange}
          onToggleRightPane={onToggleRightPane}
        />
      )}
      <div className="tool-panel-slot" hidden={effectiveActiveTool !== "tools"}>
        {toolsPanel || <p className="file-panel-empty">{t("rightPanel.empty.tools")}</p>}
      </div>
      <div className="tool-panel-slot" hidden={effectiveActiveTool !== "tunnels"}>
        {tunnelPanel || <p className="file-panel-empty">{t("rightPanel.empty.tunnels")}</p>}
      </div>
      <div className="tool-panel-slot" hidden={effectiveActiveTool !== "ai"}>
        {aiPanel || <p className="file-panel-empty">{t("rightPanel.loading.ai")}</p>}
      </div>
      {effectiveActiveTool === "monitor" ? (
        <div className="monitor-tool-body">
          {monitorPanel || <p className="file-panel-empty">{t("rightPanel.empty.monitor")}</p>}
        </div>
      ) : effectiveActiveTool === "commands" ? (
        commandPanel || <p className="file-panel-empty">{t("rightPanel.empty.commands")}</p>
      ) : effectiveActiveTool === "files" ? (
        <>
          <FilePanelShell
            disabled={disabled}
            hasExpandedDirectories={hasExpandedDirectories}
            loading={Boolean(visibleLoadingPath)}
            path={activeDirectoryPath}
            showHidden={showHidden}
            terminalPath={terminalDirectory}
            locatedDirectoryPath={locatedDirectoryPath}
            followTerminalDirectory={followTerminalDirectory}
            canLocateTerminalDirectory={Boolean(terminalDirectory || resolveTerminalPath)}
            uploadMenuOpen={uploadMenuOpen}
            onLocateTerminalDirectory={revealTerminalDirectory}
            onPathSubmit={navigateToPath}
            onRefresh={() => void loadDirectory(activeDirectoryPath, true)}
            onCollapseExpandedDirectories={collapseExpandedDirectories}
            onToggleHidden={() => setShowHidden((value) => !value)}
            onToggleFollowTerminalDirectory={() => setFollowTerminalDirectory((value) => !value)}
            onToggleUploadMenu={() => setUploadMenuOpen((open) => !open)}
            onCreateDirectory={connection ? onCreateDirectory : undefined}
            onCreateFile={connection ? onCreateFile : undefined}
            onCopyCurrentPath={connection ? () => onCopyPath?.(activeDirectoryPath) : undefined}
            onUploadDirectory={connection ? onUploadDirectory : undefined}
            onUploadFile={connection ? onUploadFile : undefined}
          >
            {!connection ? (
              <p className="file-panel-empty">{t("rightPanel.empty.files")}</p>
            ) : (
              <>
                {error ? <p className="file-panel-error">{error}</p> : null}
                {pathInsertionError ? <p className="file-panel-error" role="alert">{pathInsertionError}</p> : null}
                {localTextCopyPending ? <p className="remote-file-empty-row" role="status">{t("files.panel.localTextCopy.pending")}</p> : null}
                {localTextCopyNotice ? <p className={localTextCopyNotice.error ? "file-panel-error" : "remote-file-empty-row"} role={localTextCopyNotice.error ? "alert" : "status"}>{localTextCopyNotice.text}</p> : null}
                <div className="file-list-viewport">
                  {!fileTreeReady ? (
                    <div
                      className={`file-list ${effectiveDropTargetPath === activeDirectoryPath ? "is-drop-target" : ""}`}
                      data-remote-file-drop-target={activeDirectoryPath}
                    >
                      <section className="remote-file-tree" aria-label={t("rightPanel.treeAria")}>
                        <p className="file-panel-empty">{t("rightPanel.restoring")}</p>
                      </section>
                    </div>
                  ) : (
                    <ContextMenu.Root>
                      <ContextMenu.Trigger asChild>
                        <div
                          ref={fileListRef}
                          className={`file-list ${effectiveDropTargetPath === activeDirectoryPath ? "is-drop-target" : ""}`}
                          data-remote-file-drop-target={activeDirectoryPath}
                          onDragEnter={(event) => handleLocalDragEnter(event, activeDirectoryPath)}
                          onDragLeave={(event) => handleLocalDragLeave(event, activeDirectoryPath)}
                          onDragOver={(event) => handleLocalDragOver(event, activeDirectoryPath)}
                          onDrop={(event) => handleDropUpload(event, activeDirectoryPath)}
                        >
                          <section className="remote-file-tree" aria-label={t("rightPanel.treeAria")}>
                            {entries.length ? (
                              renderRows(entries, 0)
                            ) : showCurrentPathLoading ? (
                              <p className="file-panel-empty">{t("rightPanel.reading")}</p>
                            ) : isCurrentPathLoading ? null : (
                              <p className="file-panel-empty">{t("rightPanel.emptyDirectory")}</p>
                            )}
                          </section>
                        </div>
                      </ContextMenu.Trigger>
                      <ContextMenu.Portal>
                        <ContextMenu.Content className="context-menu-content">
                          {renderBlankMenu()}
                        </ContextMenu.Content>
                      </ContextMenu.Portal>
                    </ContextMenu.Root>
                  )}
                  {effectiveDropTargetPath ? (
                    <div className="file-drop-hint" role="status" title={effectiveDropTargetPath}>
                      <Upload className="ui-icon" aria-hidden="true" />
                      <span>{t("files.panel.dropHint", { path: effectiveDropTargetPath })}</span>
                    </div>
                  ) : null}
                </div>
              </>
            )}
            {transferPanel ? <div className="file-transfer-dock-wrap">{transferPanel}</div> : null}
          </FilePanelShell>
          {comparisonDialog}
          <RemoteFileInfoTooltip
            anchorRef={remoteFileInfoAnchorRef}
            entry={remoteFileInfoTarget?.entry || null}
            id={remoteFileInfoTooltipId}
            open={Boolean(remoteFileInfoTarget)}
            state={remoteFileInfoState}
            onOpenChange={(open) => {
              if (!open) {
                closeRemoteFileInfo();
              }
            }}
          />
        </>
      ) : null}
    </aside>
  );

  function currentDirectoryEntry(): RemoteFileEntry {
    return {
      name: remotePathName(activeDirectoryPath),
      path: activeDirectoryPath,
      type: "directory",
    };
  }

  function clearRemoteFileInfoTimer() {
    if (remoteFileInfoTimerRef.current) {
      clearTimeout(remoteFileInfoTimerRef.current);
      remoteFileInfoTimerRef.current = null;
    }
  }

  function closeRemoteFileInfo() {
    clearRemoteFileInfoTimer();
    remoteFileInfoCandidateRef.current = null;
    remoteFileInfoVisibleKeyRef.current = null;
    remoteFileInfoAnchorRef.current = null;
    setRemoteFileInfoTarget(null);
    setRemoteFileInfoState(null);
  }

  function scheduleRemoteFileInfo(entry: RemoteFileEntry, anchor: HTMLButtonElement) {
    if (!connection) {
      return;
    }
    clearRemoteFileInfoTimer();
    const normalizedEntry = { ...entry, path: normalizeRemotePath(entry.path) };
    const candidate: RemoteFileInfoCandidate = {
      anchor,
      cacheKey: remoteFileInfoCacheKey(connection.id, normalizedEntry.path),
      connectionId: connection.id,
      entry: normalizedEntry,
    };
    remoteFileInfoCandidateRef.current = candidate;
    remoteFileInfoTimerRef.current = setTimeout(() => {
      remoteFileInfoTimerRef.current = null;
      if (remoteFileInfoCandidateRef.current !== candidate || connectionId !== candidate.connectionId) {
        return;
      }
      remoteFileInfoAnchorRef.current = candidate.anchor;
      remoteFileInfoVisibleKeyRef.current = candidate.cacheKey;
      setRemoteFileInfoTarget({ cacheKey: candidate.cacheKey, entry: candidate.entry });
      const cached = remoteFileMetadataCacheRef.current.get(candidate.cacheKey);
      setRemoteFileInfoState(cached || { status: "loading" });
      if (!cached) {
        beginRemoteFileInfoLoad(candidate);
      }
    }, remoteFileInfoDelayMs);
  }

  function beginRemoteFileInfoLoad(candidate: RemoteFileInfoCandidate) {
    if (remoteFileMetadataRequestRef.current.has(candidate.cacheKey)) {
      return;
    }
    const requestScope = connectionLoadScopeRef.current;
    const requestGeneration = remoteFileMetadataGenerationRef.current.get(candidate.cacheKey) || 0;
    const request = hasTauriRuntime()
      ? remoteFileMetadata(candidate.connectionId, candidate.entry.path)
      : Promise.resolve(previewRemoteFileInfoMetadata(candidate.entry));
    remoteFileMetadataRequestRef.current.set(candidate.cacheKey, request);
    void request
      .then((metadata) => {
        if (
          connectionLoadScopeRef.current !== requestScope ||
          (remoteFileMetadataGenerationRef.current.get(candidate.cacheKey) || 0) !== requestGeneration
        ) {
          return;
        }
        const nextState: RemoteFileInfoState = { metadata, status: "ready" };
        remoteFileMetadataCacheRef.current.set(candidate.cacheKey, nextState);
        if (remoteFileInfoVisibleKeyRef.current === candidate.cacheKey) {
          setRemoteFileInfoState(nextState);
        }
      })
      .catch(() => {
        if (
          connectionLoadScopeRef.current !== requestScope ||
          (remoteFileMetadataGenerationRef.current.get(candidate.cacheKey) || 0) !== requestGeneration
        ) {
          return;
        }
        const nextState: RemoteFileInfoState = {
          error: t("files.panel.error.metadata"),
          status: "error",
        };
        remoteFileMetadataCacheRef.current.set(candidate.cacheKey, nextState);
        if (remoteFileInfoVisibleKeyRef.current === candidate.cacheKey) {
          setRemoteFileInfoState(nextState);
        }
      })
      .finally(() => {
        if (remoteFileMetadataRequestRef.current.get(candidate.cacheKey) === request) {
          remoteFileMetadataRequestRef.current.delete(candidate.cacheKey);
        }
      });
  }

  function invalidateRemoteFileMetadataCache(path: string) {
    if (!connectionId) {
      return;
    }
    const normalizedPath = normalizeRemotePath(path);
    const cachePrefix = `${connectionId}\0`;
    const affectedKeys = new Set([
      ...remoteFileMetadataCacheRef.current.keys(),
      ...remoteFileMetadataRequestRef.current.keys(),
    ]);
    for (const cacheKey of affectedKeys) {
      if (!cacheKey.startsWith(cachePrefix)) {
        continue;
      }
      const cachedPath = cacheKey.slice(cachePrefix.length);
      if (cachedPath === normalizedPath || isRemotePathStrictDescendant(cachedPath, normalizedPath)) {
        remoteFileMetadataGenerationRef.current.set(
          cacheKey,
          (remoteFileMetadataGenerationRef.current.get(cacheKey) || 0) + 1,
        );
        remoteFileMetadataCacheRef.current.delete(cacheKey);
        remoteFileMetadataRequestRef.current.delete(cacheKey);
      }
    }
    const pendingPath = remoteFileInfoCandidateRef.current?.entry.path;
    const visiblePath = remoteFileInfoTarget?.entry.path;
    if ([pendingPath, visiblePath].some(
      (targetPath) => targetPath === normalizedPath || isRemotePathStrictDescendant(targetPath, normalizedPath),
    )) {
      closeRemoteFileInfo();
    }
  }

  function navigateToPath(path: string) {
    const normalizedPath = normalizeRemotePath(path);
    setFollowTerminalDirectory((enabled) =>
      followStateAfterManualBrowse(enabled, currentRemoteFileFollowPolicy),
    );
    revealDirectoryPath(normalizedPath, false);
  }

  function revealTerminalDirectory() {
    const resolvedTerminalDirectory = resolveTerminalPath?.() || terminalDirectory;
    if (!resolvedTerminalDirectory) {
      return;
    }

    revealDirectoryPath(resolvedTerminalDirectory, true);
  }

  function revealDirectoryPath(path: string, markLocated: boolean) {
    const normalizedPath = normalizeRemotePath(path);
    const ancestorPaths = remotePathAncestors(normalizedPath);
    const expandablePaths = [...ancestorPaths, normalizedPath].filter(
      (path) => path !== defaultRemotePath && isRemotePathStrictDescendant(path, defaultRemotePath),
    );

    setCurrentPath(defaultRemotePath);
    setActiveDirectoryPath(normalizedPath);
    setLocatedDirectoryPath(markLocated ? normalizedPath : null);
    setPendingRevealScrollPath(normalizedPath);
    clearSelection();
    setUploadMenuOpen(false);
    setExpandedDirectories((current) => {
      const next = { ...current };
      for (const path of expandablePaths) {
        next[path] = true;
      }
      return next;
    });

    void loadRevealPath([defaultRemotePath, ...expandablePaths]);
  }

  function collapseExpandedDirectories() {
    if (hasExpandedDirectories) {
      setPendingRevealScrollPath(null);
      setExpandedDirectories({});
      setActiveDirectoryPath(currentPath);
    }
  }

  async function loadDirectory(path: string, force = false) {
    const normalizedPath = normalizeRemotePath(path);
    if (!connection) {
      return;
    }
    if (force) {
      invalidateRemoteFileMetadataCache(normalizedPath);
    }
    if (!force && directoryEntriesRef.current[normalizedPath]) {
      setError(null);
      return;
    }

    const requestLoadScope = connectionLoadScopeRef.current;
    const requestId = directoryLoadRequestRef.current + 1;
    directoryLoadRequestRef.current = requestId;
    const requestToken: RemoteFileDirectoryRequestToken = {
      connectionId: connection.id,
      ownerKey,
      requestId,
      scope: requestLoadScope,
    };
    clearLoadingIndicatorTimer();
    setLoadingPath(normalizedPath);
    setVisibleLoadingPath(null);
    setError(null);
    loadingIndicatorTimerRef.current = setTimeout(() => {
      if (!canApplyDirectoryResponse(requestToken, true)) {
        return;
      }
      setVisibleLoadingPath((current) => current ?? normalizedPath);
    }, loadingIndicatorDelayMs);

    try {
      const nextEntries = hasTauriRuntime()
        ? await remoteFileList(connection.id, normalizedPath)
        : previewEntriesForPath(normalizedPath);

      if (!canApplyDirectoryResponse(requestToken, false)) {
        return;
      }

      setDirectoryEntries((current) => {
        const next = {
          ...current,
          [normalizedPath]: sortRemoteFileEntries(nextEntries),
        };
        directoryEntriesRef.current = next;
        return next;
      });
      if (canApplyDirectoryResponse(requestToken, true)) {
        setError(null);
      }
    } catch (error) {
      if (!canApplyDirectoryResponse(requestToken, true)) {
        return;
      }
      setError(formatError(error));
    } finally {
      if (!isLatestDirectoryLoadRequest(requestLoadScope, requestId)) {
        return;
      }
      clearLoadingIndicatorTimer();
      setLoadingPath((path) => (path === normalizedPath ? null : path));
      setVisibleLoadingPath((path) => (path === normalizedPath ? null : path));
    }
  }

  function isLatestDirectoryLoadRequest(scope: number, requestId: number) {
    return canApplyRemoteFileDirectoryResponse(
      {
        connectionId: connectionId || "",
        ownerKey,
        requestId,
        scope,
      },
      {
        connectionId,
        mounted: mountedRef.current,
        ownerKey,
        requestId: directoryLoadRequestRef.current,
        scope: connectionLoadScopeRef.current,
      },
      true,
    );
  }

  function canApplyDirectoryResponse(
    request: RemoteFileDirectoryRequestToken,
    latestOnly: boolean,
  ) {
    return canApplyRemoteFileDirectoryResponse(
      request,
      {
        connectionId,
        mounted: mountedRef.current,
        ownerKey,
        requestId: directoryLoadRequestRef.current,
        scope: connectionLoadScopeRef.current,
      },
      latestOnly,
    );
  }

  async function loadRevealPath(paths: string[]) {
    for (const path of paths) {
      await loadDirectory(path);
    }
  }

  function toggleDirectory(entry: RemoteFileEntry) {
    setPendingRevealScrollPath(null);
    setActiveDirectoryPath(entry.path);
    setLocatedDirectoryPath(null);
    setExpandedDirectories((current) => ({
      ...current,
      [entry.path]: !current[entry.path],
    }));
    if (!expandedDirectories[entry.path]) {
      void loadDirectory(entry.path);
    }
  }

  function clearSelection() {
    setSelectedEntriesByPath({});
    setSelectionAnchorPath(null);
  }

  function selectSingleEntry(entry: RemoteFileEntry) {
    const path = normalizeRemotePath(entry.path);
    setSelectedEntriesByPath({ [path]: { ...entry, path } });
    setSelectionAnchorPath(path);
  }

  function toggleEntrySelection(entry: RemoteFileEntry) {
    const path = normalizeRemotePath(entry.path);
    setSelectedEntriesByPath((current) => {
      const next = { ...current };
      if (next[path]) {
        delete next[path];
      } else {
        next[path] = { ...entry, path };
      }
      return next;
    });
    setSelectionAnchorPath(path);
  }

  function selectEntryRange(entry: RemoteFileEntry, append: boolean) {
    const path = normalizeRemotePath(entry.path);
    const anchorPath = selectionAnchorPath || path;
    const anchorIndex = visibleRows.findIndex((row) => normalizeRemotePath(row.entry.path) === anchorPath);
    const targetIndex = visibleRows.findIndex((row) => normalizeRemotePath(row.entry.path) === path);
    if (anchorIndex < 0 || targetIndex < 0) {
      selectSingleEntry(entry);
      return;
    }

    const start = Math.min(anchorIndex, targetIndex);
    const end = Math.max(anchorIndex, targetIndex);
    setSelectedEntriesByPath((current) => {
      const next = append ? { ...current } : {};
      for (const row of visibleRows.slice(start, end + 1)) {
        const rowPath = normalizeRemotePath(row.entry.path);
        next[rowPath] = { ...row.entry, path: rowPath };
      }
      return next;
    });
    setSelectionAnchorPath(path);
  }

  function handleEntryClick(
    event: MouseEvent<HTMLButtonElement>,
    entry: RemoteFileEntry,
    isDirectory: boolean,
  ) {
    if (event.shiftKey) {
      event.preventDefault();
      selectEntryRange(entry, event.ctrlKey || event.metaKey);
      return;
    }

    if (event.ctrlKey || event.metaKey) {
      event.preventDefault();
      toggleEntrySelection(entry);
      return;
    }

    if (isDirectory) {
      toggleDirectory(entry);
      return;
    }

    selectSingleEntry(entry);
  }

  function handleEntryContextMenu(entry: RemoteFileEntry) {
    const path = normalizeRemotePath(entry.path);
    if (!selectedEntriesByPath[path]) {
      selectSingleEntry(entry);
    }
  }

  function isEntrySelected(entry: RemoteFileEntry) {
    return Boolean(selectedEntriesByPath[normalizeRemotePath(entry.path)]);
  }

  function selectionMenuEntries(entry: RemoteFileEntry) {
    if (!isEntrySelected(entry)) {
      return [];
    }
    return selectedEntries.length > 1 ? selectedEntries : [];
  }

  function renderRows(rows: RemoteFileEntry[], depth: number): ReactNode[] {
    return rows.flatMap((entry) => {
      const isDirectory = entry.type === "directory";
      const expanded = Boolean(expandedDirectories[entry.path]);
      const isActiveDirectory = isDirectory && entry.path === activeDirectoryPath;
      const isLocatedDirectory = entry.path === locatedDirectoryPath;
      const isSelected = isEntrySelected(entry);
      const row = (
        <ContextMenu.Root key={entry.path} onOpenChange={(open) => captureEntryPathInsertion(open, entry.path)}>
          <ContextMenu.Trigger asChild>
            <button
              className={`remote-file-row ${isSelected ? "is-selected" : ""} ${
                isActiveDirectory ? "is-active-directory" : ""
              } ${
                isLocatedDirectory ? "is-located" : ""
              } ${
                effectiveDropTargetPath === entry.path ? "is-drop-target" : ""
              }`}
              data-remote-file-drop-target={isDirectory ? entry.path : undefined}
              draggable
              ref={(element) => {
                if (element) {
                  remoteFileRowRefs.current.set(entry.path, element);
                } else {
                  remoteFileRowRefs.current.delete(entry.path);
                }
              }}
              style={{
                paddingLeft: `${8 + depth * 16}px`,
                ...(isLocatedDirectory ? { background: "var(--mx-active)", color: "var(--mx-text)" } : {}),
              }}
              type="button"
              aria-describedby={remoteFileInfoTarget?.cacheKey === remoteFileInfoCacheKey(connectionId, entry.path)
                ? remoteFileInfoTooltipId
                : undefined}
              aria-pressed={isSelected}
              aria-current={isLocatedDirectory ? "location" : isActiveDirectory ? "page" : undefined}
              onClick={(event) => handleEntryClick(event, entry, isDirectory)}
              onMouseDown={(event) => middlePath.begin(event, entry.path)}
              onAuxClick={(event) => middlePath.finish(event, entry.path)}
              onBlur={(event) => {
                if (!event.currentTarget.matches(":hover")) {
                  closeRemoteFileInfo();
                }
              }}
              onContextMenu={() => {
                closeRemoteFileInfo();
                handleEntryContextMenu(entry);
              }}
              onDoubleClick={() => {
                if (!isDirectory) {
                  onOpenFile?.(entry);
                }
              }}
              onDragEnd={() => {
                onDownloadEntry?.(entry);
              }}
              onDragEnter={(event) => {
                if (isDirectory) {
                  handleLocalDragEnter(event, entry.path);
                }
              }}
              onDragLeave={(event) => {
                if (isDirectory) {
                  handleLocalDragLeave(event, entry.path);
                }
              }}
              onDragOver={(event) => {
                if (isDirectory) {
                  handleLocalDragOver(event, entry.path);
                }
              }}
              onDragStart={(event) => handleRemoteDragStart(event, entry)}
              onFocus={(event) => scheduleRemoteFileInfo(entry, event.currentTarget)}
              onMouseEnter={(event) => scheduleRemoteFileInfo(entry, event.currentTarget)}
              onMouseLeave={(event) => {
                if (document.activeElement !== event.currentTarget) {
                  closeRemoteFileInfo();
                }
              }}
              onDrop={(event) => {
                if (isDirectory) {
                  handleDropUpload(event, entry.path);
                }
              }}
            >
              {isDirectory ? (
                expanded ? <ChevronDown className="ui-icon" aria-hidden="true" /> : <ChevronRight className="ui-icon" aria-hidden="true" />
              ) : (
                <span className="remote-file-spacer" />
              )}
              <RemoteFileIcon entry={entry} expanded={expanded} />
              <span className="remote-file-name">{entry.name}</span>
              {visibleLoadingPath === entry.path ? <RefreshCw className="ui-icon spin" aria-hidden="true" /> : null}
            </button>
          </ContextMenu.Trigger>
          <ContextMenu.Portal>
            <ContextMenu.Content className="context-menu-content">
              {isDirectory ? renderDirectoryMenu(entry) : renderFileMenu(entry)}
            </ContextMenu.Content>
          </ContextMenu.Portal>
        </ContextMenu.Root>
      );

      if (!isDirectory || !expanded) {
        return [row];
      }

      const loaded = Object.prototype.hasOwnProperty.call(directoryEntries, entry.path);
      const loading = visibleLoadingPath === entry.path;
      const children = visibleEntries(directoryEntries[entry.path] || [], showHidden);
      return [
        row,
        ...(children.length
          ? renderRows(children, depth + 1)
          : shouldShowRemoteDirectoryEmptyRow({
                childCount: children.length,
                loaded,
                loading,
              })
            ? [
              <div className="remote-file-empty-row" key={`${entry.path}:empty`} style={{ paddingLeft: `${38 + depth * 16}px` }}>
                {t("files.panel.emptyFolder")}
              </div>,
              ]
            : []),
      ];
    });
  }

  function insertPath(invoke: InsertTerminalPath, path: string) {
    void invoke(path).then((result) => {
      setPathInsertionError(result === "inserted" ? null : t(`files.panel.pathInsertion.${result}`));
    });
  }

  function captureEntryPathInsertion(open: boolean, path: string) {
    const invoke = open ? capturePathInsertion?.() : null;
    setPathInsertion(invoke ? { path, invoke } : null);
  }

  function renderPathInsertionMenuItem(path: string) {
    if (!capturePathInsertion) return null;
    const invoke = pathInsertion?.path === path ? pathInsertion.invoke : null;
    return (
      <ContextMenu.Item className="context-menu-item" disabled={!invoke} onSelect={() => { if (invoke) insertPath(invoke, path); }}>
        <Terminal className="ui-icon" aria-hidden="true" />
        {t("files.panel.action.insertPathIntoTerminal")}
      </ContextMenu.Item>
    );
  }

  async function openLocalTextCopy(entry: RemoteFileEntry, app: LocalTextCopyApp) {
    if (!onOpenLocalTextCopy || localTextCopyPending || entry.type !== "file") return;
    setLocalTextCopyPending(true);
    setLocalTextCopyNotice(null);
    try {
      const result = await onOpenLocalTextCopy(entry, app);
      if (result.status === "cancelled") return;
      const hasLocalPath = "local_path" in result;
      setLocalTextCopyNotice({
        text: t(`files.panel.localTextCopy.${result.status}`, hasLocalPath ? { path: result.local_path } : undefined),
        error: result.status !== "opened",
      });
    } catch (error) {
      setLocalTextCopyNotice({ text: formatError(error), error: true });
    } finally {
      setLocalTextCopyPending(false);
    }
  }

  function renderFileMenu(entry: RemoteFileEntry) {
    const parentPath = remotePathParent(entry.path);
    const menuEntries = selectionMenuEntries(entry);
    if (menuEntries.length > 0) {
      return renderSelectionMenu(menuEntries);
    }

    return (
      <>
        <ContextMenu.Item className="context-menu-item" onSelect={() => onOpenFile?.(entry)}>
          <FileText className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.open")}
        </ContextMenu.Item>
        {compareScope && hasTauriRuntime() ? (
          <ContextMenu.Item className="context-menu-item"
            onSelect={() => offerComparison(entry.path)}>
            <FileDiff className="ui-icon" aria-hidden="true" />
            {t("files.compare.choose")}
          </ContextMenu.Item>
        ) : null}
        {onOpenLocalTextCopy && entry.type === "file" ? (
          <RemoteLocalTextCopyMenu busy={localTextCopyPending} onSelect={(app) => void openLocalTextCopy(entry, app)} />
        ) : null}
        <ContextMenu.Item className="context-menu-item" onSelect={() => onDownloadEntry?.(entry)}>
          <Download className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.download")}
        </ContextMenu.Item>
        <ContextMenu.Item className="context-menu-item" onSelect={() => onUploadFile?.(parentPath)}>
          <Upload className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.uploadFile")}
        </ContextMenu.Item>
        <ContextMenu.Separator className="context-menu-separator" />
        <ContextMenu.Item className="context-menu-item" onSelect={() => onRenameEntry?.(entry)}>
          <Pencil className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.rename")}
        </ContextMenu.Item>
        <ContextMenu.Item className="context-menu-item" onSelect={() => onCopyPath?.(entry.path)}>
          <Clipboard className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.copyAbsolutePath")}
        </ContextMenu.Item>
        {renderPathInsertionMenuItem(entry.path)}
        <ContextMenu.Item className="context-menu-item" onSelect={() => onShowProperties?.(entry)}>
          <Info className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.properties")}
        </ContextMenu.Item>
        <ContextMenu.Separator className="context-menu-separator" />
        <ContextMenu.Item className="context-menu-item danger" onSelect={() => onDeleteEntry?.(entry)}>
          <Trash2 className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.delete")}
        </ContextMenu.Item>
      </>
    );
  }

  function renderDirectoryMenu(entry: RemoteFileEntry) {
    const menuEntries = selectionMenuEntries(entry);
    if (menuEntries.length > 0) {
      return renderSelectionMenu(menuEntries);
    }

    return (
      <>
        <ContextMenu.Item
          className="context-menu-item"
          onSelect={() => {
            setExpandedDirectories((current) => ({ ...current, [entry.path]: true }));
            void loadDirectory(entry.path, true);
          }}
        >
          <RefreshCw className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.refresh")}
        </ContextMenu.Item>
        <ContextMenu.Item className="context-menu-item" onSelect={() => onUploadFile?.(entry.path)}>
          <Upload className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.uploadFile")}
        </ContextMenu.Item>
        <ContextMenu.Item className="context-menu-item" onSelect={() => onUploadDirectory?.(entry.path)}>
          <Upload className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.uploadFolder")}
        </ContextMenu.Item>
        <ContextMenu.Item className="context-menu-item" onSelect={() => onCreateFile?.(entry.path)}>
          <FilePlus className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.newFile")}
        </ContextMenu.Item>
        <ContextMenu.Item className="context-menu-item" onSelect={() => onCreateDirectory?.(entry.path)}>
          <FolderPlus className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.newFolder")}
        </ContextMenu.Item>
        <ContextMenu.Item className="context-menu-item" onSelect={() => onDownloadEntry?.(entry)}>
          <Download className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.downloadDirectory")}
        </ContextMenu.Item>
        <ContextMenu.Separator className="context-menu-separator" />
        <ContextMenu.Item className="context-menu-item" onSelect={() => onRenameEntry?.(entry)}>
          <Pencil className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.rename")}
        </ContextMenu.Item>
        <ContextMenu.Item className="context-menu-item" onSelect={() => onCopyPath?.(entry.path)}>
          <Clipboard className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.copyAbsolutePath")}
        </ContextMenu.Item>
        {renderPathInsertionMenuItem(entry.path)}
        <ContextMenu.Item className="context-menu-item" onSelect={() => onShowProperties?.(entry)}>
          <Info className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.properties")}
        </ContextMenu.Item>
        <ContextMenu.Separator className="context-menu-separator" />
        <ContextMenu.Item className="context-menu-item danger" onSelect={() => onDeleteEntry?.(entry)}>
          <Trash2 className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.delete")}
        </ContextMenu.Item>
      </>
    );
  }

  function renderSelectionMenu(entries: RemoteFileEntry[]) {
    if (entries.length === 0) {
      return null;
    }
    return (
      <>
        <ContextMenu.Item className="context-menu-item" onSelect={() => onDownloadEntries?.(entries)}>
          <Download className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.downloadSelected", { count: entries.length })}
        </ContextMenu.Item>
        <ContextMenu.Item className="context-menu-item danger" onSelect={() => onDeleteEntries?.(entries)}>
          <Trash2 className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.deleteSelected", { count: entries.length })}
        </ContextMenu.Item>
        <ContextMenu.Item className="context-menu-item" onSelect={clearSelection}>
          <X className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.clearSelection")}
        </ContextMenu.Item>
      </>
    );
  }

  function renderBlankMenu() {
    return (
      <>
        <ContextMenu.Item className="context-menu-item" onSelect={() => void loadDirectory(activeDirectoryPath, true)}>
          <RefreshCw className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.refreshCurrent")}
        </ContextMenu.Item>
        <ContextMenu.Item className="context-menu-item" onSelect={() => onUploadFile?.(activeDirectoryPath)}>
          <Upload className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.uploadFile")}
        </ContextMenu.Item>
        <ContextMenu.Item className="context-menu-item" onSelect={() => onUploadDirectory?.(activeDirectoryPath)}>
          <Upload className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.uploadFolder")}
        </ContextMenu.Item>
        <ContextMenu.Item className="context-menu-item" onSelect={() => onCreateFile?.(activeDirectoryPath)}>
          <FilePlus className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.newFile")}
        </ContextMenu.Item>
        <ContextMenu.Item className="context-menu-item" onSelect={() => onCreateDirectory?.(activeDirectoryPath)}>
          <FolderPlus className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.newFolder")}
        </ContextMenu.Item>
        <ContextMenu.Item className="context-menu-item" onSelect={() => onDownloadEntry?.(currentDirectoryEntry())}>
          <Download className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.downloadCurrent")}
        </ContextMenu.Item>
        <ContextMenu.Separator className="context-menu-separator" />
        <ContextMenu.Item className="context-menu-item" onSelect={() => onCopyPath?.(activeDirectoryPath)}>
          <Clipboard className="ui-icon" aria-hidden="true" />
          {t("files.panel.action.copyCurrent")}
        </ContextMenu.Item>
        {capturePathInsertion ? (
          <ContextMenu.CheckboxItem className="context-menu-item" checked={middlePath.enabled}
            onCheckedChange={middlePath.setOptIn}>
            <span className="ui-icon" aria-hidden="true"><ContextMenu.ItemIndicator asChild><Check className="ui-icon" /></ContextMenu.ItemIndicator></span>
            {t("files.panel.action.middlePathInsertion")}
          </ContextMenu.CheckboxItem>
        ) : null}
      </>
    );
  }

  function handleLocalDragEnter(event: DragEvent<HTMLElement>, path: string) {
    if (!hasLocalFileDrop(event.dataTransfer)) {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    setDropTargetPath(path);
  }

  function handleLocalDragLeave(event: DragEvent<HTMLElement>, path: string) {
    if (!hasLocalFileDrop(event.dataTransfer)) {
      return;
    }
    event.stopPropagation();
    if (dropTargetPath !== path) {
      return;
    }
    const related = event.relatedTarget;
    if (related instanceof Node && event.currentTarget.contains(related)) {
      return;
    }
    setDropTargetPath(null);
  }

  function handleLocalDragOver(event: DragEvent<HTMLElement>, path: string) {
    if (!hasLocalFileDrop(event.dataTransfer)) {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    event.dataTransfer.dropEffect = "copy";
    if (dropTargetPath !== path) {
      setDropTargetPath(path);
    }
  }

  function handleRemoteDragStart(event: DragEvent<HTMLElement>, entry: RemoteFileEntry) {
    event.dataTransfer.effectAllowed = "copy";
    event.dataTransfer.setData("text/plain", entry.path);
  }

  function handleDropUpload(event: DragEvent<HTMLElement>, path: string) {
    if (!hasLocalFileDrop(event.dataTransfer)) {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    setDropTargetPath(null);
    void extractUploadItems(event.dataTransfer)
      .then((items) => {
        if (items.length > 0) {
          onUploadItems?.(path, items);
        }
      })
      .catch((error: unknown) => {
        setError(formatError(error));
      });
  }

  function clearLoadingIndicatorTimer() {
    if (loadingIndicatorTimerRef.current) {
      clearTimeout(loadingIndicatorTimerRef.current);
      loadingIndicatorTimerRef.current = null;
    }
  }
}

export const RemoteFilePanel = memo(RemoteFilePanelComponent, areRemoteFilePanelPropsEqual);

export type RemoteFilesViewProps = Omit<
  RemoteFilePanelProps,
  | "activeTool"
  | "availableTools"
  | "aiPanel"
  | "commandPanel"
  | "hideToolTabs"
  | "monitorPanel"
  | "onToggleRightPane"
  | "onToolChange"
  | "toolsPanel"
  | "tunnelPanel"
>;

export function RemoteFilesView(props: RemoteFilesViewProps) {
  return <RemoteFilePanel {...props} activeTool="files" availableTools={["files"]} hideToolTabs />;
}

function areRemoteFilePanelPropsEqual(previous: RemoteFilePanelProps, next: RemoteFilePanelProps) {
  if (!previous.active && !next.active) {
    return previous.connection?.id === next.connection?.id && previous.stateKey === next.stateKey;
  }
  return false;
}

function FilePanelTabs({
  activeTool,
  availableTools,
  onToolChange,
  onToggleRightPane,
}: {
  activeTool: RemoteFileTool;
  availableTools: RemoteFileTool[];
  onToolChange?: (tool: RemoteFileTool) => void;
  onToggleRightPane?: () => void;
}) {
  const { t } = useI18n();
  return (
    <nav className="tool-tabs" aria-label={t("rightPanel.tabsAria")}>
      {availableTools.includes("files") ? (
        <button className={activeTool === "files" ? "active" : ""} type="button" onClick={() => onToolChange?.("files")}>
          <Folder className="ui-icon" aria-hidden="true" />
          {t("rightPanel.tab.files")}
        </button>
      ) : null}
      {availableTools.includes("monitor") ? (
        <button className={activeTool === "monitor" ? "active" : ""} type="button" onClick={() => onToolChange?.("monitor")}>
          <Activity className="ui-icon" aria-hidden="true" />
          {t("rightPanel.tab.monitor")}
        </button>
      ) : null}
      {availableTools.includes("commands") ? (
        <button className={activeTool === "commands" ? "active" : ""} type="button" onClick={() => onToolChange?.("commands")}>
          <ListTree className="ui-icon" aria-hidden="true" />
          {t("rightPanel.tab.commands")}
        </button>
      ) : null}
      {availableTools.includes("tools") ? (
        <button className={activeTool === "tools" ? "active" : ""} type="button" onClick={() => onToolChange?.("tools")}>
          <Wrench className="ui-icon" aria-hidden="true" />
          {t("rightPanel.tab.tools")}
        </button>
      ) : null}
      {availableTools.includes("tunnels") ? (
        <button className={activeTool === "tunnels" ? "active" : ""} type="button" onClick={() => onToolChange?.("tunnels")}>
          <Network className="ui-icon" aria-hidden="true" />
          {t("rightPanel.tab.tunnels")}
        </button>
      ) : null}
      {availableTools.includes("ai") ? (
        <button className={activeTool === "ai" ? "active" : ""} type="button" onClick={() => onToolChange?.("ai")}>
          <Bot className="ui-icon" aria-hidden="true" />
          AI
        </button>
      ) : null}
      {onToggleRightPane ? (
        <Tooltip label={t("rightPanel.collapse")}>
          <button
            className="right-collapse-button"
            type="button"
            aria-label={t("rightPanel.collapse")}
            aria-expanded
            onClick={onToggleRightPane}
          >
            <PanelRightClose className="ui-icon" aria-hidden="true" />
          </button>
        </Tooltip>
      ) : null}
    </nav>
  );
}

function FilePanelShell({
  children,
  disabled = false,
  hasExpandedDirectories,
  loading = false,
  path,
  showHidden,
  terminalPath,
  locatedDirectoryPath,
  followTerminalDirectory,
  canLocateTerminalDirectory,
  uploadMenuOpen,
  onLocateTerminalDirectory,
  onPathSubmit,
  onRefresh,
  onCollapseExpandedDirectories,
  onCreateDirectory,
  onCreateFile,
  onCopyCurrentPath,
  onToggleHidden,
  onToggleFollowTerminalDirectory,
  onToggleUploadMenu,
  onUploadDirectory,
  onUploadFile,
}: {
  children: ReactNode;
  disabled?: boolean;
  hasExpandedDirectories: boolean;
  loading?: boolean;
  onCreateDirectory?: (parentPath: string) => void;
  onCreateFile?: (parentPath: string) => void;
  onCopyCurrentPath?: () => void;
  path: string;
  showHidden: boolean;
  terminalPath: string | null;
  locatedDirectoryPath: string | null;
  followTerminalDirectory: boolean;
  canLocateTerminalDirectory: boolean;
  uploadMenuOpen: boolean;
  onLocateTerminalDirectory: () => void;
  onPathSubmit: (path: string) => void;
  onRefresh: () => void;
  onCollapseExpandedDirectories: () => void;
  onToggleHidden: () => void;
  onToggleFollowTerminalDirectory: () => void;
  onToggleUploadMenu: () => void;
  onUploadDirectory?: (parentPath: string) => void;
  onUploadFile?: (parentPath: string) => void;
}) {
  const { t } = useI18n();
  const [pathInput, setPathInput] = useState(path);
  const isAtTerminalPath = Boolean(
    terminalPath && (terminalPath === "/" ? path === terminalPath : locatedDirectoryPath === terminalPath),
  );
  const terminalLocateLabel = locateTooltipLabel(terminalPath, canLocateTerminalDirectory, t);
  const parentPath = remotePathParent(path);
  const canNavigateToParent = parentPath !== path;

  useEffect(() => {
    setPathInput(path);
  }, [path]);

  function submitPath(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    onPathSubmit(pathInput);
  }

  return (
    <>
      <div className="file-panel-toolbar">
        <div className="file-panel-path-row">
          <Tooltip label={canNavigateToParent ? t("files.panel.toolbar.parent") : t("files.panel.toolbar.root")}>
            <button
              className="mini-action"
              type="button"
              aria-label={t("files.panel.toolbar.parentAria")}
              disabled={disabled || !canNavigateToParent}
              onClick={() => onPathSubmit(parentPath)}
            >
              <ArrowUp className="ui-icon" aria-hidden="true" />
            </button>
          </Tooltip>
          <form className="path-form" onSubmit={submitPath}>
            <input
              className="path-input"
              disabled={disabled}
              spellCheck={false}
              title={path}
              value={pathInput}
              aria-label={t("files.panel.toolbar.pathAria")}
              onChange={(event) => setPathInput(event.target.value)}
            />
          </form>
        </div>
        <div className="file-panel-actions" aria-label={t("files.panel.toolbar.aria")}>
          <div className="file-panel-action-group">
            <Tooltip label={t("files.panel.toolbar.refresh")}>
              <button className="mini-action" type="button" aria-label={t("files.panel.toolbar.refresh")} disabled={disabled} onClick={onRefresh}>
                <RefreshCw className={`ui-icon ${loading ? "spin" : ""}`} aria-hidden="true" />
              </button>
            </Tooltip>
            <div className="upload-action-wrap">
              <Tooltip label={t("files.panel.toolbar.upload")}>
                <button
                  className={`mini-action upload-trigger ${uploadMenuOpen ? "active" : ""}`}
                  type="button"
                  aria-label={t("files.panel.toolbar.upload")}
                  aria-expanded={uploadMenuOpen}
                  disabled={disabled}
                  onClick={onToggleUploadMenu}
                >
                  <Upload className="ui-icon" aria-hidden="true" />
                  <ChevronDown className="ui-icon chevron" aria-hidden="true" />
                </button>
              </Tooltip>
              {uploadMenuOpen ? (
                <div className="upload-menu" role="menu" aria-label={t("files.panel.toolbar.uploadOptions")}>
                  <button
                    className="upload-menu-item"
                    type="button"
                    disabled={disabled || !onUploadFile}
                    role="menuitem"
                    onClick={() => {
                      onUploadFile?.(path);
                      onToggleUploadMenu();
                    }}
                  >
                    {t("files.panel.action.uploadFile")}
                  </button>
                  <button
                    className="upload-menu-item"
                    type="button"
                    disabled={disabled || !onUploadDirectory}
                    role="menuitem"
                    onClick={() => {
                      onUploadDirectory?.(path);
                      onToggleUploadMenu();
                    }}
                  >
                    {t("files.panel.action.uploadFolder")}
                  </button>
                </div>
              ) : null}
            </div>
            <Tooltip label={t("files.panel.toolbar.newFolder")}>
              <button
                className="mini-action"
                type="button"
                aria-label={t("files.panel.toolbar.newFolder")}
                disabled={disabled || !onCreateDirectory}
                onClick={() => onCreateDirectory?.(path)}
              >
                <FolderPlus className="ui-icon" aria-hidden="true" />
              </button>
            </Tooltip>
            <Tooltip label={t("files.panel.toolbar.newFile")}>
              <button
                className="mini-action"
                type="button"
                aria-label={t("files.panel.toolbar.newFile")}
                disabled={disabled || !onCreateFile}
                onClick={() => onCreateFile?.(path)}
              >
                <FilePlus className="ui-icon" aria-hidden="true" />
              </button>
            </Tooltip>
            <Tooltip label={t("files.panel.toolbar.copyPath")}>
              <button className="mini-action" type="button" aria-label={t("files.panel.toolbar.copyPath")} disabled={disabled} onClick={onCopyCurrentPath}>
                <Clipboard className="ui-icon" aria-hidden="true" />
              </button>
            </Tooltip>
          </div>
          <div className="file-panel-action-group">
            <Tooltip label={terminalLocateLabel}>
              <button
                className={`mini-action ${isAtTerminalPath ? "active" : ""}`}
                type="button"
                aria-label={t("files.panel.toolbar.locateAria")}
                disabled={disabled || !canLocateTerminalDirectory}
                title={terminalLocateLabel}
                onClick={onLocateTerminalDirectory}
              >
                <Crosshair className="ui-icon" aria-hidden="true" />
              </button>
            </Tooltip>
            <Tooltip label={followTerminalDirectory ? t("files.panel.toolbar.followOff") : t("files.panel.toolbar.followOn")}>
              <button
                className={`mini-action ${followTerminalDirectory ? "active" : ""}`}
                type="button"
                aria-label={t("files.panel.toolbar.followOn")}
                aria-pressed={followTerminalDirectory}
                disabled={disabled}
                onClick={onToggleFollowTerminalDirectory}
              >
                <ListTree className="ui-icon" aria-hidden="true" />
              </button>
            </Tooltip>
            <Tooltip label={showHidden ? t("files.panel.toolbar.hideHidden") : t("files.panel.toolbar.showHidden")}>
              <button
                className={`mini-action ${showHidden ? "active" : ""}`}
                type="button"
                aria-label={showHidden ? t("files.panel.toolbar.hideHidden") : t("files.panel.toolbar.showHidden")}
                disabled={disabled}
                aria-pressed={showHidden}
                onClick={onToggleHidden}
              >
                {showHidden ? (
                  <EyeOff className="ui-icon" aria-hidden="true" />
                ) : (
                  <Eye className="ui-icon" aria-hidden="true" />
                )}
              </button>
            </Tooltip>
            <Tooltip label={hasExpandedDirectories ? t("files.panel.toolbar.collapse") : t("files.panel.toolbar.nothingCollapse")}>
              <button
                className="mini-action"
                type="button"
                aria-label={t("files.panel.toolbar.collapse")}
                disabled={disabled || !hasExpandedDirectories}
                onClick={onCollapseExpandedDirectories}
              >
                <ChevronUp className="ui-icon" aria-hidden="true" />
              </button>
            </Tooltip>
          </div>
        </div>
      </div>
      {children}
    </>
  );
}

function locateTooltipLabel(
  terminalPath: string | null,
  canLocateTerminalDirectory: boolean,
  t: Translate,
) {
  if (terminalPath) {
    return t("files.panel.locate.to", { path: terminalPath });
  }
  if (canLocateTerminalDirectory) {
    return t("files.panel.locate.readPrompt");
  }
  return t("files.panel.locate.unknown");
}

async function extractUploadItems(dataTransfer: DataTransfer): Promise<RemoteFileUploadItem[]> {
  const items = Array.from(dataTransfer.items || []);
  if (items.length > 0) {
    const collected = await Promise.all(
      items
        .filter((item) => item.kind === "file")
        .map(async (item) => {
          const entry = (item as unknown as DataTransferItemWithEntry).webkitGetAsEntry?.();
          if (entry) {
            return collectEntryUploadItems(entry, "");
          }
          const file = item.getAsFile();
          return file ? [{ file, relativePath: file.name }] : [];
        }),
    );
    return collected.flat();
  }

  return Array.from(dataTransfer.files || []).map((file) => ({
    file,
    relativePath: relativePathForFile(file),
  }));
}

async function collectEntryUploadItems(
  entry: FileSystemEntryLike,
  prefix: string,
): Promise<RemoteFileUploadItem[]> {
  if (entry.isFile) {
    const file = await readFileEntry(entry as FileSystemFileEntryLike);
    return [{ file, relativePath: `${prefix}${file.name}` }];
  }

  if (!entry.isDirectory) {
    return [];
  }

  const directory = entry as FileSystemDirectoryEntryLike;
  const entries = await readAllDirectoryEntries(directory);
  const nextPrefix = `${prefix}${directory.name}/`;
  const nested = await Promise.all(entries.map((item) => collectEntryUploadItems(item, nextPrefix)));
  return nested.flat();
}

function readFileEntry(entry: FileSystemFileEntryLike) {
  return new Promise<File>((resolve, reject) => {
    entry.file(resolve, reject);
  });
}

function readAllDirectoryEntries(entry: FileSystemDirectoryEntryLike) {
  const reader = entry.createReader();
  const entries: FileSystemEntryLike[] = [];

  return new Promise<FileSystemEntryLike[]>((resolve, reject) => {
    function readNextBatch() {
      reader.readEntries((batch) => {
        if (batch.length === 0) {
          resolve(entries);
          return;
        }
        entries.push(...batch);
        readNextBatch();
      }, reject);
    }

    readNextBatch();
  });
}

function relativePathForFile(file: File) {
  const withRelativePath = file as File & { webkitRelativePath?: string };
  return withRelativePath.webkitRelativePath || file.name;
}

function hasLocalFileDrop(dataTransfer: DataTransfer) {
  const types = Array.from(dataTransfer.types || []).map((type) => type.toLowerCase());
  if (types.includes("files")) {
    return true;
  }
  if (Array.from(dataTransfer.items || []).some((item) => item.kind === "file")) {
    return true;
  }
  return (dataTransfer.files?.length || 0) > 0;
}

function formatError(error: unknown) {
  if (typeof error === "object" && error !== null && "message" in error) {
    return String((error as { message: unknown }).message);
  }
  return String(error);
}

function remoteFileInfoCacheKey(connectionId: string | null, path: string) {
  return connectionId ? `${connectionId}\0${normalizeRemotePath(path)}` : "";
}

function previewRemoteFileInfoMetadata(entry: RemoteFileEntry): RemoteFileEntryMetadata {
  return {
    birthtime: 1717710000,
    gid: 1000,
    group: "nexaterm",
    mode: entry.type === "directory" ? "755" : "644",
    mtime: 1717712222,
    name: entry.name,
    owner: "preview",
    path: normalizeRemotePath(entry.path),
    size: entry.type === "directory" ? 0 : Math.max(128, entry.name.length * 64),
    type: entry.type,
    uid: 1000,
  };
}

function visibleEntries(entries: RemoteFileEntry[], showHidden: boolean) {
  return sortRemoteFileEntries(
    showHidden ? entries : entries.filter((entry) => !entry.name.startsWith(".")),
  );
}

function flattenVisibleRows(
  rows: RemoteFileEntry[],
  directoryEntries: Record<string, RemoteFileEntry[]>,
  expandedDirectories: Record<string, boolean>,
  showHidden: boolean,
  depth: number,
): RemoteFileVisibleRow[] {
  return rows.flatMap((entry) => {
    const current = [{ depth, entry }];
    if (entry.type !== "directory" || !expandedDirectories[entry.path]) {
      return current;
    }
    const children = visibleEntries(directoryEntries[entry.path] || [], showHidden);
    return [
      ...current,
      ...flattenVisibleRows(children, directoryEntries, expandedDirectories, showHidden, depth + 1),
    ];
  });
}

function selectedEntriesInVisibleOrder(
  selectedEntriesByPath: Record<string, RemoteFileEntry>,
  visibleRows: RemoteFileVisibleRow[],
) {
  const selectedPaths = new Set(Object.keys(selectedEntriesByPath));
  const visibleEntries = visibleRows
    .map((row) => selectedEntriesByPath[normalizeRemotePath(row.entry.path)])
    .filter((entry): entry is RemoteFileEntry => Boolean(entry));
  const visiblePaths = new Set(visibleEntries.map((entry) => normalizeRemotePath(entry.path)));
  const hiddenEntries = Array.from(selectedPaths)
    .filter((path) => !visiblePaths.has(path))
    .sort()
    .map((path) => selectedEntriesByPath[path])
    .filter((entry): entry is RemoteFileEntry => Boolean(entry));

  return [...visibleEntries, ...hiddenEntries];
}

function previewEntriesForPath(path: string) {
  return [...(previewDirectoryEntries[path] || [])];
}

function remotePathName(path: string) {
  const normalizedPath = normalizeRemotePath(path);
  if (normalizedPath === "/") {
    return "/";
  }
  const parts = normalizedPath.split("/").filter(Boolean);
  return parts[parts.length - 1] || normalizedPath;
}
