import { useEffect, useRef } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { toast } from "@lettuceai/crisp";
import { appStatusQuery } from "@/api/app-status-query";
import type { ApiClient } from "@/api/client";
import { queryKeys } from "@/api/query-keys";
import { useDownloads } from "@/entities/download";
import { terminalJobStates } from "@/entities/job";
import { appUpdateQuery, dismissedUpdateKey, useAppUpdateActions } from "./app-update";

const noticeId = "app-update";

/** Looks for a newer release when the app opens and offers it once per release until put off. */
export function AppUpdateNotice({ api }: { api: ApiClient }) {
  const { t } = useTranslation("settings");
  const client = useQueryClient();
  const status = useQuery(appStatusQuery(api));
  const settings = useQuery({ queryKey: queryKeys.settings.detail(), queryFn: () => api.call("settingsGet") });
  const platform = status.data?.platform;
  const enabled = settings.data?.global.update_checks_enabled === true && platform !== undefined && platform !== "ios" && platform !== "other";
  const check = useQuery({ ...appUpdateQuery(api), enabled });
  const { download, install, view, dismiss } = useAppUpdateActions(api);
  const { jobs } = useDownloads();
  const announced = useRef<string | null>(null);
  const running = useRef(new Set<string>());
  const update = check.data?.update ?? null;
  const dismissed = status.data?.ui_state[dismissedUpdateKey];

  useEffect(() => {
    if (!update || dismissed === update.tag || announced.current === update.tag) return;
    announced.current = update.tag;
    const installer = update.installer;
    const action = installer?.downloaded
      ? { label: t("about.install"), onClick: () => install.mutate(update) }
      : installer
        ? { label: t("about.download"), onClick: () => download.mutate(update) }
        : { label: t("about.viewRelease"), onClick: () => view.mutate(update) };
    toast.info(t("about.updateToast", { version: update.version }), installer?.downloaded ? t("about.updateToastReady") : installer ? t("about.updateToastBody") : t("about.updateToastRelease"), {
      id: noticeId,
      duration: Number.POSITIVE_INFINITY,
      action,
      secondary: { label: t("about.later"), onClick: () => dismiss.mutate(update) },
    });
  }, [update, dismissed, t, install, download, view, dismiss]);

  useEffect(() => {
    for (const job of jobs.values()) {
      const detail = job.subject_detail;
      if (detail?.type !== "app_update") continue;
      if (!terminalJobStates.has(job.state)) {
        running.current.add(job.id);
        continue;
      }
      if (!running.current.delete(job.id) || job.state !== "succeeded") continue;
      void client.invalidateQueries({ queryKey: queryKeys.app.update() });
      const ready = { tag: detail.tag, version: detail.version, release_url: "", installer: null };
      toast.success(t("about.updateDownloaded", { version: detail.version }), t("about.updateToastReady"), {
        id: noticeId,
        duration: Number.POSITIVE_INFINITY,
        action: { label: t("about.install"), onClick: () => install.mutate(ready) },
        secondary: { label: t("about.later"), onClick: () => toast.dismiss(noticeId) },
      });
    }
  }, [jobs, client, t, install]);

  return null;
}
