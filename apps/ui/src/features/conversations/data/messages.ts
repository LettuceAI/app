import type {
  ConversationView,
  MediaPartKind,
  MessageRole,
  MessageUsageView,
  ParticipantView,
  TimelineMessage,
} from "@/api/generated/bindings";

export type Group = "only" | "start" | "middle" | "end";

/** Where a message sits in a run from the same speaker. Narration always stands alone. */
export function groupOf(list: readonly TimelineMessage[], index: number): Group {
  const message = list[index];
  if (!message) return "only";
  const role: MessageRole = message.role;
  if (role === "scene" || role === "system") return "only";
  const same = (other: TimelineMessage | undefined) =>
    other !== undefined &&
    other.role === role &&
    other.author_participant_id === message.author_participant_id &&
    other.parts.find((part) => part.type === "historical_speaker")?.name === message.parts.find((part) => part.type === "historical_speaker")?.name;
  const prev = same(list[index - 1]);
  const next = same(list[index + 1]);
  return prev && next ? "middle" : prev ? "end" : next ? "start" : "only";
}

export function textOf(message: TimelineMessage): string {
  return message.parts.flatMap((part) => (part.type === "text" ? [part.text] : [])).join("\n\n");
}

/**
 * Resolves `{{char}}`, `{{user}}`, `{{persona}}` (and their `.name` / `_name`
 * variants) plus group `{{@"Name"}}` mentions in scene text using the
 * conversation's current participants.
 */
export function resolveScenePlaceholders(
  text: string,
  participants: readonly ParticipantView[],
): string {
  if (!text || !text.includes("{{")) return text;
  const characters = participants.filter((participant) => participant.role === "character");
  const userName = participants.find((participant) => participant.role === "user")?.name;
  let result = text;
  if (characters.length === 1 && characters[0]?.name) {
    const charName = characters[0].name;
    result = result.replace(/\{\{\s*char(?:\.name)?\s*\}\}/g, () => charName);
  }
  if (userName) {
    result = result
      .replace(/\{\{\s*persona(?:\.name|_name)?\s*\}\}/g, () => userName)
      .replace(/\{\{\s*user(?:\.name|_name)?\s*\}\}/g, () => userName);
  }
  if (characters.length > 0 && result.includes('{{@"')) {
    const names = new Set(characters.map((character) => character.name));
    result = result.replace(/\{\{@"([^"]+)"\}\}/g, (match, name: string) =>
      names.has(name) ? name : match,
    );
  }
  return result;
}

export function displayTextOf(
  message: TimelineMessage,
  participants: readonly ParticipantView[],
): string {
  const raw = textOf(message);
  return message.role === "scene" ? resolveScenePlaceholders(raw, participants) : raw;
}

export interface MediaItem {
  id: string;
  url: string | null;
  kind: MediaPartKind | null;
  name?: string;
}

export function mediaOf(message: TimelineMessage): MediaItem[] {
  return message.parts.flatMap((part): MediaItem[] =>
    part.type === "media"
      ? [{ id: part.asset.asset_id, url: part.asset.url, kind: part.kind }]
      : [],
  );
}

export function characterParticipant(
  view: Pick<ConversationView, "participants"> | undefined,
): ParticipantView | null {
  return view?.participants.find((participant) => participant.role === "character") ?? null;
}

export function userParticipant(
  view: Pick<ConversationView, "participants"> | undefined,
): ParticipantView | null {
  return view?.participants.find((participant) => participant.role === "user") ?? null;
}

export interface Author {
  name: string;
  avatar: string | null;
}

