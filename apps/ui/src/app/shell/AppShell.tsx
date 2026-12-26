import {
  AppShell as CrispAppShell,
  cn,
  CrispStringsProvider,
  icon,
  IconButton,
  TitleBar,
  useCompactLayout,
  type NavDestination,
} from "@lettuceai/crisp";
import { useQuery } from "@tanstack/react-query";
import { Outlet, rootRouteId, useLocation, useMatches, useNavigate, useRouteContext } from "@tanstack/react-router";
import { useEffect, useState } from "react";
import { ArrowLeft, Compass, House, Library, MessageSquare, PanelLeft, Settings, Users } from "lucide-react";
import { useTranslation } from "react-i18next";
import { appStatusQuery } from "@/api/app-status-query";
import type { WindowEdge } from "@/api/window-controls";
import { useSidebarOnDetailPages } from "@/shared/hooks/useSidebarOnDetailPages";
import { useChatNavigation } from "@/features/conversations";
import { ChatMenu, SidebarRecents, type ChatMenuTarget } from "@/features/home";
import { EidosUpgradeSheet } from "@/entities/embedding";
import { AppUpdateNotice, BuiltInUpdateNotice, isSettingsSection, SidebarSettings, WhatsNewSheet } from "@/features/settings";
import { LibraryCreateSheet } from "@/features/library";
import { OpenedFiles, RestoredModelsSheet } from "@/features/opened-files";
import { GuidedTours } from "@/entities/guided-tour";
import { DownloadsMenu, DownloadsProvider } from "@/entities/download";
import { useSidebarExpanded } from "./sidebarState";
import { destinations, destinationOf, isPrimaryPage, type Destination } from "./navigation";
import { useAndroidBack } from "./useAndroidBack";
import { useWindowController } from "./useWindowController";

const resizeEdges: readonly [WindowEdge, string][] = [
  ["North", "inset-x-2 top-0 h-1 cursor-n-resize"],
  ["South", "inset-x-2 bottom-0 h-1 cursor-s-resize"],
  ["East", "inset-y-2 right-0 w-1 cursor-e-resize"],
  ["West", "inset-y-2 left-0 w-1 cursor-w-resize"],
  ["NorthWest", "left-0 top-0 h-2 w-2 cursor-nw-resize"],
  ["NorthEast", "right-0 top-0 h-2 w-2 cursor-ne-resize"],
  ["SouthWest", "left-0 bottom-0 h-2 w-2 cursor-sw-resize"],
  ["SouthEast", "right-0 bottom-0 h-2 w-2 cursor-se-resize"],
];

