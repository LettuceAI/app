import { useCallback, useEffect, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { queryKeys } from "@/api/query-keys";
import { watchJob } from "@/entities/job";
import type { InstalledLora, LoraKeywordDiscovery, LoraList } from "@/api/generated/bindings";
import { writeField, type ModelConfig, type ModelLora } from "@/entities/model/model-config";
import { useSettingsApi } from "./data";

export function useModelLoras(config: ModelConfig, enabled: boolean, visible: boolean) {
  const api = useSettingsApi();
  const [editing, setEditing] = useState<string | null>(null);
  const profileId = config.stable_diffusion.cpp?.profile_id ?? null;
  const loras = config.stable_diffusion.base_loras ?? [];
  const list = useQuery({
    queryKey: [...queryKeys.loras.all, profileId],
    queryFn: () => api.call("lorasList", { profile_id: profileId }),
    enabled: enabled && (visible || loras.length > 0),
  });
  const files = new Map(list.data?.loras.map((file) => [file.path, file]));
  const client = useQueryClient();
  const remember = useCallback((path: string, result: LoraKeywordDiscovery) => {
    const { source, keywords, architecture, architecture_source, compatibility } = result;
    client.setQueryData<LoraList>([...queryKeys.loras.all, profileId], (old) => old && ({
      loras: old.loras.map((file) => file.path === path ? { ...file, keywords, keyword_source: source, architecture, architecture_source, compatibility } : file),
    }));
    void client.invalidateQueries({ queryKey: queryKeys.loras.all, predicate: (query) => query.queryKey[1] !== profileId });
  }, [client, profileId]);
  const findKeywords = useCallback(async (path: string, signal: AbortSignal) => {
    const { job_id } = await api.call("loraKeywordsDiscover", { path, profile_id: profileId, client_operation_id: crypto.randomUUID() });
    const job = await watchJob(api, job_id, () => {}, signal);
    return job.result?.type === "lora_discovered" ? job.result.discovered.discovery : null;
  }, [api, profileId]);

  const [checked, setChecked] = useState<Set<string>>(() => new Set());
  const markChecked = useCallback((path: string) => {
    setChecked((previous) => new Set(previous).add(JSON.stringify([profileId, path])));
  }, [profileId]);
  const needsDiscovery = (file: InstalledLora) => file.keyword_source === "none" || !file.architecture;
  const pending = (file: InstalledLora) =>
    file.compatibility === "unknown" && needsDiscovery(file) && !checked.has(JSON.stringify([profileId, file.path]));
  const checking = enabled ? loras.find(({ path }) => {
    const file = files.get(path);
    return file && pending(file);
  })?.path : undefined;
  useEffect(() => {
    if (!checking) return;
    const controller = new AbortController();
    void findKeywords(checking, controller.signal).then((result) => {
      if (result && !controller.signal.aborted) remember(checking, result);
    }, () => undefined).finally(() => {
      if (!controller.signal.aborted) markChecked(checking);
    });
    return () => controller.abort();
  }, [checking, findKeywords, markChecked, remember]);

  const resolve = (lora: ModelLora) => {
    const file = files.get(lora.path);
    return file && (file.keyword_source === "manual" || file.keywords.length) ? { ...lora, keywords: file.keywords } : lora;
  };
  const resolved = loras.map(resolve);
  const needsKeywords = (lora: ModelLora, file?: InstalledLora) =>
    file !== undefined && !lora.keywords.length && file.keyword_source === "none" && !pending(file);
  const missing = enabled && resolved.find((lora) => needsKeywords(lora, files.get(lora.path)));
  return {
    checking, remember, findKeywords, markChecked, needsDiscovery,
    incompatible: enabled && resolved.some((lora) => files.get(lora.path)?.compatibility === "incompatible"),
    profileId, list, files, missing, editing, setEditing, needsKeywords,
    resolvedConfig: enabled && resolved.some((item, i) => item !== loras[i])
      ? writeField(config, "chat", "sd", "base_loras", resolved) : config,
    loras: resolved,
  };
}
