/** Keyword rules are in-memory, scoped to a single SSH session. */
export const KEYWORD_RULE_LIMIT = 24;
export const KEYWORD_LENGTH_LIMIT = 64;
export const keywordKinds = ["error", "warning", "success"] as const;
export type KeywordKind = typeof keywordKinds[number];
export interface TerminalKeywordRule { text: string; kind: KeywordKind }
export type KeywordRuleError = "count" | "text" | "duplicate" | "shape";

export function validateKeywordRules(value: unknown): KeywordRuleError | null {
  if (!Array.isArray(value)) return "shape";
  if (value.length > KEYWORD_RULE_LIMIT) return "count";
  const seen = new Set<string>();
  for (const rule of value) {
    if (!rule || typeof rule !== "object" || !keywordKinds.includes(rule.kind)) return "shape";
    if (typeof rule.text !== "string" || !rule.text.trim() || rule.text !== rule.text.trim() || rule.text.length > KEYWORD_LENGTH_LIMIT ||
        /[\p{Cc}\p{Cs}\u2028\u2029]/u.test(rule.text)) return "text";
    const key = rule.text.toLowerCase().replace(/ſ/g, "s").replace(/ς/g, "σ");
    if (seen.has(key)) return "duplicate";
    seen.add(key);
  }
  return null;
}

export function compileKeywordMatcher(rules: readonly TerminalKeywordRule[]) {
  if (!rules.length || validateKeywordRules(rules)) return undefined;
  const ordered = [...rules].sort((a, b) => b.text.length - a.text.length);
  // Only escaped literals in this alternation; user input cannot add regex operators.
  const escaped = ordered.map(({ text }) => "(" + text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&") + ")");
  const pattern = new RegExp(escaped.join("|"), "giu");
  return (text: string) => {
    const matches: Array<{ kind: KeywordKind; start: number; end: number; text: string; priority: number }> = [];
    for (const match of text.matchAll(pattern)) {
      const index = match.findIndex((value, offset) => offset > 0 && value !== undefined) - 1;
      matches.push({ kind: ordered[index].kind, start: match.index, end: match.index + match[0].length,
        text: match[0], priority: 110 });
      if (matches.length >= 64) break;
    }
    return matches;
  };
}
