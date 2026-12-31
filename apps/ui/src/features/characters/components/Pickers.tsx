import { useEffect } from "react";
import { useIsMutating, useMutation, useQueries, useQuery, useQueryClient, type QueryClient } from "@tanstack/react-query";
import { AudioLines, Volume2, VolumeX } from "lucide-react";
import { useTranslation } from "react-i18next";
import {
  icon,
  ListChoiceGroup,
  ListChoiceRow,
  ListRow,
  ListRowButton,
  Sheet,
  Skeleton,
} from "@lettuceai/crisp";
import { RowsSkeleton } from "@/shared/ui/skeletons";
import { isApiFailure, type ApiClient } from "@/api/client";
import type { AudioProviderView, AudioVoiceView, LibraryVoicePreference } from "@/api/generated/bindings";
import { FailureState } from "@/shared/ui/FailureState";
import { voiceLabel } from "../data/voice";
import { audioProvidersQuery, audioVoicesQuery, userVoicesQuery } from "../data/queries";

const fetchedVoiceTypes: readonly AudioProviderView["configuration"]["type"][] = ["elevenlabs", "fish_tts", "open_router", "nano_gpt", "gemini_audio"];
const ownKeyTypes: readonly AudioProviderView["configuration"]["type"][] = ["elevenlabs", "fish_tts"];
const voicesRefreshKey = ["voices", "refresh"] as const;
const autoFetched = new WeakMap<QueryClient, Set<string>>();

/** Whether the provider's empty list still gets its one automatic fetch of this session. */
function autoFetchDue(client: QueryClient, provider: AudioProviderView, voices: readonly AudioVoiceView[] | undefined) {
  const type = provider.configuration.type;
  return voices?.length === 0 && fetchedVoiceTypes.includes(type) && (provider.has_api_key || !ownKeyTypes.includes(type)) && !autoFetched.get(client)?.has(provider.id);
}

function VoiceGroup({
  api,
  provider,
  value,
  onChoose,
}: {
  api: ApiClient;
  provider: AudioProviderView;
  value: LibraryVoicePreference | null;
  onChoose: (voice: LibraryVoicePreference) => void;
}) {
  const { t } = useTranslation("characters");
  const { t: common } = useTranslation("common");
  const { t: settings } = useTranslation("settings");
  const client = useQueryClient();
  const voices = useQuery(audioVoicesQuery(api, provider.id));
  const fetched = fetchedVoiceTypes.includes(provider.configuration.type);
  const refresh = useMutation({
    mutationKey: voicesRefreshKey,
    mutationFn: async () => {
      await api.call("audioProviderVoicesRefresh", { provider_id: provider.id });
      await client.invalidateQueries({ queryKey: audioVoicesQuery(api, provider.id).queryKey });
    },
  });
  const { mutate: refreshVoices } = refresh;
  const due = autoFetchDue(client, provider, voices.data);
  // The list is a local copy that starts out empty; fetch it once from the provider.
  useEffect(() => {
    if (!due) return;
    const tried = autoFetched.get(client) ?? new Set<string>();
    autoFetched.set(client, tried.add(provider.id));
    refreshVoices();
  }, [due, client, provider.id, refreshVoices]);
  const failure = voices.isError ? voices.error : refresh.isError ? refresh.error : null;
  return (
    <ListChoiceGroup label={provider.label}>
      {voices.isPending || ((due || refresh.isPending) && !voices.data?.length) ? (
        <ListRow title={<Skeleton className="h-4 w-32" />} />
      ) : failure !== null && !voices.data?.length ? (
        <ListRowButton
          title={common(`errors.code.${isApiFailure(failure) ? failure.code : "internal"}`)}
          chevron={false}
          trailing={<span className="text-sm text-fg-3">{common("actions.retry")}</span>}
          onClick={() => (voices.isError ? void voices.refetch() : refreshVoices())}
        />
      ) : !voices.data?.length ? (
        fetched ? (
          <ListRowButton
            title={t("voice.noVoices")}
            chevron={false}
            trailing={<span className="text-sm text-fg-3">{settings("voices.providerVoices.refresh")}</span>}
            onClick={() => refreshVoices()}
          />
        ) : (
          <ListRow title={t("voice.noVoices")} />
        )
      ) : (
        voices.data.map((voice) => (
          <ListChoiceRow
            key={voice.voice_id}
            selected={value?.kind === "provider" && value.value.provider_id === provider.id && value.value.voice_id === voice.voice_id}
            icon={<AudioLines size={icon.lg} />}
            title={voice.name}
            description={Object.values(voice.labels).join(", ") || undefined}
            onClick={() =>
              onChoose({
                kind: "provider",
                value: {
                  provider_id: provider.id,
                  voice_id: voice.voice_id,
                  model_id: null,
                  voice_name: voice.name,
                },
              })
            }
          />
        ))
      )}
    </ListChoiceGroup>
  );
}

