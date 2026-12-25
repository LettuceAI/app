import { useState } from "react";
import { History, Plus, RotateCcw, Undo2 } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Accordion, AccordionItem, Badge, Button, cn, confirm, EmptyState, icon, Text } from "@lettuceai/crisp";
import { RowsSkeleton } from "@/shared/ui/skeletons";
import type { MemoryCycleView, MemoryItemView, MemorySummaryStepView } from "@/api/generated/bindings";
import { FailureState } from "@/shared/ui/FailureState";
import { restorePlan, type RestorePlan } from "./cycle-restore";

export interface ActivityTabProps {
  companion?: boolean;
  companionGroup?: boolean;
  cycles: readonly MemoryCycleView[];
  hasMore: boolean;
  loadingMore: boolean;
  loading: boolean;
  error: unknown;
  onRetry: () => void;
  onLoadMore: () => void;
  onRevert: (cycle: MemoryCycleView) => Promise<boolean>;
  items?: readonly MemoryItemView[] | undefined;
  onRestore?: (key: string, plan: RestorePlan) => Promise<boolean>;
}

export function ActivityTab({ cycles, hasMore, loadingMore, loading, error, onRetry, onLoadMore, onRevert, items, onRestore, companion = false, companionGroup = false }: ActivityTabProps) {
  const { t, i18n } = useTranslation("conversations");
  const [reverting, setReverting] = useState<string | null>(null);
  const [restoring, setRestoring] = useState<string | null>(null);
  const when = new Intl.DateTimeFormat(i18n.language, { dateStyle: "medium", timeStyle: "short" });
  const windowText = (cycle: Pick<MemoryCycleView, "window_start" | "window_end">) => t("memory.window", { from: cycle.window_start, to: cycle.window_end });

  if (loading) return <RowsSkeleton icon={false} />;
  if (cycles.length === 0 && error) return <FailureState error={error} onRetry={onRetry} />;
  if (cycles.length === 0) {
    return <EmptyState icon={<History size={icon.xl} />} title={t("memory.activity.empty")} description={t("memory.activity.emptyBody")} />;
  }

  const askRevert = async (cycle: MemoryCycleView) => {
    const sure = await confirm({
      title: t(companion ? "companion.activity.undoTitle" : "memory.activity.undoTitle", { window: windowText(cycle) }),
      message: companionGroup ? `${t("memory.activity.undoBody")} ${t("memory.activity.undoBodyGroupCompanion")}` : t(companion ? "companion.activity.undoBody" : "memory.activity.undoBody"),
      confirmLabel: t(companion ? "companion.activity.undoConfirm" : "memory.activity.undoConfirm"),
      cancelLabel: t("memory.activity.keep"),
      destructive: true,
    });
    if (!sure) return;
    setReverting(cycle.run_id);
    await onRevert(cycle);
    setReverting(null);
  };

  const restore = async (key: string, plan: RestorePlan) => {
    if (!onRestore) return;
    setRestoring(key);
    try {
      await onRestore(key, plan);
    } finally {
      setRestoring(null);
    }
  };

  const stepKey = (step: MemorySummaryStepView) => {
    if (step.kind === "reset") return "reset";
    if (step.kind === "seed") return step.origin === "user" ? "seedUser" : "seedExisting";
    if (step.origin === "user") return "edit";
    if (step.kind === "chapter" && step.level >= 2) return "arc";
    return step.kind;
  };

  const blockedText = (cycle: MemoryCycleView) => {
    const later = cycles.find((entry) => entry.run_id === cycle.blocked_by);
    return later ? t(companion ? "companion.activity.blockedBy" : "memory.activity.blockedBy", { window: windowText(later) }) : t(companion ? "companion.activity.blocked" : "memory.activity.blocked");
  };

  return (
    <div className="space-y-4">
      <Accordion>
        {cycles.map((cycle) => {
          const failed = cycle.status === "failed" || cycle.status === "interrupted";
          const live = cycle.status === "queued" || cycle.status === "processing";
          return (
            <AccordionItem
              key={cycle.run_id}
              value={cycle.run_id}
              title={
                <span className="flex flex-wrap items-center gap-2">
                  {windowText(cycle)}
                  {cycle.reverted && <Badge>{t("memory.activity.badgeUndone")}</Badge>}
                  {cycle.status === "failed" && <Badge tone="danger">{t("memory.activity.badgeFailed")}</Badge>}
                  {cycle.status === "interrupted" && <Badge tone="warning">{t("memory.activity.badgeInterrupted")}</Badge>}
                  {cycle.status === "cancelled" && <Badge>{t("memory.activity.badgeStopped")}</Badge>}
                  {live && <Badge tone="info">{t("memory.activity.badgeRunning")}</Badge>}
                </span>
              }
              description={`${when.format(cycle.started_at)} - ${t("memory.activity.model", { model: cycle.provider_label ? `${cycle.provider_label} - ${cycle.model_name}` : cycle.model_name })}`}
            >
              <div className="space-y-3 pb-1">
                {failed ? (
                  <Text variant="secondary">{cycle.failure ? t(`memory.failure.${cycle.failure}`) : t("memory.activity.noDetails")}</Text>
                ) : live ? (
                  <Text variant="secondary">{t("memory.activity.running")}</Text>
                ) : cycle.status === "cancelled" ? (
                  <Text variant="secondary">{t("memory.activity.stopped")}</Text>
                ) : null}
                {!failed && !live && cycle.summary_steps.length === 0 && cycle.summary && <Text variant="secondary">{cycle.summary}</Text>}
                {!failed && !live && cycle.summary_steps.length > 0 && (
                  <div className="space-y-1.5">
                    <Text variant="hint">{t("memory.activity.steps.title")}</Text>
                    <ul className="space-y-2" aria-label={t("memory.activity.steps.title")}>
                      {cycle.summary_steps.map((step, index) => {
                        const key = stepKey(step);
                        return (
                          <li key={index} className="flex gap-2 text-sm">
                            <span className={cn("w-24 shrink-0 text-fg-3", (key === "chapter" || key === "arc") && "text-accent")}>{t(`memory.activity.steps.${key}.label`)}</span>
                            <span className="min-w-0 space-y-0.5">
                              <span className="block text-fg-3">{t(`memory.activity.steps.${key}.body`, { count: step.merged, from: step.message_start, to: step.message_end })}</span>
                              {step.kind !== "reset" && <span className="block whitespace-pre-wrap text-fg-2">{step.text}</span>}
                            </span>
                          </li>
                        );
                      })}
                    </ul>
                  </div>
                )}
                {cycle.actions.length > 0 && (
                  <ul className="space-y-1.5">
                    {cycle.actions.map((action, index) => {
                      const key = `restore:${cycle.run_id}:${index}`;
                      const plan = onRestore && items && !live ? restorePlan(action, items) : null;
                      return (
                      <li key={index} className="flex gap-2 text-sm">
                        <span className={cn("w-24 shrink-0 text-fg-3", action.kind === "created" && "text-accent")}>{t(`memory.activity.actions.${action.kind}`)}</span>
                        <span className="min-w-0 space-y-0.5">
                          {action.duplicate?.existing_text && action.proposed_text ? (
                            <span className="block text-fg-2">{t("memory.activity.duplicate.description", { proposed: action.proposed_text, existing: action.duplicate.existing_text })}</span>
                          ) : (action.text ?? action.proposed_text) && <span className="block text-fg-2">{action.text ?? action.proposed_text}</span>}
                          {action.skip_reason && <span className="block text-fg-3">{t(`memory.activity.skipReason.${action.skip_reason}`)}</span>}
                          {action.duplicate && (
                            <span className="block text-fg-3">
                              {!action.proposed_text || !action.duplicate.existing_text
                                ? action.duplicate.existing_text
                                  ? t("memory.activity.duplicate.matches", { text: action.duplicate.existing_text })
                                  : t("memory.activity.duplicate.missing")
                                : null}
                              {action.duplicate.similarity_basis_points !== null && action.duplicate.threshold_basis_points !== null
                                ? ` ${t("memory.activity.duplicate.similarity", {
                                    similarity: Math.round(action.duplicate.similarity_basis_points / 100),
                                    threshold: Math.round(action.duplicate.threshold_basis_points / 100),
                                  })}`
                                : ` ${t(`memory.activity.duplicate.${action.duplicate.kind}`)}`}
                            </span>
                          )}
                          {plan && (
                            <span className="block pt-1">
                              <Button
                                size="sm"
                                variant="tonal"
                                loading={restoring === key}
                                disabled={restoring !== null}
                                leading={plan.label === "addBack" ? <RotateCcw size={icon.sm} /> : <Plus size={icon.sm} />}
                                onClick={() => void restore(key, plan)}
                              >
                                {t(`memory.activity.restore.${plan.label}`)}
                              </Button>
                            </span>
                          )}
                        </span>
                      </li>
                      );
                    })}
                  </ul>
                )}
                {!cycle.reverted && cycle.revertable && (
                  <Button size="sm" variant="secondary" loading={reverting === cycle.run_id} disabled={reverting !== null} leading={<Undo2 size={icon.sm} />} onClick={() => void askRevert(cycle)}>
                    {t(companion ? "companion.activity.undo" : "memory.activity.undo")}
                  </Button>
                )}
                {!cycle.reverted && !cycle.revertable && cycle.blocked_by !== null && <Text variant="hint">{cycle.status === "failed" ? `${t("memory.activity.failedNote")} ` : ""}{blockedText(cycle)}</Text>}
              </div>
            </AccordionItem>
          );
        })}
      </Accordion>
      {error ? <FailureState error={error} onRetry={onRetry} size="sm" /> : hasMore && (
        <div className="flex justify-center">
          <Button variant="ghost" loading={loadingMore} onClick={onLoadMore}>
            {t("memory.activity.loadMore")}
          </Button>
        </div>
      )}
    </div>
  );
}
