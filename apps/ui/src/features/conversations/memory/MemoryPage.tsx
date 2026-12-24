import { useMemo, useState } from "react";
import { useInfiniteQuery, useQuery, useQueryClient } from "@tanstack/react-query";
import { useCanGoBack, useNavigate, useParams, useRouteContext, useRouter, useSearch } from "@tanstack/react-router";
import { Brain, Plus, Search } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Avatar, Button, Chip, EmptyState, FilterBar, icon, ListGroup, Page, SearchField, Tab, TabList, Tabs, Text, toast, useCompactLayout } from "@lettuceai/crisp";
import { RowsSkeleton } from "@/shared/ui/skeletons";
import { isApiFailure } from "@/api/client";
import type { MemoryCycleView, MemoryItemView, MemoryView, TimelineMessage } from "@/api/generated/bindings";
import { queryKeys } from "@/api/query-keys";
import { useClosingValue } from "@/shared/hooks/useClosingValue";
import { FailureState } from "@/shared/ui/FailureState";
import { characterParticipant } from "../data/messages";
import { memoryCyclesQuery, memoryPerspectiveQuery, memoryQuery, pinnedMessagesQuery, settingsQuery, timelineQuery } from "../data/queries";
import { groupCompanionStateQuery } from "../companion/queries";
import { ActivityTab } from "./ActivityTab";
import { useMemoryError } from "./errors";
import { MemoryRow, MemorySheet, type MemoryDraft } from "./MemoryItems";
import { createOperationIds } from "./operation-ids";
import { PinnedTab } from "./PinnedTab";
import { StatusCard } from "./StatusCard";
import { SummaryCard, SummarySheet } from "./SummaryParts";
import { SummaryPartsPanel } from "./SummaryPartsPanel";
import { useMemoryWrite } from "./use-memory-write";
import { restoreCycleAction, type RestorePlan } from "./cycle-restore";
import { saveMemoryDraft } from "./save-memory";

type Tab = "memories" | "activity" | "pinned" | "summary";
type SheetTarget = { kind: "edit"; item: MemoryItemView } | { kind: "add" };

export function MemoryPage() {
  const { conversationId } = useParams({ strict: false });
  return conversationId ? <MemoryScreen key={conversationId} conversationId={conversationId} /> : null;
}

