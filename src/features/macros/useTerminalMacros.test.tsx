// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { setLocalePreference } from "../../shared/i18n";
import { terminalWrite } from "../../shared/tauri/commands";
import type { MultiExecTarget } from "../workspace/multiExec/targets";
import { useTerminalMacros } from "./useTerminalMacros";

vi.mock("../../shared/tauri/runtime", () => ({ hasTauriRuntime: () => true }));
vi.mock("../../shared/tauri/commands", () => ({ terminalWrite: vi.fn(async () => {}) }));
const target = (tabId: string, sessionId = tabId): MultiExecTarget => ({
  tabId, sessionId, key: "ssh:" + tabId, kind: "ssh", ownerId: "same-saved-profile",
  binding: { kind: "ssh", tabId }, title: "Pane " + tabId,
});
const a = target("A"), b = target("B");
const send = vi.fn(async (_target: MultiExecTarget) => true);
const openSender = vi.fn();
const focus = vi.fn();

function Harness({ bLive = b }: { bLive?: MultiExecTarget }) {
  const targets = [a, bLive];
  const macros = useTerminalMacros((key) => targets.find((item) => item.key === key) ?? null, targets, openSender);
  return <>
    <button type="button" onClick={() => macros.open(b.key, bLive.sessionId, "record", focus)}>Record B</button>
    <button type="button" onClick={() => void macros.record("pwd", send)}>Send fixture</button>
    <button type="button" onClick={() => void macros.record("passwd", send)}>Attempt authentication</button>
    <button type="button" onClick={() => macros.reviewCapture(focus)}>Review B</button>
    <p role="status">{macros.hint}</p>
    {macros.dialog}
  </>;
}

beforeEach(() => { vi.clearAllMocks(); setLocalePreference("en"); });
afterEach(cleanup);

it("locks capture and reviewed replay to the right-clicked pane of the same profile", async () => {
  render(<Harness />);
  fireEvent.click(screen.getByRole("button", { name: "Record B" }));
  expect(screen.getByRole("dialog").textContent).toMatch(/Pane B.*Terminal typing and output are excluded/);
  expect(openSender).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Start new recording" }));
  expect(openSender).toHaveBeenCalledExactlyOnceWith(b);
  fireEvent.click(screen.getByRole("button", { name: "Send fixture" }));
  await waitFor(() => expect(screen.getByRole("status").textContent).toContain("1 steps"));
  expect(send).toHaveBeenCalledExactlyOnceWith(b);
  fireEvent.click(screen.getByRole("button", { name: "Review B" }));
  expect((await screen.findByRole<HTMLInputElement>("textbox", { name: "Command" })).value).toBe("pwd");
  fireEvent.click(screen.getByRole("button", { name: "Preview macro" }));
  expect(screen.getByRole("dialog").textContent).toContain("Pane B");
  expect(screen.getByRole("dialog").textContent).not.toContain("Pane A");
  expect(terminalWrite).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Confirm replay" }));
  await waitFor(() => expect(terminalWrite).toHaveBeenCalledExactlyOnceWith("B", "pwd\r"));
});

it("rejects recording confirmation if the pane reconnected while the dialog was open", () => {
  const view = render(<Harness />);
  fireEvent.click(screen.getByRole("button", { name: "Record B" }));
  view.rerender(<Harness bLive={target("B", "replacement")} />);
  fireEvent.click(screen.getByRole("button", { name: "Start new recording" }));
  expect(screen.getByRole("alert").textContent).toContain("source session changed");
  expect(openSender).not.toHaveBeenCalled();
  expect(send).not.toHaveBeenCalled();
});

it("does not dispatch or record a suspected authentication command", () => {
  render(<Harness />);
  fireEvent.click(screen.getByRole("button", { name: "Record B" }));
  fireEvent.click(screen.getByRole("button", { name: "Start new recording" }));
  fireEvent.click(screen.getByRole("button", { name: "Attempt authentication" }));
  expect(screen.getByRole("status").textContent).toContain("was not sent");
  expect(send).not.toHaveBeenCalled();
});
