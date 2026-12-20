import { useEffect, useRef, useState } from "react";
import { useMutation, useQuery } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { useTranslation } from "react-i18next";
import {
  ArrowDownToLine,
  ArrowLeft,
  ArrowUpRight,
  Bug,
  Check,
  ClipboardCopy,
  CodeXml,
  Globe,
  MessagesSquare,
  RefreshCw,
} from "lucide-react";
import {
  Button,
  cn,
  ErrorState,
  icon,
  IconButton,
  ListGroup,
  ListRow,
  ListRowButton,
  LoadingState,
  Switch,
} from "@lettuceai/crisp";
import { appStatusQuery } from "@/api/app-status-query";
import { queryKeys } from "@/api/query-keys";
import { openExternalUrl } from "@/api/external-links";
import { FailureState } from "@/shared/ui/FailureState";
import { isDevBuild, lettuceIcon } from "@/shared/assets";
import { projectLinks } from "@/shared/links";
import { useDownloads } from "@/entities/download";
import { downloadProgressOf } from "@/entities/job";
import { activeUpdateDownload, appUpdateQuery, useAppUpdateActions } from "./app-update";
import { useSettingsApi, useSettingsLayout } from "./data";
import { useSettingsNavigation } from "./use-settings-navigation";
import { useSettingsWrite } from "./use-settings-write";

