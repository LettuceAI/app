import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { createMemoryHistory } from "@tanstack/react-router";
import { afterEach, describe, expect, it, vi } from "vitest";
import type {
  CharacterDraft,
  CharacterView_Serialize,
  SettingsUpdateRequest_Deserialize,
  SettingsView,
} from "@/api/generated/bindings";
import { createMockTransport, mockAppStatus, type MockCallHandlers } from "@/api/mock-transport";
import { App } from "@/app/bootstrap/App";
import { createAppRuntime } from "@/app/bootstrap/runtime";
import { createTestI18n } from "@/shared/testing/i18n";
import companionDraft from "./fixtures/default-companion-draft.json";
import roleplayDraft from "./fixtures/default-character-draft.json";

vi.mock("@/api/window-controls", () => ({ createWindowController: vi.fn().mockResolvedValue(null) }));

afterEach(() => cleanup());

const ok = <T,>(data: T) => ({ status: "ok" as const, data });

const row = async (title: string) => (await screen.findByText(title)).closest("button") as HTMLButtonElement;

const settingsView = (developer: boolean): SettingsView =>
  ({
    device: { revision: 6, trusted_certificates: [] },
    global: { developer_mode_enabled: developer },
    sampler_defaults: {},
    default_model_profile_id: null,
    default_prompt_document_id: null,
    dynamic_memory_model_profile_id: null,
    group_speaker_model_profile_id: null,
    revision: 4,
  }) as unknown as SettingsView;