function MemoryScreen({ conversationId }: { conversationId: string }) {
  const { t } = useTranslation("conversations");
  const api = useRouteContext({ from: "__root__", select: (context) => context.api });
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const router = useRouter();
  const canGoBack = useCanGoBack();
  const phone = useCompactLayout();
  const errorText = useMemoryError();
  const [pinIds] = useState(createOperationIds);
  const [tab, setTab] = useState<Tab>("memories");
  const [target, setTarget] = useState<SheetTarget | null>(null);
  const [saving, setSaving] = useState(false);
  const [summaryOpen, setSummaryOpen] = useState(false);
  const [summarySession, setSummarySession] = useState(0);
  const [summaryAsText, setSummaryAsText] = useState(false);
  const [unpinning, setUnpinning] = useState<string | null>(null);
  const { shown, session } = useClosingValue(target);

  const settings = useQuery(settingsQuery(api, conversationId));
  const mode = settings.data?.memory.mode;
  const on = mode !== undefined && mode !== "disabled";
  const dynamic = mode === "dynamic";
  const memory = useQuery({ ...memoryQuery(api, conversationId), enabled: on });
  const { scope } = useSearch({ from: "/chat/$conversationId/memory" });
  const companionGroup = settings.data?.kind === "group" && settings.data.companion_mode?.value === true;
  const groupState = useQuery({ ...groupCompanionStateQuery(api, conversationId), enabled: companionGroup });
  const members = groupState.data?.members ?? [];
  const scoped = companionGroup && scope !== undefined && scope !== "shared";
  const member = scoped ? (members.find((entry) => entry.character_id === scope) ?? null) : null;
  const memberId = member?.character_id ?? null;
  const perspective = useQuery({ ...memoryPerspectiveQuery(api, conversationId, memberId), enabled: on && memberId !== null });
  const current = member === null ? memory : perspective;
  const write = useMemoryWrite(api, conversationId, memberId);
  const cycles = useInfiniteQuery({ ...memoryCyclesQuery(api, conversationId), enabled: dynamic });
  const pinned = useInfiniteQuery({ ...pinnedMessagesQuery(api, conversationId), enabled: on });
  const timeline = useInfiniteQuery({ ...timelineQuery(api, conversationId), enabled: on });

  const view = timeline.data?.pages[0]?.view ?? undefined;
  const participants = view?.participants ?? [];
  const chatName = view?.kind === "group" ? view.title : (characterParticipant(view)?.name ?? view?.title);
  const cycleItems = useMemo(() => cycles.data?.pages.flatMap((page) => page.items) ?? [], [cycles.data]);
  const pinnedItems = useMemo(() => pinned.data?.pages.flatMap((page) => page.items) ?? [], [pinned.data]);

  const back = () => {
    if (canGoBack) router.history.back();
    else void navigate({ to: "/chat/$conversationId", params: { conversationId } });
  };

  const saveMemory = async (item: MemoryItemView | null, draft: MemoryDraft) => {
    setSaving(true);
    try {
      const ok = await saveMemoryDraft(api, conversationId, write, item, draft, session, memberId);
      if (ok) toast.success(t(item === null ? "memory.sheet.added" : "memory.sheet.saved"));
      if (ok) setTarget(null);
    } finally {
      setSaving(false);
    }
  };

  const deleteMemory = async (item: MemoryItemView) => {
    setSaving(true);
    try {
      const ok = await write(`delete:${session}:${item.id}`, (current, operationId) =>
        api.call("memoryDelete", { conversation_id: conversationId, ...(memberId === null ? {} : { perspective_character_id: memberId }), memory_id: item.id, expected_revision: current.revision, client_operation_id: operationId }),
      );
      if (ok) {
        toast.success(t("memory.sheet.deleted"));
        setTarget(null);
      }
    } finally {
      setSaving(false);
    }
  };

  const saveSummary = async (text: string | null, close = true) => {
    setSaving(true);
    try {
      const ok = await write(`summary:${summarySession}:${text ?? ""}`, (current, operationId) =>
        api.call("memorySummaryUpdate", {
          conversation_id: conversationId,
          summary: text === null ? { type: "clear" } : { type: "set", text },
          expected_revision: current.revision,
          client_operation_id: operationId,
        }),
      );
      if (ok) {
        toast.success(text === null ? t("memory.summary.cleared") : t("memory.summary.saved"));
        if (close) setSummaryOpen(false);
      }
    } finally {
      setSaving(false);
    }
  };

  const revert = async (cycle: MemoryCycleView) => {
    const ok = await write(`revert:${cycle.run_id}`, (current, operationId) =>
      api.call("memoryCycleRevert", { conversation_id: conversationId, run_id: cycle.run_id, expected_revision: current.revision, client_operation_id: operationId }),
    );
    if (ok) toast.success(t("memory.activity.undone"));
    return ok;
  };

  const restore = async (key: string, plan: RestorePlan) => {
    const ok = await restoreCycleAction(api, conversationId, write, key, plan);
    if (ok) toast.success(t(plan.label === "addBack" ? "memory.activity.restore.addedBack" : "memory.activity.restore.added"));
    return ok;
  };

  const unpin = async (message: TimelineMessage) => {
    setUnpinning(message.id);
    try {
      const current = await queryClient.fetchQuery({ ...settingsQuery(api, conversationId), staleTime: 0 });
      await api.call("messagePin", {
        conversation_id: conversationId,
        message_id: message.id,
        expected_revision: current.revision,
        pinned: false,
        client_operation_id: pinIds.idFor(message.id),
      });
      pinIds.settle(message.id);
      toast.success(t("memory.pinnedTab.unpinned"));
      await queryClient.invalidateQueries({ queryKey: queryKeys.conversations.detail(conversationId) });
    } catch (error) {
      if (isApiFailure(error) && error.code === "conflict") pinIds.settle(message.id);
      toast.error(errorText(error));
    } finally {
      setUnpinning(null);
    }
  };

  const openMessage = (message: TimelineMessage) => {
    void navigate({ to: "/chat/$conversationId", params: { conversationId }, search: { message: message.id } });
  };
  const openChatSettings = () => {
    void navigate({ to: "/chat/$conversationId", params: { conversationId }, search: { panel: "settings" }, state: { panelPushed: true } });
  };
  const pickScope = (next: string) => {
    setTarget(null);
    void navigate({ to: "/chat/$conversationId/memory", params: { conversationId }, search: { scope: next }, resetScroll: false, replace: true });
  };
  const openSummary = (asText = false) => {
    setSummaryAsText(asText);
    setSummarySession((current) => current + 1);
    setSummaryOpen(true);
  };

  const data: MemoryView | undefined = current.data;
  const chapterParts = member === null && dynamic ? (data?.summary_parts ?? null) : null;
  const tabs: readonly Tab[] = member === null && dynamic ? ["memories", "activity", "pinned", ...(chapterParts ? (["summary"] as const) : [])] : ["memories", "pinned"];
  const active = tabs.includes(tab) ? tab : "memories";
  const complete = (query: { isSuccess: boolean; hasNextPage: boolean }, count: number) => (query.isSuccess && !query.hasNextPage ? count : undefined);
  const counts: Record<Tab, number | undefined> = {
    memories: data?.items.length,
    activity: complete(cycles, cycleItems.length),
    pinned: member === null ? complete(pinned, pinnedItems.length) : data?.items.filter((entry) => entry.pinned).length,
    summary: chapterParts?.parts.length,
  };
  const tabLabel: Record<Tab, string> = { memories: t("memory.tabs.memories"), activity: t("memory.tabs.activity"), pinned: t("memory.tabs.pinned"), summary: t("memory.tabs.summary") };

  let body;
  if (settings.isPending) body = <RowsSkeleton rows={5} icon={false} className="px-4 pt-4 @xl:px-6" />;
  else if (settings.isError) body = <FailureState error={settings.error} onRetry={() => void settings.refetch()} />;
  else if (!on) {
    body = (
      <EmptyState
        icon={<Brain size={icon.xl} />}
        title={t("memory.off.title")}
        description={t("memory.off.description")}
        action={<Button onClick={openChatSettings}>{t("memory.off.action")}</Button>}
      />
    );
  } else if (scoped && groupState.isPending) body = <RowsSkeleton rows={5} icon={false} className="px-4 pt-4 @xl:px-6" />;
  else if (current.isPending) body = <RowsSkeleton rows={5} icon={false} className="px-4 pt-4 @xl:px-6" />;
  else if (current.isError) body = <FailureState error={current.error} onRetry={() => void current.refetch()} />;
  else if (data && member !== null) {
    body = (
      <div className="@container px-4 pb-10 pt-4 @xl:px-6">
        <MemoriesTab
          key={`${member.character_id}:${active}`}
          items={active === "pinned" ? data.items.filter((entry) => entry.pinned) : data.items}
          dynamic={dynamic}
          perspective={member.display_name}
          onOpen={(item) => setTarget({ kind: "edit", item })}
          onAdd={() => setTarget({ kind: "add" })}
        />
      </div>
    );
  } else if (data) {
    const main =
      active === "memories" ? (
        <MemoriesTab items={data.items} dynamic={dynamic} onOpen={(item) => setTarget({ kind: "edit", item })} onAdd={() => setTarget({ kind: "add" })} />
      ) : active === "summary" && chapterParts ? (
        <SummaryPartsPanel
          view={chapterParts}
          conversationId={conversationId}
          busy={saving}
          onSave={(text) => void saveSummary(text, false)}
          onClear={() => void saveSummary(null, false)}
          onWriteText={() => openSummary(true)}
        />
      ) : active === "activity" ? (
        <ActivityTab
          cycles={cycleItems}
          hasMore={cycles.hasNextPage}
          loadingMore={cycles.isFetchingNextPage}
          loading={cycles.isPending}
          error={cycles.error}
          onRetry={() => void (cycles.isFetchNextPageError ? cycles.fetchNextPage() : cycles.refetch())}
          onLoadMore={() => void cycles.fetchNextPage()}
          onRevert={revert}
          items={data.items}
          onRestore={restore}
          companionGroup={companionGroup}
        />
      ) : pinned.isError ? (
        <FailureState error={pinned.error} onRetry={() => void pinned.refetch()} />
      ) : pinned.isPending ? (
        <RowsSkeleton rows={5} icon={false} className="px-4 pt-4 @xl:px-6" />
      ) : (
        <PinnedTab
          messages={pinnedItems}
          participants={participants}
          hasMore={pinned.hasNextPage}
          loadingMore={pinned.isFetchingNextPage}
          unpinning={unpinning}
          onLoadMore={() => void pinned.fetchNextPage()}
          onOpen={openMessage}
          onUnpin={(message) => void unpin(message)}
        />
      );
    body = (
      <div className="@container px-4 pb-10 pt-4 @xl:px-6">
        <div className="grid grid-cols-1 gap-6 @4xl:grid-cols-[minmax(0,1fr)_21rem]">
          <aside className="order-1 space-y-4 @4xl:sticky @4xl:top-[calc(var(--page-bar-height)+1rem)] @4xl:order-2 @4xl:self-start">
            {dynamic && <StatusCard api={api} conversationId={conversationId} status={data.status} />}
            {active !== "summary" && <SummaryCard summary={data.summary} parts={chapterParts} onOpen={() => (chapterParts ? setTab("summary") : openSummary())} />}
          </aside>
          <div className="order-2 min-w-0 @4xl:order-1">{main}</div>
        </div>
      </div>
    );
  }

  return (
    <>
      <Page
        title={t("memory.title")}
        {...(chatName && !phone ? { meta: chatName } : {})}
        onBack={back}
        backLabel={t("memory.back")}
        padding="none"
        {...(on && memory.data
          ? {
              filters: (
                <div className="space-y-2">
                  {companionGroup && members.length > 0 && (
                    <FilterBar
                      aria-label={t("companion.group.members")}
                      value={member?.character_id ?? "shared"}
                      onChange={pickScope}
                      options={[
                        { value: "shared", label: t("memory.perspective.shared") },
                        ...members.map((entry) => ({ value: entry.character_id, label: entry.display_name, icon: <Avatar src={participants.find((participant) => participant.character_id === entry.character_id)?.avatar?.url ?? null} name={entry.display_name} size="xs" /> })),
                      ]}
                    />
                  )}
                  <Tabs value={active} onChange={setTab}>
                    <TabList>
                      {tabs.map((id) => (
                        <Tab key={id} value={id} {...(counts[id] === undefined ? {} : { count: counts[id] })}>
                          {tabLabel[id]}
                        </Tab>
                      ))}
                    </TabList>
                  </Tabs>
                </div>
              ),
            }
          : {})}
      >
        {body}
      </Page>
      {data && shown !== null && (
        <MemorySheet
          key={session}
          open={target !== null}
          item={shown.kind === "edit" ? shown.item : null}
          categories={(memory.data ?? data).allowed_categories}
          busy={saving}
          onClose={() => setTarget(null)}
          onSave={(draft) => void saveMemory(shown.kind === "edit" ? shown.item : null, draft)}
          onDelete={() => {
            if (shown.kind === "edit") void deleteMemory(shown.item);
          }}
        />
      )}
      {memory.data && (
        <SummarySheet
          key={summarySession}
          open={summaryOpen}
          text={memory.data.summary?.text ?? ""}
          parts={memory.data.summary_parts}
          conversationId={conversationId}
          textOnly={summaryAsText}
          dynamic={dynamic}
          busy={saving}
          onClose={() => setSummaryOpen(false)}
          onSave={(text, close) => void saveSummary(text, close)}
          onClear={() => void saveSummary(null)}
        />
      )}
    </>
  );
}

