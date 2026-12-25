import { act, renderHook } from "@testing-library/react";
import { QueryClient } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { createApiClient } from "@/api/client";
import { createMockTransport } from "@/api/mock-transport";
import type { TimelineMessage } from "@/api/generated/bindings";
import { UNDO_MS, useRemoval } from "./use-removal";

const message = { id: "m1" } as TimelineMessage;

function setup() {
  const deleted = vi.fn(() => ({ status: "ok" as const, data: { revision: 2 } as never }));
  const services = {
    api: createApiClient(createMockTransport({ calls: { messageDelete: deleted } })),
    queryClient: new QueryClient(),
    conversationId: "c1",
    isStuck: () => false,
  };
  const hook = renderHook(() => useRemoval(services, { onError: vi.fn(), onSettle: vi.fn() }));
  return { deleted, hook };
}

beforeEach(() => vi.useFakeTimers());
afterEach(() => vi.useRealTimers());

it("deletes a hidden message only when the undo time runs out", async () => {
  const { deleted, hook } = setup();
  await act(() => hook.result.current.remove(message));
  expect(hook.result.current.hiddenId).toBe("m1");
  await act(() => vi.advanceTimersByTimeAsync(UNDO_MS - 1));
  expect(deleted).not.toHaveBeenCalled();
  await act(() => vi.advanceTimersByTimeAsync(1));
  expect(deleted).toHaveBeenCalledTimes(1);
  expect(hook.result.current.hiddenId).toBeNull();
});

it("keeps the message when the removal is undone", async () => {
  const { deleted, hook } = setup();
  await act(() => hook.result.current.remove(message));
  act(() => hook.result.current.undo());
  expect(hook.result.current.hiddenId).toBeNull();
  await act(() => vi.advanceTimersByTimeAsync(UNDO_MS * 2));
  expect(deleted).not.toHaveBeenCalled();
});

it("deletes at once and only once when something else settles it or the chat closes", async () => {
  const { deleted, hook } = setup();
  await act(() => hook.result.current.remove(message));
  await act(async () => hook.result.current.settle());
  expect(deleted).toHaveBeenCalledTimes(1);
  await act(() => hook.result.current.remove(message));
  hook.unmount();
  await vi.advanceTimersByTimeAsync(UNDO_MS);
  expect(deleted).toHaveBeenCalledTimes(2);
});
