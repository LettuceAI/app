import { QueryClient } from "@tanstack/react-query";
import { queryKeys } from "@/api/query-keys";

/**
 * Cached data stays fresh until a mutation or a backend event (see `AppEventBridge`) invalidates it;
 * nothing refetches on timers or focus changes, and a typed failure is shown instead of being retried
 * blindly.
 */
export function createQueryClient(): QueryClient {
  const client = new QueryClient({
    defaultOptions: {
      queries: {
        // These calls go to the local backend over IPC, even when the WebView is offline.
        networkMode: "always",
        staleTime: Infinity,
        retry: false,
        refetchOnWindowFocus: false,
        refetchOnReconnect: false,
      },
      mutations: {
        networkMode: "always",
        retry: false,
      },
    },
  });
  client.setQueryDefaults(queryKeys.conversations.drafts, { gcTime: Infinity });
  return client;
}
