import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ListChoiceGroup, ListChoiceRow } from "@lettuceai/crisp";

afterEach(cleanup);

describe("choice rows", () => {
  it("moves focus with the arrow keys past disabled rows and picks only on a press", () => {
    const pick = vi.fn<(id: string) => void>();
    render(
      <ListChoiceGroup label={"Format"}>
        <ListChoiceRow selected title={"Native"} onClick={() => pick("native")} />
        <ListChoiceRow selected={false} disabled title={"JSON"} onClick={() => pick("json")} />
        <ListChoiceRow selected={false} title={"XML"} onClick={() => pick("xml")} />
      </ListChoiceGroup>,
    );
    expect(screen.getByRole("radiogroup", { name: "Format" })).toBeTruthy();
    const native = screen.getByRole("radio", { name: "Native", checked: true });
    const xml = screen.getByRole("radio", { name: "XML", checked: false });
    native.focus();
    fireEvent.keyDown(native, { key: "ArrowDown" });
    expect(document.activeElement).toBe(xml);
    fireEvent.keyDown(xml, { key: "ArrowDown" });
    expect(document.activeElement).toBe(native);
    fireEvent.keyDown(native, { key: "End" });
    expect(document.activeElement).toBe(xml);
    expect(pick).not.toHaveBeenCalled();
    fireEvent.click(xml);
    expect(pick).toHaveBeenCalledExactlyOnceWith("xml");
  });
});
