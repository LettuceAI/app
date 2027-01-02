import type { AppEvent, LibraryInteractionMode, PromptKind } from "./generated/bindings";

export const queryKeys = {
  creator: {
    all: ["creator"] as const,
    lists: ["creator", "list"] as const,
    detail: (id: string) => ["creator", "detail", id] as const,
  },
  logs: { all: ["logs"] as const },
  app: {
    all: ["app"] as const,
    status: () => [...queryKeys.app.all, "status"] as const,
    update: () => [...queryKeys.app.all, "update"] as const,
  },
  conversations: {
    all: ["conversations"] as const,
    drafts: ["conversations", "draft"] as const,
    draft: (conversationId: string) => [...queryKeys.conversations.drafts, conversationId] as const,
    lists: () => [...queryKeys.conversations.all, "list"] as const,
    detail: (conversationId: string) =>
      [...queryKeys.conversations.all, "detail", conversationId] as const,
    messages: (conversationId: string) =>
      [...queryKeys.conversations.detail(conversationId), "messages"] as const,
    sceneCast: (conversationId: string, messageId: string) =>
      [...queryKeys.conversations.messages(conversationId), "scene-cast", messageId] as const,
  },
  memory: {
    all: ["memory"] as const,
    detail: (conversationId: string) => [...queryKeys.memory.all, conversationId] as const,
    perspective: (conversationId: string, characterId: string) =>
      [...queryKeys.memory.detail(conversationId), "perspective", characterId] as const,
    partSources: (conversationId: string, partId: string) => [...queryKeys.memory.detail(conversationId), "part-sources", partId] as const,
  },
  characters: {
    all: ["characters"] as const,
    list: () => [...queryKeys.characters.all, "list"] as const,
    draftDefault: (mode: LibraryInteractionMode = "roleplay") =>
      [...queryKeys.characters.all, "draft-default", mode] as const,
  },
  groups: {
    all: ["groups"] as const,
    list: () => ["groups", "list"] as const,
  },
  prompts: {
    all: ["prompts"] as const,
    list: (kind: PromptKind) => [...queryKeys.prompts.all, "list", kind] as const,
  },
  library: { all: ["library"] as const, counts: () => ["library", "counts"] as const },
  personas: { all: ["personas"] as const, list: () => ["personas", "list"] as const },
  lorebooks: {
    all: ["lorebooks"] as const,
    list: () => ["lorebooks", "list"] as const,
    previews: () => ["lorebooks", "trigger-preview"] as const,
  },
  lorebookProjects: { all: ["lorebook-projects"] as const },
  home: {
    all: ["home"] as const,
    characters: () => [...queryKeys.home.all, "characters"] as const,
  },
  media: {
    all: ["media"] as const,
    library: () => [...queryKeys.media.all, "library"] as const,
    avatarGradient: (assetId: string) =>
      [...queryKeys.media.all, "avatar-gradient", assetId] as const,
  },
  settings: {
    all: ["settings"] as const,
    detail: () => ["settings", "detail"] as const,
    filterLog: () => ["settings", "content-filter"] as const,
  },
  providers: {
    all: ["providers"] as const,
    catalog: () => [...queryKeys.providers.all, "catalog"] as const,
    accounts: () => [...queryKeys.providers.all, "accounts"] as const,
    models: (accountId: string) => [...queryKeys.providers.all, "models", accountId] as const,
  },
  models: {
    all: ["models"] as const,
    list: () => [...queryKeys.models.all, "list"] as const,
  },
  audioProviders: { all: ["audio-providers"] as const },
  voices: {
    all: ["voices"] as const,
    user: () => [...queryKeys.voices.all, "user"] as const,
    providerVoices: (providerId: string) => [...queryKeys.voices.all, "provider-voices", providerId] as const,
    models: (providerType: string, design: boolean, providerId?: string) => [...queryKeys.voices.all, "models", providerType, design, ...(providerId ? [providerId] : [])] as const,
    cache: () => [...queryKeys.voices.all, "cache"] as const,
    kokoroVariants: () => [...queryKeys.voices.all, "kokoro", "variants"] as const,
    kokoroInventory: (variant: string) => [...queryKeys.voices.all, "kokoro", "inventory", variant] as const,
    kokoroAvailable: () => [...queryKeys.voices.all, "kokoro", "available"] as const,
  },
  companions: {
    all: ["companions"] as const,
    emotion: () => ["companions", "emotion"] as const,
    state: (conversationId: string) => ["companions", "state", conversationId] as const,
    soul: (conversationId: string, characterId?: string) => ["companions", "soul", conversationId, ...(characterId ? [characterId] : [])] as const,
    effects: (conversationId: string) => ["companions", "effect", conversationId] as const,
    effect: (conversationId: string, messageId: string) => ["companions", "effect", conversationId, messageId] as const,
    group: (conversationId: string) => ["companions", "group", conversationId] as const,
    groupState: (conversationId: string) => ["companions", "group", conversationId, "state"] as const,
    groupEffects: (conversationId: string, messageId: string) => ["companions", "group", conversationId, "effects", messageId] as const,
    groupAudience: (conversationId: string, messageId: string) => ["companions", "group", conversationId, "audience", messageId] as const,
  },
  characterNotes: {
    all: ["character-notes"] as const,
    list: (characterId: string) => ["character-notes", "list", characterId] as const,
  },
  groupNotes: {
    all: ["group-notes"] as const,
    list: (groupId: string) => ["group-notes", "list", groupId] as const,
  },
  localModels: { all: ["local-models"] as const },
  loras: { all: ["loras"] as const },
  localImages: { all: ["local-images"] as const },
  civitai: {
    all: ["civitai"] as const,
    auth: () => ["civitai", "auth"] as const,
    search: (query: string, sort: string, period: string, base: string) =>
      ["civitai", "search", query, sort, period, base] as const,
    model: (modelId: number) => ["civitai", "model", modelId] as const,
  },
  speech: { all: ["speech"] as const },
  usage: {
    all: ["usage"] as const,
    time: () => ["usage", "time"] as const,
    clock: () => ["usage", "clock"] as const,
    nano: (id: string) => ["usage", "nano", id] as const,
  },
  llmMetrics: {
    all: ["llm-metrics"] as const,
    list: () => ["llm-metrics", "list"] as const,
    detail: (id: string) => ["llm-metrics", "detail", id] as const,
  },
  backups: { all: ["backups"] as const, list: () => ["backups", "list"] as const },
  sync: {
    all: ["sync"] as const,
    status: () => [...queryKeys.sync.all, "status"] as const,
    conflicts: () => [...queryKeys.sync.all, "conflicts"] as const,
  },
  embedding: {
    all: ["embedding"] as const,
    status: () => [...queryKeys.embedding.all, "status"] as const,
  },
  downloads: { all: ["downloads"] as const, list: () => ["downloads", "list"] as const },
  jobs: {
    all: ["jobs"] as const,
    lists: () => [...queryKeys.jobs.all, "list"] as const,
    detail: (jobId: string) => [...queryKeys.jobs.all, "detail", jobId] as const,
  },
};

