import { useMemo, useState, type ReactNode } from "react";
import { ArrowDownUp, ChevronsDownUp, ChevronsUpDown, FileQuestion, SearchX } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Badge, Button, Collapsible, CopyButton, EmptyState, Highlight, icon, Page, SearchField, Segmented, ToggleGroup, type BadgeTone, type PageProps } from "@lettuceai/crisp";
import type { MessageRole, PromptMessage } from "@/api/generated/bindings";
import { countBy, filterEntries, previewOf, toEntries, toJson, type ContentKind, type DebugEntry } from "./debug-model";

export type DebugPageProps = Pick<PageProps, "title" | "backLabel" | "onBack" | "actions">;

const roleTone: Record<MessageRole, BadgeTone> = { system: "info", assistant: "accent", user: "neutral", scene: "secondary" };

function EntryPanel({ entry, query, json, open, onOpenChange }: { entry: DebugEntry; query: string; json: boolean; open: boolean; onOpenChange: (open: boolean) => void }) {
  const { t, i18n } = useTranslation("message-debug");
  const raw = open ? toJson(entry.message) : "";
  const body = json ? raw : entry.text;
  return (
    <Collapsible
      open={open}
      onOpenChange={onOpenChange}
      title={
        <span className="flex min-w-0 items-center gap-2">
          <span className="w-8 shrink-0 text-right font-mono text-xs tabular-nums text-fg-4">{entry.index}</span>
          <Badge tone={roleTone[entry.role]} className="shrink-0 font-mono">{entry.role}</Badge>
          <span className="min-w-0 truncate text-sm font-normal text-fg-2">
            {entry.text.trim() === "" ? t("emptyMessage") : <Highlight query={query.trim()}>{previewOf(entry.text, query)}</Highlight>}
          </span>
        </span>
      }
      trailing={<span className="shrink-0 text-xs tabular-nums text-fg-4">{t("characters", { value: entry.text.length.toLocaleString(i18n.language) })}</span>}
    >
      {open && (
        <div>
          <div className="float-right -mr-2 -mt-1.5 ml-2">
            <CopyButton size="sm" variant="ghost" value={body}>{t("copy")}</CopyButton>
          </div>
          <pre className="whitespace-pre-wrap font-mono text-xs leading-5 text-fg-2 wrap-anywhere">
            <Highlight query={query.trim()}>{body}</Highlight>
          </pre>
        </div>
      )}
    </Collapsible>
  );
}

export function DebugMessages({ page, tabs, problem, messages }: { page: DebugPageProps; tabs: ReactNode; problem: ReactNode; messages: readonly PromptMessage[] | null }) {
  const { t } = useTranslation("message-debug");
  const [query, setQuery] = useState("");
  const [hiddenRoles, setHiddenRoles] = useState<MessageRole[]>([]);
  const [hiddenKinds, setHiddenKinds] = useState<ContentKind[]>([]);
  const [newestFirst, setNewestFirst] = useState(false);
  const [format, setFormat] = useState<"text" | "json">("text");
  const [opened, setOpened] = useState<ReadonlySet<number>>(new Set());

  const entries = useMemo(() => toEntries(messages ?? []), [messages]);
  const roles = useMemo(() => countBy(entries.map((entry) => entry.role)), [entries]);
  const kinds = useMemo(() => countBy(entries.flatMap((entry) => entry.kinds)), [entries]);
  const shown = useMemo(() => filterEntries(entries, { hiddenRoles, hiddenKinds, query, newestFirst }), [entries, hiddenRoles, hiddenKinds, query, newestFirst]);
  const allOpen = shown.length > 0 && shown.every((entry) => opened.has(entry.index));

  const toggle = (index: number, open: boolean) =>
    setOpened((current) => {
      const next = new Set(current);
      if (open) next.add(index);
      else next.delete(index);
      return next;
    });
  const toggleAll = () => setOpened(allOpen ? new Set() : new Set(shown.map((entry) => entry.index)));
  const reset = () => {
    setQuery("");
    setHiddenRoles([]);
    setHiddenKinds([]);
  };
  const label = (name: string, count: number) => (
    <span className="flex items-center gap-1.5">
      {name}
      <span className="tabular-nums text-fg-3">{count}</span>
    </span>
  );

  const filters = (
    <div className="space-y-2">
      {tabs}
      {entries.length > 0 && (
        <>
          <div className="flex items-center gap-2">
            <div className="min-w-0 flex-1">
              <SearchField size="sm" value={query} onChange={setQuery} placeholder={t("searchMessages")} aria-label={t("searchMessages")} />
            </div>
            <Segmented
              size="sm"
              aria-label={t("format.label")}
              value={format}
              onChange={setFormat}
              options={[{ value: "text", label: t("format.text") }, { value: "json", label: t("format.json") }]}
            />
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <div className="flex max-w-full items-center gap-2 overflow-x-auto [&>*]:shrink-0">
              {roles.length > 1 && (
                <ToggleGroup
                  size="sm"
                  aria-label={t("roles")}
                  value={roles.map((role) => role.value).filter((role) => !hiddenRoles.includes(role))}
                  onChange={(on) => setHiddenRoles(roles.map((role) => role.value).filter((role) => !on.includes(role)))}
                  options={roles.map((role) => ({ value: role.value, label: label(role.value, role.count) }))}
                />
              )}
              {kinds.length > 1 && (
                <ToggleGroup
                  size="sm"
                  aria-label={t("content.label")}
                  value={kinds.map((kind) => kind.value).filter((kind) => !hiddenKinds.includes(kind))}
                  onChange={(on) => setHiddenKinds(kinds.map((kind) => kind.value).filter((kind) => !on.includes(kind)))}
                  options={kinds.map((kind) => ({ value: kind.value, label: label(t(`content.${kind.value}`), kind.count) }))}
                />
              )}
              <Button size="sm" variant={newestFirst ? "tonal" : "secondary"} aria-pressed={newestFirst} leading={<ArrowDownUp size={icon.sm} />} onClick={() => setNewestFirst((value) => !value)}>
                {t("newestFirst")}
              </Button>
            </div>
            <span className="hidden flex-1 lg:block" />
            <span className="text-xs tabular-nums text-fg-3" aria-live="polite">{t("showing", { shown: shown.length, total: entries.length })}</span>
            <Button size="sm" variant="ghost" disabled={shown.length === 0} leading={allOpen ? <ChevronsDownUp size={icon.sm} /> : <ChevronsUpDown size={icon.sm} />} onClick={toggleAll}>
              {t(allOpen ? "collapseAll" : "expandAll")}
            </Button>
            <CopyButton size="sm" variant="ghost" disabled={shown.length === 0} value={toJson(shown.map((entry) => entry.message))}>{t("copyShown")}</CopyButton>
          </div>
        </>
      )}
    </div>
  );

  return (
    <Page {...page} filters={filters}>
      {problem ?? (entries.length === 0 ? (
        <EmptyState icon={<FileQuestion size={icon.xl} />} title={t("noRequest.title")} description={t("noRequest.description")} />
      ) : shown.length === 0 ? (
        <EmptyState icon={<SearchX size={icon.xl} />} title={t("noMatches")} action={<Button size="sm" variant="secondary" onClick={reset}>{t("clearFilters")}</Button>} />
      ) : (
        <div className="space-y-2">
          {shown.map((entry) => (
            <EntryPanel key={entry.index} entry={entry} query={query} json={format === "json"} open={opened.has(entry.index)} onOpenChange={(open) => toggle(entry.index, open)} />
          ))}
        </div>
      ))}
    </Page>
  );
}
