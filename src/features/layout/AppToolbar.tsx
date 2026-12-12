import * as DropdownMenu from "@radix-ui/react-dropdown-menu";
import { MoreHorizontal } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { useI18n } from "../../shared/i18n";
import { ActionIcon, ActionMenuItem } from "../../shared/ui/ActionMenuItem";
import { RovingToolbar } from "../../shared/ui/RovingToolbar";
import { Tooltip } from "../../shared/ui/Tooltip";
import { actionPresentation, actionReasonKeys, partitionToolbar } from "../shortcuts/actionPresentation";
import type { ActionEntryProps } from "./actionEntryProps";

export function AppToolbar({ resolveAction, onRunAction, activeActions = {} }: Omit<ActionEntryProps, "newSession"> & {
  activeActions?: Readonly<Record<string, boolean>>;
}) {
  const { t } = useI18n();
  const measureRef = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(0);
  useEffect(() => {
    const element = measureRef.current;
    if (!element) return;
    const measure = () => setWidth(element.getBoundingClientRect().width);
    measure();
    if (typeof ResizeObserver === "undefined") {
      window.addEventListener("resize", measure);
      return () => window.removeEventListener("resize", measure);
    }
    const observer = new ResizeObserver((entries) => {
      if (entries[0]) setWidth(entries[0].contentRect.width);
    });
    observer.observe(element);
    return () => observer.disconnect();
  }, []);
  const layout = partitionToolbar(width, resolveAction({ actionId: "tools.x11", source: "toolbar" }).enabled);
  const showLabel = layout.mode === "labels";

  function actionItem(actionId: string) {
    const request = { actionId, source: "toolbar" as const };
    return <ActionMenuItem key={actionId} presentation={actionPresentation[actionId]}
      state={resolveAction(request)} onSelect={() => onRunAction(request)} />;
  }
  function visibleItem(id: string) {
    const request = { actionId: id, source: "toolbar" as const };
    const state = resolveAction(request);
    const entry = actionPresentation[id];
    const label = t(entry.labelKey);
    const description = state.reason ? t(actionReasonKeys[state.reason]) : label;
    return (
      <Tooltip key={id} label={state.binding ? `${description} (${state.binding})` : description}>
        <button type="button" data-toolbar-control className="app-toolbar-button" aria-label={label}
          aria-pressed={id in activeActions ? activeActions[id] : undefined}
          aria-disabled={!state.enabled} title={description}
          onClick={() => { if (state.enabled) onRunAction(request); }}>
          <ActionIcon name={entry.icon} />{showLabel ? <span>{label}</span> : null}
        </button>
      </Tooltip>
    );
  }
  return (
    <div ref={measureRef} className="app-toolbar-slot" data-toolbar-mode={layout.mode}>
      <RovingToolbar className="app-toolbar" label={t("actionBar.toolbar")}>
        {layout.visible.map(({ id }) => visibleItem(id))}
        {layout.overflow.length ? (
          <DropdownMenu.Root modal={false}>
            <Tooltip label={t("actionBar.more")}><DropdownMenu.Trigger asChild>
              <button type="button" data-toolbar-control className="app-toolbar-button" aria-label={t("actionBar.more")}>
                <MoreHorizontal className="ui-icon" aria-hidden="true" />
              </button>
            </DropdownMenu.Trigger></Tooltip>
            <DropdownMenu.Portal><DropdownMenu.Content align="end" sideOffset={4} className="dropdown-menu-content app-entry-menu">
              {layout.overflow.map(({ id }) => actionItem(id))}
            </DropdownMenu.Content></DropdownMenu.Portal>
          </DropdownMenu.Root>
        ) : null}
      </RovingToolbar>
    </div>
  );
}
