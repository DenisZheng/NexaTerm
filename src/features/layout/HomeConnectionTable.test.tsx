// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { t } from "../../shared/i18n";
import { buildTemporaryConnectionProfile } from "../connections/quickConnect";
import { HomeConnectionTable } from "./HomeConnectionTable";

afterEach(cleanup);
const fixture = { ...buildTemporaryConnectionProfile("fixture", {
  host: "example.invalid", port: 22, canonicalAddress: "ssh://example.invalid:22",
}), name: "Fixture host" };

it("associates all saved-connection columns and keeps one Tab stop for opening a row", () => {
  const onConnect = vi.fn(), onEdit = vi.fn(), onDelete = vi.fn();
  render(<HomeConnectionTable rows={[fixture]} latencyByConnectionId={{}} loading={false}
    error={null} onConnect={onConnect} onEdit={onEdit} onDelete={onDelete} />);
  const table = within(screen.getByRole("table", { name: t("connectionHome.tableAria") }));
  expect(table.getAllByRole("columnheader")).toHaveLength(6);
  const row = within(table.getAllByRole("row")[1]);
  expect(row.getAllByRole("cell")).toHaveLength(6);
  const name = row.getByRole("button", { name: t("connectionHome.open", { name: fixture.name }) });
  const play = row.getByRole("button", { name: t("connectionHome.connect", { name: fixture.name }) });
  expect(name.tabIndex).toBe(0);
  expect(play.tabIndex).toBe(-1);
  fireEvent.click(name);
  fireEvent.click(play);
  expect(onConnect.mock.calls).toEqual([[fixture], [fixture]]);
  fireEvent.click(row.getByRole("button", { name: t("connectionHome.edit", { name: fixture.name }) }));
  fireEvent.click(row.getByRole("button", { name: t("connectionHome.delete", { name: fixture.name }) }));
  expect(onEdit).toHaveBeenCalledWith(fixture);
  expect(onDelete).toHaveBeenCalledWith(fixture);
});

it("announces a connection loading error in a six-column spanning cell", () => {
  render(<HomeConnectionTable rows={[]} latencyByConnectionId={{}} loading={false}
    error="Fixture error" onConnect={vi.fn()} onEdit={vi.fn()} onDelete={vi.fn()} />);
  expect(screen.getByRole("alert").textContent).toBe("Fixture error");
  expect(screen.getByRole("cell").getAttribute("colspan")).toBe("6");
});
