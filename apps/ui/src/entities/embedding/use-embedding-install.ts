import { useCallback } from "react";
import type { ApiClient } from "@/api/client";
import type { EmbeddingFamily } from "@/api/generated/bindings";
import { useJobInstall } from "@/entities/job";

export type { InstallPhase, InstallState } from "@/entities/job";

export const defaultEmbeddingFamily: EmbeddingFamily = "lettuce_eidos_v6";

export function isEidosFamily(family: EmbeddingFamily): boolean {
  return (
    family === "lettuce_eidos_v6" ||
    family === "lettuce_eidos_v6_pro" ||
    family === "lettuce_eidos_v5"
  );
}

export function useEmbeddingInstall(
  api: ApiClient,
  enableDynamicMemory = true,
  family: EmbeddingFamily = defaultEmbeddingFamily,
) {
  const accept = useCallback(
    () => api.call("embeddingInstall", { family, enable_dynamic_memory: enableDynamicMemory }),
    [api, enableDynamicMemory, family],
  );
  return useJobInstall(api, accept);
}
