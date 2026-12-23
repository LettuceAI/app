import { useQuery } from "@tanstack/react-query";
import { personasQuery } from "../../data/queries";
import { effectivePersonaId, personaLorebooksQuery } from "../../data/settings-queries";
import type { PanelCtx } from "./context";

/**
 * The lorebooks a turn of this chat reads. A chat that keeps its own list reads
 * only that list; otherwise the persona's lorebooks are added to the inherited ones.
 */
export function useChatLorebooks(ctx: PanelCtx) {
  const { api, conversationId, settings } = ctx;
  const inherited = settings !== undefined && settings.lorebooks.source !== "conversation";
  const personas = useQuery({ ...personasQuery(api, conversationId), enabled: inherited });
  const personaId = settings && inherited ? effectivePersonaId(settings.persona, personas.data?.defaultId ?? null) : null;
  const persona = useQuery(personaLorebooksQuery(api, personaId));
  const own = settings?.lorebooks.ids ?? [];
  const fromPersona = inherited ? (persona.data ?? []) : [];
  const ids = [...own, ...fromPersona.filter((id) => !own.includes(id))];
  return { ids, fromPersona, pending: inherited && (personas.isPending || (personaId !== null && persona.isPending)) };
}
