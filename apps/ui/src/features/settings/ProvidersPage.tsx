import { useRef, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { Cpu, EthernetPort, ExternalLink, Plus, Volume2 } from "lucide-react";
import { Button, Checkbox, confirm, EmptyState, Field, Input, ListGroup, ListRow, ListRowButton, Page, Sheet, Skeleton, Switch, Text, Textarea, icon, useCrispStrings } from "@lettuceai/crisp";
import { isApiFailure } from "@/api/client";
import type { AudioProviderConfiguration, AudioProviderView, ProviderAccountView, ProviderDescriptorContract } from "@/api/generated/bindings";
import { queryKeys } from "@/api/query-keys";
import { ProviderMark, ProviderSelect, providerGroup, providerGroups, providerLogo, type ProviderGroup } from "@/entities/provider";
import { useClosingValue } from "@/shared/hooks/useClosingValue";
import { errorMessage } from "@/shared/ui/error-message";
import { FailureState } from "@/shared/ui/FailureState";
import { CustomProviderFields } from "./CustomProviderFields";
import { comfyWorkflowError, imageProviderDraft } from "./image-provider";
import { customProviderDraft, customProviderConfig, parseImageExtraBody } from "./custom-provider";
import { useProviderData, useSettingsAction, useSettingsApi, useSettingsLayout } from "./data";
import { ExternalButton } from "./model-browser/ModelBrowserPage";

const audioOnlyKinds = ["elevenlabs", "gemini", "fish_tts", "fish_speech", "open_ai_compatible", "kokoro"] as const;
const audioOptionId = (kind: string) => `audio:${kind}`;
const localAudioKinds: ReadonlySet<string> = new Set(["fish_speech", "kokoro"]);
const linkedAudioKinds: ReadonlySet<string> = new Set(["open_router", "nano_gpt", "gemini_audio"]);
const hybridProviderKinds: ReadonlySet<string> = new Set(["openrouter", "nanogpt", "gemini", "google", "google-gemini"]);
const appManagedKinds: ReadonlySet<string> = new Set(["llamacpp", "sdcpp"]);
const exampleSproutUrl = "http://192.168.1.10:8477";
type Editor = { account?: ProviderAccountView; voice?: AudioProviderView };

export function ProvidersPage() {
  const { t } = useTranslation("settings");
  const api = useSettingsApi();
  const { phone, back } = useSettingsLayout();
  const { accounts: allAccounts, catalog: fullCatalog } = useProviderData();
  const accounts = { ...allAccounts, data: allAccounts.data?.filter((account) => !appManagedKinds.has(account.provider_kind)) };
  const catalog = { ...fullCatalog, data: fullCatalog.data?.filter((descriptor) => !appManagedKinds.has(descriptor.kind)) };
  const audio = useQuery({ queryKey: queryKeys.audioProviders.all, queryFn: () => api.call("audioProvidersList") });
  const models = useQuery({ queryKey: queryKeys.models.list(), queryFn: () => api.call("modelsList") });
  const { t: common } = useTranslation();
  const { strings: crisp } = useCrispStrings();
  const [editor, setEditor] = useState<Editor | null>(null);
  const closingEditor = useClosingValue(editor);
  const visibleAudio = (audio.data ?? []).filter((provider) => !linkedAudioKinds.has(provider.configuration.type));
  const pending = accounts.isPending || audio.isPending;
  const error = accounts.isError ? accounts.error : audio.isError ? audio.error : null;
  const retry = () => {
    if (accounts.isError) void accounts.refetch();
    if (audio.isError) void audio.refetch();
  };
  const modelCounts = new Map<string, number>();
  for (const model of models.data?.models ?? []) modelCounts.set(model.provider_account_id, (modelCounts.get(model.provider_account_id) ?? 0) + 1);
  const groupOf = (account: ProviderAccountView): ProviderGroup => {
    const descriptor = catalog.data?.find((d) => d.kind === account.provider_kind);
    return descriptor ? providerGroup(descriptor) : "custom";
  };
  const hasAny = (accounts.data?.length ?? 0) + visibleAudio.length > 0;
  return (
    <>
      <Page
        title={t("sections.providers.title")}
        {...back}
        className="relative"
        footer={
          phone &&
          !pending && (
            <div className="pointer-events-none absolute inset-x-0 bottom-[calc(1.5rem+var(--safe-bottom,0px))] flex justify-end px-6">
              <Button
                className="pointer-events-auto shadow-raised"
                variant="primary"
                disabled={!catalog.data?.length}
                leading={<Plus size={icon.md} />}
                onClick={() => setEditor({})}
              >
                {t("manage.add")}
              </Button>
            </div>
          )
        }
        padding="none"
        contentClassName={`pt-1 space-y-4 ${phone ? "px-4 pb-[calc(6rem+var(--safe-bottom,0px))]" : "px-6 pb-10"}`}
        actions={
          phone ? undefined : (
            <Button
              variant="primary"
              size="sm"
              disabled={!catalog.data?.length}
              leading={<Plus size={icon.sm} />}
              onClick={() => setEditor({})}
            >
              {t("manage.add")}
            </Button>
          )
        }
      >
        {catalog.isError && <FailureState error={catalog.error} onRetry={() => void catalog.refetch()} />}
        {pending ? (
          <div className="@container space-y-7" role="status" aria-label={crisp.loadingState}>
            {[4, 2].map((count) => (
              <div key={count} className="space-y-3">
                <Skeleton className="mx-1 h-4 w-24" />
                <div className="grid grid-cols-1 gap-2 @min-[53rem]:grid-cols-2">
                  {Array.from({ length: count }, (_, row) => (
                    <ListGroup key={row}>
                      <ListRow icon={<Skeleton className="h-5 w-5" />} title={<Skeleton className="h-5 w-32" />} description={<Skeleton className="h-4 w-48 max-w-full" />} />
                    </ListGroup>
                  ))}
                </div>
              </div>
            ))}
          </div>
        ) : error ? (
          <FailureState error={error} onRetry={retry} />
        ) : (
          <div className="@container space-y-7">
            {providerGroups.map((group) => {
              const members = (accounts.data ?? []).filter((p) => groupOf(p) === group).sort((a, b) => a.label.localeCompare(b.label));
              if (members.length === 0) return null;
              return (
                <section key={group} aria-label={common(`providerSelect.groups.${group}`)} className="space-y-3">
                  <h3 className="flex items-baseline gap-2 px-1 text-fg-2">
                    <span className="text-sm font-medium">{common(`providerSelect.groups.${group}`)}</span>
                    <span className="text-xs tabular-nums text-fg-3" aria-hidden>{members.length}</span>
                  </h3>
                  <div className="grid grid-cols-1 gap-2 @min-[53rem]:grid-cols-2">
                    {members.map((p) => {
                      const kind = catalog.data?.find((d) => d.kind === p.provider_kind);
                      const needsSetup = !p.enabled || (kind?.api_key === "required" && !p.api_key_set);
                      const address = p.base_url ?? kind?.default_endpoint ?? null;
                      const showAddress = address !== null && (group !== "cloud" || (p.base_url !== null && p.base_url !== kind?.default_endpoint));
                      const count = modelCounts.get(p.id) ?? 0;
                      const supportsAudio = hybridProviderKinds.has(p.provider_kind);
                      return (
                        <ListGroup key={p.id} className="min-w-0 [&>div]:h-full [&>div>button]:h-full">
                          <ListRowButton
                            icon={
                              providerLogo(p.provider_kind) ? (
                                <ProviderMark kind={p.provider_kind} name={p.label} />
                              ) : address ? (
                                <EthernetPort size={icon.lg} />
                              ) : (
                                <Cpu size={icon.lg} />
                              )
                            }
                            tone={needsSetup ? "warning" : address ? "info" : "accent"}
                            title={p.label}
                            description={[
                              kind?.display_name ?? p.provider_kind,
                              needsSetup ? t("providers.needsSetup") : t("providers.modelCount", { count }),
                              supportsAudio ? t("providers.audio") : null,
                              showAddress ? address : null,
                            ]
                              .filter(Boolean)
                              .join(" · ")}
                            onClick={() => setEditor({ account: p })}
                          />
                        </ListGroup>
                      );
                    })}
                  </div>
                </section>
              );
            })}
            {visibleAudio.length > 0 && (
              <section aria-label={t("providers.audio")} className="space-y-3">
                <h3 className="flex items-baseline gap-2 px-1 text-fg-2">
                  <span className="text-sm font-medium">{t("providers.audio")}</span>
                  <span className="text-xs tabular-nums text-fg-3" aria-hidden>{visibleAudio.length}</span>
                </h3>
                <div className="grid grid-cols-1 gap-2 @min-[53rem]:grid-cols-2">
                  {[...visibleAudio].sort((a, b) => a.label.localeCompare(b.label)).map((p) => (
                    <ListGroup key={p.id} className="min-w-0 [&>div]:h-full [&>div>button]:h-full">
                      <ListRowButton
                        icon={
                          providerLogo(p.configuration.type) ? (
                            <ProviderMark kind={p.configuration.type} name={p.label} />
                          ) : (
                            <Volume2 size={icon.lg} />
                          )
                        }
                        tone="info"
                        title={p.label}
                        description={t(`providers.audioKinds.${p.configuration.type}`)}
                        onClick={() => setEditor({ voice: p })}
                      />
                    </ListGroup>
                  ))}
                </div>
              </section>
            )}
          </div>
        )}
        {!pending && !error && !hasAny && (
          <EmptyState
            icon={<EthernetPort size={icon.xl} />}
            title={t("providers.empty")}
            description={t("providers.emptyBody")}
            action={
              <Button variant="primary" disabled={!catalog.data?.length} leading={<Plus size={icon.md} />} onClick={() => setEditor({})}>
                {t("providers.add")}
              </Button>
            }
          />
        )}
      </Page>
      {closingEditor.shown && (
        <ProviderEditor
          key={closingEditor.session}
          open={editor !== null}
          editor={closingEditor.shown}
          catalog={catalog.data ?? []}
          onClose={() => setEditor(null)}
        />
      )}
    </>
  );
}

function ProviderEditor({ open, editor, catalog, onClose }: { open: boolean; editor: Editor; catalog: ProviderDescriptorContract[]; onClose: () => void }) {
  const { t } = useTranslation("settings");
  const api = useSettingsApi();
  const action = useSettingsAction();
  const queryClient = useQueryClient();
  const { account, voice } = editor;
  const { phone } = useSettingsLayout();
  const { t: common } = useTranslation();
  const [kind, setKind] = useState(account?.provider_kind ?? voice?.configuration.type ?? catalog.find((p) => p.kind === "openrouter")?.kind ?? catalog[0]?.kind ?? "");
  const [audio, setAudio] = useState(Boolean(voice));
  const isCustom = !audio && (kind === "custom" || kind === "custom-anthropic");
  const [custom, setCustom] = useState(() => customProviderDraft(kind, account?.config));
  const [allowInvalidTls, setAllowInvalidTls] = useState(account?.allow_invalid_tls ?? false);
  const [workflows, setWorkflows] = useState(() => imageProviderDraft(account?.config));
  const savedSprout = account?.config.sprout;
  const [sprout, setSprout] = useState(() => {
    const config = savedSprout && typeof savedSprout === "object" ? savedSprout : {};
    return {
      enabled: "enabled" in config && config.enabled === true,
      url: "url" in config && typeof config.url === "string" ? config.url : "",
      key: "",
      clearKey: false,
    };
  });
  const isOllama = !audio && kind === "ollama";
  const sproutUrl = sprout.url.trim();
  const sproutKey = sprout.key.trim();
  const hasSproutKey = account?.sprout_api_key_set === true;
  const sproutCredential = sprout.clearKey
    ? { type: "clear" as const }
    : sproutKey ? { type: "set" as const, api_key: sproutKey } : undefined;
  const sproutConfig = savedSprout || sprout.enabled || sproutUrl || sproutCredential
    ? { enabled: sprout.enabled, url: sproutUrl }
    : null;
  const isComfy = !audio && kind === "comfyui";
  const isImage = !audio && catalog.find((entry) => entry.kind === kind)?.protocol === "stable_diffusion";
  const config = isCustom ? customProviderConfig(custom)
    : isComfy ? { kind: "comfyui", txt2img_workflow: workflows.txt2img.trim() || null, img2img_workflow: workflows.img2img.trim() || null }
    : isOllama ? { kind: "ollama", sprout: sproutConfig }
    : account?.config ?? {};
  const workflowError = isComfy ? comfyWorkflowError(workflows.txt2img, true) ?? comfyWorkflowError(workflows.img2img, false) : null;
  const [label, setLabel] = useState(account?.label ?? voice?.label ?? "");
  const [key, setKey] = useState("");
  const [host, setHost] = useState(account?.base_url ?? (voice && "base_url" in voice.configuration ? voice.configuration.base_url : "") ?? "");
  const [streaming, setStreaming] = useState(account?.streaming_enabled ?? true);
  const [verified, setVerified] = useState<boolean | null>(null);
  const connectionRevision = useRef(0);
  const connectionChanged = () => {
    connectionRevision.current += 1;
    setVerified(null);
  };
  const [project, setProject] = useState(voice?.configuration.type === "gemini" ? voice.configuration.project_id ?? "" : "");
  const [location, setLocation] = useState(voice?.configuration.type === "gemini" ? voice.configuration.location : "us-central1");
  const descriptor = catalog.find((p) => p.kind === kind);
  const allOptions = [
    ...catalog.map((p) => ({ id: p.kind, value: p.kind, label: p.display_name, audio: false })),
    ...audioOnlyKinds.map((value) => ({ id: audioOptionId(value), value, label: t(`providers.audioKinds.${value}`), audio: true })),
  ];
  const chosen = allOptions.find((option) => option.value === kind && option.audio === audio);
  const hasSavedKey = Boolean(account?.api_key_set || voice?.has_api_key);
  const needsKey = (audio ? !["kokoro", "fish_speech"].includes(kind) : isCustom ? custom.auth !== "none" : descriptor?.api_key === "required") && !hasSavedKey;
  const name = label.trim() || chosen?.label || kind;
  const configuration = (): AudioProviderConfiguration => {
    switch (kind) {
      case "gemini": return { type: "gemini", project_id: project.trim() || null, location: location.trim() };
      case "fish_speech": case "open_ai_compatible": return { type: kind, base_url: host.trim() || null, request_path: voice && "request_path" in voice.configuration ? voice.configuration.request_path : null };
      case "kokoro": return { type: "kokoro", variant: voice?.configuration.type === "kokoro" ? voice.configuration.variant : null };
      case "fish_tts": return { type: "fish_tts" };
      default: return { type: "elevenlabs" };
    }
  };
  const correctedAddress = host.trim() !== "" && host.trim() !== account?.base_url;
  const save = () => action.mutate(async () => {
    if (audio) {
      if (voice) {
        if (key.trim() && voice.has_api_key) {
          const status = await api.call("audioProviderCredentialStatus", { provider_id: voice.id });
          await api.call("audioProviderApiKeyRotate", { provider_id: voice.id, api_key: key.trim(), expected_generation: status.generation });
          setKey("");
        }
        await api.call("audioProviderUpdate", {
          provider_id: voice.id, expected_revision: voice.revision, label: name, configuration: configuration(),
          ...(!voice.has_api_key && key.trim() ? { initial_api_key: key.trim() } : {}),
        });
      } else await api.call("audioProviderCreate", { label: name, draft: { configuration: configuration(), api_key: key.trim() || null }, client_operation_id: crypto.randomUUID() });
    } else {
      await api.call("providerAccountSave", {
        account: { id: account?.id ?? null, provider_kind: kind, label: name, base_url: host.trim() || null, enabled: !account || account.enabled || correctedAddress, streaming_enabled: isImage ? false : isCustom ? custom.supportsStreaming : streaming, allow_invalid_tls: allowInvalidTls, config },
        api_key: isCustom && custom.auth === "none" ? null : key.trim() || null, clear_api_key: false, expected_revision: account?.revision ?? null, client_operation_id: crypto.randomUUID(),
        ...(isOllama && sproutCredential ? { sprout_credential: sproutCredential } : {}),
      });
      await queryClient.invalidateQueries({ queryKey: queryKeys.audioProviders.all });
    }
    onClose();
  });
  const deleteAccount = (target: ProviderAccountView, withModels: boolean) =>
    api.call("providerAccountDelete", { account_id: target.id, expected_revision: target.revision, delete_models: withModels, client_operation_id: crypto.randomUUID() });
  const remove = () => action.mutate(async () => {
    if (voice) await api.call("audioProviderDelete", { provider_id: voice.id, expected_revision: voice.revision });
    if (account) {
      try {
        await deleteAccount(account, false);
      } catch (error) {
        if (!isApiFailure(error) || error.details?.type !== "provider_models_in_use") throw error;
        const models = await queryClient.fetchQuery({ queryKey: queryKeys.models.list(), queryFn: () => api.call("modelsList") });
        const names = error.details.models.map((id) => models.models.find((model) => model.id === id)?.display_name ?? id);
        const sure = await confirm({
          title: t("providers.deleteWithModelsTitle", { name: account.label }),
          message: t("providers.deleteWithModelsBody", { count: names.length, names: names.join(", ") }),
          confirmLabel: t("providers.deleteWithModels", { count: names.length }),
          cancelLabel: t("manage.cancel"),
          destructive: true,
        });
        if (!sure) return;
        await deleteAccount(account, true);
      }
    }
    onClose();
  });
  const changedVoice = voice?.configuration.type === "gemini"
    ? project.trim() !== (voice.configuration.project_id ?? "") || location.trim() !== voice.configuration.location
    : voice && "base_url" in voice.configuration && host.trim() !== (voice.configuration.base_url ?? "");
  const changedEndpoint = voice
    ? voice.has_api_key && changedVoice
    : account && (
        host.trim() !== (account.base_url ?? "") ||
        allowInvalidTls !== account.allow_invalid_tls ||
        (isCustom && JSON.stringify(custom) !== JSON.stringify(customProviderDraft(kind, account.config)))
      );
  const customIncomplete = isCustom && ((custom.imageConfigured && (!custom.imageGenerationPath.trim() || (!custom.imageUrlPath.trim() && !custom.imageB64Path.trim()) || !parseImageExtraBody(custom.imageExtraBody))) || !host.trim() || !custom.chatPath.trim() || (custom.fetchModels && (!custom.modelsPath.trim() || !custom.listPath.trim() || !custom.idPath.trim())) || (custom.auth === "header" && !custom.headerName.trim()) || (custom.auth === "query" && !custom.queryName.trim()));
  const verify = () => action.mutate(async () => {
    const revision = connectionRevision.current;
    setVerified(null);
    if (audio) {
      const valid = await api.call("audioProviderVerify", voice?.has_api_key && !key.trim() ? { type: "saved", provider_id: voice.id } : { type: "draft", draft: { configuration: configuration(), api_key: key.trim() || null } });
      if (revision === connectionRevision.current) setVerified(valid);
    } else {
      await api.call("providerVerify", account && !key.trim() ? { type: "saved", account_id: account.id } : { type: "draft", draft: { provider_kind: kind, base_url: host.trim() || null, api_key: key.trim() || null, config } });
      if (revision === connectionRevision.current) setVerified(true);
    }
  });
  const askDelete = async () => {
    const sure = await confirm({
      title: t("providers.deleteTitle", { name }),
      message: t("providers.deleteWarning"),
      confirmLabel: t("manage.confirmDelete"),
      cancelLabel: t("manage.cancel"),
      destructive: true,
    });
    if (sure) remove();
  };
  const providerOptions = allOptions.map((option) => {
    const provider = option.audio ? undefined : catalog.find((p) => p.kind === option.value);
    const localSuffix = option.audio && localAudioKinds.has(option.value) ? ` (${common("providerSelect.groups.local")})` : "";
    return {
      id: option.id,
      name: `${option.label}${localSuffix}`,
      kind: option.value,
      group: option.audio ? t("providers.audio") : provider ? common(`providerSelect.groups.${providerGroup(provider)}`) : t("providers.audio"),
    };
  });
  const isKokoro = audio && kind === "kokoro";
  const showKey = (audio ? !isKokoro : descriptor?.api_key !== "not_used") && (!isCustom || custom.auth !== "none");
  const optionalKey = isImage || (audio ? kind === "fish_speech" : !isCustom && descriptor?.api_key === "optional");
  const showUrl = !audio || kind === "fish_speech" || kind === "open_ai_compatible";
  const canDelete = Boolean(account || (voice && !isKokoro));
  const canVerify = Boolean((audio && !isKokoro) || isOllama || descriptor?.verifies_key);
  return (
    <Sheet
      open={open}
      placement={phone ? "bottom" : "side"}
      onClose={() => { if (!action.isPending) onClose(); }}
      title={t(account || voice ? "providers.edit" : "providers.new")}
      footer={
        <div className="flex justify-end gap-2">
          <Button variant="ghost" disabled={action.isPending} onClick={onClose}>{t("manage.cancel")}</Button>
          <Button
            variant="primary"
            loading={action.isPending}
            disabled={!kind || (needsKey && !key.trim()) || customIncomplete || Boolean(workflowError) || (isOllama && sprout.enabled && !sproutUrl)}
            onClick={save}
          >
            {t(account || voice ? "manage.save" : "providers.add")}
          </Button>
        </div>
      }
    >
      <div className="space-y-4">
        {action.isError && <p role="alert" className="text-base text-danger">{errorMessage(common, action.error)}</p>}
        <Field label={t("providers.type")}>
          <ProviderSelect
            providers={providerOptions}
            value={chosen?.id ?? null}
            compact={phone}
            aria-label={t("providers.type")}
            disabled={Boolean(account || voice)}
            onChange={(id) => {
              const option = allOptions.find((entry) => entry.id === id);
              if (option && option.id !== chosen?.id) {
                setKey("");
                setHost("");
                setAllowInvalidTls(false);
                setStreaming(true);
                setKind(option.value);
                setAudio(option.audio);
                setCustom(customProviderDraft(option.value));
                setWorkflows(imageProviderDraft());
                connectionChanged();
              }
            }}
          />
        </Field>
        <Field label={t("providers.label")} hint={t("providers.labelHint")}>
          <Input value={label} onChange={(e) => setLabel(e.target.value)} placeholder={chosen?.label} />
        </Field>
        {showKey && (
          <Field label={t(optionalKey ? "providers.optionalKey" : "providers.key")} hint={hasSavedKey ? t("providers.keepKey") : undefined}>
            <Input
              type="password"
              autoComplete="new-password"
              value={key}
              onChange={(e) => { setKey(e.target.value); connectionChanged(); }}
              placeholder={hasSavedKey ? "••••••••" : t(kind === "automatic1111" ? "providers.webUiCredentials" : "providers.keyPlaceholder")}
            />
          </Field>
        )}
        {showUrl && (
          <Field label={t("providers.url")} hint={isCustom ? t("customProvider.urlRequired") : t("providers.urlHint")}>
            <Input
              value={host}
              disabled={!audio && descriptor?.endpoint_editable === false}
              onChange={(e) => { setHost(e.target.value); connectionChanged(); }}
              placeholder={descriptor?.default_endpoint ?? "https://"}
            />
          </Field>
        )}
        {isOllama && (
          <>
            <ListGroup>
              <ListRow
                title={t("providers.sprout.enabled")}
                description={t("providers.sprout.description")}
                trailing={<Switch checked={sprout.enabled} aria-label={t("providers.sprout.enabled")} onChange={(enabled) => setSprout((current) => ({ ...current, enabled }))} />}
              />
            </ListGroup>
            <ExternalButton size="sm" icon={<ExternalLink size={icon.sm} />} url="https://github.com/LettuceAI/Sprout">
              {t("hf.getSprout")}
            </ExternalButton>
            {sprout.enabled && (
              <>
                <Field label={t("providers.sprout.url")}>
                  <Input type="url" value={sprout.url} onChange={(e) => setSprout((current) => ({ ...current, url: e.target.value }))} placeholder={exampleSproutUrl} />
                </Field>
                <Field label={t("providers.sprout.key")} hint={hasSproutKey && !sprout.clearKey ? t("providers.keepKey") : undefined}>
                  <Input
                    type="password"
                    autoComplete="new-password"
                    disabled={sprout.clearKey}
                    value={sprout.key}
                    onChange={(e) => setSprout((current) => ({ ...current, key: e.target.value }))}
                    placeholder={hasSproutKey && !sprout.clearKey ? "••••••••" : t("providers.sprout.keyPlaceholder")}
                  />
                </Field>
                {hasSproutKey && (
                  <Checkbox label={t("providers.sprout.clearKey")} checked={sprout.clearKey} onChange={(clearKey) => setSprout((current) => ({ ...current, clearKey, key: "" }))} />
                )}
              </>
            )}
          </>
        )}
        {audio && kind === "gemini" && (
          <>
            <Field label={t("providers.project")}><Input value={project} onChange={(e) => { setProject(e.target.value); connectionChanged(); }} /></Field>
            <Field label={t("providers.location")}><Input value={location} onChange={(e) => { setLocation(e.target.value); connectionChanged(); }} /></Field>
          </>
        )}
        {isCustom && (
          <CustomProviderFields
            draft={custom}
            onChange={(next) => { setCustom(next); setVerified(null); }}
            anthropic={kind === "custom-anthropic"}
            allowInvalidTls={allowInvalidTls}
            onTlsChange={setAllowInvalidTls}
          />
        )}
        {isComfy && (
          <>
            <Field label={t("providers.comfyTxt2img")} hint={t("providers.comfyWorkflowHint")} error={workflows.txt2img.trim() && comfyWorkflowError(workflows.txt2img, true) ? t("providers.comfyInvalidWorkflow") : undefined}>
              <Textarea rows={8} spellCheck={false} value={workflows.txt2img} onChange={(event) => setWorkflows({ ...workflows, txt2img: event.target.value })} />
            </Field>
            <Field label={t("providers.comfyImg2img")} error={comfyWorkflowError(workflows.img2img, false) ? t("providers.comfyInvalidWorkflow") : undefined}>
              <Textarea rows={8} spellCheck={false} value={workflows.img2img} onChange={(event) => setWorkflows({ ...workflows, img2img: event.target.value })} />
            </Field>
            <Text variant="hint">{t("providers.comfyTokens")}</Text>
          </>
        )}
        {isImage && <Text variant="hint">{t(kind === "automatic1111" ? "providers.webUiHint" : "providers.imageModelHint")}</Text>}
        {!audio && !isCustom && !isImage && (
          <ListGroup>
            <ListRow
              title={t("providers.stream")}
              description={t("providers.streamHint")}
              trailing={<Switch checked={streaming} onChange={setStreaming} aria-label={t("providers.stream")} />}
            />
          </ListGroup>
        )}
        {verified === false && <Text>{t("providers.verifyFailed")}</Text>}
        {changedEndpoint && !key.trim() && <Text variant="hint">{t("providers.saveBeforeVerify")}</Text>}
        {(canDelete || canVerify) && (
          <div className="flex justify-between gap-2">
            {canDelete && (
              <Button variant="ghost" disabled={action.isPending} onClick={() => void askDelete()}>{t("manage.delete")}</Button>
            )}
            {canVerify && (
              <Button variant="ghost" disabled={action.isPending || (changedEndpoint && !key.trim())} onClick={verify}>
                {t(verified ? "providers.verified" : "providers.verify")}
              </Button>
            )}
          </div>
        )}
      </div>
    </Sheet>
  );
}
