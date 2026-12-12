import { Loader2, Pencil, Play, Trash2 } from "lucide-react";
import { ConnectionSystemLogo } from "../connections/ConnectionSystemLogo";
import type { ConnectionProfile } from "../connections/connectionTypes";
import { formatRelativeTime } from "../connections/relativeTime";
import { t as tr, useI18n } from "../../shared/i18n";

export type LatencyProbeState =
  | { status: "checking" }
  | { latencyMs: number; status: "ok" }
  | { status: "failed" };

interface HomeConnectionTableProps {
  rows: ConnectionProfile[];
  latencyByConnectionId: Record<string, LatencyProbeState>;
  loading: boolean;
  error: string | null;
  onConnect: (connection: ConnectionProfile) => void;
  onEdit: (connection: ConnectionProfile) => void;
  onDelete: (connection: ConnectionProfile) => void;
}

export function HomeConnectionTable({
  rows, latencyByConnectionId, loading, error, onConnect, onEdit, onDelete,
}: HomeConnectionTableProps) {
  const { t } = useI18n();
  return (
    <section className="connection-board">
      <div className="connection-board-body">
        <table className="connection-table" role="table" aria-label={t("connectionHome.tableAria")}>
          <thead role="rowgroup">
            <tr className="connection-head" role="row">
              <th role="columnheader" scope="col">{t("connectionHome.column.system")}</th>
              <th role="columnheader" scope="col">{t("connectionHome.column.last")}</th>
              <th role="columnheader" scope="col">{t("connectionHome.column.latency")}</th>
              <th role="columnheader" scope="col">{t("connectionHome.column.name")}</th>
              <th role="columnheader" scope="col">{t("connectionHome.column.notes")}</th>
              <th role="columnheader" scope="col" className="action-head">{t("connectionHome.column.actions")}</th>
            </tr>
          </thead>
          <tbody role="rowgroup">
            {loading || error || rows.length === 0 ? (
              <tr role="row"><td role="cell" colSpan={6}>
                {loading ? <p className="connection-board-note" role="status">{t("connectionHome.loading")}</p> : null}
                {error ? <p className="connection-board-error" role="alert">{error}</p> : null}
                {!loading && !error && rows.length === 0 ? (
                  <p className="connection-board-note">{t("connectionHome.empty")}</p>
                ) : null}
              </td></tr>
            ) : null}
            {rows.map((connection) => {
              const latencyState = latencyByConnectionId[connection.id];
              const lastConnectedAt = connection.last_connected_at;
              const hasLastConnectedAt = Boolean(lastConnectedAt);

              return (
                <tr className="connection-row" role="row" key={connection.id}>
                  <td role="cell" className="system-cell">
                    <ConnectionSystemLogo connection={connection} />
                  </td>
                  <td role="cell" className="last-cell">
                    <strong>{hasLastConnectedAt ? formatRelativeTime(lastConnectedAt, t) : t("connectionHome.neverConnected")}</strong>
                    <span>
                      {lastConnectedAt === "demo"
                        ? t("connectionHome.recentUse")
                        : hasLastConnectedAt
                          ? t("connectionHome.recentConnection")
                          : t("connectionHome.awaitingFirst")}
                    </span>
                  </td>
                  <td role="cell" className="latency-cell">
                    <LatencyIndicator state={latencyState} />
                  </td>
                  <td role="cell" className="name-cell">
                    <button
                      className="connection-name-link"
                      type="button"
                      aria-label={t("connectionHome.open", { name: connection.name })}
                      title={t("connectionHome.open", { name: connection.name })}
                      onClick={() => onConnect(connection)}
                    >
                      <span className="connection-name">{connection.name}</span>
                      <span className="connection-user">{connection.username}@{connection.host}:{connection.port.toString()}</span>
                    </button>
                  </td>
                  <td role="cell" className="remark-cell">
                    <span className="remark-main">{primaryNote(connection)}</span>
                  </td>
                  <td role="cell" className="action-cell">
                    <button
                      className="connection-action-icon connect"
                      type="button"
                      tabIndex={-1}
                      aria-label={t("connectionHome.connect", { name: connection.name })}
                      title={t("connectionHome.connectTitle")}
                      onClick={() => onConnect(connection)}
                    >
                      <Play className="ui-icon" aria-hidden="true" />
                    </button>
                    <button
                      className="connection-action-icon"
                      type="button"
                      aria-label={t("connectionHome.edit", { name: connection.name })}
                      title={t("connectionHome.editTitle")}
                      onClick={() => onEdit(connection)}
                    >
                      <Pencil className="ui-icon" aria-hidden="true" />
                    </button>
                    <button
                      className="connection-action-icon"
                      type="button"
                      aria-label={t("connectionHome.delete", { name: connection.name })}
                      title={t("connectionHome.deleteTitle")}
                      onClick={() => onDelete(connection)}
                    >
                      <Trash2 className="ui-icon" aria-hidden="true" />
                    </button>
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
    </section>
  );
}

function LatencyIndicator({ state }: { state?: LatencyProbeState }) {
  if (!state) {
    return (
      <>
        <span className="latency-dot idle" />
        <span>{tr("workspace.probe.notTested")}</span>
      </>
    );
  }

  if (state.status === "checking") {
    return (
      <>
        <Loader2 className="ui-icon latency-spinner spin" aria-hidden="true" />
        <span>{tr("workspace.probe.running")}</span>
      </>
    );
  }

  if (state.status === "failed") {
    return (
      <>
        <span className="latency-dot fail" />
        <span>{tr("workspace.probe.timeout")}</span>
      </>
    );
  }

  return (
    <>
      <span className={`latency-dot ${state.latencyMs > 60 ? "warn" : ""}`} />
      <span>{state.latencyMs.toString()} ms</span>
    </>
  );
}

function primaryNote(connection: ConnectionProfile) {
  const note = connection.notes?.trim();
  if (!note) {
    return "";
  }

  return note.split(/[;；,，]/)[0]?.trim() || note;
}
