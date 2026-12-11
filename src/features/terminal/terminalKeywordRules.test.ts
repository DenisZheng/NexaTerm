import { describe, expect, it } from "vitest";
import { compileKeywordMatcher, validateKeywordRules } from "./terminalKeywordRules";
import { findTerminalSemanticTokens, getTerminalSemanticHighlightPalette } from "./terminalSemanticHighlight";

describe("temporary terminal keyword rules", () => {
  it("rejects empty, duplicate, oversized and control-character rules", () => {
    const validate = (...text: string[]) => validateKeywordRules(text.map((value) => ({ text: value, kind: "error" })));
    expect(validate("")).toBe("text");
    expect(validate(" a")).toBe("text");
    expect(validate("x\x1b[31m")).toBe("text");
    expect(validate("x".repeat(65))).toBe("text");
    expect(validate("ſtart", "Start")).toBe("duplicate");
    expect(validate(...Array.from({ length: 25 }, (_, i) => String(i)))).toBe("count");
    expect(validateKeywordRules([{ text: "ok", kind: "blue" }])).toBe("shape");
  });

  it("matches literal punctuation and Unicode case-insensitively without changing offsets", () => {
    const match = compileKeywordMatcher([
      { text: "[err].*", kind: "error" }, { text: "下载", kind: "success" },
      { text: "ss", kind: "warning" }, { text: "SSH", kind: "success" },
    ]);
    expect(findTerminalSemanticTokens("😀[ERR].* 42 下载 ssh", match).map(({ start, end, text, kind }) =>
      [start, end, text, kind])).toEqual([
      [2, 9, "[ERR].*", "error"], [10, 12, "42", "number"], [13, 15, "下载", "success"], [16, 19, "ssh", "success"],
    ]);
    expect(match?.("[err] x")).toEqual([]);
    expect(match?.("ssh ".repeat(100))).toHaveLength(64);
  });

  it("provides high-contrast fallback for midtone terminal backgrounds", () => {
    expect(getTerminalSemanticHighlightPalette({ background: "#777777" }).error).toBe("#000000");
    expect(getTerminalSemanticHighlightPalette({ background: "#111111" }).error).toBe("#FCA5A5");
    expect(getTerminalSemanticHighlightPalette({ background: "#FFFFFF" }).error).toBe("#B91C1C");
  });
});
