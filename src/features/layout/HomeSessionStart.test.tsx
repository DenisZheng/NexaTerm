// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { setLocalePreference } from "../../shared/i18n";
import { HomeSessionStart } from "./HomeSessionStart";

beforeEach(() => setLocalePreference("en"));
afterEach(cleanup);
function setup() {
  const onQuickConnect = vi.fn();
  render(<HomeSessionStart onQuickConnect={onQuickConnect} />);
  return { onQuickConnect };
}

describe("Home session entry", () => {
  it("prevents duplicate starts while pending and preserves the address on a failed start", async () => {
    const { onQuickConnect } = setup();
    let rejectStart!: (error: Error) => void;
    onQuickConnect.mockImplementation(() => new Promise<void>((_, reject) => { rejectStart = reject; }));
    const input = screen.getByRole("textbox");
    fireEvent.change(input, { target: { value: "tester@example.invalid" } });
    fireEvent.submit(input.closest("form")!);
    fireEvent.submit(input.closest("form")!);
    expect(onQuickConnect).toHaveBeenCalledTimes(1);
    await act(async () => rejectStart(new Error("private-fixture-detail")));
    expect((input as HTMLInputElement).value).toBe("tester@example.invalid");
    expect(screen.getByRole("alert").textContent).toContain("Could not open");
    expect(screen.queryByText("private-fixture-detail")).toBeNull();
  });
  it("submits one parsed temporary target without saving a profile", async () => {
    const { onQuickConnect } = setup();
    const input = screen.getByRole("textbox", { name: "Temporary SSH" });
    fireEvent.change(input, { target: { value: "ssh://tester@example.invalid:2222" } });
    fireEvent.submit(input.closest("form")!);
    expect(onQuickConnect).toHaveBeenCalledExactlyOnceWith({
      canonicalAddress: "ssh://tester@example.invalid:2222", host: "example.invalid", port: 2222, username: "tester",
    });
    await waitFor(() => expect((input as HTMLInputElement).value).toBe(""));
  });
  it.each(["ssh://tester:password@example.invalid", "ssh://tester@example.invalid:99999", "ssh tester@example.invalid"])(
    "does not execute an invalid address: %s", (address) => {
      const { onQuickConnect } = setup();
      const input = screen.getByRole("textbox");
      fireEvent.change(input, { target: { value: address } });
      fireEvent.submit(input.closest("form")!);
      expect(onQuickConnect).not.toHaveBeenCalled();
      expect(screen.getByRole("alert")).toBeDefined();
      expect((screen.getByRole("button", { name: "Connect" }) as HTMLButtonElement).disabled).toBe(true);
    },
  );
  it("keeps temporary SSH explicit and preserves its draft when changing language", () => {
    setup();
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "tester@example.invalid" } });
    expect(screen.queryByRole("button", { name: "New saved session" })).toBeNull();
    act(() => setLocalePreference("zh-CN"));
    expect((screen.getByRole("textbox", { name: "临时 SSH" }) as HTMLInputElement).value).toBe("tester@example.invalid");
    expect(screen.getByRole("button", { name: "连接" })).toBeDefined();
    act(() => setLocalePreference("en"));
    expect(screen.queryByRole("button", { name: "Local terminal" })).toBeNull();
  });
});
