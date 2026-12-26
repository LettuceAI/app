import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { createMemoryHistory } from "@tanstack/react-router";
import { QueryClient } from "@tanstack/react-query";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { CharacterSummary, ConversationSummary } from "@/api/generated/bindings";
import { createMockTransport, mockAppStatus } from "@/api/mock-transport";
import { createApiClient } from "@/api/client";
import { App } from "@/app/bootstrap/App";
import { createAppRuntime } from "@/app/bootstrap/runtime";
import { createTestI18n } from "@/shared/testing/i18n";
import { customGradientCss, textOnColors } from "./data/gradient";
import { exportCharacter, exportFileName } from "./data/actions";
import { sortByActivity } from "./data/home-characters";

vi.mock("@/api/window-controls", () => ({ createWindowController: vi.fn().mockResolvedValue(null) }));

function character(id: string, name: string, patch: Partial<CharacterSummary> = {}): CharacterSummary {
  return { id, name, avatar: null, banner: null, description: null, card_style: "circle", gradient: { type: "none" }, revision: 1, created_at: 1, updated_at: 1, ...patch };
}

function chat(updatedAt: number, archived = false): ConversationSummary {
  return { updated_at: updatedAt, archived } as ConversationSummary;
}

async function renderHome(characters: CharacterSummary[], latest: { source_id: string; conversation: ConversationSummary }[] = [], view: "home" | "list" = "home") {
  const runtime = await createAppRuntime({
    transport: createMockTransport({
      calls: {
        appStatus: () => ({ status: "ok", data: { ...mockAppStatus, ui_state: { onboarding: { completed: true }, homeDesktopView: view } } }),
        charactersList: () => ({ status: "ok", data: { items: characters, next_cursor: null } }),
        conversationsList: () => ({ status: "ok", data: { items: [], next_cursor: null } }),
        conversationsLatestByCharacter: () => ({ status: "ok", data: { items: latest, next_cursor: null } }),
      },
    }),
    history: createMemoryHistory({ initialEntries: ["/"] }),
    i18n: await createTestI18n("en"),
  });
  await act(async () => {
    render(<App runtime={runtime} />);
  });
  return runtime;
}

afterEach(() => {
  cleanup();
});

