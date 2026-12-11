// @vitest-environment jsdom
import { useState } from "react";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { RemoteFileCompareDialog } from "./RemoteFileCompareDialog";

const { model, setModel, disposeDiff, createDiff } = vi.hoisted(() => {
  const setModel = vi.fn(), disposeDiff = vi.fn();
  return {
    setModel, disposeDiff, model: vi.fn((content: string, language: string) => ({ content, language, dispose: vi.fn() })),
    createDiff: vi.fn(() => ({ setModel, dispose: disposeDiff })),
  };
});
vi.mock("./monacoWorkers", () => ({}));
vi.mock("monaco-editor", () => ({ editor: { createModel: model, createDiffEditor: createDiff } }));

beforeEach(() => vi.clearAllMocks());
afterEach(cleanup);
const fixture = { path: "/fixture/config.json", connectionName: "Fixture connection", draft: '{"draft":true}', originalLabel: "Remote fixture", modifiedLabel: "Draft fixture" };

function mount(readRemote: () => Promise<string>) {
  return render(<RemoteFileCompareDialog request={{ ...fixture, load: async () => ({ original: await readRemote(), modified: fixture.draft }) }} onClose={vi.fn()}
    onReturnFocus={vi.fn()} fontFamily="monospace" fontSize={14} />);
}

it("uses the latest remote content and an independent read-only draft and releases both models", async () => {
  const readRemote = vi.fn().mockResolvedValue('{"remote":true}');
  const view = mount(readRemote);
  expect(screen.getByRole("dialog")).toBeTruthy();
  await waitFor(() => expect(setModel).toHaveBeenCalledOnce());
  expect(readRemote).toHaveBeenCalledOnce();
  expect(model.mock.calls).toEqual([['{"remote":true}', "json"], [fixture.draft, "json"]]);
  expect(createDiff).toHaveBeenCalledWith(expect.any(HTMLElement), expect.objectContaining({
    originalEditable: false, readOnly: true,
  }));
  view.unmount();
  for (const result of model.mock.results) expect(result.value.dispose).toHaveBeenCalledOnce();
  expect(disposeDiff).toHaveBeenCalledOnce();
});

it("reports a read failure without manufacturing a comparison", async () => {
  mount(async () => { throw new Error("Fixture access denied"); });
  expect((await screen.findByRole("alert")).textContent).toContain("Fixture access denied");
  expect(model).not.toHaveBeenCalled();
});

it("ignores a read that resolves after closing", async () => {
  let resolve!: (value: string) => void;
  const { unmount } = mount(() => new Promise<string>((finish) => { resolve = finish; }));
  expect(screen.getByRole("status")).toBeTruthy();
  unmount();
  await act(async () => { resolve("late"); });
  expect(createDiff).not.toHaveBeenCalled();
});

it("restores focus through the close callback", async () => {
  const returnFocus = vi.fn();
  function Harness() {
    const [open, setOpen] = useState(true);
    return open ? <RemoteFileCompareDialog request={{ ...fixture, load: async () => ({ original: "remote", modified: fixture.draft }) }}
      onClose={() => setOpen(false)} onReturnFocus={returnFocus} fontFamily="monospace" fontSize={14} /> : null;
  }
  render(<Harness />);
  fireEvent.keyDown(screen.getByRole("dialog"), { key: "Escape" });
  await waitFor(() => expect(returnFocus).toHaveBeenCalledOnce());
});
