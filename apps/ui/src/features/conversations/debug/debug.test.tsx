import { act, cleanup, configure, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { createMemoryHistory } from "@tanstack/react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { PromptMessage_Serialize, PromptSnapshot_Serialize, ProviderExchange, TimelineMessage } from "@/api/generated/bindings";
import { createMockTransport, mockAppStatus, type MockCallHandlers } from "@/api/mock-transport";
import { App } from "@/app/bootstrap/App";
import { createAppRuntime } from "@/app/bootstrap/runtime";
import { createTestI18n } from "@/shared/testing/i18n";
import { bodyText, filterEntries, jsonLines, matchingLines, previewOf, toEntries, toJson, tokensOf } from "./debug-model";

vi.mock("@/api/window-controls", () => ({ createWindowController: vi.fn().mockResolvedValue(null) }));

configure({ asyncUtilTimeout: 4000 });

const messages: PromptMessage_Serialize[] = [
  { role: "system", parts: [{ type: "text", text: "You are Cassian, a harbour keeper." }] },
  { role: "user", parts: [{ type: "text", text: "Is the ferry late?" }] },
  { role: "assistant", parts: [{ type: "tool_call", name: "look", arguments: "{\"at\":\"tide\"}" }] },
  { role: "user", parts: [{ type: "text", text: "A naïve \"question\", maybe." }] },
];

const snapshot: PromptSnapshot_Serialize = {
  prompt: { id: "p1", name: "Harbour prompt", deleted: false }, lorebooks: [], turn_id: "t1", candidate_id: "k1", operation: "send",
  model: { display_name: "Chat model", external_model_id: "chat-large", provider_kind: "openrouter" }, streaming: true,
  parameters: { temperature: 0.7, top_p: null, top_k: null, max_output_tokens: 1024, context_length: null, frequency_penalty: null, presence_penalty: null, repetition_penalty: null, reasoning_budget_tokens: null, total_completion_allowance: null },
  messages, budget: { selected_messages: 4, omitted_messages: 2, input_bytes: 90, estimated_input_tokens: 40, truncated: false },
  sections: null, sections_unavailable: "predates_breakdown",
};

const reply: TimelineMessage = {
  id: "a1", role: "assistant", author_participant_id: null, parts: [{ type: "text", text: "It is late." }], reasoning: null, created_at: 1_700_000_000_000,
  effective_time: 1_700_000_000_000, candidate_index: 0, candidate_count: 1, pinned: false, scene_image: null,
};

async function open(developer: boolean, calls: MockCallHandlers = {}) {
  const runtime = await createAppRuntime({
    transport: createMockTransport({
      calls: {
        appStatus: () => ({ status: "ok", data: { ...mockAppStatus, ui_state: { onboarding: { completed: true } } } }),
        settingsGet: () => ({ status: "ok", data: { global: { developer_mode_enabled: developer, help_me_reply: { enabled: false } } } as never }),
        messagePromptSnapshot: () => ({ status: "ok", data: snapshot }),
        conversationMessagesAround: () => ({ status: "ok", data: { items: [reply], before_cursor: null, after_cursor: null } }),
        messageProviderExchanges: () => ({ status: "ok", data: { exchanges: [] } }),
        messageUsage: () => ({ status: "ok", data: null }),
        llmMetricsForMessage: () => ({ status: "ok", data: null }),
        ...calls,
      },
    }),
    history: createMemoryHistory({ initialEntries: ["/chat/c1/debug/a1"] }),
    i18n: await createTestI18n("en"),
  });
  await act(async () => {
    render(<App runtime={runtime} />);
  });
  return runtime;
}

beforeEach(() => {
  vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(600);
  vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockImplementation(function (this: HTMLElement) {
    return this.dataset["index"] === undefined ? 600 : 20;
  });
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("debug model", () => {
  const everything = { hiddenRoles: [], hiddenKinds: [], query: "", newestFirst: false } as const;

  it("filters by role, content and text, and keeps the original positions", () => {
    const entries = toEntries(messages);
    const indexes = (patch: object) => filterEntries(entries, { ...everything, ...patch }).map((entry) => entry.index);
    expect(indexes({})).toEqual([1, 2, 3, 4]);
    expect(indexes({ hiddenRoles: ["user"] })).toEqual([1, 3]);
    expect(indexes({ hiddenKinds: ["text"] })).toEqual([3]);
    expect(indexes({ query: " NAÏVE " })).toEqual([4]);
    expect(indexes({ newestFirst: true })).toEqual([4, 3, 2, 1]);
    expect(entries.map((entry) => entry.index)).toEqual([1, 2, 3, 4]);
  });

  it("starts the preview near a match deep in the text", () => {
    expect(previewOf(`${"a ".repeat(200)}ferry leaves`, "FERRY")).toContain("ferry leaves");
    expect(previewOf("one\n\ntwo", "")).toBe("one two");
  });

  it("indents a JSON body and leaves any other body alone", () => {
    expect(bodyText("{\"a\":1}")).toEqual({ text: "{\n  \"a\": 1\n}", json: true });
    expect(bodyText("data: {}\n\n")).toEqual({ text: "data: {}\n\n", json: false });
  });

  it("colors JSON lines without changing them", () => {
    const lines = jsonLines(toJson({ messages, "a\"b": [1, -2.5e3, true, null, "x: y"], empty: {} }));
    for (const line of lines) expect(tokensOf(line.text).map((token) => token.text).join("")).toBe(line.text);
    expect(tokensOf("  \"role\": \"user\",").map((token) => token.kind)).toEqual(["plain", "key", "plain", "string", "plain"]);
    expect(matchingLines(lines, "FERRY")).toHaveLength(1);
  });
});

describe("message debug page", () => {
  it("lists the recorded messages and narrows them by search and role", async () => {
    await open(true);
    expect(await screen.findByText("4 of 4")).toBeTruthy();
    const roles = screen.getByRole("group", { name: "Roles" });
    fireEvent.click(within(roles).getByRole("button", { name: /user/ }));
    expect(await screen.findByText("2 of 4")).toBeTruthy();
    fireEvent.change(screen.getByRole("searchbox", { name: "Search messages" }), { target: { value: "ferry" } });
    fireEvent.click(await screen.findByRole("button", { name: "Clear filters" }));
    expect(await screen.findByText("4 of 4")).toBeTruthy();
  });

  it("shows the raw JSON of the request and jumps between matches", async () => {
    await open(true);
    fireEvent.click(await screen.findByRole("tab", { name: "Raw JSON" }));
    const search = await screen.findByRole("searchbox", { name: "Search JSON" });
    expect(await screen.findByText("\"external_model_id\"")).toBeTruthy();
    fireEvent.change(search, { target: { value: "\"user\"" } });
    expect(await screen.findByText("1 of 2")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Next match" }));
    expect(await screen.findByText("2 of 2")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Only matches" }));
    await waitFor(() => expect(screen.queryByText("\"external_model_id\"")).toBeNull());
  });

  it("shows the raw API response, one entry per call", async () => {
    const exchange: ProviderExchange = {
      url: "https://api.example.com/v1/chat/completions", status: 500, content_type: "application/json", request_id: null, elapsed_ms: 12,
      request_body: "{\"stream\":true}", request_truncated: false, response_body: "{\"error\":\"busy\"}", response_truncated: false, error: null,
    };
    await open(true, {
      messageProviderExchanges: () => ({ status: "ok", data: { exchanges: [exchange, { ...exchange, status: 200, content_type: "text/event-stream", response_body: "data: {\"late\":1}\n\ndata: [DONE]\n\n" }] } }),
    });
    fireEvent.click(await screen.findByRole("tab", { name: "Raw JSON" }));
    fireEvent.click(await screen.findByLabelText("Data to show"));
    fireEvent.click(await screen.findByText("API response 2"));
    expect(await screen.findByText("data: [DONE]")).toBeTruthy();
    expect(screen.getByText(/chat\/completions · 200 · text\/event-stream · 12 ms/)).toBeTruthy();
  });

  it("says why there is no API response", async () => {
    await open(true);
    fireEvent.click(await screen.findByRole("tab", { name: "Raw JSON" }));
    fireEvent.click(await screen.findByLabelText("Data to show"));
    fireEvent.click(await screen.findByText("API response"));
    expect(await screen.findByText("No API response recorded")).toBeTruthy();
  });

  it("still offers the stored message when no request was recorded", async () => {
    await open(true, { messagePromptSnapshot: () => ({ status: "error", error: { code: "not_found", message: "none", details: null } as never }) });
    expect(await screen.findByText("No recorded request")).toBeTruthy();
    fireEvent.click(screen.getByRole("tab", { name: "Raw JSON" }));
    expect(await screen.findByText("\"It is late.\"")).toBeTruthy();
  });

  it("is not reachable without developer mode", async () => {
    await open(false);
    await waitFor(() => expect(screen.queryByRole("tab", { name: "Raw JSON" })).toBeNull());
    expect(screen.queryByText("Message debug")).toBeNull();
  });
});
