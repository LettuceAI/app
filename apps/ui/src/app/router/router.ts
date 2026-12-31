import {
  createRootRouteWithContext,
  createRoute,
  createRouter,
  notFound,
  redirect,
  type RouterHistory,
} from "@tanstack/react-router";
import type { QueryClient } from "@tanstack/react-query";
import { appStatusQuery } from "@/api/app-status-query";
import { queryKeys } from "@/api/query-keys";
import type { AppStatus, SettingsView } from "@/api/generated/bindings";
import type { ApiClient } from "@/api/client";
import { CreateCharacterPage, EditCharacterPage } from "@/features/characters";
import { CreatePersonaPage, EditPersonaPage } from "@/features/personas";
import { CreatorListPage, CreatorPage } from "@/features/creator";
import { PlaygroundPage } from "@/features/playground";
import {
  ChatBranchesPage,
  ChatMessageDebugPage,
  ChatHistoryPage,
  ChatMemoryPage,
  ChatCompanionPage,
  ConversationPage,
  timelineQuery,
} from "@/features/conversations";
import {
  LibraryPage,
  NewLorebookPage,
  LorebookProjectPage,
  LorebookEditorPage,
  LorebookPreviewPage,
  validateLibrarySearch,
  type LibraryFilter,
} from "@/features/library";
import { GroupsPage, CreateGroupPage, EditGroupPage } from "@/features/groups";
import { HomePage } from "@/features/home";
import { OnboardingPage } from "@/features/onboarding";
import {
  builtSettingsSections,
  isSettingsSection,
  ModelEditorPage,
  ModelBrowserPage,
  RuntimeDefaultsPage,
  type BrowserSearch,
  SettingsIndexPage,
  SettingsSectionPage,
  SyncConflictsPage,
} from "@/features/settings";
import { WelcomeBackPage } from "@/features/welcome-back";
import { RouteErrorState } from "../error-boundaries/RouteErrorState";
import { RouteNotFound } from "../error-boundaries/RouteNotFound";
import { AppShell } from "../shell/AppShell";
import { DiscoverPage } from "@/features/discover";
import { PendingScreen } from "../shell/PendingScreen";
import { isPrimaryPage } from "../shell/navigation";
import {
  legacyMigrationOffered,
  onboardingCompleted,
  onboardingRedirect,
  welcomeBackPath,
  welcomePath,
} from "./onboarding-gate";

export interface RouterContext {
  api: ApiClient;
  queryClient: QueryClient;
}

const rootRoute = createRootRouteWithContext<RouterContext>()({
  validateSearch: (search: Record<string, unknown>): { settingsPanel?: "whatsNew" } => ({
    ...(search.settingsPanel === "whatsNew" ? { settingsPanel: "whatsNew" as const } : {}),
  }),
  beforeLoad: ({ context, location }) => {
    const query = appStatusQuery(context.api);
    const checkGate = (status: AppStatus) => {
      const setupReplay =
        onboardingCompleted(status) &&
        new URLSearchParams(location.searchStr).get("setup") === "true";
      const target = onboardingRedirect(
        { completed: onboardingCompleted(status), legacy: legacyMigrationOffered(status) },
        location.pathname,
        setupReplay,
      );
      if (target) throw redirect({ to: target, replace: true });
      return { setupReplay: setupReplay && location.pathname === welcomePath };
    };
    const cached = context.queryClient.getQueryData(query.queryKey);
    if (cached) {
      // Keep navigation synchronous once connected. Refresh invalidated status in
      // the background, just as ensureQueryData's revalidateIfStale did before.
      void context.queryClient.prefetchQuery(query);
      return checkGate(cached);
    }
    return context.queryClient.ensureQueryData(query).then(checkGate);
  },
  component: AppShell,
});