async function mount(path: string, developer: boolean, calls: MockCallHandlers = {}) {
  const runtime = await createAppRuntime({
    transport: createMockTransport({
      calls: {
        appStatus: () => ok({ ...mockAppStatus, platform: "android", ui_state: { onboarding: { completed: true } } }),
        settingsGet: () => ok(settingsView(developer)),
        jobsList: () => ok({ items: [], next_cursor: null }),
        ...calls,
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

describe("developer mode", () => {
  it("resets completed tours while preserving other dismissed hints", async () => {
    const state = { onboarding: { completed: true }, tooltips: { app_tour_v1: true, dynamic_memory_tour_v1: true, anotherHint: true } };
    const update = vi.fn((request: { patch: Record<string, unknown> }) => ok({ state: { ...state, ...request.patch } }));
    await mount("/settings/developer", true, {
      appStatus: () => ok({ ...mockAppStatus, ui_state: state }),
      appUiStateUpdate: update,
    });
    fireEvent.click(await row("Reset guided tours"));
    await waitFor(() => expect(update).toHaveBeenCalledExactlyOnceWith({ patch: { tooltips: { anotherHint: true } } }));
  });

  it("resets the current data to replay the move from 2.x once confirmed", async () => {
    const reset = vi.fn(() => ok({ job_id: "reset" }));
    await mount("/settings/developer", true, {
      appStatus: () => ok({ ...mockAppStatus, legacy_state: { type: "ready", schema_version: 96 }, ui_state: { onboarding: { completed: true } } }),
      appDataReset: reset,
    });
    await waitFor(async () => expect((await row("Replay the move from 2.x")).disabled).toBe(false));
    fireEvent.click(await row("Replay the move from 2.x"));
    const dialog = await screen.findByRole("dialog", { name: "Reset all data?" });
    const confirmButton = within(dialog).getByRole("button", { name: "Reset" });
    expect(reset).not.toHaveBeenCalled();
    fireEvent.click(confirmButton);
    await waitFor(() => expect(reset).toHaveBeenCalledOnce());
  });

  it("does not offer the replay without 2.x data", async () => {
    await mount("/settings/developer", true);
    expect(await screen.findByText("There is no 2.x data on this device")).toBeTruthy();
    expect((await row("Replay the move from 2.x")).disabled).toBe(true);
  });

  it("hides the Developer section while developer mode is off", async () => {
    await mount("/settings", false);
    await screen.findByText("Models and chat");
    expect(screen.queryByRole("button", { name: /Developer tools/ })).toBeNull();
    expect(screen.getByRole("button", { name: /Reset/ })).toBeTruthy();
  });

  it("shows the Developer section while developer mode is on", async () => {
    await mount("/settings", true);
    expect(await screen.findByRole("button", { name: /Developer tools/ })).toBeTruthy();
  });

  it("does not open the Developer page by address while developer mode is off", async () => {
    await mount("/settings/developer", false);
    expect(await screen.findByText("Nothing here")).toBeTruthy();
    expect(screen.queryByText("Test chats")).toBeNull();
  });

  it("opens the Developer page by address while developer mode is on", async () => {
    await mount("/settings/developer", true);
    expect(await screen.findByText("Test chats")).toBeTruthy();
    for (const title of [
      "Roleplay chat",
      "Companion chat, filled",
      "Group chat",
      "Companion group chat",
      "Roleplay chat with widgets",
      "Companion chat with widgets",
    ])
      expect(await row(title)).toBeTruthy();
  });

  it("turns developer mode on from About with only that field in the patch", async () => {
    let view = settingsView(false);
    const requests: SettingsUpdateRequest_Deserialize[] = [];
    await mount("/settings/about", false, {
      settingsGet: () => ok(view),
      settingsUpdate: (request) => {
        requests.push(request);
        view = settingsView(true);
        return ok(view);
      },
    });
    fireEvent.click(await screen.findByRole("button", { name: /^Turn on developer mode/ }));
    await waitFor(() => expect(requests).toHaveLength(1));
    expect(requests[0]).toEqual({
      expected_revision: 4,
      patch: {
        section: "general",
        pure_mode: null,
        analytics_enabled: null,
        update_checks_enabled: null,
        developer_mode_enabled: true,
        auto_download_character_card_avatars: null,
        message_context_window: null,
        lorebook_scan_depth: null,
      },
    });
    expect(await screen.findByText("Developer mode is on")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Turn off" })).toBeTruthy();
  });
});

describe("developer templates", () => {
  function backend(order: string[]) {
    const record =
      <K extends string, T>(name: K, reply: (request: never) => T) =>
      (request: never) => {
        order.push(name);
        return ok(reply(request));
      };
    return {
      characterDraftDefault: (mode: string | null) => {
        order.push(`characterDraftDefault:${mode}`);
        return ok((mode === "companion" ? companionDraft : roleplayDraft) as unknown as CharacterDraft);
      },
      characterSave: (request: { draft: CharacterDraft }) => {
        order.push("characterSave");
        return ok({ id: `character-${order.length}`, draft: request.draft, revision: 1 } as unknown as CharacterView_Serialize);
      },
      personaSave: record("personaSave", () => ({ id: "persona-1", revision: 1 })),
      devConversationSeed: record("devConversationSeed", () => ({ conversation_id: "chat-1" })),
      conversationSettingsGet: record("conversationSettingsGet", () => ({ settings_revision: null, memory: { mode: "disabled", source: "app_default" } })),
      conversationSettingsUpdate: record("conversationSettingsUpdate", () => ({})),
      memoryGet: record("memoryGet", () => ({ items: [], allowed_categories: ["profile", "preference"], summary: null, status: {}, revision: 7 })),
      memoryAdd: record("memoryAdd", () => ({ revision: 8, memory_id: "m" })),
    } as unknown as MockCallHandlers;
  }

  it("creates the roleplay setup, seeds the chat, links the persona and opens it", async () => {
    const order: string[] = [];
    const seeds: unknown[] = [];
    const calls = backend(order);
    const seed = calls.devConversationSeed;
    calls.devConversationSeed = (request) => {
      seeds.push(request);
      return seed!(request);
    };
    const runtime = await mount("/settings/developer", true, calls);
    fireEvent.click(await row("Roleplay chat"));
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/chat/chat-1"));
    expect(order.slice(0, 6)).toEqual([
      "characterDraftDefault:roleplay",
      "characterSave",
      "personaSave",
      "devConversationSeed",
      "conversationSettingsGet",
      "conversationSettingsUpdate",
    ]);
    const request = seeds[0] as { target: { type: string }; lines: { speaker_character_id: string | null; minutes_ago: number }[]; relationship: unknown };
    expect(request.target.type).toBe("direct");
    expect(request.relationship).toBeNull();
    expect(request.lines).toHaveLength(14);
    expect(request.lines[0]?.speaker_character_id).toBeNull();
    expect(request.lines[1]?.speaker_character_id).toMatch(/^character-/);
    const ages = request.lines.map((line) => line.minutes_ago);
    expect(ages).toEqual([...ages].sort((a, b) => b - a));
  });

  it("creates the companion setup with a relationship and five memories", async () => {
    const order: string[] = [];
    const calls = backend(order);
    const seeds: unknown[] = [];
    const seed = calls.devConversationSeed;
    calls.devConversationSeed = (request) => {
      seeds.push(request);
      return seed!(request);
    };
    const runtime = await mount("/settings/developer", true, calls);
    fireEvent.click(await row("Companion chat, filled"));
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/chat/chat-1"));
    expect(order.slice(0, 11)).toEqual([
      "characterDraftDefault:companion",
      "characterSave",
      "devConversationSeed",
      "conversationSettingsGet",
      "conversationSettingsUpdate",
      "memoryGet",
      "memoryAdd",
      "memoryAdd",
      "memoryAdd",
      "memoryAdd",
      "memoryAdd",
    ]);
    expect((seeds[0] as { relationship: unknown }).relationship).toEqual({ closeness: 0.45, trust: 0.6, affection: 0.35, tension: 0.15, stability: 0.7 });
  });

  it("saves the widget slots and their overrides on the character", async () => {
    const order: string[] = [];
    const saved: CharacterDraft[] = [];
    const calls = backend(order);
    const save = calls.characterSave;
    calls.characterSave = (request) => {
      saved.push(request.draft as unknown as CharacterDraft);
      return save!(request);
    };
    const runtime = await mount("/settings/developer", true, calls);
    fireEvent.click(await row("Companion chat with widgets"));
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/chat/chat-1"));
    const presentation = saved[0]?.presentation;
    expect(presentation?.chat_appearance_overrides).toEqual(["chat_column_width", "chat_column_align", "chat_widget_area_enabled", "chat_widget_center_mode", "chat_widget_slots"]);
    expect(presentation?.chat_appearance.chat_widget_area_enabled).toBe(true);
    const types = [...(presentation?.chat_appearance.chat_widget_slots.left ?? []), ...(presentation?.chat_appearance.chat_widget_slots.right ?? [])].map((node) => node.type);
    expect(types).toEqual(expect.arrayContaining(["companion_state", "memory", "stat_tracker", "dice", "time", "image", "box"]));
  });

  it("toasts the error and keeps what was created when a step fails", async () => {
    const order: string[] = [];
    const calls = backend(order);
    calls.devConversationSeed = () => {
      order.push("devConversationSeed");
      return { status: "error", error: { code: "unsupported", message: "diagnostic", details: null } };
    };
    const runtime = await mount("/settings/developer", true, calls);
    fireEvent.click(await row("Roleplay chat"));
    await waitFor(() => expect(order).toContain("devConversationSeed"));
    await waitFor(async () => expect((await row("Roleplay chat")).hasAttribute("disabled")).toBe(false));
    expect(runtime.router.state.location.pathname).toBe("/settings/developer");
    expect(screen.queryByText("diagnostic")).toBeNull();
  });

  it("seeds the long ferry story with dynamic memory and a written summary", async () => {
    const order: string[] = [];
    const calls = backend(order);
    const seeds: { lines: unknown[] }[] = [];
    const patches: { patch: { memory: unknown } }[] = [];
    const summaries: { summary: unknown; expected_revision: number }[] = [];
    const seed = calls.devConversationSeed;
    calls.devConversationSeed = (request) => {
      seeds.push(request as { lines: unknown[] });
      return seed!(request);
    };
    calls.conversationSettingsUpdate = ((request: { patch: { memory: unknown } }) => {
      order.push("conversationSettingsUpdate");
      patches.push(request);
      return ok({});
    }) as never;
    calls.memorySummaryUpdate = ((request: { summary: unknown; expected_revision: number }) => {
      order.push("memorySummaryUpdate");
      summaries.push(request);
      return ok({ revision: 8 });
    }) as never;
    const runtime = await mount("/settings/developer", true, calls);
    fireEvent.click(await row("Chapters: written summary"));
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/chat/chat-1"));
    expect(order.slice(0, 8)).toEqual([
      "characterDraftDefault:roleplay",
      "characterSave",
      "personaSave",
      "devConversationSeed",
      "conversationSettingsGet",
      "conversationSettingsUpdate",
      "memoryGet",
      "memorySummaryUpdate",
    ]);
    expect(seeds[0]?.lines).toHaveLength(42);
    expect(patches[0]?.patch.memory).toEqual({ type: "set", mode: "dynamic" });
    expect(summaries[0]?.summary).toEqual({ type: "set", text: expect.stringContaining("Hollin") });
    expect(summaries[0]?.expected_revision).toBe(7);
  });
});

describe("chapter test settings", () => {
  afterEach(() => localStorage.clear());

  it("saves the memory settings, applies the test values and restores them", async () => {
    const original = { enabled: false, run_mode: "manual", summary_message_interval: 20, chapter_summaries_enabled: false, summary_token_budget: 1536, summary_chapter_size: 4, summary_recall_enabled: false, summary_recall_token_budget: 512 };
    const updates: SettingsUpdateRequest_Deserialize[] = [];
    const view = { ...settingsView(true), global: { developer_mode_enabled: true, dynamic_memory: original, group_dynamic_memory: null } } as unknown as SettingsView;
    await mount("/settings/developer", true, {
      settingsGet: () => ok(view),
      settingsUpdate: (request: SettingsUpdateRequest_Deserialize) => {
        updates.push(request);
        return ok(view);
      },
    });
    fireEvent.click(await row("Use chapter test settings"));
    await waitFor(() => expect(updates).toHaveLength(1));
    expect(updates[0]?.patch).toEqual({
      section: "dynamic_memory",
      value: { enabled: true, run_mode: "auto", summary_message_interval: 6, chapter_summaries_enabled: true, summary_token_budget: 800, summary_chapter_size: 2, summary_recall_enabled: true, summary_recall_token_budget: 512 },
    });
    fireEvent.click(await row("Restore memory settings"));
    await waitFor(() => expect(updates).toHaveLength(3));
    expect(updates[1]?.patch).toEqual({ section: "dynamic_memory", value: original });
    expect(updates[2]?.patch).toEqual({ section: "group_dynamic_memory", value: null });
    await waitFor(() => expect(screen.queryByText("Restore memory settings")).toBeNull());
  });
});
