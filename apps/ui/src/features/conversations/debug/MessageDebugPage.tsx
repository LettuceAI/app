import { useState } from "react";
import { useInfiniteQuery, useQuery } from "@tanstack/react-query";
import { useCanGoBack, useNavigate, useParams, useRouter } from "@tanstack/react-router";
import { useTranslation } from "react-i18next";
import { Unplug } from "lucide-react";
import { CopyButton, CrispStringsProvider, EmptyState, icon, Tab, TabList, Tabs } from "@lettuceai/crisp";
import { isApiFailure } from "@/api/client";
import { useApi } from "@/api/use-api";
import { FailureState } from "@/shared/ui/FailureState";
import { RowsSkeleton } from "@/shared/ui/skeletons";
import { candidatesQuery, metricsQuery, promptSnapshotQuery, providerExchangesQuery, timelineQuery, usageQuery, windowQuery } from "../data/queries";
import { DebugDetails } from "./DebugDetails";
import { DebugMessages } from "./DebugMessages";
import { DebugRaw, type RawSource } from "./DebugRaw";
import { exchangeSummary, toJson } from "./debug-model";

const TABS = ["messages", "details", "raw"] as const;
const notFound = (error: unknown) => isApiFailure(error) && error.code === "not_found";
type DebugTab = (typeof TABS)[number];

export function MessageDebugPage() {
  const { conversationId, messageId } = useParams({ strict: false });
  return conversationId && messageId ? <DebugScreen key={messageId} conversationId={conversationId} messageId={messageId} /> : null;
}

function DebugScreen({ conversationId, messageId }: { conversationId: string; messageId: string }) {
  const { t, i18n } = useTranslation("message-debug");
  const { t: chat } = useTranslation("conversations");
  const api = useApi();
  const navigate = useNavigate();
  const router = useRouter();
  const canGoBack = useCanGoBack();
  const [tab, setTab] = useState<DebugTab>("messages");
  const snapshot = useQuery(promptSnapshotQuery(api, conversationId, messageId));
  const calls = useQuery(providerExchangesQuery(api, conversationId, messageId));
  const around = useQuery(windowQuery(api, conversationId, messageId));
  const message = around.data?.items.find((item) => item.id === messageId) ?? null;
  const versions = useQuery({
    ...candidatesQuery(api, conversationId, messageId, message?.candidate_count ?? 0),
    enabled: message !== null && message.candidate_count > 1,
  });
  const timeline = useInfiniteQuery(timelineQuery(api, conversationId));
  const usage = useQuery(usageQuery(api, conversationId, messageId));
  const metrics = useQuery(metricsQuery(api, conversationId, messageId));

  const back = () => {
    if (canGoBack) router.history.back();
    else void navigate({ to: "/chat/$conversationId", params: { conversationId }, search: { message: messageId } });
  };

  const view = timeline.data?.pages[0]?.view;
  const conversation = view ? { ...view, messages: undefined } : null;
  const exchanges = calls.data?.exchanges ?? [];
  const parts = [
    { id: "request", value: snapshot.data },
    { id: "apiCalls", value: exchanges.length > 0 ? exchanges : null },
    { id: "message", value: message },
    { id: "versions", value: versions.data },
    { id: "chat", value: conversation },
    { id: "usage", value: usage.data },
    { id: "metrics", value: metrics.data },
  ] as const;
  const available = parts.filter((part) => part.value !== null && part.value !== undefined);
  const everything = Object.fromEntries(available.map((part) => [part.id, part.value]));
  const apiSources: RawSource[] = exchanges.flatMap((exchange, index) => {
    const number = exchanges.length > 1 ? { number: index + 1 } : {};
    const note = (cut: boolean) => (cut ? `${exchangeSummary(exchange)} · ${t("cutShort")}` : exchangeSummary(exchange));
    return [
      { id: "apiRequest" as const, ...number, body: exchange.request_body, note: note(exchange.request_truncated) },
      { id: "apiResponse" as const, ...number, body: exchange.response_body, note: note(exchange.response_truncated) },
    ];
  });
  const noCalls: RawSource = {
    id: "apiResponse",
    empty: calls.isPending ? (
      <div className="p-4"><RowsSkeleton icon={false} /></div>
    ) : calls.isError && !notFound(calls.error) ? (
      <FailureState error={calls.error} onRetry={() => void calls.refetch()} />
    ) : (
      <EmptyState icon={<Unplug size={icon.xl} />} title={t("noResponse.title")} description={t("noResponse.description")} />
    ),
  };
  const sources: RawSource[] = [
    ...(snapshot.data ? [{ id: "request" as const, value: snapshot.data, note: t("requestNote") }] : []),
    ...available.flatMap((part) => (part.id === "request" || part.id === "apiCalls" ? [] : [{ id: part.id, value: part.value }])),
    ...(apiSources.length > 0 ? apiSources : [noCalls]),
    ...(available.length > 1 ? [{ id: "everything" as const, value: everything }] : []),
  ];

  const pending = snapshot.isPending || around.isPending;
  const missing = snapshot.isError && notFound(snapshot.error);
  const shared = {
    title: t("title"),
    backLabel: chat("header.back"),
    onBack: back,
    actions: <CopyButton size="sm" variant="ghost" value={available.length > 0 ? toJson(everything) : ""} disabled={available.length === 0}>{t("copyEverything")}</CopyButton>,
  };
  const tabs = (
    <Tabs value={tab} onChange={setTab}>
      <TabList aria-label={t("title")}>
        {TABS.map((id) => (
          <Tab key={id} value={id} {...(id === "messages" && snapshot.data ? { count: snapshot.data.messages.length } : {})}>
            {t(`tabs.${id}`)}
          </Tab>
        ))}
      </TabList>
    </Tabs>
  );
  const problem = pending ? (
    <RowsSkeleton icon={false} />
  ) : snapshot.isError && !missing ? (
    <FailureState error={snapshot.error} onRetry={() => void snapshot.refetch()} />
  ) : null;

  return (
    <CrispStringsProvider
      locale={i18n.language}
      strings={{ copyButtonCopy: t("copy"), copyButtonCopied: t("copied"), searchFieldClear: t("clearSearch") }}
    >
      {tab === "messages" ? (
        <DebugMessages page={shared} tabs={tabs} problem={problem} messages={snapshot.data?.messages ?? null} />
      ) : tab === "details" ? (
        <DebugDetails page={shared} tabs={tabs} problem={problem} snapshot={snapshot.data ?? null} message={message} messageId={messageId} usage={usage.data ?? null} />
      ) : (
        <DebugRaw page={shared} tabs={tabs} pending={pending} sources={sources} />
      )}
    </CrispStringsProvider>
  );
}
