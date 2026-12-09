import { describe, expect, it } from "vitest";
import { placePopupMenu } from "./popupMenuPosition";

const viewport = { innerWidth: 1120, innerHeight: 360 };

describe("shared select/combobox menu placement", () => {
  it("includes the surface and search chrome in a short menu", () => {
    const menu = placePopupMenu(
      { width: 250, left: 12, top: 80, bottom: 112 },
      viewport,
      { optionCount: 2, groupCount: 2, searchable: true },
    );
    expect(menu).toEqual({ left: 12, top: 117, maxHeight: 170, width: 250 });
  });

  it("does not push a grouped searchable menu past the bottom in a short window", () => {
    const menu = placePopupMenu(
      { width: 250, left: 12, top: 80, bottom: 112 },
      viewport,
      { optionCount: 30, groupCount: 30, searchable: true },
    );
    expect(menu.top + menu.maxHeight).toBe(348);
  });

  it("flips above and caps an oversized requested width at the viewport gutter", () => {
    const menu = placePopupMenu(
      { width: 280, left: 340, top: 318, bottom: 350 },
      { innerWidth: 620, innerHeight: 360 },
      { optionCount: 4, menuMinWidth: 900 },
    );
    expect(menu).toEqual({ left: 12, top: 157, maxHeight: 156, width: 596 });
  });
});
