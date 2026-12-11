import { lazy, Suspense, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { useI18n } from "../../shared/i18n";
import { terminalWrite } from "../../shared/tauri/commands";
import { hasTauriRuntime } from "../../shared/tauri/runtime";
import { WorkflowDialog } from "../../shared/ui/WorkflowDialog";
import { shouldPauseMacroCapture } from "../commands/commandPrivacy";
import { type MultiExecTarget, resolvePinnedMultiExecTarget } from "../workspace/multiExec/targets";
import { macroCommandBytes } from "./macroLimits";
import { createMacroRecorder } from "./macroRecorder";

const MacroDialog = lazy(async () => ({ default: (await import("./MacroDialog")).MacroDialog }));
type Mode = "record" | "review";
type ReturnFocus = () => void;
interface Intent { mode: Mode; target: MultiExecTarget; returnFocus: ReturnFocus; }

export function useTerminalMacros(
  resolveTarget: (key: string) => MultiExecTarget | null,
  targets: readonly MultiExecTarget[],
  openSender: (target: MultiExecTarget) => void,
) {
  const { t } = useI18n();
  const resolver = useRef(resolveTarget);
  resolver.current = resolveTarget;
  const recorder = useMemo(() => createMacroRecorder((key) => resolver.current(key)), []);
  const snapshot = useSyncExternalStore(recorder.subscribe, recorder.getSnapshot, recorder.getSnapshot);
  const [intent, setIntent] = useState<Intent | null>(null);
  const [senderScope, setSenderScope] = useState<MultiExecTarget | null>(null);
  const [busy, setBusy] = useState(false);
  const [invalidCommand, setInvalidCommand] = useState(false);
  const pending = useRef(false);
  const [changedSource, setChangedSource] = useState(false);

  useEffect(() => () => recorder.dispose(), [recorder]);
  useEffect(() => { recorder.reconcile(); }, [recorder, targets]);

  function open(key: string, sessionId: string, mode: Mode, returnFocus: ReturnFocus) {
    const target = resolvePinnedMultiExecTarget({ key, sessionId }, resolver.current);
    if (!hasTauriRuntime() || target?.kind !== "ssh") return;
    setChangedSource(false);
    if (mode === "review" && snapshot.source?.key === key && snapshot.recording) recorder.stop();
    setIntent({ mode, target, returnFocus });
  }

  function closeSender() {
    if (!senderScope) return;
    if (recorder.getSnapshot().recording) recorder.stop();
    setSenderScope(null);
    setInvalidCommand(false);
  }

  async function record(command: string, send: (target: MultiExecTarget) => Promise<boolean>) {
    if (!senderScope || pending.current || !recorder.getSnapshot().recording) return;
    if (shouldPauseMacroCapture(command)) {
      recorder.stop("sensitive");
      return;
    }
    if (macroCommandBytes(command) === null) { setInvalidCommand(true); return; }
    setInvalidCommand(false);
    const ticket = recorder.begin(command, true, [senderScope.key]);
    if (!ticket) return;
    pending.current = true;
    setBusy(true);
    let written = false;
    try {
      written = await send(senderScope);
    } finally {
      recorder.finish(ticket, written);
      pending.current = false;
      setBusy(false);
    }
  }

  const keepDraft = intent?.mode === "review" && snapshot.source?.key === intent.target.key
    && snapshot.source.sessionId === intent.target.sessionId;
  const dialog = intent?.mode === "review" ? (
    <Suspense fallback={<p role="status">{t("commands.loading")}</p>}>
      <MacroDialog key={intent.target.sessionId} targets={[intent.target]} initialSteps={keepDraft ? snapshot.steps : []}
        runtime={{ resolveTarget: (key) => resolver.current(key), write: terminalWrite }}
        onReturnFocus={intent.returnFocus} onClose={() => { if (keepDraft) recorder.clear(); setIntent(null); }} />
    </Suspense>
  ) : intent?.mode === "record" ? (
    <WorkflowDialog title={t("macros.record.title")}
      description={t("macros.record.description", { source: intent.target.title })}
      onClose={() => setIntent(null)} onReturnFocus={intent.returnFocus}
      actions={<>
        <button type="button" onClick={() => setIntent(null)}>{t("common.cancel")}</button>
        <button type="button" className="primary-button" disabled={busy || changedSource} onClick={() => {
          if (pending.current) return;
          if (!recorder.start(intent.target)) { setChangedSource(true); return; }
          setInvalidCommand(false);
          setSenderScope(intent.target);
          openSender(intent.target);
          setIntent(null);
          requestAnimationFrame(() => document.querySelector<HTMLTextAreaElement>(".command-sender-input")?.focus());
        }}>{t("macros.record.start")}</button>
      </>}>
      {changedSource ? <p role="alert">{t("macros.record.disconnected")}</p> : null}
    </WorkflowDialog>
  ) : null;

  const reviewCapture = (returnFocus: ReturnFocus) => {
    if (senderScope) open(senderScope.key, senderScope.sessionId, "review", returnFocus);
  };
  const hint = !senderScope ? null : invalidCommand ? t("macros.invalid.command") : snapshot.recording
    ? t("macros.record.active", { source: senderScope.title, count: snapshot.steps.length })
    : snapshot.reason && snapshot.reason !== "stopped" ? t(`macros.record.reason.${snapshot.reason}`)
    : t("macros.record.paused", { source: senderScope.title, count: snapshot.steps.length });
  return { closeSender, dialog, hint, open, record, reviewCapture, recording: snapshot.recording,
    busy, senderScope, canReview: Boolean(senderScope && snapshot.steps.length && !busy
      && resolvePinnedMultiExecTarget(senderScope, resolver.current)),
    suppressHistory: (key: string) => Boolean(senderScope?.key === key) };
}
