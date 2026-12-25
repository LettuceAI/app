import { act, cleanup, configure, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { createMemoryHistory } from "@tanstack/react-router";
import { afterEach, describe, expect, it, vi } from "vitest";
import type {
  ConversationSettingsView, ConversationView, JobView_Serialize, MemoryAddRequest, MemoryCategory, MemoryCyclePage, MemoryCycleView, MemoryItemView, MemoryMode, MemoryStatusView, MemorySummaryPartsView, MemorySummaryView, TimelineMessage,
} from "@/api/generated/bindings";
import { createMockTransport, mockAppStatus, type MockCallHandlers, type MockStreamHandlers } from "@/api/mock-transport";
import { App } from "@/app/bootstrap/App";
import { createAppRuntime } from "@/app/bootstrap/runtime";
import { createTestI18n } from "@/shared/testing/i18n";
import { queryKeys } from "@/api/query-keys";

vi.mock("@/api/window-controls", () => ({ createWindowController: vi.fn().mockResolvedValue(null) }));

configure({ asyncUtilTimeout: 4000 });

afterEach(() => {
  cleanup();
});

function message(id: string, role: TimelineMessage["role"], text: string, patch: Partial<TimelineMessage> = {}): TimelineMessage {
  return {
    id, role, author_participant_id: role === "user" ? "pu" : "pc", parts: [{ type: "text", text }], reasoning: null,
    created_at: 1_700_000_000_000, effective_time: 1_700_000_000_000, candidate_index: null, candidate_count: 1, pinned: false, scene_image: null, ...patch,
  };
}

function conversation(messages: TimelineMessage[]): ConversationView {
  return {
    id: "c1", origin_conversation_id: null, origin_message_id: null, kind: "direct", title: "Harbour", branch: { branch_id: "b", head_message_id: null },
    participants: [
      { id: "pu", role: "user", name: "Hunter", character_id: null, avatar: null },
      { id: "pc", role: "character", name: "Cassian", character_id: "ch1", avatar: null },
    ],
    messages: { items: messages, next_cursor: null }, pending_turn_id: null, can_send: true, revision: 4, settings_revision: 2, archived: false,
    source: { type: "direct", character_id: "ch1" }, missing_models: [], memory_blocked: null,
  };
}

function settingsFor(mode: MemoryMode): ConversationSettingsView {
  return {
    conversation_id: "c1", kind: "direct", title: "Harbour", revision: 4, settings_revision: 2, author_note: null,
    persona: { id: null, source: "app_default" }, prompt: { id: null, source: "app_default" },
    lorebooks: { ids: [], source: "app_default" }, model: { id: "m1", source: "character" }, background: { asset: null, hidden: false, source: "character" },
    scene: { id: null, source: "app_default" }, memory: { mode, source: "app_default" },
    disable_character_lorebooks: null, disable_character_notes: null, companion_mode: null, companion_pause: false, speaker_selection: null, members: null, model_settings: { chat_parameters: {}, llama_cpp: {}, stable_diffusion: {} } as never, time: { enabled: false, mode: "live", anchor_at: null, set_at: null, effective_at: 1_700_000_000_000 }, companion: false,
  };
}

function item(id: string, text: string, patch: Partial<MemoryItemView> = {}): MemoryItemView {
  return {
    id, short_id: id, text, category: null, origin: "user", pinned: false, temperature: "hot", observed_at: null, observed_time_precision: null,
    token_count: 12, cycle_label: null, ...patch,
  };
}

const idleStatus: MemoryStatusView = {
  run_mode: "auto", interval: 20, messages_since_last_cycle: 8, messages_until_next_cycle: 12, total_conversation_messages: 28, pending_approval_count: null,
  skipped: false, latest_cycle_status: null, latest_job_id: null, failure: null, paused_reason: null,
};

function cycle(id: string, patch: Partial<MemoryCycleView> = {}): MemoryCycleView {
  return {
    run_id: id, job_id: `job-${id}`, started_at: 1_700_000_000_000, label: "1-20", window_start: 1, window_end: 20, status: "complete", failure: null,
    summary: null, summary_steps: [], actions: [], reverted: false, revertable: false, blocked_by: null, model_name: "Qwen 27B", provider_label: null, ...patch,
  };
}

interface World {
  revision: number;
  items: MemoryItemView[];
  summary: MemorySummaryView | null;
  summary_parts?: MemorySummaryPartsView | null;
  status: MemoryStatusView;
  cycles: MemoryCycleView[];
  pinned: TimelineMessage[];
  allowed_categories: MemoryCategory[];
}

interface Setup {
  mode?: MemoryMode;
  world?: Partial<World>;
  calls?: MockCallHandlers;
  streams?: MockStreamHandlers;
  path?: string;
  messages?: TimelineMessage[];
}

interface Call {
  command: string;
  request: Record<string, unknown>;
}

async function open(setup: Setup = {}) {
  const world: World = { revision: 5, items: [], summary: null, status: idleStatus, cycles: [], pinned: [], allowed_categories: ["character_trait", "relationship", "plot_event", "world_detail", "preference", "other"], ...setup.world };
  const calls: Call[] = [];
  const edit = (command: string) => (request: Record<string, unknown>) => {
    calls.push({ command, request });
    world.revision += 1;
    return { status: "ok" as const, data: { revision: world.revision, memory_id: null } };
  };
  const transport = createMockTransport({
      calls: {
        appStatus: () => ({ status: "ok", data: { ...mockAppStatus, platform: "other", ui_state: { onboarding: { completed: true } } } }),
        conversationOpen: () => ({ status: "ok", data: conversation(setup.messages ?? [message("a1", "assistant", "Sit down.")]) }),
        conversationSettingsGet: () => ({ status: "ok", data: settingsFor(setup.mode ?? "dynamic") }),
        modelsList: () => ({ status: "ok", data: { models: [], default_model_id: null, revision: 1 } }),
        providerAccountsList: () => ({ status: "ok", data: [] }),
        charactersList: () => ({ status: "ok", data: { items: [], next_cursor: null } }),
        conversationsLatestByCharacter: () => ({ status: "ok", data: { items: [], next_cursor: null } }),
        conversationsList: () => ({ status: "ok", data: { items: [], next_cursor: null } }),
        memoryGet: () => ({ status: "ok", data: { items: world.items, summary: world.summary, summary_parts: world.summary_parts ?? null, status: world.status, revision: world.revision, allowed_categories: world.allowed_categories } }),
        memoryCycles: (request: { cursor: string | null }) => {
          const second = world.cycles.length > 2;
          const page = request.cursor === null ? (second ? world.cycles.slice(0, 2) : world.cycles) : world.cycles.slice(2);
          return { status: "ok", data: { items: page, next_cursor: request.cursor === null && second ? "more" : null } };
        },
        conversationPinnedMessages: () => ({ status: "ok", data: { items: world.pinned, next_cursor: null } }),
        memoryAdd: edit("memoryAdd"),
        memoryUpdate: edit("memoryUpdate"),
        memoryDelete: edit("memoryDelete"),
        memoryPin: edit("memoryPin"),
        memorySetTemperature: edit("memorySetTemperature"),
        memorySummaryUpdate: edit("memorySummaryUpdate"),
        memoryCycleRevert: edit("memoryCycleRevert"),
        memoryTrigger: (request: Record<string, unknown>) => {
          calls.push({ command: "memoryTrigger", request });
          return { status: "ok", data: { job_id: "job-new" } };
        },
        memoryRetry: (request: Record<string, unknown>) => {
          calls.push({ command: "memoryRetry", request });
          return { status: "ok", data: { job_id: "job-new" } };
        },
        memorySkip: (request: Record<string, unknown>) => {
          calls.push({ command: "memorySkip", request });
          world.status = { ...world.status, pending_approval_count: null };
          return { status: "ok", data: null };
        },
        memoryErrorDismiss: (request: Record<string, unknown>) => {
          calls.push({ command: "memoryErrorDismiss", request });
          world.status = { ...world.status, failure: null };
          return { status: "ok", data: null };
        },
        jobCancel: (request: Record<string, unknown>) => {
          calls.push({ command: "jobCancel", request });
          world.status = { ...world.status, latest_cycle_status: "cancelled" };
          return { status: "ok", data: null };
        },
        messagePin: (request: Record<string, unknown>) => {
          calls.push({ command: "messagePin", request });
          world.pinned = world.pinned.filter((entry) => entry.id !== request.message_id);
          return { status: "ok", data: { message: message("p1", "assistant", "x"), revision: 5 } };
        },
        conversationMessagesAround: (request: Record<string, unknown>) => {
          calls.push({ command: "conversationMessagesAround", request });
          return { status: "ok", data: { items: [message(String(request.message_id), "assistant", "Found it.")], before_cursor: null, after_cursor: null } };
        },
        ...setup.calls,
      },
      ...(setup.streams ? { streams: setup.streams } : {}),
  });
  const runtime = await createAppRuntime({
    transport,
    history: createMemoryHistory({ initialEntries: [setup.path ?? "/chat/c1/memory"] }),
    i18n: await createTestI18n("en"),
  });
  await act(async () => {
    render(<App runtime={runtime} />);
  });
  const called = (command: string) => calls.filter((entry) => entry.command === command);
  return { runtime, transport, world, calls, called };
}

const tabNames = () => screen.getAllByRole("tab").map((tab) => (tab.textContent ?? "").replace(/\d+$/, ""));

describe("chat memory page", () => {
  it.each([
    { type: "conversation_changed", conversation_id: "c1" },
    { type: "generation_settled", conversation_id: "c1", turn_id: "t1" },
  ] as const)("updates the message counter without leaving the page after $type", async (event) => {
    const { runtime, transport, world } = await open();
    await screen.findByText("Next update in 12 messages");
    await waitFor(() => expect(runtime.queryClient.isFetching({ queryKey: queryKeys.memory.detail("c1") })).toBe(0));
    world.status = { ...world.status, messages_since_last_cycle: 9, messages_until_next_cycle: 11, total_conversation_messages: 29 };
    await act(async () => transport.emitAppEvent(event));
    expect(await screen.findByText("Next update in 11 messages")).toBeTruthy();
    expect(screen.getByText("9 of 20")).toBeTruthy();
    expect(runtime.router.state.location.pathname).toBe("/chat/c1/memory");
  });

  it("shows three tabs in dynamic mode and two in manual mode", async () => {
    await open({ mode: "dynamic" });
    await screen.findByPlaceholderText("Search memories");
    expect(tabNames()).toEqual(["Memories", "Activity", "Pinned"]);
    expect(screen.getByText("Next update in 12 messages")).toBeTruthy();
    cleanup();
    await open({ mode: "manual" });
    await screen.findByPlaceholderText("Search memories");
    expect(tabNames()).toEqual(["Memories", "Pinned"]);
    expect(screen.queryByText("Next update in 12 messages")).toBeNull();
    expect(screen.getByText("Context summary")).toBeTruthy();
  });

  it("explains that memory is off and opens the chat settings", async () => {
    const { runtime } = await open({ mode: "disabled" });
    expect(await screen.findByText("Memory is off for this chat")).toBeTruthy();
    expect(screen.queryByRole("tab")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Open chat settings" }));
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/chat/c1"));
    expect(runtime.router.state.location.search).toEqual({ panel: "settings" });
  });

  it("adds a memory with its category and date using the latest revision", async () => {
    const { called } = await open({ mode: "manual" });
    fireEvent.click(await screen.findByRole("button", { name: "Add memory" }));
    const dialog = await screen.findByRole("dialog", { name: "Add memory" });
    fireEvent.change(within(dialog).getByPlaceholderText("What should the character remember?"), { target: { value: "He hums when he cooks." } });
    fireEvent.change(within(dialog).getByRole("combobox"), { target: { value: "preference" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Add" }));
    await waitFor(() => expect(called("memoryAdd")).toHaveLength(1));
    expect(called("memoryAdd")[0]?.request).toMatchObject({
      conversation_id: "c1", text: "He hums when he cooks.", category: "preference", observed_at: null, expected_revision: 5,
    });
    expect(typeof called("memoryAdd")[0]?.request.client_operation_id).toBe("string");
  });

  it("edits only the fields that changed and keeps the rest", async () => {
    const { called } = await open({ world: { items: [item("m1", "Likes black coffee.", { category: "preference" })] } });
    fireEvent.click(await screen.findByRole("button", { name: /Likes black coffee/ }));
    const dialog = await screen.findByRole("dialog", { name: "Memory" });
    fireEvent.change(within(dialog).getByDisplayValue("Likes black coffee."), { target: { value: "Likes black coffee, no sugar." } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Save" }));
    await waitFor(() => expect(called("memoryUpdate")).toHaveLength(1));
    expect(called("memoryUpdate")[0]?.request).toMatchObject({
      memory_id: "m1", text: "Likes black coffee, no sugar.", category: { type: "keep" }, observed_at: { type: "keep" }, expected_revision: 5,
    });
    expect(called("memorySetTemperature")).toHaveLength(0);
    expect(called("memoryPin")).toHaveLength(0);
  });

  it("applies text, temperature and pin one after another with rising revisions", async () => {
    let finishUpdate: () => void = () => {};
    const gate = new Promise<void>((resolve) => {
      finishUpdate = resolve;
    });
    const { called, world } = await open({
      world: { items: [item("m1", "Likes black coffee.", { temperature: "cold" })] },
      calls: {
        memoryUpdate: async (request: Record<string, unknown>) => {
          await gate;
          world.revision += 1;
          return { status: "ok", data: { revision: world.revision, memory_id: String(request.memory_id) } };
        },
      },
    });
    fireEvent.click(await screen.findByRole("button", { name: /Likes black coffee/ }));
    const dialog = await screen.findByRole("dialog", { name: "Memory" });
    fireEvent.change(within(dialog).getByDisplayValue("Likes black coffee."), { target: { value: "Likes tea." } });
    fireEvent.click(within(dialog).getByRole("radio", { name: "Hot" }));
    fireEvent.click(within(dialog).getByRole("switch", { name: "Pinned" }));
    fireEvent.click(within(dialog).getByRole("button", { name: "Save" }));
    await waitFor(() => expect(world.revision).toBe(5));
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(called("memorySetTemperature")).toHaveLength(0);
    expect(called("memoryPin")).toHaveLength(0);
    await act(async () => {
      finishUpdate();
    });
    await waitFor(() => expect(called("memoryPin")).toHaveLength(1));
    expect(called("memorySetTemperature")[0]?.request).toMatchObject({ memory_id: "m1", temperature: "hot", expected_revision: 6 });
    expect(called("memoryPin")[0]?.request).toMatchObject({ memory_id: "m1", pinned: true, expected_revision: 7 });
  });

  it("deletes a memory only after the confirmation", async () => {
    const { called } = await open({ world: { items: [item("m1", "Likes black coffee.")] } });
    fireEvent.click(await screen.findByRole("button", { name: /Likes black coffee/ }));
    const dialog = await screen.findByRole("dialog", { name: "Memory" });
    fireEvent.click(within(dialog).getByRole("button", { name: "Delete" }));
    fireEvent.click(within(await screen.findByRole("dialog", { name: "Delete this memory?" })).getByRole("button", { name: "Keep" }));
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(called("memoryDelete")).toHaveLength(0);
    fireEvent.click(within(await screen.findByRole("dialog", { name: "Memory" })).getByRole("button", { name: "Delete" }));
    const confirmation = await screen.findByRole("dialog", { name: "Delete this memory?" });
    fireEvent.click(within(confirmation).getByRole("button", { name: "Delete" }));
    await waitFor(() => expect(called("memoryDelete")).toHaveLength(1));
    expect(called("memoryDelete")[0]?.request).toMatchObject({ memory_id: "m1", expected_revision: 5 });
  });

  it("filters by category and by search text", async () => {
    await open({
      world: {
        items: [
          item("m1", "Likes black coffee.", { category: "preference" }),
          item("m2", "Never mention his daughter.", { category: "boundary", origin: "model", cycle_label: "21-40" }),
          item("m3", "Drives an old truck.", { category: "preference", pinned: true }),
        ],
      },
    });
    await screen.findByText("3 memories · 1 by the model, 2 by you");
    expect(screen.getByText("Messages 21 to 40")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Boundary" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Relationship" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Preference" }));
    expect(screen.queryByText("Never mention his daughter.")).toBeNull();
    expect(screen.getByText("2 found")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "All" }));
    fireEvent.change(screen.getByPlaceholderText("Search memories"), { target: { value: "truck" } });
    expect(screen.getByText("1 found")).toBeTruthy();
    expect(screen.queryByText("Likes black coffee.")).toBeNull();
    fireEvent.change(screen.getByPlaceholderText("Search memories"), { target: { value: "zebra" } });
    expect(screen.getByText('Nothing matches "zebra"')).toBeTruthy();
  });

  it("saves and clears the context summary", async () => {
    const { called } = await open({ world: { summary: { text: "On the road to the coast.", origin: "model", token_count: 7 } } });
    fireEvent.click(await screen.findByRole("button", { name: /Context summary/ }));
    const dialog = await screen.findByRole("dialog", { name: "Context summary" });
    fireEvent.change(within(dialog).getByDisplayValue("On the road to the coast."), { target: { value: "Arrived at the coast." } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Save" }));
    await waitFor(() => expect(called("memorySummaryUpdate")).toHaveLength(1));
    expect(called("memorySummaryUpdate")[0]?.request).toMatchObject({ summary: { type: "set", text: "Arrived at the coast." }, expected_revision: 5 });
    fireEvent.click(await screen.findByRole("button", { name: /Context summary/ }));
    fireEvent.click(within(await screen.findByRole("dialog", { name: "Context summary" })).getByRole("button", { name: "Clear" }));
    await waitFor(() => expect(called("memorySummaryUpdate")).toHaveLength(2));
    expect(called("memorySummaryUpdate")[1]?.request).toMatchObject({ summary: { type: "clear" }, expected_revision: 6 });
  });

  it("shows the summary parts in their own tab and edits or deletes one part in a drawer", async () => {
    const parts: MemorySummaryPartsView = {
      token_budget: 300,
      chapter_size: 2,
      message_count: 24,
      parts: [
        { id: "u-chapter", kind: "chapter", level: 1, origin: "model", message_start: 0, message_end: 12, text: "Mira reached the harbor.", token_count: 40, pending: false, source_count: 0 },
        { id: "u-cycle", kind: "cycle", level: 0, origin: "model", message_start: 12, message_end: 18, text: "She hired a boat.", token_count: 20, pending: false, source_count: 0 },
      ],
    };
    const { called } = await open({ world: { summary: { text: "Mira reached the harbor.\n\nShe hired a boat.", origin: "model", token_count: 60 }, summary_parts: parts } });
    expect(await screen.findByText("2 parts · 1 chapter")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: /Context summary/ }));
    expect(await screen.findByText("60 / 300 tokens")).toBeTruthy();
    expect(screen.getByRole("tab", { name: /^Summary/ }).getAttribute("aria-selected")).toBe("true");
    expect(screen.getByRole("group", { name: "What the summary covers" })).toBeTruthy();
    expect(screen.getByText("Not summarized yet")).toBeTruthy();
    expect(screen.getAllByText("Merges next")).toHaveLength(2);

    fireEvent.click(screen.getByRole("button", { name: /Mira reached the harbor\./ }));
    const chapter = await screen.findByRole("dialog", { name: "Chapter" });
    expect(within(chapter).getByText("Messages 0 to 12 · 40 tokens")).toBeTruthy();
    fireEvent.click(within(chapter).getByRole("button", { name: "Edit" }));
    fireEvent.change(within(chapter).getByDisplayValue("Mira reached the harbor."), { target: { value: "Mira reached the north harbor." } });
    fireEvent.click(within(chapter).getByRole("button", { name: "Save" }));
    await waitFor(() => expect(called("memorySummaryUpdate")).toHaveLength(1));
    expect(called("memorySummaryUpdate")[0]?.request).toMatchObject({ summary: { type: "set", text: "Mira reached the north harbor.\n\nShe hired a boat." } });

    fireEvent.click(screen.getByRole("button", { name: /She hired a boat\./ }));
    const part = await screen.findByRole("dialog", { name: "Part" });
    fireEvent.click(within(part).getByRole("button", { name: "Delete" }));
    fireEvent.click(await screen.findByRole("button", { name: "Delete part" }));
    await waitFor(() => expect(called("memorySummaryUpdate")).toHaveLength(2));
    expect(called("memorySummaryUpdate")[1]?.request).toMatchObject({ summary: { type: "set", text: "Mira reached the harbor." } });

    fireEvent.click(screen.getByRole("button", { name: "Edit as one text" }));
    const sheet = await screen.findByRole("dialog", { name: "Context summary" });
    expect(within(sheet).getByDisplayValue(/She hired a boat\./)).toBeTruthy();
    expect(within(sheet).queryByRole("button", { name: "Show parts" })).toBeNull();
  });

  it("walks into the original parts a chapter was made from, read-only", async () => {
    const asked: Record<string, unknown>[] = [];
    const parts: MemorySummaryPartsView = {
      token_budget: 300,
      chapter_size: 2,
      message_count: 12,
      parts: [{ id: "u-chapter", kind: "chapter", level: 1, origin: "model", message_start: 0, message_end: 12, text: "Mira reached the harbor.", token_count: 40, pending: false, source_count: 2 }],
    };
    await open({
      world: { summary: { text: "Mira reached the harbor.", origin: "model", token_count: 40 }, summary_parts: parts },
      calls: {
        memorySummaryPartSources: (request: Record<string, unknown>) => {
          asked.push(request);
          return {
            status: "ok",
            data: [
              { id: "u-1", kind: "cycle", level: 0, origin: "model", message_start: 0, message_end: 6, text: "Mira left the village at dawn.", token_count: 20, pending: false, source_count: 0 },
              { id: "u-2", kind: "cycle", level: 0, origin: "model", message_start: 6, message_end: 12, text: "She reached the harbor at noon.", token_count: 20, pending: false, source_count: 0 },
            ],
          };
        },
      } as never,
    });
    fireEvent.click(await screen.findByRole("button", { name: /Context summary/ }));
    fireEvent.click(await screen.findByRole("button", { name: /Mira reached the harbor\./ }));
    const drawer = await screen.findByRole("dialog", { name: "Chapter" });
    expect(await within(drawer).findByText("Made from 2 parts")).toBeTruthy();
    fireEvent.click(within(drawer).getByRole("button", { name: /Mira left the village at dawn\./ }));
    const original = await screen.findByRole("dialog", { name: "Part" });
    expect(within(original).getByText(/Read-only original/)).toBeTruthy();
    expect(within(original).queryByRole("button", { name: "Edit" })).toBeNull();
    fireEvent.click(within(original).getByRole("button", { name: "Back" }));
    expect(await screen.findByRole("dialog", { name: "Chapter" })).toBeTruthy();
    expect(asked[0]).toMatchObject({ conversation_id: "c1", part_id: "u-chapter" });
  });

  it("marks a pending part edit and keeps the starting summary out of the budget", async () => {
    const parts: MemorySummaryPartsView = {
      token_budget: 300,
      chapter_size: 2,
      message_count: 24,
      parts: [
        { id: "u-seed", kind: "seed", level: 0, origin: "import", message_start: 0, message_end: 10, text: "An old recap.", token_count: 500, pending: false, source_count: 0 },
        { id: null, kind: "cycle", level: 0, origin: "user", message_start: 10, message_end: 16, text: "She hired a boat, not a raft.", token_count: null, pending: true, source_count: 0 },
      ],
    };
    await open({ world: { summary: { text: "An old recap.\n\nShe hired a boat, not a raft.", origin: "user", token_count: 510 }, summary_parts: parts } });
    fireEvent.click(await screen.findByRole("button", { name: /Context summary/ }));
    expect(await screen.findByText("0 / 300 tokens")).toBeTruthy();
    expect(screen.getAllByText("Starting summary").length).toBeGreaterThan(0);
    expect(screen.getByText("Edited by you")).toBeTruthy();
    expect(screen.getByText("Applied at the next update")).toBeTruthy();
  });
});

describe("memory activity summary steps", () => {
  it("lists what a chapter-mode update did to the summary instead of the whole summary", async () => {
    await open({
      world: {
        cycles: [
          cycle("r1", {
            window_start: 18,
            window_end: 24,
            label: "18-24",
            summary: "The whole published summary.",
            summary_steps: [
              { kind: "cycle", level: 0, origin: "user", message_start: 12, message_end: 18, merged: 1, text: "She hired a boat, not a raft.", token_count: 9 },
              { kind: "cycle", level: 0, origin: "model", message_start: 18, message_end: 24, merged: 0, text: "They sailed at dusk.", token_count: 5 },
              { kind: "chapter", level: 1, origin: "model", message_start: 0, message_end: 12, merged: 2, text: "Mira reached the harbor.", token_count: 6 },
            ],
          }),
        ],
      },
    });
    fireEvent.click(await screen.findByRole("tab", { name: /^Activity/ }));
    fireEvent.click(await screen.findByRole("button", { name: /Messages 18 to 24/ }));
    const steps = await screen.findByRole("list", { name: "Summary" });
    expect(within(steps).getByText("Your edit")).toBeTruthy();
    expect(within(steps).getByText("Took in your change for messages 12 to 18")).toBeTruthy();
    expect(within(steps).getByText("Summarized messages 18 to 24 into a new part")).toBeTruthy();
    expect(within(steps).getByText("Merged 2 parts covering messages 0 to 12 into one chapter")).toBeTruthy();
    expect(screen.queryByText("The whole published summary.")).toBeNull();
  });
});

describe("memory status card", () => {
  it("asks before updating and can skip", async () => {
    const { called } = await open({ world: { status: { ...idleStatus, pending_approval_count: 20 } } });
    expect(await screen.findByText("Update memory?")).toBeTruthy();
    expect(screen.getByText("20 new messages are ready to be summarized into memory.")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Not now" }));
    await waitFor(() => expect(called("memorySkip")).toHaveLength(1));
    await waitFor(() => expect(screen.queryByText("Update memory?")).toBeNull());
    expect(screen.getByText("Next update in 12 messages")).toBeTruthy();
  });

  it("starts an update from the approval and follows its job", async () => {
    const watched: string[] = [];
    const { called } = await open({
      world: { status: { ...idleStatus, pending_approval_count: 20 } },
      streams: {
        jobWatch: (args) => {
          watched.push((args as [{ job_id: string }])[0].job_id);
          return new Promise(() => {});
        },
      },
    });
    fireEvent.click(await screen.findByRole("button", { name: "Update" }));
    await waitFor(() => expect(called("memoryTrigger")).toHaveLength(1));
    expect(await screen.findByText("Updating memory")).toBeTruthy();
    await waitFor(() => expect(watched).toEqual(["job-new"]));
  });

  it("shows a running update and stops it", async () => {
    const job: JobView_Serialize = {
      id: "job-1", kind: "memory_extraction", subject: { kind: "conversation", id: "c1" } as never, subject_detail: null, state: "running",
      progress: { current: 5, total: 10, unit: "items", label_code: null, bytes_per_second: null }, created_at: 1, updated_at: 1, failure: null, result: null,
    };
    const { called } = await open({
      world: { status: { ...idleStatus, latest_cycle_status: "processing", latest_job_id: "job-1" } },
      streams: { jobWatch: () => ({ status: "ok", data: job }) },
    });
    expect(await screen.findByText("Updating memory")).toBeTruthy();
    await waitFor(() => expect(screen.getByRole("progressbar").getAttribute("aria-valuenow")).toBe("50"));
    fireEvent.click(screen.getByRole("button", { name: "Stop" }));
    await waitFor(() => expect(called("jobCancel")).toHaveLength(1));
    expect(called("jobCancel")[0]?.request).toEqual({ job_id: "job-1" });
  });

  it("explains a failure and retries with another model", async () => {
    const { called } = await open({
      world: { status: { ...idleStatus, failure: "provider_unavailable" } },
      calls: {
        modelsList: () => ({
          status: "ok",
          data: {
            models: [{ id: "m9", kind: "chat", display_name: "Local helper", provider_account_id: "a1", external_model_id: "local" } as never],
            default_model_id: null, revision: 1,
          },
        }),
      },
    });
    expect(await screen.findByText("Memory update failed")).toBeTruthy();
    expect(screen.getByText("The provider didn't answer.")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    await waitFor(() => expect(called("memoryRetry")).toHaveLength(1));
    expect(called("memoryRetry")[0]?.request).toMatchObject({ conversation_id: "c1", model_profile_id: null });
  });

  it("explains an invalid model response without blaming provider rejection", async () => {
    const { called } = await open({ world: { status: { ...idleStatus, failure: "invalid_response" } } });
    expect(await screen.findByText("The model's memory response could not be processed. Try the cycle again.")).toBeTruthy();
    expect(screen.queryByText("The provider rejected the request.")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    await waitFor(() => expect(called("memoryRetry")).toHaveLength(1));
  });

  it("sends the picked model when retrying with another one", async () => {
    const { called } = await open({
      world: { status: { ...idleStatus, failure: "timed_out" } },
      calls: {
        modelsList: () => ({
          status: "ok",
          data: {
            models: [{ id: "m9", kind: "chat", display_name: "Local helper", provider_account_id: "a1", external_model_id: "local" } as never],
            default_model_id: null, revision: 1,
          },
        }),
        providerAccountsList: () => ({ status: "ok", data: [{ id: "a1", provider_kind: "openai", protocol: "open_ai_compatible", label: "Provider", base_url: null, enabled: true, streaming_enabled: true, allow_invalid_tls: false, api_key_set: true, config: {}, revision: 1, created_at: 1, updated_at: 1 }] }),
      },
    });
    fireEvent.click(await screen.findByRole("button", { name: "Use another model" }));
    fireEvent.click(await screen.findByRole("radio", { name: /Local helper/ }));
    await waitFor(() => expect(called("memoryRetry")).toHaveLength(1));
    expect(called("memoryRetry")[0]?.request).toMatchObject({ model_profile_id: "m9" });
  });

  it("dismisses a failure", async () => {
    const { called } = await open({ world: { status: { ...idleStatus, failure: "internal" } } });
    await screen.findByText("Memory update failed");
    fireEvent.click(within(screen.getByText("Memory update failed").closest("[role=alert]") as HTMLElement).getByRole("button", { name: "Dismiss" }));
    await waitFor(() => expect(called("memoryErrorDismiss")).toHaveLength(1));
  });

  it("updates now from the idle card and says manual runs only start here", async () => {
    const { called } = await open({ world: { status: { ...idleStatus, run_mode: "ask_first" } } });
    expect(await screen.findByText("Ask first · every 20 messages")).toBeTruthy();
    expect(screen.getByText("8 of 20")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Update now" }));
    await waitFor(() => expect(called("memoryTrigger")).toHaveLength(1));
    cleanup();
    await open({ world: { status: { ...idleStatus, run_mode: "manual" } } });
    expect(await screen.findByText("Manual · updates only run when you start them here")).toBeTruthy();
  });
});

describe("memory activity and pinned tabs", () => {
  const cycles = [
    cycle("r3", { window_start: 41, window_end: 60, label: "41-60", summary: "The trip took shape.", actions: [{ kind: "created", memory_id: "m1", text: "Afraid of flying.", proposed_text: null, category: null, observed_at: null, skip_reason: null, duplicate: null }], revertable: true }),
    cycle("r2", { window_start: 21, window_end: 40, label: "21-40", status: "failed", failure: "timed_out" }),
    cycle("r1", { window_start: 1, window_end: 20, label: "1-20", revertable: false, blocked_by: "r3", actions: [{ kind: "soft_deleted", memory_id: null, text: "The safehouse.", proposed_text: null, category: null, observed_at: null, skip_reason: null, duplicate: null }] }),
  ];

  it("says a blocked cycle failed before naming what builds on it", async () => {
    await open({ world: { cycles: [{ ...cycles[0]!, model_name: "GPT-4o", provider_label: "Router" }, cycle("r2", { window_start: 21, window_end: 40, label: "21-40", status: "failed", failure: "invalid_response", blocked_by: "r3" })] } });
    fireEvent.click(await screen.findByRole("tab", { name: /^Activity/ }));
    expect(await screen.findByText(/ - Model: Router - GPT-4o$/)).toBeTruthy();
    expect(screen.getByText(/ - Model: Qwen 27B$/)).toBeTruthy();
    fireEvent.click(await screen.findByRole("button", { name: /Messages 21 to 40/ }));
    expect(await screen.findByText("This update failed. Can't be undone: the update for Messages 41 to 60 builds on it.")).toBeTruthy();
  });

  it("pages the cycles, explains a blocked undo and undoes after confirmation", async () => {
    const { called } = await open({ world: { cycles } });
    fireEvent.click(await screen.findByRole("tab", { name: /^Activity/ }));
    fireEvent.click(await screen.findByRole("button", { name: /Messages 41 to 60/ }));
    expect(await screen.findByText("Afraid of flying.")).toBeTruthy();
    expect(screen.getByText("Added")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: /Messages 21 to 40/ }));
    expect(await screen.findByText("The model took too long to answer.")).toBeTruthy();
    expect(screen.getByText("Failed")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Show older updates" }));
    fireEvent.click(await screen.findByRole("button", { name: /Messages 1 to 20/ }));
    expect(await screen.findByText("Can't be undone: the update for Messages 41 to 60 builds on it.")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: /Messages 41 to 60/ }));
    fireEvent.click(await screen.findByRole("button", { name: "Undo this update" }));
    fireEvent.click(await screen.findByRole("button", { name: "Keep" }));
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(called("memoryCycleRevert")).toHaveLength(0);
    fireEvent.click(screen.getByRole("button", { name: "Undo this update" }));
    fireEvent.click(await screen.findByRole("button", { name: "Undo update" }));
    await waitFor(() => expect(called("memoryCycleRevert")).toHaveLength(1));
    expect(called("memoryCycleRevert")[0]?.request).toMatchObject({ run_id: "r3", expected_revision: 5 });
  });

  it("says why a proposed memory was skipped or already known", async () => {
    const reasons = [cycle("r4", { window_start: 61, window_end: 80, label: "61-80", actions: [
      { kind: "skipped", memory_id: null, text: null, proposed_text: "Mira keeps every letter her brother sent.", category: null, observed_at: null, skip_reason: "text_too_long", duplicate: null },
      { kind: "duplicate_skipped", memory_id: "m1", text: null, proposed_text: "Fears flying.", category: null, observed_at: null, skip_reason: null, duplicate: { kind: "same_meaning", existing_text: "Afraid of flying.", similarity_basis_points: 9512, threshold_basis_points: 9300 } },
      { kind: "duplicate_skipped", memory_id: "gone", text: null, proposed_text: "A missing comparison.", category: null, observed_at: null, skip_reason: null, duplicate: { kind: "same_text", existing_text: null, similarity_basis_points: null, threshold_basis_points: null } },
    ] })];
    await open({ world: { cycles: reasons } });
    fireEvent.click(await screen.findByRole("tab", { name: /^Activity/ }));
    fireEvent.click(await screen.findByRole("button", { name: /Messages 61 to 80/ }));
    expect(await screen.findByText("Mira keeps every letter her brother sent.")).toBeTruthy();
    expect(screen.getByText("Longer than 280 characters")).toBeTruthy();
    expect(screen.getByText('"Fears flying." is a duplicate of "Afraid of flying.".')).toBeTruthy();
    expect(screen.getByText("(95% similar, limit 93%)")).toBeTruthy();
    expect(screen.queryByText("m1")).toBeNull();
    expect(screen.getByText("A missing comparison.")).toBeTruthy();
    expect(screen.getByText("Matches a memory that is gone now (same text)")).toBeTruthy();
  });

  it("adds a skipped memory anyway and brings removed ones back once", async () => {
    const restorable = [cycle("r5", { window_start: 81, window_end: 100, label: "81-100", actions: [
      { kind: "deleted", memory_id: "d1", text: "Mira hates the sea.", proposed_text: null, category: "preference", observed_at: 1_700_000_000_000, skip_reason: null, duplicate: null },
      { kind: "soft_deleted", memory_id: "c1", text: "The old lighthouse.", proposed_text: null, category: null, observed_at: null, skip_reason: null, duplicate: null },
      { kind: "duplicate_skipped", memory_id: "m1", text: null, proposed_text: "Fears flying.", category: "character_trait", observed_at: null, skip_reason: null, duplicate: { kind: "same_meaning", existing_text: "Afraid of flying.", similarity_basis_points: 9512, threshold_basis_points: 9300 } },
      { kind: "skipped", memory_id: null, text: null, proposed_text: "Afraid of flying.", category: null, observed_at: null, skip_reason: "meta_text", duplicate: null },
      { kind: "skipped", memory_id: null, text: null, proposed_text: "Far too long.", category: null, observed_at: null, skip_reason: "text_too_long", duplicate: null },
    ] })];
    const items = [item("m1", "Afraid of flying."), item("c1", "The old lighthouse.", { temperature: "cold" })];
    const { called } = await open({ world: { cycles: restorable, items } });
    fireEvent.click(await screen.findByRole("tab", { name: /^Activity/ }));
    fireEvent.click(await screen.findByRole("button", { name: /Messages 81 to 100/ }));
    await screen.findByText("Mira hates the sea.");
    expect(screen.getAllByRole("button", { name: "Add it back" })).toHaveLength(2);
    expect(screen.getAllByRole("button", { name: "Add anyway" })).toHaveLength(2);
    fireEvent.click(screen.getAllByRole("button", { name: "Add it back" })[0]!);
    await waitFor(() => expect(called("memoryAdd")).toHaveLength(1));
    expect(called("memoryAdd")[0]?.request).toMatchObject({ text: "Mira hates the sea.", category: "preference", observed_at: 1_700_000_000_000, expected_revision: 5 });
    fireEvent.click(screen.getAllByRole("button", { name: "Add it back" })[1]!);
    await waitFor(() => expect(called("memorySetTemperature")).toHaveLength(1));
    expect(called("memorySetTemperature")[0]?.request).toMatchObject({ memory_id: "c1", temperature: "hot" });
    fireEvent.click(screen.getAllByRole("button", { name: "Add anyway" })[0]!);
    await waitFor(() => expect(called("memoryAdd")).toHaveLength(2));
    expect(called("memoryAdd")[1]?.request).toMatchObject({ text: "Fears flying.", category: "character_trait", observed_at: null });
    fireEvent.click(screen.getAllByRole("button", { name: "Add anyway" })[1]!);
    await waitFor(() => expect(called("memoryAdd")).toHaveLength(3));
    expect(called("memoryAdd")[2]?.request).toMatchObject({ text: "Far too long.", observed_at: null });
  });

  const pinnedMessage = message("p1", "assistant", "Karsk was a choice.", { pinned: true });
  const pinnedUser = message("p2", "user", "I will drive.", { pinned: true });

  it("lists pinned messages with their speaker, unpins one and opens another in the chat", async () => {
    const { called, runtime } = await open({ world: { pinned: [pinnedMessage, pinnedUser] } });
    fireEvent.click(await screen.findByRole("tab", { name: /^Pinned/ }));
    expect(await screen.findByText(/Cassian ·/)).toBeTruthy();
    expect(screen.getByText(/You ·/)).toBeTruthy();
    fireEvent.click(screen.getAllByRole("button", { name: "Unpin" })[0]!);
    await waitFor(() => expect(called("messagePin")).toHaveLength(1));
    expect(called("messagePin")[0]?.request).toMatchObject({ message_id: "p1", pinned: false, expected_revision: 4 });
    await waitFor(() => expect(screen.queryByText("Karsk was a choice.")).toBeNull());
    fireEvent.click(screen.getByRole("button", { name: /I will drive/ }));
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/chat/c1"));
    await waitFor(() => expect(called("conversationMessagesAround")).toHaveLength(1));
    expect(called("conversationMessagesAround")[0]?.request).toMatchObject({ message_id: "p2" });
    await waitFor(() => expect(runtime.router.state.location.search).toEqual({}));
  });

  it("shows an empty state when nothing is pinned", async () => {
    await open({ world: { pinned: [] } });
    fireEvent.click(await screen.findByRole("tab", { name: /^Pinned/ }));
    expect(await screen.findByText("No pinned messages")).toBeTruthy();
  });
});


describe("memory recovery and constraints", () => {
  it("replays the original add request after a lost reply and a refreshed view", async () => {
    const requests: MemoryAddRequest[] = [];
    let original: MemoryAddRequest | undefined;
    const { world, runtime } = await open({
      mode: "manual",
      calls: {
        memoryAdd: (request) => {
          requests.push(request);
          if (original) {
            if (JSON.stringify(request) !== JSON.stringify(original)) {
              return { status: "error", error: { code: "conflict", message: "request digest changed", details: null } };
            }
          } else {
            original = request;
            world.items = [item("added", request.text)];
            world.revision += 1;
            throw new Error("reply lost after commit");
          }
          return { status: "ok", data: { revision: world.revision, memory_id: "added" } };
        },
      },
    });
    fireEvent.click(await screen.findByRole("button", { name: "Add memory" }));
    const dialog = await screen.findByRole("dialog", { name: "Add memory" });
    fireEvent.change(within(dialog).getByPlaceholderText("What should the character remember?"), { target: { value: "Coffee." } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Add" }));
    await waitFor(() => expect(world.items).toHaveLength(1));
    await waitFor(() => expect(within(dialog).getByRole("button", { name: "Add" }).hasAttribute("disabled")).toBe(false));
    await act(async () => { await runtime.queryClient.invalidateQueries({ queryKey: ["memory", "c1"] }); });
    fireEvent.click(within(dialog).getByRole("button", { name: "Add" }));
    await waitFor(() => expect(requests).toHaveLength(2));
    expect(requests[1]).toEqual(requests[0]);
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Add memory" })).toBeNull());
    expect(world.items).toHaveLength(1);
  });

  it("uses a fresh operation and revision after a definitive revision conflict", async () => {
    const requests: MemoryAddRequest[] = [];
    const { world } = await open({
      mode: "manual",
      calls: {
        memoryAdd: (request) => {
          requests.push(request);
          world.revision += 1;
          return requests.length === 1
            ? { status: "error", error: { code: "conflict", message: "revision changed", details: null } }
            : { status: "ok", data: { revision: world.revision, memory_id: "added" } };
        },
      },
    });
    fireEvent.click(await screen.findByRole("button", { name: "Add memory" }));
    const dialog = await screen.findByRole("dialog", { name: "Add memory" });
    fireEvent.change(within(dialog).getByPlaceholderText("What should the character remember?"), { target: { value: "Coffee." } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Add" }));
    await waitFor(() => expect(within(dialog).getByRole("button", { name: "Add" }).hasAttribute("disabled")).toBe(false));
    expect(requests).toHaveLength(1);
    fireEvent.click(within(dialog).getByRole("button", { name: "Add" }));
    await waitFor(() => expect(requests).toHaveLength(2));
    expect(requests[1]?.expected_revision).toBe(6);
    expect(requests[1]?.client_operation_id).not.toBe(requests[0]?.client_operation_id);
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Add memory" })).toBeNull());
  });

  it("unpins a memory before cooling it in the same save", async () => {
    const actions: string[] = [];
    const { world } = await open({
      world: { items: [item("m1", "Coffee.", { pinned: true })] },
      calls: {
        memoryPin: (request) => {
          actions.push("pin");
          world.items = world.items.map((entry) => ({ ...entry, pinned: request.pinned }));
          return { status: "ok", data: { revision: ++world.revision, memory_id: "m1" } };
        },
        memorySetTemperature: (request) => {
          actions.push("temperature");
          if (world.items[0]?.pinned && request.temperature === "cold") {
            return { status: "error", error: { code: "invalid_input", message: "pinned memory cannot be cold", details: null } };
          }
          world.items = world.items.map((entry) => ({ ...entry, temperature: request.temperature }));
          return { status: "ok", data: { revision: ++world.revision, memory_id: "m1" } };
        },
      },
    });
    fireEvent.click(await screen.findByRole("button", { name: /Coffee/ }));
    const dialog = await screen.findByRole("dialog", { name: "Memory" });
    fireEvent.click(within(dialog).getByRole("switch", { name: "Pinned" }));
    fireEvent.click(within(dialog).getByRole("radio", { name: "Cold" }));
    fireEvent.click(within(dialog).getByRole("button", { name: "Save" }));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Memory" })).toBeNull());
    expect(actions).toEqual(["pin", "temperature"]);
    expect(world.items[0]).toMatchObject({ pinned: false, temperature: "cold" });
  });

  it("keeps pinned and cold mutually exclusive in the draft", async () => {
    await open({ world: { items: [item("m1", "Coffee.", { pinned: true })] } });
    fireEvent.click(await screen.findByRole("button", { name: /Coffee/ }));
    const dialog = await screen.findByRole("dialog", { name: "Memory" });
    fireEvent.click(within(dialog).getByRole("radio", { name: "Cold" }));
    expect(within(dialog).getByRole("switch", { name: "Pinned" }).getAttribute("aria-checked")).toBe("false");
    fireEvent.click(within(dialog).getByRole("switch", { name: "Pinned" }));
    expect(within(dialog).getByRole("radio", { name: "Hot" }).getAttribute("aria-checked")).toBe("true");
  });

  it("uses the backend's allowed categories and preserves an existing category outside them", async () => {
    const { world, runtime, called } = await open({ world: { items: [item("m1", "Coffee.", { category: "boundary" })] } });
    fireEvent.click(await screen.findByRole("button", { name: /Coffee/ }));
    const dialog = await screen.findByRole("dialog", { name: "Memory" });
    expect((within(dialog).getByRole("combobox") as HTMLSelectElement).value).toBe("boundary");
    expect(within(dialog).getByRole("option", { name: "Boundary" }).hasAttribute("disabled")).toBe(true);
    expect(within(dialog).queryByRole("option", { name: "Milestone" })).toBeNull();
    fireEvent.change(within(dialog).getByDisplayValue("Coffee."), { target: { value: "Black coffee." } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Save" }));
    await waitFor(() => expect(called("memoryUpdate")).toHaveLength(1));
    expect(called("memoryUpdate")[0]?.request.category).toEqual({ type: "keep" });
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Memory" })).toBeNull());
    world.allowed_categories = [...world.allowed_categories, "milestone", "boundary", "profile", "routine", "episodic", "emotional_snapshot"];
    await act(async () => { await runtime.queryClient.invalidateQueries({ queryKey: ["memory", "c1"] }); });
    fireEvent.click(screen.getByRole("button", { name: "Add" }));
    const adding = await screen.findByRole("dialog", { name: "Add memory" });
    expect(within(adding).getByRole("option", { name: "Milestone" }).hasAttribute("disabled")).toBe(false);
  });

  it("shows loading until the activity query settles", async () => {
    let resolveCycles: (page: MemoryCyclePage) => void = () => {};
    const pending = new Promise<MemoryCyclePage>((resolve) => { resolveCycles = resolve; });
    await open({ calls: { memoryCycles: async () => ({ status: "ok", data: await pending }) } });
    fireEvent.click(await screen.findByRole("tab", { name: /^Activity/ }));
    expect(screen.queryByText("No updates yet")).toBeNull();
    await act(async () => { resolveCycles({ items: [], next_cursor: null }); });
    expect(await screen.findByText("No updates yet")).toBeTruthy();
  });

  it("shows and retries an activity query error instead of reporting an empty history", async () => {
    const read = vi.fn<NonNullable<MockCallHandlers["memoryCycles"]>>()
      .mockResolvedValueOnce({ status: "error", error: { code: "unavailable", message: "offline", details: null } })
      .mockResolvedValue({ status: "ok", data: { items: [], next_cursor: null } });
    await open({ calls: { memoryCycles: read } });
    fireEvent.click(await screen.findByRole("tab", { name: /^Activity/ }));
    fireEvent.click(await screen.findByRole("button", { name: "Try again" }));
    expect(await screen.findByText("No updates yet")).toBeTruthy();
    expect(read).toHaveBeenCalledTimes(2);
  });

  it("keeps loaded activity and retries a failed older page with its cursor", async () => {
    const first = cycle("first", { window_start: 21, window_end: 40 });
    const read = vi.fn<NonNullable<MockCallHandlers["memoryCycles"]>>()
      .mockResolvedValueOnce({ status: "ok", data: { items: [first], next_cursor: "older" } })
      .mockResolvedValueOnce({ status: "error", error: { code: "unavailable", message: "offline", details: null } })
      .mockResolvedValue({ status: "ok", data: { items: [cycle("oldest")], next_cursor: null } });
    await open({ calls: { memoryCycles: read } });
    fireEvent.click(await screen.findByRole("tab", { name: /^Activity/ }));
    fireEvent.click(await screen.findByRole("button", { name: "Show older updates" }));
    const retry = await screen.findByRole("button", { name: "Try again" });
    expect(screen.getByRole("button", { name: /Messages 21 to 40/ })).toBeTruthy();
    fireEvent.click(retry);
    expect(await screen.findByRole("button", { name: /Messages 1 to 20/ })).toBeTruthy();
    expect(read.mock.calls.map(([request]) => request.cursor)).toEqual([null, "older", "older"]);
  });

  it("reconnects a failed job watch and follows the same job to settlement", async () => {
    const job: JobView_Serialize = {
      id: "job-1", kind: "memory_extraction", subject: { kind: "conversation", id: "c1" } as never, subject_detail: null, state: "running",
      progress: { current: 5, total: 10, unit: "items", label_code: null, bytes_per_second: null }, created_at: 1, updated_at: 1, failure: null, result: null,
    };
    let settle: (job: JobView_Serialize) => void = () => {};
    const pending = new Promise<JobView_Serialize>((resolve) => { settle = resolve; });
    const watch = vi.fn<NonNullable<MockStreamHandlers["jobWatch"]>>()
      .mockRejectedValueOnce(new Error("watch disconnected"))
      .mockImplementation(async (_args, emit) => { emit({ type: "progress", job }); return { status: "ok", data: await pending }; });
    const { world, called } = await open({ world: { status: { ...idleStatus, latest_cycle_status: "processing", latest_job_id: "job-1" } }, streams: { jobWatch: watch } });
    const retry = await screen.findByRole("button", { name: "Try again" });
    expect(screen.getByText("Updating memory")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Stop" })).toBeTruthy();
    fireEvent.click(retry);
    await waitFor(() => expect(screen.getByRole("progressbar").getAttribute("aria-valuenow")).toBe("50"));
    expect(watch.mock.calls.map(([args]) => args[0].job_id)).toEqual(["job-1", "job-1"]);
    expect(called("memoryTrigger")).toHaveLength(0);
    expect(called("memoryRetry")).toHaveLength(0);
    await act(async () => {
      world.status = idleStatus;
      settle({ ...job, state: "succeeded" });
    });
    expect(await screen.findByText("Next update in 12 messages")).toBeTruthy();
  });
});


it("retries a later save step without repeating an already committed text edit", async () => {
  let textWrites = 0;
  const temperatures: unknown[] = [];
  const { world } = await open({
    world: { items: [item("m1", "Coffee.")] },
    calls: {
      memoryUpdate: (request) => {
        textWrites += 1;
        world.items = world.items.map((entry) => ({ ...entry, text: request.text ?? entry.text }));
        return { status: "ok", data: { revision: ++world.revision, memory_id: "m1" } };
      },
      memorySetTemperature: (request) => {
        temperatures.push(request);
        if (temperatures.length === 1) throw new Error("not sent");
        if (request.expected_revision !== world.revision) {
          return { status: "error", error: { code: "conflict", message: "revision changed", details: null } };
        }
        world.items = world.items.map((entry) => ({ ...entry, temperature: request.temperature }));
        return { status: "ok", data: { revision: ++world.revision, memory_id: "m1" } };
      },
    },
  });
  fireEvent.click(await screen.findByRole("button", { name: /Coffee/ }));
  const dialog = await screen.findByRole("dialog", { name: "Memory" });
  fireEvent.change(within(dialog).getByDisplayValue("Coffee."), { target: { value: "Tea." } });
  fireEvent.click(within(dialog).getByRole("radio", { name: "Cold" }));
  fireEvent.click(within(dialog).getByRole("button", { name: "Save" }));
  await waitFor(() => expect(temperatures).toHaveLength(1));
  await waitFor(() => expect(within(dialog).getByRole("button", { name: "Save" }).hasAttribute("disabled")).toBe(false));
  fireEvent.click(within(dialog).getByRole("button", { name: "Save" }));
  await waitFor(() => expect(screen.queryByRole("dialog", { name: "Memory" })).toBeNull());
  expect(textWrites).toBe(1);
  expect(temperatures[1]).toEqual(temperatures[0]);
  expect(world.items[0]).toMatchObject({ text: "Tea.", temperature: "cold" });
});


it("starts a new add action after cancelling an uncertain save", async () => {
  const requests: MemoryAddRequest[] = [];
  await open({ mode: "manual", calls: { memoryAdd: (request) => {
    requests.push(request);
    if (requests.length === 1) throw new Error("reply lost");
    return { status: "ok", data: { revision: 6, memory_id: "added" } };
  } } });
  const fillAndAdd = async () => {
    fireEvent.click(await screen.findByRole("button", { name: "Add memory" }));
    const dialog = await screen.findByRole("dialog", { name: "Add memory" });
    fireEvent.change(within(dialog).getByPlaceholderText("What should the character remember?"), { target: { value: "Coffee." } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Add" }));
    return dialog;
  };
  const first = await fillAndAdd();
  await waitFor(() => expect(within(first).getByRole("button", { name: "Cancel" }).hasAttribute("disabled")).toBe(false));
  fireEvent.click(within(first).getByRole("button", { name: "Cancel" }));
  await waitFor(() => expect(screen.queryByRole("dialog", { name: "Add memory" })).toBeNull());
  await fillAndAdd();
  await waitFor(() => expect(requests).toHaveLength(2));
  expect(requests[1]?.client_operation_id).not.toBe(requests[0]?.client_operation_id);
});

describe("group companion member memory", () => {
  const members = [
    { character_id: "ca", participant_id: "pa", display_name: "Ada" },
    { character_id: "cb", participant_id: "pb", display_name: "Bea" },
  ];

  function groupCalls(companion: boolean, perspective: { revision: number; items: MemoryItemView[] }, asked: Record<string, unknown>[]): MockCallHandlers {
    const group: ConversationView = {
      ...conversation([message("a1", "assistant", "Sit down.")]),
      kind: "group",
      source: { type: "group", group_id: "g1" },
      participants: [
        { id: "pu", role: "user", name: "Hunter", character_id: null, avatar: null },
        ...members.map((entry) => ({ id: entry.participant_id, role: "character" as const, name: entry.display_name, character_id: entry.character_id, avatar: null })),
      ],
    };
    return {
      conversationOpen: () => ({ status: "ok", data: group }),
      conversationSettingsGet: () => ({ status: "ok", data: { ...settingsFor("dynamic"), kind: "group", companion_mode: { value: companion, source: "group" } } }),
      groupCompanionStateGet: () => ({ status: "ok", data: companion ? { members } as never : null }),
      groupCompanionMemoryGet: (request: Record<string, unknown>) => {
        asked.push(request);
        return { status: "ok", data: { items: perspective.items, summary: null, summary_parts: null, status: idleStatus, revision: perspective.revision, allowed_categories: ["profile", "preference"] } };
      },
    };
  }

  it("offers the scope picker only for a companion-mode group", async () => {
    await open();
    await screen.findByPlaceholderText("Search memories");
    expect(screen.queryByText("Shared")).toBeNull();
    cleanup();
    await open({ calls: groupCalls(false, { revision: 7, items: [] }, []) });
    await screen.findByPlaceholderText("Search memories");
    expect(screen.queryByText("Shared")).toBeNull();
    cleanup();
    await open({ calls: groupCalls(true, { revision: 7, items: [] }, []) });
    await screen.findByPlaceholderText("Search memories");
    expect(await screen.findByText("Shared")).toBeTruthy();
    expect(screen.getByText("Ada")).toBeTruthy();
    expect(screen.getByText("Bea")).toBeTruthy();
    expect(tabNames()).toEqual(["Memories", "Activity", "Pinned"]);
  });

  it("says what undoing a companion-mode group update keeps", async () => {
    const world = { cycles: [cycle("r3", { window_start: 41, window_end: 60, label: "41-60", actions: [{ kind: "created", memory_id: "m1", text: "Ada and Bea made up.", proposed_text: null, category: null, observed_at: null, skip_reason: null, duplicate: null }], revertable: true })] };
    await open({ world, calls: groupCalls(true, { revision: 7, items: [] }, []) });
    fireEvent.click(await screen.findByRole("tab", { name: /^Activity/ }));
    fireEvent.click(await screen.findByRole("button", { name: /Messages 41 to 60/ }));
    fireEvent.click(await screen.findByRole("button", { name: "Undo this update" }));
    expect(await screen.findByText("Memories it added are removed and the ones it changed come back. Your own edits are kept. It also removes what each member noted from their own view. Relationship changes from social moments stay.")).toBeTruthy();
  });

  it("loads the chosen member's own memory without the Activity tab", async () => {
    const asked: Record<string, unknown>[] = [];
    const { runtime } = await open({ calls: groupCalls(true, { revision: 7, items: [item("m1", "Ada likes rain.")] }, asked) });
    fireEvent.click(await screen.findByText("Ada"));
    expect(await screen.findByText("Ada likes rain.")).toBeTruthy();
    expect(asked).toEqual([{ conversation_id: "c1", character_id: "ca" }]);
    expect(runtime.router.state.location.search).toMatchObject({ scope: "ca" });
    expect(tabNames()).toEqual(["Memories", "Pinned"]);
    expect(screen.getByText("Only Ada recalls these. The others never see them.")).toBeTruthy();
    expect(screen.queryByText("Context summary")).toBeNull();
    fireEvent.click(screen.getByText("Shared"));
    await screen.findByText("Context summary");
    expect(tabNames()).toEqual(["Memories", "Activity", "Pinned"]);
  });

  it("explains an empty member space and adds with the member's id while Shared sends none", async () => {
    const asked: Record<string, unknown>[] = [];
    const { called } = await open({ calls: groupCalls(true, { revision: 7, items: [] }, asked) });
    fireEvent.click(await screen.findByText("Bea"));
    expect(await screen.findByText("Nothing here yet")).toBeTruthy();
    expect(screen.getByText("What Bea picks up in this group shows up here. You can also add one yourself.")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Add memory" }));
    let dialog = await screen.findByRole("dialog", { name: "Add memory" });
    fireEvent.change(within(dialog).getByPlaceholderText("What should the character remember?"), { target: { value: "Bea hates crowds." } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Add" }));
    await waitFor(() => expect(called("memoryAdd")).toHaveLength(1));
    expect(called("memoryAdd")[0]?.request).toMatchObject({ conversation_id: "c1", perspective_character_id: "cb", text: "Bea hates crowds.", expected_revision: 7 });
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Add memory" })).toBeNull());
    fireEvent.click(screen.getByText("Shared"));
    await waitFor(() => expect(screen.queryByText("Only Bea recalls these. The others never see them.")).toBeNull());
    fireEvent.click(await screen.findByRole("button", { name: "Add memory" }));
    dialog = await screen.findByRole("dialog", { name: "Add memory" });
    fireEvent.change(within(dialog).getByPlaceholderText("What should the character remember?"), { target: { value: "The group meets at dusk." } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Add" }));
    await waitFor(() => expect(called("memoryAdd")).toHaveLength(2));
    expect(called("memoryAdd")[1]?.request).toMatchObject({ conversation_id: "c1", text: "The group meets at dusk.", expected_revision: 5 });
    expect("perspective_character_id" in called("memoryAdd")[1]!.request).toBe(false);
  });
});
