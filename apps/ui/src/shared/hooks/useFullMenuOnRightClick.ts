import type { ApiClient } from "@/api/client";
import { useUiStateFlag } from "./useUiStateFlag";

export function useFullMenuOnRightClick(api: ApiClient) {
  return useUiStateFlag(api, "fullMenuOnRightClick", false);
}
