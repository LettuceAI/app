import { useQuery } from "@tanstack/react-query";
import { queryKeys } from "@/api/query-keys";
import { useApi } from "@/api/use-api";

export function useDeveloperMode(): boolean {
  const api = useApi();
  return useQuery({
    queryKey: queryKeys.settings.detail(),
    queryFn: () => api.call("settingsGet"),
    select: (settings) => settings.global.developer_mode_enabled,
  }).data === true;
}