const homeRoute = createRoute({ getParentRoute: () => rootRoute, path: "/", component: HomePage });
const welcomeRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: welcomePath,
  validateSearch: (search: Record<string, unknown>): { setup?: true } => ({
    ...(search.setup === true || search.setup === "true" ? { setup: true as const } : {}),
  }),
  component: OnboardingPage,
});
const welcomeBackRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: welcomeBackPath,
  component: WelcomeBackPage,
});
const groupsRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/groups",
  component: GroupsPage,
});
const newGroupRoute = createRoute({ getParentRoute: () => rootRoute, path: "/groups/new", component: CreateGroupPage });
const editGroupRoute = createRoute({ getParentRoute: () => rootRoute, path: "/groups/$groupId/edit", component: EditGroupPage,
  validateSearch: (search: Record<string, unknown>): { section?: "group" | "members" | "scene" | "chat" | "appearance"; preview?: true } => ({
    ...(["group", "members", "scene", "chat", "appearance"].includes(String(search.section)) ? { section: search.section as "group" | "members" | "scene" | "chat" | "appearance" } : {}),
    ...(search.preview === true || search.preview === "true" ? { preview: true as const } : {}),
  }), });
const discoverRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/discover",
  component: DiscoverPage,
});
const libraryRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/library",
  component: LibraryPage,
  validateSearch: validateLibrarySearch,
  beforeLoad: ({ search }) => {
    if (search.create === "character") throw redirect({ to: "/characters/new", replace: true });
    if (search.create === "persona") throw redirect({ to: "/personas/new", replace: true });
    if (search.create === "lorebook")
      throw redirect({ to: "/library/lorebooks/new", replace: true });
  },
});
const newLorebookRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/library/lorebooks/new",
  component: NewLorebookPage,
  validateSearch: (
    search: Record<string, unknown>,
  ): { panel?: "character" | "persona" | "paste"; source?: string } => ({
    ...(["character", "persona", "paste"].includes(String(search.panel))
      ? { panel: search.panel as "character" | "persona" | "paste" }
      : {}),
    ...(typeof search.source === "string" ? { source: search.source } : {}),
  }),
});
const lorebookEditorRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/library/lorebooks/$lorebookId",
  component: LorebookEditorPage,
});
const lorebookPreviewRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/library/lorebooks/$lorebookId/preview",
  component: LorebookPreviewPage,
  validateSearch: (
    search: Record<string, unknown>,
  ): { character?: string; chat?: string } => ({
    ...(typeof search.character === "string" ? { character: search.character } : {}),
    ...(typeof search.chat === "string" ? { chat: search.chat } : {}),
  }),
});
const lorebookProjectRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/library/lorebooks/projects/$projectId",
  component: LorebookProjectPage,
  validateSearch: (
    search: Record<string, unknown>,
  ): {
    step?: "outline" | "entries" | "save";
    panel?: "plan" | "draft" | "refine";
    entry?: string;
  } => ({
    ...(["outline", "entries", "save"].includes(String(search.step))
      ? { step: search.step as "outline" | "entries" | "save" }
      : {}),
    ...(["plan", "draft", "refine"].includes(String(search.panel))
      ? { panel: search.panel as "plan" | "draft" | "refine" }
      : {}),
    ...(typeof search.entry === "string" ? { entry: search.entry } : {}),
  }),
});
type AvatarSearch = { avatarPanel?: true; avatarCrop?: true; avatarLibrary?: true | "banner" };
const validateAvatarPanel = (search: Record<string, unknown>): AvatarSearch => ({
  ...(search.avatarPanel === true || search.avatarPanel === "true" ? { avatarPanel: true as const } : {}),
  ...(search.avatarCrop === true || search.avatarCrop === "true" ? { avatarCrop: true as const } : {}),
  ...(search.avatarLibrary === "banner" ? { avatarLibrary: "banner" as const } : search.avatarLibrary === true || search.avatarLibrary === "true" ? { avatarLibrary: true as const } : {}),
});
const creatorPanels = ["history", "review", "model", "attach", "character", "persona"] as const;
type CreatorPanel = (typeof creatorPanels)[number];
const creatorListRoute = createRoute({ getParentRoute: () => rootRoute, path: "/creator", component: CreatorListPage });
const creatorRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/creator/$workflowId",
  component: CreatorPage,
  validateSearch: (search: Record<string, unknown>): { tab?: "chat" | "draft"; panel?: CreatorPanel } & AvatarSearch => ({
    ...(search.tab === "chat" || search.tab === "draft" ? { tab: search.tab } : {}),
    ...(creatorPanels.includes(String(search.panel) as CreatorPanel) ? { panel: search.panel as CreatorPanel } : {}),
    ...validateAvatarPanel(search),
  }),
});
const playgroundRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/playground",
  component: PlaygroundPage,
  beforeLoad: ({ context }) =>
    context.queryClient.ensureQueryData(appStatusQuery(context.api)).then((status) => {
      if (status.platform === "android" || status.platform === "ios") throw notFound();
    }),
});
const newCharacterRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/characters/new",
  component: CreateCharacterPage,
  validateSearch: validateAvatarPanel,
});
const editCharacterRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/characters/$characterId/edit",
  component: EditCharacterPage,
  validateSearch: (search: Record<string, unknown>): { tab?: "soul" | "appearance"; preview?: true } & AvatarSearch => ({ ...(search.tab === "soul" || search.tab === "appearance" ? { tab: search.tab } : {}), ...(search.preview === true || search.preview === "true" ? { preview: true as const } : {}), ...validateAvatarPanel(search) }),
});
const characterHistoryRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/characters/$characterId/history",
  component: ChatHistoryPage,
});
const newPersonaRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/personas/new",
  component: CreatePersonaPage,
  validateSearch: validateAvatarPanel,
});
const editPersonaRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/personas/$personaId/edit",
  component: EditPersonaPage,
  validateSearch: validateAvatarPanel,
});
const settingsRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/settings",
  component: SettingsIndexPage,
});
const settingsSectionRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/settings/$section",
  validateSearch: (
    search: Record<string, unknown>,
  ): {
    imagePicker?: "avatar" | "scene" | "writer";
    imagePrompt?: "avatar_generation" | "avatar_edit_request" | "scene_generation" | "scene_prompt_writer" | "design_reference_writer";
    localImageView?: "engine" | "models" | "bundle" | "loras";
    memoryView?: "saved" | "recall" | "summary" | "advanced";
    memoryScope?: "group";
    engineInstall?: boolean;
    civitaiModel?: number;
    prompt?: string;
    promptSource?: string;
    replyPicker?: "model" | "roleplay" | "conversational";
    creatorModel?: true;
    speechTab?: "model" | "vocabulary" | "corrections" | "examples";
    speechPanel?: "models" | "microphone" | "word" | "correction" | "example";
    speechItem?: string;
    voiceEditor?: string;
    voiceProvider?: string;
    voiceItem?: string;
    kokoro?: string;
    kokoroBlend?: string;
    kokoroBlendVoice?: string;
    kokoroEngine?: true;
    providersTab?: "audio";
    logFile?: string;
    logPanel?:
      | "line"
      | "filters"
      | "parts"
      | "time"
      | "more"
      | "report"
      | "delete-day"
      | "delete-all";
    logLine?: number;
    loreTab?: "scanning" | "lorebook" | "entry";
    lorePicker?: string;
    usageTab?: "overview" | "requests" | "time" | "nanogpt";
    usageRange?: "today" | "7d" | "30d" | "all";
    usageProvider?: string;
    usageStatus?: string;
    usageOperation?: string;
    usageModel?: string;
    usagePanel?: "request" | "clear";
    usageRequest?: string;
    usageAccount?: string;
    compTab?: "writer" | "emotions";
    compPicker?: "primary" | "fallback" | "prompt";
    custTab?: "general" | "theme" | "chat";
    custChat?: "normal" | "group";
    custPanel?: "preview" | "theme";
    custTheme?: string;
  } => ({
    ...(search.creatorModel === true || search.creatorModel === "true" ? { creatorModel: true as const } : {}),
    ...(typeof search.logFile === "string" ? { logFile: search.logFile } : {}),
    ...(["line", "filters", "parts", "time", "more", "report", "delete-day", "delete-all"].includes(
      String(search.logPanel),
    )
      ? {
          logPanel: search.logPanel as
            | "line"
            | "filters"
            | "parts"
            | "time"
            | "more"
            | "report"
            | "delete-day"
            | "delete-all",
        }
      : {}),
    ...(typeof search.logLine === "number" &&
    Number.isSafeInteger(search.logLine) &&
    search.logLine >= 0
      ? { logLine: search.logLine }
      : {}),
    ...(["scanning", "lorebook", "entry"].includes(String(search.loreTab))
      ? { loreTab: search.loreTab as "scanning" | "lorebook" | "entry" }
      : {}),
    ...(typeof search.lorePicker === "string" ? { lorePicker: search.lorePicker } : {}),
    ...(["overview", "requests", "time", "nanogpt"].includes(String(search.usageTab))
      ? { usageTab: search.usageTab as "overview" | "requests" | "time" | "nanogpt" }
      : {}),
    ...(["today", "7d", "30d", "all"].includes(String(search.usageRange))
      ? { usageRange: search.usageRange as "today" | "7d" | "30d" | "all" }
      : {}),
    ...(["all", "pending", "succeeded", "failed", "cancelled", "interrupted"].includes(
      String(search.usageStatus),
    )
      ? { usageStatus: search.usageStatus as string }
      : {}),
    ...(typeof search.usageProvider === "string" ? { usageProvider: search.usageProvider } : {}),
    ...(typeof search.usageOperation === "string" ? { usageOperation: search.usageOperation } : {}),
    ...(typeof search.usageModel === "string" ? { usageModel: search.usageModel } : {}),
    ...(typeof search.usageAccount === "string" ? { usageAccount: search.usageAccount } : {}),
    ...(search.usagePanel === "clear" ||
    (search.usagePanel === "request" &&
      typeof search.usageRequest === "string" &&
      search.usageRequest)
      ? { usagePanel: search.usagePanel }
      : {}),
    ...(search.usagePanel === "request" &&
    typeof search.usageRequest === "string" &&
    search.usageRequest
      ? { usageRequest: search.usageRequest }
      : {}),
    ...(search.compTab === "writer" || search.compTab === "emotions"
      ? { compTab: search.compTab }
      : {}),
    ...(["primary", "fallback", "prompt"].includes(String(search.compPicker))
      ? { compPicker: search.compPicker as "primary" | "fallback" | "prompt" }
      : {}),
    ...(["general", "theme", "chat"].includes(String(search.custTab))
      ? { custTab: search.custTab as "general" | "theme" | "chat" }
      : {}),
    ...(search.custPanel === "preview" || search.custPanel === "theme"
      ? { custPanel: search.custPanel }
      : {}),
    ...(search.custChat === "normal" || search.custChat === "group"
      ? { custChat: search.custChat }
      : {}),
    ...(typeof search.custTheme === "string" ? { custTheme: search.custTheme } : {}),
    ...(["model", "vocabulary", "corrections", "examples"].includes(String(search.speechTab))
      ? { speechTab: search.speechTab as "model" | "vocabulary" | "corrections" | "examples" }
      : {}),
    ...(["models", "microphone", "word", "correction", "example"].includes(
      String(search.speechPanel),
    )
      ? {
          speechPanel: search.speechPanel as
            | "models"
            | "microphone"
            | "word"
            | "correction"
            | "example",
        }
      : {}),
    ...(typeof search.speechItem === "string" && search.speechItem
      ? { speechItem: search.speechItem }
      : {}),
    ...(typeof search.voiceEditor === "string" && search.voiceEditor ? { voiceEditor: search.voiceEditor } : {}),
    ...(typeof search.voiceProvider === "string" && search.voiceProvider && typeof search.voiceItem === "string" && search.voiceItem
      ? { voiceProvider: search.voiceProvider, voiceItem: search.voiceItem }
      : {}),
    ...(typeof search.kokoro === "string" && search.kokoro ? { kokoro: search.kokoro } : {}),
    ...(typeof search.kokoro === "string" && search.kokoro && typeof search.kokoroBlend === "string" && search.kokoroBlend
      ? { kokoroBlend: search.kokoroBlend }
      : {}),
    ...(typeof search.kokoro === "string" && search.kokoroBlend === "new" && typeof search.kokoroBlendVoice === "string" && search.kokoroBlendVoice
      ? { kokoroBlendVoice: search.kokoroBlendVoice }
      : {}),
    ...(typeof search.kokoro === "string" && search.kokoro && (search.kokoroEngine === true || search.kokoroEngine === "true")
      ? { kokoroEngine: true as const }
      : {}),
    ...(search.providersTab === "audio" ? { providersTab: "audio" as const } : {}),
    ...(search.replyPicker === "model" ||
    search.replyPicker === "roleplay" ||
    search.replyPicker === "conversational"
      ? { replyPicker: search.replyPicker }
      : {}),
    ...(typeof search.prompt === "string" && search.prompt ? { prompt: search.prompt } : {}),
    ...(search.prompt === "new" && typeof search.promptSource === "string" && search.promptSource
      ? { promptSource: search.promptSource }
      : {}),
    ...(search.imagePicker === "avatar" ||
    search.imagePicker === "scene" ||
    search.imagePicker === "writer"
      ? { imagePicker: search.imagePicker }
      : {}),
    ...(typeof search.imagePrompt === "string" && ["avatar_generation", "avatar_edit_request", "scene_generation", "scene_prompt_writer", "design_reference_writer"].includes(search.imagePrompt)
      ? { imagePrompt: search.imagePrompt as "avatar_generation" | "avatar_edit_request" | "scene_generation" | "scene_prompt_writer" | "design_reference_writer" }
      : {}),
    ...(search.memoryView === "saved" || search.memoryView === "recall" || search.memoryView === "summary" || search.memoryView === "advanced" ? { memoryView: search.memoryView } : {}),
    ...(search.memoryScope === "group" ? { memoryScope: "group" as const } : {}),
    ...(search.localImageView === "engine" ||
    search.localImageView === "models" ||
    search.localImageView === "bundle" ||
    search.localImageView === "loras"
      ? { localImageView: search.localImageView }
      : {}),
    ...(search.localImageView === "engine" && search.engineInstall === true
      ? { engineInstall: true }
      : {}),
    ...(search.localImageView === "loras" &&
    typeof search.civitaiModel === "number" &&
    Number.isSafeInteger(search.civitaiModel) &&
    search.civitaiModel > 0
      ? { civitaiModel: search.civitaiModel }
      : {}),
  }),
  beforeLoad: ({ params, context }) => {
    if (!isSettingsSection(params.section) || !builtSettingsSections.has(params.section))
      throw notFound();
    if (params.section === "performance")
      return context.queryClient.ensureQueryData(appStatusQuery(context.api)).then((status) => {
        if (status.platform === "android" || status.platform === "ios") throw notFound();
      });
    if (params.section !== "developer") return;
    return context.queryClient
      .ensureQueryData({
        queryKey: queryKeys.settings.detail(),
        queryFn: () => context.api.call("settingsGet"),
      })
      .then((settings) => {
        if (!settings.global.developer_mode_enabled) throw notFound();
      });
  },
  component: SettingsSectionPage,
});

const chatRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/chat/$conversationId",
  loader: {
    staleReloadMode: "blocking",
    handler: async ({ context, params }) => {
      const { api, queryClient } = context;
      const platform = queryClient.getQueryData<AppStatus>(queryKeys.app.status())?.platform;
      if (platform === "android" || platform === "ios") {
        await queryClient.ensureInfiniteQueryData(timelineQuery(api, params.conversationId)).catch(() => undefined);
      }
    },
  },
  validateSearch: (search: Record<string, unknown>): { panel?: "settings"; message?: string; sceneImage?: string } => ({
    ...(search.panel === "settings" ? { panel: "settings" as const } : {}),
    ...(typeof search.sceneImage === "string" && search.sceneImage !== "" ? { sceneImage: search.sceneImage } : {}),
    ...(typeof search.message === "string" && search.message !== ""
      ? { message: search.message }
      : {}),
  }),
  component: ConversationPage,
});
const chatSettingsRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/chat/$conversationId/settings",
  beforeLoad: ({ params }) => {
    throw redirect({
      to: "/chat/$conversationId",
      params: { conversationId: params.conversationId },
      search: { panel: "settings" },
      replace: true,
    });
  },
});
const chatMemoryRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/chat/$conversationId/memory",
  validateSearch: (search: Record<string, unknown>): { scope?: string } =>
    typeof search.scope === "string" && search.scope !== "" ? { scope: search.scope } : {},
  component: ChatMemoryPage,
});
const chatCompanionRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/chat/$conversationId/companion",
  validateSearch: (search: Record<string, unknown>): { tab?: "relationship" | "memories" | "soul" | "activity" } =>
    search.tab === "relationship" || search.tab === "memories" || search.tab === "soul" || search.tab === "activity" ? { tab: search.tab } : { tab: "relationship" },
  component: ChatCompanionPage,
});
const chatBranchesRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/chat/$conversationId/branches",
  component: ChatBranchesPage,
});
const chatMessageDebugRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/chat/$conversationId/debug/$messageId",
  beforeLoad: ({ context }) =>
    context.queryClient
      .ensureQueryData({
        queryKey: queryKeys.settings.detail(),
        queryFn: () => context.api.call("settingsGet"),
      })
      .then((settings) => {
        if (!settings.global.developer_mode_enabled) throw notFound();
      }),
  component: ChatMessageDebugPage,
});

const modelBrowserRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/settings/model-browser",
  component: ModelBrowserPage,
  validateSearch: (input: Record<string, unknown>): BrowserSearch => ({
    ...(input.token === true ? { token: true } : {}),
    ...(input.kind === "image" || input.kind === "text" ? { kind: input.kind } : {}),
    ...(input.view === "downloaded" ? { view: input.view } : {}),
    ...(typeof input.repo === "string" ? { repo: input.repo } : {}),
    ...(typeof input.author === "string" ? { author: input.author } : {}),
    ...(typeof input.destination === "string" ? { destination: input.destination } : {}),
    ...(input.tab === "info" || input.tab === "download" ? { tab: input.tab } : {}),
    ...(typeof input.profile === "string" ? { profile: input.profile } : {}),
    ...(typeof input.role === "string" ? { role: input.role } : {}),
    ...(input.imageStep === "search" || input.imageStep === "repo" || input.imageStep === "review"
      ? { imageStep: input.imageStep }
      : {}),
  }),
});

const syncConflictsRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/settings/sync/conflicts",
  component: SyncConflictsPage,
});
const runtimeDefaultsRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/settings/models/runtime-defaults",
  component: RuntimeDefaultsPage,
});
const newModelRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/settings/models/new",
  component: ModelEditorPage,
});
const editModelRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/settings/models/$modelId",
  component: ModelEditorPage,
});

