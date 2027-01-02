import { I18nextProvider } from "react-i18next";
import { toast } from "@lettuceai/crisp";
import { createTestI18n } from "@/shared/testing/i18n";
import { act, cleanup, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { createApiClient } from "@/api/client";
import type { AppEvent, JobView } from "@/api/generated/bindings";
import { createMockTransport } from "@/api/mock-transport";
import { queryKeys } from "@/api/query-keys";
import { AppEventBridge } from "./AppEventBridge";
import { createQueryClient } from "./query-client";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const job: JobView = {
  id: "j1",
  kind: "maintenance",
  subject: { kind: "maintenance", id: "m1" },
  subject_detail: null,
  state: "succeeded",
  progress: { current: 1, total: 1, unit: null, label_code: null, bytes_per_second: null },
  created_at: 0,
  updated_at: 0,
  failure: null,
  result: null,
};

async function setup() {
  const transport = createMockTransport();
  const queryClient = createQueryClient();
  const keys = [
    queryKeys.jobs.detail("j1"),
    queryKeys.jobs.detail("j2"),
    queryKeys.jobs.lists(),
    queryKeys.conversations.detail("c1"),
    queryKeys.conversations.messages("c1"),
    queryKeys.conversations.detail("c2"),
    queryKeys.app.status(),
  ];
  const seed = () => {
    for (const key of keys) queryClient.setQueryData(key, { seeded: true });
  };
  seed();
  const invalidated = () =>
    keys.filter((key) => queryClient.getQueryState(key)?.isInvalidated).map((key) => key.join("/"));
  const i18n = await createTestI18n("en");
  const view = await act(async () =>
    render(<I18nextProvider i18n={i18n}><AppEventBridge api={createApiClient(transport)} queryClient={queryClient} /></I18nextProvider>),
  );
  const afterSubscribe = invalidated();
  seed();
  return { transport, queryClient, invalidated, afterSubscribe, view };
}

describe("AppEventBridge", () => {
  it("drops the removed chat's draft and clears all drafts when the database is replaced", async () => {
    const { transport, queryClient } = await setup();
    const first = queryKeys.conversations.draft("c1");
    const second = queryKeys.conversations.draft("c2");
    queryClient.setQueryData(first, { text: "One" });
    queryClient.setQueryData(second, { text: "Two" });
    await act(async () => transport.emitAppEvent({ type: "conversation_removed", conversation_id: "c1" }));
    expect(queryClient.getQueryData(first)).toBeUndefined();
    expect(queryClient.getQueryData(second)).toEqual({ text: "Two" });
    await act(async () => transport.emitAppEvent({ type: "database_reloaded" }));
    expect(queryClient.getQueryData(second)).toBeUndefined();
  });

  it("warns when idle ONNX models were released without changing settings", async () => {
    const warning = vi.spyOn(toast, "warning").mockReturnValue("warning");
    const { transport, queryClient } = await setup();
    const key = queryKeys.settings.all;
    queryClient.setQueryData(key, { keep: true });
    await act(async () => transport.emitAppEvent({ type: "onnx_models_unloaded", models: ["eidos", "kokoro"] }));
    expect(warning).toHaveBeenCalledWith("Released idle models to free memory: Eidos, Kokoro. They will load again when needed.", undefined, { id: "onnx-memory-pressure" });
    expect(queryClient.getQueryData(key)).toEqual({ keep: true });
  });

  it("invalidates every query once the subscription is live, covering events it missed", async () => {
    const { afterSubscribe } = await setup();
    expect(afterSubscribe).toEqual([
      "jobs/detail/j1",
      "jobs/detail/j2",
      "jobs/list",
      "conversations/detail/c1",
      "conversations/detail/c1/messages",
      "conversations/detail/c2",
      "app/status",
    ]);
  });

  it("invalidates the queries an app event maps to and nothing else", async () => {
    const { transport, invalidated } = await setup();
    await act(async () => transport.emitAppEvent({ type: "job_updated", job }));
    expect(invalidated()).toEqual(["jobs/detail/j1", "jobs/list"]);
  });

  it("refreshes creator sessions when a background reply finishes", async () => {
    const { transport, queryClient } = await setup();
    const detail = queryKeys.creator.detail("work");
    queryClient.setQueryData(detail, {});
    queryClient.setQueryData(queryKeys.creator.lists, {});
    await act(async () => transport.emitAppEvent({
      type: "job_updated",
      job: { ...job, kind: "creation_run", subject: { kind: "creation_project", id: "work" } },
    }));
    expect(queryClient.getQueryState(detail)?.isInvalidated).toBe(true);
    expect(queryClient.getQueryState(queryKeys.creator.lists)?.isInvalidated).toBe(true);
  });

  it("refreshes a conversation and its messages when a generation settles", async () => {
    const { transport, invalidated } = await setup();
    await act(async () => transport.emitAppEvent({ type: "generation_settled", conversation_id: "c1", turn_id: "t1" }));
    expect(invalidated()).toEqual(["conversations/detail/c1", "conversations/detail/c1/messages"]);
  });

  it.each([
    { type: "conversation_changed", conversation_id: "c1" },
    { type: "generation_settled", conversation_id: "c1", turn_id: "t1" },
  ] as const)("refreshes only the affected conversation's memory status on $type", async (event) => {
    const { transport, queryClient } = await setup();
    const current = queryKeys.memory.detail("c1");
    const other = queryKeys.memory.detail("c2");
    queryClient.setQueryData(current, { messages_since_last_cycle: 8 });
    queryClient.setQueryData(other, { messages_since_last_cycle: 3 });
    await act(async () => transport.emitAppEvent(event));
    expect(queryClient.getQueryState(current)?.isInvalidated).toBe(true);
    expect(queryClient.getQueryState(other)?.isInvalidated).toBe(false);
  });

  it("ignores event types the table does not know", async () => {
    const { transport, invalidated } = await setup();
    await act(async () => transport.emitAppEvent({ type: "future_event" } as unknown as AppEvent));
    expect(invalidated()).toEqual([]);
  });

  it("refreshes only the affected timeline when a scene image changes", async () => {
    const { transport, invalidated } = await setup();
    await act(async () => transport.emitAppEvent({ type: "message_scene_image_changed", conversation_id: "c1", message_id: "m1" }));
    expect(invalidated()).toEqual(["conversations/detail/c1/messages"]);
  });

  it("refreshes memory permissions after a character change", async () => {
    const { transport, queryClient } = await setup();
    const key = queryKeys.memory.detail("c1");
    queryClient.setQueryData(key, { allowed_categories: ["other"] });
    await act(async () => transport.emitAppEvent({ type: "character_changed", character_id: "ch1" }));
    expect(queryClient.getQueryState(key)?.isInvalidated).toBe(true);
  });

  it("stops listening when unmounted", async () => {
    const { transport, invalidated, view } = await setup();
    view.unmount();
    await act(async () => transport.emitAppEvent({ type: "generation_settled", conversation_id: "c1", turn_id: "t1" }));
    expect(invalidated()).toEqual([]);
  });
});
