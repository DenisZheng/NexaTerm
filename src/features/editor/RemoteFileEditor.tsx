import { AlertTriangle, Copy, Ellipsis, FileDiff, FolderOpen, Loader2, RefreshCw, RotateCcw, Save, Search, X } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import * as DropdownMenu from "@radix-ui/react-dropdown-menu";
import * as monaco from "monaco-editor";
import CssWorker from "monaco-editor/esm/vs/language/css/css.worker?worker";
import EditorWorker from "monaco-editor/esm/vs/editor/editor.worker?worker";
import HtmlWorker from "monaco-editor/esm/vs/language/html/html.worker?worker";
import JsonWorker from "monaco-editor/esm/vs/language/json/json.worker?worker";
import TsWorker from "monaco-editor/esm/vs/language/typescript/ts.worker?worker";

import type { ThemeMode } from "../settings/settingsTypes";
import type { DesktopPlatform } from "../../shared/tauri/platformCapabilities";
import { useI18n, type Translate } from "../../shared/i18n";
import { Tooltip } from "../../shared/ui/Tooltip";
import {
  registerRemoteFileEditorLanguages,
  remoteFileLanguageForPath,
} from "./remoteFileLanguages";
import { RemoteFileCompareDialog, type RemoteFileCompareRequest } from "./RemoteFileCompareDialog";
import type { RemoteFileEditorTab } from "./remoteFileEditorTypes";
import { canSaveAsRemoteFileEditor, canSaveRemoteFileEditor, remoteFileEditorIsReadOnly } from "./remoteFileEditorState";

const monacoGlobal = self as unknown as {
  MonacoEnvironment?: monaco.Environment;
};

monacoGlobal.MonacoEnvironment = {
  getWorker(_workerId: string, label: string) {
    if (label === "json") {
      return new JsonWorker();
    }
    if (label === "css" || label === "scss" || label === "less") {
      return new CssWorker();
    }
    if (label === "html" || label === "handlebars" || label === "razor") {
      return new HtmlWorker();
    }
    if (label === "typescript" || label === "javascript") {
      return new TsWorker();
    }
    return new EditorWorker();
  },
};

registerRemoteFileEditorLanguages(monaco);

interface RemoteFileEditorProps {
  active: boolean;
  desktopPlatform: DesktopPlatform;
  fontFamily: string;
  fontSize: number;
  tab: RemoteFileEditorTab;
  themeMode: ThemeMode;
  onChange: (tabId: string, content: string) => void;
  onClose: (tabId: string) => void;
  onDiscard: (tabId: string) => void;
  onLocateFolder: (tabId: string) => void;
  onReload: (tabId: string) => void;
  onReadRemoteForComparison: (tabId: string) => Promise<string>;
  onSave: (tabId: string) => void;
  onSaveAs: (tabId: string) => void;
}

