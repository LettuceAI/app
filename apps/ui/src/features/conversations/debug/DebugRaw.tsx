import { useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { useVirtualizer } from "@tanstack/react-virtual";
import { ChevronDown, ChevronUp, Filter, SearchX } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Button, cn, CopyButton, EmptyState, Highlight, icon, IconButton, Page, SearchField } from "@lettuceai/crisp";
import { SelectMenuField } from "@/shared/ui/SelectMenuField";
import { RowsSkeleton } from "@/shared/ui/skeletons";
import type { DebugPageProps } from "./DebugMessages";
import { bodyText, jsonLines, matchingLines, tokensOf, toJson, type JsonLine, type JsonTokenKind } from "./debug-model";

export interface RawSource {
  id: "everything" | "request" | "apiRequest" | "apiResponse" | "message" | "versions" | "chat" | "usage" | "metrics";
  number?: number;
  value?: unknown;
  body?: string;
  note?: string;
  empty?: ReactNode;
}

const keyOf = (source: RawSource) => `${source.id}:${source.number ?? 1}`;

const tokenClass: Record<JsonTokenKind, string> = { plain: "text-fg-3", key: "text-info", string: "text-fg", value: "text-accent" };

function RawLine({ line, json, query, active, match }: { line: JsonLine; json: boolean; query: string; active: boolean; match: boolean }) {
  const indent = line.text.length - line.text.trimStart().length;
  return (
    <div className={cn("flex gap-2 px-4 font-mono text-xs leading-5 @xl:px-6", match && "bg-warning/10", active && "ring-1 ring-inset ring-warning/70")}>
      <span className="w-8 shrink-0 select-none text-right tabular-nums text-fg-4">{line.number}</span>
      <span className="min-w-0 flex-1 whitespace-pre-wrap wrap-anywhere" style={{ paddingLeft: `${indent}ch`, textIndent: `-${indent}ch` }}>
        {(json ? tokensOf(line.text) : [{ kind: "string" as const, text: line.text }]).map((token, index) => (
          <span key={index} className={tokenClass[token.kind]}>
            {query === "" ? token.text : <Highlight query={query}>{token.text}</Highlight>}
          </span>
        ))}
      </span>
    </div>
  );
}

