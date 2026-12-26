import { Fragment, useCallback, useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { useInfiniteQuery, useQuery } from "@tanstack/react-query";
import { useLocation, useNavigate, useParams, useRouter, useSearch } from "@tanstack/react-router";
import { useTranslation } from "react-i18next";
import { ChevronDown, ChevronRight, FileText, History, Library, Search } from "lucide-react";
import {
  AppBar,
  Avatar,
  Button,
  cn,
  confirm,
  EmptyState,
  icon,
  Input,
  ListChoiceGroup,
  ListChoiceRow,
  ListGroup,
  ListRowButton,
  Menu,
  MenuContent,
  MenuItem,
  MenuLabel,
  MenuTrigger,
  Message,
  MessageDivider,
  Resizable,
  Sheet,
  Skeleton,
  Text,
} from "@lettuceai/crisp";
import type { CharacterPage, CharacterSummary, LorebookEntryView } from "@/api/generated/bindings";
import { useApi } from "@/api/use-api";
import { queryKeys } from "@/api/query-keys";
import { usePageLayout } from "@/shared/hooks/usePageLayout";
import { FailureState } from "@/shared/ui/FailureState";
import { literalSpans, type Inspection, type WordSpan } from "./highlights";
import { lorebookBookQuery } from "../lorebook-editor/data";
import { EntryRow } from "../lorebook-editor/EntryRow";
import { LorebookEntrySheet } from "../lorebook-editor/LorebookEntrySheet";
import { inputOf, useBookWrites } from "../lorebook-editor/use-book-writes";

async function allPages<T>(
  fetchPage: (cursor: string | null) => Promise<{ items: T[]; next_cursor: string | null }>,
): Promise<T[]> {
  const all: T[] = [];
  let cursor: string | null = null;
  do {
    const page: { items: T[]; next_cursor: string | null } = await fetchPage(cursor);
    all.push(...page.items);
    cursor = page.next_cursor;
  } while (cursor !== null);
  return all;
}

interface Choice {
  id: string;
  title: string;
  description?: string;
  icon: ReactNode;
}

function SearchField({ value, onChange, label }: { value: string; onChange: (value: string) => void; label: string }) {
  const ref = useRef<HTMLInputElement>(null);
  useEffect(() => {
    const timeout = setTimeout(() => ref.current?.focus());
    return () => clearTimeout(timeout);
  }, []);
  return (
    <Input
      ref={ref}
      value={value}
      onChange={(event) => onChange(event.target.value)}
      onKeyDown={(event) => event.stopPropagation()}
      placeholder={label}
      aria-label={label}
      leading={<Search size={icon.sm} />}
    />
  );
}

function Picker({
  phone,
  label,
  searchLabel,
  value,
  pinned,
  sections,
  selected,
  onPick,
}: {
  phone: boolean;
  label: string;
  searchLabel: string;
  value: ReactNode;
  pinned: Choice;
  sections: { label: string; choices: Choice[] }[];
  selected: string;
  onPick: (id: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const needle = query.trim().toLowerCase();
  const shown = sections
    .map((section) => ({
      ...section,
      choices: needle
        ? section.choices.filter((choice) => choice.title.toLowerCase().includes(needle))
        : section.choices,
    }))
    .filter((section) => section.choices.length > 0);
  const pick = (id: string) => {
    setOpen(false);
    setQuery("");
    onPick(id);
  };
  const trigger = (
    <Button
      variant="ghost"
      size="sm"
      aria-label={label}
      className="min-w-0 max-w-full"
      trailing={<ChevronDown size={icon.sm} className="shrink-0 text-fg-3" />}
      {...(phone ? { onClick: () => setOpen(true) } : {})}
    >
      {value}
    </Button>
  );
  if (phone)
    return (
      <>
        {trigger}
        <Sheet open={open} onClose={() => setOpen(false)} size="sm" title={label}>
          <div className="space-y-4 pb-1">
            <SearchField value={query} onChange={setQuery} label={searchLabel} />
            {[{ label: "", choices: needle ? [] : [pinned] }, ...shown]
              .filter((section) => section.choices.length > 0)
              .map((section) => (
                <ListChoiceGroup key={section.label} label={section.label || undefined} {...(section.label ? {} : { "aria-label": label })}>
                  {section.choices.map((choice) => (
                    <ListChoiceRow
                      key={choice.id}
                      selected={choice.id === selected}
                      icon={choice.icon}
                      title={choice.title}
                      description={choice.description}
                      onClick={() => pick(choice.id)}
                    />
                  ))}
                </ListChoiceGroup>
              ))}
          </div>
        </Sheet>
      </>
    );
  const item = (choice: Choice) => (
    <MenuItem key={choice.id} icon={choice.icon} selected={choice.id === selected} onSelect={() => pick(choice.id)}>
      <span className="flex min-w-0 flex-col">
        <span className="truncate">{choice.title}</span>
        {choice.description && <span className="text-xs text-fg-3">{choice.description}</span>}
      </span>
    </MenuItem>
  );
  return (
    <Menu>
      <MenuTrigger>{trigger}</MenuTrigger>
      <MenuContent className="flex max-h-[min(70vh,32rem)] w-80 flex-col">
        <div className="shrink-0 p-1">
          <SearchField value={query} onChange={setQuery} label={searchLabel} />
        </div>
        <div className="min-h-0 overflow-y-auto overscroll-contain">
          {!needle && item(pinned)}
          {shown.map((section) => (
            <Fragment key={section.label}>
              <MenuLabel>{section.label}</MenuLabel>
              {section.choices.map(item)}
            </Fragment>
          ))}
        </div>
      </MenuContent>
    </Menu>
  );
}

function pieces(
  text: string,
  spans: WordSpan[],
  render: (text: string, span: WordSpan, index: number) => ReactNode,
) {
  const result: ReactNode[] = [];
  let cursor = 0;
  spans.forEach((span, index) => {
    result.push(text.slice(cursor, span.start), render(text.slice(span.start, span.end), span, index));
    cursor = span.end;
  });
  result.push(text.slice(cursor));
  return result;
}

function Words({
  text,
  entries,
  messageId,
  onPick,
}: {
  text: string;
  entries: Inspection[];
  messageId: string | null;
  onPick: (entry: LorebookEntryView) => void;
}) {
  const { t } = useTranslation("lorebook-preview");
  return (
    <>
      {pieces(text, literalSpans(text, entries, messageId), (word, span, index) =>
        span.entries.length === 1 ? (
          <button
            key={index}
            type="button"
            className="rounded-sm bg-accent/20 text-inherit hover:bg-accent/30"
            onClick={() => onPick(span.entries[0]!.entry)}
          >
            {word}
          </button>
        ) : (
          <Menu key={index}>
            <MenuTrigger>
              <button type="button" className="rounded-sm bg-accent/20 text-inherit hover:bg-accent/30">
                {word}
              </button>
            </MenuTrigger>
            <MenuContent>
              <MenuLabel>{t("wordEntries", { count: span.entries.length })}</MenuLabel>
              {span.entries.map((item) => (
                <MenuItem key={item.entry.id} icon={<FileText size={icon.sm} />} onSelect={() => onPick(item.entry)}>
                  {item.entry.title || t("untitled")}
                </MenuItem>
              ))}
            </MenuContent>
          </Menu>
        ),
      )}
    </>
  );
}

function HighlightField({
  value,
  onChange,
  spans,
  label,
  placeholder,
  fill,
}: {
  value: string;
  onChange: (value: string) => void;
  spans: WordSpan[];
  label: string;
  placeholder: string;
  fill: boolean;
}) {
  const overlay = useRef<HTMLDivElement>(null);
  const field = useRef<HTMLTextAreaElement>(null);
  useLayoutEffect(() => {
    const node = field.current;
    if (!node || fill) return;
    node.style.height = "auto";
    node.style.height = `${Math.min(node.scrollHeight, 240)}px`;
  }, [value, fill]);
  const text = "whitespace-pre-wrap break-words px-4 py-3 text-base leading-relaxed";
  return (
    <div
      className={cn(
        "relative overflow-hidden rounded-xl border border-line bg-surface-1 transition-colors focus-within:border-accent/50",
        fill && "h-full",
      )}
    >
      <div ref={overlay} aria-hidden="true" className={cn("pointer-events-none absolute inset-0 overflow-hidden text-transparent", text)}>
        {pieces(value, spans, (word, _, index) => (
          <mark key={index} className="rounded-sm bg-accent/30 text-transparent">
            {word}
          </mark>
        ))}
        {String.fromCharCode(8203)}
      </div>
      <textarea
        ref={field}
        rows={1}
        value={value}
        onChange={(event) => onChange(event.target.value)}
        onScroll={(event) => {
          if (overlay.current) overlay.current.scrollTop = event.currentTarget.scrollTop;
        }}
        spellCheck={false}
        aria-label={label}
        placeholder={placeholder}
        className={cn(
          "relative block w-full resize-none bg-transparent text-fg caret-fg outline-none placeholder:text-fg-3",
          text,
          fill && "h-full",
        )}
      />
    </div>
  );
}

function EntriesSkeleton() {
  return (
    <div role="status" className="grid gap-3">
      {[0, 1, 2, 3].map((row) => (
        <div key={row} className="space-y-2 rounded-2xl border border-line bg-surface-1 p-4">
          <Skeleton className="h-5 w-40 max-w-full" />
          <Skeleton className="h-4 w-full" />
          <Skeleton className="h-4 w-2/3" />
        </div>
      ))}
    </div>
  );
}

function MessagesSkeleton() {
  return (
    <div role="status" className="space-y-4 p-4">
      {[
        ["justify-start", "w-3/5"],
        ["justify-end", "w-2/5"],
        ["justify-start", "w-1/2"],
      ].map(([side, width], row) => (
        <div key={row} className={cn("flex", side)}>
          <Skeleton className={cn("h-16 rounded-2xl", width)} />
        </div>
      ))}
    </div>
  );
}

export function LorebookPreviewPage() {
  const { t } = useTranslation("lorebook-preview");
  const api = useApi();
  const navigate = useNavigate();
  const router = useRouter();
  const { phone } = usePageLayout();
  const { lorebookId } = useParams({ from: "/library/lorebooks/$lorebookId/preview" });
  const search = useSearch({ from: "/library/lorebooks/$lorebookId/preview" });
  const openedName = useLocation({ select: (location) => location.state.entityName });
  const [entriesOpen, setEntriesOpen] = useState(false);
  const [text, setText] = useState("");
  const [debouncedText, setDebouncedText] = useState("");
  const [editor, setEditor] = useState<{ entry: LorebookEntryView; session: number; open: boolean } | null>(null);
  const chatRef = useRef<HTMLDivElement>(null);
  const chatScroll = useRef<{ source: string; pages: number; height: number; top: number } | null>(null);
  useEffect(() => {
    const timeout = setTimeout(() => setDebouncedText(text), 200);
    return () => clearTimeout(timeout);
  }, [text]);

  const book = useQuery(lorebookBookQuery(api, lorebookId));
  const writes = useBookWrites(lorebookId, book.data);
  const { mutate } = writes;
  const characters = useQuery({
    queryKey: queryKeys.characters.list(),
    queryFn: () =>
      allPages(
        (cursor): Promise<CharacterPage> => api.call("charactersList", { cursor, limit: null }),
      ) as Promise<CharacterSummary[]>,
  });
  const characterId = search.character ?? null;
  const character = characters.data?.find((value) => value.id === characterId);
  const chatsOf = (filter: string | null) => ({
    queryKey: [...queryKeys.conversations.lists(), "lorebook-preview", characterId, filter],
    queryFn: () =>
      allPages((cursor) =>
        api.call("conversationsList", {
          lifecycle: "active",
          kind: "direct",
          character_id: characterId,
          source_group_id: null,
          lorebook_id: filter,
          cursor,
          limit: 100,
        }),
      ),
    enabled: characterId !== null,
  });
  const chats = useQuery(chatsOf(null));
  const using = useQuery(chatsOf(lorebookId));
  const usingIds = new Set(using.data?.map((value) => value.id));
  const conversationId = characterId ? (search.chat ?? null) : null;
  const chat = chats.data?.find((value) => value.id === conversationId);

  const view = useQuery({
    queryKey: [...queryKeys.conversations.detail(conversationId ?? ""), "lorebook-preview"],
    queryFn: () => api.call("conversationOpen", { conversation_id: conversationId! }),
    enabled: conversationId !== null,
  });
  const participants = view.data?.participants ?? [];

  const messages = useInfiniteQuery({
    queryKey: [...queryKeys.conversations.messages(conversationId ?? ""), "lorebook-preview"],
    initialPageParam: null as string | null,
    queryFn: ({ pageParam }) =>
      api.call("conversationMessages", { conversation_id: conversationId!, before_cursor: pageParam, limit: 100 }),
    getNextPageParam: (page) => page.next_cursor,
    enabled: conversationId !== null,
  });
  const preview = useQuery({
    queryKey: [
      ...queryKeys.lorebooks.all,
      "trigger-preview",
      lorebookId,
      conversationId,
      characterId,
      debouncedText,
      book.data?.lorebook.revision ?? null,
    ],
    queryFn: () =>
      api.call(
        "lorebookTriggerPreview",
        conversationId
          ? {
              mode: "conversation",
              conversation_id: conversationId,
              composer_text: debouncedText.trim() ? debouncedText : null,
              speaker_character_id: null,
              lorebook_id: lorebookId,
            }
          : { mode: "editor", lorebook_id: lorebookId, text: debouncedText, character_id: characterId },
      ),
    placeholderData: (previous, previousQuery) =>
      previousQuery?.queryKey[3] === conversationId && previousQuery.queryKey[4] === characterId
        ? previous
        : undefined,
    enabled: Boolean(book.data),
  });

  const choose = (next: { character?: string; chat?: string }) => {
    void navigate({
      to: "/library/lorebooks/$lorebookId/preview",
      params: { lorebookId },
      search: next,
      replace: true,
    });
  };

  const timeline = messages.data?.pages.toReversed().flatMap((page) => page.items) ?? [];
  const chatSource = `${conversationId}:${entriesOpen}`;
  const messagePages = messages.data?.pages.length ?? 0;
  useLayoutEffect(() => {
    const node = chatRef.current;
    if (!node) return;
    const previous = chatScroll.current;
    if (!previous || previous.source !== chatSource || previous.pages === 0) {
      node.scrollTop = node.scrollHeight;
    } else if (messagePages > previous.pages) {
      node.scrollTop = previous.top + node.scrollHeight - previous.height;
    }
    chatScroll.current = { source: chatSource, pages: messagePages, height: node.scrollHeight, top: node.scrollTop };
  }, [chatSource, messagePages, messages.dataUpdatedAt]);

  const entries = writes.entries ?? [];
  const matches = preview.data?.entries.filter((entry) => entry.lorebook_id === lorebookId) ?? [];
  const byId = new Map(entries.map((entry) => [entry.id, entry]));
  const active: Inspection[] = matches.flatMap((match) => {
    const entry = byId.get(match.entry_id);
    return entry ? [{ entry, match }] : [];
  });
  const activeIds = new Set(active.map((item) => item.entry.id));
  const inactive = entries.filter((entry) => !activeIds.has(entry.id));
  const inspections: Inspection[] = [...active, ...inactive.map((entry) => ({ entry, match: undefined }))];
  const totalTokens = matches.reduce((total, match) => total + match.token_count, 0);
  const scanned = new Set(preview.data?.scanned_message_ids ?? []);
  const firstScanned = timeline.findIndex((message) => scanned.has(message.id));
  const summary = t("summary", { count: active.length, total: entries.length, tokens: totalTokens });

  const open = useCallback(
    (entry: LorebookEntryView) =>
      setEditor((current) => ({ entry, session: (current?.session ?? 0) + 1, open: true })),
    [],
  );
  const toggle = useCallback(
    (entry: LorebookEntryView, enabled: boolean) => {
      void mutate(
        { type: "update", entry_id: entry.id, entry: { ...inputOf(entry), enabled } },
        (list) => list.map((item) => (item.id === entry.id ? { ...item, enabled } : item)),
      );
    },
    [mutate],
  );
  const removeEntry = async (entry: LorebookEntryView) => {
    const confirmed = await confirm({
      title: t("deleteTitle", { title: entry.title || t("untitled") }),
      message: t("deleteBody"),
      confirmLabel: t("delete"),
      cancelLabel: t("keep"),
      destructive: true,
    });
    if (!confirmed) return;
    const done = await mutate({ type: "remove", entry_id: entry.id }, (list) =>
      list.filter((item) => item.id !== entry.id),
    );
    if (done) setEditor((current) => current && { ...current, open: false });
  };

  const pickers = (
    <>
      <Picker
        phone={phone}
        label={t("chooseCharacter")}
        value={
          <span className="flex min-w-0 items-center gap-2">
            {character && <Avatar src={character.avatar?.url ?? null} name={character.name} size="xs" />}
            <span className="truncate">{character?.name ?? t("noCharacter")}</span>
          </span>
        }
        searchLabel={t("searchCharacters")}
        pinned={{ id: "", title: t("noCharacter"), description: t("noCharacterHint"), icon: <Library size={icon.md} /> }}
        sections={[
          {
            label: t("characters"),
            choices: (characters.data ?? []).map((value) => ({
              id: value.id,
              title: value.name,
              icon: <Avatar src={value.avatar?.url ?? null} name={value.name} size="sm" />,
            })),
          },
        ]}
        selected={characterId ?? ""}
        onPick={(id) => choose(id ? { character: id } : {})}
      />
      {characterId && (
        <Picker
          phone={phone}
          label={t("chooseChat")}
          value={
            <span className="flex min-w-0 items-center gap-2">
              <History size={icon.sm} className="shrink-0 text-fg-3" />
              <span className="truncate">{conversationId ? chat?.title || t("untitledChat") : t("noChat")}</span>
            </span>
          }
          searchLabel={t("searchChats")}
          pinned={{ id: "", title: t("noChat"), description: t("noChatHint"), icon: <FileText size={icon.md} /> }}
          sections={[true, false].map((uses) => ({
            label: t(uses ? "usingChats" : "otherChats"),
            choices: (chats.data ?? [])
              .filter((value) => usingIds.has(value.id) === uses)
              .map((value) => ({
                id: value.id,
                title: value.title || t("untitledChat"),
                description: t("messageCount", { count: value.message_count }),
                icon: <History size={icon.md} />,
              })),
          }))}
          selected={conversationId ?? ""}
          onPick={(id) => choose({ character: characterId, ...(id ? { chat: id } : {}) })}
        />
      )}
    </>
  );

  const inspector = (
    <div className="@container h-full overflow-y-auto p-4">
      {preview.isError ? (
        <FailureState error={preview.error} onRetry={() => void preview.refetch()} />
      ) : !entries.length ? (
        <EmptyState
          icon={<Library size={icon.xl} />}
          title={t("noEntriesTitle")}
          description={t("noEntriesBody")}
          className="pt-16"
        />
      ) : preview.isPending ? (
        <EntriesSkeleton />
      ) : (
        <div className="space-y-6">
          {[
            [t("comesIn"), active.map((item) => item.entry)] as const,
            [t("staysOut"), inactive] as const,
          ].map(
            ([label, items]) =>
              items.length > 0 && (
                <section key={label}>
                  <Text variant="label" className="mb-2 block">
                    {t("sectionCount", { label, count: items.length })}
                  </Text>
                  <div className="grid grid-cols-[minmax(0,1fr)] gap-3">
                    {items.map((entry) => (
                      <div key={entry.id} data-entry-id={entry.id}>
                        <EntryRow entry={entry} handle={null} onOpen={open} onToggle={toggle} />
                      </div>
                    ))}
                  </div>
                </section>
              ),
          )}
        </div>
      )}
    </div>
  );

  const author = (participantId: string | null) =>
    participants.find((participant) => participant.id === participantId);
  const chatPanel = (
    <div className="flex h-full min-h-0 flex-col">
      <div
        ref={chatRef}
        className={cn("min-h-0 flex-1 overflow-y-auto px-4 py-4", !conversationId && "hidden")}
        onScroll={(event) => {
          chatScroll.current = {
            source: chatSource,
            pages: messagePages,
            height: event.currentTarget.scrollHeight,
            top: event.currentTarget.scrollTop,
          };
        }}
      >
        {conversationId && messages.isError ? (
          <FailureState error={messages.error} onRetry={() => void messages.refetch()} />
        ) : conversationId && messages.isPending ? (
          <MessagesSkeleton />
        ) : (
          <div className="mx-auto w-full max-w-3xl">
            {messages.hasNextPage && (
              <div className="mb-3 flex justify-center">
                <Button
                  variant="ghost"
                  size="sm"
                  loading={messages.isFetchingNextPage}
                  onClick={() => void messages.fetchNextPage()}
                >
                  {t("olderMessages")}
                </Button>
              </div>
            )}
            {conversationId && timeline.map((message, index) => {
              const who = author(message.author_participant_id);
              return (
                <Fragment key={message.id}>
                  {index === firstScanned && index > 0 && <MessageDivider>{t("scannedFrom")}</MessageDivider>}
                  <div
                    data-message-id={message.id}
                    data-scanned={scanned.has(message.id)}
                    className={cn("transition-opacity", preview.data && !scanned.has(message.id) && "opacity-50")}
                  >
                    <Message
                      role={message.role}
                      {...(who ? { author: { name: who.name, avatar: who.avatar?.url ?? null } } : {})}
                    >
                      <span className="whitespace-pre-wrap break-words">
                        <Words
                          text={message.parts
                            .filter((part) => part.type === "text")
                            .map((part) => part.text)
                            .join("\n")}
                          entries={preview.data ? inspections : []}
                          messageId={message.id}
                          onPick={open}
                        />
                      </span>
                    </Message>
                  </div>
                </Fragment>
              );
            })}
          </div>
        )}
      </div>
      <div
        className={cn(
          "shrink-0 px-4 pb-[calc(var(--safe-bottom,0px)+0.75rem)]",
          conversationId ? "mx-auto w-full max-w-3xl pt-1" : "min-h-0 flex-1 pt-4",
        )}
      >
        <HighlightField
          value={text}
          onChange={setText}
          spans={literalSpans(text, preview.data ? inspections : [], null)}
          label={t("textLabel")}
          placeholder={
            conversationId
              ? t("composerPlaceholder")
              : character
                ? t("textPlaceholderCharacter", { name: character.name })
                : t("textPlaceholder")
          }
          fill={!conversationId}
        />
      </div>
    </div>
  );

  return (
    <div className="relative flex h-full min-h-0 flex-col">
      <AppBar
        title={phone && entriesOpen ? t("entriesTab", { count: active.length, total: entries.length }) : t("title")}
        meta={phone ? undefined : book.data?.lorebook.name ?? openedName}
        onBack={() => {
          if (editor?.open) setEditor({ ...editor, open: false });
          else if (phone && entriesOpen) setEntriesOpen(false);
          else if (router.history.canGoBack()) router.history.back();
          else void navigate({ to: "/library", search: { item: lorebookId, kind: "lorebook" } });
        }}
        backLabel={t("back")}
        filters={
          phone ? (
            entriesOpen || !pickers ? undefined : (
              <div className="flex min-w-0 items-center gap-1 overflow-x-auto">{pickers}</div>
            )
          ) : (
            <div className="flex min-w-0 items-center gap-1">
              {pickers}
              {preview.data && (
                <span className="ml-auto shrink-0 pl-3 text-sm text-fg-2">{summary}</span>
              )}
            </div>
          )
        }
      />
      <div className="min-h-0 flex-1 border-t border-line">
        {book.isError ? (
          <FailureState error={book.error} onRetry={() => void book.refetch()} />
        ) : phone ? (
          entriesOpen ? (
            inspector
          ) : (
            <div className="flex h-full min-h-0 flex-col">
              {preview.data && (
                <ListGroup className="mx-4 mt-3">
                  <ListRowButton
                    icon={<FileText size={icon.lg} />}
                    title={summary}
                    trailing={<ChevronRight size={icon.sm} className="text-fg-3" />}
                    chevron={false}
                    onClick={() => setEntriesOpen(true)}
                  />
                </ListGroup>
              )}
              <div className="min-h-0 flex-1">{chatPanel}</div>
            </div>
          )
        ) : (
          <Resizable side="right" defaultSize={440} minSize={340} maxSize={720} panel={inspector} className="h-full">
            {chatPanel}
          </Resizable>
        )}
      </div>
      {editor && book.data && (
        <LorebookEntrySheet
          key={editor.session}
          book={book.data}
          entry={editor.entry}
          open={editor.open}
          phone={phone}
          onClose={() => setEditor({ ...editor, open: false })}
          onDelete={() => void removeEntry(editor.entry)}
          beforeWrite={writes.drain}
          ownRevision={writes.ownRevision}
          onSaved={(saved) => writes.noteRevision(saved.lorebook.revision)}
        />
      )}
    </div>
  );
}
