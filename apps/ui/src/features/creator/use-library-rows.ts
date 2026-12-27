import { useInfiniteQuery } from "@tanstack/react-query";
import { queryKeys } from "@/api/query-keys";
import type { ApiClient } from "@/api/client";
import type { CreatorKind } from "@/api/generated/bindings";

export interface LibraryRow {
  id: string;
  name: string;
  detail: string | null;
  avatar: string | null;
}

/** The library's characters or personas matching `query`; nothing is fetched while `kind` is null. */
export function useLibraryRows(api: ApiClient, kind: CreatorKind | null, query: string) {
  const search = query.trim() || null;
  return useInfiniteQuery({
    queryKey: [...(kind === "persona" ? queryKeys.personas.all : queryKeys.characters.all), "creator", kind, search],
    enabled: kind !== null,
    initialPageParam: null as string | null,
    queryFn: async ({ pageParam }): Promise<{ items: LibraryRow[]; next: string | null }> => {
      if (kind === "persona") {
        const page = await api.call("personasList", { cursor: pageParam, limit: null, query: search, sort: null });
        return { items: page.items.map((item) => ({ id: item.id, name: item.title, detail: item.description || null, avatar: item.avatar?.url ?? null })), next: page.next_cursor };
      }
      const page = await api.call("charactersList", { cursor: pageParam, limit: null, query: search });
      return { items: page.items.map((item) => ({ id: item.id, name: item.name, detail: item.description, avatar: item.avatar?.url ?? null })), next: page.next_cursor };
    },
    getNextPageParam: (page) => page.next ?? undefined,
  });
}