describe("home characters", () => {
  it("shows the banner asset on a banner card while keeping the avatar as its fallback", async () => {
    await renderHome([character("banner-character", "Banner character", {
      card_style: "banner",
      avatar: { asset_id: "avatar", url: "asset://avatar" },
      banner: { asset_id: "banner", url: "asset://banner" },
    }), character("fallback-character", "Avatar fallback", {
      card_style: "banner", avatar: { asset_id: "fallback-avatar", url: "asset://fallback-avatar" },
    })], [], "list");
    const card = (await screen.findByText("Banner character")).closest("button")!;
    expect(card.querySelector('img[src="asset://banner"]')).not.toBeNull();
    expect(card.querySelector('img[src="asset://avatar"]')).toBeNull();
    const fallback = screen.getByText("Avatar fallback").closest("button")!;
    expect(fallback.querySelector('img[src="asset://fallback-avatar"]')).not.toBeNull();
  });

  it.each(["uec", "v3", "v2"] as const)("exports %s character cards to the selected Android document", async (format) => {
    const extension = format === "uec" ? "uec" : "json";
    const target = { uri: `content://picked/character.${extension}` };
    const pick = vi.fn(() => ({ status: "ok" as const, data: { target } }));
    const write = vi.fn(() => ({ status: "ok" as const, data: { uri: target.uri, suggested_name: `character.${extension}`, warnings: [] } }));
    const api = createApiClient(createMockTransport({ calls: {
      appStatus: () => ({ status: "ok", data: { ...mockAppStatus, platform: "android" } }),
      filesPickSave: pick, characterExport: write,
    } }));
    await expect(exportCharacter({ api, queryClient: new QueryClient() }, character("ch1", "Cassian"), format))
      .resolves.toMatchObject({ uri: target.uri });
    expect(pick).toHaveBeenCalledExactlyOnceWith({ suggested_name: expect.stringMatching(new RegExp(`\\.${extension}$`)), kind: "character_card" });
    expect(write).toHaveBeenCalledExactlyOnceWith({ id: "ch1", format, target });
  });

  it("opens a character's history from its menu even before its first chat", async () => {
    const runtime = await renderHome([character("ch1", "Cassian")]);
    fireEvent.contextMenu((await screen.findByText("Cassian")).closest("button")!);
    fireEvent.click(await screen.findByRole("menuitem", { name: "Chat history" }));
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/characters/ch1/history"));
    expect(await screen.findByRole("heading", { name: "Chat history" })).toBeTruthy();
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("offers the chat's settings and its character from a chat's right-click menu", async () => {
    const direct = { id: "c1", title: "Harbour talk", updated_at: Date.now(), archived: false, avatars: [], last_message_preview: null, source: { type: "direct", character_id: "ch1" } } as unknown as ConversationSummary;
    const runtime = await createAppRuntime({
      transport: createMockTransport({
        calls: {
          appStatus: () => ({ status: "ok", data: { ...mockAppStatus, ui_state: { onboarding: { completed: true }, homeDesktopView: "list" } } }),
          charactersList: () => ({ status: "ok", data: { items: [character("ch1", "Cassian")], next_cursor: null } }),
          conversationsList: () => ({ status: "ok", data: { items: [direct], next_cursor: null } }),
          conversationsLatestByCharacter: () => ({ status: "ok", data: { items: [], next_cursor: null } }),
        },
      }),
      history: createMemoryHistory({ initialEntries: ["/"] }),
      i18n: await createTestI18n("en"),
    });
    await act(async () => {
      render(<App runtime={runtime} />);
    });
    fireEvent.contextMenu((await screen.findByText("Harbour talk")).closest("button")!);
    expect(await screen.findByRole("menuitem", { name: "Edit chat" })).toBeTruthy();
    expect(screen.queryByRole("menuitem", { name: "Edit group" })).toBeNull();
    fireEvent.click(screen.getByRole("menuitem", { name: "Edit character" }));
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/characters/ch1/edit"));
  });

  it("opens the full menu on right-click when that is turned on", async () => {
    const runtime = await createAppRuntime({
      transport: createMockTransport({
        calls: {
          appStatus: () => ({ status: "ok", data: { ...mockAppStatus, ui_state: { onboarding: { completed: true }, homeDesktopView: "list", fullMenuOnRightClick: true } } }),
          charactersList: () => ({ status: "ok", data: { items: [character("ch1", "Cassian")], next_cursor: null } }),
          conversationsList: () => ({ status: "ok", data: { items: [], next_cursor: null } }),
          conversationsLatestByCharacter: () => ({ status: "ok", data: { items: [], next_cursor: null } }),
        },
      }),
      history: createMemoryHistory({ initialEntries: ["/"] }),
      i18n: await createTestI18n("en"),
    });
    await act(async () => {
      render(<App runtime={runtime} />);
    });
    fireEvent.contextMenu((await screen.findByText("Cassian")).closest("button")!);
    expect(await screen.findByRole("dialog", { name: "Cassian" })).toBeTruthy();
    expect(screen.queryByRole("menu")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /^Edit character/ }));
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/characters/ch1/edit"));
  });

  it("tells untitled chats of one character apart by their last message", async () => {
    const untitled = (id: string, text: string) => ({ id, title: "Cassian", updated_at: Date.now(), archived: false, avatars: [], last_message_preview: text, source: { type: "direct", character_id: "ch1" } }) as unknown as ConversationSummary;
    const runtime = await createAppRuntime({
      transport: createMockTransport({
        calls: {
          appStatus: () => ({ status: "ok", data: { ...mockAppStatus, ui_state: { onboarding: { completed: true } } } }),
          charactersList: () => ({ status: "ok", data: { items: [character("ch1", "Cassian")], next_cursor: null } }),
          conversationsList: () => ({ status: "ok", data: { items: [untitled("c1", "Speak."), untitled("c2", "You came back.")], next_cursor: null } }),
          conversationsLatestByCharacter: () => ({ status: "ok", data: { items: [], next_cursor: null } }),
        },
      }),
      history: createMemoryHistory({ initialEntries: ["/"] }),
      i18n: await createTestI18n("en"),
    });
    await act(async () => {
      render(<App runtime={runtime} />);
    });
    expect(await screen.findByText("Speak.")).toBeTruthy();
    expect(screen.getByText("You came back.")).toBeTruthy();
  });

  it("puts the most recently active character first: its newest chat, else its own last change", () => {
    const sorted = sortByActivity(
      [character("a", "Old chat", { updated_at: 50 }), character("b", "Edited", { updated_at: 40 }), character("c", "Recent chat", { updated_at: 1 })],
      new Map([["a", chat(10)], ["c", chat(90)]]),
    );
    expect(sorted.map((home) => home.character.name)).toEqual(["Recent chat", "Edited", "Old chat"]);
  });

  it("hides a character whose newest chat is archived", () => {
    const sorted = sortByActivity([character("a", "Hidden"), character("b", "Shown")], new Map([["a", chat(10, true)]]));
    expect(sorted.map((home) => home.character.name)).toEqual(["Shown"]);
  });

  it("builds custom gradients and picks readable text the way the previous app did", () => {
    expect(customGradientCss(["#111111"])).toBe("#111111");
    expect(customGradientCss(["#111111", "#222222"])).toBe("linear-gradient(135deg, #111111, #222222)");
    expect(customGradientCss(["#111111", "#222222", "#333333"])).toBe("linear-gradient(135deg, #111111, #333333, #222222)");
    expect(textOnColors(["#ffffff"]).fg).toBe("#1a1a1a");
    expect(textOnColors(["#000000"]).fg).toBe("#ffffff");
  });

  it("shows the line a chat stopped on in the list, and the description before the first chat", async () => {
    const chat = { id: "c1", title: "Aria", updated_at: Date.now(), archived: false, avatars: [], last_message_preview: "The tide is turning", source: { type: "direct", character_id: "a" } } as unknown as ConversationSummary;
    await renderHome([character("a", "Aria", { description: "A sea captain" }), character("b", "Bram", { description: "A quiet smith" })], [{ source_id: "a", conversation: chat }], "list");
    expect(await screen.findByText("The tide is turning")).toBeTruthy();
    expect(screen.queryByText("A sea captain")).toBeNull();
    expect(screen.getByText("A quiet smith")).toBeTruthy();
  });

  it("lists characters with their description, falls back when there is none, and filters by search", async () => {
    await renderHome([character("a", "Aria", { description: "A sea captain" }), character("b", "Bram")]);
    expect(await screen.findByText("Aria")).toBeTruthy();
    expect(screen.getByText("A sea captain")).toBeTruthy();
    expect(screen.getByText("No description yet")).toBeTruthy();
    fireEvent.change(screen.getAllByPlaceholderText("Search characters")[0]!, { target: { value: "captain" } });
    expect(await screen.findByText("1 of 2")).toBeTruthy();
    await waitFor(() => expect(screen.queryByText("Bram")).toBeNull());
    expect(screen.getByText("Aria")).toBeTruthy();
  });

  it("keeps gradients disabled on saved character cards", async () => {
    await renderHome([character("off", "No tint", { gradient: { type: "none" } })], [], "list");
    const card = (await screen.findByText("No tint")).closest("button")!;
    expect((card.firstElementChild as HTMLElement).style.background).toBe("var(--color-surface-1)");
  });

  it("suggests an export file name the way the backend names exports", () => {
    expect(exportFileName("Sam O'Neil", "uec", new Date("2026-10-13T08:00:00Z"))).toBe("character_sam_o_neil_2026-10-13.uec");
    expect(exportFileName("Aria", "v3", new Date("2026-10-13T08:00:00Z"))).toBe("character_aria_2026-10-13.json");
  });

  it("says when there are no characters", async () => {
    await renderHome([]);
    expect(await screen.findByText("No characters yet")).toBeTruthy();
  });
});

describe("phone layouts", () => {
  it("offers the cards and the recent list only", async () => {
    const i18n = await createTestI18n("en");
    const { I18nextProvider } = await import("react-i18next");
    const { LayoutSheet } = await import("./components/LayoutSheet");
    render(<I18nextProvider i18n={i18n}><LayoutSheet open value="list" onClose={() => undefined} onChange={() => undefined} /></I18nextProvider>);
    const dialog = await screen.findByRole("dialog");
    expect(dialog.textContent).toContain("List");
    expect(dialog.textContent).toContain("Recent");
    expect(dialog.textContent).not.toContain("Gallery");
    expect(dialog.textContent).not.toContain("Hero");
  });
});
