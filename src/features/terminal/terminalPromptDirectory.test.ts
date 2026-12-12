import { expect, it, vi } from "vitest";
import { promptSnapshotLinesToDirectory, resolveTerminalLocateDirectory } from "./terminalPromptDirectory";

it("expands a prompt's tilde with the authenticated server home", () => {
  const home = "/mnt/localhome/fixture";
  expect(promptSnapshotLinesToDirectory(["[fixture@server ~]$"], home)).toBe(home);
  expect(promptSnapshotLinesToDirectory(["fixture@server:~/work$"], home)).toBe(home + "/work");
  expect(promptSnapshotLinesToDirectory(["fixture@server:~$"], null)).toBeNull();
  expect(promptSnapshotLinesToDirectory(["fixture@server:/srv/project$"], home)).toBe("/srv/project");
});

it("prefers a fresh OSC 7 report without pulling an older visible prompt", () => {
  const prompt = vi.fn(() => "/home/old");
  expect(resolveTerminalLocateDirectory("/srv/project", prompt)).toBe("/srv/project");
  expect(prompt).not.toHaveBeenCalled();
  expect(resolveTerminalLocateDirectory(null, prompt)).toBe("/home/old");
});
