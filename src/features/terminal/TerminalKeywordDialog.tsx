import { useId, useRef, useState } from "react";
import { useI18n } from "../../shared/i18n";
import { AppSelect } from "../../shared/ui/AppSelect";
import { WorkflowDialog } from "../../shared/ui/WorkflowDialog";
import { KEYWORD_LENGTH_LIMIT, KEYWORD_RULE_LIMIT, keywordKinds, validateKeywordRules, type TerminalKeywordRule } from "./terminalKeywordRules";

export function TerminalKeywordDialog({ title, rules, onApply, onClose, onReturnFocus }: {
  title: string;
  rules: readonly TerminalKeywordRule[];
  onApply(rules: readonly TerminalKeywordRule[]): void;
  onClose(): void;
  onReturnFocus(): void;
}) {
  const { t } = useI18n();
  const formId = useId();
  const errorRef = useRef<HTMLParagraphElement>(null);
  const [nextId, setNextId] = useState(rules.length);
  const [draft, setDraft] = useState(() => rules.map((rule, id) => ({ ...rule, id })));
  const [submitted, setSubmitted] = useState(false);
  const values = draft.map(({ text, kind }) => ({ text, kind }));
  const error = validateKeywordRules(values);
  const update = (id: number, value: Partial<TerminalKeywordRule>) =>
    setDraft((previous) => previous.map((rule) => rule.id === id ? { ...rule, ...value } : rule));
  return <WorkflowDialog title={t("terminal.keywords.title")} description={t("terminal.display.scope", { title })}
    onClose={onClose} onReturnFocus={onReturnFocus} actions={<>
      <button type="button" disabled={!draft.length} onClick={() => setDraft([])}>{t("terminal.keywords.clear")}</button>
      <button type="button" onClick={onClose}>{t("common.cancel")}</button>
      <button type="button" className="primary-button" onClick={() => {
        setSubmitted(true);
        if (!error) onApply(values);
        else requestAnimationFrame(() => errorRef.current?.focus());
      }}>{t("terminal.display.apply")}</button>
    </>}>
    <p className="dialog-subtitle">{t("terminal.keywords.help", { count: KEYWORD_RULE_LIMIT })}</p>
    {submitted && error && <p ref={errorRef} tabIndex={-1} role="alert" className="dialog-subtitle">
      {t(error === "duplicate" ? "terminal.keywords.duplicate" : "terminal.keywords.invalid", { length: KEYWORD_LENGTH_LIMIT })}
    </p>}
    {draft.map(({ text, kind, id }, i) => {
      const label = t("terminal.keywords.text", { index: i + 1 });
      const color = t("terminal.keywords.color", { index: i + 1 });
      return <div className="remote-file-name-field" key={id}>
        <label htmlFor={`${formId}-${id}`}>{label}</label>
        <input id={`${formId}-${id}`} type="text" value={text} maxLength={KEYWORD_LENGTH_LIMIT}
          onChange={(event) => update(id, { text: event.currentTarget.value })} />
        <span>{color}</span>
        <AppSelect ariaLabel={color} value={kind} options={keywordKinds.map((value) => ({
          value, label: t(`terminal.keywords.${value}`),
        }))} onChange={(value) => {
          const chosen = keywordKinds.find((entry) => entry === value);
          if (chosen) update(id, { kind: chosen });
        }} />
        <button type="button" className="text-tool-button" onClick={() =>
          setDraft((previous) => previous.filter((rule) => rule.id !== id))}>
          {t("terminal.keywords.remove", { index: i + 1 })}
        </button>
      </div>;
    })}
    <button type="button" className="text-tool-button" disabled={draft.length >= KEYWORD_RULE_LIMIT} onClick={() => {
      setDraft((previous) => [...previous, { text: "", kind: "error", id: nextId }]);
      setNextId((previous) => previous + 1);
    }}>{t("terminal.keywords.add")}</button>
  </WorkflowDialog>;
}
