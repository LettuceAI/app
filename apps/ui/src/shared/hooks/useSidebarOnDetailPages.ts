import type { ApiClient } from "@/api/client";
import { useUiStateFlag } from "./useUiStateFlag";

export function useSidebarOnDetailPages(api: ApiClient) {
  return useUiStateFlag(api, "sidebarOnDetailPages", true);
}