export function AboutPage() {
  const { t } = useTranslation("settings");
  const { t: common } = useTranslation();
  const api = useSettingsApi();
  const navigate = useNavigate();
  const { openWhatsNew } = useSettingsNavigation(
    (id) => void navigate({ to: "/settings/$section", params: { section: id } }),
  );
  const status = useQuery(appStatusQuery(api));
  const { standalone: tabs } = useSettingsLayout();
  const settings = useQuery({ queryKey: queryKeys.settings.detail(), queryFn: () => api.call("settingsGet") });
  const write = useSettingsWrite(api);
  const developerMode = useMutation({
    mutationFn: (enabled: boolean) =>
      write((latest) =>
        latest.global.developer_mode_enabled === enabled
          ? null
          : {
              section: "general",
              pure_mode: null,
              analytics_enabled: null,
              update_checks_enabled: null,
              developer_mode_enabled: enabled,
              auto_download_character_card_avatars: null,
              message_context_window: null,
              lorebook_scan_depth: null,
            },
      ),
  });
  const automaticUpdates = useMutation({
    mutationFn: (enabled: boolean) =>
      write((latest) =>
        latest.global.update_checks_enabled === enabled
          ? null
          : {
              section: "general",
              pure_mode: null,
              analytics_enabled: null,
              update_checks_enabled: enabled,
              developer_mode_enabled: null,
              auto_download_character_card_avatars: null,
              message_context_window: null,
              lorebook_scan_depth: null,
            },
      ),
  });
  const updatesSupported = status.data !== undefined && status.data.platform !== "ios" && status.data.platform !== "other";
  const updates = useQuery({ ...appUpdateQuery(api), enabled: false });
  const { jobs } = useDownloads();
  const updateActions = useAppUpdateActions(api);
  const update = updates.data?.update ?? null;
  const updateDownload = activeUpdateDownload(jobs, update);
  const downloadFraction = downloadProgressOf(updateDownload).fraction;
  const downloading = updateDownload !== null;
  const wasDownloading = useRef(false);
  const refetchUpdates = updates.refetch;
  useEffect(() => {
    if (wasDownloading.current && !downloading) void refetchUpdates();
    wasDownloading.current = downloading;
  }, [downloading, refetchUpdates]);
  const updateNotice = updatesSupported && update !== null && !updates.isFetching && !updates.isError;
  const updateLine = !updatesSupported
    ? t("about.updatesUnavailable")
    : updates.isFetching
      ? t("about.updatesChecking")
      : updates.isError
        ? t("about.updatesFailed")
        : updateDownload
          ? t("about.updateDownloading", { version: update?.version, percent: downloadFraction === undefined ? 0 : Math.round(downloadFraction * 100) })
          : update?.installer?.downloaded
            ? t("about.updateReady", { version: update.version })
            : update
              ? t("about.updateAvailable", { version: update.version })
              : updates.data
                ? t("about.upToDate")
                : t("about.updatesNotChecked");
  const updateButton = !updatesSupported ? null : update && !updates.isFetching ? (
    update.installer?.downloaded ? (
      <Button variant="primary" size="sm" disabled={updateActions.install.isPending} onClick={() => updateActions.install.mutate(update)}>
        {t("about.install")}
      </Button>
    ) : update.installer ? (
      <Button variant="primary" size="sm" disabled={updateDownload !== null || updateActions.download.isPending} onClick={() => updateActions.download.mutate(update)}>
        {t("about.download")}
      </Button>
    ) : (
      <Button variant="primary" size="sm" disabled={updateActions.view.isPending} onClick={() => updateActions.view.mutate(update)}>
        {t("about.viewRelease")}
      </Button>
    )
  ) : (
    <Button variant="secondary" size="sm" disabled={updates.isFetching} onClick={() => void updates.refetch()}>
      {t("about.checkNow")}
    </Button>
  );
  const [copied, setCopied] = useState<"version" | "details" | null>(null);
  const externalLink = useMutation({ mutationFn: (url: string) => openExternalUrl(url) });
  const openLink = (url: string) => externalLink.mutate(url);

  const reportProblem = () => {
    if (!status.data) return;
    const url = new URL(`${projectLinks.source}/issues/new`);
    url.searchParams.set("template", "bug_report.yml");
    url.searchParams.set("version", `${status.data.version} (${status.data.build_variant})`);
    const platform = {
      android: "Android",
      ios: "iOS",
      windows: "Windows",
      macos: "macOS",
      linux: "Linux",
      other: "",
    }[status.data.platform];
    if (platform) url.searchParams.set("platform", platform);
    openLink(url.href);
  };

  const external = <ArrowUpRight size={icon.md} className="text-fg-4" />;
  const facts = status.data
    ? [
        [t("about.version"), status.data.version],
        [t("about.build"), t(`about.variant.${status.data.build_variant}`)],
        [t("about.channel"), isDevBuild ? t("about.dev") : t("about.release")],
        [t("about.platform"), common(`platform.${status.data.platform}`)],
      ]
    : [];

  const copy = async (what: "version" | "details") => {
    if (!status.data) return;
    const text =
      what === "version"
        ? status.data.version
        : facts.map(([label, value]) => `${label}: ${value}`).join("\n");
    try {
      await navigator.clipboard.writeText(text);
      setCopied(what);
      window.setTimeout(() => setCopied((current) => (current === what ? null : current)), 1600);
    } catch {
      setCopied(null);
    }
  };

  return (
    <main className="h-full min-h-0 overflow-y-auto">
      {tabs && (
        <div className="flex items-center gap-2 px-4 pb-1 pt-4">
          <IconButton
            label={t("back")}
            shape="round"
            onClick={() => void navigate({ to: "/settings" })}
          >
            <ArrowLeft size={icon.lg} />
          </IconButton>
          <h1 className="text-lg font-semibold text-fg">{t("sections.about.title")}</h1>
        </div>
      )}
      <div
        className={`@container mx-auto w-full max-w-4xl pb-12 ${tabs ? "px-4 pt-4" : "px-10 pt-14"}`}
      >
        {status.isPending ? (
          <LoadingState label={common("status.loading")} />
        ) : status.isError ? (
          <FailureState error={status.error} onRetry={() => void status.refetch()} />
        ) : (
          <>
            <header className="flex flex-col items-center gap-5 pb-10 text-center @[34rem]:flex-row @[34rem]:gap-7 @[34rem]:text-left">
              <img src={lettuceIcon} alt="" className="h-24 w-24 shrink-0 rounded-[18%] shadow-raised" />
              <div className="min-w-0 flex-1">
                <h2 className="text-4xl font-semibold tracking-[-0.035em] text-fg">
                  {common("app.name")}
                </h2>
                <p className="mt-2 max-w-md text-[15px] leading-relaxed text-fg-2">
                  {t("about.tagline")}
                </p>
                <div className="mt-4 flex flex-wrap items-center justify-center gap-2 @[34rem]:justify-start">
                  <button
                    type="button"
                    onClick={() => void copy("version")}
                    title={t("about.copyVersion")}
                    className="flex h-8 items-center gap-2 rounded-full border border-line bg-surface-1 px-3 text-sm tabular-nums text-fg-2 transition-colors hover:bg-fill hover:text-fg"
                  >
                    {t("about.versionChip", { version: status.data.version })}
                    {copied === "version" ? (
                      <Check size={icon.sm} className="text-accent" />
                    ) : (
                      <ClipboardCopy size={icon.sm} className="text-fg-3" />
                    )}
                  </button>
                  <span className="text-sm text-fg-3">
                    {t("about.buildLine", {
                      build: t(`about.variant.${status.data.build_variant}`),
                      platform: common(`platform.${status.data.platform}`),
                    })}
                  </span>
                </div>
              </div>
            </header>

            <div className="space-y-7">
              {externalLink.isError && (
                <ErrorState
                  size="sm"
                  title={t("about.openLinkFailed")}
                  description={common("errors.code.unavailable")}
                  retryLabel={common("actions.retry")}
                  onRetry={() => {
                    if (externalLink.variables) openLink(externalLink.variables);
                  }}
                />
              )}
              <ListGroup>
                <div className="flex items-center gap-4 px-4 py-4">
                  <div
                    className={cn(
                      "flex h-10 w-10 shrink-0 items-center justify-center rounded-full",
                      updateNotice ? "bg-accent/15 text-accent" : "bg-fill-2 text-fg-3",
                    )}
                  >
                    {updateNotice ? (
                      <ArrowDownToLine size={icon.md} />
                    ) : (
                      <RefreshCw size={icon.md} className={updates.isFetching ? "animate-spin" : undefined} />
                    )}
                  </div>
                  <div className="min-w-0 flex-1">
                    <p className="text-base font-medium text-fg">{t("about.updates")}</p>
                    <p className={cn("mt-0.5 text-sm", updateNotice ? "font-medium text-accent" : "text-fg-3")} aria-live="polite">
                      {updateLine}
                    </p>
                  </div>
                  {updateButton}
                </div>
                <ListRow
                  title={t("about.automaticUpdates")}
                  description={t("about.automaticUpdatesBody")}
                  trailing={
                    <Switch
                      checked={settings.data?.global.update_checks_enabled ?? false}
                      onChange={(enabled) => automaticUpdates.mutate(enabled)}
                      disabled={!settings.data || automaticUpdates.isPending}
                      aria-label={t("about.automaticUpdates")}
                    />
                  }
                />
                <ListRowButton
                  title={t("about.whatsNew")}
                  description={t("about.whatsNewBody", { version: status.data.version })}
                  onClick={openWhatsNew}
                />
              </ListGroup>

              <div className="grid grid-cols-1 gap-7 @[48rem]:grid-cols-[minmax(0,1fr)_17rem] @[48rem]:items-start">
                <ListGroup label={t("about.community")}>
                  <ListRowButton
                    icon={<Globe size={icon.lg} />}
                    title={t("about.website")}
                    description={t("about.websiteBody")}
                    chevron={false}
                    trailing={external}
                    disabled={externalLink.isPending}
                    onClick={() => openLink(projectLinks.website)}
                  />
                  <ListRowButton
                    icon={<MessagesSquare size={icon.lg} />}
                    title={t("about.discord")}
                    description={t("about.discordBody")}
                    chevron={false}
                    trailing={external}
                    disabled={externalLink.isPending}
                    onClick={() => openLink(projectLinks.discord)}
                  />
                  <ListRowButton
                    icon={<CodeXml size={icon.lg} />}
                    title={t("about.sourceCode")}
                    description={t("about.sourceCodeBody")}
                    chevron={false}
                    trailing={external}
                    disabled={externalLink.isPending}
                    onClick={() => openLink(projectLinks.source)}
                  />
                  <ListRowButton
                    icon={<Bug size={icon.lg} />}
                    title={t("about.reportProblem")}
                    description={t("about.reportProblemBody")}
                    chevron={false}
                    trailing={external}
                    disabled={externalLink.isPending}
                    onClick={reportProblem}
                  />
                </ListGroup>

                <div className="space-y-7">
                  <section aria-labelledby="about-build" className="space-y-2">
                    <h3
                      id="about-build"
                      className="px-1 text-2xs font-medium uppercase tracking-[0.18em] text-fg-3"
                    >
                      {t("about.information")}
                    </h3>
                    <div className="overflow-hidden rounded-xl border border-line bg-surface-1">
                      <dl className="divide-y divide-line">
                        {facts.map(([label, value]) => (
                          <div
                            key={label}
                            className="flex items-baseline justify-between gap-4 px-4 py-2.5 text-sm"
                          >
                            <dt className="text-fg-3">{label}</dt>
                            <dd className="font-medium tabular-nums text-fg">{value}</dd>
                          </div>
                        ))}
                      </dl>
                      <button
                        type="button"
                        onClick={() => void copy("details")}
                        className="flex w-full items-center justify-center gap-2 border-t border-line px-4 py-2.5 text-sm text-fg-2 transition-colors hover:bg-fill hover:text-fg"
                      >
                        {copied === "details" ? (
                          <Check size={icon.sm} className="text-accent" />
                        ) : (
                          <ClipboardCopy size={icon.sm} />
                        )}
                        {copied === "details" ? t("about.copied") : t("about.copyDetails")}
                      </button>
                    </div>
                  </section>
                </div>
              </div>

              <ListGroup label={t("about.advanced")}>
                {settings.data?.global.developer_mode_enabled ? (
                  <ListRow
                    title={t("about.developerModeOn")}
                    description={t("about.developerModeOnBody")}
                    trailing={
                      <Button
                        size="sm"
                        variant="ghost"
                        disabled={developerMode.isPending}
                        onClick={() => developerMode.mutate(false)}
                      >
                        {t("about.developerModeTurnOff")}
                      </Button>
                    }
                  />
                ) : (
                  <ListRowButton
                    title={t("about.developerMode")}
                    description={t("about.developerModeBody")}
                    chevron={false}
                    disabled={!settings.data || developerMode.isPending}
                    onClick={() => developerMode.mutate(true)}
                  />
                )}
              </ListGroup>

              <p className="pt-2 text-center text-xs leading-relaxed text-fg-3">
                {t("about.credits")}
              </p>
            </div>
          </>
        )}
      </div>
    </main>
  );
}
