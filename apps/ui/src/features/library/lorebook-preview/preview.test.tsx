import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { createMemoryHistory } from "@tanstack/react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type {
  ConversationSummary_Serialize,
  LorebookEntryView,
  LorebookTriggerPreview,
  LorebookTriggerPreviewRequest,
  LorebookView_Serialize,
  TimelineMessage_Serialize,
} from "@/api/generated/bindings";
import { createMockTransport, mockAppStatus, type MockCallHandlers } from "@/api/mock-transport";
import { App } from "@/app/bootstrap/App";
import { createAppRuntime } from "@/app/bootstrap/runtime";
import { createTestI18n } from "@/shared/testing/i18n";
import { literalSpans } from "./highlights";

vi.mock("@/api/window-controls", () => ({
  createWindowController: vi.fn().mockResolvedValue(null),
}));
beforeEach(() => {
  vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockReturnValue(600);
  vi.spyOn(HTMLElement.prototype, "offsetWidth", "get").mockReturnValue(1000);
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});
const ok = <T,>(data: T) => ({ status: "ok" as const, data });
const entry = (id: string, patch: Partial<LorebookEntryView> = {}): LorebookEntryView => ({
  id,
  title: id,
  content: `${id} content`,
  keywords: ["dragon"],
  secondary_keywords: [],
  secondary_logic: "and_any",
  enabled: true,
  always_active: false,
  case_sensitive: false,
  keyword_mode: "literal",
  priority: 7,
  ordinal: 0,
  revision: 1,
  created_at: 1,
  updated_at: 1,
  ...patch,
});
const book: LorebookView_Serialize = {
  lorebook: {
    id: "book",
    name: "World of Welan",
    status: "active",
    detection: "recent_messages",
    icon: null,
    revision: 4,
    created_at: 1,
    updated_at: 1,
  },
  entries: [
    entry("Dragon"),
    entry("Always", { always_active: true }),
    entry("Disabled", { enabled: false }),
    entry("No keys", { keywords: [] }),
    entry("Waiting", { keywords: ["gate"] }),
  ],
};
const preview: LorebookTriggerPreview = {
  scan_depth: 2,
  scanned_message_ids: ["recent", "last"],
  active_lorebook_ids: ["book"],
  skipped: [],
  entries: [
    {
      position: 0,
      source: { type: "conversation" },
      lorebook_id: "book",
      lorebook_name: "World of Welan",
      entry_id: "Dragon",
      title: "Dragon",
      matched_keywords: ["dragon"],
    matched_secondary_keywords: [],
      matched_message_ids: ["recent"],
      matched_in_composer: true,
      always_active: false,
      token_count: 9,
    },
    {
      position: 1,
      source: { type: "conversation" },
      lorebook_id: "book",
      lorebook_name: "World of Welan",
      entry_id: "Always",
      title: "Always",
      matched_keywords: [],
      matched_secondary_keywords: [],
      matched_message_ids: [],
      matched_in_composer: false,
      always_active: true,
      token_count: 4,
    },
  ],
};
const chat: ConversationSummary_Serialize = {
  id: "chat",
  kind: "direct",
  title: "At the gate",
  avatars: [],
  background: null,
  revision: 1,
  last_message_preview: "Another dragon",
  updated_at: 1,
  archived: false,
  source: { type: "direct", character_id: "character" },
  message_count: 3,
  missing_models: [],
  memory_blocked: null,
  origin_conversation_id: null,
  origin_message_id: null,
};
const message = (id: string, text: string): TimelineMessage_Serialize => ({
  id,
  role: "user",
  author_participant_id: null,
  parts: [{ type: "text", text }],
  reasoning: null,
  created_at: 1,
  effective_time: 1,
  candidate_index: null,
  candidate_count: 0,
  pinned: false,
  scene_image: null,
});
const view = () => ({
  id: "chat",
  kind: "direct",
  title: "At the gate",
  participants: [
    { id: "p-user", role: "user", name: "You", character_id: null, avatar: null },
    { id: "p-ada", role: "character", name: "Ada", character_id: "character", avatar: null },
  ],
});
const inChat = "?character=character&chat=chat";
async function setup(override: MockCallHandlers = {}, query = "") {
  const requests: LorebookTriggerPreviewRequest[] = [];
  const transport = createMockTransport({
    calls: {
      appStatus: () => ok({ ...mockAppStatus, ui_state: { onboarding: { completed: true } } }),
      settingsGet: () => ok({ global: { dynamic_memory: { enabled: false } } } as never),
      charactersList: () =>
        ok({ items: [{ id: "character", name: "Ada", avatar: null } as never], next_cursor: null }),
      conversationsLatestByCharacter: () => ok({ items: [], next_cursor: null }),
      conversationsList: () => ok({ items: [chat], next_cursor: null }),
      conversationOpen: () => ok(view() as never),
      conversationMessages: () =>
        ok({
          items: [
            message("old", "Old dragon"),
            message("recent", "A dragon arrives"),
            message("last", "Another dragon"),
          ],
          next_cursor: null,
        }),
      jobsList: () => ok({ items: [], next_cursor: null }),
      lorebookGet: () => ok(book),
      lorebookTriggerPreview: (request) => {
        requests.push(request);
        return ok(preview);
      },
      ...override,
    },
  });
  const runtime = await createAppRuntime({
    transport,
    history: createMemoryHistory({ initialEntries: [`/library/lorebooks/book/preview${query}`] }),
    i18n: await createTestI18n("en"),
  });
  await act(async () => {
    render(<App runtime={runtime} />);
  });
  return { runtime, requests, transport };
}
const entryButton = (title: string) =>
  screen
    .getAllByRole("button")
    .find((button) => button.textContent?.startsWith(`${title}${title} content`))!;