const routeTree = rootRoute.addChildren([
  homeRoute,
  welcomeRoute,
  welcomeBackRoute,
  groupsRoute,
  newGroupRoute,
  editGroupRoute,
  discoverRoute,
  libraryRoute,
  newLorebookRoute,
  lorebookProjectRoute,
  lorebookEditorRoute,
  lorebookPreviewRoute,
  newCharacterRoute,
  creatorListRoute,
  creatorRoute,
  playgroundRoute,
  editCharacterRoute,
  characterHistoryRoute,
  newPersonaRoute,
  editPersonaRoute,
  settingsRoute,
  settingsSectionRoute,
  modelBrowserRoute,
  runtimeDefaultsRoute,
  syncConflictsRoute,
  newModelRoute,
  editModelRoute,
  chatRoute,
  chatSettingsRoute,
  chatMemoryRoute,
  chatCompanionRoute,
  chatBranchesRoute,
  chatMessageDebugRoute,
]);

export interface AppRouterOptions {
  history?: RouterHistory;
}

function returnsToParentPage(from: string, to: string): boolean {
  if (to === "/") return from !== welcomePath && from !== welcomeBackPath;
  return from.startsWith(`${to}/`)
    || (to === "/library" && (from.startsWith("/characters/") || from.startsWith("/personas/")))
    || (to === "/settings/models" && from === "/settings/model-browser");
}

