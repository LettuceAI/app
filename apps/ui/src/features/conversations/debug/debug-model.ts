import type { MessageRole, PromptMessage, PromptPart, ProviderExchange } from "@/api/generated/bindings";

export type ContentKind = "text" | "media" | "tool";

export interface DebugEntry {
  index: number;
  role: MessageRole;
  kinds: ContentKind[];
  text: string;
  message: PromptMessage;
}

export interface EntryFilter {
  hiddenRoles: readonly MessageRole[];
  hiddenKinds: readonly ContentKind[];
  query: string;
  newestFirst: boolean;
}

export type JsonTokenKind = "plain" | "key" | "string" | "value";
export interface JsonToken {
  kind: JsonTokenKind;
  text: string;
}

export interface JsonLine {
  number: number;
  text: string;
}

const kindOf: Record<PromptPart["type"], ContentKind> = { text: "text", media: "media", tool_call: "tool", tool_result: "tool" };

function partText(part: PromptPart): string {
  switch (part.type) {
    case "text":
      return part.text;
    case "media":
      return `[${part.role}] ${part.asset.asset_id}`;
    case "tool_call":
      return `${part.name}(${part.arguments})`;
    case "tool_result":
      return `${part.name} → ${part.output}`;
  }
}

export function toEntries(messages: readonly PromptMessage[]): DebugEntry[] {
  return messages.map((message, position) => ({
    index: position + 1,
    role: message.role,
    kinds: [...new Set(message.parts.map((part) => kindOf[part.type]))],
    text: message.parts.map(partText).join("\n\n"),
    message,
  }));
}

export function countBy<T extends string>(values: readonly T[]): { value: T; count: number }[] {
  const counts = new Map<T, number>();
  for (const value of values) counts.set(value, (counts.get(value) ?? 0) + 1);
  return [...counts].map(([value, count]) => ({ value, count }));
}

export function filterEntries(entries: readonly DebugEntry[], { hiddenRoles, hiddenKinds, query, newestFirst }: EntryFilter): DebugEntry[] {
  const needle = query.trim().toLowerCase();
  const shown = entries.filter(
    (entry) =>
      !hiddenRoles.includes(entry.role) &&
      (entry.kinds.length === 0 || entry.kinds.some((kind) => !hiddenKinds.includes(kind))) &&
      (needle === "" || entry.text.toLowerCase().includes(needle)),
  );
  return newestFirst ? shown.reverse() : shown;
}

/** One line of the text, starting shortly before the first match so the match is visible in a truncated row. */
export function previewOf(text: string, query: string): string {
  const needle = query.trim().toLowerCase();
  const at = needle === "" ? -1 : text.toLowerCase().indexOf(needle);
  const start = at > 40 ? at - 30 : 0;
  return `${start > 0 ? "…" : ""}${text.slice(start, start + 240).replace(/\s+/g, " ").trim()}`;
}

export function toJson(value: unknown): string {
  return JSON.stringify(value, null, 2) ?? "null";
}

/** A JSON body indented for reading; any other body, such as an event stream, exactly as it came. */
export function bodyText(body: string): { text: string; json: boolean } {
  try {
    return { text: toJson(JSON.parse(body)), json: true };
  } catch {
    return { text: body, json: false };
  }
}

export function exchangeSummary({ url, status, content_type, elapsed_ms, request_id, error }: ProviderExchange): string {
  return [`POST ${url}`, status, content_type, `${elapsed_ms} ms`, request_id, error].filter((part) => part !== null && part !== "").join(" · ");
}

export function jsonLines(json: string): JsonLine[] {
  return json.split("\n").map((text, position) => ({ number: position + 1, text }));
}

export function matchingLines(lines: readonly JsonLine[], query: string): JsonLine[] {
  const needle = query.trim().toLowerCase();
  return needle === "" ? [] : lines.filter((line) => line.text.toLowerCase().includes(needle));
}

/** Splits one line of indented JSON for coloring; joining the tokens gives the line back unchanged. */
export function tokensOf(line: string): JsonToken[] {
  const [, indent = "", key = "", rest = ""] = /^(\s*)("(?:[^"\\]|\\.)*"(?=: ))?(.*)$/s.exec(line) ?? [];
  const [, separator = "", value = "", end = ""] = /^((?:: )?)("(?:[^"\\]|\\.)*"|-?\d[\d.eE+-]*|true|false|null)?(.*)$/s.exec(rest) ?? [];
  const tokens: JsonToken[] = [
    { kind: "plain", text: indent },
    { kind: "key", text: key },
    { kind: "plain", text: separator },
    { kind: value.startsWith('"') ? "string" : "value", text: value },
    { kind: "plain", text: end },
  ];
  return tokens.filter((token) => token.text !== "");
}
