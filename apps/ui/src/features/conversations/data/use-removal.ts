import { useCallback, useEffect, useRef, useState } from "react";
import { queryKeys } from "@/api/query-keys";
import type { TimelineMessage } from "@/api/generated/bindings";
import { deleteMessage, type ConversationServices } from "./actions";

export const UNDO_MS = 6000;

/** Hides a message at once and deletes it when the undo time runs out, or earlier when `settle` is called because something else is about to change the chat. `settle` returns null when there is nothing to wait for. */
export function useRemoval(services: ConversationServices, hooks: { onError: (error: unknown) => void; onSettle: () => void }) {
  const [hiddenId, setHiddenId] = useState<string | null>(null);
  const waiting = useRef<{ message: TimelineMessage; timer: number } | null>(null);
  const deleting = useRef<Promise<void> | null>(null);
  const hooksRef = useRef(hooks);
  useEffect(() => {
    hooksRef.current = hooks;
  });

  const settle = useCallback((): Promise<void> | null => {
    const current = waiting.current;
    if (!current) return deleting.current;
    waiting.current = null;
    window.clearTimeout(current.timer);
    hooksRef.current.onSettle();
    const task = (async () => {
      try {
        await deleteMessage(services, current.message);
        await services.queryClient.invalidateQueries({
          queryKey: queryKeys.conversations.detail(services.conversationId),
        });
      } catch (error) {
        hooksRef.current.onError(error);
      } finally {
        setHiddenId((id) => (id === current.message.id ? null : id));
        deleting.current = null;
      }
    })();
    deleting.current = task;
    return task;
  }, [services]);

  const remove = useCallback(
    async (message: TimelineMessage) => {
      await settle();
      setHiddenId(message.id);
      waiting.current = { message, timer: window.setTimeout(() => void settle(), UNDO_MS) };
    },
    [settle],
  );

  const undo = useCallback(() => {
    if (!waiting.current) return;
    window.clearTimeout(waiting.current.timer);
    waiting.current = null;
    setHiddenId(null);
  }, []);

  useEffect(() => {
    const onHide = () => {
      if (document.visibilityState === "hidden") void settle();
    };
    document.addEventListener("visibilitychange", onHide);
    return () => {
      document.removeEventListener("visibilitychange", onHide);
      void settle();
    };
  }, [settle]);

  return { hiddenId, remove, undo, settle };
}
