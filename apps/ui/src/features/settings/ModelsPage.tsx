import { useState } from "react";
import { useNavigate } from "@tanstack/react-router";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import {
  Check,
  ChevronDown,
  Columns2,
  Copy,
  Cpu,
  Download,
  EthernetPort,
  Layers,
  List,
  Pencil,
  Plus,
  Search,
  Star,
  Trash2,
  Upload,
} from "lucide-react";
import {
  Badge,
  Button,
  icon,
  EmptyState,
  IconButton,
  Input,
  ListGroup,
  ListRow,
  ListRowButton,
  Menu,
  MenuContent,
  MenuItem,
  MenuTrigger,
  Page,
  Sheet,
  Skeleton,
  Text,
  toast,
  useCrispStrings,
} from "@lettuceai/crisp";
import type { ModelView, ProviderAccountView } from "@/api/generated/bindings";
import { appStatusQuery } from "@/api/app-status-query";
import { isApiFailure, type ApiClient } from "@/api/client";
import { queryKeys } from "@/api/query-keys";
import { ModelMark, providerLogo, vendorOf } from "@/entities/provider";
import { FailureState } from "@/shared/ui/FailureState";
import { useProviderData, useSettingsAction, useSettingsApi, useSettingsLayout } from "./data";
import {
  deleteModelWithUsage,
  exportModel,
  importModels,
  type ModelImportFailure,
  type ModelImportOutcome,
} from "./model-actions";

const modelListViews = ["all", "provider", "providerColumns"] as const;
type ModelListView = (typeof modelListViews)[number];
const modelListViewKey = "modelsListView";

function useModelListView(api: ApiClient) {
  const queryClient = useQueryClient();
  const status = useQuery(appStatusQuery(api));
  const [chosen, setChosen] = useState<ModelListView | null>(null);
  const saved = modelListViews.find((view) => view === status.data?.ui_state[modelListViewKey]);
  const view = chosen ?? saved ?? "all";
  const choose = (next: ModelListView) => {
    setChosen(next);
    void api
      .call("appUiStateUpdate", { patch: { [modelListViewKey]: next } })
      .then(() => queryClient.invalidateQueries({ queryKey: queryKeys.app.status() }));
  };
  return [view, choose] as const;
}

function isLocalProvider(account: ProviderAccountView | undefined): boolean {
  return account?.provider_kind === "llamacpp";
}

