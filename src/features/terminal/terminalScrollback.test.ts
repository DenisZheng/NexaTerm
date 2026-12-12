import type { IBuffer, IBufferLine } from "@xterm/xterm";
import { describe, expect, it } from "vitest";

import { snapshotTerminalScrollback } from "./terminalScrollback";

function buffer(rows: readonly [text: string, wrapped?: boolean][]): Pick<IBuffer, "getLine" | "length"> {
  return {
    length: rows.length,
    getLine(index) {
      const row = rows[index];
      if (!row) return undefined;
      return { isWrapped: row[1] ?? false, translateToString: () => row[0] } as IBufferLine;
    },
  };
}

describe("terminal scrollback snapshot", () => {
  it("exports only the chosen pane, joins soft-wrap rows and retains an intentional blank line", () => {
    const selected = buffer([["hello "], ["世界", true], [""], ["next"], [""], [""]]);
    const otherPane = buffer([["second pane output"]]);
    expect(snapshotTerminalScrollback(selected)).toEqual({ kind: "text", text: "hello 世界\n\nnext" });
    expect(snapshotTerminalScrollback(otherPane)).toEqual({ kind: "text", text: "second pane output" });
  });

  it("rejects UTF-8 output over the byte limit without substituting partial text", () => {
    const selected = buffer([["界"], ["A"]]);
    expect(snapshotTerminalScrollback(selected, 5)).toEqual({ kind: "text", text: "界\nA" });
    expect(snapshotTerminalScrollback(selected, 4)).toEqual({ kind: "too-large" });
  });

  it("reports no export for blank and missing buffers", () => {
    expect(snapshotTerminalScrollback(buffer([[""], [""]]))).toEqual({ kind: "empty" });
    expect(snapshotTerminalScrollback(undefined)).toEqual({ kind: "empty" });
  });
});
