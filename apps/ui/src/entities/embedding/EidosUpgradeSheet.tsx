import { useEffect, useRef, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { Button, ChoiceCard, Sheet } from "@lettuceai/crisp";
import { appStatusQuery } from "@/api/app-status-query";
import { isApiFailure, type ApiClient } from "@/api/client";
import type { EmbeddingFamily } from "@/api/generated/bindings";
import { queryKeys } from "@/api/query-keys";
import { DownloadCard } from "@/entities/download";
import { ActionButton } from "@/shared/ui/ActionButton";
import { defaultEmbeddingFamily, useEmbeddingInstall } from "./use-embedding-install";

const DISMISSED_KEY = "eidos2UpgradeDismissed";

export interface EidosUpgradeSheetProps {
  api: ApiClient;
}

/**
 * One-time bottom sheet offered to users actively running legacy Eidos v5.
 * Dismissing persists `eidos2UpgradeDismissed: true` in app UI state so it
 * never nags again.
 */
export function EidosUpgradeSheet({ api }: EidosUpgradeSheetProps) {
  const { t, i18n } = useTranslation("common");
  const queryClient = useQueryClient();
  const status = useQuery(appStatusQuery(api));
  const embeddings = useQuery({
    queryKey: queryKeys.embedding.status(),
    queryFn: () => api.call("embeddingStatus"),
  });

  const [dismissedLocally, setDismissedLocally] = useState(false);
  const [selected, setSelected] = useState<EmbeddingFamily>(defaultEmbeddingFamily);
  const finishedRef = useRef(false);

  const install = useEmbeddingInstall(api, false, selected);
  const { phase, job, error: installError } = install.state;
  const busy = phase === "downloading" || phase === "verifying";
  const done = phase === "done";
  const failed = phase === "failed";

  const platform = status.data?.platform;
  const isMobile = platform === "android" || platform === "ios";
  const persistedDismissed = status.data?.ui_state?.[DISMISSED_KEY] === true;
  const models = embeddings.data ?? [];
  const activeIsV5 = models.some((model) => model.family === "lettuce_eidos_v5" && model.active);
  const hasV6 = models.some(
    (model) => model.family === "lettuce_eidos_v6" || model.family === "lettuce_eidos_v6_pro",
  );

  // Keep the sheet visible while an upgrade download is active or just finished,
  // even after embeddingStatus flips active to v6.
  const inProgressOrDone = phase !== "idle";
  const shouldPrompt =
    !dismissedLocally &&
    !persistedDismissed &&
    status.isSuccess &&
    embeddings.isSuccess &&
    activeIsV5 &&
    !hasV6;
  const open = shouldPrompt || (!dismissedLocally && inProgressOrDone);

  const persistDismiss = () => {
    setDismissedLocally(true);
    void api
      .call("appUiStateUpdate", { patch: { [DISMISSED_KEY]: true } })
      .then(() => queryClient.invalidateQueries({ queryKey: queryKeys.app.status() }))
      .catch(() => undefined);
  };

  useEffect(() => {
    if (!done || finishedRef.current) return;
    finishedRef.current = true;
    void (async () => {
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: queryKeys.embedding.all }),
        queryClient.invalidateQueries({ queryKey: queryKeys.settings.all }),
      ]);
      void api
        .call("appUiStateUpdate", { patch: { [DISMISSED_KEY]: true } })
        .then(() => queryClient.invalidateQueries({ queryKey: queryKeys.app.status() }))
        .catch(() => undefined);
    })();
  }, [done, api, queryClient]);

  if (!open) return null;

  const activeChoice: EmbeddingFamily = isMobile ? "lettuce_eidos_v6" : selected;
  const chosenName =
    activeChoice === "lettuce_eidos_v6_pro"
      ? t("eidosUpgrade.proName")
      : t("eidosUpgrade.v6Name");

  const failure = job?.failure ?? null;
  const failureText = isApiFailure(installError)
    ? t(`errors.code.${installError.code}`)
    : failure?.hugging_face?.type === "offline"
      ? t("memoryDownload.failedOffline")
      : failure && i18n.exists(`memoryDownload.failureCode.${failure.code}`, { ns: "common" })
        ? t(`memoryDownload.failureCode.${failure.code}` as never)
        : t("memoryDownload.failedOther");

  const close = () => {
    if (busy) return;
    if (done) {
      setDismissedLocally(true);
    } else {
      persistDismiss();
    }
    install.reset();
  };

  const options: { family: EmbeddingFamily; name: string; size: string; detail: string }[] = [
    {
      family: "lettuce_eidos_v6",
      name: t("eidosUpgrade.v6Name"),
      size: t("eidosUpgrade.v6Size"),
      detail: t("eidosUpgrade.v6Detail"),
    },
    ...(isMobile
      ? []
      : [
          {
            family: "lettuce_eidos_v6_pro" as const,
            name: t("eidosUpgrade.proName"),
            size: t("eidosUpgrade.proSize"),
            detail: t("eidosUpgrade.proDetail"),
          },
        ]),
  ];
  const choosable = options.length > 1;

  return (
    <Sheet
      open={open}
      onClose={close}
      placement="bottom"
      dismissible={!busy}
      size="md"
      title={done ? t("eidosUpgrade.titleDone") : t("eidosUpgrade.title")}
      description={done ? t("eidosUpgrade.subtitleDone") : t("eidosUpgrade.subtitle")}
      footer={
        done ? (
          <Button size="lg" block onClick={close}>
            {t("eidosUpgrade.doneAction")}
          </Button>
        ) : failed ? (
          <div className="flex flex-col gap-2">
            <ActionButton label={t("actions.retry")} block onClick={() => void install.start()} />
            {options.length > 1 && (
              <Button variant="tonal" size="lg" block onClick={() => install.reset()}>
                {t("eidosUpgrade.changeModel")}
              </Button>
            )}
            <Button variant="ghost" size="lg" block onClick={close}>
              {t("eidosUpgrade.dismiss")}
            </Button>
          </div>
        ) : (
          <div className="flex flex-col gap-2">
            <ActionButton
              label={
                busy
                  ? phase === "verifying"
                    ? t("memoryDownload.checking")
                    : t("memoryDownload.downloading")
                  : t("eidosUpgrade.upgrade", { model: chosenName })
              }
              loading={busy}
              disabled={busy}
              block
              onClick={() => void install.start()}
            />
            {!busy && (
              <Button variant="ghost" size="lg" block onClick={close}>
                {t("eidosUpgrade.dismiss")}
              </Button>
            )}
          </div>
        )
      }
    >
      <div className="space-y-4">
        {phase === "idle" ? (
          <>
            <div
              className="grid gap-2"
              role={choosable ? "radiogroup" : undefined}
              aria-label={t("eidosUpgrade.chooseModel")}
            >
              {options.map((option) => (
                <ChoiceCard
                  key={option.family}
                  role={choosable ? "radio" : undefined}
                  aria-checked={choosable ? activeChoice === option.family : undefined}
                  selected={activeChoice === option.family}
                  indicator={choosable ? "radio" : "none"}
                  onClick={() => setSelected(option.family)}
                  title={option.name}
                  meta={<span className="text-xs tabular-nums text-fg-3">{option.size}</span>}
                  description={option.detail}
                />
              ))}
            </div>

            <p className="text-xs leading-relaxed text-fg-3">{t("eidosUpgrade.footnote")}</p>
          </>
        ) : (
          <>
            <DownloadCard
              job={job}
              name={chosenName}
              {...(job === null
                ? { status: failed ? ("failed" as const) : ("queued" as const) }
                : {})}
              error={failureText}
              {...(done
                ? {
                    detail: t("memoryDownload.doneDetail"),
                    className: "border-accent/30 bg-accent/5",
                  }
                : {})}
            />
            {busy && <p className="text-sm text-fg-3">{t("memoryDownload.keepOpen")}</p>}
          </>
        )}
      </div>
    </Sheet>
  );
}
