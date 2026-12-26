import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { createMemoryHistory } from "@tanstack/react-router";
import { afterEach, describe, expect, it, vi } from "vitest";
import { toast } from "@lettuceai/crisp";
import type { ConversationSummary } from "@/api/generated/bindings";
import { createMockTransport, mockAppStatus, type MockTransportOptions } from "@/api/mock-transport";
import { App } from "@/app/bootstrap/App";
import { createAppRuntime } from "@/app/bootstrap/runtime";
import { createTestI18n } from "@/shared/testing/i18n";

vi.mock("@/api/window-controls", () => ({ createWindowController: vi.fn().mockResolvedValue(null) }));

const backButton = vi.hoisted(() => ({ press: null as ((canGoBack: boolean) => void) | null, exit: vi.fn() }));
vi.mock("@/api/back-button", () => ({
  createBackButton: vi.fn(async (platform: string) => platform === "android" ? {
    listen: async (onBack: (canGoBack: boolean) => void) => {
      backButton.press = onBack;
      return () => { backButton.press = null; };
    },
    exit: async () => backButton.exit(),
  } : null),
}));

const ui_state = { onboarding: { completed: true } };

function chat(id: string, title: string, updatedAt: number): ConversationSummary {
  return {
    id, kind: "direct", title, avatars: [], background: null, revision: 1, last_message_preview: null, updated_at: updatedAt,
    archived: false, source: { type: "direct", character_id: "c1" }, message_count: 1, missing_models: [],
  } as unknown as ConversationSummary;
}

async function renderShell(options: MockTransportOptions = {}, uiState: Record<string, unknown> = ui_state, path = "/") {
  const runtime = await createAppRuntime({
    transport: createMockTransport({
      ...options,
      calls: {
        appStatus: () => ({ status: "ok", data: { ...mockAppStatus, ui_state: uiState } }),
        libraryCounts: () => ({ status: "ok", data: { characters: 0, personas: 0, lorebooks: 0, images: 0, audio: 0 } }),
        charactersList: () => ({ status: "ok", data: { items: [], next_cursor: null } }),
        conversationsLatestByCharacter: () => ({ status: "ok", data: { items: [], next_cursor: null } }),
        conversationsList: () => ({ status: "ok", data: { items: [], next_cursor: null } }),
        ...options.calls,
      },
    }),
    history: createMemoryHistory({ initialEntries: [path] }),
    i18n: await createTestI18n("en"),
  });
  await act(async () => {
    render(<App runtime={runtime} />);
  });
  return runtime;
}

afterEach(() => {
  toast.dismiss();
  cleanup();
});

async function withTourLayout(run: () => Promise<void>) {
  const rects = vi.spyOn(Element.prototype, "getClientRects").mockReturnValue([new DOMRect(0, 0, 48, 48)] as unknown as DOMRectList);
  const prototype = HTMLDialogElement.prototype;
  const dialogMethods = Object.getOwnPropertyDescriptors(prototype);
  if (!dialogMethods.showModal) Object.defineProperty(prototype, "showModal", { configurable: true, value(this: HTMLDialogElement) { this.open = true; } });
  if (!dialogMethods.close) Object.defineProperty(prototype, "close", { configurable: true, value(this: HTMLDialogElement) { this.open = false; } });
  try {
    await run();
  } finally {
    cleanup();
    rects.mockRestore();
    if (!dialogMethods.showModal) Reflect.deleteProperty(prototype, "showModal");
    if (!dialogMethods.close) Reflect.deleteProperty(prototype, "close");
  }
}