export function DebugRaw({ page, tabs, pending, sources }: { page: DebugPageProps; tabs: ReactNode; pending: boolean; sources: readonly RawSource[] }) {
  "use no memo";
  const { t } = useTranslation("message-debug");
  const [chosen, setChosen] = useState<string | null>(null);
  const [query, setQuery] = useState("");
  const [onlyMatches, setOnlyMatches] = useState(false);
  const [active, setActive] = useState(0);
  const scroller = useRef<HTMLElement>(null);
  const viewport = useRef<HTMLDivElement>(null);
  const [margin, setMargin] = useState(0);

  const source = sources.find((entry) => keyOf(entry) === chosen) ?? sources[0] ?? null;
  const value = source?.value;
  const body = source?.body;
  const { text, json } = useMemo(() => (body === undefined ? { text: toJson(value), json: true } : bodyText(body)), [body, value]);
  const lines = useMemo(() => (text === "" ? [] : jsonLines(text)), [text]);
  const needle = query.trim();
  const matches = useMemo(() => matchingLines(lines, needle), [lines, needle]);
  const matched = useMemo(() => new Set(matches.map((line) => line.number)), [matches]);
  const narrowed = onlyMatches && needle !== "";
  const shown = narrowed ? matches : lines;
  const current = matches[Math.min(active, matches.length - 1)] ?? null;

  const virtualizer = useVirtualizer({
    count: shown.length,
    getScrollElement: () => scroller.current,
    estimateSize: () => 20,
    getItemKey: (index) => shown[index]?.number ?? index,
    overscan: 20,
    scrollMargin: margin,
    initialRect: { width: 1000, height: 600 },
  });
  const empty = shown.length === 0 || source === null || source.empty !== undefined;
  useLayoutEffect(() => {
    const element = viewport.current;
    const main = scroller.current;
    if (!element || !main) return;
    const measure = () => setMargin(element.getBoundingClientRect().top - main.getBoundingClientRect().top + main.scrollTop);
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    observer.observe(main);
    return () => observer.disconnect();
  }, [empty]);

  const step = (delta: 1 | -1) => {
    if (matches.length === 0) return;
    const next = (Math.min(active, matches.length - 1) + delta + matches.length) % matches.length;
    setActive(next);
    const target = matches[next];
    if (target) virtualizer.scrollToIndex(narrowed ? next : target.number - 1, { align: "center" });
  };

  const filters = (
    <div className="space-y-2">
      {tabs}
      {source && (
        <>
          <div className="flex flex-wrap items-center gap-2">
            <SelectMenuField
              className="min-w-0 flex-1 lg:w-52 lg:flex-none"
              aria-label={t("source.label")}
              value={keyOf(source)}
              onChange={(key) => {
                setChosen(key);
                setActive(0);
              }}
              options={sources.map((entry) => ({ value: keyOf(entry), label: entry.number === undefined ? t(`source.${entry.id}`) : `${t(`source.${entry.id}`)} ${entry.number}` }))}
            />
            <div className="order-1 min-w-48 basis-full lg:order-none lg:flex-1 lg:basis-0">
              <SearchField
                size="sm"
                value={query}
                onChange={(value) => {
                  setQuery(value);
                  setActive(0);
                }}
                onKeyDown={(event) => {
                  if (event.key !== "Enter") return;
                  event.preventDefault();
                  step(event.shiftKey ? -1 : 1);
                }}
                placeholder={t("searchJson")}
                aria-label={t("searchJson")}
              />
            </div>
            <Button size="sm" className="order-1 lg:order-none" variant={onlyMatches ? "tonal" : "secondary"} aria-pressed={onlyMatches} disabled={needle === ""} leading={<Filter size={icon.sm} />} onClick={() => setOnlyMatches((value) => !value)}>
              {t("onlyMatches")}
            </Button>
            {needle !== "" && (
              <span className="order-1 flex shrink-0 items-center gap-0.5 lg:order-none">
                <span className={cn("min-w-16 text-center text-sm tabular-nums", matches.length ? "text-fg-2" : "text-danger")} aria-live="polite">
                  {matches.length ? t("showing", { shown: Math.min(active, matches.length - 1) + 1, total: matches.length }) : t("noMatch")}
                </span>
                <IconButton size="sm" label={t("previousMatch")} disabled={matches.length === 0} onClick={() => step(-1)}><ChevronUp size={icon.md} /></IconButton>
                <IconButton size="sm" label={t("nextMatch")} disabled={matches.length === 0} onClick={() => step(1)}><ChevronDown size={icon.md} /></IconButton>
              </span>
            )}
            <CopyButton size="sm" variant="ghost" value={source.empty === undefined ? text : ""} disabled={source.empty !== undefined}>{t("copy")}</CopyButton>
          </div>
          {source.note && <p className="select-text text-xs text-fg-3 wrap-anywhere">{source.note}</p>}
        </>
      )}
    </div>
  );

  return (
    <Page {...page} mainRef={scroller} padding="none" filters={filters}>
      {source === null ? (
        pending ? <div className="p-4"><RowsSkeleton icon={false} /></div> : <EmptyState icon={<SearchX size={icon.xl} />} title={t("noJson")} />
      ) : source.empty !== undefined ? (
        source.empty
      ) : shown.length === 0 ? (
        <EmptyState icon={<SearchX size={icon.xl} />} title={needle === "" ? t("noJson") : t("noMatch")} />
      ) : (
        <div ref={viewport} className="@container py-2">
          <div className="relative w-full select-text" style={{ height: virtualizer.getTotalSize() }}>
            {virtualizer.getVirtualItems().map((item) => {
              const line = shown[item.index];
              return line ? (
                <div key={item.key} ref={virtualizer.measureElement} data-index={item.index} className="absolute left-0 top-0 w-full" style={{ transform: `translateY(${item.start - margin}px)` }}>
                  <RawLine line={line} json={json} query={needle} active={current?.number === line.number} match={matched.has(line.number)} />
                </div>
              ) : null;
            })}
          </div>
        </div>
      )}
    </Page>
  );
}
