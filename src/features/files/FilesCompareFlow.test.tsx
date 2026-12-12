// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useEffect, useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { FilesCompareFlow } from "./FilesCompareFlow";
import type { RemoteFileCompareRequest } from "../editor/RemoteFileCompareDialog";
import { COMPARISON_TEXT_BYTES, isAbsoluteComparisonPath, readLocalComparisonText } from "./remoteFileComparison";
import { setLocalePreference } from "../../shared/i18n";

vi.mock("../editor/RemoteFileCompareDialog", () => ({
  RemoteFileCompareDialog: ({ request }: { request: RemoteFileCompareRequest }) => {
    const [output, setOutput] = useState("");
    useEffect(() => {
      void request.load().then(
        (pair) => setOutput([pair.original, pair.modified].join(" vs ")),
        (error: Error) => setOutput(error.message),
      );
    }, [request]);
    return <output aria-label={request.modifiedLabel}>{output}</output>;
  },
}));

afterEach(cleanup);
function launch(readRemote = vi.fn(async (path: string) => "text:" + path)) {
  setLocalePreference("en");
  render(<FilesCompareFlow path="/etc/a.conf" connectionName="Fixture" readRemote={readRemote}
    onClose={vi.fn()} onReturnFocus={vi.fn()} />);
  return readRemote;
}

function localFile(name: string, bytes: Uint8Array<ArrayBuffer>) {
  const file = new File([bytes], name);
  Object.defineProperty(file, "arrayBuffer", { value: async () => bytes.buffer });
  return file;
}

describe("read-only Files comparison", () => {
  it("starts only after confirmation, with two exact absolute remote paths", async () => {
    const readRemote = launch();
    const path = screen.getByRole("textbox", { name: "Absolute remote path" });
    const submit = screen.getByRole<HTMLButtonElement>("button", { name: "Compare" });
    fireEvent.change(path, { target: { value: "etc/b.conf" } });
    expect(submit.disabled).toBe(true);
    fireEvent.change(path, { target: { value: "/folder/配置 文件.conf" } });
    expect(readRemote).not.toHaveBeenCalled();
    fireEvent.click(submit);
    await screen.findByText("text:/etc/a.conf vs text:/folder/配置 文件.conf");
    expect(readRemote.mock.calls).toEqual([["/etc/a.conf"], ["/folder/配置 文件.conf"]]);
  });

  it("reads only one remote file when comparing an explicit local selection", async () => {
    const readRemote = launch();
    fireEvent.click(screen.getByRole("radio", { name: "Local file" }));
    fireEvent.change(screen.getByLabelText("Choose local UTF-8 text"), {
      target: { files: [localFile("fixture.txt", new TextEncoder().encode("本地"))] },
    });
    fireEvent.click(screen.getByRole("button", { name: "Compare" }));
    await screen.findByText("text:/etc/a.conf vs 本地");
    expect(readRemote.mock.calls).toEqual([["/etc/a.conf"]]);
  });

  it("rejects bad local encoding before reading the remote file", async () => {
    const readRemote = launch();
    fireEvent.click(screen.getByRole("radio", { name: "Local file" }));
    fireEvent.change(screen.getByLabelText("Choose local UTF-8 text"), {
      target: { files: [localFile("bad.txt", new Uint8Array([0xff]))] },
    });
    fireEvent.click(screen.getByRole("button", { name: "Compare" }));
    await waitFor(() => expect(screen.getByLabelText("Local: bad.txt").textContent).toMatch(/not valid UTF-8/));
    expect(readRemote).not.toHaveBeenCalled();
  });

  it("rejects control characters, NUL data and oversized local files", async () => {
    expect(isAbsoluteComparisonPath("/a\nb")).toBe(false);
    expect(isAbsoluteComparisonPath("/a\x1b")).toBe(false);
    const arrayBuffer = vi.fn(async () => new Uint8Array([0]).buffer);
    await expect(readLocalComparisonText({ size: COMPARISON_TEXT_BYTES + 1, arrayBuffer })).rejects.toThrow("size");
    expect(arrayBuffer).not.toHaveBeenCalled();
    await expect(readLocalComparisonText({ size: 1, arrayBuffer })).rejects.toThrow("binary");
  });
});
