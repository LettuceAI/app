import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Avatar, Button, EmptyState, ListGroup, ListChoiceRow, SearchField, Sheet } from "@lettuceai/crisp";
import { RowsSkeleton } from "@/shared/ui/skeletons";
import type { ApiClient } from "@/api/client";
import type { CreatorKind } from "@/api/generated/bindings";
import { FailureState } from "@/shared/ui/FailureState";
import { useLibraryRows, type LibraryRow } from "./use-library-rows";

export interface PickedReference {
  kind: CreatorKind;
  id: string;
  name: string;
}

/** Characters or personas to attach to the next message, any number of them. */
export function ReferenceSheet({ api, kind, value, onChange, onClose }: {
  api: ApiClient;
  kind: CreatorKind | null;
  value: readonly PickedReference[];
  onChange: (references: PickedReference[]) => void;
  onClose: () => void;
}) {
  const { t } = useTranslation("creator");
  const [query, setQuery] = useState("");
  const rows = useLibraryRows(api, kind, query);
  const items = rows.data?.pages.flatMap((page) => page.items) ?? [];
  const picked = (id: string) => value.some((entry) => entry.kind === kind && entry.id === id);
  const toggle = (row: LibraryRow) => {
    if (!kind) return;
    onChange(picked(row.id) ? value.filter((entry) => !(entry.kind === kind && entry.id === row.id)) : [...value, { kind, id: row.id, name: row.name }]);
  };
  return (
    <Sheet
      open={kind !== null}
      onClose={onClose}
      size="sm"
      title={t(kind === "persona" ? "references.personaTitle" : "references.characterTitle")}
      description={t("references.description")}
      footer={<Button variant="primary" className="w-full" onClick={onClose}>{t("references.done")}</Button>}
    >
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
              <ListChoiceRow
                key={row.id}
                indicator="checkbox"
                selected={picked(row.id)}
                icon={<Avatar className="h-full w-full rounded-lg border-0" src={row.avatar} name={row.name || "?"} size="sm" />}
                title={row.name}
                description={row.detail ? <span className="line-clamp-2">{row.detail}</span> : undefined}
                onClick={() => toggle(row)}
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