describe("lorebook trigger preview", () => {
  it("opens on free text without listing any chats", async () => {
    const listed: unknown[] = [];
    const { requests } = await setup({
      conversationsList: (request) => {
        listed.push(request);
        return ok({ items: [chat], next_cursor: null });
      },
    });
    expect(await screen.findByText("Comes in · 2")).toBeTruthy();
    expect(requests).toContainEqual({ mode: "editor", lorebook_id: "book", text: "", character_id: null });
    fireEvent.change(screen.getByRole("textbox", { name: "Text to test" }), {
      target: { value: "a dragon at the gate" },
    });
    await waitFor(() =>
      expect(requests).toContainEqual({
        mode: "editor",
        lorebook_id: "book",
        text: "a dragon at the gate",
        character_id: null,
      }),
    );
    expect(screen.getByText("Comes in · 2")).toBeTruthy();
    expect(listed.filter((request) => (request as { lorebook_id: string | null }).lorebook_id)).toEqual([]);
  });
  it("tests the text with a character's lorebooks too", async () => {
    const { requests } = await setup();
    await screen.findByText("Comes in · 2");
    fireEvent.click(screen.getByRole("button", { name: "Choose a character" }));
    fireEvent.click(await screen.findByRole("menuitem", { name: /Ada$/ }));
    await waitFor(() =>
      expect(requests).toContainEqual({ mode: "editor", lorebook_id: "book", text: "", character_id: "character" }),
    );
    expect(await screen.findByRole("button", { name: "Choose a chat" })).toBeTruthy();
  });
  it("lists every chat of the character, those using the book first, with search", async () => {
    const other = { ...chat, id: "other", title: "Quiet inn" };
    const { requests } = await setup(
      {
        conversationsList: (request) =>
          ok({ items: request.lorebook_id ? [chat] : [other, chat], next_cursor: null }),
      },
      "?character=character",
    );
    fireEvent.click(await screen.findByRole("button", { name: "Choose a chat" }));
    const items = await screen.findAllByRole("menuitem");
    expect(items.map((item) => item.textContent)).toEqual([
      expect.stringContaining("No chat"),
      expect.stringContaining("At the gate"),
      expect.stringContaining("Quiet inn"),
    ]);
    expect(screen.getByText("Use this lorebook")).toBeTruthy();
    expect(screen.getByText("Other chats")).toBeTruthy();
    fireEvent.change(screen.getByRole("textbox", { name: "Search chats" }), { target: { value: "inn" } });
    expect(screen.queryByRole("menuitem", { name: /At the gate/ })).toBeNull();
    fireEvent.change(screen.getByRole("textbox", { name: "Search chats" }), { target: { value: "" } });
    fireEvent.click(screen.getByRole("menuitem", { name: /At the gate/ }));
    await screen.findByText("Old dragon");
    expect(requests).toContainEqual({
      mode: "conversation",
      conversation_id: "chat",
      composer_text: null,
      speaker_character_id: null,
      lorebook_id: "book",
    });
  });
  it("marks the scan window of a chat and opens an entry from a word", async () => {
    await setup({}, inChat);
    expect(await screen.findByText("Comes in · 2")).toBeTruthy();
    expect(screen.getByText("Stays out · 3")).toBeTruthy();
    expect(screen.getByText("2 of 5 entries come in · 13 tokens")).toBeTruthy();
    const old = document.querySelector<HTMLElement>('[data-message-id="old"]')!;
    const recent = document.querySelector<HTMLElement>('[data-message-id="recent"]')!;
    expect(old.getAttribute("data-scanned")).toBe("false");
    expect(recent.getAttribute("data-scanned")).toBe("true");
    expect(screen.getByText("Scanned from here")).toBeTruthy();
    expect(within(old).queryByRole("button", { name: "dragon" })).toBeNull();
    const last = document.querySelector<HTMLElement>('[data-message-id="last"]')!;
    expect(within(last).queryByRole("button", { name: "dragon" })).toBeNull();
    fireEvent.click(within(recent).getByRole("button", { name: "dragon" }));
    expect(await screen.findByRole("textbox", { name: "Content" })).toBeTruthy();
  });
  it("tests a draft as the chat's next message without reloading the entries", async () => {
    const { requests } = await setup({}, inChat);
    await screen.findByText("Comes in · 2");
    fireEvent.change(screen.getByRole("textbox", { name: "Text to test" }), {
      target: { value: "dragon in the gate" },
    });
    await waitFor(() =>
      expect(requests).toContainEqual({
        mode: "conversation",
        conversation_id: "chat",
        composer_text: "dragon in the gate",
        speaker_character_id: null,
        lorebook_id: "book",
      }),
    );
    expect(screen.getByText("Comes in · 2")).toBeTruthy();
    expect(screen.queryByRole("status")).toBeNull();
  });
  it("keeps the visible messages in place when loading older history", async () => {
    await setup(
      {
        conversationMessages: (request) =>
          ok({
            items: request.before_cursor
              ? [message("older", "Earlier history")]
              : [message("recent", "A dragon arrives")],
            next_cursor: request.before_cursor ? null : "older-page",
          }),
      },
      inChat,
    );
    await screen.findByText("Comes in · 2");
    const scroller = document.querySelector('[data-message-id="recent"]')!.parentElement!.parentElement!;
    Object.defineProperty(scroller, "scrollHeight", {
      configurable: true,
      get: () => (scroller.querySelector('[data-message-id="older"]') ? 1400 : 1000),
    });
    scroller.scrollTop = 120;
    fireEvent.scroll(scroller);
    fireEvent.click(screen.getByRole("button", { name: "Load older messages" }));
    await screen.findByText("Earlier history");
    expect(scroller.scrollTop).toBe(520);
  });
  it("refreshes after a chat turn", async () => {
    const { transport, requests } = await setup({}, inChat);
    await screen.findByText("Comes in · 2");
    const before = requests.length;
    await act(async () =>
      transport.emitAppEvent({ type: "generation_settled", conversation_id: "chat", turn_id: "turn" }),
    );
    await waitFor(() => expect(requests.length).toBeGreaterThan(before));
  });
  it("opens the entries from the summary on mobile", async () => {
    await setup(
      {
        appStatus: () =>
          ok({ ...mockAppStatus, platform: "android", ui_state: { onboarding: { completed: true } } }),
      },
      inChat,
    );
    fireEvent.click(await screen.findByRole("button", { name: /2 of 5 entries come in · 13 tokens/ }));
    expect(await screen.findByText("Comes in · 2")).toBeTruthy();
    expect(screen.getByText("Entries 2/5")).toBeTruthy();
    expect(screen.queryByText("Old dragon")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Lorebook" }));
    expect(await screen.findByText("Old dragon")).toBeTruthy();
  });
  it("confirms removal and sends only the chosen entry mutation", async () => {
    const writes: unknown[] = [];
    await setup({
      lorebookEntriesMutate: (request) => {
        writes.push(request);
        return ok(book);
      },
    });
    await screen.findByText("Comes in · 2");
    fireEvent.click(entryButton("Dragon"));
    fireEvent.click(await screen.findByRole("button", { name: "Delete entry" }));
    expect(writes).toEqual([]);
    fireEvent.click(await screen.findByRole("button", { name: "Delete" }));
    await waitFor(() => expect(writes).toHaveLength(1));
    expect(writes[0]).toMatchObject({
      expected_revision: 4,
      lorebook_id: "book",
      mutations: [{ type: "remove", entry_id: "Dragon" }],
    });
  });
  it("retains the entry draft and exact operation payload after a failed save", async () => {
    const writes: unknown[] = [];
    await setup({
      lorebookEntriesMutate: (request) => {
        writes.push(structuredClone(request));
        return writes.length === 1
          ? { status: "error", error: { code: "unavailable", message: "temporary", details: null } }
          : ok({ ...book, lorebook: { ...book.lorebook, revision: 5 } });
      },
    });
    await screen.findByText("Comes in · 2");
    fireEvent.click(entryButton("Dragon"));
    const content = await screen.findByRole("textbox", { name: "Content" });
    fireEvent.change(content, { target: { value: "Changed content" } });
    fireEvent.click(screen.getByRole("button", { name: "Save entry" }));
    const retry = await screen.findByRole("button", { name: "Try again" });
    expect((content as HTMLTextAreaElement).value).toBe("Changed content");
    fireEvent.click(retry);
    await waitFor(() => expect(writes).toHaveLength(2));
    expect(writes[0]).toEqual(writes[1]);
    expect(writes[0]).toMatchObject({
      expected_revision: 4,
      mutations: [
        {
          type: "update",
          entry_id: "Dragon",
          entry: { content: "Changed content", priority: 7, enabled: true, keyword_mode: "literal" },
        },
      ],
    });
  });
});

describe("literal highlight decoration", () => {
  it("uses backend provenance and suppresses regex and wildcard marks", () => {
    const item = { entry: entry("Dragon"), match: preview.entries[0]! };
    expect(literalSpans("DRAGON dragon", [item], "recent")).toHaveLength(2);
    expect(literalSpans("dragon", [item], "last")).toEqual([]);
    expect(
      literalSpans(
        "dragon",
        [{ ...item, entry: { ...item.entry, case_sensitive: true } }],
        "recent",
      ),
    ).toHaveLength(1);
    expect(
      literalSpans(
        "DRAGON",
        [{ ...item, entry: { ...item.entry, case_sensitive: true } }],
        "recent",
      ),
    ).toEqual([]);
    expect(
      literalSpans(
        "dragon",
        [{ ...item, entry: { ...item.entry, keyword_mode: "regex" } }],
        "recent",
      ),
    ).toEqual([]);
    expect(
      literalSpans(
        "dragon",
        [{ ...item, match: { ...item.match, matched_keywords: ["drag*"] } }],
        "recent",
      ),
    ).toEqual([]);
  });
});
