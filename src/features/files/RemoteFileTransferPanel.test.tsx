// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { t } from "../../shared/i18n";
import { RemoteFileTransferPanel } from "./RemoteFileTransferPanel";
import { remoteFileTransferStore } from "./remoteFileTransferStore";
import type { RemoteFileTransferItem } from "./remoteFileTransferTypes";

afterEach(() => {
  cleanup();
  remoteFileTransferStore.setState({ items: [] });
});

it("does not present a guessed percentage in the summary, progress bar or detail", () => {
  const item: RemoteFileTransferItem = {
    id: "fixture", direction: "download", kind: "file", name: "fixture.txt",
    stage: "downloading", remotePath: "/fixture.txt", status: "running",
    createdAt: 1, startedAt: 1, progress: 17, progressIndeterminate: true,
    connectionId: null, ownerInstanceId: null,
    error: null, progressDetail: null, retry: null, speedText: null,
  };
  remoteFileTransferStore.setState({ items: [item] });
  const fn = vi.fn();
  render(<RemoteFileTransferPanel onCancel={fn} onCopyPath={fn} onRemove={fn} onRetry={fn}
    onOpenLocalPath={fn} onRevealLocalPath={fn} />);
  fireEvent.click(screen.getByRole("button", { name: t("files.transfer.expand") }));
  expect(screen.getByRole("progressbar").hasAttribute("aria-valuenow")).toBe(false);
  expect(screen.getAllByText(t("files.transfer.progressUnknown"))).toHaveLength(2);
  expect(screen.queryByText("17%")).toBeNull();
});