export type QueryKeyPrefix = readonly unknown[];

type AppEventOf<T extends AppEvent["type"]> = Extract<AppEvent, { type: T }>;

type AppEventInvalidations = {
  [T in AppEvent["type"]]?: (event: AppEventOf<T>) => readonly QueryKeyPrefix[];
};

/** Which cached queries an application event makes stale; each key invalidates everything under it. */
export const appEventInvalidations: AppEventInvalidations = {
  message_scene_image_changed: (event) => [queryKeys.conversations.messages(event.conversation_id)],
  generation_settled: (event) => [
    queryKeys.usage.all,
    queryKeys.conversations.lists(),
    queryKeys.home.characters(),
    queryKeys.groups.all,
    queryKeys.media.library(),
    queryKeys.library.counts(),
    queryKeys.conversations.detail(event.conversation_id),
    queryKeys.memory.detail(event.conversation_id),
    queryKeys.companions.group(event.conversation_id),
    queryKeys.companions.effects(event.conversation_id),
    queryKeys.companions.state(event.conversation_id),
    queryKeys.lorebooks.previews(),
  ],
  conversation_changed: (event) => [
    queryKeys.conversations.lists(),
    queryKeys.home.characters(),
    queryKeys.groups.all,
    queryKeys.conversations.detail(event.conversation_id),
    queryKeys.memory.detail(event.conversation_id),
    queryKeys.companions.group(event.conversation_id),
    queryKeys.companions.effects(event.conversation_id),
    queryKeys.companions.state(event.conversation_id),
    queryKeys.lorebooks.previews(),
  ],
  conversation_removed: () => [
    queryKeys.conversations.lists(),
    queryKeys.home.characters(),
    queryKeys.groups.all,
    queryKeys.lorebooks.previews(),
  ],
  memory_changed: (event) => [queryKeys.memory.detail(event.conversation_id), queryKeys.companions.soul(event.conversation_id)],
  message_effect_settled: (event) => [queryKeys.companions.effect(event.conversation_id, event.message_id), queryKeys.companions.state(event.conversation_id), queryKeys.companions.group(event.conversation_id)],
  required_models_changed: () => [queryKeys.conversations.all],
  onnx_models_unloaded: () => [
    queryKeys.conversations.all,
    queryKeys.embedding.all,
    queryKeys.speech.all,
  ],
  character_changed: () => [
    queryKeys.lorebooks.previews(),
    queryKeys.characters.all,
    queryKeys.home.characters(),
    queryKeys.groups.all,
    queryKeys.library.all,
    queryKeys.media.library(),
    queryKeys.memory.all,
  ],
  persona_changed: () => [
    queryKeys.lorebooks.previews(),
    queryKeys.personas.all,
    queryKeys.conversations.all,
    queryKeys.library.all,
    queryKeys.media.library(),
  ],
  group_changed: () => [queryKeys.groups.all, queryKeys.lorebooks.previews()],
  lorebooks_changed: () => [
    queryKeys.lorebookProjects.all,
    queryKeys.lorebooks.all,
    queryKeys.conversations.all,
    queryKeys.library.all,
    queryKeys.media.library(),
  ],
  local_model_runtime_report_changed: () => [["llama", "context"]],
  models_changed: () => [
    queryKeys.companions.all,
    queryKeys.models.all,
    queryKeys.providers.all,
    queryKeys.settings.all,
    queryKeys.localModels.all,
    queryKeys.localImages.all,
    queryKeys.speech.all,
  ],
  database_reloaded: () => [[]],
  settings_changed: (event) =>
    event.section === "ui_state"
      ? [queryKeys.settings.all, queryKeys.app.status()]
      : [
          queryKeys.settings.all,
          queryKeys.lorebooks.previews(),
          queryKeys.providers.all,
          queryKeys.audioProviders.all,
          queryKeys.models.all,
          ...(event.section === "ui_preferences" ? [queryKeys.conversations.all] : []),
          ...(event.section === "general" ? [queryKeys.localImages.all] : []),
        ],
  content_filter_hit: () => [queryKeys.settings.filterLog()],
  app_usage_changed: () => [queryKeys.usage.time(), queryKeys.usage.clock()],
  provider_quota: (event) => [queryKeys.usage.nano(event.account_id)],
  prompts_changed: () => [queryKeys.prompts.all],
  sync_conflicts_changed: () => [queryKeys.sync.conflicts()],
  job_updated: (event) => [
    ...(event.job.kind === "creation_run" && event.job.subject.kind === "creation_project"
      ? [queryKeys.creator.detail(event.job.subject.id), queryKeys.creator.lists]
      : []),
    ...(event.job.subject_detail?.type === "lorebook_project"
      ? [queryKeys.lorebookProjects.all]
      : []),
    queryKeys.jobs.lists(),
    queryKeys.jobs.detail(event.job.id),
    ...(["succeeded", "failed", "cancelled", "interrupted"].includes(event.job.state)
      ? [queryKeys.usage.all]
      : []),
    ...(event.job.state === "succeeded"
      ? [queryKeys.media.library(), queryKeys.library.counts()]
      : []),
    ...(event.job.kind === "speech_transcribe" &&
    ["succeeded", "failed", "cancelled", "interrupted"].includes(event.job.state)
      ? [queryKeys.speech.all]
      : []),
    ...((event.job.kind === "artifact_install" || event.job.kind === "maintenance") &&
    ["succeeded", "failed", "cancelled", "interrupted"].includes(event.job.state)
      ? [
          queryKeys.localImages.all,
          queryKeys.loras.all,
          queryKeys.speech.all,
          queryKeys.companions.all,
        ]
      : []),
  ],
};

/** The keys to invalidate for `event`; an event type the table does not know invalidates nothing. */
export function invalidationsFor(event: AppEvent): readonly QueryKeyPrefix[] {
  const table = appEventInvalidations as Record<
    string,
    ((event: AppEvent) => readonly QueryKeyPrefix[]) | undefined
  >;
  const rule = Object.hasOwn(table, event.type) ? table[event.type] : undefined;
  return rule ? rule(event) : [];
}