export function ModelsPage() {
  const { t } = useTranslation("settings");
  const { strings: crisp } = useCrispStrings();
  const { t: common } = useTranslation();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const api = useSettingsApi();
  const { phone, back } = useSettingsLayout();
  const { accounts } = useProviderData();
  const models = useQuery({
    queryKey: queryKeys.models.list(),
    queryFn: () => api.call("modelsList"),
  });
  const status = useQuery(appStatusQuery(api));
  const mobile = status.data?.platform === "android" || status.data?.platform === "ios";
  const hasOllama = accounts.data?.some((account) => account.provider_kind === "ollama") ?? false;
  const tools = mobile
    ? modelTools.filter((tool) => tool.id === "browse" && hasOllama)
    : modelTools;
  const action = useSettingsAction();
  const [group, setGroup] = useModelListView(api);
  const [search, setSearch] = useState("");
  const [collapsedSearchProviders, setCollapsedSearchProviders] = useState<Set<string>>(
    () => new Set(),
  );
  const [collapsedProviders, setCollapsedProviders] = useState<Set<string>>(() => new Set());
  const [menu, setSelectedMenu] = useState<ModelView | null>(null);
  const [menuOpen, setMenuOpen] = useState(false);
  const setMenu = (value: ModelView | null) => {
    setMenuOpen(value !== null);
    if (value) setSelectedMenu(value);
  };
  const [importing, setImporting] = useState(false);
  const openTool = (id: (typeof modelTools)[number]["id"]) =>
    void (id === "browse"
      ? navigate({ to: "/settings/model-browser", search: {} })
      : id === "runtime"
        ? navigate({ to: "/settings/models/runtime-defaults", state: (previous) => ({ ...previous, runtimePushed: true }) })
        : navigate({
            to: "/settings/$section",
            params: { section: "imageGeneration" },
            search: { localImageView: "loras" },
            state: (previous) => ({ ...previous, localImagesPushed: true }),
          }));
  const provider = (model: ModelView) =>
    accounts.data?.find((p) => p.id === model.provider_account_id);
  const query = search.trim().toLocaleLowerCase();
  const visibleModels = (models.data?.models ?? [])
    .filter((model) =>
      [model.display_name, model.external_model_id, provider(model)?.label ?? ""].some((value) =>
        value.toLocaleLowerCase().includes(query),
      ),
    )
    .sort((a, b) => a.display_name.localeCompare(b.display_name));
  const groups = new Map<string, ModelView[]>();
  for (const model of visibleModels) {
    groups.set(model.provider_account_id, [
      ...(groups.get(model.provider_account_id) ?? []),
      model,
    ]);
  }
  const openMenu = (model: ModelView) => {
    action.reset();
    setMenu(model);
  };
  const row = (model: ModelView, grouped = false) => {
    const account = provider(model);
    const local = isLocalProvider(account);
    const isDefault = model.id === models.data?.default_model_id;
    const parts = [
      ...(grouped ? [] : [account?.label ?? model.provider_account_id]),
      modelFileLabel(model),
      ...modelCapabilities(model).map((capability) => t(`models.capability.${capability}`)),
    ];
    const hasMark =
      account && (vendorOf(model.external_model_id) || providerLogo(account.provider_kind));
    return (
      <ListRowButton
        key={model.id}
        icon={
          hasMark ? (
            <ModelMark
              modelId={model.external_model_id}
              providerKind={account.provider_kind}
              name={model.display_name}
            />
          ) : local ? (
            <Cpu size={icon.lg} />
          ) : (
            <EthernetPort size={icon.lg} />
          )
        }
        tone={local ? "accent" : "info"}
        title={model.display_name}
        description={
          <span className="block overflow-hidden">
            <span className="-ml-3.5 flex min-w-0 flex-wrap items-center">
              {parts.map((part, index) => (
                <span key={`${index}-${part}`} className="relative min-w-0 truncate pl-3.5">
                  <span className="absolute left-[5px] text-fg-4 before:content-['·']" aria-hidden />
                  {index === (grouped ? 0 : 1) ? <span className="font-mono text-xs">{part}</span> : part}
                </span>
              ))}
            </span>
          </span>
        }
        trailing={
          isDefault ? (
            <Badge tone="accent" dot>
              {t("models.default")}
            </Badge>
          ) : undefined
        }
        chevron={!isDefault}
        onClick={() =>
          void navigate({ to: "/settings/models/$modelId", params: { modelId: model.id }, state: { entityName: model.display_name } })
        }
        onContextMenu={(event) => {
          event.preventDefault();
          openMenu(model);
        }}
      />
    );
  };
  const run = (fn: () => Promise<unknown>) =>
    action.mutate(async () => {
      await fn();
      setMenu(null);
    });
  const confirmDelete = (model: ModelView) => run(() => deleteModelWithUsage(api, model, t));
  const failureText = (reason: ModelImportFailure) =>
    reason.kind === "no_provider"
      ? t("models.import.noProvider")
      : reason.kind === "not_model"
        ? t("models.import.notModel")
        : common(`errors.code.${reason.code}`);
  const reportImport = ({ imported, failed }: ModelImportOutcome) => {
    const needsFile = imported.filter((model) => model.needsFile).length;
    const notes = imported.filter((model) => model.notes > 0).length;
    const only = imported.length === 1 ? imported[0] : undefined;
    const open = only && {
      label: t("manage.edit"),
      onClick: () =>
        void navigate({ to: "/settings/models/$modelId", params: { modelId: only.id } }),
    };
    if (imported.length === 0) {
      const [first] = failed;
      toast.error(
        t("models.import.failed", { count: failed.length }),
        failed.length === 1 && first
          ? t("models.import.fileFailure", { name: first.name, reason: failureText(first.reason) })
          : failed.map((file) => file.name).join(", "),
      );
      return;
    }
    const title = only
      ? t("models.import.doneOne", { name: only.name })
      : t("models.import.done", { count: imported.length });
    if (failed.length > 0) {
      toast.warning(
        t("models.import.partial", { count: imported.length, total: imported.length + failed.length }),
        failed.map((file, index) => (
          <span key={index} className="block">
            {t("models.import.fileFailure", { name: file.name, reason: failureText(file.reason) })}
          </span>
        )),
        open ? { action: open } : undefined,
      );
      return;
    }
    if (needsFile > 0 || notes > 0) {
      toast.warning(
        title,
        [
          needsFile > 0 ? t("models.import.needsFile", { count: needsFile }) : null,
          notes > 0 ? t("models.import.notes", { count: notes }) : null,
        ]
          .filter(Boolean)
          .join(" "),
        open ? { action: open } : undefined,
      );
      return;
    }
    toast.success(title, undefined, open ? { action: open } : undefined);
  };
  const importFiles = async () => {
    if (importing) return;
    setImporting(true);
    try {
      const outcome = await importModels(api);
      if (!outcome) return;
      if (outcome.imported.length > 0)
        await queryClient.invalidateQueries({ queryKey: queryKeys.models.all });
      reportImport(outcome);
    } catch (error) {
      toast.error(
        t("models.import.failed", { count: 1 }),
        common(`errors.code.${isApiFailure(error) ? error.code : "internal"}`),
      );
    } finally {
      setImporting(false);
    }
  };
  const viewIcon =
    group === "providerColumns" ? (
      <Columns2 size={icon.lg} />
    ) : group === "provider" ? (
      <Layers size={icon.lg} />
    ) : (
      <List size={icon.lg} />
    );
  const viewTitle =
    group === "providerColumns"
      ? "models.providerColumns"
      : group === "provider"
        ? "models.byProvider"
        : "models.allModels";

  return (
    <>
      <Page
        title={t("sections.models.title")}
        meta={models.data ? String(models.data.models.length) : undefined}
        {...back}
        className="relative"
        footer={
          phone &&
          !models.isPending && (
            <div className="pointer-events-none absolute inset-x-0 bottom-[calc(1.5rem+var(--safe-bottom,0px))] flex justify-end px-6">
              <Button
                className="pointer-events-auto shadow-raised"
                variant="primary"
                leading={<Plus size={icon.md} />}
                onClick={() => void navigate({ to: "/settings/models/new" })}
              >
                {t("manage.add")}
              </Button>
            </div>
          )
        }
        padding="none"
        contentClassName={`pt-1 space-y-6 ${phone ? "px-4 pb-[calc(6rem+var(--safe-bottom,0px))]" : "px-6 pb-10"}`}
        actions={
          <div className="flex items-center gap-1">
            {tools.map((tool) =>
              phone ? (
                <IconButton
                  key={tool.id}
                  label={t(`models.${tool.id}`)}
                  variant="ghost"
                  onClick={() => openTool(tool.id)}
                >
                  {tool.icon}
                </IconButton>
              ) : (
                <Button
                  key={tool.id}
                  variant="ghost"
                  size="sm"
                  leading={tool.icon}
                  title={t(`models.${tool.id}Hint`)}
                  onClick={() => openTool(tool.id)}
                >
                  {t(`models.${tool.id}Short`)}
                </Button>
              ),
            )}
            <Menu>
              <MenuTrigger>
                <IconButton label={t("models.view")} title={t(viewTitle)} variant="ghost">
                  {viewIcon}
                </IconButton>
              </MenuTrigger>
              <MenuContent align="end">
                <MenuItem
                  icon={<List size={icon.md} />}
                  selected={group === "all"}
                  onSelect={() => setGroup("all")}
                >
                  {t("models.allModels")}
                </MenuItem>
                <MenuItem
                  icon={<Layers size={icon.md} />}
                  selected={group === "provider"}
                  onSelect={() => setGroup("provider")}
                >
                  {t("models.byProvider")}
                </MenuItem>
                <MenuItem
                  icon={<Columns2 size={icon.md} />}
                  selected={group === "providerColumns"}
                  onSelect={() => setGroup("providerColumns")}
                >
                  {t("models.providerColumns")}
                </MenuItem>
              </MenuContent>
            </Menu>
            {phone ? (
              <IconButton
                label={t("models.import.action")}
                variant="ghost"
                disabled={importing}
                onClick={() => void importFiles()}
              >
                <Upload size={icon.sm} />
              </IconButton>
            ) : (
              <Button
                variant="ghost"
                size="sm"
                leading={<Upload size={icon.sm} />}
                title={t("models.import.hint")}
                loading={importing}
                onClick={() => void importFiles()}
              >
                {t("manage.import")}
              </Button>
            )}
            {!phone && (
              <Button
                variant="tonal"
                size="sm"
                className="ml-1"
                leading={<Plus size={icon.sm} />}
                onClick={() => void navigate({ to: "/settings/models/new" })}
              >
                {t("manage.add")}
              </Button>
            )}
          </div>
        }
      >
        <div className="space-y-2">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <Text variant="section">{t("models.yours")}</Text>
            <div className="order-last w-full min-w-0 sm:order-none sm:ml-auto sm:w-auto sm:max-w-sm sm:flex-1">
              <Input
                type="search"
                aria-label={t("models.search")}
                placeholder={t("models.search")}
                leading={<Search size={icon.sm} />}
                value={search}
                onChange={(event) => {
                  setSearch(event.target.value);
                  setCollapsedSearchProviders(new Set());
                }}
              />
            </div>
          </div>
          {models.isPending ? (
            <ListGroup role="status" aria-label={crisp.loadingState}>
              {Array.from({ length: 6 }, (_, row) => (
                <ListRow key={row} icon={<Skeleton className="h-5 w-5" />} title={<Skeleton className="h-5 w-40" />} description={<Skeleton className="h-4 w-56 max-w-full" />} />
              ))}
            </ListGroup>
          ) : models.isError ? (
            <FailureState error={models.error} onRetry={() => void models.refetch()} />
          ) : models.data.models.length === 0 ? (
            <EmptyState
              icon={<Cpu size={icon.xl} />}
              title={t(mobile ? "models.emptyMobile" : "models.empty")}
              description={t(mobile ? "models.emptyMobileBody" : "models.emptyBody")}
              action={
                <Button variant="primary" leading={<Plus size={icon.md} />} onClick={() => void navigate({ to: "/settings/models/new" })}>
                  {t("modelEditor.add")}
                </Button>
              }
            />
          ) : visibleModels.length === 0 ? (
            <Text variant="hint" role="status">
              {t("models.noResults")}
            </Text>
          ) : group === "all" ? (
            <ListGroup>{visibleModels.map((model) => row(model))}</ListGroup>
          ) : (
            <div className="@container">
              <div
                className={
                  group === "providerColumns"
                    ? `gap-4 ${phone ? "columns-1" : "columns-2"}`
                    : "grid grid-flow-row-dense grid-cols-1 items-start gap-x-4 gap-y-7 @min-[53rem]:grid-cols-2 @min-[80rem]:grid-cols-3"
                }
              >
                {[...groups]
                  .sort(([a], [b]) =>
                    (accounts.data?.find((p) => p.id === a)?.label ?? a).localeCompare(
                      accounts.data?.find((p) => p.id === b)?.label ?? b,
                    ),
                  )
                  .map(([id, list]) => {
                  const account = accounts.data?.find((p) => p.id === id);
                  const label = account?.label ?? id;
                  const collapsed = (query ? collapsedSearchProviders : collapsedProviders).has(id);
                  const listId = `provider-models-${id}`;
                  const sectionClass =
                    group === "providerColumns"
                      ? "flow-root break-inside-avoid pb-7 space-y-3"
                      : `min-w-0 space-y-3 ${list.length >= 2 ? "@min-[53rem]:col-span-2" : ""} ${list.length >= 3 ? "@min-[80rem]:col-span-3" : ""}`;
                  const listClass =
                    group === "providerColumns"
                      ? "min-w-0"
                      : "min-w-0 [&>div]:grid [&>div]:grid-cols-[repeat(auto-fit,minmax(min(100%,26rem),1fr))] [&>div]:gap-px [&>div]:divide-y-0 [&>div]:bg-line";
                  return (
                    <section key={id} aria-label={label} className={sectionClass}>
                      <h3>
                        <button
                          type="button"
                          aria-label={label}
                          aria-expanded={!collapsed}
                          aria-controls={listId}
                          className="flex min-h-9 w-full items-center gap-2.5 rounded-md px-1 text-left text-fg-2 hover:text-fg focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent"
                          onClick={() =>
                            (query ? setCollapsedSearchProviders : setCollapsedProviders)(
                              (current) => {
                                const next = new Set(current);
                                if (next.has(id)) next.delete(id);
                                else next.add(id);
                                return next;
                              },
                            )
                          }
                        >
                          <ChevronDown
                            size={icon.sm}
                            aria-hidden
                            className={`shrink-0 ${collapsed ? "-rotate-90" : ""}`}
                          />
                          <span className="text-sm font-medium">{label}</span>
                          <span className="text-xs tabular-nums text-fg-3" aria-hidden>
                            {list.length}
                          </span>
                        </button>
                      </h3>
                      <div id={listId} hidden={collapsed}>
                        <ListGroup className={listClass}>
                          {list.map((model) =>
                            group === "providerColumns" ? (
                              row(model, true)
                            ) : (
                              <div
                                key={model.id}
                                className="min-w-0 bg-surface-1 [&>button]:h-full"
                              >
                                {row(model, true)}
                              </div>
                            ),
                          )}
                        </ListGroup>
                      </div>
                    </section>
                  );
                })}
              </div>
            </div>
          )}
        </div>
      </Page>
      <Sheet
        open={menuOpen}
        onClose={() => {
          if (!action.isPending) setMenu(null);
        }}
        title={menu?.display_name}
        description={menu?.external_model_id}
      >
        {action.isError && <FailureState error={action.error} size="sm" />}
        {menu && (
          <ListGroup>
            <ListRowButton
              disabled={action.isPending}
              icon={<Pencil size={icon.lg} />}
              title={t("manage.edit")}
              description={t("models.editHint")}
              onClick={() => {
                void navigate({
                  to: "/settings/models/$modelId",
                  params: { modelId: menu.id },
                  state: { entityName: menu.display_name },
                });
                setMenu(null);
              }}
            />
            <ListRowButton
              disabled={action.isPending}
              icon={<Star size={icon.lg} />}
              tone="accent"
              title={t(
                menu.id === models.data?.default_model_id
                  ? "models.alreadyDefault"
                  : "models.setDefault",
              )}
              description={t("models.defaultHint")}
              chevron={false}
              trailing={
                menu.id === models.data?.default_model_id ? (
                  <Check size={icon.md} className="text-accent" />
                ) : undefined
              }
              onClick={() => {
                if (menu.id === models.data?.default_model_id) {
                  setMenu(null);
                  return;
                }
                run(() =>
                  api.call("modelDefaultSet", {
                    model_id: menu.id,
                    expected_revision: models.data!.revision,
                    client_operation_id: crypto.randomUUID(),
                  }),
                );
              }}
            />
            <ListRowButton
              disabled={action.isPending}
              icon={<Download size={icon.lg} />}
              title={t("manage.export")}
              description={t("models.exportHint")}
              chevron={false}
              onClick={() =>
                run(async () => {
                  await exportModel(api, menu);
                })
              }
            />
            <ListRowButton
              disabled={action.isPending}
              icon={<Copy size={icon.lg} />}
              title={t("manage.duplicate")}
              description={t("models.duplicateHint")}
              chevron={false}
              onClick={() =>
                run(() =>
                  api.call("modelDuplicate", {
                    model_id: menu.id,
                    display_name: t("models.copyName", {
                      name: menu.display_name,
                    }),
                    expected_revision: menu.revision,
                    client_operation_id: crypto.randomUUID(),
                  }),
                )
              }
            />
            <ListRowButton
              disabled={action.isPending}
              icon={<Trash2 size={icon.lg} />}
              tone="danger"
              title={t("manage.delete")}
              description={t("models.deleteHint")}
              chevron={false}
              onClick={() => confirmDelete(menu)}
            />
          </ListGroup>
        )}
      </Sheet>
    </>
  );
}

const modelTools = [
  { id: "browse", icon: <Download size={icon.sm} /> },
  { id: "runtime", icon: <Cpu size={icon.sm} /> },
  { id: "loras", icon: <Layers size={icon.sm} /> },
] as const;

type ModelCapability = "vision" | "audio" | "imageGeneration";

/** What a model can do beyond text, for the line under its name. */
function modelCapabilities(model: ModelView): ModelCapability[] {
  if (model.kind === "image") return ["imageGeneration"];
  const capabilities: ModelCapability[] = [];
  if (model.kind === "chat" && model.input_scopes.includes("image")) capabilities.push("vision");
  if (model.input_scopes.includes("audio") || model.output_scopes.includes("audio"))
    capabilities.push("audio");
  return capabilities;
}

/** The model id, or only the file name when the id is a path to a local file. */
function modelFileLabel(model: ModelView): string {
  const id = model.external_model_id;
  return /[\\/]/.test(id) ? (id.split(/[\\/]/).pop() ?? id) : id;
}