export function AppShell() {
  const { t } = useTranslation();
  const api = useRouteContext({ from: "__root__", select: (context) => context.api });
  const { data: status } = useQuery(appStatusQuery(api));
  const requestedPathname = useLocation({ select: (location) => location.pathname });
  const renderedPathname = useMatches({
    select: (matches) => {
      const leaf = matches.at(-1);
      return leaf && leaf.routeId !== rootRouteId ? leaf.pathname : null;
    },
  });
  const pathname = renderedPathname ?? requestedPathname;
  const navigate = useNavigate();
  const compact = useCompactLayout();
  const platform = status?.platform ?? "other";
  const mobile = platform === "android" || platform === "ios";
  const desktop = !mobile;
  const windowPlatform = platform === "macos" || platform === "windows" ? platform : "linux";
  const { controller, expanded, failed, perform } = useWindowController(platform);
  const welcome = pathname === "/welcome" || pathname === "/welcome-back";
  const tabs = compact || mobile;
  const { enabled: sidebarOnDetailPages } = useSidebarOnDetailPages(api);
  const mainScreen = isPrimaryPage(pathname);
  const destination = destinationOf(pathname);
  const [origin, setOrigin] = useState<Destination>("chats");
  if (destination && destination !== "settings" && destination !== origin) setOrigin(destination);
  const navigationHidden = !mainScreen && (tabs || !sidebarOnDetailPages);
  useAndroidBack(platform, welcome || mainScreen);
  const [sidebarOpen, setSidebarOpen] = useSidebarExpanded(api);
  const [createOpen, setCreateOpen] = useState(false);
  const chats = useChatNavigation();
  const [chatMenu, setChatMenu] = useState<ChatMenuTarget | null>(null);
  const first: NavDestination<Destination> = tabs
    ? { id: "chats", label: t("navigation.chats"), icon: <MessageSquare data-tour-id="nav-chats" size={icon.lg} /> }
    : { id: "chats", label: t("navigation.home"), icon: <House data-tour-id="nav-chats" size={icon.lg} /> };
  const items: NavDestination<Destination>[] = [
    first,
    { id: "groups", label: t("navigation.groups"), icon: <Users data-tour-id="nav-groups" size={icon.lg} /> },
    { id: "discover", label: t("navigation.discover"), icon: <Compass data-tour-id="nav-discover" size={icon.lg} /> },
    { id: "library", label: t("navigation.library"), icon: <Library data-tour-id="nav-library" size={icon.lg} /> },
  ];
  const settings: NavDestination<Destination> = {
    id: "settings",
    label: t("navigation.settings"),
    icon: <Settings data-tour-id="top-settings" size={icon.lg} />,
  };
  const inSettings = pathname === "/settings" || pathname.startsWith("/settings/");
  const settingsMode = inSettings && !tabs && sidebarOnDetailPages;
  const backToApp: NavDestination<Destination> = {
    id: "chats",
    label: t("navigation.backToApp"),
    icon: <ArrowLeft size={icon.lg} />,
  };
  const section = pathname.startsWith("/settings/")
    ? (pathname.slice("/settings/".length).split("/")[0] ?? "")
    : "";
  useEffect(() => {
    if (settingsMode && pathname === "/settings")
      void navigate({ to: "/settings/$section", params: { section: "about" }, replace: true });
  }, [settingsMode, pathname, navigate]);
  const titleBar = desktop ? (
    <TitleBar
      title={t("app.name")}
      platform={windowPlatform}
      className="relative [&>div:first-child]:pointer-events-none"
      {...(controller
        ? {
            onMinimize: () => perform(() => controller.minimize()),
            onMaximize: () => perform(() => controller.toggleMaximize()),
            onClose: () => perform(() => controller.close()),
          }
        : {})}
    >
      {!tabs && !navigationHidden && !welcome && (
        <IconButton
          label={t(sidebarOpen ? "navigation.collapseSidebar" : "navigation.expandSidebar")}
          size="sm"
          aria-expanded={sidebarOpen}
          data-tauri-drag-region="false"
          className={cn("pointer-events-auto", windowPlatform !== "macos" && "ml-2")}
          onClick={() => setSidebarOpen(!sidebarOpen)}
        >
          <PanelLeft size={icon.lg} />
        </IconButton>
      )}
      <DownloadsMenu />
    </TitleBar>
  ) : null;
  return (
    <DownloadsProvider api={api}>
      <CrispStringsProvider
        strings={{
          navPrimary: t("navigation.primary"),
          navCreate: t("navigation.create"),
          navCollapse: t("navigation.collapse"),
          navCollapseSidebar: t("navigation.collapseSidebar"),
          navExpandSidebar: t("navigation.expandSidebar"),
          titleBarMinimize: t("window.minimize"),
          titleBarMaximize: t("window.maximize"),
          titleBarClose: t("window.close"),
        }}
      >
        <div
          data-mobile-route-page={mobile || undefined}
          className={cn(
            "relative flex h-full min-h-0 flex-col overflow-clip bg-surface text-fg",
            desktop && !expanded && "rounded-2xl ring-1 ring-inset ring-line",
          )}
        >
          {failed && (
            <p role="alert" className="shrink-0 bg-danger/10 px-4 py-2 text-sm text-danger">
              {t("window.failed")}
            </p>
          )}
          {welcome ? (
            <>
              {titleBar}
              <div className="@container relative min-h-0 flex-1 overflow-clip">
                <Outlet />
              </div>
            </>
          ) : (
            <CrispAppShell
              className={cn(
                "overflow-clip",
                !tabs &&
                  !sidebarOpen &&
                  "[&_nav_.scrollbar-thin]:[scrollbar-width:none] [&_nav_.scrollbar-thin::-webkit-scrollbar]:hidden",
              )}
              items={settingsMode ? [backToApp] : items}
              {...(tabs || settingsMode ? {} : { footerItems: [settings] })}
              value={destination ?? origin}
              onChange={(id) => {
                void navigate({ to: destinations[id] });
              }}
              {...(tabs
                ? { onCreate: () => setCreateOpen(true), createLabel: t("navigation.create") }
                : {})}
              navStyle={
                navigationHidden ? "header" : tabs ? "tabs" : sidebarOpen ? "sidebar" : "rail"
              }
              {...(tabs
                ? {}
                : {
                    ...(settingsMode
                      ? {
                          navSection: (
                            <SidebarSettings
                              active={isSettingsSection(section) ? section : null}
                              onOpen={(id) => {
                                void navigate({
                                  to: "/settings/$section",
                                  params: { section: id },
                                });
                              }}
                            />
                          ),
                        }
                      : {
                          onCreate: () => setCreateOpen(true),
                          createLabel: t("navigation.create"),
                          navSection: (
                            <SidebarRecents
                              api={api}
                              onOpen={(chat) => chats.openConversation(chat.id)}
                              heldId={chatMenu?.chat.id ?? null}
                              onMenu={setChatMenu}
                            />
                          ),
                        }),
                  })}
              titleBar={titleBar}
            >
              <Outlet />
            </CrispAppShell>
          )}
          <LibraryCreateSheet api={api} open={createOpen} onClose={() => setCreateOpen(false)} />
          <ChatMenu api={api} target={chatMenu} onClose={() => setChatMenu(null)} />
          <OpenedFiles api={api} held={welcome} />
          <WhatsNewSheet />
          {!welcome && <BuiltInUpdateNotice api={api} />}
          {!welcome && <AppUpdateNotice api={api} />}
          {!welcome && <EidosUpgradeSheet api={api} />}
          <RestoredModelsSheet api={api} />
          <GuidedTours key={pathname} api={api} pathname={pathname} mobile={mobile} status={status} />
          {controller &&
            desktop &&
            windowPlatform !== "macos" &&
            !expanded &&
            resizeEdges.map(([edge, className]) => (
              <div
                key={edge}
                aria-hidden
                className={cn("absolute z-50 touch-none", className)}
                onPointerDown={(event) => {
                  if (event.button !== 0) return;
                  event.preventDefault();
                  perform(() => controller.resize(edge));
                }}
              />
            ))}
        </div>
      </CrispStringsProvider>
    </DownloadsProvider>
  );
}
