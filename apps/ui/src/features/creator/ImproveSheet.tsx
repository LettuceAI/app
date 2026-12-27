import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Avatar, Button, EmptyState, ListGroup, ListRowButton, SearchField, Sheet } from "@lettuceai/crisp";
import type { ApiClient } from "@/api/client";
import type { CreatorKind } from "@/api/generated/bindings";
import { FailureState } from "@/shared/ui/FailureState";
import { RowsSkeleton } from "@/shared/ui/skeletons";
import { useLibraryRows } from "./use-library-rows";

/** Picks the saved character or persona a new session works on. */
export function ImproveSheet({ api, open, kind, busy, onPick, onClose }: {
  api: ApiClient;
  open: boolean;
  kind: CreatorKind;
  busy: boolean;
  onPick: (id: string) => void;
  onClose: () => void;
}) {
  const { t } = useTranslation("creator");
  const [query, setQuery] = useState("");
  const rows = useLibraryRows(api, open ? kind : null, query);
  const items = rows.data?.pages.flatMap((page) => page.items) ?? [];
  return (
    <Sheet open={open} onClose={onClose} size="sm" title={t(`improve.${kind}`)} description={t("editWithAiBody")}>
      <div className="space-y-4 pb-1">
        <SearchField value={query} onChange={setQuery} placeholder={t("references.search")} aria-label={t("references.search")} />
        {rows.isPending ? (
          <RowsSkeleton />
        ) : rows.isError ? (
          <FailureState size="sm" error={rows.error} onRetry={() => void rows.refetch()} />
        ) : items.length === 0 ? (
          <EmptyState size="sm" title={t(kind === "persona" ? "references.noPersonas" : "references.noCharacters")} />
        ) : (
          <ListGroup>
            {items.map((row) => (
              <ListRowButton
                key={row.id}
                icon={<Avatar className="h-full w-full rounded-lg border-0" src={row.avatar} name={row.name || "?"} size="sm" />}
                title={row.name}
                description={row.detail ? <span className="line-clamp-2">{row.detail}</span> : undefined}
                disabled={busy}
                onClick={() => onPick(row.id)}
              />
            ))}
          </ListGroup>
        )}
        {rows.hasNextPage && (
          <Button variant="ghost" block loading={rows.isFetchingNextPage} onClick={() => void rows.fetchNextPage()}>
            {t("loadMore")}
          </Button>
        )}
      </div>
    </Sheet>
  );
}
