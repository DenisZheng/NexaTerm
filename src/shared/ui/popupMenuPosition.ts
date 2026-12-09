export interface MenuPosition {
  left: number;
  maxHeight: number;
  top: number;
  width: number;
}

interface MenuPositionOptions {
  groupCount?: number;
  menuMinWidth?: number;
  optionCount: number;
  searchable?: boolean;
}

export function readMenuPosition(
  trigger: HTMLElement | null,
  options: MenuPositionOptions,
): MenuPosition | null {
  return trigger
    ? placePopupMenu(trigger.getBoundingClientRect(), window, options)
    : null;
}

export function placePopupMenu(
  rect: Pick<DOMRectReadOnly, "width" | "left" | "top" | "bottom">,
  viewport: Pick<Window, "innerWidth" | "innerHeight">,
  { groupCount = 0, menuMinWidth = 0, optionCount, searchable = false }: MenuPositionOptions,
): MenuPosition {
  const viewportPadding = 12;
  const gap = 5;
  const heightLimit = 260;
  const optionHeight = 34;
  // Account for padding, borders, and the search/group chrome without making
  // their sum a minimum height: those labels also need to scroll on short windows.
  const chromeHeight = 20 + groupCount * 22 + (searchable ? 38 : 0);
  const desiredHeight = Math.min(heightLimit, Math.max(1, optionCount) * optionHeight + chromeHeight);
  const spaceBelow = viewport.innerHeight - rect.bottom - viewportPadding - gap;
  const spaceAbove = rect.top - viewportPadding - gap;
  const openAbove = spaceBelow < desiredHeight && spaceAbove > spaceBelow;
  const maxHeight = Math.max(0, Math.min(desiredHeight, openAbove ? spaceAbove : spaceBelow));
  const width = Math.min(Math.max(rect.width, menuMinWidth), Math.max(0, viewport.innerWidth - viewportPadding * 2));

  return {
    left: Math.min(Math.max(viewportPadding, rect.left), Math.max(viewportPadding, viewport.innerWidth - width - viewportPadding)),
    maxHeight,
    top: openAbove ? rect.top - gap - maxHeight : rect.bottom + gap,
    width,
  };
}
