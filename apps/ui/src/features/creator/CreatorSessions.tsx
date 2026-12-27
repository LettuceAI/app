import { useState } from "react";
import { useInfiniteQuery, useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { useTranslation } from "react-i18next";
import { ExternalLink, Play, Trash2, User, UserRound } from "lucide-react";
import { Button, confirm, EmptyState, icon, ListGroup, relativeTime, toast } from "@lettuceai/crisp";
import { isApiFailure, type ApiClient } from "@/api/client";
import type { CreatorSummary, CreatorView } from "@/api/generated/bindings";
import { ActionRow } from "@/shared/ui/ActionRow";
import { FailureState } from "@/shared/ui/FailureState";
import { RowsSkeleton } from "@/shared/ui/skeletons";
import { composeKey, creatorKeys, savedItemLink } from "./data";

/** Every creator session, unfinished ones apart from saved ones, with what can be done to each in its menu. */
export function CreatorSessions({ api }: { api: ApiClient }) {
  const { t, i18n } = useTranslation("creator");
  const { t: common } = useTranslation();
  const { t: library } = useTranslation("library");
  const navigate = useNavigate();
  const client = useQueryClient();
  const [busy, setBusy] = useState(false);
  const query = useInfiniteQuery({
    queryKey: creatorKeys.lists,
    initialPageParam: null as string | null,
    queryFn: ({ pageParam }) => api.call("creatorsList", { cursor: pageParam, limit: null }),
    getNextPageParam: (page) => page.next_cursor ?? undefined,
  });

  const revision = (work: CreatorView) => ({
    workflow_id: work.summary.id, expected_revision: work.revision, proposal_id: work.proposal.id, client_operation_id: crypto.randomUUID(),
  });
  const open = (row: CreatorSummary) => navigate({ to: "/creator/$workflowId", params: { workflowId: row.id } });
  const act = async (row: CreatorSummary, action: (work: CreatorView) => Promise<unknown>) => {
    setBusy(true);
    try {
      await action(await api.call("creatorGet", { workflow_id: row.id }));
    } catch (error) {
      toast.error(common(`errors.code.${isApiFailure(error) ? error.code : "internal"}`));
    } finally {
      setBusy(false);
    }
  };
  const resume = (row: CreatorSummary) => act(row, async (work) => {
    const current = work.summary.applied_id === null ? work : await api.call("creatorResume", revision(work));
    client.setQueryData(creatorKeys.detail(row.id), current);
    void client.invalidateQueries({ queryKey: creatorKeys.lists });
    await open(row);
  });
  const remove = (row: CreatorSummary) => act(row, async (work) => {
    if (work.active_job_id) {
      toast.error(common("errors.code.in_use"));
      return;
    }
    const confirmed = await confirm({
      title: t("deleteSession", { name: work.summary.name || t("untitled") }),
      message: t("deleteBody"),
      confirmLabel: t("delete"),
      cancelLabel: common("actions.cancel"),
      destructive: true,
    });
    if (!confirmed) return;
    await api.call("creatorDelete", { ...revision(work), latest_turn_id: work.latest_turn_id, applied_id: work.summary.applied_id });
    client.removeQueries({ queryKey: composeKey(row.id) });
    client.removeQueries({ queryKey: creatorKeys.detail(row.id) });
    client.removeQueries({ queryKey: ["creator", "attachments", row.id] });
    await client.invalidateQueries({ queryKey: creatorKeys.lists });
  });

  if (query.isPending) return <RowsSkeleton />;
  if (query.isError) return <FailureState error={query.error} onRetry={() => void query.refetch()} />;
  const rows = query.data.pages.flatMap((page) => page.items);
  if (rows.length === 0) return <EmptyState title={t("empty")} description={t("emptyBody")} />;
  const groups = [
    { label: t("inProgress"), items: rows.filter((row) => row.applied_id === null) },
    { label: t("saved"), items: rows.filter((row) => row.applied_id !== null) },
  ];
  return (
    <>
      {groups.map(({ label, items }) => items.length > 0 && (
        <ListGroup key={label} label={label}>
          {items.map((row) => {
            const name = row.name || t("untitled");
            return (
              <ActionRow
                key={row.id}
                icon={row.kind === "character" ? <User size={icon.lg} /> : <UserRound size={icon.lg} />}
                title={name}
                description={`${t(`kind.${row.kind}`)} · ${relativeTime(row.updated_at, undefined, i18n.language)}`}
                onClick={() => void open(row)}
                menuLabel={library("menu.more", { name })}
                actions={[
                  ...(row.applied_id === null ? [] : [
                    { label: t("resume"), icon: <Play size={icon.md} />, disabled: busy, onSelect: () => void resume(row) },
                    { label: t("openSaved"), icon: <ExternalLink size={icon.md} />, onSelect: () => void navigate(savedItemLink(row)) },
                  ]),
                  { label: t("delete"), icon: <Trash2 size={icon.md} />, danger: true, disabled: busy, onSelect: () => void remove(row) },
                ]}
              />
            );
          })}
        </ListGroup>
      ))}
      {query.hasNextPage && (
        <Button variant="ghost" block loading={query.isFetchingNextPage} onClick={() => void query.fetchNextPage()}>
          {t("loadMore")}
        </Button>
      )}
    </>
  );
}
