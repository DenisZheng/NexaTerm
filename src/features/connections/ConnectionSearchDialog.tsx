import * as Dialog from "@radix-ui/react-dialog";
import {
  useEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
} from "react";
import { Search, SquareTerminal, Star, X } from "lucide-react";

import { ConnectionSystemLogo } from "./ConnectionSystemLogo";
import type { ConnectionProfile } from "./connectionTypes";
import { buildConnectionSearchEntries, type ConnectionSearchEntry } from "./connectionSearch";
import {
  parseQuickConnectAddress,
  shouldOfferQuickConnect,
  type QuickConnectTarget,
} from "./quickConnect";
import { Keybinding } from "../../shared/ui/Keybinding";
import { useI18n } from "../../shared/i18n";

interface ConnectionSearchDialogProps {
  activeConnectionId: string | null;
  connections: ConnectionProfile[];
  open: boolean;
  query: string;
  onOpenChange: (open: boolean) => void;
  onQueryChange: (value: string) => void;
  onRestoreFocus?: () => void;
  onAccept?: () => void;
  onQuickConnect: (target: QuickConnectTarget) => void;
  onSelectConnection: (connection: ConnectionProfile) => void;
}

export function ConnectionSearchDialog({
  activeConnectionId,
  connections,
  open,
  query,
  onOpenChange,
  onQueryChange,
  onRestoreFocus,
  onAccept,
  onQuickConnect,
  onSelectConnection,
}: ConnectionSearchDialogProps) {
  const { t } = useI18n();
  const inputRef = useRef<HTMLInputElement | null>(null);
  const [activeIndex, setActiveIndex] = useState(0);
  const entries = useMemo(
    () => buildConnectionSearchEntries(connections, query),
    [connections, query],
  );
  const selectedIndex = Math.min(activeIndex, Math.max(0, entries.length - 1));
  const selectedEntry = entries[selectedIndex] || null;
  const hasQuery = query.trim().length > 0;
  const quickConnect = useMemo(() => parseQuickConnectAddress(query), [query]);
  const showQuickConnect = shouldOfferQuickConnect(query, entries.length);
  const quickTarget = showQuickConnect && quickConnect.kind === "valid" ? quickConnect.target : null;
  const quickError =
    showQuickConnect && quickConnect.kind === "invalid"
      ? t(
          quickConnect.code === "password"
            ? "quickConnect.error.password"
            : quickConnect.code === "port"
              ? "quickConnect.error.port"
              : "quickConnect.error.address",
        )
      : null;

  useEffect(() => {
    setActiveIndex(0);
  }, [open, query]);

  function handleOpenChange(nextOpen: boolean) {
    onOpenChange(nextOpen);
    if (!nextOpen) {
      onQueryChange("");
    }
  }

  function handleSelect(entry: ConnectionSearchEntry) {
    onAccept?.();
    handleOpenChange(false);
    onSelectConnection(entry.connection);
  }

  function handleQuickConnect(target: QuickConnectTarget) {
    onAccept?.();
    handleOpenChange(false);
    onQuickConnect(target);
  }

  function handleInputKeyDown(event: KeyboardEvent<HTMLInputElement>) {
    if ((event.ctrlKey || event.metaKey) && /^[1-9]$/.test(event.key)) {
      const targetIndex = Number.parseInt(event.key, 10) - 1;
      const targetEntry = entries[targetIndex];
      if (targetEntry) {
        event.preventDefault();
        handleSelect(targetEntry);
      }
      return;
    }

    if (event.key === "ArrowDown") {
      event.preventDefault();
      setActiveIndex((index) => Math.min(index + 1, Math.max(0, entries.length - 1)));
      return;
    }

    if (event.key === "ArrowUp") {
      event.preventDefault();
      setActiveIndex((index) => Math.max(index - 1, 0));
      return;
    }

    if (event.key === "Enter") {
      if (selectedEntry) {
        event.preventDefault();
        handleSelect(selectedEntry);
      } else if (quickTarget) {
        event.preventDefault();
        handleQuickConnect(quickTarget);
      }
    }
  }

  return (
    <Dialog.Root open={open} onOpenChange={handleOpenChange}>
      <Dialog.Overlay className="dialog-backdrop connection-search-backdrop" />
      <Dialog.Content
        className="connection-search-dialog"
        onOpenAutoFocus={(event) => {
          event.preventDefault();
          inputRef.current?.focus();
          inputRef.current?.select();
        }}
        onCloseAutoFocus={(event) => {
          if (!onRestoreFocus) return;
          event.preventDefault();
          onRestoreFocus();
        }}
      >
        <header className="connection-search-head">
          <div>
            <Dialog.Title className="connection-search-title">{t("connectionSearch.title")}</Dialog.Title>
            <Dialog.Description className="sr-only">
              {t("connectionSearch.description")}
            </Dialog.Description>
          </div>
          <Dialog.Close asChild>
            <button className="icon-button dialog-close-button" type="button" aria-label={t("connectionSearch.close")}>
              <X className="ui-icon" aria-hidden="true" />
            </button>
          </Dialog.Close>
        </header>

        <label className="connection-search-input-wrap" aria-label={t("connectionSearch.searchAria")}>
          <Search className="ui-icon" aria-hidden="true" />
          <input
            ref={inputRef}
            spellCheck={false}
            value={query}
            onChange={(event) => onQueryChange(event.currentTarget.value)}
            onKeyDown={handleInputKeyDown}
            placeholder={t("connectionSearch.placeholder")}
          />
        </label>

        {quickTarget ? (
          <button className="connection-search-result" type="button" onClick={() => handleQuickConnect(quickTarget)}>
            <SquareTerminal className="ui-icon" aria-hidden="true" />
            <span className="connection-search-result-main">
              <strong>{t("quickConnect.connectTemporary")}</strong>
              <small>{quickTarget.canonicalAddress}</small>
            </span>
            <span className="connection-search-result-side">
              <span className="connection-search-badge">{t("quickConnect.temporary")}</span>
            </span>
          </button>
        ) : quickError ? (
          <p className="connection-search-empty">{quickError}</p>
        ) : null}

        <div className="connection-search-section-title">
          <span>{hasQuery ? t("connectionSearch.results") : t("connectionSearch.recent")}</span>
          <small>{entries.length.toString()}</small>
        </div>

        <div className="connection-search-results" role="listbox" aria-label={t("connectionSearch.resultsAria")}>
          {entries.length === 0 ? (
            <p className="connection-search-empty">
              {hasQuery ? t("connectionSearch.noMatch") : t("connectionSearch.empty")}
            </p>
          ) : null}

          {entries.map((entry, index) => {
            const connection = entry.connection;
            const current = connection.id === activeConnectionId;

            return (
              <button
                key={connection.id}
                type="button"
                className={`connection-search-result ${index === selectedIndex ? "active" : ""} ${current ? "current" : ""}`}
                role="option"
                aria-selected={index === selectedIndex}
                onMouseEnter={() => setActiveIndex(index)}
                onClick={() => handleSelect(entry)}
              >
                <ConnectionSystemLogo connection={connection} compact decorative />
                <span className="connection-search-result-main">
                  <strong>{connection.name}</strong>
                  <small>{entry.address}</small>
                </span>
                <span className="connection-search-result-side">
                  {current ? <span className="connection-search-badge">{t("connectionSearch.current")}</span> : null}
                  {connection.is_favorite ? (
                    <span className="connection-search-badge icon" role="img" aria-label={t("connectionSearch.favorite")}>
                      <Star className="ui-icon" aria-hidden="true" />
                    </span>
                  ) : null}
                  <span className="connection-search-result-meta">{entry.metaLabel}</span>
                  {index < 9 ? (
                    <Keybinding
                      compact
                      className="connection-search-shortcut"
                      value={`Ctrl+${(index + 1).toString()}`}
                    />
                  ) : null}
                </span>
              </button>
            );
          })}
        </div>
      </Dialog.Content>
    </Dialog.Root>
  );
}
