import { queryOptions, useMutation, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { toast } from "@lettuceai/crisp";
import { isApiFailure, type ApiClient } from "@/api/client";
import { openExternalUrl } from "@/api/external-links";
import type { AppUpdate, JobView } from "@/api/generated/bindings";
import { queryKeys } from "@/api/query-keys";
import { terminalJobStates } from "@/entities/job";

/** The release tag whose notice the user put off, in this device's UI state. */
export const dismissedUpdateKey = "updates.dismissed_tag";

export function appUpdateQuery(api: ApiClient) {
  return queryOptions({
    queryKey: queryKeys.app.update(),
    queryFn: () => api.call("appUpdateCheck"),
    staleTime: 60 * 60 * 1000,
    retry: false,
    refetchOnWindowFocus: false,
  });
}

/** The download of `update`'s installer that is still running. */
export function activeUpdateDownload(jobs: ReadonlyMap<string, JobView>, update: AppUpdate | null | undefined): JobView | null {
  if (!update?.installer) return null;
  for (const job of jobs.values()) {
    const detail = job.subject_detail;
    if (detail?.type === "app_update" && detail.filename === update.installer.filename && !terminalJobStates.has(job.state)) return job;
  }
  return null;
}

export function useAppUpdateActions(api: ApiClient) {
  const client = useQueryClient();
  const { t } = useTranslation("common");
  const failed = (error: unknown) => toast.error(t(`errors.code.${isApiFailure(error) ? error.code : "internal"}`));
  const download = useMutation({
    mutationFn: (update: AppUpdate) => api.call("appUpdateDownload", { tag: update.tag }),
    onError: failed,
  });
  const install = useMutation({
    mutationFn: (update: AppUpdate) => api.call("appUpdateOpen", { tag: update.tag }),
    onError: (error) => {
      failed(error);
      void client.invalidateQueries({ queryKey: queryKeys.app.update() });
    },
  });
  const view = useMutation({
    mutationFn: (update: AppUpdate) => openExternalUrl(update.release_url),
    onError: failed,
  });
  const dismiss = useMutation({
    mutationFn: (update: AppUpdate) => api.call("appUiStateUpdate", { patch: { [dismissedUpdateKey]: update.tag } }),
    onSuccess: () => void client.invalidateQueries({ queryKey: queryKeys.app.status() }),
  });
  return { download, install, view, dismiss };
}
