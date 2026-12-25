import type { QueryClient } from "@tanstack/react-query";
import type { CharacterSummary, ConversationSummary } from "@/api/generated/bindings";
import { queryKeys } from "@/api/query-keys";

export interface KnownChat {
  name: string;
  avatar: string | null;
}

type Listed<T> = readonly T[] | { pages: readonly { items: readonly T[] }[] } | undefined;

function itemsOf<T>(data: Listed<T>): readonly T[] {
  if (!data) return [];
  return "pages" in data ? data.pages.flatMap((page) => page.items) : data;
}

/** Who a chat is with, from the lists already loaded elsewhere, for the moment before the chat itself arrives. */
export function knownChat(queryClient: QueryClient, conversationId: string): KnownChat | null {
  const home = queryClient.getQueryData<readonly { character: CharacterSummary; latest: ConversationSummary | null }[]>(queryKeys.home.characters()) ?? [];
  const direct = home.find((entry) => entry.latest?.id === conversationId)?.character;
  if (direct) return { name: direct.name, avatar: direct.avatar?.url ?? null };
  const chat = queryClient
    .getQueriesData<Listed<ConversationSummary>>({ queryKey: queryKeys.conversations.lists() })
    .flatMap(([, data]) => itemsOf(data))
    .find((entry) => entry.id === conversationId);
  if (!chat) return null;
  const { source } = chat;
  if (source.type === "group") return { name: chat.title, avatar: null };
  const character =
    home.find((entry) => entry.character.id === source.character_id)?.character ??
    queryClient.getQueryData<readonly CharacterSummary[]>(queryKeys.characters.list())?.find((entry) => entry.id === source.character_id);
  return character ? { name: character.name, avatar: character.avatar?.url ?? null } : null;
}
