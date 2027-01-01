import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { dismissTopLayer } from "@lettuceai/crisp";
import { createMemoryHistory } from "@tanstack/react-router";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { AppUiStateUpdateRequest, JobView_Serialize } from "@/api/generated/bindings";
import { createMockTransport, mockAppStatus } from "@/api/mock-transport";
import { App } from "@/app/bootstrap/App";
import { createAppRuntime } from "@/app/bootstrap/runtime";
import { createTestI18n } from "@/shared/testing/i18n";

vi.mock("@/api/window-controls", () => ({
  createWindowController: vi.fn().mockResolvedValue(null),
}));

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const ok = <T,>(data: T) => ({ status: "ok" as const, data });

const importJob: JobView_Serialize = {
  id: "import",
  kind: "backup_restore",
  subject: { type: "none" } as unknown as JobView_Serialize["subject"],
  subject_detail: null,
  state: "succeeded",
  progress: { current: 1, total: 1, unit: null, label_code: "switch", bytes_per_second: null },
  created_at: 0,
  updated_at: 0,
  failure: null,
  result: null,
};

async function reachDone(job = importJob) {
  const updates: AppUiStateUpdateRequest[] = [];
  const transport = createMockTransport({
    calls: {
      appStatus: () => ok({ ...mockAppStatus, legacy_state: { type: "ready" } as never }),
      appUiStateUpdate: (request) => {
        updates.push(request);
        return ok({ state: { ...mockAppStatus.ui_state, ...request.patch } } as never);
      },
      legacyDatabaseImport: () => ok({ job_id: importJob.id }),
      settingsGet: () => ok({ global: { dynamic_memory: { enabled: false } } } as never),
      embeddingStatus: () => ok([]),
      conversationsList: () => ok({ items: [], next_cursor: null }),
    },
    streams: { jobWatch: () => ok(job) },
  });
  const runtime = await createAppRuntime({
    transport,
    history: createMemoryHistory({ initialEntries: ["/welcome-back"] }),
    i18n: await createTestI18n("en"),
  });
  await act(async () => {
    render(<App runtime={runtime} />);
  });
  fireEvent.click(await screen.findByRole("button", { name: "Migrate data" }, { timeout: 8_000 }));
  await screen.findByRole("heading", { name: "You're all set." }, { timeout: 8_000 });
  return { updates };
}

const heading = (name: string) => screen.findByRole("heading", { name }, { timeout: 8_000 });
const press = (name: string) => fireEvent.click(screen.getByRole("button", { name }));

describe("welcome after Welcome back", () => {
  it("walks the 3.0 pages with the app's own screens, opens every change and finishes like the done step", async () => {
    const { updates } = await reachDone();

    press("See what's new");
    await heading("We redesigned everything.");
    expect(screen.queryByRole("button", { name: "Open LettuceAI" })).toBeNull();

    press("See what's new");
    await heading("Groups can do it all now.");
    expect(await screen.findByText("The northern gate")).toBeTruthy();
    expect(screen.getAllByText("DeepSeek V3").length).toBeGreaterThan(0);

    press("Back");
    await heading("We redesigned everything.");
    press("See what's new");
    await heading("Groups can do it all now.");

    press("Next");
    await heading("Companion group chats.");
    press("Next");
    await heading("Make a character by talking.");
    expect(await screen.findByText("Review changes")).toBeTruthy();
    press("Next");
    await heading("Our own models.");
    expect(await screen.findByText("Thymos")).toBeTruthy();
    expect(screen.getByText("Eidos")).toBeTruthy();
    press("Next");
    await heading("Lorebooks that understand sentences.");
    expect(await screen.findByText("House Welan")).toBeTruthy();

    press("Next");
    await heading("You're ready.");
    const everyChange = () => fireEvent.click(screen.getByRole("button", { name: /Read every change/ }));

    everyChange();
    await heading("Everything in 3.0");
    fireEvent.click(screen.getByRole("button", { name: "What's new" }));
    await waitFor(() => expect(screen.queryByRole("heading", { name: "Everything in 3.0" })).toBeNull());

    everyChange();
    await heading("Everything in 3.0");
    act(() => {
      expect(dismissTopLayer()).toBe(true);
    });
    await waitFor(() => expect(screen.queryByRole("heading", { name: "Everything in 3.0" })).toBeNull());

    act(() => {
      expect(dismissTopLayer()).toBe(true);
    });
    await heading("Lorebooks that understand sentences.");
    press("Next");
    await heading("You're ready.");

    expect(updates).toHaveLength(1);
    press("Open LettuceAI");
    await waitFor(() => expect(updates).toHaveLength(2));
    expect(updates[1]!.patch).toMatchObject({ onboarding: { completed: true } });
  }, 40_000);

  it("still opens the app straight from the done step", async () => {
    const { updates } = await reachDone();
    press("Open LettuceAI");
    await waitFor(() => expect(updates).toHaveLength(2));
    expect(updates[1]!.patch).toMatchObject({ onboarding: { completed: true } });
  }, 20_000);

  it("names what could not be brought over", async () => {
    await reachDone({
      ...importJob,
      result: {
        type: "backup_restored",
        kept_file: "old.db",
        warnings: [
          { type: "left_out", record: "chats", count: 2 },
          { type: "left_out", record: "files", count: 5 },
        ],
      },
    });
    expect(screen.getByText("Could not be brought over: Chats: 2, Files: 5")).toBeTruthy();
    expect(screen.queryByText("Everything is where you left it.")).toBeNull();
  }, 20_000);
});

describe("a move that fails", () => {
  it("shows the logged reason and copies it", async () => {
    const reason = "Plan(Compatibility(InvalidSeal))";
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", Object.assign(Object.create(navigator), { clipboard: { writeText } }));
    const transport = createMockTransport({
      calls: {
        appStatus: () => ok({ ...mockAppStatus, legacy_state: { type: "ready" } as never }),
        legacyDatabaseImport: () => ok({ job_id: importJob.id }),
        logsList: () => ok({ files: ["today.log"] }),
        logQuery: () => ok({ lines: [{ index: 0, position: 0, raw: `[t] WARN jobs | the legacy restore failed job_id=import error=${reason}` }, { index: 1, position: 1, raw: "[t] WARN jobs | backup job settled as failed job_id=import" }], matches: [{ index: 0, position: 0 }, { index: 1, position: 1 }] } as never),
      },
      streams: { jobWatch: () => ok({ ...importJob, state: "failed" }) },
    });
    const runtime = await createAppRuntime({
      transport,
      history: createMemoryHistory({ initialEntries: ["/welcome-back"] }),
      i18n: await createTestI18n("en"),
    });
    await act(async () => {
      render(<App runtime={runtime} />);
    });
    fireEvent.click(await screen.findByRole("button", { name: "Migrate data" }, { timeout: 8_000 }));
    expect(await screen.findByText(reason, undefined, { timeout: 8_000 })).toBeTruthy();
    fireEvent.click(await screen.findByRole("button", { name: "Copy error details" }, { timeout: 8_000 }));
    await screen.findByRole("button", { name: "Details copied" }, { timeout: 8_000 });
    expect(writeText).toHaveBeenCalledWith(reason);
    vi.unstubAllGlobals();
  }, 30_000);
});
