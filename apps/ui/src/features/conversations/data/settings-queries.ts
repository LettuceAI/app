import { queryOptions } from "@tanstack/react-query";
import type { ApiClient } from "@/api/client";
import type { CharacterNoteView, ConversationSummary, GroupNoteView, SettingChoice } from "@/api/generated/bindings";
import { queryKeys } from "@/api/query-keys";

async function allPages<T>(fetchPage: (cursor: string | null) => Promise<{ items: T[]; next_cursor: string | null }>): Promise<T[]> {
  const all: T[] = [];
  let cursor: string | null = null;
  do {
    const page: { items: T[]; next_cursor: string | null } = await fetchPage(cursor);
    all.push(...page.items);
    cursor = page.next_cursor;
  } while (cursor !== null);
  return all;
}

export function characterQuery(api: ApiClient, characterId: string | null) {
  return queryOptions({
    queryKey: [...queryKeys.characters.all, "detail", characterId] as const,
    queryFn: () => api.call("characterGet", { character_id: characterId ?? "" }),
    enabled: characterId !== null,
  });
}

export function messageCountQuery(api: ApiClient, conversationId: string) {
  return queryOptions({
    queryKey: [...queryKeys.conversations.detail(conversationId), "count"] as const,
    queryFn: () => api.call("conversationMessageCount", { conversation_id: conversationId }),
  });
}

export function sourceChatsQuery(api: ApiClient, characterId: string | null, groupId: string | null) {
  return queryOptions({
    queryKey: [...queryKeys.conversations.lists(), groupId ? "group" : "character", groupId ?? characterId] as const,
    queryFn: (): Promise<ConversationSummary[]> =>
      allPages((cursor) =>
        api.call("conversationsList", groupId
          ? { kind: "group", character_id: null, source_group_id: groupId, lorebook_id: null, lifecycle: "all", cursor, limit: null }
          : { kind: "direct", character_id: characterId, source_group_id: null, lorebook_id: null, lifecycle: "all", cursor, limit: null }),
      ),
    enabled: characterId !== null || groupId !== null,
  });
}

export function libraryCastQuery(api: ApiClient) {
  return queryOptions({
    queryKey: queryKeys.characters.list(),
    queryFn: () => allPages((cursor) => api.call("charactersList", { cursor, limit: null })),
  });
}

export function participationQuery(api: ApiClient, conversationId: string, enabled: boolean) {
  return queryOptions({
    queryKey: [...queryKeys.conversations.detail(conversationId), "participation"] as const,
    queryFn: () => api.call("conversationParticipationStats", { conversation_id: conversationId }),
    enabled,
  });
}

export function characterChatsQuery(api: ApiClient, characterId: string | null) {
  return sourceChatsQuery(api, characterId, null);
}

export function notesQuery(api: ApiClient, characterId: string | null) {
  return queryOptions({
    queryKey: queryKeys.characterNotes.list(characterId ?? ""),
    queryFn: (): Promise<CharacterNoteView[]> => api.call("characterNotesList", { character_id: characterId ?? "" }),
    enabled: characterId !== null,
  });
}

export function groupNotesQuery(api: ApiClient, groupId: string | null) {
  return queryOptions({
    queryKey: queryKeys.groupNotes.list(groupId ?? ""),
    queryFn: (): Promise<GroupNoteView[]> => api.call("groupNotesList", { group_id: groupId ?? "" }),
    enabled: groupId !== null,
  });
}

export function groupNoteMembersQuery(api: ApiClient, groupId: string | null) {
  return queryOptions({
    queryKey: [...queryKeys.groupNotes.all, "members", groupId ?? ""],
    queryFn: async () => {
      const group = await api.call("groupGet", { group_id: groupId ?? "" });
      return Promise.all(group.draft.members.map(async (member) => {
        const character = await api.call("characterGet", { character_id: member.character_id });
        return { id: member.character_id, name: character.draft.profile.name };
      }));
    },
    enabled: groupId !== null,
  });
}

export function effectivePersonaId(choice: SettingChoice, defaultId: string | null): string | null {
  return choice.id ?? (choice.source === "app_default" ? defaultId : null);
}

/** The lorebooks a persona turns on, in binding order. */
export function personaLorebooksQuery(api: ApiClient, personaId: string | null) {
  return queryOptions({
    queryKey: [...queryKeys.personas.all, "lorebooks", personaId] as const,
    queryFn: () => api.call("personaLorebooksList", { persona_id: personaId ?? "" }),
    enabled: personaId !== null,
    select: (bindings): string[] => bindings.filter((binding) => binding.enabled).sort((a, b) => a.ordinal - b.ordinal).map((binding) => binding.lorebook_id),
  });
}