export function RemoteFileEditor({
  active,
  desktopPlatform,
  fontFamily,
  fontSize,
  onChange,
  onClose,
  onDiscard,
  onLocateFolder,
  onReload,
  onReadRemoteForComparison,
  onSave,
  onSaveAs,
  tab,
  themeMode,
}: RemoteFileEditorProps) {
  const { t } = useI18n();
  const [comparison, setComparison] = useState<RemoteFileCompareRequest | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const compareButton = useRef<HTMLButtonElement>(null);
  const hostRef = useRef<HTMLDivElement | null>(null);
  const editorRef = useRef<monaco.editor.IStandaloneCodeEditor | null>(null);
  const modelRef = useRef<monaco.editor.ITextModel | null>(null);
  const onChangeRef = useRef(onChange);
  const onSaveRef = useRef(onSave);
  const onSaveAsRef = useRef(onSaveAs);
  const applyingContentRef = useRef(false);
  const layoutFrameRef = useRef<number | null>(null);
  const [systemPrefersDark, setSystemPrefersDark] = useState(readSystemPrefersDark);
  const editorTheme = resolveRemoteEditorTheme(desktopPlatform, themeMode, systemPrefersDark);
  const editorThemeRef = useRef(editorTheme);

  onChangeRef.current = onChange;
  onSaveRef.current = onSave;
  onSaveAsRef.current = onSaveAs;
  editorThemeRef.current = editorTheme;

  const scheduleEditorLayout = useCallback(() => {
    if (layoutFrameRef.current !== null) {
      window.cancelAnimationFrame(layoutFrameRef.current);
    }

    layoutFrameRef.current = window.requestAnimationFrame(() => {
      layoutFrameRef.current = window.requestAnimationFrame(() => {
        layoutFrameRef.current = null;
        editorRef.current?.layout();
      });
    });
  }, []);

  useEffect(() => {
    if (!hostRef.current) {
      return;
    }

    const uri = monaco.Uri.parse(`mxterm-remote://${encodeURIComponent(tab.connectionId)}${tab.path}`);
    const model =
      monaco.editor.getModel(uri) ||
      monaco.editor.createModel(tab.content, remoteFileLanguageForPath(tab.path), uri);
    const editor = monaco.editor.create(hostRef.current, {
      automaticLayout: true,
      contextmenu: true,
      cursorBlinking: "smooth",
      fontFamily,
      fontSize,
      glyphMargin: false,
      lineNumbers: "on",
      minimap: { enabled: false },
      model,
      padding: { top: 10, bottom: 10 },
      renderLineHighlight: "line",
      readOnly: remoteFileEditorIsReadOnly(tab),
      scrollBeyondLastLine: false,
      tabSize: 2,
      theme: editorThemeRef.current,
      wordWrap: "off",
    });

    modelRef.current = model;
    editorRef.current = editor;
    editor.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyCode.KeyS, () => onSaveRef.current(tab.id));
    editor.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyMod.Shift | monaco.KeyCode.KeyS, () => onSaveAsRef.current(tab.id));
    const changeDisposable = model.onDidChangeContent(() => {
      if (!applyingContentRef.current) {
        onChangeRef.current(tab.id, model.getValue());
      }
    });

    return () => {
      if (layoutFrameRef.current !== null) {
        window.cancelAnimationFrame(layoutFrameRef.current);
        layoutFrameRef.current = null;
      }
      changeDisposable.dispose();
      editor.dispose();
      model.dispose();
      editorRef.current = null;
      modelRef.current = null;
    };
  }, [scheduleEditorLayout, tab.connectionId, tab.id, tab.path]);

  useEffect(() => {
    monaco.editor.setTheme(editorTheme);
  }, [editorTheme]);

  useEffect(() => {
    editorRef.current?.updateOptions({ readOnly: remoteFileEditorIsReadOnly(tab) });
  }, [tab.metadata, tab.saveState]);

  useEffect(() => {
    if (desktopPlatform !== "macos" || themeMode !== "system" || typeof window === "undefined") {
      return;
    }

    const query = window.matchMedia("(prefers-color-scheme: dark)");
    const syncSystemTheme = () => setSystemPrefersDark(query.matches);
    syncSystemTheme();
    query.addEventListener("change", syncSystemTheme);

    return () => query.removeEventListener("change", syncSystemTheme);
  }, [desktopPlatform, themeMode]);

  useEffect(() => {
    const model = modelRef.current;
    if (!model || model.getValue() === tab.content) {
      return;
    }

    applyingContentRef.current = true;
    model.setValue(tab.content);
    applyingContentRef.current = false;
    scheduleEditorLayout();
  }, [scheduleEditorLayout, tab.content]);

  useEffect(() => {
    const model = modelRef.current;
    if (!model) {
      return;
    }
    const language = remoteFileLanguageForPath(tab.path);
    if (model.getLanguageId() !== language) {
      monaco.editor.setModelLanguage(model, language);
    }
    scheduleEditorLayout();
  }, [scheduleEditorLayout, tab.path]);

  useEffect(() => {
    const editor = editorRef.current;
    if (!editor) {
      return;
    }

    editor.updateOptions({ fontFamily, fontSize });
    scheduleEditorLayout();
  }, [fontFamily, fontSize, scheduleEditorLayout]);

  useEffect(() => {
    if (active) {
      scheduleEditorLayout();
      editorRef.current?.focus();
    }
  }, [active, scheduleEditorLayout]);

  useEffect(() => {
    const host = hostRef.current;
    if (!host) {
      return;
    }

    const observer = new ResizeObserver(() => scheduleEditorLayout());
    observer.observe(host);
    scheduleEditorLayout();

    return () => observer.disconnect();
  }, [scheduleEditorLayout]);

  useEffect(() => {
    if (!active) setComparison(null);
  }, [active, tab.id]);

  function runEditorAction(actionId: string) {
    const editor = editorRef.current;
    const action = editor?.getAction(actionId);
    if (!editor || !action) {
      setActionError(t("files.editor.actionUnavailable"));
      return;
    }
    setActionError(null);
    // Let Radix finish returning focus to the menu trigger before moving it into Monaco.
    requestAnimationFrame(() => {
      if (editorRef.current !== editor) return;
      editor.focus();
      if (!action.isSupported()) {
        setActionError(t("files.editor.actionUnavailable"));
        return;
      }
      void action.run().catch(() => setActionError(t("files.editor.actionUnavailable")));
    });
  }

  const formattingLanguage = ["json", "javascript", "typescript", "html", "css", "scss", "less"]
    .includes(remoteFileLanguageForPath(tab.path));
  const canModifyDraft = !remoteFileEditorIsReadOnly(tab) && tab.saveState !== "saving";

  return (
    <section
      className={`remote-file-editor ${active ? "" : "is-hidden"}`}
      aria-label={t("files.editor.aria", { name: tab.name })}
    >
      <header className="remote-file-editor-compactbar" data-state={tab.saveState}>
        <div className="remote-file-editor-path" title={tab.path}>
          <span className="remote-file-editor-path-text">{tab.path}</span>
          <span className="remote-file-editor-status" data-state={tab.saveState} aria-live="polite">
            {tab.saveState === "loading" || tab.saveState === "saving" ? (
              <Loader2 className="ui-icon spin" aria-hidden="true" />
            ) : null}
            {tab.saveState === "error" || tab.saveState === "conflict" ? (
              <AlertTriangle className="ui-icon" aria-hidden="true" />
            ) : null}
            <span title={actionError ?? undefined}>{actionError ?? remoteFileStatusLabel(tab, t)}</span>
          </span>
        </div>
        <div className="remote-file-editor-toolbar" aria-label={t("files.editor.toolbar")}>
          <Tooltip label={t("files.editor.locate")}>
            <button
              className="mini-action"
              type="button"
              aria-label={t("files.editor.locate")}
              onClick={() => onLocateFolder(tab.id)}
            >
              <FolderOpen className="ui-icon" aria-hidden="true" />
            </button>
          </Tooltip>
          <Tooltip label={t("files.editor.save")}>
            <button
              className="mini-action"
              type="button"
              aria-label={t("files.editor.save")}
              disabled={!canSaveRemoteFileEditor(tab)}
              onClick={() => onSave(tab.id)}
            >
              {tab.saveState === "saving" ? (
                <Loader2 className="ui-icon spin" aria-hidden="true" />
              ) : (
                <Save className="ui-icon" aria-hidden="true" />
              )}
            </button>
          </Tooltip>
          <Tooltip label={t("files.editor.saveAs")}>
            <button className="mini-action" type="button" aria-label={t("files.editor.saveAs")} disabled={!canSaveAsRemoteFileEditor(tab)} onClick={() => onSaveAs(tab.id)}>
              <Copy className="ui-icon" aria-hidden="true" />
            </button>
          </Tooltip>
          <Tooltip label={t("files.editor.reload")}>
            <button
              className="mini-action"
              type="button"
              aria-label={t("files.editor.reload")}
              disabled={tab.saveState === "loading" || tab.saveState === "saving"}
              onClick={() => onReload(tab.id)}
            >
              <RefreshCw className="ui-icon" aria-hidden="true" />
            </button>
          </Tooltip>
          <Tooltip label={t("files.editor.discard")}>
            <button
              className="mini-action"
              type="button"
              aria-label={t("files.editor.discard")}
              disabled={!tab.dirty || tab.saveState === "saving"}
              onClick={() => onDiscard(tab.id)}
            >
              <RotateCcw className="ui-icon" aria-hidden="true" />
            </button>
          </Tooltip>
          <Tooltip label={t("files.editor.find")}>
            <button
              className="mini-action"
              type="button"
              aria-label={t("files.editor.find")}
              onClick={() => void editorRef.current?.getAction("actions.find")?.run()}
            >
              <Search className="ui-icon" aria-hidden="true" />
            </button>
          </Tooltip>
          <Tooltip label={t("files.editor.compare")}>
            <button
              ref={compareButton}
              className="mini-action"
              type="button"
              aria-label={t("files.editor.compare")}
              disabled={tab.saveState === "loading" || tab.saveState === "saving"}
              onClick={() => {
                const draft = modelRef.current?.getValue() ?? tab.content;
                if (new TextEncoder().encode(draft).length > 2 * 1024 * 1024) {
                  setActionError(t("files.editor.compareTooLarge"));
                  return;
                }
                setActionError(null);
                setComparison({
                  path: tab.path,
                  connectionName: tab.connectionName,
                  draft,
                  readRemote: () => onReadRemoteForComparison(tab.id),
                });
              }}
            ><FileDiff className="ui-icon" aria-hidden="true" /></button>
          </Tooltip>
          <DropdownMenu.Root>
            <DropdownMenu.Trigger asChild>
              <button className="mini-action" type="button" aria-label={t("files.editor.more")}>
                <Ellipsis className="ui-icon" aria-hidden="true" />
              </button>
            </DropdownMenu.Trigger>
            <DropdownMenu.Portal>
              <DropdownMenu.Content className="dropdown-menu-content" align="end" sideOffset={4}>
                <DropdownMenu.Item className="dropdown-menu-item" disabled={!canModifyDraft}
                  onSelect={() => runEditorAction("editor.action.startFindReplaceAction")}>
                  {t("files.editor.replace")}
                </DropdownMenu.Item>
                <DropdownMenu.Item className="dropdown-menu-item" disabled={!canModifyDraft || !formattingLanguage}
                  onSelect={() => runEditorAction("editor.action.formatDocument")}>
                  {t("files.editor.format")}
                </DropdownMenu.Item>
              </DropdownMenu.Content>
            </DropdownMenu.Portal>
          </DropdownMenu.Root>
          <Tooltip label={t("files.editor.close")}>
            <button className="mini-action" type="button" aria-label={t("files.editor.close")} onClick={() => onClose(tab.id)}>
              <X className="ui-icon" aria-hidden="true" />
            </button>
          </Tooltip>
        </div>
      </header>
      <div className="remote-file-monaco" ref={hostRef} />
      {active && comparison ? (
        <RemoteFileCompareDialog request={comparison} fontFamily={fontFamily} fontSize={fontSize}
          onClose={() => setComparison(null)} onReturnFocus={() => {
            if (active) compareButton.current?.focus();
          }} />
      ) : null}
    </section>
  );
}

function remoteFileStatusLabel(tab: RemoteFileEditorTab, t: Translate) {
  if (tab.statusMessage) {
    return tab.statusMessage;
  }
  if (tab.saveState === "loading") return t("files.editor.status.loading");
  if (tab.saveState === "saving") return t("files.editor.status.saving");
  if (tab.saveState === "saved") return t("files.editor.status.saved");
  if (tab.saveState === "dirty" || tab.dirty) return t("files.editor.status.dirty");
  if (tab.saveState === "conflict") return t("files.editor.status.conflict");
  if (tab.saveState === "error") return tab.error || t("files.editor.status.error");
  return t("files.editor.status.ready");
}

function readSystemPrefersDark() {
  return typeof window !== "undefined" && window.matchMedia("(prefers-color-scheme: dark)").matches;
}

function resolveRemoteEditorTheme(
  desktopPlatform: DesktopPlatform,
  themeMode: ThemeMode,
  systemPrefersDark: boolean,
) {
  const useMacosDarkEditor =
    desktopPlatform === "macos" && (themeMode === "dark" || (themeMode === "system" && systemPrefersDark));
  return useMacosDarkEditor ? "vs-dark" : "vs";
}
