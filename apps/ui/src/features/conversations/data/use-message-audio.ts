import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useQueries, type UseQueryResult } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { toast } from "@lettuceai/crisp";
import type { ApiClient } from "@/api/client";
import type { CharacterView, ConversationView, TimelineMessage } from "@/api/generated/bindings";
import { MessageAudio, messageAudioProblem } from "./message-audio";
import { textOf } from "./messages";
import { characterQuery } from "./settings-queries";

interface Options {
  api: ApiClient;
  view: ConversationView | undefined;
  messages: readonly TimelineMessage[];
  windowed: boolean;
  /** The reply that just finished, as the generation store reports it. */
  finishedId: string | null;
  swap: boolean;
}

/** Each character that has a voice, with whether its replies are read aloud. */
function voicesOf(results: UseQueryResult<CharacterView>[]): Record<string, boolean> {
  const voices: Record<string, boolean> = {};
  for (const { data } of results) {
    const defaults = data?.draft.defaults;
    if (data && defaults?.voice) voices[data.id] = defaults.voice_autoplay;
  }
  return voices;
}

export function useMessageAudio({ api, view, messages, windowed, finishedId, swap }: Options) {
  const { t } = useTranslation("conversations");
  const report = useRef<(error: unknown) => void>(() => undefined);
  useEffect(() => {
    report.current = (error) => {
      const problem = messageAudioProblem(error);
      toast.error(problem.key === "refused" ? t("audio.error.refused", { status: problem.status }) : t(`audio.error.${problem.key}`), undefined, { id: "message-audio" });
    };
  }, [t]);
  const [audio] = useState(() => new MessageAudio(api, (error) => report.current(error)));
  useEffect(() => audio.stop, [audio]);

  const directId = view?.source.type === "direct" ? view.source.character_id : null;
  const participants = view?.participants;
  const characterIds = useMemo(
    () => [...new Set([directId, ...(participants ?? []).map((entry) => entry.character_id)])].filter((id): id is string => id !== null),
    [directId, participants],
  );
  const voices = useQueries({ queries: characterIds.map((id) => characterQuery(api, id)), combine: voicesOf });

  const autoplayOf = useCallback(
    (message: TimelineMessage): boolean | null => {
      if (message.role !== "assistant" && message.role !== "scene") return null;
      if (!textOf(message).trim()) return null;
      const author = participants?.find((entry) => entry.id === message.author_participant_id);
      const characterId = author?.character_id ?? directId;
      return characterId === null ? null : (voices[characterId] ?? null);
    },
    [participants, directId, voices],
  );
  const canSpeak = useCallback((message: TimelineMessage) => autoplayOf(message) !== null, [autoplayOf]);

  const handled = useRef<string | null>(null);
  useEffect(() => {
    if (finishedId === null) {
      handled.current = null;
      return;
    }
    if (handled.current === finishedId) return;
    const message = messages.find((entry) => entry.id === finishedId);
    if (!message && !windowed) return;
    handled.current = finishedId;
    if (message && autoplayOf(message)) void audio.play(message.id, swap);
  }, [finishedId, messages, windowed, autoplayOf, audio, swap]);

  return { audio, canSpeak };
}
