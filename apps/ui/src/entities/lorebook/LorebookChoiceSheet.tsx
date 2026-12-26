import { useState, type ReactNode } from "react";
import { useQuery } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { BookOpen, Pencil } from "lucide-react";
import { useTranslation } from "react-i18next";
import {
  Button,
  Checkbox,
  EmptyState,
  icon,
  IconButton,
  ListGroup,
  ListRow,
  SearchField,
  Sheet,
} from "@lettuceai/crisp";
import { RowsSkeleton } from "@/shared/ui/skeletons";
import type { ApiClient } from "@/api/client";
import { FailureState } from "@/shared/ui/FailureState";
import { lorebooksQuery } from "./queries";

const SEARCH_FROM = 7;

/** Any number of lorebooks, attached in the order they were picked. `notes` adds a line under a row, keyed by lorebook id. */
export function LorebookChoiceSheet({
  api,
  open,
  value,
  busy = false,
  header,
  notes,
  onChange,
  onClose,
}: {
  api: ApiClient;
  open: boolean;
  value: string[];
  busy?: boolean;
  header?: ReactNode;
  notes?: Record<string, ReactNode>;
  onChange: (ids: string[]) => void;
  onClose: () => void;
}) {
  const { t } = useTranslation("common");
  const books = useQuery(lorebooksQuery(api));
  const navigate = useNavigate();
  const [query, setQuery] = useState("");
  const edit = (lorebookId: string, name: string) => {
    setQuery("");
    onClose();
    void navigate({
      to: "/library/lorebooks/$lorebookId",
      params: { lorebookId },
      state: { entityName: name },
    });
  };
  const toggle = (id: string, on: boolean) =>
    onChange(on ? [...value, id] : value.filter((entry) => entry !== id));
  const close = () => {
    setQuery("");
    onClose();
  };
  const needle = query.trim().toLocaleLowerCase();
  const shown = books.data?.filter((book) => book.name.toLocaleLowerCase().includes(needle)) ?? [];
  const selected = books.data?.filter((book) => value.includes(book.id)).length ?? 0;
  return (
    <Sheet
      open={open}
      onClose={close}
      dismissible={!busy}
      size="sm"
      title={t("lorebookPicker.title")}
      description={selected > 0 ? t("lorebookPicker.selected", { count: selected }) : undefined}
      footer={
        <Button
          variant="primary"
          className="w-full"
          disabled={busy}
          onClick={close}
        >
          {t("lorebookPicker.done")}
        </Button>
      }
    >
      <div className="space-y-4 pb-1">
        {header}
        {books.isPending ? (
          <RowsSkeleton />
        ) : books.isError ? (
          <FailureState
            error={books.error}
            onRetry={() => void books.refetch()}
          />
        ) : books.data.length === 0 ? (
          <EmptyState
            size="sm"
            icon={<BookOpen size={icon.xl} />}
            title={t("lorebookPicker.empty")}
            description={t("lorebookPicker.emptyBody")}
          />
        ) : (
          <>
            {books.data.length >= SEARCH_FROM && (
              <SearchField
                size="sm"
                value={query}
                placeholder={t("lorebookPicker.search")}
                onChange={setQuery}
              />
            )}
            {shown.length === 0 ? (
              <p className="px-1 py-6 text-center text-sm text-fg-3">
                {t("lorebookPicker.noMatches")}
              </p>
            ) : (
              <ListGroup>
                {shown.map((book) => {
                  const checked = value.includes(book.id);
                  return (
                    <ListRow
                      key={book.id}
                      icon={<BookOpen size={icon.lg} />}
                      tone={checked ? "accent" : "neutral"}
                      title={book.name}
                      description={notes?.[book.id]}
                      className={
                        busy
                          ? undefined
                          : "cursor-pointer transition-colors motion-instant hover:bg-fill-2"
                      }
                      onClick={busy ? undefined : () => toggle(book.id, !checked)}
                      trailing={
                        <span
                          className="flex items-center gap-1"
                          onClick={(event) => event.stopPropagation()}
                        >
                          <IconButton
                            label={t("lorebookPicker.edit", { name: book.name })}
                            variant="ghost"
                            disabled={busy}
                            onClick={() => edit(book.id, book.name)}
                          >
                            <Pencil size={icon.md} />
                          </IconButton>
                          <Checkbox
                            checked={checked}
                            disabled={busy}
                            onChange={(on) => toggle(book.id, on)}
                            aria-label={book.name}
                          />
                        </span>
                      }
                    />
                  );
                })}
              </ListGroup>
            )}
          </>
        )}
      </div>
    </Sheet>
  );
}