export function createAppRouter(context: RouterContext, options: AppRouterOptions = {}) {
  const supportsPageTransitions =
    typeof window !== "undefined" && window.CSS?.supports?.("selector(:active-view-transition-type(page-forward))");
  return createRouter({
    routeTree,
    context,
    defaultErrorComponent: RouteErrorState,
    defaultNotFoundComponent: RouteNotFound,
    defaultPendingComponent: PendingScreen,
    defaultPendingMs: 150,
    defaultPendingMinMs: 0,
    defaultViewTransition: supportsPageTransitions ? {
      types: ({ fromLocation, toLocation, pathChanged }) => {
        const platform = context.queryClient.getQueryData<AppStatus>(queryKeys.app.status())?.platform;
        if (!fromLocation || !pathChanged || (platform !== "android" && platform !== "ios")
          || window.matchMedia("(prefers-reduced-motion: reduce)").matches) return false;
        const preferences = context.queryClient.getQueryData<SettingsView>(queryKeys.settings.detail())?.global?.ui_preferences;
        if (preferences?.pageTransitions === false) return false;

        if (isPrimaryPage(fromLocation.pathname) && isPrimaryPage(toLocation.pathname)) return false;

        const back = toLocation.state.__TSR_index < fromLocation.state.__TSR_index
          || returnsToParentPage(fromLocation.pathname, toLocation.pathname);
        return [back ? "page-back" : "page-forward"];
      },
    } : false,
    ...(options.history ? { history: options.history } : {}),
  });
}

