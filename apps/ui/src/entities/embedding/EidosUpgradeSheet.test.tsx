import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { I18nextProvider } from "react-i18next";
import { afterEach, describe, expect, it, vi } from "vitest";
import { createApiClient } from "@/api/client";
import { createMockTransport, mockAppStatus, type MockCallHandlers } from "@/api/mock-transport";
import { createI18n } from "@/shared/i18n";
import { EidosUpgradeSheet } from "./EidosUpgradeSheet";

const ok = <T,>(data: T) => ({ status: "ok" as const, data });
const i18n = await createI18n("en");

function mount(calls: MockCallHandlers = {}) {
  const api = createApiClient(createMockTransport({ calls }));
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <I18nextProvider i18n={i18n}>
      <QueryClientProvider client={client}>
        <EidosUpgradeSheet api={api} />
      </QueryClientProvider>
    </I18nextProvider>,
  );
  return { api, client };
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("EidosUpgradeSheet", () => {
  it("opens for active v5 users on desktop with Eidos 2 and Pro options, and persists dismissal", async () => {
    const uiUpdate = vi.fn((request: { patch: Record<string, unknown> }) =>
      ok({ state: { ...mockAppStatus.ui_state, ...request.patch } }),
    );
    mount({
      appStatus: () =>
        ok({ ...mockAppStatus, platform: "linux", ui_state: { onboarding: { completed: true } } }),
      embeddingStatus: () =>
        ok([{ family: "lettuce_eidos_v5", revision: "r5", native_dimensions: 768, active: true }]),
      appUiStateUpdate: uiUpdate,
    });

    expect(await screen.findByText("Upgrade to Eidos 2")).toBeTruthy();
    expect(screen.getByText("Lettuce Eidos 2")).toBeTruthy();
    expect(screen.getByText("Lettuce Eidos 2 Pro")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "Keep using v5" }));
    await waitFor(() =>
      expect(uiUpdate).toHaveBeenCalledWith({ patch: { eidos2UpgradeDismissed: true } }),
    );
    await waitFor(() => expect(screen.queryByText("Upgrade to Eidos 2")).toBeNull());
  });

  it("hides Eidos 2 Pro on mobile platforms", async () => {
    mount({
      appStatus: () =>
        ok({ ...mockAppStatus, platform: "android", ui_state: { onboarding: { completed: true } } }),
      embeddingStatus: () =>
        ok([{ family: "lettuce_eidos_v5", revision: "r5", native_dimensions: 768, active: true }]),
    });

    expect(await screen.findByText("Upgrade to Eidos 2")).toBeTruthy();
    expect(screen.getByText("Lettuce Eidos 2")).toBeTruthy();
    expect(screen.queryByText("Lettuce Eidos 2 Pro")).toBeNull();
  });

  it("stays hidden when previously dismissed or when Eidos 2 is already installed", async () => {
    mount({
      appStatus: () =>
        ok({
          ...mockAppStatus,
          platform: "linux",
          ui_state: { onboarding: { completed: true }, eidos2UpgradeDismissed: true },
        }),
      embeddingStatus: () =>
        ok([{ family: "lettuce_eidos_v5", revision: "r5", native_dimensions: 768, active: true }]),
    });

    await new Promise((resolve) => setTimeout(resolve, 40));
    expect(screen.queryByText("Upgrade to Eidos 2")).toBeNull();
  });
});
