import { useQuery } from "@tanstack/react-query";
import { useParams, useRouteContext } from "@tanstack/react-router";
import { useTranslation } from "react-i18next";
import { object, useChatLook, type Detail } from "@/entities/preferences";
import { metricsQuery, usageQuery } from "../data/queries";
import { statsOf } from "../data/messages";

function useReplyNumbers(messageId: string, enabled: boolean) {
  const api = useRouteContext({ from: "__root__", select: (context) => context.api });
  const { conversationId } = useParams({ strict: false });
  const { i18n } = useTranslation("customization");
  const metric = useQuery({
    ...metricsQuery(api, conversationId ?? "", messageId),
    enabled: Boolean(conversationId) && enabled,
  });
  const usage = useQuery({
    ...usageQuery(api, conversationId ?? "", messageId),
    enabled: Boolean(conversationId) && enabled,
  });
  const stats = statsOf(metric.data?.summary, usage.data);
  if (!stats) return null;
  const format = new Intl.NumberFormat(i18n.language, { maximumFractionDigits: 1 });
  const summary = object(metric.data?.summary);
  const mtp = object(summary.mtpStats);
  const total =
    stats.promptTokens !== null && stats.completionTokens !== null
      ? stats.promptTokens + stats.completionTokens
      : (usage.data?.total_tokens ?? null);
  const number = (value: number | null | undefined) => (typeof value === "number" ? format.format(value) : null);
  return {
    model: stats.model,
    input: number(stats.promptTokens),
    output: number(stats.completionTokens),
    total: number(total),
    ttft: number(stats.firstTokenSeconds),
    tps: number(stats.tokensPerSecond),
    mtp: typeof mtp.draftAcceptance === "number" ? number(mtp.draftAcceptance * 100) : null,
  } satisfies Record<Detail, string | null>;
}

const metric = { input: "metricInput", output: "metricOutput", total: "metricTotal", ttft: "metricTtft", tps: "metricSpeed", mtp: "metricDraft" } as const;

export function ReplyDetails({ messageId }: { messageId: string }) {
  const look = useChatLook();
  const { t } = useTranslation("customization");
  const numbers = useReplyNumbers(messageId, look.details.length > 0);
  if (!numbers) return null;
  return (
    <>
      {look.details.flatMap((key) => {
        const value = numbers[key];
        return value === null ? [] : [<span key={key}>{key === "model" ? value : t(metric[key], { value })}</span>];
      })}
    </>
  );
}

const unit: Partial<Record<Detail, string>> = { ttft: " s", tps: " tok/s", mtp: "%" };

export function MenuInfo({ numbers }: { numbers: Partial<Record<Detail, string | null>> | null }) {
  const { t } = useTranslation("customization");
  const look = useChatLook();
  return (
    <dl className="space-y-1 px-2.5 py-2 text-xs">
      {look.messageMenuInfo.map((key) => {
        const value = numbers?.[key];
        return (
          <div key={key} className="flex items-baseline justify-between gap-6">
            <dt className="shrink-0 text-fg-3">{t(`details.${key}`)}</dt>
            <dd className="max-w-44 truncate tabular-nums text-fg-2">{value ? value + (unit[key] ?? "") : "–"}</dd>
          </div>
        );
      })}
    </dl>
  );
}

export function RecordedMenuInfo({ messageId }: { messageId: string }) {
  return <MenuInfo numbers={useReplyNumbers(messageId, true)} />;
}