export function authorOf(
  participants: readonly ParticipantView[],
  message: TimelineMessage,
): Author | undefined {
  if (message.role === "scene" || message.role === "system") return undefined;
  const historical = message.parts.find((part) => part.type === "historical_speaker");
  if (historical?.type === "historical_speaker") return { name: historical.name, avatar: historical.avatar?.url ?? null };
  const found =
    (message.author_participant_id
      ? participants.find((participant) => participant.id === message.author_participant_id)
      : undefined) ??
    participants.find(
      (participant) => participant.role === (message.role === "user" ? "user" : "character"),
    );
  return found ? { name: found.name, avatar: found.avatar?.url ?? null } : undefined;
}

export function sameDay(a: number, b: number): boolean {
  const left = new Date(a);
  const right = new Date(b);
  return (
    left.getFullYear() === right.getFullYear() &&
    left.getMonth() === right.getMonth() &&
    left.getDate() === right.getDate()
  );
}

export function formatTime(timestamp: number, locale: string): string {
  return new Intl.DateTimeFormat(locale, { hour: "2-digit", minute: "2-digit" }).format(timestamp);
}

export function formatDateTime(timestamp: number, locale: string): string {
  return new Intl.DateTimeFormat(locale, { dateStyle: "medium", timeStyle: "short" }).format(timestamp);
}

export type DayLabel = { kind: "today" } | { kind: "yesterday" } | { kind: "date"; text: string };

export function dayLabel(timestamp: number, now: number, locale: string): DayLabel {
  if (sameDay(timestamp, now)) return { kind: "today" };
  if (sameDay(timestamp, now - 24 * 60 * 60 * 1000)) return { kind: "yesterday" };
  return {
    kind: "date",
    text: new Intl.DateTimeFormat(locale, { dateStyle: "long" }).format(timestamp),
  };
}

export interface MessageStats {
  model: string | null;
  promptTokens: number | null;
  completionTokens: number | null;
  tokensPerSecond: number | null;
  firstTokenSeconds: number | null;
}

function numberAt(record: Record<string, unknown>, key: string): number | null {
  const value = record[key];
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

function modelLabel(value: unknown): string | null {
  if (typeof value !== "string" || value.trim() === "") return null;
  const file = value.split(/[\\/]/).pop() ?? value;
  return file.replace(/\.gguf$/i, "");
}

/** Reads the local runtime's summary keys (`modelName`, `promptTokens`, `completionTokens`, `ttftMs`, `decodeTokensPerSecond`) and fills tokens and model from the provider's usage where the summary has none; anything missing stays null. */
export function statsOf(summary: unknown, usage?: MessageUsageView | null): MessageStats | null {
  const record =
    typeof summary === "object" && summary !== null && !Array.isArray(summary)
      ? (summary as Record<string, unknown>)
      : {};
  const firstTokenMs = numberAt(record, "ttftMs");
  const stats: MessageStats = {
    model: modelLabel(record.modelName) ?? modelLabel(usage?.model_name),
    promptTokens: numberAt(record, "promptTokens") ?? usage?.input_tokens ?? null,
    completionTokens: numberAt(record, "completionTokens") ?? usage?.output_tokens ?? null,
    tokensPerSecond: numberAt(record, "decodeTokensPerSecond"),
    firstTokenSeconds: firstTokenMs === null ? null : firstTokenMs / 1000,
  };
  const any = Object.values(stats).some((value) => value !== null);
  return any ? stats : null;
}

/** The loaded messages oldest first, from pages kept newest first. */
export function flattenPages<T extends { page: { items: TimelineMessage[] } }>(
  pages: readonly T[],
): TimelineMessage[] {
  const seen = new Set<string>();
  const out: TimelineMessage[] = [];
  for (const page of [...pages].reverse()) {
    for (const message of page.page.items) {
      if (seen.has(message.id)) continue;
      seen.add(message.id);
      out.push(message);
    }
  }
  return out;
}

export function spacing(group: Group, gap: "tight" | "normal" | "relaxed" = "relaxed"): string {
  return group === "start" || group === "only"
    ? { tight: "mt-2", normal: "mt-3", relaxed: "mt-5" }[gap]
    : "mt-1";
}
