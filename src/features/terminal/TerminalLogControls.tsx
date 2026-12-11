import { useEffect, useRef, useState } from "react";
import * as Dialog from "@radix-ui/react-dialog";
import { FileText, Square, X } from "lucide-react";
import { useI18n } from "../../shared/i18n";
import { ConfirmDialog } from "../../shared/ui/ConfirmDialog";
import { terminalLogStart, terminalLogStatus, terminalLogStop, type TerminalLogStatus } from "../../shared/tauri/commands";
import { selectTerminalLogSavePath } from "../../shared/tauri/dialog";
import { hasTauriRuntime } from "../../shared/tauri/runtime";

import { isTerminalLogActive as active, TERMINAL_LOG_POLL_MS, usePreviousTerminalLog } from "./usePreviousTerminalLog";

export function TerminalLogControls({
  sessionId, supported = true, surface,
}: {
  sessionId: string | null;
  supported?: boolean;
  surface?: {
    open: boolean;
    visible: boolean;
    onOpenChange: (open: boolean) => void;
    onReturnFocus: () => void;
  };
}) {
  const { t } = useI18n();
  const current = useRef(sessionId);
  current.current = sessionId;
  const interactive = useRef(true);
  interactive.current = !surface || (surface.open && surface.visible);
  const consentEpoch = useRef(0);
  const mounted = useRef(false);
  const operation = useRef(0);
  const [target, setTarget] = useState(sessionId);
  const [status, setStatus] = useState<TerminalLogStatus | null>(null);
  const [checking, setChecking] = useState(true);
  const previousLog = usePreviousTerminalLog();
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  const [confirmTarget, setConfirmTarget] = useState<string | null>(null);
  const [refresh, setRefresh] = useState(0);

  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; operation.current += 1; };
  }, []);

  useEffect(() => {
    operation.current += 1;
    setConfirmTarget(null);
    setBusy(false);
    if (sessionId && sessionId !== target) {
      if (target && status) previousLog.track(target, status);
      setTarget(sessionId);
      setStatus(null);
      setFailed(false);
      setChecking(true);
      setRefresh((value) => value + 1);
    }
    // Disconnect retains the old polling target until flush completes.
  }, [sessionId]);

  useEffect(() => {
    if (!supported || !target || !hasTauriRuntime()) { setChecking(false); return; }
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const generation = operation.current;
    async function poll() {
      try {
        const next = await terminalLogStatus(target!);
        if (cancelled || operation.current !== generation) return;
        setStatus(next);
        setChecking(false);
        if (active(next)) timer = setTimeout(() => void poll(), TERMINAL_LOG_POLL_MS);
      } catch {
        if (!cancelled && operation.current === generation) {
          setFailed(true);
          setChecking(false);
        }
      }
    }
    void poll();
    return () => { cancelled = true; clearTimeout(timer); };
  }, [target, refresh, sessionId, supported]);

  useEffect(() => {
    if (surface && (!surface.open || !surface.visible)) {
      consentEpoch.current += 1;
      setConfirmTarget(null);
    }
  }, [surface?.open, surface?.visible]);

  async function start() {
    const pinned = confirmTarget;
    if (!supported || !pinned || pinned !== current.current || busy) return;
    const generation = ++operation.current;
    const consent = consentEpoch.current;
    setBusy(true);
    try {
      const path = await selectTerminalLogSavePath();
      if (!path || consent !== consentEpoch.current || !interactive.current || !mounted.current || current.current !== pinned || generation !== operation.current) return;
      const next = await terminalLogStart(pinned, path);
      if (!mounted.current) return;
      if (current.current !== pinned || generation !== operation.current) {
        previousLog.track(pinned, next);
        return;
      }
      setTarget(pinned);
      setStatus(next);
      setFailed(false);
    } catch {
      if (mounted.current && generation === operation.current) setFailed(true);
    } finally {
      if (mounted.current && generation === operation.current) {
        setBusy(false);
        setConfirmTarget(null);
        setRefresh((value) => value + 1);
      }
    }
  }

  async function stop() {
    if (!target || !status || busy) return;
    const generation = ++operation.current;
    setBusy(true);
    try {
      const next = await terminalLogStop(target, status.capture_id);
      if (mounted.current && generation === operation.current) { setStatus(next); setFailed(false); }
    } catch {
      if (mounted.current && generation === operation.current) setFailed(true);
    } finally {
      if (mounted.current && generation === operation.current) {
        setBusy(false);
        setRefresh((value) => value + 1);
      }
    }
  }

  const controls = <div className="terminal-log-controls" onKeyDown={(event) => event.stopPropagation()}>
    {active(status) ? <button type="button" disabled={busy || status?.state === "stopping"}
      onClick={() => void stop()}><Square className="ui-icon" />{t("terminal.log.stop")}</button>
      : <button type="button" disabled={!supported || !sessionId || busy || checking || failed || !hasTauriRuntime()}
        onClick={() => setConfirmTarget(sessionId)}><FileText className="ui-icon" />{t("terminal.log.start")}</button>}
    <span role="status" aria-live="polite">{!supported ? t("terminal.log.unsupported") : failed ? t("terminal.log.error") : checking ? t("terminal.log.checking") :
      status ? `${t(`terminal.log.${status.state}`)} · ${status.bytes_written.toLocaleString()} B` : t("terminal.log.idle")}</span>
    {failed ? <button type="button" disabled={busy} onClick={() => { setFailed(false); setChecking(true); setRefresh((value) => value + 1); }}>
      {t("terminal.log.retry")}</button> : null}
    {previousLog.issue ? <>
      <span role="alert">{t("terminal.log.previousIssue", { result: t(`terminal.log.${previousLog.issue}`) })}</span>
      <button type="button" onClick={previousLog.dismissIssue}>{t("terminal.log.dismissIssue")}</button>
    </> : null}
    <ConfirmDialog open={Boolean(confirmTarget)} title={t("terminal.log.start")}
      description={t("terminal.log.warning")} confirmLabel={t("terminal.log.choose")}
      onConfirm={start} onOpenChange={(open) => { if (!open) setConfirmTarget(null); }} />
  </div>;
  if (!surface) return controls;
  const showIndicator = failed || previousLog.issue || (status && status.state !== "stopped");
  return <>
    {surface.visible && !surface.open && showIndicator ? (
      <button className="terminal-live-log-indicator" type="button" onClick={() => surface.onOpenChange(true)}
        aria-label={t("terminal.log.manage")}>
        <FileText className="ui-icon" aria-hidden="true" />
        {failed ? t("terminal.log.unknown")
          : status && status.state !== "stopped" ? t(`terminal.log.${status.state}`)
          : t("terminal.log.previousIssueIndicator")}
      </button>
    ) : null}
    <Dialog.Root open={surface.visible && surface.open} onOpenChange={surface.onOpenChange}>
      <Dialog.Portal>
        <Dialog.Overlay className="dialog-backdrop" onPointerDown={(event) => event.stopPropagation()} />
        <Dialog.Content className="terminal-event-log-dialog" onPointerDown={(event) => event.stopPropagation()}
          onCloseAutoFocus={(event) => { event.preventDefault(); surface.onReturnFocus(); }}>
          <header className="dialog-head">
            <div className="dialog-title-group">
              <Dialog.Title asChild><strong>{t("terminal.log.title")}</strong></Dialog.Title>
              <Dialog.Description className="dialog-subtitle">{t("terminal.log.description")}</Dialog.Description>
            </div>
            <Dialog.Close asChild><button className="icon-button dialog-close-button" type="button"
              aria-label={t("terminal.log.close")}><X className="ui-icon" aria-hidden="true" /></button></Dialog.Close>
          </header>
          {controls}
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  </>;
}