export function VoiceChoiceSheet({
  api,
  open,
  value,
  onChange,
  onClose,
}: {
  api: ApiClient;
  open: boolean;
  value: LibraryVoicePreference | null;
  onChange: (voice: LibraryVoicePreference | null) => void;
  onClose: () => void;
}) {
  const { t } = useTranslation("characters");
  const { t: settings } = useTranslation("settings");
  const providers = useQuery(audioProvidersQuery(api));
  const userVoices = useQuery(userVoicesQuery(api));
  const ownVoices = (userVoices.data ?? []).filter((voice) => providers.data?.some((provider) => provider.id === voice.provider_id));
  const ownListed = value?.kind === "voice_profile" && ownVoices.some((voice) => voice.id === value.value);
  const client = useQueryClient();
  const refreshing = useIsMutating({ mutationKey: voicesRefreshKey }) > 0;
  const listings = useQueries({
    queries: (providers.data ?? []).map((provider) => audioVoicesQuery(api, provider.id)),
  });
  const settled =
    !refreshing &&
    listings.every((listing) => !listing.isPending) &&
    !(providers.data ?? []).some((provider, index) => autoFetchDue(client, provider, listings[index]?.data));
  const unlisted =
    value?.kind === "provider" &&
    settled &&
    !(providers.data ?? []).some(
      (provider, index) =>
        provider.id === value.value.provider_id &&
        listings[index]?.data?.some((voice) => voice.voice_id === value.value.voice_id),
    );
  const choose = (voice: LibraryVoicePreference | null) => {
    onChange(voice);
    onClose();
  };
  return (
    <Sheet open={open} onClose={onClose} size="sm" title={t("voice.title")}>
      {providers.isPending ? (
        <RowsSkeleton />
      ) : providers.isError ? (
        <FailureState error={providers.error} onRetry={() => void providers.refetch()} />
      ) : (
        <div className="space-y-3 pb-1">
          <ListChoiceGroup aria-label={t("voice.title")}>
            <ListChoiceRow
              selected={value === null}
              icon={<VolumeX size={icon.lg} />}
              title={t("voice.none")}
              description={t("voice.noneBody")}
              onClick={() => choose(null)}
            />
            {value && !ownListed && (value.kind !== "provider" || unlisted) && !(value.kind === "voice_profile" && userVoices.isPending) && (
              <ListChoiceRow
                selected
                icon={<AudioLines size={icon.lg} />}
                title={voiceLabel(value, t("voice.saved"), userVoices.data)}
                onClick={onClose}
              />
            )}
          </ListChoiceGroup>
          {providers.data.length === 0 && (
            <p className="py-2 text-center text-sm text-fg-3">{t("voice.noProviders")}</p>
          )}
          {userVoices.isError && <FailureState error={userVoices.error} size="sm" onRetry={() => void userVoices.refetch()} />}
          {ownVoices.length > 0 && (
            <ListChoiceGroup label={settings("voices.mine.group")}>
              {ownVoices.map((voice) => (
                <ListChoiceRow
                  key={voice.id}
                  selected={value?.kind === "voice_profile" && value.value === voice.id}
                  icon={<Volume2 size={icon.lg} />}
                  title={voice.name}
                  description={providers.data.find((provider) => provider.id === voice.provider_id)?.label}
                  onClick={() => choose({ kind: "voice_profile", value: voice.id })}
                />
              ))}
            </ListChoiceGroup>
          )}
          {providers.data.map((provider) => (
            <VoiceGroup
              key={provider.id}
              api={api}
              provider={provider}
              value={value}
              onChoose={choose}
            />
          ))}
        </div>
      )}
    </Sheet>
  );
}