describe("primary navigation", () => {
  it("leaves a way back from an address that doesn't exist", async () => {
    const runtime = await renderShell({}, ui_state, "/nowhere");
    await screen.findByText("This page doesn't exist in the app.");
    fireEvent.click(screen.getByRole("button", { name: "Back" }));
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/"));
  });

  it("tells chats with the same title apart by their last message", async () => {
    const item = (id: string, title: string, last_message_preview: string) => ({ ...chat(id, title, Date.now()), last_message_preview });
    await renderShell({ calls: {
      conversationsList: () => ({ status: "ok", data: { items: [item("a", "Cassian", "The gate holds."), item("b", "Cassian", "Speak."), item("c", "Night watch", "All quiet.")], next_cursor: null } }),
    } }, ui_state, "/discover");
    expect(await screen.findByText("The gate holds.")).toBeTruthy();
    expect(screen.getByText("Speak.")).toBeTruthy();
    expect(screen.queryByText("All quiet.")).toBeNull();
  });

  it("leaves a way back when a page fails to draw", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    const runtime = await renderShell({ calls: { settingsGet: () => ({ status: "ok", data: { global: {}, revision: 1 } }) as never } });
    await act(async () => { await runtime.router.navigate({ to: "/settings/$section", params: { section: "security" } }); });
    const retry = await screen.findByRole("button", { name: "Try again" });
    expect(retry).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Back" }));
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/"));
  });

  it("keeps the place an editor was opened from selected", async () => {
    const runtime = await renderShell({}, ui_state, "/library");
    const current = () => within(screen.getByRole("navigation", { name: "Main navigation" })).getByRole("button", { current: "page" }).textContent;
    await waitFor(() => expect(current()).toContain("Library"));
    await act(async () => { await runtime.router.navigate({ to: "/personas/$personaId/edit", params: { personaId: "p1" } }); });
    expect(current()).toContain("Library");
    await act(async () => { await runtime.router.navigate({ to: "/" }); });
    expect(current()).toContain("Home");
    await act(async () => { await runtime.router.navigate({ to: "/characters/$characterId/edit", params: { characterId: "c1" } }); });
    expect(current()).toContain("Home");
  });

  it("runs the mobile navigation tour and remembers when Android Back dismisses it", () => withTourLayout(async () => {
    const store = { ...ui_state, tooltips: { anotherHint: true } };
    const update = vi.fn((request: { patch: Record<string, unknown> }) => {
      Object.assign(store, request.patch);
      return { status: "ok" as const, data: { state: store } };
    });
    const runtime = await renderShell({ calls: {
      appStatus: () => ({ status: "ok", data: { ...mockAppStatus, platform: "android", ui_state: store } }),
      appUiStateUpdate: update,
    } });

    const tour = await screen.findByRole("dialog", { name: "Your chats" });
    expect(within(tour).getByText("Step 1 of 7")).toBeTruthy();
    fireEvent.click(within(tour).getByRole("button", { name: "Next" }));
    expect(within(tour).getByText("Group chats")).toBeTruthy();
    act(() => backButton.press?.(false));
    expect(runtime.router.state.location.pathname).toBe("/");
    expect(backButton.exit).not.toHaveBeenCalled();
    await waitFor(() => expect(update).toHaveBeenCalledExactlyOnceWith({ patch: { tooltips: { anotherHint: true, app_tour_v1: true } } }));
    expect(screen.queryByRole("dialog")).toBeNull();
  }));

  it("honors a navigation tour already seen in the legacy app", () => withTourLayout(async () => {
    await renderShell({}, { ...ui_state, tooltips: { app_tour_v1: true } });
    expect(await screen.findByRole("navigation", { name: "Main navigation" })).toBeTruthy();
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 350)); });
    expect(screen.queryByRole("dialog")).toBeNull();
  }));

  it.each(["/", "/groups", "/discover", "/library"])("puts mobile settings last in the title row on %s", async (path) => {
    const runtime = await renderShell({ calls: {
      appStatus: () => ({ status: "ok", data: { ...mockAppStatus, platform: "android", ui_state } }),
    } }, ui_state, path);
    const navigation = await screen.findByRole("navigation", { name: "Main navigation" });
    expect(within(navigation).getAllByRole("button")).toHaveLength(5);
    expect(within(navigation).queryByRole("button", { name: "Settings" })).toBeNull();
    const settings = screen.getByRole("button", { name: "Settings" });
    const header = settings.closest("header");
    expect(header).not.toBeNull();
    expect(within(header!).getByRole("heading", { level: 1 })).toBeTruthy();
    expect(within(header!).getAllByRole("button").at(-1)).toBe(settings);
    fireEvent.click(settings);
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/settings"));
    expect(screen.queryByRole("navigation", { name: "Main navigation" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Back to app" }));
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/"));
    expect(await screen.findByRole("navigation", { name: "Main navigation" })).toBeTruthy();
  });

  it.each(["/settings", "/settings/about", "/settings/models/new", "/unknown"])("hides mobile navigation on %s even when desktop detail navigation is enabled", async (path) => {
    await renderShell({ calls: {
      appStatus: () => ({ status: "ok", data: { ...mockAppStatus, platform: "ios", ui_state: { ...ui_state, sidebarOnDetailPages: true } } }),
    } }, ui_state, path);
    expect(screen.queryByRole("navigation", { name: "Main navigation" })).toBeNull();
  });

  it("keeps desktop settings reachable after opting out of the detail sidebar", async () => {
    const runtime = await renderShell({}, { ...ui_state, sidebarOnDetailPages: false }, "/settings/about");
    expect(screen.queryByRole("navigation", { name: "Main navigation" })).toBeNull();
    fireEvent.click(await screen.findByRole("button", { name: "Back" }));
    expect(await screen.findByRole("heading", { name: "Settings" })).toBeTruthy();
    expect(runtime.router.state.location.pathname).toBe("/settings");
    fireEvent.click(screen.getByRole("button", { name: "Back to app" }));
    expect(await screen.findByRole("button", { name: "Home" })).toBeTruthy();
  });

  it("opens settings on their own when the detail sidebar is off", async () => {
    await renderShell({}, { ...ui_state, sidebarOnDetailPages: false }, "/settings");
    expect(await screen.findByRole("heading", { name: "Settings" })).toBeTruthy();
    expect(screen.queryByRole("navigation", { name: "Main navigation" })).toBeNull();
  });

  it("also hides detail navigation in a narrow desktop window", async () => {
    vi.spyOn(window, "matchMedia").mockImplementation((query) => ({
      matches: query.includes("max-width"), media: query, onchange: null,
      addEventListener() {}, removeEventListener() {}, addListener() {}, removeListener() {}, dispatchEvent: () => false,
    }));
    await renderShell({}, { ...ui_state, sidebarOnDetailPages: true }, "/settings/about");
    expect(screen.queryByRole("navigation", { name: "Main navigation" })).toBeNull();
  });
});

describe("desktop sidebar", () => {
  it("starts expanded with its toggle in the title bar outside navigation", async () => {
    await renderShell();
    expect(await screen.findByRole("button", { name: "Home" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Chats" })).toBeNull();
    const toggle = await screen.findByRole("button", { name: "Collapse sidebar" });
    expect(toggle.closest("nav")).toBeNull();
    expect(toggle.parentElement?.parentElement?.hasAttribute("data-tauri-drag-region")).toBe(true);
    expect(toggle.getAttribute("data-tauri-drag-region")).toBe("false");
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    expect(within(screen.getByRole("navigation", { name: "Main navigation" })).queryByRole("button", { name: /sidebar/ })).toBeNull();
  });

  it("keeps the macOS traffic light area before the title bar toggle", async () => {
    await renderShell({ calls: {
      appStatus: () => ({ status: "ok", data: { ...mockAppStatus, platform: "macos", ui_state } }),
    } });
    const toggle = await screen.findByRole("button", { name: "Collapse sidebar" });
    const titleBar = toggle.parentElement?.parentElement;
    expect(titleBar?.classList.contains("pl-20")).toBe(true);
    expect(toggle.parentElement?.firstElementChild).toBe(toggle);
    expect(toggle.closest("nav")).toBeNull();
  });

  it("saves the folded state in the device UI state", async () => {
    const update = vi.fn((request: { patch: Record<string, unknown> }) => ({ status: "ok" as const, data: { state: request.patch } }));
    await renderShell({ calls: { appUiStateUpdate: update } });
    fireEvent.click(await screen.findByRole("button", { name: "Collapse sidebar" }));
    expect(await screen.findByRole("button", { name: "Expand sidebar" })).toBeTruthy();
    await waitFor(() => expect(update).toHaveBeenCalledWith({ patch: { sidebarExpanded: false } }));
  });

  it("starts folded when the stored choice says so", async () => {
    await renderShell({}, { ...ui_state, sidebarExpanded: false });
    expect(await screen.findByRole("button", { name: "Expand sidebar" })).toBeTruthy();
  });

  it("lists active chats grouped by when they last moved", async () => {
    const now = Date.now();
    const day = 24 * 60 * 60 * 1000;
    const items = [chat("a", "Harbour night", now - 1000), chat("b", "Old road", now - 3 * day), chat("c", "Ancient tale", now - 30 * day)];
    await renderShell({ calls: { conversationsList: () => ({ status: "ok", data: { items, next_cursor: null } }) } });
    expect(await screen.findByText("Harbour night")).toBeTruthy();
    expect(screen.getByText("Old road")).toBeTruthy();
    expect(screen.getByText("Ancient tale")).toBeTruthy();
    expect(screen.getByRole("region", { name: "Today" })).toBeTruthy();
    expect(screen.getByRole("region", { name: "This week" })).toBeTruthy();
    expect(screen.getByRole("region", { name: "Earlier" })).toBeTruthy();
  });

  it("says where chats will show up when there are none", async () => {
    await renderShell();
    expect(await screen.findByText("Chats you start show up here.")).toBeTruthy();
  });

  it("opens the create sheet from the sidebar", async () => {
    await renderShell();
    fireEvent.click(await screen.findByRole("button", { name: "Create" }));
    expect(await screen.findByText("Import a file")).toBeTruthy();
    expect(screen.queryByText("Browse Discover")).toBeNull();
  });
});

describe("android back", () => {
  const android = { calls: { appStatus: () => ({ status: "ok" as const, data: { ...mockAppStatus, platform: "android" as const, ui_state } }) } };
  const press = async (canGoBack: boolean) => {
    await waitFor(() => expect(backButton.press).not.toBeNull());
    await act(async () => { backButton.press!(canGoBack); });
  };

  it("closes the topmost sheet before leaving the page", async () => {
    const runtime = await renderShell(android, ui_state, "/library");
    fireEvent.click(await screen.findByRole("button", { name: "Create" }));
    await screen.findByRole("dialog");
    await press(true);
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(runtime.router.state.location.pathname).toBe("/library");
    expect(backButton.exit).not.toHaveBeenCalled();
  });

  it("goes back through history", async () => {
    const runtime = await renderShell(android, ui_state, "/library");
    fireEvent.click(await screen.findByRole("button", { name: "Settings" }));
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/settings"));
    await press(true);
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/library"));
  });

  it("animates mobile detail paths in both directions and skips tabs and search changes", async () => {
    const startViewTransition = vi.fn(({ update }: { update: () => Promise<void> }) => ({
      updateCallbackDone: update(),
    }));
    vi.stubGlobal("CSS", { supports: () => true });
    Object.defineProperty(document, "startViewTransition", { configurable: true, value: startViewTransition });
    try {
      const { router } = await renderShell(android, ui_state, "/library");
      await act(async () => { await router.navigate({ to: "/groups" }); });
      expect(startViewTransition).not.toHaveBeenCalled();

      await act(async () => { await router.navigate({ to: "/settings" }); });
      expect(startViewTransition).toHaveBeenLastCalledWith(expect.objectContaining({ types: ["page-forward"] }));
      await act(async () => { await router.navigate({ to: "/settings", search: { settingsPanel: "whatsNew" }, replace: true }); });
      expect(startViewTransition).toHaveBeenCalledTimes(1);

      await act(async () => { await router.navigate({ to: "/settings", search: {}, replace: true }); });
      await press(true);
      await waitFor(() => expect(router.state.resolvedLocation?.pathname).toBe("/groups"));
      expect(startViewTransition).toHaveBeenLastCalledWith(expect.objectContaining({ types: ["page-back"] }));
      expect(startViewTransition).toHaveBeenCalledTimes(2);
    } finally {
      Reflect.deleteProperty(document, "startViewTransition");
      vi.unstubAllGlobals();
    }
  });

  it("opens home from a detail page with no history and exits from a main screen", async () => {
    const runtime = await renderShell(android, ui_state, "/settings");
    await press(false);
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/"));
    expect(backButton.exit).not.toHaveBeenCalled();
    await press(false);
    expect(backButton.exit).toHaveBeenCalledOnce();
  });
});
