import { queryOptions } from "@tanstack/react-query";
import type { ApiClient } from "@/api/client";
import type { LibraryInteractionMode } from "@/api/generated/bindings";
import { queryKeys } from "@/api/query-keys";

/** The draft a new character starts from, with the library's defaults filled in. */
export function draftDefaultQuery(api: ApiClient, mode: LibraryInteractionMode = "roleplay") {
  return queryOptions({
    queryKey: queryKeys.characters.draftDefault(mode),
    queryFn: () => api.call("characterDraftDefault", mode),
  });
}

export function dynamicMemoryEnabledQuery(api: ApiClient) {
  return queryOptions({
    queryKey: queryKeys.settings.detail(),
    queryFn: () => api.call("settingsGet"),
    select: (settings) => settings.global.dynamic_memory.enabled,
  });
}

export { promptsQuery } from "@/entities/prompt";

export function audioProvidersQuery(api: ApiClient) {
  return queryOptions({
    queryKey: queryKeys.audioProviders.all,
    queryFn: () => api.call("audioProvidersList"),
  });
}

export function userVoicesQuery(api: ApiClient) {
  return queryOptions({
    queryKey: queryKeys.voices.user(),
    queryFn: () => api.call("userVoicesList"),
  });
}

export function audioVoicesQuery(api: ApiClient, providerId: string) {
  return queryOptions({
    queryKey: queryKeys.voices.providerVoices(providerId),
    queryFn: () => api.call("audioProviderVoices", { provider_id: providerId }),
  });
}

/** The character as the edit page loads it: the stored view and the lorebooks bound to it. */
export function characterEditQuery(api: ApiClient, characterId: string) {
  return queryOptions({
    queryKey: [...queryKeys.characters.all, "edit", characterId] as const,
    queryFn: async () => {
      const [view, bindings] = await Promise.all([
        api.call("characterGet", { character_id: characterId }),
        api.call("characterLorebooksList", { character_id: characterId }),
      ]);
      return { view, bindings };
    },
    staleTime: Infinity,
    gcTime: 0,
    refetchOnWindowFocus: false,
  });
}

export function characterNotesQuery(api: ApiClient, characterId: string) {
  return queryOptions({
    queryKey: queryKeys.characterNotes.list(characterId),
    queryFn: () => api.call("characterNotesList", { character_id: characterId }),
  });
}

export function soulWriterModelQuery(api: ApiClient) {
  return queryOptions({
    queryKey: queryKeys.settings.detail(),
    queryFn: () => api.call("settingsGet"),
    select: (settings) => settings.global.companion_soul_writer.model_profile_id,
  });
}