export function MemoriesTab({ items, dynamic, onOpen, onAdd, companion = false, perspective }: { items: readonly MemoryItemView[]; dynamic: boolean; onOpen: (item: MemoryItemView) => void; onAdd: () => void; companion?: boolean; perspective?: string }) {
  const { t } = useTranslation("conversations");
  const [query, setQuery] = useState("");
  const [picked, setPicked] = useState<MemoryItemView["category"]>(null);
  const categories = useMemo(() => [...new Set(items.flatMap((item) => (item.category ? [item.category] : [])))], [items]);
  const category = picked !== null && categories.includes(picked) ? picked : null;
  const needle = query.trim().toLowerCase();
  const shown = items.filter((item) => (category === null || item.category === category) && item.text.toLowerCase().includes(needle));
  const byModel = items.filter((item) => item.origin === "model").length;
  const byUser = items.filter((item) => item.origin === "user").length;
  const imported = items.length - byModel - byUser;
  const origins = [
    ...(byModel > 0 ? [t("memory.list.byModel", { count: byModel })] : []),
    ...(byUser > 0 ? [t("memory.list.byUser", { count: byUser })] : []),
    ...(imported > 0 ? [t("memory.list.imported", { count: imported })] : []),
  ].join(", ");
  const total = t("memory.list.total", { count: items.length });
  const label = companion ? t(needle || category !== null ? "companion.memories.found" : "companion.memories.total", { count: shown.length }) : needle || category !== null ? t("memory.list.found", { count: shown.length }) : origins ? t("memory.list.summary", { total, origins }) : total;

  return (
    <div className="space-y-4">
      {perspective !== undefined && <Text variant="hint">{t("memory.perspective.hint", { name: perspective })}</Text>}
      <div className="flex items-center gap-2">
        <div className="min-w-0 flex-1">
          <SearchField value={query} onChange={setQuery} placeholder={t("memory.search")} aria-label={t("memory.search")} />
        </div>
        <Button variant="tonal" leading={<Plus size={icon.sm} />} onClick={onAdd}>
          {t("memory.add")}
        </Button>
      </div>
      {categories.length > 0 && (
        <div className={`-mx-4 flex gap-2 overflow-x-auto px-4 pb-1 [scrollbar-width:none] @xl:-mx-6 @xl:px-6 @4xl:mx-0 @4xl:px-0 ${companion ? "@4xl:flex-wrap" : ""}`}>
          <Chip className="shrink-0 whitespace-nowrap" selected={category === null} onClick={() => setPicked(null)}>
            {t("memory.all")}
          </Chip>
          {categories.map((id) => (
            <Chip key={id} className="shrink-0 whitespace-nowrap" selected={category === id} onClick={() => setPicked(category === id ? null : id)}>
              {t(`memory.categories.${id}`)}
            </Chip>
          ))}
        </div>
      )}
      {shown.length === 0 ? (
        items.length === 0 ? (
          <EmptyState
            icon={<Brain size={icon.xl} />}
            title={perspective !== undefined ? t("memory.perspective.emptyTitle") : t(companion ? "companion.memories.emptyTitle" : "memory.empty.title")}
            description={perspective !== undefined ? t("memory.perspective.emptyBody", { name: perspective }) : companion ? t("companion.memories.emptyBody") : dynamic ? t("memory.empty.dynamic") : t("memory.empty.manual")}
            action={
              <Button leading={<Plus size={icon.sm} />} onClick={onAdd}>
                {t("memory.empty.action")}
              </Button>
            }
          />
        ) : (
          <EmptyState
            icon={<Search size={icon.xl} />}
            title={needle ? t(companion ? "companion.memories.noMatch" : "memory.empty.noMatch", { query: query.trim() }) : t("memory.empty.noCategory")}
            {...(needle ? { description: t(companion ? "companion.memories.noMatchBody" : "memory.empty.noMatchBody") } : {})}
          />
        )
      ) : (
        <ListGroup label={label}>
          {shown.map((item) => (
            <MemoryRow key={item.id} companion={companion} item={item} onOpen={() => onOpen(item)} />
          ))}
        </ListGroup>
      )}
    </div>
  );
}