export type AppRouter = ReturnType<typeof createAppRouter>;

declare module "@tanstack/history" {
  interface HistoryState {
    creatorPanelPushed?: boolean;
    hfBrowserPushed?: boolean | undefined;
    settingsPanelPushed?: boolean;
    setupReplayPushed?: boolean;
    speechPanelPushed?: boolean;
    voicesPanelPushed?: boolean;
    replyPickerPushed?: boolean;
    customizationPushed?: boolean;
    appearancePreviewPushed?: boolean;
    usagePushed?: boolean;
    logPanelPushed?: boolean;
    lorebookPanelPushed?: boolean;
    lorebookFlowPushed?: boolean;
    entityName?: string | undefined;
    companionPickerPushed?: boolean;
    promptPushed?: boolean;
    panelPushed?: boolean;
    panelView?: "starters";
    sceneImagePushed?: boolean;
    libraryOverlayPushed?: boolean;
    libraryFilter?: LibraryFilter;
    imagePickerPushed?: boolean;
    avatarPanelPushed?: boolean;
    avatarCropPushed?: boolean;
    avatarLibraryPushed?: boolean;
    localImagesPushed?: boolean;
    memoryPushed?: boolean;
    runtimePushed?: boolean;
    engineInstallPushed?: boolean;
    loraDetailPushed?: boolean;
    libraryKind?: "character" | "persona" | "lorebook";
  }
}

declare module "@tanstack/react-router" {
  interface Register {
    router: AppRouter;
  }
}
